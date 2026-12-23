//! `Fs` over the disk of this machine.

use super::fs::{Entry, FileWriter, Fs, FsError, Kind, Meta, WriteHow};
use super::path::FsPath;
use std::fs::{self, File, FileTimes, Metadata, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub struct LocalFs;

#[cfg(unix)]
fn to_std(p: &FsPath) -> Result<PathBuf, FsError> {
    use std::os::unix::ffi::OsStrExt;
    Ok(std::ffi::OsStr::from_bytes(&p.0).into())
}

#[cfg(not(unix))]
fn to_std(p: &FsPath) -> Result<PathBuf, FsError> {
    String::from_utf8(p.0.clone())
        .map(PathBuf::from)
        .map_err(|_| FsError::Other("file name is not valid UTF-8".into()))
}

#[cfg(unix)]
fn from_std(p: &Path) -> FsPath {
    use std::os::unix::ffi::OsStrExt;
    FsPath(p.as_os_str().as_bytes().to_vec())
}

#[cfg(not(unix))]
fn from_std(p: &Path) -> FsPath {
    let s = p.to_string_lossy();
    // `canonicalize` returns verbatim paths, which do not accept `/`.
    let s = match s.strip_prefix(r"\\?\UNC\") {
        Some(share) => format!(r"\\{share}"),
        None => s.strip_prefix(r"\\?\").unwrap_or(&s).to_string(),
    };
    FsPath(s.replace('\\', "/").into_bytes())
}

fn kind(t: fs::FileType) -> Kind {
    if t.is_symlink() {
        Kind::Symlink
    } else if t.is_dir() {
        Kind::Dir
    } else if t.is_file() {
        Kind::File
    } else {
        Kind::Other
    }
}

fn meta(m: &Metadata) -> Meta {
    #[cfg(unix)]
    let (mode, owner) = {
        use std::os::unix::fs::MetadataExt;
        (Some(m.mode() & 0o7777), Some((m.uid(), m.gid())))
    };
    #[cfg(not(unix))]
    let (mode, owner) = (None, None);
    Meta {
        kind: kind(m.file_type()),
        size: m.len(),
        mtime: m.modified().ok().map(unix_seconds),
        mode,
        owner,
    }
}

fn unix_seconds(t: SystemTime) -> i64 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_secs() as i64,
        // Round down, so that -0.5 s is second -1.
        Err(e) => {
            let d = e.duration();
            -(d.as_secs() as i64) - i64::from(d.subsec_nanos() > 0)
        }
    }
}

fn system_time(secs: i64) -> Option<SystemTime> {
    let d = Duration::from_secs(secs.unsigned_abs());
    if secs < 0 {
        UNIX_EPOCH.checked_sub(d)
    } else {
        UNIX_EPOCH.checked_add(d)
    }
}

fn set_mtime(path: &Path, secs: i64) -> Result<(), FsError> {
    let time = system_time(secs).ok_or_else(|| FsError::Other("time out of range".into()))?;
    // Windows needs write access; Unix lets the owner of a read-only file (or a
    // folder, which cannot be opened for writing) set the time too.
    let file = OpenOptions::new()
        .write(true)
        .open(path)
        .or_else(|_| File::open(path))?;
    file.set_times(FileTimes::new().set_modified(time))?;
    Ok(())
}

/// The second half of a rename by hard link: `to` is linked, and `unlinked` is
/// what removing `from` returned.
fn unlinked_source(from: &Path, to: &Path, unlinked: io::Result<()>) -> Result<(), FsError> {
    let Err(e) = unlinked else {
        return Ok(());
    };
    // Already gone (another process, or NFS repeating an unlink that worked), so
    // `to` may be the last link to the data.
    if e.kind() == io::ErrorKind::NotFound {
        return Ok(());
    }
    match fs::symlink_metadata(from) {
        // Still there: take the new name back.
        Ok(_) => {
            let _ = fs::remove_file(to);
            Err(e.into())
        }
        Err(gone) if gone.kind() == io::ErrorKind::NotFound => Ok(()),
        // Cannot tell: two names are better than none.
        Err(_) => Err(e.into()),
    }
}

struct LocalWriter {
    file: File,
    written: u64,
    /// Whether there may be old contents after the new ones.
    overwrite: bool,
}

impl Write for LocalWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.file.write(buf)?;
        self.written += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

impl FileWriter for LocalWriter {
    fn finish(mut self: Box<Self>) -> Result<(), FsError> {
        // No fsync, as with `cp`: one per file would make a folder of small files
        // crawl. An error that a network filesystem keeps until `close` is lost.
        self.file.flush()?;
        if self.overwrite {
            self.file.set_len(self.written)?;
        }
        Ok(())
    }
}

/// A file in the place of a folder means that the folder is gone, as SFTP servers
/// report it.
fn no_folder(e: io::Error) -> FsError {
    match e.kind() {
        io::ErrorKind::NotADirectory => FsError::NotFound,
        _ => e.into(),
    }
}

impl Fs for LocalFs {
    fn realpath(&mut self, p: &FsPath) -> Result<FsPath, FsError> {
        let path = fs::canonicalize(to_std(p)?).map_err(no_folder)?;
        Ok(from_std(&path))
    }

    fn list(&mut self, p: &FsPath) -> Result<Vec<Entry>, FsError> {
        let mut entries = Vec::new();
        for item in fs::read_dir(to_std(p)?).map_err(no_folder)? {
            let item = item?;
            let meta = match item.metadata() {
                Ok(m) => meta(&m),
                // Removed while we were listing.
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                // A folder that can be read but not entered: names and kinds only.
                Err(_) => Meta {
                    kind: item.file_type().map_or(Kind::Other, kind),
                    size: 0,
                    mtime: None,
                    mode: None,
                    owner: None,
                },
            };
            let target = (meta.kind == Kind::Symlink)
                .then(|| fs::metadata(item.path()).ok())
                .flatten()
                .map(|m| kind(m.file_type()));
            entries.push(Entry {
                name: from_std(Path::new(&item.file_name())).0,
                meta,
                target,
            });
        }
        Ok(entries)
    }

    fn stat(&mut self, p: &FsPath) -> Result<Meta, FsError> {
        Ok(meta(&fs::metadata(to_std(p)?)?))
    }

    fn lstat(&mut self, p: &FsPath) -> Result<Meta, FsError> {
        Ok(meta(&fs::symlink_metadata(to_std(p)?)?))
    }

    fn mkdir(&mut self, p: &FsPath, mode: Option<u32>) -> Result<(), FsError> {
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        if let Some(mode) = mode {
            std::os::unix::fs::DirBuilderExt::mode(&mut builder, mode);
        }
        #[cfg(not(unix))]
        let _ = mode;
        builder.create(to_std(p)?)?;
        Ok(())
    }

    fn rmdir(&mut self, p: &FsPath) -> Result<(), FsError> {
        fs::remove_dir(to_std(p)?)?;
        Ok(())
    }

    fn remove(&mut self, p: &FsPath) -> Result<(), FsError> {
        let path = to_std(p)?;
        // Windows removes a link to a folder the way it removes a folder.
        #[cfg(windows)]
        if std::os::windows::fs::FileTypeExt::is_symlink_dir(
            &fs::symlink_metadata(&path)?.file_type(),
        ) {
            fs::remove_dir(path)?;
            return Ok(());
        }
        fs::remove_file(path)?;
        Ok(())
    }

    fn rename_new(&mut self, from: &FsPath, to: &FsPath) -> Result<(), FsError> {
        let (from, to) = (to_std(from)?, to_std(to)?);
        // A hard link fails if the name is taken, with no window for a race.
        match fs::hard_link(&from, &to) {
            Ok(()) => unlinked_source(&from, &to, fs::remove_file(&from)),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::AlreadyExists | io::ErrorKind::NotFound
                ) =>
            {
                Err(e.into())
            }
            // No hard link to be had: a folder, a filesystem without them, or a
            // refusal (EPERM from fs.protected_hardlinks, `PermissionDenied`).
            // Check, then rename.
            Err(_) => match fs::symlink_metadata(&to) {
                Ok(_) => Err(FsError::Exists),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(fs::rename(from, to)?),
                Err(e) => Err(e.into()),
            },
        }
    }

    fn replace(&mut self, from: &FsPath, to: &FsPath) -> Result<bool, FsError> {
        fs::rename(to_std(from)?, to_std(to)?)?;
        Ok(true)
    }

    fn set_attrs(
        &mut self,
        p: &FsPath,
        mode: Option<u32>,
        mtime: Option<i64>,
    ) -> Result<(), FsError> {
        let path = to_std(p)?;
        // The time first: the new mode may forbid opening the file.
        if let Some(secs) = mtime {
            set_mtime(&path, secs)?;
        }
        #[cfg(unix)]
        if let Some(mode) = mode {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(mode))?;
        }
        #[cfg(not(unix))]
        let _ = mode;
        Ok(())
    }

    fn reader<'a>(&'a mut self, p: &FsPath) -> Result<Box<dyn io::Read + 'a>, FsError> {
        Ok(Box::new(File::open(to_std(p)?)?))
    }

    fn writer<'a>(
        &'a mut self,
        p: &FsPath,
        how: WriteHow,
    ) -> Result<Box<dyn FileWriter + 'a>, FsError> {
        let mut options = OpenOptions::new();
        options.write(true);
        match how {
            // O_EXCL: an existing symlink is an error, not followed.
            WriteHow::CreateNew => {
                options.create_new(true);
                #[cfg(unix)]
                std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
            }
            WriteHow::Overwrite => {}
        }
        Ok(Box::new(LocalWriter {
            file: options.open(to_std(p)?)?,
            written: 0,
            overwrite: how == WriteHow::Overwrite,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    fn setup() -> (tempfile::TempDir, FsPath) {
        let dir = tempfile::tempdir().unwrap();
        let root = LocalFs.realpath(&from_std(dir.path())).unwrap();
        (dir, root)
    }

    fn put(p: &FsPath, data: &[u8]) {
        let mut fs = LocalFs;
        let mut w = fs.writer(p, WriteHow::CreateNew).unwrap();
        w.write_all(data).unwrap();
        w.finish().unwrap();
    }

    fn get(p: &FsPath) -> Vec<u8> {
        let mut out = Vec::new();
        LocalFs.reader(p).unwrap().read_to_end(&mut out).unwrap();
        out
    }

    fn names(p: &FsPath) -> Vec<Vec<u8>> {
        let mut names: Vec<_> = LocalFs
            .list(p)
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        names.sort();
        names
    }

    #[test]
    fn rename_new_never_overwrites() {
        let (_d, root) = setup();
        let (a, b) = (root.join(b"a"), root.join(b"b"));
        put(&a, b"one");
        put(&b, b"two");
        assert_eq!(LocalFs.rename_new(&a, &b), Err(FsError::Exists));
        assert_eq!((get(&a), get(&b)), (b"one".to_vec(), b"two".to_vec()));
    }

    #[test]
    fn rename_new_moves_files_and_folders() {
        let (_d, root) = setup();
        let (a, b) = (root.join(b"a"), root.join(b"b"));
        put(&a, b"one");
        LocalFs.rename_new(&a, &b).unwrap();
        assert_eq!(get(&b), b"one");
        assert_eq!(names(&root), [b"b".to_vec()]);

        let (d, e, f) = (root.join(b"d"), root.join(b"e"), root.join(b"f"));
        LocalFs.mkdir(&d, None).unwrap();
        LocalFs.mkdir(&f, None).unwrap();
        assert_eq!(LocalFs.rename_new(&d, &f), Err(FsError::Exists));
        assert_eq!(LocalFs.rename_new(&d, &b), Err(FsError::Exists));
        LocalFs.rename_new(&d, &e).unwrap();
        assert_eq!(names(&root), [b"b".to_vec(), b"e".to_vec(), b"f".to_vec()]);
        assert_eq!(
            LocalFs.rename_new(&d, &root.join(b"g")),
            Err(FsError::NotFound)
        );
    }

    #[test]
    fn rename_keeps_the_destination_when_the_source_is_already_gone() {
        let (_d, root) = setup();
        let (a, b) = (root.join(b"a"), root.join(b"b"));
        let (from, to) = (to_std(&a).unwrap(), to_std(&b).unwrap());
        let failed = |k: io::ErrorKind| Err(io::Error::from(k));
        put(&b, b"data");

        // `to` may be the last link to the data.
        for k in [io::ErrorKind::NotFound, io::ErrorKind::PermissionDenied] {
            assert_eq!(unlinked_source(&from, &to, failed(k)), Ok(()));
            assert_eq!(get(&b), b"data");
        }
        // A file that took the old name meanwhile is not the source.
        put(&a, b"newcomer");
        let gone = failed(io::ErrorKind::NotFound);
        assert_eq!(unlinked_source(&from, &to, gone), Ok(()));
        assert_eq!(get(&b), b"data");
        // The source is still there: undo the link.
        let denied = failed(io::ErrorKind::PermissionDenied);
        assert_eq!(unlinked_source(&from, &to, denied), Err(FsError::Denied));
        assert_eq!(names(&root), [b"a".to_vec()]);
    }

    #[test]
    fn replace_overwrites() {
        let (_d, root) = setup();
        let (a, b) = (root.join(b"a"), root.join(b"b"));
        put(&a, b"new");
        put(&b, b"old");
        assert_eq!(LocalFs.replace(&a, &b), Ok(true));
        assert_eq!(get(&b), b"new");
        assert_eq!(names(&root), [b"b".to_vec()]);
    }

    #[test]
    fn overwrite_cuts_the_tail_at_the_end() {
        let (_d, root) = setup();
        let a = root.join(b"a");
        put(&a, b"a longer text");
        let mut fs = LocalFs;
        let mut w = fs.writer(&a, WriteHow::Overwrite).unwrap();
        w.write_all(b"short").unwrap();
        assert_eq!(get(&a), b"shortger text");
        w.finish().unwrap();
        assert_eq!(get(&a), b"short");

        let mut w = fs.writer(&a, WriteHow::Overwrite).unwrap();
        w.write_all(b"SH").unwrap();
        drop(w);
        assert_eq!(get(&a), b"SHort");
        let missing = fs.writer(&root.join(b"b"), WriteHow::Overwrite);
        assert!(matches!(missing, Err(FsError::NotFound)));
    }

    #[test]
    fn mkdir_remove_and_errors() {
        let (_d, root) = setup();
        let d = root.join(b"d");
        LocalFs.mkdir(&d, Some(0o700)).unwrap();
        assert_eq!(LocalFs.stat(&d).unwrap().kind, Kind::Dir);
        assert_eq!(LocalFs.mkdir(&d, None), Err(FsError::Exists));
        put(&d.join(b"x"), b"x");
        assert!(LocalFs.rmdir(&d).is_err());
        LocalFs.remove(&d.join(b"x")).unwrap();
        LocalFs.rmdir(&d).unwrap();
        assert_eq!(LocalFs.stat(&d), Err(FsError::NotFound));
        assert_eq!(LocalFs.lstat(&d), Err(FsError::NotFound));
        assert_eq!(LocalFs.remove(&d), Err(FsError::NotFound));
        assert!(matches!(LocalFs.list(&d), Err(FsError::NotFound)));
        assert!(matches!(LocalFs.reader(&d), Err(FsError::NotFound)));
    }

    #[cfg(unix)]
    #[test]
    fn list_reports_links() {
        let (_d, root) = setup();
        let at = |n: &[u8]| to_std(&root.join(n)).unwrap();
        LocalFs.mkdir(&root.join(b"dir"), None).unwrap();
        put(&root.join(b"file"), b"abc");
        std::os::unix::fs::symlink(at(b"dir"), at(b"to_dir")).unwrap();
        std::os::unix::fs::symlink(at(b"file"), at(b"to_file")).unwrap();
        std::os::unix::fs::symlink(at(b"nowhere"), at(b"broken")).unwrap();

        let list = LocalFs.list(&root).unwrap();
        let of = |n: &[u8]| {
            let e = list.iter().find(|e| e.name == n).unwrap();
            (e.meta.kind, e.target)
        };
        assert_eq!(list.len(), 5);
        assert_eq!(of(b"dir"), (Kind::Dir, None));
        assert_eq!(of(b"file"), (Kind::File, None));
        assert_eq!(of(b"to_dir"), (Kind::Symlink, Some(Kind::Dir)));
        assert_eq!(of(b"to_file"), (Kind::Symlink, Some(Kind::File)));
        assert_eq!(of(b"broken"), (Kind::Symlink, None));

        let link = root.join(b"to_file");
        assert_eq!(LocalFs.lstat(&link).unwrap().kind, Kind::Symlink);
        assert_eq!(LocalFs.stat(&link).unwrap().size, 3);
        assert_eq!(LocalFs.realpath(&link).unwrap(), root.join(b"file"));
        // Renaming and removing act on the link, not on what it points to.
        let moved = root.join(b"moved");
        LocalFs.rename_new(&link, &moved).unwrap();
        assert_eq!(LocalFs.lstat(&moved).unwrap().kind, Kind::Symlink);
        LocalFs.remove(&root.join(b"to_dir")).unwrap();
        assert_eq!(LocalFs.stat(&root.join(b"dir")).unwrap().kind, Kind::Dir);
    }

    #[cfg(unix)]
    #[test]
    fn create_new_is_private() {
        let (_d, root) = setup();
        let a = root.join(b"a");
        put(&a, b"x");
        assert_eq!(LocalFs.stat(&a).unwrap().mode, Some(0o600));
        assert!(matches!(
            LocalFs.writer(&a, WriteHow::CreateNew),
            Err(FsError::Exists)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn create_new_never_follows_a_link() {
        let (_d, root) = setup();
        let at = |n: &[u8]| to_std(&root.join(n)).unwrap();
        put(&root.join(b"file"), b"keep");
        std::os::unix::fs::symlink(at(b"file"), at(b"link")).unwrap();
        std::os::unix::fs::symlink(at(b"nowhere"), at(b"broken")).unwrap();
        for name in [&b"link"[..], b"broken"] {
            let p = root.join(name);
            assert!(matches!(
                LocalFs.writer(&p, WriteHow::CreateNew),
                Err(FsError::Exists)
            ));
            assert_eq!(LocalFs.mkdir(&p, None), Err(FsError::Exists));
            assert_eq!(
                LocalFs.rename_new(&root.join(b"file"), &p),
                Err(FsError::Exists)
            );
        }
        assert_eq!(get(&root.join(b"file")), b"keep");
        assert_eq!(LocalFs.stat(&root.join(b"nowhere")), Err(FsError::NotFound));
    }

    #[test]
    fn attrs_roundtrip() {
        let (_d, root) = setup();
        let a = root.join(b"a");
        put(&a, b"x");
        LocalFs
            .set_attrs(&a, Some(0o640), Some(1_600_000_000))
            .unwrap();
        let meta = LocalFs.stat(&a).unwrap();
        assert_eq!(meta.mtime, Some(1_600_000_000));
        #[cfg(unix)]
        assert_eq!(meta.mode, Some(0o640));
        // Times still apply to a file that can no longer be opened for writing.
        LocalFs.set_attrs(&a, Some(0o400), None).unwrap();
        LocalFs.set_attrs(&a, None, Some(-5)).unwrap();
        assert_eq!(LocalFs.stat(&a).unwrap().mtime, Some(-5));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn non_utf8_names() {
        let (_d, root) = setup();
        let a = root.join(b"\xff");
        put(&a, b"raw");
        assert_eq!(names(&root), [b"\xff".to_vec()]);
        assert_eq!(get(&a), b"raw");
    }
}
