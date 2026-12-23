//! The thread of a pane: lists folders, and creates, renames and deletes in them,
//! one command after another.

use super::fs::{Entry, Fs, FsError, Kind};
use super::path::{FsPath, valid_name};
use super::queue::Connection;
use crate::sftp::session::KillHandle;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

/// The least time between two `Deleting`.
const UPDATE_EVERY: Duration = Duration::from_millis(100);
/// How many errors of one deletion are kept.
pub const MAX_ERRORS: usize = 100;

const BAD_NAME: &str = "invalid file name";
const NOT_EMPTY: &str = "the folder is not empty";
const CHANGED: &str = "changed since the folder was listed";
const MOVED: &str = "the folder was replaced by something else";

pub enum Cmd {
    /// If another `List` waits behind it, it is dropped without a reply.
    List {
        r#gen: u64,
        /// `None`: the start folder.
        path: Option<FsPath>,
        focus: Option<Vec<u8>>,
        /// Open the nearest existing parent of a folder that is gone.
        or_parent: bool,
    },
    Mkdir {
        parent: FsPath,
        name: Vec<u8>,
    },
    /// Never overwrites.
    Rename {
        parent: FsPath,
        from: Vec<u8>,
        to: Vec<u8>,
    },
    /// Paths as for `Delete`.
    Count {
        paths: Vec<(FsPath, bool)>,
        cancel: Arc<AtomicBool>,
    },
    /// Deletes for good, with everything inside; of a link, only the link. The
    /// folder that a path is in must be given as `Listing` does, without links. With
    /// each path goes whether it was shown as a folder; a link to one is not. If that
    /// has changed since, the path is an error and nothing in it is touched. Folders
    /// are deleted last.
    Delete {
        paths: Vec<(FsPath, bool)>,
        cancel: Arc<AtomicBool>,
    },
}

#[derive(Debug)]
pub enum Reply {
    Listing {
        r#gen: u64,
        /// Absolute, with links resolved.
        path: FsPath,
        entries: Vec<Entry>,
        focus: Option<Vec<u8>>,
    },
    ListFailed {
        r#gen: u64,
        error: FsError,
    },
    /// Created or renamed; `focus` is the new name.
    Changed {
        focus: Vec<u8>,
    },
    /// Also the answer to a `Count` that was cancelled or lost its connection.
    OpFailed(FsError),
    /// Files, folders and links, the given ones included.
    Counted(u64),
    Deleting {
        done: u64,
    },
    /// The last reply to `Delete`.
    Deleted {
        done: u64,
        /// The first `MAX_ERRORS`. `Disconnected` is always the last: what was left
        /// then has not been touched and is not listed.
        errors: Vec<(FsPath, FsError)>,
        cancelled: bool,
    },
}

/// Dropping it cancels what runs and forgets what waits, without blocking.
pub struct Worker {
    commands: Sender<Cmd>,
    control: Arc<Mutex<Control>>,
}

/// What `Worker` needs to stop its thread.
#[derive(Default)]
struct Control {
    closed: bool,
    kill: Option<KillHandle>,
    /// Of the running command.
    cancel: Option<Arc<AtomicBool>>,
}

fn lock(control: &Mutex<Control>) -> MutexGuard<'_, Control> {
    control.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Worker {
    /// `open` and `out` are called on the new thread. If `open` fails, that error is
    /// the answer to every command. Without `start`, the start folder is the one the
    /// filesystem is in: on a server, usually the home folder.
    pub fn spawn(
        open: Box<dyn FnOnce() -> Result<Connection, FsError> + Send>,
        start: Option<FsPath>,
        out: impl Fn(Reply) + Send + 'static,
    ) -> Worker {
        let (commands, waiting) = mpsc::channel();
        let control = Arc::new(Mutex::new(Control::default()));
        let shared = control.clone();
        let start = start.unwrap_or_else(|| FsPath(b".".to_vec()));
        thread::spawn(move || run(open, &start, &waiting, &shared, &out));
        Worker { commands, control }
    }

    pub fn send(&self, c: Cmd) {
        // The thread ends before `self` only if it panics.
        let _ = self.commands.send(c);
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let kill = {
            let mut control = lock(&self.control);
            control.closed = true;
            if let Some(cancel) = &control.cancel {
                cancel.store(true, Ordering::Relaxed);
            }
            control.kill.take()
        };
        if let Some(kill) = kill {
            kill.kill();
        }
    }
}

fn run(
    open: Box<dyn FnOnce() -> Result<Connection, FsError> + Send>,
    start: &FsPath,
    commands: &Receiver<Cmd>,
    control: &Mutex<Control>,
    out: &dyn Fn(Reply),
) {
    let mut fs = open().map(|connection| {
        // If it is closed by now, the first command will not be started.
        lock(control).kill = connection.kill;
        connection.fs
    });
    let mut waiting = VecDeque::new();
    loop {
        if waiting.is_empty() {
            let Ok(command) = commands.recv() else { return };
            waiting.push_back(command);
        }
        waiting.extend(commands.try_iter());
        let Some(command) = waiting.pop_front() else {
            continue;
        };
        {
            let mut control = lock(control);
            if control.closed {
                return;
            }
            control.cancel = match &command {
                Cmd::Count { cancel, .. } | Cmd::Delete { cancel, .. } => Some(cancel.clone()),
                _ => None,
            };
        }
        match &mut fs {
            Err(e) => out(refuse(&command, e.clone())),
            Ok(fs) => {
                let is_list = |c: &Cmd| matches!(c, Cmd::List { .. });
                if !(is_list(&command) && waiting.iter().any(is_list)) {
                    out(execute(&mut **fs, command, start, out));
                }
            }
        }
    }
}

fn refuse(command: &Cmd, error: FsError) -> Reply {
    match command {
        Cmd::List { r#gen, .. } => Reply::ListFailed {
            r#gen: *r#gen,
            error,
        },
        _ => Reply::OpFailed(error),
    }
}

/// Returns the last reply; `out` gets those before it.
fn execute(fs: &mut dyn Fs, command: Cmd, start: &FsPath, out: &dyn Fn(Reply)) -> Reply {
    let changed = |result: Result<(), FsError>, focus| match result {
        Ok(()) => Reply::Changed { focus },
        Err(e) => Reply::OpFailed(e),
    };
    match command {
        Cmd::List {
            r#gen,
            path,
            focus,
            or_parent,
        } => match list(fs, path.as_ref().unwrap_or(start), or_parent) {
            Ok((path, entries)) => Reply::Listing {
                r#gen,
                path,
                entries,
                focus,
            },
            Err(error) => Reply::ListFailed { r#gen, error },
        },
        Cmd::Mkdir { parent, name } => {
            let made = check(&name).and_then(|()| fs.mkdir(&parent.join(&name), None));
            changed(made, name)
        }
        Cmd::Rename { parent, from, to } => {
            let renamed = check(&from)
                .and_then(|()| check(&to))
                .and_then(|()| fs.rename_new(&parent.join(&from), &parent.join(&to)));
            changed(renamed, to)
        }
        Cmd::Count { paths, cancel } => match count(fs, &paths, &cancel) {
            Ok(n) => Reply::Counted(n),
            Err(e) => Reply::OpFailed(e),
        },
        Cmd::Delete { paths, cancel } => Deletion {
            fs,
            cancel: &cancel,
            out,
            checked: None,
            done: 0,
            errors: Vec::new(),
            told: None,
        }
        .run(paths),
    }
}

fn other(why: &str) -> FsError {
    FsError::Other(why.into())
}

fn check(name: &[u8]) -> Result<(), FsError> {
    match valid_name(name) {
        true => Ok(()),
        false => Err(other(BAD_NAME)),
    }
}

fn list(fs: &mut dyn Fs, path: &FsPath, or_parent: bool) -> Result<(FsPath, Vec<Entry>), FsError> {
    let mut path = path.clone();
    loop {
        let listed = fs
            .realpath(&path)
            .and_then(|real| fs.list(&real).map(|entries| (real, entries)));
        match (listed, path.parent()) {
            (Err(FsError::NotFound), Some(parent)) if or_parent => path = parent,
            (listed, _) => return listed,
        }
    }
}

/// Fails if there is a link anywhere in the path of this folder, so that what is
/// inside of it is somewhere else.
fn check_in_place(fs: &mut dyn Fs, folder: &FsPath) -> Result<(), FsError> {
    match fs.realpath(folder)? == *folder {
        true => Ok(()),
        false => Err(other(MOVED)),
    }
}

/// The path of a chosen object, without a slash at the end, which would make the
/// system follow a link. Fails if it is no longer what the user has seen. `checked`
/// is the last folder that was found in its place: it is not checked again.
fn locate(
    fs: &mut dyn Fs,
    (path, is_folder): &(FsPath, bool),
    checked: &mut Option<FsPath>,
) -> Result<FsPath, FsError> {
    let name = path.file_name();
    check(name)?;
    let folder = path.parent().ok_or_else(|| other(BAD_NAME))?;
    let path = folder.join(name);
    if checked.as_ref() != Some(&folder) {
        check_in_place(fs, &folder)?;
        *checked = Some(folder);
    }
    match (fs.lstat(&path)?.kind == Kind::Dir) == *is_folder {
        true => Ok(path),
        false => Err(other(CHANGED)),
    }
}

/// Counts what `Deletion` would delete. What cannot be looked into counts as one.
fn count(fs: &mut dyn Fs, chosen: &[(FsPath, bool)], cancel: &AtomicBool) -> Result<u64, FsError> {
    let mut total = 0;
    let mut checked = None;
    let mut folders = Vec::new();
    for object in chosen {
        if cancel.load(Ordering::Relaxed) {
            return Err(FsError::Cancelled);
        }
        total += 1;
        match locate(fs, object, &mut checked) {
            Ok(path) if object.1 => folders.push(path),
            Err(e @ FsError::Disconnected(_)) => return Err(e),
            _ => {}
        }
        while let Some(folder) = folders.pop() {
            if cancel.load(Ordering::Relaxed) {
                return Err(FsError::Cancelled);
            }
            let entries = match fs.list(&folder) {
                Ok(entries) => entries,
                Err(e @ FsError::Disconnected(_)) => return Err(e),
                Err(_) => continue,
            };
            total += entries.len() as u64;
            let inner = entries.iter().filter(|e| e.meta.kind == Kind::Dir);
            folders.extend(inner.map(|e| folder.join(&e.name)));
        }
    }
    Ok(total)
}

/// Why a deletion ends early.
enum Stop {
    Cancelled,
    Disconnected,
}

/// A folder whose contents are being deleted.
struct Folder {
    path: FsPath,
    /// What is left to delete in it.
    contents: std::vec::IntoIter<(Vec<u8>, Kind)>,
    /// Why it cannot become empty, if that is known.
    obstacle: Option<FsError>,
}

/// Other programs may change the tree meanwhile. Each folder is checked once, when
/// it is entered: a link that has taken its place by then is not followed. The folder
/// that the chosen objects are in is checked at the start. If a link takes the place
/// later, while the files right inside are being deleted, files with the remaining
/// names are removed where the link leads. SFTP has only paths, so checking before
/// each file would make this less likely, not impossible, and cost three times as
/// many requests.
struct Deletion<'a> {
    fs: &'a mut dyn Fs,
    cancel: &'a AtomicBool,
    out: &'a dyn Fn(Reply),
    /// For `locate`.
    checked: Option<FsPath>,
    done: u64,
    errors: Vec<(FsPath, FsError)>,
    /// When the last `Deleting` was sent.
    told: Option<Instant>,
}

impl Deletion<'_> {
    fn run(mut self, mut chosen: Vec<(FsPath, bool)>) -> Reply {
        // Folders last, as in `enter`: deleting one may take long.
        chosen.sort_by_key(|(_, is_folder)| *is_folder);
        let stopped = chosen.into_iter().try_for_each(|c| self.delete(c));
        Reply::Deleted {
            done: self.done,
            errors: self.errors,
            cancelled: matches!(stopped, Err(Stop::Cancelled)),
        }
    }

    /// Deletes one of the chosen objects, from the bottom up. Not recursive: the
    /// depth is up to the server, the stack of the thread is not.
    fn delete(&mut self, chosen: (FsPath, bool)) -> Result<(), Stop> {
        self.check_cancel()?;
        let mut open: Vec<Folder> = Vec::new();
        match self.start(&chosen) {
            Ok(folder) => open.extend(folder),
            Err(e) => self.failed(chosen.0, e)?,
        }
        while let Some(folder) = open.last_mut() {
            self.check_cancel()?;
            let (path, result) = match folder.contents.next() {
                Some((name, Kind::Dir)) => {
                    let path = folder.path.join(&name);
                    (path.clone(), self.enter(path).map(Some))
                }
                Some((name, _)) => {
                    let path = folder.path.join(&name);
                    let removed = self.remove(&path);
                    (path, removed.map(|()| None))
                }
                None => {
                    let Some(folder) = open.pop() else { break };
                    (folder.path.clone(), self.leave(folder).map(|()| None))
                }
            };
            match result {
                Ok(entered) => open.extend(entered),
                // Somebody else has deleted it.
                Err(FsError::NotFound) => {}
                Err(e) => {
                    self.failed(path, e)?;
                    if let Some(parent) = open.last_mut() {
                        parent.obstacle = Some(other(NOT_EMPTY));
                    }
                }
            }
        }
        Ok(())
    }

    fn start(&mut self, chosen: &(FsPath, bool)) -> Result<Option<Folder>, FsError> {
        let path = locate(self.fs, chosen, &mut self.checked)?;
        match chosen.1 {
            true => self.enter(path).map(Some),
            false => self.remove(&path).map(|()| None),
        }
    }

    /// Anything but a folder; if it has become one, the filesystem refuses.
    fn remove(&mut self, path: &FsPath) -> Result<(), FsError> {
        self.fs.remove(path)?;
        self.removed();
        Ok(())
    }

    fn enter(&mut self, path: FsPath) -> Result<Folder, FsError> {
        let (entries, obstacle) = match self.fs.list(&path) {
            Ok(entries) => (entries, None),
            Err(e @ FsError::Disconnected(_)) => return Err(e),
            // Gone, or something else now: `lstat` tells.
            Err(FsError::NotFound) => (Vec::new(), None),
            // It may be empty, and then it can be removed all the same.
            Err(e) => (Vec::new(), Some(e)),
        };
        // After listing, which follows a link that has just taken its place. Both
        // checks: some servers resolve paths without looking at the disk, and
        // `lstat` does not see a link further up.
        if self.fs.lstat(&path)?.kind != Kind::Dir {
            return Err(other(MOVED));
        }
        check_in_place(self.fs, &path)?;
        let mut contents: Vec<_> = entries
            .into_iter()
            .filter(|e| valid_name(&e.name))
            .map(|e| (e.name, e.meta.kind))
            .collect();
        // Folders last, so that files are removed right after the check.
        contents.sort_by_key(|(_, kind)| *kind == Kind::Dir);
        Ok(Folder {
            path,
            contents: contents.into_iter(),
            obstacle,
        })
    }

    /// Removes a folder after its contents. If something is left in it, the
    /// filesystem refuses.
    fn leave(&mut self, folder: Folder) -> Result<(), FsError> {
        match self.fs.rmdir(&folder.path) {
            Ok(()) => {
                self.removed();
                Ok(())
            }
            Err(e @ (FsError::Disconnected(_) | FsError::NotFound)) => Err(e),
            Err(e) => Err(folder.obstacle.unwrap_or(e)),
        }
    }

    fn check_cancel(&self) -> Result<(), Stop> {
        match self.cancel.load(Ordering::Relaxed) {
            true => Err(Stop::Cancelled),
            false => Ok(()),
        }
    }

    fn removed(&mut self) {
        self.done += 1;
        if self.told.is_none_or(|t| t.elapsed() >= UPDATE_EVERY) {
            self.told = Some(Instant::now());
            (self.out)(Reply::Deleting { done: self.done });
        }
    }

    fn failed(&mut self, path: FsPath, e: FsError) -> Result<(), Stop> {
        let lost = matches!(e, FsError::Disconnected(_));
        if self.errors.len() == MAX_ERRORS && lost {
            self.errors.pop();
        }
        if self.errors.len() < MAX_ERRORS {
            self.errors.push((path, e));
        }
        match lost {
            true => Err(Stop::Disconnected),
            false => Ok(()),
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::files::local::LocalFs;
    use crate::files::testing::{Faults, FaultyFs};
    use crate::sftp::client::test_server;
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use std::sync::mpsc::RecvTimeoutError;

    const LIMIT: Duration = Duration::from_secs(10);

    type Outcome = (u64, Vec<(FsPath, FsError)>, bool);

    /// A worker on a temporary folder. Everything it deletes is in there.
    struct Bench {
        _dir: tempfile::TempDir,
        root: FsPath,
        replies: Receiver<Reply>,
        faults: Arc<Mutex<Faults>>,
        worker: Worker,
    }

    fn std_path(p: &FsPath) -> PathBuf {
        PathBuf::from(std::ffi::OsStr::from_bytes(&p.0))
    }

    fn fs_path(p: &Path) -> FsPath {
        FsPath(p.as_os_str().as_bytes().to_vec())
    }

    fn connection(fs: impl Fs + 'static) -> Result<Connection, FsError> {
        Ok(Connection {
            fs: Box::new(fs),
            kill: None,
        })
    }

    fn bench_with(fs: impl Fs + 'static) -> Bench {
        let dir = tempfile::tempdir().unwrap();
        let root = fs_path(&dir.path().canonicalize().unwrap());
        let fs = FaultyFs::new(fs);
        let faults = fs.faults.clone();
        let (tx, replies) = mpsc::channel();
        let out = move |r| drop(tx.send(r));
        let worker = Worker::spawn(Box::new(|| connection(fs)), Some(root.clone()), out);
        Bench {
            _dir: dir,
            root,
            replies,
            faults,
            worker,
        }
    }

    fn bench() -> Bench {
        bench_with(LocalFs)
    }

    /// On this disk, and through a real `sftp-server` if there is one.
    fn benches() -> Vec<Bench> {
        let server = test_server().map(bench_with);
        [Some(bench()), server].into_iter().flatten().collect()
    }

    fn list(id: u64, path: Option<FsPath>, or_parent: bool) -> Cmd {
        Cmd::List {
            r#gen: id,
            path,
            focus: None,
            or_parent,
        }
    }

    impl Bench {
        fn at(&self, path: &str) -> FsPath {
            self.root.join(path.as_bytes())
        }

        fn paths(&self, paths: &[&str]) -> Vec<FsPath> {
            paths.iter().map(|p| self.at(p)).collect()
        }

        /// As a pane that has just been refreshed would give them.
        fn chosen(&self, paths: &[&str]) -> Vec<(FsPath, bool)> {
            let is_folder = |path: &str| {
                let path = std_path(&self.at(path.trim_end_matches('/')));
                path.symlink_metadata().is_ok_and(|m| m.is_dir())
            };
            paths.iter().map(|p| (self.at(p), is_folder(p))).collect()
        }

        /// Creates files, and folders for names that end with a slash.
        fn make(&self, paths: &[&str]) {
            for path in paths {
                let full = std_path(&self.at(path));
                if path.ends_with('/') {
                    std::fs::create_dir_all(full).unwrap();
                } else {
                    std::fs::create_dir_all(full.parent().unwrap()).unwrap();
                    std::fs::write(full, path).unwrap();
                }
            }
        }

        fn make_many(&self, folder: &str, count: usize) {
            for i in 0..count {
                self.make(&[&format!("{folder}/{i}")]);
            }
        }

        fn link(&self, to: &str, at: &str) {
            std::os::unix::fs::symlink(std_path(&self.at(to)), std_path(&self.at(at))).unwrap();
        }

        /// Moves `folder` to `aside` and puts a link to `outside` in its place, the
        /// first time it is called.
        fn swap(&self, folder: &str) -> impl FnMut() + Send + 'static {
            let [folder, aside, outside] =
                [folder, "aside", "outside"].map(|p| std_path(&self.at(p)));
            move || {
                if !aside.exists() {
                    std::fs::rename(&folder, &aside).unwrap();
                    std::os::unix::fs::symlink(&outside, &folder).unwrap();
                }
            }
        }

        fn exists(&self, path: &str) -> bool {
            std_path(&self.at(path)).symlink_metadata().is_ok()
        }

        fn faults(&self) -> MutexGuard<'_, Faults> {
            self.faults.lock().unwrap()
        }

        fn reply(&self) -> Reply {
            self.replies.recv_timeout(LIMIT).expect("no reply")
        }

        fn refused(&self) -> FsError {
            match self.reply() {
                Reply::OpFailed(e) => e,
                other => panic!("{other:?}"),
            }
        }

        fn count(&self, paths: &[&str]) -> u64 {
            self.worker.send(Cmd::Count {
                paths: self.chosen(paths),
                cancel: Arc::default(),
            });
            match self.reply() {
                Reply::Counted(n) => n,
                other => panic!("{other:?}"),
            }
        }

        fn delete_paths(&self, paths: Vec<(FsPath, bool)>) -> Outcome {
            self.worker.send(Cmd::Delete {
                paths,
                cancel: Arc::default(),
            });
            loop {
                match self.reply() {
                    Reply::Deleting { .. } => {}
                    Reply::Deleted {
                        done,
                        errors,
                        cancelled,
                    } => return (done, errors, cancelled),
                    other => panic!("{other:?}"),
                }
            }
        }

        fn delete(&self, paths: &[&str]) -> Outcome {
            self.delete_paths(self.chosen(paths))
        }
    }

    fn failed(errors: Vec<(FsPath, FsError)>) -> Vec<FsPath> {
        errors.into_iter().map(|(path, _)| path).collect()
    }

    #[test]
    fn list_start_folder_and_links() {
        for b in benches() {
            b.make(&["real/x"]);
            b.link("real", "link");
            b.worker.send(list(1, None, false));
            let Reply::Listing {
                r#gen: 1,
                path,
                entries,
                ..
            } = b.reply()
            else {
                panic!()
            };
            assert_eq!((path, entries.len()), (b.root.clone(), 2));
            b.worker.send(Cmd::List {
                r#gen: 2,
                path: Some(b.at("link")),
                focus: Some(b"x".to_vec()),
                or_parent: false,
            });
            let Reply::Listing { path, focus, .. } = b.reply() else {
                panic!()
            };
            assert_eq!(path, b.at("real"), "a link opens as its real folder");
            assert_eq!(focus.unwrap(), b"x");
        }
    }

    #[test]
    fn no_start_folder_means_the_current_one() {
        let (tx, rx) = mpsc::channel();
        let open = Box::new(|| connection(LocalFs));
        let worker = Worker::spawn(open, None, move |r| drop(tx.send(r)));
        worker.send(list(1, None, false));
        let Reply::Listing { path, .. } = rx.recv_timeout(LIMIT).unwrap() else {
            panic!()
        };
        let here = std::env::current_dir().unwrap().canonicalize().unwrap();
        assert_eq!(path, fs_path(&here));
    }

    #[test]
    fn vanished_folder_opens_parent() {
        for b in benches() {
            b.make(&["a/file"]);
            b.worker.send(list(1, Some(b.at("a/gone/deeper")), true));
            let Reply::Listing { path, entries, .. } = b.reply() else {
                panic!()
            };
            assert_eq!((path, entries.len()), (b.at("a"), 1));
            b.worker.send(list(2, Some(b.at("a/gone/deeper")), false));
            assert!(matches!(
                b.reply(),
                Reply::ListFailed {
                    r#gen: 2,
                    error: FsError::NotFound
                }
            ));
        }
    }

    #[test]
    fn folder_that_became_a_file_opens_parent() {
        for b in benches() {
            b.make(&["a/file"]);
            for gone in ["a/file", "a/file/deeper"] {
                b.worker.send(list(1, Some(b.at(gone)), true));
                match b.reply() {
                    Reply::Listing { path, .. } => assert_eq!(path, b.at("a")),
                    other => panic!("{other:?}"),
                }
            }
        }
    }

    /// Listing it says "not found", but something is still there.
    #[test]
    fn folder_that_became_a_file_is_not_deleted() {
        let b = bench();
        b.make(&["dir/sub/x"]);
        let sub = b.at("dir/sub");
        b.faults().before_list = Some(Box::new(move |p| {
            if *p == sub {
                std::fs::remove_dir_all(std_path(p)).unwrap();
                std::fs::write(std_path(p), "x").unwrap();
            }
        }));
        let (done, errors, _) = b.delete(&["dir"]);
        assert_eq!((done, failed(errors)), (0, b.paths(&["dir/sub", "dir"])));
        assert!(b.exists("dir/sub"));
    }

    #[test]
    fn only_the_newest_waiting_list_runs() {
        let b = bench();
        let (started, is_started) = mpsc::channel();
        let (go, wait) = mpsc::channel::<()>();
        b.faults().before_list = Some(Box::new(move |_| {
            let _ = started.send(());
            let _ = wait.recv_timeout(LIMIT);
        }));
        b.worker.send(list(1, None, false));
        is_started.recv_timeout(LIMIT).unwrap();
        for id in 2..=5 {
            b.worker.send(list(id, None, false));
        }
        drop(go);
        for id in [1, 5] {
            let Reply::Listing { r#gen, .. } = b.reply() else {
                panic!()
            };
            assert_eq!(r#gen, id);
        }
        assert_eq!(is_started.try_iter().count(), 1);
    }

    #[test]
    fn failed_open_answers_every_command() {
        let (tx, rx) = mpsc::channel();
        let (go, wait) = mpsc::channel::<()>();
        let open = Box::new(move || {
            let _ = wait.recv_timeout(LIMIT);
            Err(FsError::Denied)
        });
        let worker = Worker::spawn(open, None, move |r| drop(tx.send(r)));
        worker.send(list(1, None, false));
        worker.send(list(2, None, false));
        worker.send(Cmd::Mkdir {
            parent: FsPath(b"/nowhere".to_vec()),
            name: b"a".to_vec(),
        });
        worker.send(Cmd::Count {
            paths: Vec::new(),
            cancel: Arc::default(),
        });
        drop(go);
        for id in [1, 2] {
            let Reply::ListFailed { r#gen, error } = rx.recv_timeout(LIMIT).unwrap() else {
                panic!()
            };
            assert_eq!((r#gen, error), (id, FsError::Denied));
        }
        for _ in 0..2 {
            let reply = rx.recv_timeout(LIMIT).unwrap();
            assert!(matches!(reply, Reply::OpFailed(FsError::Denied)));
        }
    }

    #[test]
    fn mkdir_and_rename() {
        let b = bench();
        b.worker.send(Cmd::Mkdir {
            parent: b.root.clone(),
            name: b"new".to_vec(),
        });
        assert!(matches!(b.reply(), Reply::Changed { focus } if focus == b"new"));
        b.worker.send(Cmd::Rename {
            parent: b.root.clone(),
            from: b"new".to_vec(),
            to: b"old".to_vec(),
        });
        assert!(matches!(b.reply(), Reply::Changed { focus } if focus == b"old"));
        assert!(b.exists("old") && !b.exists("new"));
    }

    #[test]
    fn rename_refuses_existing_and_bad_names() {
        let b = bench();
        b.make(&["a", "b"]);
        let rename = |from: &[u8], to: &[u8]| {
            b.worker.send(Cmd::Rename {
                parent: b.root.clone(),
                from: from.to_vec(),
                to: to.to_vec(),
            });
            b.refused()
        };
        assert_eq!(rename(b"a", b"b"), FsError::Exists);
        // From now on nothing reaches the disk, but every attempt is counted.
        b.faults().disconnected = true;
        for bad in [&b""[..], b".", b"..", b"a/b", b"a\0"] {
            assert!(matches!(rename(b"a", bad), FsError::Other(_)));
            assert!(matches!(rename(bad, b"c"), FsError::Other(_)));
            b.worker.send(Cmd::Mkdir {
                parent: b.root.clone(),
                name: bad.to_vec(),
            });
            assert!(matches!(b.refused(), FsError::Other(_)));
        }
        assert_eq!(b.faults().calls_when_disconnected, 0);
        assert!(b.exists("a") && b.exists("b"));
    }

    #[test]
    fn delete_does_not_follow_links() {
        for b in benches() {
            b.make(&["outside/keep", "dir/sub/x", "file"]);
            b.link("outside", "dir/link");
            b.link("outside", "dir/sub/link");
            b.link("nowhere", "dir/broken");
            b.link("outside", "top");
            // With a slash at the end, the system would follow the link.
            let result = b.delete(&["dir", "top/", "file"]);
            assert_eq!(result, (8, vec![], false));
            assert!(!b.exists("dir") && !b.exists("top") && !b.exists("file"));
            assert!(b.exists("outside/keep"));
        }
    }

    /// These are refused by their names alone. The filesystem lets no call through,
    /// so that a mistake here cannot delete anything.
    #[test]
    fn delete_refuses_roots_and_dots() {
        let b = bench();
        b.faults().disconnected = true;
        let bad = ["/", "//", "", ".", "..", "/a/.", "/a/..", "/a/../", "name"];
        let paths = bad.map(|p| FsPath(p.as_bytes().to_vec())).to_vec();
        let (done, errors, cancelled) =
            b.delete_paths(paths.iter().map(|p| (p.clone(), true)).collect());
        assert_eq!((done, cancelled), (0, false));
        assert!(errors.iter().all(|(_, e)| matches!(e, FsError::Other(_))));
        assert_eq!(failed(errors), paths);
        assert_eq!(b.faults().calls_when_disconnected, 0);
    }

    #[test]
    fn delete_refuses_a_folder_that_became_a_link() {
        let b = bench();
        b.make(&["outside/keep", "dir/keep"]);
        b.swap("dir")();
        let (done, errors, _) = b.delete(&["dir/keep"]);
        assert_eq!((done, failed(errors)), (0, b.paths(&["dir/keep"])));
        assert!(b.exists("outside/keep") && b.exists("aside/keep"));
    }

    #[test]
    fn folder_replaced_by_a_link_before_listing() {
        for blind in [false, true] {
            let b = bench();
            b.faults().blind_realpath = blind;
            b.make(&["outside/a", "outside/deep/b"]);
            b.make(&["dir/sub/a", "dir/sub/deep/b"]);
            let (sub, mut swap) = (b.at("dir/sub"), b.swap("dir/sub"));
            b.faults().before_list = Some(Box::new(move |p| {
                if *p == sub {
                    swap();
                }
            }));
            let (done, errors, _) = b.delete(&["dir"]);
            assert_eq!((done, failed(errors)), (0, b.paths(&["dir/sub", "dir"])));
            for path in ["outside/a", "outside/deep/b", "aside/a", "aside/deep/b"] {
                assert!(b.exists(path), "{path}");
            }
        }
    }

    #[test]
    fn folder_above_replaced_by_a_link_before_entering() {
        let b = bench();
        b.make(&["dir/sub/file", "dir/sub/deep/x"]);
        b.make(&["outside/file", "outside/deep/x"]);
        let mut swap = b.swap("dir/sub");
        // Files go first, so this is before `deep`.
        b.faults().after_remove = Some(Box::new(move |_| swap()));
        let (done, errors, _) = b.delete(&["dir"]);
        let left = b.paths(&["dir/sub/deep", "dir/sub", "dir"]);
        assert_eq!((done, failed(errors)), (1, left));
        assert!(b.exists("outside/file") && b.exists("outside/deep/x"));
        assert!(b.exists("aside/deep/x"));
    }

    #[test]
    fn file_that_became_a_folder_is_an_error() {
        let b = bench();
        b.make(&["dir/a", "dir/b"]);
        let files = [b.at("dir/a"), b.at("dir/b")];
        let mut replaced = false;
        b.faults().after_remove = Some(Box::new(move |removed| {
            let other = std_path(files.iter().find(|f| *f != removed).unwrap());
            if !std::mem::replace(&mut replaced, true) {
                std::fs::remove_file(&other).unwrap();
                std::fs::create_dir(&other).unwrap();
                std::fs::write(other.join("keep"), "x").unwrap();
            }
        }));
        let (done, errors, _) = b.delete(&["dir"]);
        assert_eq!((done, errors.len()), (1, 2));
        assert!(b.exists("dir/a/keep") || b.exists("dir/b/keep"));
    }

    /// Every call is at least one round trip to the server.
    #[test]
    fn one_call_per_file() {
        let b = bench();
        b.make_many("dir", 10);
        b.make_many("dir/sub", 10);
        assert_eq!(b.delete(&["dir"]), (22, vec![], false));
        // Two for the chosen object; for a folder list, lstat, realpath and rmdir.
        assert_eq!(b.faults().calls, 2 + 2 * 4 + 20);
    }

    #[test]
    fn chosen_files_share_the_check_of_their_folder() {
        let b = bench();
        b.make(&["a", "b", "c", "dir/x"]);
        let chosen = ["dir", "a", "b", "c"];
        assert_eq!(b.count(&chosen), 5);
        // One realpath, an lstat each, and a list.
        assert_eq!(b.faults().calls, 1 + 4 + 1);
        b.faults().calls = 0;
        assert_eq!(b.delete(&chosen), (5, vec![], false));
        assert_eq!(b.faults().calls, 1 + 4 + 4 + 4);
    }

    /// The folder is checked before the files, not again after a chosen folder that
    /// may have taken long, so the files must not wait for that one.
    #[test]
    fn chosen_files_are_deleted_before_folders() {
        let b = bench();
        b.make(&["in/dir/x", "in/file", "outside/dir/x", "outside/file"]);
        let mut swap = b.swap("in");
        b.faults().after_remove = Some(Box::new(move |_| swap()));
        let (done, errors, _) = b.delete(&["in/dir", "in/file"]);
        assert_eq!((done, failed(errors)), (1, b.paths(&["in/dir"])));
        assert!(b.exists("outside/file") && b.exists("outside/dir/x"));
        assert!(!b.exists("aside/file") && b.exists("aside/dir/x"));
    }

    #[test]
    fn chosen_object_of_another_kind_is_refused() {
        let b = bench();
        b.make(&["was_file/keep", "was_folder", "outside/keep", "file"]);
        b.link("outside", "was_folder_too");
        let paths = vec![
            (b.at("was_file"), false),
            (b.at("was_folder"), true),
            (b.at("was_folder_too"), true),
            (b.at("file"), false),
        ];
        b.worker.send(Cmd::Count {
            paths: paths.clone(),
            cancel: Arc::default(),
        });
        assert!(matches!(b.reply(), Reply::Counted(4)));
        let (done, errors, cancelled) = b.delete_paths(paths);
        assert_eq!((done, cancelled), (1, false));
        assert!(errors.iter().all(|(_, e)| matches!(e, FsError::Other(_))));
        let refused = ["was_file", "was_folder", "was_folder_too"];
        assert_eq!(failed(errors), b.paths(&refused));
        assert!(b.exists("was_file/keep") && b.exists("outside/keep"));
        assert!(b.exists("was_folder") && b.exists("was_folder_too"));
    }

    #[test]
    fn cancel_is_noticed_at_every_chosen_file() {
        let b = bench();
        b.make(&["a", "b", "c"]);
        let paths = b.chosen(&["a", "b", "c"]);
        let cancel = Arc::new(AtomicBool::new(true));
        b.worker.send(Cmd::Count {
            paths: paths.clone(),
            cancel: cancel.clone(),
        });
        assert!(matches!(b.reply(), Reply::OpFailed(FsError::Cancelled)));
        b.worker.send(Cmd::Delete { paths, cancel });
        assert!(matches!(
            b.reply(),
            Reply::Deleted {
                done: 0,
                cancelled: true,
                ..
            }
        ));
        assert_eq!(b.faults().calls, 0);

        // Between two of them.
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        b.faults().after_remove = Some(Box::new(move |_| stop.store(true, Ordering::Relaxed)));
        b.worker.send(Cmd::Delete {
            paths: b.chosen(&["a", "b", "c"]),
            cancel,
        });
        assert!(matches!(b.reply(), Reply::Deleting { done: 1 }));
        assert!(matches!(
            b.reply(),
            Reply::Deleted {
                done: 1,
                cancelled: true,
                ..
            }
        ));
        assert!(b.exists("b") && b.exists("c"));
    }

    #[test]
    fn delete_continues_after_error() {
        let b = bench();
        b.make(&["dir/a", "dir/sub/locked", "dir/sub/z", "dir/z", "other/a"]);
        b.faults().deny_remove = Some(b"locked".to_vec());
        let (done, errors, cancelled) = b.delete(&["dir", "missing", "other"]);
        assert_eq!((done, cancelled), (5, false));
        let not_empty = || FsError::Other(NOT_EMPTY.into());
        assert_eq!(
            errors,
            [
                (b.at("missing"), FsError::NotFound),
                (b.at("dir/sub/locked"), FsError::Denied),
                (b.at("dir/sub"), not_empty()),
                (b.at("dir"), not_empty()),
            ]
        );
        assert!(b.exists("dir/sub/locked") && !b.exists("dir/sub/z") && !b.exists("other"));
    }

    #[test]
    fn errors_are_capped() {
        let b = bench();
        b.make_many("dir", MAX_ERRORS + 5);
        b.faults().deny_remove = Some(Vec::new());
        let (done, errors, _) = b.delete(&["dir"]);
        assert_eq!((done, errors.len()), (0, MAX_ERRORS));
    }

    #[test]
    fn delete_stops_when_disconnected() {
        let b = bench();
        b.make(&["dir/a", "dir/b", "dir/c", "dir/d", "other/a"]);
        b.faults().lose_after_removals = Some(2);
        let (done, errors, cancelled) = b.delete(&["dir", "other"]);
        assert_eq!((done, errors.len(), cancelled), (2, 1, false));
        assert!(matches!(errors[0].1, FsError::Disconnected(_)));
        assert_eq!(b.faults().calls_when_disconnected, 0);
        assert!(b.exists("other/a"));
    }

    /// The loss of the connection is told even when there is no room for it.
    #[test]
    fn disconnect_is_reported_past_the_cap() {
        let b = bench();
        b.make_many("dir", MAX_ERRORS + 5);
        b.make(&["last/x"]);
        b.faults().deny_remove = Some(Vec::new());
        b.faults().lose_after_removals = Some(MAX_ERRORS as u32 + 5);
        let (_, errors, _) = b.delete(&["dir", "last"]);
        assert_eq!(errors.len(), MAX_ERRORS);
        let (path, error) = errors.last().unwrap();
        assert_eq!(*path, b.at("last/x"));
        assert!(matches!(error, FsError::Disconnected(_)));
    }

    #[test]
    fn delete_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs_path(&dir.path().canonicalize().unwrap());
        std::fs::create_dir(dir.path().join("dir")).unwrap();
        for i in 0..20 {
            std::fs::write(dir.path().join("dir").join(i.to_string()), "x").unwrap();
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        let (tx, rx) = mpsc::channel();
        let open = Box::new(|| connection(LocalFs));
        let worker = Worker::spawn(open, None, move |r| {
            if matches!(r, Reply::Deleting { .. }) {
                stop.store(true, Ordering::Relaxed);
            }
            let _ = tx.send(r);
        });
        let paths = vec![(root.join(b"dir"), true)];
        worker.send(Cmd::Delete { paths, cancel });
        let first = rx.recv_timeout(LIMIT).unwrap();
        assert!(matches!(first, Reply::Deleting { done: 1 }));
        let Reply::Deleted {
            done: 1,
            errors,
            cancelled: true,
        } = rx.recv_timeout(LIMIT).unwrap()
        else {
            panic!()
        };
        assert!(errors.is_empty());
        assert_eq!(
            std::fs::read_dir(dir.path().join("dir")).unwrap().count(),
            19
        );
    }

    #[test]
    fn progress_is_throttled() {
        let b = bench();
        b.make_many("dir", 300);
        let start = Instant::now();
        b.worker.send(Cmd::Delete {
            paths: b.chosen(&["dir"]),
            cancel: Arc::default(),
        });
        let mut updates = 0;
        while matches!(b.reply(), Reply::Deleting { .. }) {
            updates += 1;
        }
        let allowed = 1 + start.elapsed().as_millis() / 100;
        assert!((1..=allowed).contains(&updates), "{updates} of {allowed}");
    }

    #[test]
    fn count_matches_delete() {
        for b in benches() {
            b.make(&["dir/a", "dir/sub/b", "dir/empty/", "outside/keep", "file"]);
            b.link("outside", "dir/link");
            let n = b.count(&["dir", "file"]);
            assert_eq!(n, 7);
            assert_eq!(b.delete(&["dir", "file"]), (n, vec![], false));
        }
    }

    #[test]
    fn unreadable_folder_counts_as_one() {
        let b = bench();
        b.make(&["dir/locked/x", "dir/a", "dir/empty_locked/"]);
        b.faults().deny_list = Some(b"locked".to_vec());
        assert_eq!(b.count(&["dir"]), 4);
        let (done, errors, _) = b.delete(&["dir"]);
        // An empty one can be removed all the same.
        assert_eq!(done, 2);
        assert_eq!(errors[0], (b.at("dir/locked"), FsError::Denied));
        assert!(b.exists("dir/locked/x") && !b.exists("dir/empty_locked"));
    }

    #[test]
    fn count_that_cannot_finish_is_not_a_number() {
        let b = bench();
        b.make(&["dir/a"]);
        let count = |cancelled| {
            b.worker.send(Cmd::Count {
                paths: b.chosen(&["dir"]),
                cancel: Arc::new(AtomicBool::new(cancelled)),
            });
            b.refused()
        };
        assert_eq!(count(true), FsError::Cancelled);
        b.faults().disconnected = true;
        assert!(matches!(count(false), FsError::Disconnected(_)));
    }

    #[test]
    fn deep_tree() {
        let b = bench();
        b.make(&[&"d/".repeat(200)]);
        assert_eq!(b.count(&["d"]), 200);
        assert_eq!(b.delete(&["d"]), (200, vec![], false));
    }

    #[test]
    fn dropping_the_worker_stops_everything() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs_path(&dir.path().canonicalize().unwrap());
        for name in ["one", "two", "next"] {
            std::fs::write(dir.path().join(name), "x").unwrap();
        }
        let (removed, is_removed) = mpsc::channel();
        let (killed, wait) = mpsc::channel::<()>();
        let killed = Mutex::new(Some(killed));
        let fs = FaultyFs::new(LocalFs);
        // Stuck until the connection is killed.
        fs.faults().after_remove = Some(Box::new(move |_| {
            let _ = removed.send(());
            let _ = wait.recv_timeout(LIMIT);
        }));
        let open = Box::new(move || {
            Ok(Connection {
                fs: Box::new(fs),
                kill: Some(KillHandle::new(move || drop(killed.lock().unwrap().take()))),
            })
        });
        let (tx, rx) = mpsc::channel();
        let worker = Worker::spawn(open, None, move |r| drop(tx.send(r)));
        let running = Arc::new(AtomicBool::new(false));
        worker.send(Cmd::Delete {
            paths: vec![(root.join(b"one"), false), (root.join(b"two"), false)],
            cancel: running.clone(),
        });
        worker.send(Cmd::Delete {
            paths: vec![(root.join(b"next"), false)],
            cancel: Arc::default(),
        });
        is_removed.recv_timeout(LIMIT).unwrap();
        let start = Instant::now();
        drop(worker);
        assert!(running.load(Ordering::Relaxed));
        // The thread ends, and with it the sender of replies.
        let end = loop {
            match rx.recv_timeout(LIMIT) {
                Ok(r) => drop(r),
                Err(e) => break e,
            }
        };
        assert_eq!(end, RecvTimeoutError::Disconnected);
        assert!(start.elapsed() < LIMIT / 2, "blocked or not killed");
        assert!(dir.path().join("two").exists());
        assert!(dir.path().join("next").exists(), "a waiting delete ran");
    }
}
