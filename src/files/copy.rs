//! Copies one file so that a failure at any point leaves the old version whole.
//!
//! The data goes to a temporary file next to the target, which then takes the
//! target's name. The one exception is `How::InPlace`, which the user agrees to
//! separately.

use super::fs::{FileWriter, Fs, FsError, Kind, Meta, WriteHow};
use super::path::FsPath;
use std::hash::{BuildHasher, Hasher, RandomState};
use std::io::{self, BufRead, BufReader};
use std::sync::atomic::{AtomicBool, Ordering};

/// Bytes between two looks at `Ctl::cancel`.
const BLOCK: usize = 32 * 1024;

/// What to do if the target exists. With the version that the user agreed to lose,
/// anything else at the target makes the outcome `Exists`; `None` is any version.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum How {
    /// Nothing: return `Outcome::Exists`.
    Ask,
    /// Put the new file in its place, or return `Outcome::NeedsInPlace`.
    Replace(Option<Meta>),
    /// Write over its contents. A failure leaves it incomplete.
    InPlace(Option<Meta>),
}

/// Why a file cannot be replaced, only written over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InPlaceWhy {
    FolderNotWritable,
    /// The new file would belong to another user or group.
    OwnerChanges,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Done {
        /// The file is copied, but something about its time or permissions is not as
        /// it should be.
        warning: Option<String>,
    },
    /// Nothing was changed. `target` describes what a link leads to; its kind is
    /// `Symlink` only if the link is broken.
    Exists { source: Meta, target: Meta },
    /// Nothing was changed.
    NeedsInPlace(InPlaceWhy),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopyError {
    pub error: FsError,
    /// A temporary file that is, or may be, still there.
    pub leftover: Option<FsPath>,
}

impl From<FsError> for CopyError {
    fn from(error: FsError) -> CopyError {
        CopyError {
            error,
            leftover: None,
        }
    }
}

pub struct Ctl<'a> {
    pub cancel: &'a AtomicBool,
    /// Receives the number of bytes copied so far, after every block.
    pub progress: &'a mut dyn FnMut(u64),
}

impl Ctl<'_> {
    fn check(&self) -> Result<(), FsError> {
        match self.cancel.load(Ordering::Relaxed) {
            true => Err(FsError::Cancelled),
            false => Ok(()),
        }
    }
}

pub fn copy_file(
    src: &mut dyn Fs,
    from: &FsPath,
    dst: &mut dyn Fs,
    to: &FsPath,
    how: How,
    ctl: Ctl,
) -> Result<Outcome, CopyError> {
    let source = src.stat(from)?;
    // Opening a named pipe would block forever.
    if source.kind != Kind::File {
        return Err(other(tr!(cp_not_a_file)).into());
    }
    let (ask, in_place, seen) = match how {
        How::Ask => (true, false, None),
        How::Replace(seen) => (false, false, seen),
        How::InPlace(seen) => (false, true, seen),
    };
    let old = match find(dst, to)? {
        None => None,
        Some(target) if ask || target.kind == Kind::Dir || !agreed(&seen, &target) => {
            return Ok(Outcome::Exists { source, target });
        }
        Some(_) => Some(resolve(dst, to)?),
    };
    ctl.check()?;
    let job = Job {
        src,
        from,
        source,
        dst,
        ctl,
        seen,
    };
    match old {
        None => job.through_temporary(to, None),
        Some(Old::BrokenLink) if in_place => Err(other(tr!(cp_target_broken)).into()),
        Some(Old::BrokenLink) => job.through_temporary(to, Some(None)),
        Some(Old::File(path, _)) if in_place => job.in_place(&path),
        Some(Old::File(path, meta)) => job.through_temporary(&path, Some(Some(&meta))),
    }
}

/// Whether the user agreed to lose what is at the target.
fn agreed(seen: &Option<Meta>, target: &Meta) -> bool {
    let version = |m: &Meta| (m.kind, m.size, m.mtime);
    seen.as_ref().is_none_or(|s| version(s) == version(target))
}

fn other(why: &str) -> FsError {
    FsError::Other(why.into())
}

fn source_changed() -> FsError {
    other(tr!(cp_source_changed))
}

/// What has the name `p`, or what it leads to if it is a link that works.
pub(super) fn find(fs: &mut dyn Fs, p: &FsPath) -> Result<Option<Meta>, FsError> {
    let meta = match fs.lstat(p) {
        Ok(meta) => meta,
        Err(FsError::NotFound) => return Ok(None),
        Err(e) => return Err(e),
    };
    if meta.kind != Kind::Symlink {
        return Ok(Some(meta));
    }
    match fs.stat(p) {
        Ok(meta) => Ok(Some(meta)),
        Err(e @ FsError::Disconnected(_)) => Err(e),
        Err(_) => Ok(Some(meta)),
    }
}

/// What is about to be overwritten.
enum Old {
    /// The file itself, not a link to it.
    File(FsPath, Meta),
    BrokenLink,
}

fn resolve(fs: &mut dyn Fs, to: &FsPath) -> Result<Old, FsError> {
    let mut path = to.clone();
    let mut meta = fs.lstat(to)?;
    if meta.kind == Kind::Symlink {
        match fs.stat(to) {
            Ok(_) => {}
            Err(FsError::NotFound) => return Ok(Old::BrokenLink),
            // Perhaps it works for others.
            Err(e) => return Err(e),
        }
        path = fs.realpath(to)?;
        meta = fs.lstat(&path)?;
    }
    match meta.kind {
        Kind::File => Ok(Old::File(path, meta)),
        // Some servers only tidy up the text of the path.
        Kind::Symlink => Err(other(tr!(cp_target_link))),
        // Replacing `/dev/null` would break the whole system.
        Kind::Dir | Kind::Other => Err(other(tr!(cp_target_not_a_file))),
    }
}

/// An error, and whether the filesystem with the target is still there to clean up.
struct Failure {
    error: FsError,
    target_gone: bool,
}

impl Failure {
    fn source(error: FsError) -> Failure {
        Failure {
            error,
            target_gone: false,
        }
    }

    fn target(error: FsError) -> Failure {
        Failure {
            target_gone: matches!(error, FsError::Disconnected(_)),
            error,
        }
    }
}

/// Removes the temporary file after a failure.
fn discard(dst: &mut dyn Fs, temp: &FsPath, failure: Failure) -> CopyError {
    let removed = !failure.target_gone && remove_if_there(dst, temp).is_ok();
    CopyError {
        error: failure.error,
        leftover: (!removed).then(|| temp.clone()),
    }
}

fn remove_if_there(fs: &mut dyn Fs, p: &FsPath) -> Result<(), FsError> {
    match fs.remove(p) {
        Err(FsError::NotFound) => Ok(()),
        done => done,
    }
}

/// The temporary file could not be created.
fn not_created(error: FsError, temp: &FsPath) -> CopyError {
    // The request may have got through before the connection was lost. And nobody
    // else picks a random name: if it is taken, the server created the file and
    // failed after that.
    let unsure = matches!(error, FsError::Disconnected(_) | FsError::Exists);
    CopyError {
        error,
        leftover: unsure.then(|| temp.clone()),
    }
}

fn temporary_in(folder: &FsPath) -> FsPath {
    // The standard library's only source of randomness. The name need not be
    // secret: the file is created with O_EXCL.
    let random = RandomState::new().build_hasher().finish();
    folder.join(format!(".sshelf-{random:016x}.part").as_bytes())
}

/// Who owns a new file in `folder`. Finds out with an empty one: the file for the
/// data has to stay open, and opening it again would follow a link put in its place.
fn owner_in(dst: &mut dyn Fs, folder: &FsPath) -> Result<Option<(u32, u32)>, CopyError> {
    let probe = temporary_in(folder);
    let writer = match dst.writer(&probe, WriteHow::CreateNew) {
        Ok(writer) => writer,
        Err(e) => return Err(not_created(e, &probe)),
    };
    let closed = writer.finish();
    match closed.and_then(|()| dst.lstat(&probe)) {
        Ok(meta) => match remove_if_there(dst, &probe) {
            Ok(()) => Ok(meta.owner),
            Err(error) => Err(CopyError {
                error,
                leftover: Some(probe),
            }),
        },
        Err(e) => Err(discard(dst, &probe, Failure::target(e))),
    }
}

/// Copies everything, closes the file and returns the number of bytes. Fewer than
/// `least` are an error, and then the file is not finished.
fn transfer(
    reader: &mut dyn BufRead,
    mut writer: Box<dyn FileWriter + '_>,
    ctl: &mut Ctl,
    least: u64,
) -> Result<u64, Failure> {
    let mut copied = 0;
    loop {
        ctl.check().map_err(Failure::source)?;
        let block = match reader.fill_buf() {
            Ok([]) => break,
            Ok(block) => block,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(Failure::source(e.into())),
        };
        writer
            .write_all(block)
            .map_err(|e| Failure::target(e.into()))?;
        let len = block.len();
        reader.consume(len);
        copied += len as u64;
        (ctl.progress)(copied);
    }
    if copied < least {
        return Err(Failure::source(source_changed()));
    }
    writer.finish().map_err(Failure::target)?;
    Ok(copied)
}

/// Whether the temporary file is still the one with the `size` bytes just written.
fn check_temporary(dst: &mut dyn Fs, temp: &FsPath, size: u64) -> Result<(), FsError> {
    let meta = dst.lstat(temp)?;
    match meta.kind == Kind::File && meta.size == size {
        true => Ok(()),
        false => Err(other(tr!(cp_temp_changed))),
    }
}

fn joined(warnings: impl IntoIterator<Item = String>) -> Option<String> {
    let warnings: Vec<String> = warnings.into_iter().collect();
    (!warnings.is_empty()).then(|| warnings.join("; "))
}

/// Sets what can be set and describes the rest. The only errors are that the file or
/// the connection is gone.
fn apply_attrs(
    fs: &mut dyn Fs,
    p: &FsPath,
    mode: Option<u32>,
    mtime: Option<i64>,
) -> Result<Option<String>, FsError> {
    match fs.set_attrs(p, mode, mtime) {
        Ok(()) => return Ok(None),
        Err(e @ (FsError::Disconnected(_) | FsError::NotFound)) => return Err(e),
        // One may have kept the other from being set.
        Err(_) => {}
    }
    let mut warnings = Vec::new();
    // The time first: the new mode may forbid opening the file.
    for (mode, mtime) in [(None, mtime), (mode, None)] {
        if mode.is_none() && mtime.is_none() {
            continue;
        }
        match fs.set_attrs(p, mode, mtime) {
            Ok(()) => {}
            Err(e @ (FsError::Disconnected(_) | FsError::NotFound)) => return Err(e),
            Err(e) => warnings.push(match mode {
                None => tr!(cp_time_not_set, e),
                Some(_) => tr!(cp_mode_not_set, e),
            }),
        }
    }
    Ok(joined(warnings))
}

struct Job<'a, 'c> {
    src: &'a mut dyn Fs,
    from: &'a FsPath,
    source: Meta,
    dst: &'a mut dyn Fs,
    ctl: Ctl<'c>,
    /// The version of the target that may be overwritten, if not any.
    seen: Option<Meta>,
}

impl Job<'_, '_> {
    /// To be called when everything is read. The warning is that the source is not the
    /// one it was at the start: what was copied can be a mix. That is no error, or a
    /// log that is being written to could never be copied.
    fn check_source(&mut self) -> Result<(Option<Meta>, Option<String>), FsError> {
        let now = match self.src.stat(self.from) {
            Ok(meta) => Some(meta),
            Err(FsError::NotFound) => None,
            Err(e) => return Err(e),
        };
        let version = |m: &Meta| (m.size, m.mtime);
        let same = now.as_ref().map(version) == Some(version(&self.source));
        Ok((now, (!same).then(|| tr!(cp_source_changed).to_string())))
    }

    /// `check_source`, but fails if the source was cut short while it was read. A size
    /// of 0 can also mean that the size is unknown.
    fn check_length(&mut self, copied: u64) -> Result<Option<String>, FsError> {
        let (now, warning) = self.check_source()?;
        if copied < self.source.size && now.is_none_or(|now| now.size != copied) {
            return Err(source_changed());
        }
        Ok(warning)
    }

    /// `old` is what has the name `to`: nothing, a broken link (`Some(None)`) or a
    /// file.
    fn through_temporary(
        mut self,
        to: &FsPath,
        old: Option<Option<&Meta>>,
    ) -> Result<Outcome, CopyError> {
        let old_file = old.flatten();
        let folder = to.parent().unwrap_or(FsPath(Vec::new()));
        let mut reader = BufReader::with_capacity(BLOCK, self.src.reader(self.from)?);

        let not_writable = |e: &FsError| *e == FsError::Denied && old_file.is_some();
        if let Some(owner) = old_file.and_then(|m| m.owner) {
            match owner_in(self.dst, &folder) {
                Ok(Some(new)) if new != owner => {
                    return Ok(Outcome::NeedsInPlace(InPlaceWhy::OwnerChanges));
                }
                Ok(_) => {}
                Err(e) if not_writable(&e.error) && e.leftover.is_none() => {
                    return Ok(Outcome::NeedsInPlace(InPlaceWhy::FolderNotWritable));
                }
                Err(e) => return Err(e),
            }
        }
        let temp = temporary_in(&folder);
        let writer = match self.dst.writer(&temp, WriteHow::CreateNew) {
            Ok(writer) => writer,
            Err(e) if not_writable(&e) => {
                return Ok(Outcome::NeedsInPlace(InPlaceWhy::FolderNotWritable));
            }
            Err(e) => return Err(not_created(e, &temp)),
        };

        let copied = transfer(&mut reader, writer, &mut self.ctl, 0);
        drop(reader);
        let mode = match old_file {
            Some(old) => old.mode,
            // Windows has no permissions to copy, and 0600 would surprise.
            None => self.source.mode.or(Some(0o644)),
        };
        // The system clears these bits too when the contents change.
        let special = old_file.and_then(|old| old.mode).unwrap_or(0) & 0o7000 != 0;
        let mode = mode.map(|m| m & 0o777);
        let mtime = self.source.mtime;
        let ready = copied.and_then(|copied| {
            let changed = self.check_length(copied).map_err(Failure::source)?;
            let warning = apply_attrs(self.dst, &temp, mode, mtime).map_err(Failure::target)?;
            self.ctl.check().map_err(Failure::source)?;
            let special = special.then(|| tr!(cp_special_bits).to_string());
            let warnings = changed.into_iter().chain(warning).chain(special);
            Ok((copied, joined(warnings)))
        });
        let (size, warning) = match ready {
            Ok(ready) => ready,
            Err(failure) => return Err(discard(self.dst, &temp, failure)),
        };

        let mut taken = old.is_some();
        if taken && self.seen.is_some() {
            // The copying may have taken long.
            match find(self.dst, to) {
                Ok(Some(target)) if !agreed(&self.seen, &target) => {
                    return self.name_taken(to, &temp);
                }
                Ok(target) => taken = target.is_some(),
                Err(e) => return Err(discard(self.dst, &temp, Failure::target(e))),
            }
        }
        let mut old_removed = false;
        let renamed = if !taken {
            match self.dst.rename_new(&temp, to) {
                Err(FsError::Exists) => return self.name_taken(to, &temp),
                renamed => renamed,
            }
        } else {
            match self.dst.replace(&temp, to) {
                Ok(true) => Ok(()),
                Ok(false) => {
                    // Once the old file is gone, it is all there is.
                    let removed = check_temporary(self.dst, &temp, size)
                        .and_then(|()| remove_if_there(self.dst, to));
                    if let Err(e) = removed {
                        return Err(discard(self.dst, &temp, Failure::target(e)));
                    }
                    old_removed = true;
                    self.dst.rename_new(&temp, to)
                }
                Err(e) => Err(e),
            }
        };
        match renamed {
            Ok(()) => Ok(Outcome::Done { warning }),
            // Now the temporary is the only copy at the target.
            Err(error) if old_removed => {
                let lost = !matches!(error, FsError::Disconnected(_))
                    && self.dst.lstat(&temp) == Err(FsError::NotFound);
                Err(CopyError {
                    error,
                    leftover: (!lost).then_some(temp),
                })
            }
            Err(e) => Err(discard(self.dst, &temp, Failure::target(e))),
        }
    }

    /// Something else got the name `to` during the copying.
    fn name_taken(self, to: &FsPath, temp: &FsPath) -> Result<Outcome, CopyError> {
        let (target, error) = match find(self.dst, to) {
            Ok(target) => (target, FsError::Exists),
            Err(e) => (None, e),
        };
        let e = discard(self.dst, temp, Failure::target(error));
        match target {
            Some(target) if e.leftover.is_none() => Ok(Outcome::Exists {
                source: self.source,
                target,
            }),
            _ => Err(e),
        }
    }

    /// Writes over the file `to`. The host may be this very machine and `to` another
    /// name of the source, so the old contents must never be cut off before the end:
    /// then the file is only rewritten with its own bytes.
    fn in_place(mut self, to: &FsPath) -> Result<Outcome, CopyError> {
        let mut reader = BufReader::with_capacity(BLOCK, self.src.reader(self.from)?);
        if self.seen.is_some() {
            match find(self.dst, to)? {
                Some(target) if !agreed(&self.seen, &target) => {
                    let source = self.source;
                    return Ok(Outcome::Exists { source, target });
                }
                Some(_) => {}
                None => {
                    drop(reader);
                    return self.through_temporary(to, None);
                }
            }
        }
        let writer = self.dst.writer(to, WriteHow::Overwrite)?;
        let least = self.source.size;
        transfer(&mut reader, writer, &mut self.ctl, least).map_err(|f| f.error)?;
        drop(reader);
        // The data is already in place: nothing is an error any more.
        let warning = match apply_attrs(self.dst, to, None, self.source.mtime) {
            Ok(warning) => warning,
            Err(e) => Some(tr!(cp_time_not_set, e)),
        };
        // After that, because both may be the same file.
        let changed = match self.check_source() {
            Ok((_, changed)) => changed,
            Err(e) => Some(e.to_string()),
        };
        Ok(Outcome::Done {
            warning: joined(changed.into_iter().chain(warning)),
        })
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::files::local::LocalFs;
    use crate::files::testing::{Faults, FaultyFs};
    use std::ffi::OsStr;
    use std::io::{Read, Write};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    const OLD: &[u8] = b"the old contents";

    /// A source file `from` in one folder and a name `to` in another.
    struct Setup {
        _dirs: [tempfile::TempDir; 2],
        src: FaultyFs,
        dst: FaultyFs,
        from: FsPath,
        folder: FsPath,
        to: FsPath,
        data: Vec<u8>,
    }

    fn os(p: &FsPath) -> &Path {
        Path::new(OsStr::from_bytes(&p.0))
    }

    fn put(p: &FsPath, data: &[u8], mode: u32) {
        let mut fs = LocalFs;
        let mut w = fs.writer(p, WriteHow::CreateNew).unwrap();
        w.write_all(data).unwrap();
        w.finish().unwrap();
        fs.set_attrs(p, Some(mode), Some(1_500_000_000)).unwrap();
    }

    fn get(p: &FsPath) -> Vec<u8> {
        let mut out = Vec::new();
        LocalFs.reader(p).unwrap().read_to_end(&mut out).unwrap();
        out
    }

    fn mode(p: &FsPath) -> u32 {
        LocalFs.stat(p).unwrap().mode.unwrap()
    }

    fn symlink(to: &FsPath, at: &FsPath) {
        std::os::unix::fs::symlink(os(to), os(at)).unwrap();
    }

    fn setup() -> Setup {
        let dirs = [(); 2].map(|()| tempfile::tempdir().unwrap());
        let [a, b] = [&dirs[0], &dirs[1]].map(|d| {
            let path = d.path().as_os_str().as_bytes().to_vec();
            LocalFs.realpath(&FsPath(path)).unwrap()
        });
        let data: Vec<u8> = (0..300_000u32).map(|i| (i / 7) as u8).collect();
        let from = a.join(b"source");
        put(&from, &data, 0o755);
        Setup {
            _dirs: dirs,
            src: FaultyFs::new(LocalFs),
            dst: FaultyFs::new(LocalFs),
            from,
            to: b.join(b"target"),
            folder: b,
            data,
        }
    }

    /// With `target` already there, mode 0640.
    fn setup_old() -> Setup {
        let s = setup();
        put(&s.to, OLD, 0o640);
        s
    }

    impl Setup {
        fn copy(&mut self, how: How) -> Result<Outcome, CopyError> {
            self.copy_with(how, &AtomicBool::new(false), |_| {})
        }

        fn copy_with(
            &mut self,
            how: How,
            cancel: &AtomicBool,
            mut progress: impl FnMut(u64),
        ) -> Result<Outcome, CopyError> {
            let ctl = Ctl {
                cancel,
                progress: &mut progress,
            };
            let (src, dst) = (&mut self.src, &mut self.dst);
            copy_file(src, &self.from, dst, &self.to, how, ctl)
        }

        fn names(&self) -> Vec<Vec<u8>> {
            let list = LocalFs.list(&self.folder).unwrap();
            let mut names: Vec<_> = list.into_iter().map(|e| e.name).collect();
            names.sort();
            names
        }

        /// The old file is as it was and there is nothing else.
        fn assert_untouched(&self) {
            assert_eq!(self.names(), [b"target".to_vec()]);
            assert_eq!(get(&self.to), OLD);
            let meta = LocalFs.stat(&self.to).unwrap();
            assert_eq!((meta.mode, meta.mtime), (Some(0o640), Some(1_500_000_000)));
        }

        fn assert_copied(&self) {
            assert_eq!(self.names(), [b"target".to_vec()]);
            assert!(get(&self.to) == self.data);
        }
    }

    const DONE: Result<Outcome, CopyError> = Ok(Outcome::Done { warning: None });

    fn failed(error: FsError) -> Result<Outcome, CopyError> {
        Err(CopyError {
            error,
            leftover: None,
        })
    }

    fn full() -> FsError {
        FsError::Other("no space left".into())
    }

    fn gone() -> FsError {
        FsError::Disconnected("test".into())
    }

    fn warning(outcome: Result<Outcome, CopyError>) -> String {
        match outcome {
            Ok(Outcome::Done { warning: Some(w) }) => w,
            other => panic!("{other:?}"),
        }
    }

    fn message(outcome: Result<Outcome, CopyError>) -> String {
        match outcome {
            Err(CopyError {
                error: FsError::Other(e),
                leftover: None,
            }) => e,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn new_file_keeps_mode_and_mtime() {
        for how in [How::Ask, How::Replace(None), How::InPlace(None)] {
            let mut s = setup();
            LocalFs
                .set_attrs(&s.from, Some(0o4755), Some(1_600_000_000))
                .unwrap();
            let mut last = 0;
            let done = s.copy_with(how, &AtomicBool::new(false), |n| {
                assert!(n > last, "progress is the total so far");
                last = n;
            });
            assert_eq!(done, DONE);
            assert_eq!(last, s.data.len() as u64);
            s.assert_copied();
            let meta = LocalFs.stat(&s.to).unwrap();
            assert_eq!((meta.mode, meta.mtime), (Some(0o755), Some(1_600_000_000)));
        }
    }

    #[test]
    fn empty_file() {
        let mut s = setup();
        LocalFs.remove(&s.from).unwrap();
        put(&s.from, b"", 0o600);
        s.data.clear();
        assert_eq!(s.copy(How::Ask), DONE);
        s.assert_copied();
    }

    #[test]
    fn ask_returns_exists_without_writing() {
        let mut s = setup_old();
        let source = LocalFs.stat(&s.from).unwrap();
        let target = LocalFs.stat(&s.to).unwrap();
        s.dst.faults().deny_create = true;
        let outcome = s.copy_with(How::Ask, &AtomicBool::new(false), |_| panic!("copied"));
        assert_eq!(outcome, Ok(Outcome::Exists { source, target }));
        s.assert_untouched();
    }

    #[test]
    fn replace_keeps_target_mode() {
        for no_atomic_replace in [false, true] {
            let mut s = setup_old();
            LocalFs
                .set_attrs(&s.from, Some(0o600), Some(1_600_000_000))
                .unwrap();
            s.dst.faults().no_atomic_replace = no_atomic_replace;
            assert_eq!(s.copy(How::Replace(None)), DONE);
            s.assert_copied();
            let meta = LocalFs.stat(&s.to).unwrap();
            assert_eq!((meta.mode, meta.mtime), (Some(0o640), Some(1_600_000_000)));
        }
    }

    #[test]
    fn replace_drops_setuid_of_the_target() {
        for special in [0o4000, 0o2000, 0o1000] {
            let mut s = setup_old();
            LocalFs
                .set_attrs(&s.to, Some(special | 0o750), None)
                .unwrap();
            let text = warning(s.copy(How::Replace(None)));
            assert_eq!(text, tr!(cp_special_bits));
            s.assert_copied();
            assert_eq!(mode(&s.to), 0o750);
        }
        // Together with another warning.
        let mut s = setup_old();
        LocalFs.set_attrs(&s.to, Some(0o4750), None).unwrap();
        s.dst.faults().fail_attrs = Some(FsError::Denied);
        let text = warning(s.copy(How::Replace(None)));
        assert!(text.starts_with("modification time not set"));
        assert!(text.ends_with(&format!("; {}", tr!(cp_special_bits))));
    }

    #[test]
    fn temporary_created_by_a_failed_request_is_reported() {
        // First the file with the data, then the one that shows the owner.
        for mut s in [setup(), setup_old()] {
            s.dst.faults().create_then_fail = true;
            let before = s.names();
            let e = s.copy(How::Replace(None)).unwrap_err();
            assert_eq!(e.error, FsError::Exists);
            let mut names = s.names();
            names.retain(|n| !before.contains(n));
            assert_eq!(names, [e.leftover.unwrap().file_name().to_vec()]);
        }
    }

    #[test]
    fn replace_through_symlink() {
        for how in [How::Replace(None), How::InPlace(None)] {
            let mut s = setup();
            let sub = s.folder.join(b"sub");
            let real = sub.join(b"real");
            LocalFs.mkdir(&sub, None).unwrap();
            put(&real, OLD, 0o640);
            symlink(&real, &s.to);
            // The question is about the file, not about the link.
            let target = LocalFs.stat(&real).unwrap();
            let source = LocalFs.stat(&s.from).unwrap();
            assert_eq!(s.copy(How::Ask), Ok(Outcome::Exists { source, target }));

            assert_eq!(s.copy(how), DONE);
            assert_eq!(LocalFs.lstat(&s.to).unwrap().kind, Kind::Symlink);
            assert_eq!(LocalFs.lstat(&real).unwrap().kind, Kind::File);
            assert!(get(&real) == s.data);
            assert_eq!(mode(&real), 0o640);
            assert_eq!(s.names(), [b"sub".to_vec(), b"target".to_vec()]);
            assert_eq!(LocalFs.list(&sub).unwrap().len(), 1);
        }
    }

    #[test]
    fn broken_link_is_a_taken_name() {
        let mut s = setup();
        let nowhere = s.folder.join(b"nowhere");
        symlink(&nowhere, &s.to);
        match s.copy(How::Ask) {
            Ok(Outcome::Exists { target, .. }) => assert_eq!(target.kind, Kind::Symlink),
            other => panic!("{other:?}"),
        }
        message(s.copy(How::InPlace(None)));
        s.dst.faults().deny_create = true;
        assert_eq!(s.copy(How::Replace(None)), failed(FsError::Denied));
        assert_eq!(s.names(), [b"target".to_vec()]);
        assert_eq!(LocalFs.lstat(&s.to).unwrap().kind, Kind::Symlink);

        s.dst.faults().deny_create = false;
        assert_eq!(s.copy(How::Replace(None)), DONE);
        assert_eq!(LocalFs.lstat(&s.to).unwrap().kind, Kind::File);
        s.assert_copied();
        assert_eq!(mode(&s.to), 0o755);
    }

    #[test]
    fn link_loop_is_not_replaced() {
        let mut s = setup();
        symlink(&s.to, &s.to);
        message(s.copy(How::Replace(None)));
        assert_eq!(LocalFs.lstat(&s.to).unwrap().kind, Kind::Symlink);
        assert_eq!(s.names(), [b"target".to_vec()]);
    }

    #[test]
    fn disk_full_keeps_old_file() {
        for how in [How::Ask, How::Replace(None)] {
            let mut s = setup_old();
            if how == How::Ask {
                LocalFs.remove(&s.to).unwrap();
            }
            s.dst.faults().fail_write_after = Some((100 * 1024, full()));
            assert_eq!(s.copy(how.clone()), failed(full()));
            match how {
                How::Ask => assert!(s.names().is_empty()),
                _ => s.assert_untouched(),
            }
        }
    }

    #[test]
    fn read_error_keeps_old_file() {
        // Losing the source is no reason to leave a temporary at the target.
        for error in [full(), gone()] {
            let mut s = setup_old();
            s.src.faults().fail_read_after = Some((100 * 1024, error.clone()));
            assert_eq!(s.copy(How::Replace(None)), failed(error));
            s.assert_untouched();
        }
    }

    #[test]
    fn cancel_keeps_old_file() {
        // The last value comes with the last block: nothing is left to transfer.
        for at in [1, 300_000] {
            let mut s = setup_old();
            let cancel = AtomicBool::new(false);
            let outcome = s.copy_with(How::Replace(None), &cancel, |n| {
                if n >= at {
                    cancel.store(true, Ordering::Relaxed);
                }
            });
            assert_eq!(outcome, failed(FsError::Cancelled));
            s.assert_untouched();
        }
    }

    #[test]
    fn cancelled_before_the_start() {
        for how in [How::Replace(None), How::InPlace(None)] {
            let mut s = setup_old();
            let outcome = s.copy_with(how, &AtomicBool::new(true), |_| panic!("copied"));
            assert_eq!(outcome, failed(FsError::Cancelled));
            s.assert_untouched();
        }
    }

    #[test]
    fn target_appears_during_copy() {
        for how in [How::Ask, How::Replace(None)] {
            let mut s = setup();
            let to = s.to.clone();
            let mut appeared = false;
            let outcome = s.copy_with(how, &AtomicBool::new(false), |_| {
                if !std::mem::replace(&mut appeared, true) {
                    put(&to, OLD, 0o640);
                }
            });
            let source = LocalFs.stat(&s.from).unwrap();
            let target = LocalFs.stat(&s.to).unwrap();
            assert_eq!(outcome, Ok(Outcome::Exists { source, target }));
            s.assert_untouched();
        }
    }

    /// What a question about the target shows.
    fn seen(s: &Setup) -> Option<Meta> {
        Some(LocalFs.stat(&s.to).unwrap())
    }

    /// Changes the target the way another program would.
    fn rewrite(p: &FsPath, data: &[u8], mtime: i64) {
        std::fs::write(os(p), data).unwrap();
        LocalFs.set_attrs(p, None, Some(mtime)).unwrap();
    }

    const HOWS: [fn(Option<Meta>) -> How; 2] = [How::Replace, How::InPlace];

    #[test]
    fn only_the_version_seen_is_overwritten() {
        let same_size = [b'x'; OLD.len()];
        for how in HOWS {
            for (data, mtime) in [(&b"longer or shorter"[..], 1_500_000_000), (&same_size, 7)] {
                let mut s = setup_old();
                let how = how(seen(&s));
                rewrite(&s.to, data, mtime);
                let outcome = s.copy_with(how, &AtomicBool::new(false), |_| panic!("copied"));
                let source = LocalFs.stat(&s.from).unwrap();
                let target = LocalFs.stat(&s.to).unwrap();
                assert_eq!(outcome, Ok(Outcome::Exists { source, target }));
                assert_eq!(get(&s.to), data);
                assert_eq!(s.names(), [b"target".to_vec()]);
            }
            let mut s = setup_old();
            let how = how(seen(&s));
            assert_eq!(s.copy(how), DONE);
            s.assert_copied();
        }
    }

    #[test]
    fn target_changes_during_copy() {
        for no_atomic_replace in [false, true] {
            let mut s = setup_old();
            s.dst.faults().no_atomic_replace = no_atomic_replace;
            let how = How::Replace(seen(&s));
            let to = s.to.clone();
            let outcome = s.copy_with(how, &AtomicBool::new(false), |_| {
                rewrite(&to, b"changed", 7);
            });
            let source = LocalFs.stat(&s.from).unwrap();
            let target = LocalFs.stat(&s.to).unwrap();
            assert_eq!(outcome, Ok(Outcome::Exists { source, target }));
            assert_eq!(get(&s.to), b"changed");
            assert_eq!(s.names(), [b"target".to_vec()]);
        }
    }

    #[test]
    fn vanished_target_is_no_conflict() {
        for how in HOWS {
            let mut s = setup_old();
            let how = how(seen(&s));
            LocalFs.remove(&s.to).unwrap();
            assert_eq!(s.copy(how), DONE);
            s.assert_copied();
        }
        let mut s = setup_old();
        let how = How::Replace(seen(&s));
        let to = s.to.clone();
        let outcome = s.copy_with(how, &AtomicBool::new(false), |_| {
            let _ = LocalFs.remove(&to);
        });
        assert_eq!(outcome, DONE);
        s.assert_copied();
    }

    #[test]
    fn target_changes_right_before_writing_in_place() {
        for vanishes in [false, true] {
            let mut s = setup_old();
            let how = How::InPlace(seen(&s));
            let to = s.to.clone();
            let mut first = true;
            // After the first look at the target.
            s.src.faults().before_reader = Some(Box::new(move || {
                match (std::mem::replace(&mut first, false), vanishes) {
                    (true, true) => LocalFs.remove(&to).unwrap(),
                    (true, false) => rewrite(&to, b"changed", 7),
                    (false, _) => {}
                }
            }));
            let outcome = s.copy(how);
            if vanishes {
                assert_eq!(outcome, DONE);
                s.assert_copied();
                continue;
            }
            assert!(matches!(outcome, Ok(Outcome::Exists { target, .. }) if target.size == 7));
            assert_eq!(get(&s.to), b"changed");
            assert_eq!(s.names(), [b"target".to_vec()]);
        }
    }

    #[test]
    fn newcomer_after_the_seen_version_vanished() {
        for at_the_last_moment in [false, true] {
            let mut s = setup_old();
            let how = How::Replace(seen(&s));
            let to = s.to.clone();
            if at_the_last_moment {
                let to = to.clone();
                let appear = move || rewrite(&to, b"newcomer", 7);
                s.dst.faults().before_rename = Some(Box::new(appear));
            }
            let outcome = s.copy_with(how, &AtomicBool::new(false), |_| {
                let _ = LocalFs.remove(&to);
                if !at_the_last_moment {
                    rewrite(&to, b"newcomer", 7);
                }
            });
            assert!(matches!(outcome, Ok(Outcome::Exists { target, .. }) if target.size == 8));
            assert_eq!(get(&s.to), b"newcomer");
            assert_eq!(s.names(), [b"target".to_vec()]);
        }
    }

    #[test]
    fn version_seen_through_a_link() {
        for how in HOWS {
            let mut s = setup_old();
            let file = s.folder.join(b"file");
            LocalFs.rename_new(&s.to, &file).unwrap();
            symlink(&file, &s.to);
            let agreed = seen(&s);
            assert_eq!(s.copy(how(agreed.clone())), DONE);
            assert_eq!(LocalFs.lstat(&s.to).unwrap().kind, Kind::Symlink);
            assert!(get(&file) == s.data);
            // The file is another now, the link is as it was.
            assert!(matches!(s.copy(how(agreed)), Ok(Outcome::Exists { .. })));
        }
    }

    #[test]
    fn unwritable_folder_asks() {
        let mut s = setup_old();
        s.dst.faults().deny_create = true;
        let asks = Ok(Outcome::NeedsInPlace(InPlaceWhy::FolderNotWritable));
        assert_eq!(s.copy(How::Replace(None)), asks);
        s.assert_untouched();
        // There is nothing to write over.
        LocalFs.remove(&s.to).unwrap();
        assert_eq!(s.copy(How::Replace(None)), failed(FsError::Denied));
        assert!(s.names().is_empty());
    }

    #[test]
    fn foreign_owner_asks() {
        let mut s = setup_old();
        let (user, group) = LocalFs.stat(&s.to).unwrap().owner.unwrap();
        for owner in [(user + 1, group), (user, group + 1)] {
            s.dst.faults().owner_override = Some(owner);
            let outcome = s.copy_with(How::Replace(None), &AtomicBool::new(false), |_| {
                panic!("copied")
            });
            let asks = Ok(Outcome::NeedsInPlace(InPlaceWhy::OwnerChanges));
            assert_eq!(outcome, asks);
            s.assert_untouched();
        }
    }

    #[test]
    fn in_place_writes() {
        let mut s = setup_old();
        *s.dst.faults() = Faults {
            deny_create: true,
            fail_rename: true,
            deny_remove: Some(Vec::new()),
            ..Faults::default()
        };
        LocalFs
            .set_attrs(&s.from, None, Some(1_600_000_000))
            .unwrap();
        assert_eq!(s.copy(How::InPlace(None)), DONE);
        s.assert_copied();
        let meta = LocalFs.stat(&s.to).unwrap();
        assert_eq!((meta.mode, meta.mtime), (Some(0o640), Some(1_600_000_000)));
    }

    #[test]
    fn in_place_with_an_unreadable_source() {
        let mut s = setup_old();
        s.src.faults().fail_read_after = Some((0, full()));
        assert_eq!(s.copy(How::InPlace(None)), failed(full()));
        s.assert_untouched();
    }

    #[test]
    fn in_place_leaves_no_tail() {
        let mut s = setup();
        put(&s.to, &[1; 500_000], 0o640);
        assert_eq!(s.copy(How::InPlace(None)), DONE);
        s.assert_copied();
    }

    /// Copies the source onto itself under other names.
    fn onto_itself(mut s: Setup) {
        let (hard, soft) = (s.folder.join(b"hard"), s.folder.join(b"soft"));
        std::fs::hard_link(os(&s.from), os(&hard)).unwrap();
        symlink(&s.from, &soft);
        for to in [hard, soft, s.from.clone()] {
            s.to = to;
            for how in [How::InPlace(None), How::Replace(None)] {
                assert_eq!(s.copy(how), DONE);
                assert!(get(&s.from) == s.data && get(&s.to) == s.data);
            }
        }
    }

    #[test]
    fn onto_itself_locally() {
        // Stopping halfway does no harm either.
        let mut s = setup();
        s.to = s.folder.join(b"hard");
        std::fs::hard_link(os(&s.from), os(&s.to)).unwrap();
        s.dst.faults().fail_write_after = Some((100 * 1024, full()));
        assert_eq!(s.copy(How::InPlace(None)), failed(full()));
        assert!(get(&s.from) == s.data);
        onto_itself(setup());
    }

    #[test]
    fn onto_itself_through_a_server() {
        for upload in [true, false] {
            let Some(s) = with_server(upload) else {
                return;
            };
            onto_itself(s);
        }
    }

    #[test]
    fn non_atomic_replace_failure() {
        let mut s = setup_old();
        *s.dst.faults() = Faults {
            no_atomic_replace: true,
            fail_rename: true,
            ..Faults::default()
        };
        let e = s.copy(How::Replace(None)).unwrap_err();
        let leftover = e.leftover.unwrap();
        assert_eq!(leftover.parent(), Some(s.folder.clone()));
        let name = leftover.file_name();
        assert!(name.starts_with(b".sshelf-") && name.ends_with(b".part"));
        // The old file is gone, so this is all there is.
        assert_eq!(s.names(), [name.to_vec()]);
        assert!(get(&leftover) == s.data);
    }

    /// Removes the temporary file, whatever its name is.
    fn remove_temporaries(folder: &FsPath) {
        for e in LocalFs.list(folder).unwrap() {
            if e.name.ends_with(b".part") {
                LocalFs.remove(&folder.join(&e.name)).unwrap();
            }
        }
    }

    #[test]
    fn vanished_temporary_keeps_old_file() {
        for no_atomic_replace in [true, false] {
            // While its data is written.
            let mut s = setup_old();
            s.dst.faults().no_atomic_replace = no_atomic_replace;
            let folder = s.folder.clone();
            let outcome = s.copy_with(How::Replace(None), &AtomicBool::new(false), |_| {
                remove_temporaries(&folder);
            });
            assert_eq!(outcome, failed(FsError::NotFound));
            s.assert_untouched();
            // At the last moment.
            let mut s = setup_old();
            s.dst.faults().no_atomic_replace = no_atomic_replace;
            s.dst.faults().before_replace = Some(Box::new(|temp| LocalFs.remove(temp).unwrap()));
            assert_eq!(s.copy(How::Replace(None)), failed(FsError::NotFound));
            s.assert_untouched();
        }
        // Without an old file.
        let mut s = setup();
        let folder = s.folder.clone();
        let outcome = s.copy_with(How::Ask, &AtomicBool::new(false), |_| {
            remove_temporaries(&folder);
        });
        assert_eq!(outcome, failed(FsError::NotFound));
        assert!(s.names().is_empty());
    }

    #[test]
    fn changed_temporary_keeps_old_file() {
        let shorten = |temp: &FsPath| {
            let file = std::fs::OpenOptions::new().write(true).open(os(temp));
            file.unwrap().set_len(299_999).unwrap();
        };
        let turn_into_a_link = |temp: &FsPath| {
            LocalFs.remove(temp).unwrap();
            symlink(temp, temp);
        };
        let changes: [fn(&FsPath); 2] = [shorten, turn_into_a_link];
        for change in changes {
            let mut s = setup_old();
            *s.dst.faults() = Faults {
                no_atomic_replace: true,
                before_replace: Some(Box::new(change)),
                ..Faults::default()
            };
            assert_eq!(message(s.copy(How::Replace(None))), tr!(cp_temp_changed));
            s.assert_untouched();
        }
    }

    /// The old file is gone by then, but there is nothing to tell about either.
    #[test]
    fn leftover_that_does_not_exist_is_not_named() {
        let mut s = setup_old();
        let folder = s.folder.clone();
        *s.dst.faults() = Faults {
            no_atomic_replace: true,
            before_rename: Some(Box::new(move || remove_temporaries(&folder))),
            ..Faults::default()
        };
        assert_eq!(s.copy(How::Replace(None)), failed(FsError::NotFound));
    }

    #[test]
    fn failed_rename_keeps_old_file() {
        for how in [How::Ask, How::Replace(None)] {
            let mut s = setup_old();
            if how == How::Ask {
                LocalFs.remove(&s.to).unwrap();
            }
            s.dst.faults().fail_rename = true;
            message(s.copy(how.clone()));
            match how {
                How::Ask => assert!(s.names().is_empty()),
                _ => s.assert_untouched(),
            }
        }
    }

    #[test]
    fn cancelled_before_the_rename() {
        let mut s = setup();
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        s.dst.faults().cancel_on_finish = Some(cancel.clone());
        let outcome = s.copy_with(How::Ask, &cancel, |_| {});
        assert_eq!(outcome, failed(FsError::Cancelled));
        assert!(s.names().is_empty());
    }

    #[test]
    fn unknown_mode() {
        let mut s = setup();
        s.src.faults().hide_mode = true;
        assert_eq!(s.copy(How::Ask), DONE);
        assert_eq!(mode(&s.to), 0o644);
        LocalFs.set_attrs(&s.to, Some(0o640), None).unwrap();
        assert_eq!(s.copy(How::Replace(None)), DONE);
        assert_eq!(mode(&s.to), 0o640);
    }

    #[test]
    fn target_that_cannot_be_removed_stays() {
        let mut s = setup_old();
        *s.dst.faults() = Faults {
            no_atomic_replace: true,
            deny_remove: Some(b"target".to_vec()),
            ..Faults::default()
        };
        assert_eq!(s.copy(How::Replace(None)), failed(FsError::Denied));
        s.assert_untouched();
    }

    #[test]
    fn temporary_that_cannot_be_removed_is_reported() {
        let mut s = setup();
        *s.dst.faults() = Faults {
            fail_write_after: Some((100 * 1024, full())),
            deny_remove: Some(b".part".to_vec()),
            ..Faults::default()
        };
        let e = s.copy(How::Ask).unwrap_err();
        assert_eq!(e.error, full());
        assert_eq!(s.names(), [e.leftover.unwrap().file_name().to_vec()]);
        // The one that shows who will own the new file.
        let mut s = setup_old();
        s.dst.faults().deny_remove = Some(b".part".to_vec());
        let e = s.copy(How::Replace(None)).unwrap_err();
        assert!(LocalFs.lstat(&e.leftover.unwrap()).is_ok());
        assert_eq!(s.names().len(), 2);
        assert_eq!(get(&s.to), OLD);
    }

    #[test]
    fn file_over_folder() {
        for (how, linked) in [
            (How::Ask, false),
            (How::Replace(None), false),
            (How::InPlace(None), false),
            (How::Replace(None), true),
            (How::InPlace(None), true),
        ] {
            let mut s = setup();
            let dir = if linked {
                s.folder.join(b"dir")
            } else {
                s.to.clone()
            };
            LocalFs.mkdir(&dir, None).unwrap();
            put(&dir.join(b"x"), OLD, 0o600);
            if linked {
                symlink(&dir, &s.to);
            }
            match s.copy(how) {
                Ok(Outcome::Exists { target, .. }) => assert_eq!(target.kind, Kind::Dir),
                other => panic!("{other:?}"),
            }
            assert_eq!(get(&s.to.join(b"x")), OLD);
            assert_eq!(s.names().len(), 1 + usize::from(linked));
        }
    }

    #[test]
    fn special_files_are_refused() {
        // As a source it could block forever, and a unit linked to `/dev/null`
        // must not turn `/dev/null` into a file.
        let s = setup_old();
        let socket = s.folder.join(b"s");
        let _listener = std::os::unix::net::UnixListener::bind(os(&socket)).unwrap();
        let link = s.folder.join(b"link");
        symlink(&socket, &link);
        let mut s = Setup { to: link, ..s };
        for how in [How::Replace(None), How::InPlace(None)] {
            assert!(message(s.copy(how)).contains("not a regular file"));
        }
        s.to = s.folder.join(b"target");
        for from in [socket.clone(), s.folder.clone()] {
            s.from = from;
            assert!(message(s.copy(How::Replace(None))).contains("not a regular file"));
        }
        assert_eq!(LocalFs.lstat(&socket).unwrap().kind, Kind::Other);
        assert_eq!(get(&s.to), OLD);
        assert_eq!(s.names().len(), 3);
    }

    #[test]
    fn missing_source() {
        for how in [How::Replace(None), How::InPlace(None)] {
            let mut s = setup_old();
            LocalFs.remove(&s.from).unwrap();
            assert_eq!(s.copy(how), failed(FsError::NotFound));
            s.assert_untouched();
        }
    }

    /// Resizes the source to `len` once `at` bytes are copied.
    fn copy_resizing(s: &mut Setup, how: How, at: u64, len: u64) -> Result<Outcome, CopyError> {
        let from = s.from.clone();
        s.copy_with(how, &AtomicBool::new(false), |n| {
            if n == at {
                let file = std::fs::OpenOptions::new()
                    .write(true)
                    .open(os(&from))
                    .unwrap();
                file.set_len(len).unwrap();
            }
        })
    }

    #[test]
    fn truncated_source() {
        let block = BLOCK as u64;
        // What was copied is not the file, neither the old one nor the new one.
        let mut s = setup_old();
        message(copy_resizing(&mut s, How::Replace(None), 2 * block, 10));
        s.assert_untouched();
        // This is all of the shorter file.
        let mut s = setup_old();
        let outcome = copy_resizing(&mut s, How::Replace(None), 2 * block, 2 * block);
        assert_eq!(warning(outcome), tr!(cp_source_changed));
        assert!(get(&s.to) == s.data[..2 * BLOCK]);
        // A log that is being written to.
        for how in [How::Replace(None), How::InPlace(None)] {
            let mut s = setup_old();
            let outcome = copy_resizing(&mut s, how, 2 * block, 400_000);
            assert_eq!(warning(outcome), tr!(cp_source_changed));
            assert_eq!(get(&s.to).len(), 400_000);
        }
        // In place it is always an error, and the old tail stays.
        for len in [10, 2 * block] {
            let mut s = setup();
            put(&s.to, &[1; 500_000], 0o640);
            message(copy_resizing(&mut s, How::InPlace(None), 2 * block, len));
            assert_eq!(get(&s.to).len(), 500_000);
        }
    }

    #[test]
    fn source_rewritten_during_the_copy() {
        let size = 300_000;
        for how in [How::Ask, How::Replace(None), How::InPlace(None)] {
            // The time stays in the second one, the size in the first.
            for (len, mtime) in [(size, 1_600_000_000), (size + 7, 1_500_000_000)] {
                let mut s = match how {
                    How::Ask => setup(),
                    _ => setup_old(),
                };
                let from = s.from.clone();
                let mut first = true;
                let outcome = s.copy_with(how.clone(), &AtomicBool::new(false), |_| {
                    if std::mem::replace(&mut first, false) {
                        rewrite(&from, &vec![b'n'; len], mtime);
                    }
                });
                assert_eq!(warning(outcome), tr!(cp_source_changed));
                assert_eq!(s.names(), [b"target".to_vec()]);
                assert_eq!(get(&s.to).len(), len);
            }
        }
    }

    #[test]
    fn source_removed_during_the_copy() {
        for how in [How::Replace(None), How::InPlace(None)] {
            let mut s = setup_old();
            let from = s.from.clone();
            let outcome = s.copy_with(how, &AtomicBool::new(false), |_| {
                let _ = LocalFs.remove(&from);
            });
            assert_eq!(warning(outcome), tr!(cp_source_changed));
            s.assert_copied();
        }
    }

    #[test]
    fn disconnected_target() {
        let calls = |s: &Setup| s.dst.faults().calls_when_disconnected;
        for how in [How::Replace(None), How::InPlace(None)] {
            let mut s = setup_old();
            s.dst.faults().fail_write_after = Some((100 * 1024, gone()));
            let e = s.copy(how.clone()).unwrap_err();
            assert_eq!((e.error, calls(&s)), (gone(), 0));
            if how == How::Replace(None) {
                assert!(LocalFs.lstat(&e.leftover.unwrap()).is_ok());
                assert_eq!(get(&s.to), OLD);
            } else {
                assert_eq!(e.leftover, None);
            }
        }
        let mut s = setup_old();
        s.dst.faults().fail_attrs = Some(gone());
        let e = s.copy(How::Replace(None)).unwrap_err();
        assert_eq!((e.error, calls(&s)), (gone(), 0));
        assert!(get(&e.leftover.unwrap()) == s.data);
        assert_eq!(get(&s.to), OLD);
    }

    #[test]
    fn failed_attributes_are_a_warning() {
        let mut s = setup_old();
        s.dst.faults().fail_attrs = Some(FsError::Denied);
        let text = warning(s.copy(How::Replace(None)));
        assert!(text.contains("permissions") && text.contains("time"));
        s.assert_copied();
        let text = warning(s.copy(How::InPlace(None)));
        assert!(!text.contains("permissions") && text.contains("time"));
        // Everything is written by then.
        s.dst.faults().fail_attrs = Some(gone());
        assert!(warning(s.copy(How::InPlace(None))).contains("time"));
        s.assert_copied();
    }

    // Against a real `sftp-server`.

    fn with_server(upload: bool) -> Option<Setup> {
        let server = FaultyFs::new(crate::sftp::client::test_server()?);
        let mut s = setup();
        s.data = (0..3_000_000u32).map(|i| (i / 7) as u8).collect();
        LocalFs.remove(&s.from).unwrap();
        put(&s.from, &s.data, 0o751);
        match upload {
            true => s.dst = server,
            false => s.src = server,
        }
        Some(s)
    }

    fn there_and_over(mut s: Setup) {
        assert_eq!(s.copy(How::Ask), DONE);
        s.assert_copied();
        let meta = LocalFs.stat(&s.to).unwrap();
        assert_eq!((meta.mode, meta.mtime), (Some(0o751), Some(1_500_000_000)));

        LocalFs.remove(&s.to).unwrap();
        let real = s.folder.join(b"real");
        put(&real, OLD, 0o640);
        symlink(&real, &s.to);
        assert!(matches!(s.copy(How::Ask), Ok(Outcome::Exists { .. })));
        for how in [How::Replace(None), How::InPlace(None)] {
            assert_eq!(s.copy(how), DONE);
            assert!(get(&real) == s.data);
            assert_eq!(mode(&real), 0o640);
            assert_eq!(s.names(), [b"real".to_vec(), b"target".to_vec()]);
            LocalFs.remove(&real).unwrap();
            put(&real, OLD, 0o640);
        }

        // A longer file.
        LocalFs.remove(&real).unwrap();
        put(&real, &vec![1; s.data.len() + 100_000], 0o640);
        assert_eq!(s.copy(How::InPlace(None)), DONE);
        assert!(get(&real) == s.data);
        LocalFs.remove(&real).unwrap();
        put(&real, OLD, 0o640);

        let cancel = AtomicBool::new(false);
        let outcome = s.copy_with(How::Replace(None), &cancel, |n| {
            cancel.store(n > 1 << 20, Ordering::Relaxed);
        });
        assert_eq!(outcome, failed(FsError::Cancelled));
        assert_eq!(get(&real), OLD);
        assert_eq!(s.names(), [b"real".to_vec(), b"target".to_vec()]);
        // The connection is still in step.
        assert_eq!(s.copy(How::Replace(None)), DONE);
        assert!(get(&real) == s.data);
    }

    #[test]
    fn upload() {
        let Some(s) = with_server(true) else {
            return;
        };
        there_and_over(s);
    }

    #[test]
    fn download() {
        let Some(s) = with_server(false) else {
            return;
        };
        there_and_over(s);
    }

    #[test]
    fn time_the_protocol_cannot_hold() {
        let Some(mut s) = with_server(true) else {
            return;
        };
        LocalFs.set_attrs(&s.from, None, Some(-5)).unwrap();
        let text = warning(s.copy(How::Ask));
        assert!(text.contains("time") && !text.contains("permissions"));
        s.assert_copied();
        assert_eq!(mode(&s.to), 0o751);
    }
}
