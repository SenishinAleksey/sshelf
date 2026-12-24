//! Test doubles shared by the tests of copying, the queue and the panes.

use super::fs::{Entry, FileWriter, Fs, FsError, Meta, WriteHow};
use super::path::FsPath;
use super::queue::{Connection, Connector};
use crate::sftp::session::ConnectError;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

/// Does what other programs do while a call on that path runs.
type Hook = Box<dyn FnMut(&FsPath) + Send>;

/// What goes wrong in a `FaultyFs`. By default nothing does.
#[derive(Default)]
pub struct Faults {
    /// Every writer fails after that many bytes. Here and in `fail_read_after`
    /// `FsError::Disconnected` ends the whole filesystem.
    pub fail_write_after: Option<(u64, FsError)>,
    /// Every reader fails after that many bytes.
    pub fail_read_after: Option<(u64, FsError)>,
    /// The owner of everything but temporary files.
    pub owner_override: Option<(u32, u32)>,
    pub no_atomic_replace: bool,
    /// `rename_new` and `replace` fail.
    pub fail_rename: bool,
    /// No new files.
    pub deny_create: bool,
    /// New files are created, but reported as `Exists`: what a server that fails
    /// after creating one looks like.
    pub create_then_fail: bool,
    /// Files whose names end like this cannot be removed; empty means all.
    pub deny_remove: Option<Vec<u8>>,
    /// The connection is lost instead of removing one more file.
    pub lose_after_removals: Option<u32>,
    /// Folders whose names end like this cannot be listed.
    pub deny_list: Option<Vec<u8>>,
    /// `realpath` returns what it is given, like servers that never look at the disk.
    pub blind_realpath: bool,
    /// `set_attrs` fails with this and changes nothing.
    pub fail_attrs: Option<FsError>,
    /// Files are reported without permissions, as on Windows.
    pub hide_mode: bool,
    /// Set as soon as a writer has finished.
    pub cancel_on_finish: Option<Arc<AtomicBool>>,
    /// Called before a reader is opened and before `rename_new`, for what other
    /// programs do at that moment. Must not use this filesystem.
    pub before_reader: Option<Box<dyn FnMut() + Send>>,
    pub before_rename: Option<Box<dyn FnMut() + Send>>,
    /// The same with the first path that `replace` is given.
    pub before_replace: Option<Hook>,
    /// Called before a folder is listed and after a file is removed. Must not use
    /// this filesystem.
    pub before_list: Option<Hook>,
    pub after_remove: Option<Hook>,
    /// Set by a fault, or by a test to lose the connection right away.
    pub disconnected: bool,
    /// How many calls were made after that.
    pub calls_when_disconnected: u32,
    /// How many calls were made in all.
    pub calls: u32,
}

/// A filesystem that fails on demand. `faults` can be cloned and changed after
/// the filesystem has moved to another thread.
pub struct FaultyFs {
    pub inner: Box<dyn Fs>,
    pub faults: Arc<Mutex<Faults>>,
}

fn gone() -> FsError {
    FsError::Disconnected("test".into())
}

impl FaultyFs {
    pub fn new(inner: impl Fs + 'static) -> FaultyFs {
        FaultyFs {
            inner: Box::new(inner),
            faults: Arc::default(),
        }
    }

    /// Must not be held during a call on this filesystem.
    pub fn faults(&self) -> MutexGuard<'_, Faults> {
        self.faults.lock().unwrap()
    }

    /// Every call starts here.
    fn enter(&self) -> Result<MutexGuard<'_, Faults>, FsError> {
        let mut faults = self.faults();
        faults.calls += 1;
        if faults.disconnected {
            faults.calls_when_disconnected += 1;
            return Err(gone());
        }
        Ok(faults)
    }

    fn alive(&self) -> Result<(), FsError> {
        self.enter().map(drop)
    }

    fn disguise(&self, p: &FsPath, mut meta: Meta) -> Meta {
        let faults = self.faults();
        let owner = faults.owner_override;
        if faults.hide_mode {
            meta.mode = None;
        }
        if owner.is_some() && !p.0.ends_with(b".part") {
            meta.owner = owner;
        }
        meta
    }
}

/// Lets `left` bytes through, then fails.
struct Limit {
    left: Option<(u64, FsError)>,
    faults: Arc<Mutex<Faults>>,
}

impl Limit {
    /// How many of `len` bytes may pass now.
    fn take(&mut self, len: usize) -> io::Result<usize> {
        let mut faults = self.faults.lock().unwrap();
        if faults.disconnected {
            return Err(gone().into());
        }
        match &mut self.left {
            None => Ok(len),
            Some((0, e)) => {
                faults.disconnected |= matches!(e, FsError::Disconnected(_));
                Err(e.clone().into())
            }
            Some((left, _)) => {
                let n = len.min(usize::try_from(*left).unwrap_or(usize::MAX));
                *left -= n as u64;
                Ok(n)
            }
        }
    }
}

struct FaultyReader<'a>(Box<dyn io::Read + 'a>, Limit);

impl io::Read for FaultyReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.1.take(buf.len())?;
        self.0.read(&mut buf[..n])
    }
}

struct FaultyWriter<'a>(Box<dyn FileWriter + 'a>, Limit);

impl io::Write for FaultyWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.1.take(buf.len())?;
        self.0.write_all(&buf[..n])?;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl FileWriter for FaultyWriter<'_> {
    fn finish(self: Box<Self>) -> Result<(), FsError> {
        self.0.finish()?;
        if let Some(cancel) = &self.1.faults.lock().unwrap().cancel_on_finish {
            cancel.store(true, Ordering::Relaxed);
        }
        Ok(())
    }
}

impl Fs for FaultyFs {
    fn realpath(&mut self, p: &FsPath) -> Result<FsPath, FsError> {
        if self.enter()?.blind_realpath {
            return Ok(p.clone());
        }
        self.inner.realpath(p)
    }

    fn list(&mut self, p: &FsPath) -> Result<Vec<Entry>, FsError> {
        let mut faults = self.enter()?;
        if let Some(hook) = &mut faults.before_list {
            hook(p);
        }
        let denied = faults.deny_list.clone();
        drop(faults);
        if denied.is_some_and(|end| p.0.ends_with(&end)) {
            return Err(FsError::Denied);
        }
        self.inner.list(p)
    }

    fn stat(&mut self, p: &FsPath) -> Result<Meta, FsError> {
        self.alive()?;
        let meta = self.inner.stat(p)?;
        Ok(self.disguise(p, meta))
    }

    fn lstat(&mut self, p: &FsPath) -> Result<Meta, FsError> {
        self.alive()?;
        let meta = self.inner.lstat(p)?;
        Ok(self.disguise(p, meta))
    }

    fn mkdir(&mut self, p: &FsPath, mode: Option<u32>) -> Result<(), FsError> {
        self.alive()?;
        self.inner.mkdir(p, mode)
    }

    fn rmdir(&mut self, p: &FsPath) -> Result<(), FsError> {
        self.alive()?;
        self.inner.rmdir(p)
    }

    fn remove(&mut self, p: &FsPath) -> Result<(), FsError> {
        let mut faults = self.enter()?;
        match &mut faults.lose_after_removals {
            Some(0) => {
                faults.disconnected = true;
                return Err(gone());
            }
            Some(left) => *left -= 1,
            None => {}
        }
        let denied = faults.deny_remove.clone();
        drop(faults);
        if denied.is_some_and(|end| p.0.ends_with(&end)) {
            return Err(FsError::Denied);
        }
        self.inner.remove(p)?;
        if let Some(hook) = &mut self.faults().after_remove {
            hook(p);
        }
        Ok(())
    }

    fn rename_new(&mut self, from: &FsPath, to: &FsPath) -> Result<(), FsError> {
        let mut faults = self.enter()?;
        if let Some(hook) = &mut faults.before_rename {
            hook();
        }
        if faults.fail_rename {
            return Err(FsError::Other("rename failed".into()));
        }
        drop(faults);
        self.inner.rename_new(from, to)
    }

    fn replace(&mut self, from: &FsPath, to: &FsPath) -> Result<bool, FsError> {
        let mut faults = self.enter()?;
        if let Some(hook) = &mut faults.before_replace {
            hook(from);
        }
        if faults.no_atomic_replace {
            return Ok(false);
        }
        if faults.fail_rename {
            return Err(FsError::Other("rename failed".into()));
        }
        drop(faults);
        self.inner.replace(from, to)
    }

    fn set_attrs(
        &mut self,
        p: &FsPath,
        mode: Option<u32>,
        mtime: Option<i64>,
    ) -> Result<(), FsError> {
        let mut faults = self.enter()?;
        if let Some(e) = faults.fail_attrs.clone() {
            faults.disconnected |= matches!(e, FsError::Disconnected(_));
            return Err(e);
        }
        drop(faults);
        self.inner.set_attrs(p, mode, mtime)
    }

    fn reader<'a>(&'a mut self, p: &FsPath) -> Result<Box<dyn io::Read + 'a>, FsError> {
        let mut faults = self.enter()?;
        if let Some(hook) = &mut faults.before_reader {
            hook();
        }
        let left = faults.fail_read_after.clone();
        drop(faults);
        let faults = self.faults.clone();
        let limit = Limit { left, faults };
        Ok(Box::new(FaultyReader(self.inner.reader(p)?, limit)))
    }

    fn writer<'a>(
        &'a mut self,
        p: &FsPath,
        how: WriteHow,
    ) -> Result<Box<dyn FileWriter + 'a>, FsError> {
        let faults = self.enter()?;
        if faults.deny_create && how == WriteHow::CreateNew {
            return Err(FsError::Denied);
        }
        let left = faults.fail_write_after.clone();
        let create_then_fail = faults.create_then_fail && how == WriteHow::CreateNew;
        drop(faults);
        if create_then_fail {
            self.inner.writer(p, how)?.finish()?;
            return Err(FsError::Exists);
        }
        let faults = self.faults.clone();
        let limit = Limit { left, faults };
        Ok(Box::new(FaultyWriter(self.inner.writer(p, how)?, limit)))
    }
}

/// Connects the queue with a closure that gets the host.
pub struct Connect<F>(pub F);

impl<F: FnMut(&str) -> Result<Connection, ConnectError> + Send> Connector for Connect<F> {
    fn connect(&mut self, host: &str) -> Result<Connection, ConnectError> {
        (self.0)(host)
    }
}
