//! What copying, the queue and deletion need from a filesystem, so that the same
//! code runs on the local disk and over SFTP.

use super::path::FsPath;
use std::fmt;
use std::io;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
    Symlink,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Meta {
    pub kind: Kind,
    pub size: u64,
    /// Seconds since the Unix epoch.
    pub mtime: Option<i64>,
    /// Permission bits including setuid, setgid and sticky, without the file type.
    pub mode: Option<u32>,
    /// Numeric user and group.
    pub owner: Option<(u32, u32)>,
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub name: Vec<u8>,
    /// Of the entry itself (`lstat`).
    pub meta: Meta,
    /// What a symlink points to; `None` if it is broken or not a symlink.
    pub target: Option<Kind>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FsError {
    NotFound,
    Exists,
    Denied,
    Cancelled,
    /// The connection is gone; nothing else will work on this filesystem.
    Disconnected(String),
    Other(String),
}

impl fmt::Display for FsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FsError::NotFound => f.write_str("no such file or directory"),
            FsError::Exists => f.write_str("already exists"),
            FsError::Denied => f.write_str("permission denied"),
            FsError::Cancelled => f.write_str("cancelled"),
            FsError::Disconnected(why) => write!(f, "disconnected: {why}"),
            FsError::Other(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for FsError {}

/// Unwraps an `FsError` that travelled through `Read` or `Write`.
impl From<io::Error> for FsError {
    fn from(e: io::Error) -> FsError {
        if let Some(inner) = e.get_ref().and_then(|i| i.downcast_ref::<FsError>()) {
            return inner.clone();
        }
        match e.kind() {
            io::ErrorKind::NotFound => FsError::NotFound,
            io::ErrorKind::AlreadyExists => FsError::Exists,
            io::ErrorKind::PermissionDenied => FsError::Denied,
            _ => FsError::Other(e.to_string()),
        }
    }
}

impl From<FsError> for io::Error {
    fn from(e: FsError) -> io::Error {
        let kind = match e {
            FsError::NotFound => io::ErrorKind::NotFound,
            FsError::Exists => io::ErrorKind::AlreadyExists,
            FsError::Denied => io::ErrorKind::PermissionDenied,
            FsError::Disconnected(_) => io::ErrorKind::ConnectionAborted,
            // Not `Interrupted`: callers retry that.
            FsError::Cancelled | FsError::Other(_) => io::ErrorKind::Other,
        };
        io::Error::new(kind, e)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteHow {
    /// A new file, readable by its owner only; fails with `Exists` if anything,
    /// even a dangling symlink, has the name.
    CreateNew,
    /// Write over an existing file from its start, following symlinks. `finish` cuts
    /// off what is left of the old contents; until then, and if the writer is
    /// dropped, the length does not shrink. So a file copied onto itself under
    /// another name survives.
    Overwrite,
}

pub trait FileWriter: io::Write {
    /// Closes the file and reports what `write` could not. Dropping the writer
    /// instead loses those errors.
    fn finish(self: Box<Self>) -> Result<(), FsError>;
}

pub trait Fs: Send {
    /// The absolute path with symlinks resolved.
    fn realpath(&mut self, p: &FsPath) -> Result<FsPath, FsError>;
    /// Entries of a folder, without `.` and `..`, in no particular order.
    fn list(&mut self, p: &FsPath) -> Result<Vec<Entry>, FsError>;
    fn stat(&mut self, p: &FsPath) -> Result<Meta, FsError>;
    fn lstat(&mut self, p: &FsPath) -> Result<Meta, FsError>;
    fn mkdir(&mut self, p: &FsPath, mode: Option<u32>) -> Result<(), FsError>;
    fn rmdir(&mut self, p: &FsPath) -> Result<(), FsError>;
    /// Removes a file or a symlink, never what the symlink points to.
    fn remove(&mut self, p: &FsPath) -> Result<(), FsError>;
    /// Renames; fails with `Exists` and never overwrites.
    fn rename_new(&mut self, from: &FsPath, to: &FsPath) -> Result<(), FsError>;
    /// Atomically renames over `to`. `Ok(false)`: this filesystem cannot, and
    /// nothing was changed.
    fn replace(&mut self, from: &FsPath, to: &FsPath) -> Result<bool, FsError>;
    fn set_attrs(
        &mut self,
        p: &FsPath,
        mode: Option<u32>,
        mtime: Option<i64>,
    ) -> Result<(), FsError>;
    fn reader<'a>(&'a mut self, p: &FsPath) -> Result<Box<dyn io::Read + 'a>, FsError>;
    fn writer<'a>(
        &'a mut self,
        p: &FsPath,
        how: WriteHow,
    ) -> Result<Box<dyn FileWriter + 'a>, FsError>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;

    #[test]
    fn errors_survive_a_trip_through_io_error() {
        for e in [
            FsError::NotFound,
            FsError::Exists,
            FsError::Denied,
            FsError::Cancelled,
            FsError::Disconnected("gone".into()),
            FsError::Other("boom".into()),
        ] {
            let io = io::Error::from(e.clone());
            // `Interrupted` would make `io::copy` and friends retry forever.
            assert_ne!(io.kind(), io::ErrorKind::Interrupted);
            assert_eq!(FsError::from(io), e);
        }
    }

    #[test]
    fn plain_io_errors_are_classified() {
        let from = |k: io::ErrorKind| FsError::from(io::Error::from(k));
        assert_eq!(from(io::ErrorKind::NotFound), FsError::NotFound);
        assert_eq!(from(io::ErrorKind::AlreadyExists), FsError::Exists);
        assert_eq!(from(io::ErrorKind::PermissionDenied), FsError::Denied);
        assert_eq!(
            FsError::from(io::Error::other("disk on fire")),
            FsError::Other("disk on fire".into())
        );
    }
}
