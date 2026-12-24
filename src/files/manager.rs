//! The screen of the file manager: what it shows and what the keys do. The panes'
//! own threads do all the work with files; their replies come back through `App`.

use super::fs::{FsError, Kind};
use super::local::LocalFs;
use super::pane::{Pane, Problem, RowRef, SortBy, is_folder};
use super::path::{FsPath, display_name, valid_local_name, valid_name};
use super::queue::{Connection, Direction, Uncopied};
use super::reading::{HELD, Reading, TIME_TO_READ};
use super::worker::{Cmd, Reply, Worker};
use crate::i18n::{Noun, count as counted};
use crate::input::TextArea;
use crate::sftp::session::ConnectError;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::{Position, Rect};
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Local,
    Remote,
}

/// What background threads tell `App`. `manager` is the id of the one that asked:
/// it may be closed by now, and another one open for the same host.
pub enum FilesMsg {
    Pane {
        manager: u64,
        side: Side,
        /// The number of the thread, see `Feed`.
        worker: u64,
        reply: Reply,
    },
    Login {
        manager: u64,
        host: String,
        result: Result<(), ConnectError>,
    },
    /// Asked for by the queue, see `QueueLogins`.
    QueueLogin {
        host: String,
        number: u64,
        result: Result<(), ConnectError>,
    },
}

/// The connection to the server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Remote {
    Connecting,
    Ready,
    /// The reason is safe to draw.
    Failed(String),
}

pub enum Dialog {
    None,
    /// Typing the filter of the active pane. The text is in the pane.
    Filter,
    Goto(TextArea),
    Help,
    /// These and the ones below are about the active pane, which stays the same while
    /// a dialog is open.
    Mkdir(NameInput),
    Rename {
        from: Vec<u8>,
        edit: NameInput,
    },
    Counting {
        chosen: Chosen,
        cancel: Arc<AtomicBool>,
        request: u64,
    },
    ConfirmDelete {
        chosen: Chosen,
        /// Of everything that would be deleted.
        count: u64,
    },
    Deleting {
        /// See `Chosen`.
        folder: FsPath,
        done: u64,
        total: u64,
        cancel: Arc<AtomicBool>,
        request: u64,
    },
    /// Of a deletion that did not go through to the end.
    DeleteReport {
        done: u64,
        total: u64,
        cancelled: bool,
        /// As in `Reply::Deleted`.
        errors: Vec<(FsPath, FsError)>,
    },
}

impl Dialog {
    /// The request whose answer it is waiting for.
    fn request(&self) -> Option<u64> {
        match self {
            Dialog::Mkdir(edit) | Dialog::Rename { edit, .. } => edit.request,
            Dialog::Counting { request, .. } | Dialog::Deleting { request, .. } => Some(*request),
            _ => None,
        }
    }
}

struct Request {
    id: u64,
    /// For `Mkdir` and `Rename`.
    naming: Option<Naming>,
}

struct Naming {
    parent: FsPath,
    /// The old name, if there is one.
    from: Option<Vec<u8>>,
    to: Vec<u8>,
}

impl Naming {
    /// For the user, who does not see any more what it was about.
    fn failure(&self, e: &FsError) -> String {
        let reason = naming_error(&self.to, e);
        match (&self.from, e) {
            (Some(from), _) => format!("{}: {reason}", display_name(from)),
            (None, FsError::Exists) => reason,
            (None, _) => format!("{}: {reason}", display_name(&self.to)),
        }
    }
}

/// Why nothing got this name. Safe to draw.
fn naming_error(name: &[u8], e: &FsError) -> String {
    match e {
        FsError::Exists => tr!(st_exists, display_name(name)),
        e => safe(&e.to_string()),
    }
}

/// Typing a new name.
pub struct NameInput {
    /// The folder it is in: the pane may show another one by the time it is ready.
    pub parent: FsPath,
    pub input: TextArea,
    /// Safe to draw.
    pub error: Option<String>,
    /// Set while the thread is at it.
    pub request: Option<u64>,
}

/// What `d` was pressed for. Made once, so that what is counted, what the question
/// names and what is deleted are the same.
pub struct Chosen {
    /// Where they all are.
    pub folder: FsPath,
    /// As `Cmd::Delete` takes them. Never empty.
    pub paths: Vec<(FsPath, bool)>,
    /// How many more were marked but out of sight.
    pub hidden: usize,
}

impl Chosen {
    /// The name of a single one, or how many there are.
    pub fn what(&self) -> String {
        match &self.paths[..] {
            [one] => chosen_name(one),
            several => tr!(fm_selected, several.len()),
        }
    }
}

/// The name for the user; a folder has a slash at the end, a link to one does not.
pub fn chosen_name((path, is_folder): &(FsPath, bool)) -> String {
    let slash = if *is_folder { "/" } else { "" };
    display_name(path.file_name()) + slash
}

/// What a key asks `App` to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    Stay,
    Close,
    /// Log in again.
    Reconnect,
    /// As `Queue::add` takes it.
    Copy {
        dir: Direction,
        sources: Vec<(FsPath, bool)>,
        dest: FsPath,
    },
    OpenQueue,
}

pub type Open = Box<dyn FnOnce() -> Result<Connection, FsError> + Send>;
pub type LogIn = Box<dyn FnOnce() -> Result<(), ConnectError> + Send>;

/// How long a listing may take before the user is offered to start anew.
const PATIENCE: Duration = Duration::from_secs(3);

pub struct Manager {
    pub id: u64,
    pub host: String,
    pub active: Side,
    pub local: Pane,
    pub remote: Pane,
    pub link: Remote,
    pub dialog: Dialog,
    /// Something to tell until the next key. Safe to draw.
    pub notice: Option<String>,
    pub local_feed: Feed,
    pub remote_feed: Feed,
    out: Sender<FilesMsg>,
    last_click: Option<(Instant, Side, usize)>,
    /// The number of the last request, see `Feed`.
    last_request: u64,
    /// Of the question about deleting, which `y` answers.
    pub reading: Reading,
    /// What the queue has still to copy.
    pub uncopied: Uncopied,
    /// How much of what the question about deleting names, as the question says.
    pub to_copy: usize,
    /// When counting or deleting ended, or the last key ignored because of that. Esc
    /// and Enter that come soon after it could have been meant for that.
    ended: Option<Instant>,
    /// The last `c`, if it copied something or was ignored after that. It cleared the
    /// marks, so the next one is for something else.
    copied: Option<Instant>,
}

/// The link of a pane to its thread, and where the pane was last drawn.
#[derive(Default)]
pub struct Feed {
    /// The whole pane; empty if it is not on the screen.
    pub area: Rect,
    /// The part with the entries.
    pub rows: Rect,
    worker: Option<Worker>,
    /// Goes up with every new worker. Replies of the earlier ones are dropped.
    number: u64,
    /// Of the last `List`. Replies to earlier ones are out of date.
    r#gen: u64,
    /// The folder that `List` is for, and since when.
    asked: Option<(Option<FsPath>, Instant)>,
    /// The folder to begin with, until one is open.
    start: Option<FsPath>,
    /// What the thread has been asked for besides lists. Each request is answered
    /// once, in this order.
    requests: VecDeque<Request>,
    /// A name that has just been given, until the listing that has it.
    made: Option<Vec<u8>>,
    /// The folder has been changed since it was listed.
    outdated: bool,
}

impl Feed {
    fn new(start: FsPath) -> Feed {
        Feed {
            start: Some(start).filter(|p| !p.0.is_empty()),
            ..Feed::default()
        }
    }

    /// How long the listing has been taking.
    pub fn waited(&self) -> Duration {
        self.asked
            .as_ref()
            .map_or(Duration::ZERO, |(_, since)| since.elapsed())
    }
}

/// Text from a server or from ssh, in one line and safe to draw.
pub fn safe(text: &str) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    display_name(line.as_bytes())
}

/// Sends what a background thread has to say, and should the thread panic, the
/// message for that: otherwise the screen would wait for ever.
pub(super) struct Reporter {
    pub out: Sender<FilesMsg>,
    pub crashed: Option<FilesMsg>,
}

impl Reporter {
    pub fn send(&self, msg: FilesMsg) {
        // Nobody listens when sshelf is about to exit.
        let _ = self.out.send(msg);
    }
}

impl Drop for Reporter {
    fn drop(&mut self) {
        if std::thread::panicking()
            && let Some(msg) = self.crashed.take()
        {
            self.send(msg);
        }
    }
}

impl Manager {
    /// `start` are the folders to begin with; if empty, the current one here and the
    /// home folder on the server. Nothing runs until `open_local` and `open_remote`.
    pub fn new(id: u64, host: String, start: (FsPath, FsPath), out: Sender<FilesMsg>) -> Manager {
        Manager {
            id,
            host,
            active: Side::Local,
            local: Pane::default(),
            remote: Pane::default(),
            link: Remote::Connecting,
            dialog: Dialog::None,
            notice: None,
            local_feed: Feed::new(start.0),
            remote_feed: Feed::new(start.1),
            out,
            last_click: None,
            last_request: 0,
            reading: Reading::default(),
            uncopied: Box::new(|_, _, _| 0),
            to_copy: 0,
            ended: None,
            copied: None,
        }
    }

    pub fn open_local(&mut self) {
        let open = || {
            Ok(Connection {
                fs: Box::new(LocalFs),
                kill: None,
            })
        };
        self.open(Side::Local, Box::new(open));
    }

    /// After a login. The pane is ready when the first folder is listed. The error of
    /// `open` should be `Disconnected`, as others are taken for those of the folder.
    pub fn open_remote(&mut self, open: Open) {
        self.link = Remote::Connecting;
        self.open(Side::Remote, open);
    }

    /// Also replaces a thread that does not answer.
    fn open(&mut self, side: Side, open: Open) {
        let (manager, out) = (self.id, self.out.clone());
        let feed = self.side_mut(side).1;
        feed.number += 1;
        let worker = feed.number;
        let msg = move |reply| FilesMsg::Pane {
            manager,
            side,
            worker,
            reply,
        };
        let crash = FsError::Disconnected(tr!(fm_crashed).into());
        let reporter = Reporter {
            out,
            crashed: Some(msg(Reply::OpFailed(crash))),
        };
        let worker = Worker::spawn(open, None, move |reply| reporter.send(msg(reply)));
        let (pane, feed) = self.side_mut(side);
        feed.worker = Some(worker);
        feed.requests.clear();
        let shown = Some(pane.path.clone()).filter(|p| !p.0.is_empty());
        let path = shown.or(feed.start.clone());
        self.list(side, path, None, true);
    }

    /// Runs `log_in` in the background. Ends with `FilesMsg::Login`.
    pub fn log_in(&mut self, log_in: LogIn) {
        self.link = Remote::Connecting;
        self.remote.loading = false;
        self.remote_feed.worker = None;
        let (manager, host) = (self.id, self.host.clone());
        let msg = move |result| FilesMsg::Login {
            manager,
            host: host.clone(),
            result,
        };
        let reporter = Reporter {
            out: self.out.clone(),
            crashed: Some(msg(Err(ConnectError::Failed(tr!(fm_crashed).into())))),
        };
        std::thread::spawn(move || reporter.send(msg(log_in())));
    }

    /// There is no connection, for this reason.
    pub fn fail(&mut self, why: &str) {
        self.link = Remote::Failed(safe(why));
        self.remote_feed.worker = None;
        self.remote.loading = false;
        if self.active == Side::Remote {
            if matches!(self.dialog, Dialog::Filter | Dialog::Goto(_)) {
                self.dialog = Dialog::None;
            }
            self.end_dialog(why);
        }
    }

    /// The thread of the active pane is gone. What waits for it must not wait for ever.
    fn end_dialog(&mut self, why: &str) {
        match &mut self.dialog {
            // The typed text stays.
            Dialog::Mkdir(edit) | Dialog::Rename { edit, .. } => {
                edit.request = None;
                edit.error = Some(safe(why));
            }
            Dialog::Counting { .. } | Dialog::ConfirmDelete { .. } => {
                self.dialog = Dialog::None;
                self.ended = Some(Instant::now());
            }
            Dialog::Deleting {
                folder,
                done,
                total,
                ..
            } => {
                let folder = folder.clone();
                let lost = FsError::Disconnected(why.into());
                self.dialog = Dialog::DeleteReport {
                    done: *done,
                    total: *total,
                    cancelled: false,
                    errors: vec![(folder.clone(), lost)],
                };
                self.ended = Some(Instant::now());
                self.changed_in(self.active, &folder);
            }
            _ => {}
        }
    }

    /// The folders to begin with next time; empty where none has been opened.
    pub fn dirs(&self) -> (FsPath, FsPath) {
        let dir = |pane: &Pane, feed: &Feed| match pane.path.0.is_empty() {
            true => feed.start.clone().unwrap_or(FsPath(Vec::new())),
            false => pane.path.clone(),
        };
        (
            dir(&self.local, &self.local_feed),
            dir(&self.remote, &self.remote_feed),
        )
    }

    /// Whether the entries of the pane are on the screen.
    pub fn is_ready(&self, side: Side) -> bool {
        side == Side::Local || self.link == Remote::Ready
    }

    /// Whether the pane has been waiting for a folder for too long, and may start anew.
    pub fn is_stuck(&self, side: Side) -> bool {
        let (pane, feed) = self.side(side);
        pane.loading && feed.waited() >= PATIENCE && !self.is_busy()
    }

    /// Whether something is being counted or deleted. The panes are left alone then.
    pub fn is_busy(&self) -> bool {
        matches!(
            self.dialog,
            Dialog::Counting { .. } | Dialog::Deleting { .. }
        )
    }

    pub fn side(&self, side: Side) -> (&Pane, &Feed) {
        match side {
            Side::Local => (&self.local, &self.local_feed),
            Side::Remote => (&self.remote, &self.remote_feed),
        }
    }

    pub fn side_mut(&mut self, side: Side) -> (&mut Pane, &mut Feed) {
        match side {
            Side::Local => (&mut self.local, &mut self.local_feed),
            Side::Remote => (&mut self.remote, &mut self.remote_feed),
        }
    }

    fn pane(&mut self) -> &mut Pane {
        self.side_mut(self.active).0
    }

    // ---------------------------------------------------------------- folders

    /// `None`: where the filesystem starts.
    fn list(&mut self, side: Side, path: Option<FsPath>, focus: Option<Vec<u8>>, or_parent: bool) {
        let (pane, feed) = self.side_mut(side);
        let Some(worker) = &feed.worker else { return };
        feed.r#gen += 1;
        feed.asked = Some((path.clone(), Instant::now()));
        feed.made = None;
        feed.outdated = false;
        pane.loading = true;
        pane.error = None;
        worker.send(Cmd::List {
            r#gen: feed.r#gen,
            path,
            focus,
            or_parent,
        });
    }

    /// If no folder could be shown so far, the one to begin with may be the reason.
    fn forget_start(&mut self, side: Side) {
        let (pane, feed) = self.side_mut(side);
        if pane.path.0.is_empty() {
            feed.start = None;
        }
    }

    /// Lists again what has been changed, as soon as that is possible.
    fn catch_up(&mut self) {
        if self.is_busy() {
            return;
        }
        for side in [Side::Local, Side::Remote] {
            let (pane, feed) = self.side(side);
            if feed.outdated && !pane.loading {
                let path = pane.path.clone();
                self.list(side, Some(path), None, true);
            }
        }
    }

    /// Something in `folder` was changed through this side. The other one may be the
    /// same machine; if it is not, listing it once more does no harm.
    fn changed_in(&mut self, side: Side, folder: &FsPath) {
        for s in [Side::Local, Side::Remote] {
            let (pane, feed) = self.side_mut(s);
            feed.outdated |= !pane.path.0.is_empty() && (s == side || pane.path == *folder);
        }
    }

    fn refresh(&mut self, side: Side) {
        if side == Side::Local && self.is_stuck(side) {
            self.forget_start(side);
            return self.open_local();
        }
        let (pane, feed) = self.side(side);
        if side == Side::Local && feed.worker.is_none() {
            return self.open_local();
        }
        // What is on its way will be fresh, and may be another folder.
        if pane.loading {
            return;
        }
        let path = Some(pane.path.clone()).filter(|p| !p.0.is_empty());
        self.list(side, path, None, true);
    }

    /// Opens the folder under the cursor.
    fn enter(&mut self) {
        let pane = self.pane();
        match pane.row(pane.cursor) {
            Some(RowRef::Up) => self.leave(),
            Some(RowRef::Entry(e)) if is_folder(e) => {
                let path = pane.path.join(&e.name);
                self.list(self.active, Some(path), None, false);
            }
            _ => {}
        }
    }

    /// To the folder above, with the cursor on the one that was left.
    fn leave(&mut self) {
        let path = &self.pane().path;
        if let Some(parent) = path.parent() {
            let left = path.file_name().to_vec();
            self.list(self.active, Some(parent), Some(left), true);
        }
    }

    /// `worker` is the number of the thread that replies.
    pub fn on_reply(&mut self, side: Side, worker: u64, reply: Reply) {
        let feed = self.side(side).1;
        if feed.worker.is_none() || worker != feed.number {
            return;
        }
        self.take_reply(side, reply);
        self.catch_up();
    }

    fn take_reply(&mut self, side: Side, reply: Reply) {
        let (pane, feed) = self.side_mut(side);
        // Every listing is answered once.
        let current = |r#gen| pane.loading && r#gen == feed.r#gen;
        match reply {
            Reply::Listing {
                r#gen,
                path,
                entries,
                focus,
            } if current(r#gen) => self.show(side, path, entries, focus),
            Reply::ListFailed { r#gen, error } if current(r#gen) => match error {
                FsError::Disconnected(why) => self.lost(side, &why),
                error => self.not_listed(side, &error),
            },
            Reply::Listing { .. } | Reply::ListFailed { .. } => {}
            Reply::OpFailed(FsError::Disconnected(why)) => self.lost(side, &why),
            Reply::Deleting { done: now } => {
                if let Dialog::Deleting { done, .. } = &mut self.dialog {
                    *done = now;
                }
            }
            answer => match feed.requests.pop_front() {
                Some(r) if self.dialog.request() == Some(r.id) => self.on_answer(side, answer),
                // The user has not waited for it.
                Some(Request {
                    naming: Some(naming),
                    ..
                }) => match answer {
                    Reply::OpFailed(e) => self.notice = Some(naming.failure(&e)),
                    _ => self.changed_in(side, &naming.parent),
                },
                _ => {}
            },
        }
    }

    /// `answer` is what the dialog is waiting for.
    fn on_answer(&mut self, side: Side, answer: Reply) {
        if self.is_busy() {
            self.ended = Some(Instant::now());
        }
        match (std::mem::replace(&mut self.dialog, Dialog::None), answer) {
            (Dialog::Mkdir(edit) | Dialog::Rename { edit, .. }, Reply::Changed { focus: name }) => {
                self.changed_in(side, &edit.parent);
                self.list(side, Some(edit.parent), Some(name.clone()), true);
                self.side_mut(side).1.made = Some(name);
            }
            (Dialog::Mkdir(edit), Reply::OpFailed(e)) => {
                self.dialog = Dialog::Mkdir(edit.failed(&e));
            }
            (Dialog::Rename { from, edit }, Reply::OpFailed(e)) => {
                let edit = edit.failed(&e);
                self.dialog = Dialog::Rename { from, edit };
            }
            (Dialog::Counting { chosen, .. }, Reply::Counted(count)) => {
                self.to_copy = self.still_to_copy(&chosen);
                self.ask_whether_to_delete(chosen, count);
            }
            (
                Dialog::Deleting { folder, total, .. },
                Reply::Deleted {
                    done,
                    errors,
                    cancelled,
                },
            ) => {
                self.changed_in(side, &folder);
                if errors.is_empty() && !cancelled {
                    self.notice = Some(tr!(fm_deleted, counted(done as usize, Noun::Item)));
                    return;
                }
                let lost = match errors.last() {
                    Some((_, FsError::Disconnected(why))) => Some(why.clone()),
                    _ => None,
                };
                self.dialog = Dialog::DeleteReport {
                    done,
                    total,
                    cancelled,
                    errors,
                };
                if let Some(why) = lost {
                    self.lost(side, &why);
                }
            }
            (_, Reply::OpFailed(e)) => self.notice = Some(safe(&e.to_string())),
            _ => {}
        }
    }

    fn show(
        &mut self,
        side: Side,
        path: FsPath,
        entries: Vec<super::fs::Entry>,
        focus: Option<Vec<u8>>,
    ) {
        let typing = self.active == side && matches!(self.dialog, Dialog::Filter);
        if side == Side::Remote {
            self.link = Remote::Ready;
        }
        let (pane, feed) = self.side_mut(side);
        // It was for the names in the other folder.
        if path != pane.path && !pane.filter().is_empty() && !typing {
            pane.set_filter(String::new());
        }
        feed.start = None;
        feed.asked = None;
        pane.set_listing(path, entries, focus.as_deref());
        if let Some(name) = feed.made.take()
            && pane.current().is_none_or(|e| e.name != name)
            && pane.entries().iter().any(|e| e.name == name)
        {
            self.notice = Some(tr!(fm_out_of_sight, display_name(&name)));
        }
    }

    /// The connection works, but the folder cannot be opened.
    fn not_listed(&mut self, side: Side, error: &FsError) {
        if side == Side::Remote {
            self.link = Remote::Ready;
        }
        let (pane, feed) = self.side_mut(side);
        pane.loading = false;
        let asked = feed.asked.take().and_then(|(path, _)| path);
        if feed.start.take().is_some() && pane.path.0.is_empty() {
            return self.list(side, None, None, true);
        }
        pane.error = Some(Problem {
            reason: safe(&error.to_string()),
            folder: asked.map(|path| path.display()),
        });
    }

    /// The thread of the pane can do nothing more.
    fn lost(&mut self, side: Side, why: &str) {
        let awaited = self.dialog.request();
        let requests = std::mem::take(&mut self.side_mut(side).1.requests);
        let abandoned = requests.into_iter().filter(|r| Some(r.id) != awaited);
        if let Some(naming) = abandoned.filter_map(|r| r.naming).next() {
            self.notice = Some(naming.failure(&FsError::Disconnected(why.into())));
        }
        match side {
            Side::Remote => self.fail(why),
            Side::Local => {
                self.local.loading = false;
                self.local.error = Some(Problem {
                    reason: safe(why),
                    folder: None,
                });
                self.local_feed.worker = None;
                if self.active == Side::Local {
                    self.end_dialog(why);
                }
            }
        }
    }

    // ------------------------------------------------- folders, names, deletion

    /// To the thread of the active pane. `None`: there is no thread.
    fn request(&mut self, cmd: Cmd) -> Option<u64> {
        let id = self.last_request + 1;
        let naming = match &cmd {
            Cmd::Mkdir { parent, name } => Some((parent, None, name)),
            Cmd::Rename { parent, from, to } => Some((parent, Some(from), to)),
            _ => None,
        };
        let naming = naming.map(|(parent, from, to)| Naming {
            parent: parent.clone(),
            from: from.cloned(),
            to: to.clone(),
        });
        let feed = self.side_mut(self.active).1;
        feed.worker.as_ref()?.send(cmd);
        feed.requests.push_back(Request { id, naming });
        self.last_request = id;
        Some(id)
    }

    fn ask_folder_name(&mut self) {
        let parent = self.pane().path.clone();
        if !parent.0.is_empty() {
            self.dialog = Dialog::Mkdir(NameInput::new(parent, ""));
        }
    }

    /// For the entry under the cursor, whatever is marked.
    fn ask_new_name(&mut self) {
        let pane = self.pane();
        let Some(from) = pane.current().map(|e| e.name.clone()) else {
            return;
        };
        // What cannot be shown as it is would be changed without a word.
        let text = std::str::from_utf8(&from).ok();
        let text = text.filter(|t| display_name(t.as_bytes()) == *t);
        let edit = NameInput::new(pane.path.clone(), text.unwrap_or_default());
        self.dialog = Dialog::Rename { from, edit };
    }

    /// `from` is the old name, if there is one.
    fn on_name_key(&mut self, from: Option<Vec<u8>>, mut edit: NameInput, k: KeyEvent) {
        match k.code {
            KeyCode::Esc => return,
            _ if edit.request.is_some() => {}
            KeyCode::Enter => {
                let name = edit.input.value().into_bytes();
                if from.as_ref() == Some(&name) {
                    return;
                }
                let valid = match self.active {
                    Side::Local => valid_local_name(&name),
                    Side::Remote => valid_name(&name),
                };
                if valid {
                    let parent = edit.parent.clone();
                    let request = self.request(match from.clone() {
                        Some(from) => Cmd::Rename {
                            parent,
                            from,
                            to: name,
                        },
                        None => Cmd::Mkdir { parent, name },
                    });
                    // Without a thread the error is why.
                    if request.is_some() {
                        edit.error = None;
                        edit.request = request;
                    }
                } else {
                    edit.error = Some(tr!(fm_bad_name).into());
                }
            }
            _ => {
                let has_worker = self.side(self.active).1.worker.is_some();
                if edit.input.handle(k) && has_worker {
                    edit.error = None;
                }
            }
        }
        self.dialog = match from {
            Some(from) => Dialog::Rename { from, edit },
            None => Dialog::Mkdir(edit),
        };
    }

    /// Counts what would be deleted; the question comes after that.
    fn ask_to_delete(&mut self) {
        let pane = self.pane();
        let targets = pane.targets().into_iter();
        // Not `is_folder`: of a link to a folder, only the link is deleted.
        let path = |e: &super::fs::Entry| (pane.path.join(&e.name), e.meta.kind == Kind::Dir);
        let paths: Vec<_> = targets.map(path).collect();
        let hidden = pane.hidden_marks();
        let folder = pane.path.clone();
        if paths.is_empty() {
            if hidden > 0 {
                self.notice = Some(tr!(fm_all_hidden, hidden));
            }
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let request = self.request(Cmd::Count {
            paths: paths.clone(),
            cancel: cancel.clone(),
        });
        if let Some(request) = request {
            self.dialog = Dialog::Counting {
                chosen: Chosen {
                    folder,
                    paths,
                    hidden,
                },
                cancel,
                request,
            };
        }
    }

    /// Shows the question. It has to be read before `y` counts.
    fn ask_whether_to_delete(&mut self, chosen: Chosen, count: u64) {
        self.reading.start_over();
        self.dialog = Dialog::ConfirmDelete { chosen, count };
    }

    /// How many files the queue could not copy any more without what is chosen.
    fn still_to_copy(&self, chosen: &Chosen) -> usize {
        let dir = match self.active {
            Side::Local => Direction::Upload,
            Side::Remote => Direction::Download,
        };
        (self.uncopied)(&self.host, dir, &chosen.paths)
    }

    fn delete(&mut self, chosen: Chosen, total: u64) {
        let cancel = Arc::new(AtomicBool::new(false));
        let request = self.request(Cmd::Delete {
            paths: chosen.paths,
            cancel: cancel.clone(),
        });
        if let Some(request) = request {
            self.dialog = Dialog::Deleting {
                folder: chosen.folder,
                done: 0,
                total,
                cancel,
                request,
            };
        }
    }

    /// What `y` agrees to. `what` is `Chosen::what`, or as much of it as there is
    /// room for.
    pub fn question(&self, what: &str, total: u64) -> String {
        let place = match self.active {
            Side::Local => tr!(fm_on_this_computer).to_string(),
            Side::Remote => tr!(fm_on_host, display_name(self.host.as_bytes())),
        };
        tr!(
            fm_delete_question,
            what,
            counted(total as usize, Noun::Item),
            place
        )
    }

    /// For tests: as if this long had passed since everything so far.
    #[cfg(test)]
    pub fn pass_time(&mut self, time: Duration) {
        self.reading.pass_time(time);
        self.ended = self.ended.and_then(|t| t.checked_sub(time));
    }

    // ---------------------------------------------------------------- copying

    /// What is marked or under the cursor, to the folder that the other pane shows now.
    fn copy(&mut self) -> Action {
        let (dir, dest) = match self.active {
            Side::Local => (Direction::Upload, &self.remote.path),
            Side::Remote => (Direction::Download, &self.local.path),
        };
        if self.link != Remote::Ready {
            self.notice = Some(tr!(fm_copy_no_link).into());
            return Action::Stay;
        }
        // It has not shown a folder yet.
        if dest.0.is_empty() {
            return Action::Stay;
        }
        let dest = dest.clone();
        let pane = self.side(self.active).0;
        let hidden = pane.hidden_marks();
        let (mut names, mut sources, mut others) = (Vec::new(), Vec::new(), Vec::new());
        for e in pane.targets() {
            let kind = match e.meta.kind {
                Kind::Symlink => e.target,
                kind => Some(kind),
            };
            match kind {
                // A link to a folder that was chosen itself is copied as a folder.
                Some(Kind::Dir | Kind::File) => {
                    names.push(e.name.clone());
                    sources.push((pane.path.join(&e.name), is_folder(e)));
                }
                Some(Kind::Symlink | Kind::Other) | None => others.push(display_name(&e.name)),
            }
        }
        let mut notices = Vec::new();
        match &others[..] {
            [] => {}
            [one] => notices.push(tr!(fm_copy_not_a_file, one)),
            several => notices.push(tr!(fm_copy_not_a_file, several.len())),
        }
        if hidden > 0 {
            notices.push(match sources.is_empty() && others.is_empty() {
                true => tr!(fm_copy_all_hidden, hidden),
                false => tr!(fm_copy_hidden, hidden),
            });
        }
        self.notice = (!notices.is_empty()).then(|| notices.join(" · "));
        if sources.is_empty() {
            return Action::Stay;
        }
        // The marks of what is not copied stay.
        let marks = &mut self.pane().marks;
        for name in names {
            marks.remove(&name);
        }
        self.copied = Some(Instant::now());
        Action::Copy { dir, sources, dest }
    }

    /// Something was copied to `folder`. Only a pane that shows it is listed again, now
    /// or as soon as it can be.
    pub fn copied_to(&mut self, host: &str, dir: Direction, folder: &FsPath) {
        let side = match dir {
            Direction::Upload if host != self.host => return,
            Direction::Upload => Side::Remote,
            Direction::Download => Side::Local,
        };
        let (pane, feed) = self.side_mut(side);
        feed.outdated |= pane.path == *folder;
        self.catch_up();
    }

    // ---------------------------------------------------------------- input

    /// Everything but Ctrl+C, which closes any window.
    pub fn on_key(&mut self, k: KeyEvent) -> Action {
        // Meant for what has just ended by itself. The question can always be left.
        if matches!(k.code, KeyCode::Esc | KeyCode::Enter)
            && !matches!(self.dialog, Dialog::ConfirmDelete { .. })
            && self.ended.is_some_and(|t| t.elapsed() < TIME_TO_READ)
        {
            self.ended = Some(Instant::now());
            return Action::Stay;
        }
        let copied = self.copied.take();
        if k.code == KeyCode::Char('c')
            && !has_modifier(k)
            && copied.is_some_and(|t| t.elapsed() < HELD)
        {
            self.copied = Some(Instant::now());
            return Action::Stay;
        }
        // One that comes while a dialog is open stays until that is closed.
        if matches!(self.dialog, Dialog::None) {
            self.notice = None;
        }
        let action = self.on_dialog_key(k);
        if matches!(k.code, KeyCode::Char('y' | 'Y')) {
            self.reading.pressed();
        }
        self.catch_up();
        action
    }

    fn on_dialog_key(&mut self, k: KeyEvent) -> Action {
        match std::mem::replace(&mut self.dialog, Dialog::None) {
            Dialog::None => return self.on_plain_key(k),
            Dialog::Filter => self.on_filter_key(k),
            Dialog::Goto(input) => self.on_goto_key(input, k),
            Dialog::Help => {
                let closes = [KeyCode::Esc, KeyCode::Enter, KeyCode::Char('q')];
                if !closes.contains(&k.code) && k.code != KeyCode::Char('?') {
                    self.dialog = Dialog::Help;
                }
            }
            Dialog::Mkdir(edit) => self.on_name_key(None, edit, k),
            Dialog::Rename { from, edit } => self.on_name_key(Some(from), edit, k),
            Dialog::Counting { cancel, .. } if k.code == KeyCode::Esc => {
                cancel.store(true, Ordering::Relaxed);
            }
            Dialog::ConfirmDelete { chosen, count } => match k.code {
                KeyCode::Esc | KeyCode::Char('n' | 'N') => {}
                KeyCode::Char('y' | 'Y') if !has_modifier(k) && self.reading.done() => {
                    let to_copy = self.still_to_copy(&chosen);
                    if to_copy > self.to_copy {
                        // The user has agreed to lose fewer.
                        self.to_copy = to_copy;
                        self.ask_whether_to_delete(chosen, count);
                    } else {
                        self.delete(chosen, count);
                    }
                }
                _ => self.dialog = Dialog::ConfirmDelete { chosen, count },
            },
            dialog @ (Dialog::Counting { .. } | Dialog::Deleting { .. }) => {
                // The window stays until the thread has stopped.
                if let (Dialog::Deleting { cancel, .. }, KeyCode::Esc) = (&dialog, k.code) {
                    cancel.store(true, Ordering::Relaxed);
                }
                self.dialog = dialog;
            }
            report @ Dialog::DeleteReport { .. } => {
                let closes = [KeyCode::Esc, KeyCode::Enter, KeyCode::Char('q')];
                if !closes.contains(&k.code) {
                    self.dialog = report;
                }
            }
        }
        Action::Stay
    }

    fn on_plain_key(&mut self, k: KeyEvent) -> Action {
        if has_modifier(k) {
            return Action::Stay;
        }
        let ready = self.is_ready(self.active);
        match k.code {
            KeyCode::Tab | KeyCode::BackTab => {
                self.active = match self.active {
                    Side::Local => Side::Remote,
                    Side::Remote => Side::Local,
                };
            }
            KeyCode::Char('?') => self.dialog = Dialog::Help,
            KeyCode::Char('q') => return Action::Close,
            KeyCode::Char('Q') => return Action::OpenQueue,
            // Also tells why it cannot be done.
            KeyCode::Char('c') => return self.copy(),
            KeyCode::Char('R') => {
                self.refresh(Side::Local);
                if self.is_stuck(Side::Remote) {
                    self.forget_start(Side::Remote);
                    return Action::Reconnect;
                }
                match self.link {
                    Remote::Ready => self.refresh(Side::Remote),
                    Remote::Failed(_) => return Action::Reconnect,
                    Remote::Connecting => {}
                }
            }
            KeyCode::Esc => {
                let pane = self.pane();
                if ready && !pane.filter().is_empty() {
                    pane.set_filter(String::new());
                } else if ready && !pane.marks.is_empty() {
                    pane.marks.clear();
                } else {
                    return Action::Close;
                }
            }
            // The rest is about entries, which must be on the screen.
            _ if ready => self.on_pane_key(k.code),
            _ => {}
        }
        Action::Stay
    }

    fn on_pane_key(&mut self, code: KeyCode) {
        let page = self.side(self.active).1.rows.height.max(2) as isize - 1;
        let pane = self.pane();
        match code {
            KeyCode::Down | KeyCode::Char('j') => pane.move_by(1),
            KeyCode::Up | KeyCode::Char('k') => pane.move_by(-1),
            KeyCode::PageDown => pane.move_by(page),
            KeyCode::PageUp => pane.move_by(-page),
            KeyCode::Home => pane.move_by(isize::MIN),
            KeyCode::End => pane.move_by(isize::MAX),
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => self.enter(),
            KeyCode::Backspace | KeyCode::Left | KeyCode::Char('h') => self.leave(),
            KeyCode::Char(' ') => {
                pane.toggle_mark();
                pane.move_by(1);
            }
            KeyCode::Char('*') => pane.invert_marks(),
            KeyCode::Char('.') => pane.set_hidden(!pane.hidden()),
            KeyCode::Char('s') => pane.set_sort(match pane.sort() {
                SortBy::Name => SortBy::Size,
                SortBy::Size => SortBy::Date,
                SortBy::Date => SortBy::Name,
            }),
            KeyCode::Char('S') => pane.set_reverse(!pane.reverse()),
            KeyCode::Char('/') => self.dialog = Dialog::Filter,
            KeyCode::Char('g') => self.dialog = Dialog::Goto(TextArea::new("")),
            // The thread may have ended; the pane says so.
            _ if self.side(self.active).1.worker.is_none() => {}
            KeyCode::Char('n') => self.ask_folder_name(),
            KeyCode::Char('r') => self.ask_new_name(),
            KeyCode::Char('d') | KeyCode::Delete => self.ask_to_delete(),
            _ => {}
        }
    }

    fn on_filter_key(&mut self, k: KeyEvent) {
        let pane = self.pane();
        match k.code {
            KeyCode::Esc => return pane.set_filter(String::new()),
            KeyCode::Enter | KeyCode::Tab => return,
            KeyCode::Down => pane.move_by(1),
            KeyCode::Up => pane.move_by(-1),
            _ => {
                let mut input = TextArea::new(pane.filter());
                if input.handle(k) && input.value() != pane.filter() {
                    pane.set_filter(input.value());
                }
            }
        }
        self.dialog = Dialog::Filter;
    }

    fn on_goto_key(&mut self, mut input: TextArea, k: KeyEvent) {
        match k.code {
            KeyCode::Esc => return,
            KeyCode::Enter => {
                let typed = input.value();
                if !typed.trim().is_empty() {
                    let path = typed_path(self.active, &self.pane().path, &typed);
                    self.list(self.active, Some(path), None, false);
                }
                return;
            }
            _ => {
                input.handle(k);
            }
        }
        self.dialog = Dialog::Goto(input);
    }

    pub fn on_mouse(&mut self, m: MouseEvent) {
        if !matches!(self.dialog, Dialog::None | Dialog::Filter) {
            return;
        }
        let at = Position::new(m.column, m.row);
        let sides = [Side::Local, Side::Remote];
        let Some(side) = sides
            .into_iter()
            .find(|s| self.side(*s).1.area.contains(at))
        else {
            return;
        };
        let ready = self.is_ready(side);
        let (pane, feed) = self.side_mut(side);
        let row = pane.offset + usize::from(m.row.saturating_sub(feed.rows.y));
        let on_row = ready && feed.rows.contains(at) && row < pane.len();
        match m.kind {
            MouseEventKind::ScrollDown if ready => pane.move_by(1),
            MouseEventKind::ScrollUp if ready => pane.move_by(-1),
            MouseEventKind::Down(MouseButton::Left) => {
                if on_row {
                    pane.cursor = row;
                }
                self.active = side;
                self.dialog = Dialog::None;
                let last = self.last_click.take();
                if !on_row {
                    return;
                }
                let double = last.is_some_and(|(t, s, r)| {
                    (s, r) == (side, row) && t.elapsed() < Duration::from_millis(400)
                });
                if double {
                    self.enter();
                } else {
                    self.last_click = Some((Instant::now(), side, row));
                }
            }
            _ => {}
        }
    }
}

impl NameInput {
    fn new(parent: FsPath, text: &str) -> NameInput {
        NameInput {
            parent,
            input: TextArea::new(text),
            error: None,
            request: None,
        }
    }

    fn failed(mut self, e: &FsError) -> NameInput {
        self.request = None;
        self.error = Some(naming_error(self.input.value().as_bytes(), e));
        self
    }
}

pub(super) fn has_modifier(k: KeyEvent) -> bool {
    k.modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
}

/// `~` is the home folder of that side, which on a server is where the channel
/// starts. What is not absolute is relative to `base`.
fn typed_path(side: Side, base: &FsPath, typed: &str) -> FsPath {
    let typed = typed.trim();
    // Windows accepts both slashes, `FsPath` has only one.
    let slashes = |s: &str| match cfg!(windows) {
        true => s.replace('\\', "/"),
        false => s.to_string(),
    };
    if typed == "~" || typed.starts_with("~/") {
        return match side {
            Side::Local => {
                let path = crate::sshconfig::expand_tilde(typed);
                FsPath(slashes(&path.to_string_lossy()).into_bytes())
            }
            Side::Remote => FsPath(format!(".{}", &typed[1..]).into_bytes()),
        };
    }
    let absolute = match side {
        Side::Local => std::path::Path::new(typed).is_absolute(),
        Side::Remote => typed.starts_with('/'),
    };
    let typed = match side {
        Side::Local => slashes(typed),
        Side::Remote => typed.to_string(),
    };
    match absolute {
        true => FsPath(typed.into_bytes()),
        false => base.join(typed.as_bytes()),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::files::fs::{Entry, Kind, Meta};
    use crate::files::local::LocalFs;
    use crate::files::testing::{Faults, FaultyFs};
    use ratatui::crossterm::event::KeyModifiers;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc::{Receiver, channel};
    use std::time::Duration;

    fn p(s: &str) -> FsPath {
        FsPath(s.as_bytes().to_vec())
    }

    fn fs_path(p: &Path) -> FsPath {
        FsPath(p.as_os_str().as_bytes().to_vec())
    }

    fn entry(name: &str, kind: Kind) -> Entry {
        Entry {
            name: name.as_bytes().to_vec(),
            meta: Meta {
                kind,
                size: 1,
                mtime: None,
                mode: None,
                owner: None,
            },
            target: None,
        }
    }

    fn press(m: &mut Manager, keys: &str) -> Action {
        let mut action = Action::Stay;
        for c in keys.chars() {
            action = key(m, KeyCode::Char(c));
        }
        action
    }

    fn key(m: &mut Manager, code: KeyCode) -> Action {
        m.on_key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn new(start: (FsPath, FsPath)) -> (Manager, Receiver<FilesMsg>) {
        let (tx, rx) = channel();
        (Manager::new(7, "web-1".into(), start, tx), rx)
    }

    /// Without threads: both panes show `/work` with a few entries.
    fn still() -> Manager {
        let (mut m, _) = new((p(""), p("")));
        for pane in [&mut m.local, &mut m.remote] {
            let entries = vec![
                entry("docs", Kind::Dir),
                entry("a", Kind::File),
                entry("add", Kind::File),
            ];
            pane.set_listing(p("/work"), entries, None);
        }
        m.link = Remote::Ready;
        m
    }

    fn names(pane: &Pane) -> Vec<String> {
        let rows = pane.rows();
        let name = |r: &RowRef<'_>| match r {
            RowRef::Up => "..".into(),
            RowRef::Entry(e) => display_name(&e.name),
        };
        rows.iter().map(name).collect()
    }

    fn current(pane: &Pane) -> String {
        pane.current()
            .map_or("..".into(), |e| display_name(&e.name))
    }

    fn next(rx: &Receiver<FilesMsg>) -> (Side, u64, Reply) {
        match rx.recv_timeout(Duration::from_secs(10)).unwrap() {
            FilesMsg::Pane {
                manager: 7,
                side,
                worker,
                reply,
            } => (side, worker, reply),
            _ => panic!("not for this manager"),
        }
    }

    fn step(m: &mut Manager, rx: &Receiver<FilesMsg>) {
        let (side, worker, reply) = next(rx);
        m.on_reply(side, worker, reply);
    }

    fn local_disk() -> Open {
        Box::new(|| {
            Ok(Connection {
                fs: Box::new(LocalFs),
                kill: None,
            })
        })
    }

    /// Both panes on a temporary folder, listed.
    fn live() -> (tempfile::TempDir, Manager, Receiver<FilesMsg>) {
        let dir = tempfile::tempdir().unwrap();
        for d in ["one/two", "three"] {
            std::fs::create_dir_all(dir.path().join(d)).unwrap();
        }
        std::fs::write(dir.path().join("file"), "x").unwrap();
        let root = fs_path(&dir.path().canonicalize().unwrap());
        let (mut m, rx) = new((root.clone(), root));
        m.open_local();
        step(&mut m, &rx);
        m.open_remote(local_disk());
        step(&mut m, &rx);
        (dir, m, rx)
    }

    #[test]
    fn esc_order() {
        let mut m = still();
        press(&mut m, "j /a");
        assert_eq!(key(&mut m, KeyCode::Enter), Action::Stay);
        assert_eq!(m.local.filter(), "a");
        assert_eq!(key(&mut m, KeyCode::Esc), Action::Stay);
        assert_eq!(m.local.filter(), "");
        assert_eq!(m.local.marks.len(), 1);
        assert_eq!(key(&mut m, KeyCode::Esc), Action::Stay);
        assert!(m.local.marks.is_empty());
        assert_eq!(key(&mut m, KeyCode::Esc), Action::Close);
        press(&mut m, "/a");
        // While typing it ends the filter in one go.
        assert_eq!(key(&mut m, KeyCode::Esc), Action::Stay);
        assert_eq!(m.local.filter(), "");
        assert_eq!(key(&mut m, KeyCode::Esc), Action::Close);
        press(&mut m, "/a");
        key(&mut m, KeyCode::Enter);
        assert_eq!(press(&mut m, "q"), Action::Close);
    }

    #[test]
    fn letters_are_text_in_filter() {
        let mut m = still();
        press(&mut m, "/d");
        assert_eq!(names(&m.local), ["..", "docs", "add"]);
        press(&mut m, "d q");
        assert_eq!(m.local.filter(), "dd q");
        assert!(m.local.marks.is_empty());
        key(&mut m, KeyCode::Backspace);
        key(&mut m, KeyCode::Backspace);
        assert_eq!(names(&m.local), ["..", "add"]);
        assert_eq!(m.remote.filter(), "");
    }

    #[test]
    fn keys_act_on_the_active_pane() {
        let mut m = still();
        key(&mut m, KeyCode::Tab);
        assert_eq!(m.active, Side::Remote);
        press(&mut m, "j  ");
        assert_eq!(m.remote.marks.len(), 2);
        assert_eq!(current(&m.remote), "add");
        press(&mut m, "*sS.");
        assert_eq!(m.remote.marks.len(), 1);
        assert_eq!(m.remote.sort(), SortBy::Size);
        assert!(m.remote.reverse() && m.remote.hidden());
        assert!(m.local.marks.is_empty() && !m.local.hidden() && !m.local.reverse());
    }

    #[test]
    fn enter_and_backspace() {
        let (_dir, mut m, rx) = live();
        assert_eq!(names(&m.local), ["..", "one", "three", "file"]);
        let root = m.local.path.clone();
        key(&mut m, KeyCode::End);
        key(&mut m, KeyCode::Enter);
        assert!(!m.local.loading, "a file does not open");
        // What was typed to find a folder does not hide what is in it.
        press(&mut m, "/on");
        key(&mut m, KeyCode::Enter);
        key(&mut m, KeyCode::Down);
        press(&mut m, " l");
        step(&mut m, &rx);
        assert_eq!(m.local.path, root.join(b"one"));
        assert_eq!(names(&m.local), ["..", "two"]);
        assert_eq!(m.remote.path, root);
    }

    #[test]
    fn backspace_focuses_left_folder() {
        let (_dir, mut m, rx) = live();
        let root = m.local.path.clone();
        for up in [KeyCode::Backspace, KeyCode::Enter] {
            press(&mut m, "gthree");
            key(&mut m, KeyCode::Enter);
            step(&mut m, &rx);
            assert_eq!(m.local.path, root.join(b"three"));
            // The cursor is on "..", which goes the same way.
            key(&mut m, up);
            step(&mut m, &rx);
            assert_eq!(m.local.path, root);
            assert_eq!(current(&m.local), "three");
        }
    }

    #[test]
    fn goto_path_errors_leave_the_pane() {
        let (dir, mut m, rx) = live();
        let before = names(&m.local);
        press(&mut m, "gone");
        assert_eq!(key(&mut m, KeyCode::Esc), Action::Stay);
        assert!(!m.local.loading);
        press(&mut m, "gmissing/x");
        key(&mut m, KeyCode::Enter);
        step(&mut m, &rx);
        let problem = m.local.error.clone().unwrap();
        assert!(problem.folder.unwrap().ends_with("/missing/x"));
        assert_eq!(problem.reason, "no such file or directory");
        assert!(!m.local.loading);
        assert_eq!(names(&m.local), before);
        // The next listing takes the error away.
        std::fs::write(dir.path().join("new"), "").unwrap();
        press(&mut m, "R");
        step(&mut m, &rx);
        step(&mut m, &rx);
        assert_eq!(m.local.error, None);
        assert!(names(&m.local).contains(&"new".to_string()));
        assert!(names(&m.remote).contains(&"new".to_string()));
    }

    #[test]
    fn typed_paths() {
        let base = p("/work");
        for side in [Side::Local, Side::Remote] {
            assert_eq!(typed_path(side, &base, "/etc"), p("/etc"));
            assert_eq!(typed_path(side, &base, " a/b "), p("/work/a/b"));
            assert_eq!(typed_path(side, &base, "~x"), p("/work/~x"));
        }
        assert_eq!(typed_path(Side::Remote, &base, "~"), p("."));
        assert_eq!(typed_path(Side::Remote, &base, "~/a"), p("./a"));
        let home = fs_path(&crate::sshconfig::home());
        assert_eq!(typed_path(Side::Local, &base, "~"), home);
        assert_eq!(typed_path(Side::Local, &base, "~/a"), home.join(b"a"));
    }

    #[test]
    fn stale_listing_ignored() {
        let (_dir, mut m, rx) = live();
        let root = m.local.path.clone();
        press(&mut m, "gone");
        key(&mut m, KeyCode::Enter);
        let (_, worker, old) = next(&rx);
        press(&mut m, "gthree");
        key(&mut m, KeyCode::Enter);
        m.on_reply(Side::Local, worker, old);
        assert_eq!(m.local.path, root);
        assert!(m.local.loading);
        let r#gen = m.local_feed.r#gen;
        let error = FsError::Disconnected("old".into());
        m.on_reply(
            Side::Local,
            worker,
            Reply::ListFailed {
                r#gen: r#gen - 1,
                error,
            },
        );
        assert_eq!(m.local.error, None);
        step(&mut m, &rx);
        assert_eq!(m.local.path, root.join(b"three"));
    }

    #[test]
    fn lost_connection_and_reconnect() {
        let (_dir, mut m, rx) = live();
        let root = m.remote.path.clone();
        assert!(m.link == Remote::Ready);
        key(&mut m, KeyCode::Tab);
        press(&mut m, "R");
        let r#gen = m.remote_feed.r#gen;
        let error = FsError::Disconnected("broken\npipe\x1b[2J".into());
        let worker = m.remote_feed.number;
        m.on_reply(Side::Remote, worker, Reply::ListFailed { r#gen, error });
        assert!(m.link == Remote::Failed("broken pipe\u{fffd}[2J".into()));
        assert!(!m.remote.loading);
        // What is not on the screen cannot be changed.
        press(&mut m, " *g/");
        assert!(m.remote.marks.is_empty());
        assert!(matches!(m.dialog, Dialog::None));
        assert_eq!(press(&mut m, "R"), Action::Reconnect);
        m.log_in(Box::new(|| Ok(())));
        assert!(!m.remote.loading);
        assert_ne!(press(&mut m, "R"), Action::Reconnect);
        m.open_remote(local_disk());
        while m.link != Remote::Ready {
            match rx.recv_timeout(Duration::from_secs(10)).unwrap() {
                FilesMsg::Pane {
                    side,
                    worker,
                    reply,
                    ..
                } => m.on_reply(side, worker, reply),
                FilesMsg::Login { .. } | FilesMsg::QueueLogin { .. } => {}
            }
        }
        assert_eq!(m.remote.path, root);
    }

    /// Hangs until the sender is dropped, then works.
    fn hanging() -> (Sender<()>, Open) {
        let (tx, rx) = channel::<()>();
        let open = local_disk();
        let open = move || {
            let _ = rx.recv();
            open()
        };
        (tx, Box::new(open))
    }

    fn make_late(feed: &mut Feed) {
        let (_, since) = feed.asked.as_mut().unwrap();
        *since -= Duration::from_secs(4);
    }

    #[test]
    fn refresh_replaces_a_stuck_worker() {
        let (_dir, mut m, rx) = live();
        let root = m.local.path.clone();
        let (release, stuck) = hanging();
        m.open(Side::Local, stuck);
        m.local.move_by(2);
        press(&mut m, "R");
        // The answer of the other pane.
        assert_eq!(next(&rx).0, Side::Remote);
        m.remote.loading = false;
        assert!(rx.recv_timeout(Duration::from_millis(50)).is_err());
        make_late(&mut m.local_feed);
        press(&mut m, "R");
        while m.local.loading {
            step(&mut m, &rx);
        }
        assert_eq!(m.local.path, root);
        assert_eq!(current(&m.local), "three");
        drop(release);

        let (_release, stuck) = hanging();
        m.open_remote(stuck);
        let hint = |m: &mut Manager| {
            let theme = crate::theme::Theme::by_name("dusk", &Default::default());
            let backend = ratatui::backend::TestBackend::new(100, 20);
            let mut terminal = ratatui::Terminal::new(backend).unwrap();
            let draw =
                |f: &mut ratatui::Frame| crate::files::view::draw_manager(f, m, None, &theme);
            terminal.draw(draw).unwrap();
            let cells = terminal.backend().buffer().content();
            let screen: String = cells.iter().map(|c| c.symbol()).collect();
            screen.contains("Press R")
        };
        assert!(!hint(&mut m));
        assert_eq!(press(&mut m, "R"), Action::Stay);
        make_late(&mut m.remote_feed);
        assert!(hint(&mut m));
        assert_eq!(press(&mut m, "R"), Action::Reconnect);
        // The same once it was ready.
        m.link = Remote::Ready;
        assert!(hint(&mut m));
        assert_eq!(press(&mut m, "R"), Action::Reconnect);
    }

    #[test]
    fn channel_that_does_not_open() {
        let (mut m, rx) = new((p(""), p("")));
        m.open_remote(Box::new(|| {
            Err(FsError::Disconnected("no sftp here".into()))
        }));
        step(&mut m, &rx);
        assert!(m.link == Remote::Failed("no sftp here".into()));
        assert_eq!(key(&mut m, KeyCode::Esc), Action::Close);
    }

    #[test]
    fn remembered_folder_that_cannot_be_opened() {
        // Neither the folder nor those above it.
        let (mut m, rx) = new((p(""), p("/a\0b")));
        assert_eq!(m.dirs().1, p("/a\0b"));
        m.open_remote(local_disk());
        step(&mut m, &rx);
        assert!(m.link == Remote::Ready);
        step(&mut m, &rx);
        // Where the filesystem starts.
        let start = std::env::current_dir().unwrap().canonicalize().unwrap();
        assert_eq!(m.remote.path, fs_path(&start));
        assert_eq!(m.dirs(), (p(""), fs_path(&start)));
    }

    #[test]
    fn replaced_worker_is_not_heard() {
        let (mut m, rx) = new((p(""), p("")));
        m.open_remote(Box::new(|| panic!("on purpose")));
        let (side, worker, crash) = next(&rx);
        // Meanwhile the user has connected again.
        let (_release, stuck) = hanging();
        m.open_remote(stuck);
        m.on_reply(side, worker, crash);
        assert!(m.link == Remote::Connecting && m.remote.loading);
    }

    #[test]
    fn a_crashed_login_is_reported() {
        let (mut m, rx) = new((p(""), p("")));
        m.log_in(Box::new(|| panic!("on purpose")));
        let msg = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        let FilesMsg::Login {
            manager: 7,
            host,
            result,
        } = msg
        else {
            panic!("not about the login");
        };
        assert_eq!(host, "web-1");
        assert_eq!(result, Err(ConnectError::Failed(tr!(fm_crashed).into())));
    }

    #[test]
    fn a_crash_is_reported() {
        let (mut m, rx) = new((p(""), p("")));
        m.open_remote(Box::new(|| panic!("on purpose")));
        step(&mut m, &rx);
        assert!(matches!(m.link, Remote::Failed(_)));
    }

    #[test]
    fn mouse() {
        let (_dir, mut m, rx) = live();
        let root = m.remote.path.clone();
        let rows = Rect::new(41, 1, 38, 10);
        m.remote_feed.area = Rect::new(40, 0, 40, 12);
        m.remote_feed.rows = rows;
        let event = |kind, column, row| MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };
        let click = MouseEventKind::Down(MouseButton::Left);
        m.on_mouse(event(click, 45, 2));
        assert_eq!(m.active, Side::Remote);
        assert_eq!(current(&m.remote), "one");
        m.on_mouse(event(MouseEventKind::ScrollDown, 45, 5));
        assert_eq!(current(&m.remote), "three");
        // Below the last row.
        m.on_mouse(event(click, 45, 9));
        assert_eq!(current(&m.remote), "three");
        assert!(!m.remote.loading);
        m.on_mouse(event(click, 45, 2));
        m.on_mouse(event(click, 45, 2));
        step(&mut m, &rx);
        assert_eq!(m.remote.path, root.join(b"one"));
    }

    // ------------------------------------------------- folders, names, deletion

    fn until(m: &mut Manager, rx: &Receiver<FilesMsg>, done: impl Fn(&Manager) -> bool) {
        while !done(m) {
            step(m, rx);
        }
    }

    fn settled(m: &Manager) -> bool {
        !m.local.loading && !m.remote.loading && !m.is_busy()
    }

    /// `live`, with the server pane active and on a filesystem that can fail.
    fn faulty() -> (
        tempfile::TempDir,
        Manager,
        Receiver<FilesMsg>,
        Arc<Mutex<Faults>>,
    ) {
        let (dir, mut m, rx) = live();
        let fs = FaultyFs::new(LocalFs);
        let faults = fs.faults.clone();
        m.open_remote(Box::new(move || {
            Ok(Connection {
                fs: Box::new(fs),
                kill: None,
            })
        }));
        until(&mut m, &rx, settled);
        key(&mut m, KeyCode::Tab);
        (dir, m, rx, faults)
    }

    /// Puts the cursor of the active pane on this entry.
    fn go(m: &mut Manager, name: &str) {
        let row = names(m.pane()).iter().position(|n| n == name);
        m.pane().cursor = row.unwrap_or_else(|| panic!("no {name}"));
    }

    fn question(m: &Manager) -> String {
        match &m.dialog {
            Dialog::ConfirmDelete { chosen, count } => m.question(&chosen.what(), *count),
            _ => panic!("no question"),
        }
    }

    fn asked(m: &Manager) -> bool {
        matches!(m.dialog, Dialog::ConfirmDelete { .. })
    }

    /// Presses `d` and waits for the question.
    fn ask(m: &mut Manager, rx: &Receiver<FilesMsg>) {
        press(m, "d");
        until(m, rx, asked);
        read(m);
    }

    /// The question is on the screen, and the user takes the time to read it.
    fn read(m: &mut Manager) {
        m.reading.drawn(true);
        pause(m);
    }

    /// Longer than any key is ignored for.
    fn pause(m: &mut Manager) {
        m.pass_time(Duration::from_secs(2));
    }

    /// The name dialog that is open: its text and its error.
    fn name_input(m: &Manager) -> (String, Option<String>) {
        match &m.dialog {
            Dialog::Mkdir(edit) | Dialog::Rename { edit, .. } => {
                (edit.input.value(), edit.error.clone())
            }
            _ => panic!("no name is asked for"),
        }
    }

    /// Types it instead of what the dialog began with.
    fn submit(m: &mut Manager, name: &str) {
        m.on_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        press(m, name);
        key(m, KeyCode::Enter);
    }

    /// Blocks after every removal until the sender is dropped.
    fn hold_removals(faults: &Mutex<Faults>) -> (Sender<()>, Receiver<()>) {
        let (release, wait) = channel::<()>();
        let (tell, removed) = channel();
        faults.lock().unwrap().after_remove = Some(Box::new(move |_| {
            let _ = tell.send(());
            let _ = wait.recv_timeout(Duration::from_secs(10));
        }));
        (release, removed)
    }

    #[test]
    fn delete_needs_y_after_count() {
        let (dir, mut m, rx) = live();
        go(&mut m, "one");
        press(&mut m, "dy");
        assert!(matches!(m.dialog, Dialog::Counting { .. }));
        until(&mut m, &rx, asked);
        read(&mut m);
        for code in [KeyCode::Enter, KeyCode::Char(' '), KeyCode::Tab] {
            key(&mut m, code);
            assert!(asked(&m), "{code:?}");
        }
        m.on_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL));
        assert!(asked(&m));
        pause(&mut m);
        for no in [KeyCode::Char('n'), KeyCode::Esc] {
            assert_eq!(key(&mut m, no), Action::Stay);
            assert!(matches!(m.dialog, Dialog::None));
            press(&mut m, "y");
            pause(&mut m);
            assert!(dir.path().join("one/two").exists());
            ask(&mut m, &rx);
        }
        press(&mut m, "y");
        assert!(matches!(m.dialog, Dialog::Deleting { total: 2, .. }));
        until(&mut m, &rx, settled);
        assert!(!dir.path().join("one").exists());
        assert!(dir.path().join("three").exists() && dir.path().join("file").exists());
        assert!(matches!(m.dialog, Dialog::None));
        assert_eq!(m.notice.as_deref(), Some("Deleted: 2 items"));
        // Both panes show this folder.
        assert_eq!(names(&m.local), ["..", "three", "file"]);
        assert_eq!(names(&m.remote), ["..", "three", "file"]);
    }

    #[test]
    fn delete_text_names_host_and_count() {
        let mut m = still();
        m.active = Side::Remote;
        let folder = (p("/work/old"), true);
        let mut chosen = Chosen {
            folder: p("/work"),
            paths: vec![folder],
            hidden: 0,
        };
        assert_eq!(
            m.question(&chosen.what(), 214),
            "Permanently delete old/ (214 items) on web-1?"
        );
        chosen.paths.push((p("/work/a"), false));
        chosen.paths.push((p("/work/b"), false));
        assert_eq!(
            m.question(&chosen.what(), 214),
            "Permanently delete 3 selected (214 items) on web-1?"
        );
        m.active = Side::Local;
        chosen.paths = vec![(p("/work/a\x1b"), false)];
        assert_eq!(
            m.question(&chosen.what(), 1),
            "Permanently delete a\u{fffd} (1 item) on this computer?"
        );
    }

    #[test]
    fn delete_takes_a_link_and_not_its_folder() {
        let (dir, mut m, rx) = live();
        std::os::unix::fs::symlink(dir.path().join("one"), dir.path().join("link")).unwrap();
        press(&mut m, "R");
        until(&mut m, &rx, settled);
        go(&mut m, "link");
        ask(&mut m, &rx);
        assert_eq!(
            question(&m),
            "Permanently delete link (1 item) on this computer?"
        );
        press(&mut m, "y");
        until(&mut m, &rx, settled);
        assert!(!dir.path().join("link").is_symlink());
        assert!(dir.path().join("one/two").exists());
    }

    #[test]
    fn a_listing_does_not_change_what_is_deleted() {
        let (dir, mut m, rx) = live();
        go(&mut m, "file");
        ask(&mut m, &rx);
        // The pane moves on, and there is a file of that name as well.
        std::fs::write(dir.path().join("three/file"), "x").unwrap();
        let three = m.local.path.join(b"three");
        m.list(Side::Local, Some(three.clone()), None, false);
        until(&mut m, &rx, settled);
        assert_eq!((&m.local.path, names(&m.local).len()), (&three, 2));
        press(&mut m, "*y");
        until(&mut m, &rx, settled);
        assert!(!dir.path().join("file").exists());
        assert!(dir.path().join("three/file").exists());
    }

    #[test]
    fn hidden_marks_are_not_deleted() {
        let (dir, mut m, rx) = live();
        press(&mut m, "*/file");
        key(&mut m, KeyCode::Enter);
        ask(&mut m, &rx);
        let Dialog::ConfirmDelete { chosen, .. } = &m.dialog else {
            panic!()
        };
        assert_eq!((chosen.paths.len(), chosen.hidden), (1, 2));
        press(&mut m, "n/x");
        key(&mut m, KeyCode::Enter);
        press(&mut m, "d");
        assert!(matches!(m.dialog, Dialog::None));
        let notice = m.notice.clone().unwrap();
        assert!(notice.contains('3'), "{notice}");
        assert!(dir.path().join("file").exists() && dir.path().join("one").exists());
        // It goes away with the next key.
        key(&mut m, KeyCode::Down);
        assert_eq!(m.notice, None);
    }

    #[test]
    fn nothing_to_act_on() {
        let mut m = still();
        // On "..".
        press(&mut m, "dr");
        key(&mut m, KeyCode::Delete);
        assert!(matches!(m.dialog, Dialog::None));
        // No folder has been listed.
        let (mut m, _rx) = new((p(""), p("")));
        m.open_local();
        press(&mut m, "ndr");
        assert!(matches!(m.dialog, Dialog::None));
    }

    #[test]
    fn keys_blocked_while_deleting() {
        let (dir, mut m, rx, faults) = faulty();
        let (release, removed) = hold_removals(&faults);
        std::fs::write(dir.path().join("three/x"), "").unwrap();
        press(&mut m, "*");
        ask(&mut m, &rx);
        press(&mut m, "y");
        removed.recv_timeout(Duration::from_secs(10)).unwrap();
        let state = |m: &Manager| {
            let feed = |f: &Feed| (f.number, f.r#gen);
            (m.active, feed(&m.local_feed), feed(&m.remote_feed))
        };
        let before = state(&m);
        m.remote_feed.area = Rect::new(40, 0, 40, 12);
        m.local_feed.area = Rect::new(0, 0, 40, 12);
        m.on_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 5,
            row: 5,
            modifiers: KeyModifiers::NONE,
        });
        key(&mut m, KeyCode::Tab);
        key(&mut m, KeyCode::Enter);
        assert_eq!(press(&mut m, "cRqdny"), Action::Stay);
        assert_eq!(state(&m), before);
        let cancelled = |m: &Manager| match &m.dialog {
            Dialog::Deleting { cancel, .. } => cancel.load(Ordering::Relaxed),
            _ => panic!("the window is closed"),
        };
        assert!(!cancelled(&m));
        assert_eq!(key(&mut m, KeyCode::Esc), Action::Stay);
        assert!(cancelled(&m));
        drop(release);
        until(&mut m, &rx, settled);
        let Dialog::DeleteReport {
            done: 1,
            total: 5,
            cancelled: true,
            errors,
        } = &m.dialog
        else {
            panic!("no report")
        };
        assert!(errors.is_empty());
        assert!(!dir.path().join("file").exists() && dir.path().join("one/two").exists());
        assert_eq!(names(&m.remote), ["..", "one", "three"]);
        pause(&mut m);
        key(&mut m, KeyCode::Esc);
        assert!(matches!(m.dialog, Dialog::None));
    }

    #[test]
    fn esc_ends_the_counting() {
        let (_dir, mut m, rx) = live();
        go(&mut m, "one");
        press(&mut m, "d");
        let Dialog::Counting { cancel, .. } = &m.dialog else {
            panic!()
        };
        let cancel = cancel.clone();
        assert_eq!(press(&mut m, "RqcTy"), Action::Stay);
        assert_eq!(key(&mut m, KeyCode::Esc), Action::Stay);
        assert!(cancel.load(Ordering::Relaxed) && matches!(m.dialog, Dialog::None));
        // Whatever the answer is, it is not the one for the next question.
        go(&mut m, "file");
        press(&mut m, "d");
        step(&mut m, &rx);
        assert!(matches!(m.dialog, Dialog::Counting { .. }));
        step(&mut m, &rx);
        assert!(question(&m).contains("file (1 item)"));
    }

    #[test]
    fn dropping_manager_cancels_delete() {
        let (dir, mut m, rx, faults) = faulty();
        let (release, removed) = hold_removals(&faults);
        std::fs::write(dir.path().join("another"), "").unwrap();
        press(&mut m, "R");
        until(&mut m, &rx, settled);
        press(&mut m, "*");
        ask(&mut m, &rx);
        press(&mut m, "y");
        removed.recv_timeout(Duration::from_secs(10)).unwrap();
        drop(m);
        drop(release);
        // Both threads end, and with them the senders.
        while rx.recv_timeout(Duration::from_secs(10)).is_ok() {}
        assert_eq!(removed.try_iter().count(), 0, "it went on");
        assert!(dir.path().join("one/two").exists());
        let left = ["another", "file"].map(|f| dir.path().join(f).exists());
        assert_eq!(left.iter().filter(|e| **e).count(), 1);
    }

    #[test]
    fn errors_of_a_delete_are_reported() {
        let (dir, mut m, rx, faults) = faulty();
        faults.lock().unwrap().deny_remove = Some(b"file".to_vec());
        press(&mut m, "*");
        ask(&mut m, &rx);
        press(&mut m, "y");
        until(&mut m, &rx, settled);
        let Dialog::DeleteReport { done, errors, .. } = &m.dialog else {
            panic!()
        };
        let file = m.remote.path.join(b"file");
        assert_eq!((*done, &errors[..]), (3, &[(file, FsError::Denied)][..]));
        assert!(dir.path().join("file").exists());
        assert_eq!(names(&m.local), ["..", "file"]);
    }

    #[test]
    fn connection_lost_while_deleting() {
        let (_dir, mut m, rx, faults) = faulty();
        faults.lock().unwrap().lose_after_removals = Some(0);
        press(&mut m, "*");
        ask(&mut m, &rx);
        press(&mut m, "y");
        until(&mut m, &rx, settled);
        let Dialog::DeleteReport { errors, .. } = &m.dialog else {
            panic!("no report")
        };
        assert!(matches!(errors[0].1, FsError::Disconnected(_)));
        assert!(matches!(m.link, Remote::Failed(_)));
        assert_eq!(press(&mut m, "R"), Action::Stay);
        pause(&mut m);
        key(&mut m, KeyCode::Enter);
        assert!(matches!(m.dialog, Dialog::None));
        assert_eq!(press(&mut m, "R"), Action::Reconnect);
    }

    #[test]
    fn connection_lost_before_deleting() {
        for wait in [false, true] {
            let (_dir, mut m, rx, faults) = faulty();
            go(&mut m, "one");
            if wait {
                ask(&mut m, &rx);
                m.fail("gone");
            } else {
                faults.lock().unwrap().disconnected = true;
                press(&mut m, "d");
                until(&mut m, &rx, settled);
            }
            assert!(matches!(m.dialog, Dialog::None));
            assert_eq!(press(&mut m, "R"), Action::Reconnect);
        }
    }

    #[test]
    fn mkdir_focuses_new_folder() {
        let (dir, mut m, rx) = live();
        press(&mut m, "nsome q");
        key(&mut m, KeyCode::Enter);
        until(&mut m, &rx, |m| settled(m) && current(&m.local) == "some q");
        assert!(dir.path().join("some q").is_dir());
        assert!(matches!(m.dialog, Dialog::None));
        assert_eq!(m.notice, None);
        assert!(names(&m.remote).contains(&"some q".to_string()));
    }

    #[test]
    fn mkdir_error_keeps_input() {
        let (_dir, mut m, rx) = live();
        press(&mut m, "n");
        for bad in ["", ".", "..", "a/b"] {
            submit(&mut m, bad);
            let (text, error) = name_input(&m);
            assert_eq!((&*text, error.is_some()), (bad, true));
            assert!(m.local_feed.requests.is_empty());
        }
        submit(&mut m, "three");
        assert_eq!(name_input(&m).1, None);
        // Nothing but Esc works until the answer is there.
        key(&mut m, KeyCode::Enter);
        press(&mut m, "x");
        assert_eq!(m.local_feed.requests.len(), 1);
        step(&mut m, &rx);
        let exists = Some("three already exists".to_string());
        assert_eq!(name_input(&m), ("three".into(), exists));
        press(&mut m, "x");
        assert_eq!(name_input(&m), ("threex".into(), None));
    }

    #[test]
    fn new_name_that_is_out_of_sight() {
        let (dir, mut m, rx) = live();
        press(&mut m, "/on");
        key(&mut m, KeyCode::Enter);
        for name in ["xyz", ".on"] {
            press(&mut m, "n");
            submit(&mut m, name);
            until(&mut m, &rx, |m| settled(m) && m.notice.is_some());
            assert!(dir.path().join(name).is_dir());
            assert_eq!((m.local.filter(), m.local.hidden()), ("on", false));
            let notice = m.notice.clone().unwrap();
            assert!(notice.contains(name), "{notice}");
        }
    }

    #[test]
    fn rename_uses_cursor_not_marks() {
        let (dir, mut m, rx) = live();
        go(&mut m, "one");
        press(&mut m, " ");
        go(&mut m, "file");
        press(&mut m, "r");
        // The old name is there, with the cursor at its end.
        press(&mut m, "2");
        assert_eq!(name_input(&m).0, "file2");
        key(&mut m, KeyCode::Enter);
        until(&mut m, &rx, |m| settled(m) && current(&m.local) == "file2");
        assert!(dir.path().join("one").exists() && !dir.path().join("file").exists());
        assert_eq!(m.local.marks.len(), 1);
        // To the same name: nothing to do.
        press(&mut m, "r");
        key(&mut m, KeyCode::Enter);
        assert!(matches!(m.dialog, Dialog::None));
        assert!(m.local_feed.requests.is_empty());
    }

    #[test]
    fn rename_existing_shows_error_and_keeps_input() {
        let (dir, mut m, rx) = live();
        go(&mut m, "file");
        press(&mut m, "r");
        submit(&mut m, "one");
        step(&mut m, &rx);
        let exists = Some("one already exists".to_string());
        assert_eq!(name_input(&m), ("one".into(), exists));
        assert!(dir.path().join("file").is_file() && dir.path().join("one/two").exists());
    }

    #[test]
    fn unfaithful_names_are_not_edited() {
        let (dir, mut m, rx) = live();
        for old in [&b"caf\xe9"[..], b"a\x1bb", "a\u{202e}b".as_bytes()] {
            let old_path = dir.path().join(std::ffi::OsStr::from_bytes(old));
            // The disks of macOS take only UTF-8.
            if cfg!(target_os = "macos") && std::str::from_utf8(old).is_err() {
                continue;
            }
            std::fs::write(&old_path, "").unwrap();
            press(&mut m, "R");
            until(&mut m, &rx, settled);
            go(&mut m, &display_name(old));
            press(&mut m, "r");
            assert_eq!(name_input(&m), (String::new(), None));
            key(&mut m, KeyCode::Enter);
            assert!(name_input(&m).1.is_some() && old_path.exists());
            submit(&mut m, "plain");
            until(&mut m, &rx, |m| settled(m) && current(&m.local) == "plain");
            assert!(!old_path.exists());
            std::fs::remove_file(dir.path().join("plain")).unwrap();
        }
    }

    #[test]
    fn answer_to_an_earlier_dialog() {
        let (dir, mut m, rx) = live();
        for (name, r#new) in [("three", false), ("fresh", true)] {
            press(&mut m, "n");
            submit(&mut m, name);
            key(&mut m, KeyCode::Esc);
            assert!(matches!(m.dialog, Dialog::None));
            press(&mut m, "nother");
            until(&mut m, &rx, |m| m.local_feed.requests.is_empty());
            until(&mut m, &rx, settled);
            assert_eq!(name_input(&m), ("other".into(), None));
            // Also while the next name is typed.
            let exists = (!r#new).then_some("three already exists");
            assert_eq!(m.notice.as_deref(), exists);
            assert!(dir.path().join(name).is_dir());
            assert_eq!(names(&m.local).contains(&"fresh".to_string()), r#new);
            key(&mut m, KeyCode::Esc);
        }
    }

    #[test]
    fn no_listing_while_counting() {
        let (_dir, mut m, rx) = live();
        press(&mut m, "n");
        submit(&mut m, "new");
        key(&mut m, KeyCode::Esc);
        go(&mut m, "one");
        press(&mut m, "d");
        let before = m.local_feed.r#gen;
        step(&mut m, &rx);
        assert!(m.is_busy() && m.local_feed.r#gen == before);
        // It is made up for.
        until(&mut m, &rx, |m| asked(m) && settled(m));
        assert!(names(&m.local).contains(&"new".to_string()));
    }

    #[test]
    fn connection_lost_while_naming() {
        let (_dir, mut m, rx, faults) = faulty();
        faults.lock().unwrap().disconnected = true;
        press(&mut m, "n");
        submit(&mut m, "new");
        step(&mut m, &rx);
        assert!(matches!(m.link, Remote::Failed(_)));
        let (text, error) = name_input(&m);
        assert!(text == "new" && error.is_some());
        press(&mut m, "x");
        key(&mut m, KeyCode::Enter);
        assert!(name_input(&m).1.is_some());
        key(&mut m, KeyCode::Esc);
        assert_eq!(press(&mut m, "R"), Action::Reconnect);
    }

    #[test]
    fn refresh_forgets_a_start_folder_that_hangs() {
        let (mut m, rx) = new((p("/slow/here"), p("/slow/there")));
        let (_release, stuck) = hanging();
        m.open(Side::Local, stuck);
        let (_release2, stuck) = hanging();
        m.open_remote(stuck);
        assert_eq!(press(&mut m, "R"), Action::Stay);
        assert_eq!(m.dirs(), (p("/slow/here"), p("/slow/there")));
        make_late(&mut m.local_feed);
        make_late(&mut m.remote_feed);
        assert_eq!(press(&mut m, "R"), Action::Reconnect);
        assert_eq!(m.dirs(), (p(""), p("")));
        m.open_remote(local_disk());
        until(&mut m, &rx, settled);
        let start = fs_path(&std::env::current_dir().unwrap().canonicalize().unwrap());
        assert_eq!(m.dirs(), (start.clone(), start));
    }

    /// Lets the queue have `n` files to copy, whatever is asked for. Also returns what
    /// that was.
    #[allow(clippy::type_complexity)]
    fn with_queue(
        m: &mut Manager,
        n: usize,
    ) -> (
        Arc<AtomicUsize>,
        Receiver<(String, Direction, Vec<(FsPath, bool)>)>,
    ) {
        let left = Arc::new(AtomicUsize::new(n));
        let (tx, rx) = channel();
        let n = left.clone();
        m.uncopied = Box::new(move |host, dir, paths| {
            tx.send((host.to_string(), dir, paths.to_vec())).unwrap();
            n.load(Ordering::SeqCst)
        });
        (left, rx)
    }

    #[test]
    fn more_to_copy_asks_again() {
        let (dir, mut m, rx) = live();
        let (left, _asked) = with_queue(&mut m, 1);
        go(&mut m, "one");
        ask(&mut m, &rx);
        assert!(screen(&mut m).contains("Still to be copied: 1. They will be lost."));
        // The folder has been listed in the meantime.
        left.store(3, Ordering::SeqCst);
        press(&mut m, "y");
        assert!(asked(&m));
        // What has not been on the screen cannot have been read.
        pause(&mut m);
        press(&mut m, "y");
        assert!(asked(&m));
        pause(&mut m);
        assert!(screen(&mut m).contains("Still to be copied: 3. They will be lost."));
        m.pass_time(Duration::from_millis(400));
        press(&mut m, "y");
        assert!(asked(&m));
        // Again and again, if need be.
        read(&mut m);
        left.store(4, Ordering::SeqCst);
        press(&mut m, "y");
        assert!(asked(&m));
        assert!(dir.path().join("one/two").exists());
        // Fewer are no reason to ask.
        read(&mut m);
        left.store(2, Ordering::SeqCst);
        press(&mut m, "y");
        assert!(matches!(m.dialog, Dialog::Deleting { .. }));
        until(&mut m, &rx, settled);
        assert!(!dir.path().join("one").exists());
    }

    #[test]
    fn holding_y_does_not_answer_the_question_shown_again() {
        let (dir, mut m, rx) = live();
        let (left, _asked) = with_queue(&mut m, 1);
        go(&mut m, "one");
        ask(&mut m, &rx);
        left.store(2, Ordering::SeqCst);
        for _ in 0..100 {
            press(&mut m, "y");
            assert!(asked(&m));
            m.reading.drawn(true);
            m.pass_time(Duration::from_millis(30));
        }
        assert!(dir.path().join("one/two").exists());
    }

    #[test]
    fn queue_is_asked_about_the_chosen_side() {
        let (_dir, mut m, rx, _faults) = faulty();
        let (_, asked_for) = with_queue(&mut m, 0);
        for (side, expected) in [
            (Side::Remote, Direction::Download),
            (Side::Local, Direction::Upload),
        ] {
            m.active = side;
            go(&mut m, "one");
            ask(&mut m, &rx);
            let one = m.pane().path.join(b"one");
            // Once, however often it is drawn.
            for _ in 0..3 {
                assert!(!screen(&mut m).contains("Still to be copied"));
            }
            let calls: Vec<_> = asked_for.try_iter().collect();
            assert_eq!(calls, [("web-1".to_string(), expected, vec![(one, true)])]);
            press(&mut m, "n");
        }
    }

    #[test]
    fn early_y_does_not_confirm() {
        let (dir, mut m, rx) = live();
        go(&mut m, "one");
        press(&mut m, "d");
        until(&mut m, &rx, asked);
        // Nothing that has not been on the screen.
        pause(&mut m);
        press(&mut m, "y");
        pause(&mut m);
        assert!(asked(&m));
        m.reading.drawn(true);
        m.pass_time(Duration::from_millis(400));
        press(&mut m, "y");
        assert!(asked(&m));
        // It would have been late enough without that one.
        m.pass_time(Duration::from_millis(400));
        press(&mut m, "y");
        assert!(asked(&m));
        // The screen became too small, and then large again.
        pause(&mut m);
        for whole in [false, true] {
            m.reading.drawn(whole);
            press(&mut m, "y");
            assert!(asked(&m), "{whole}");
        }
        assert!(dir.path().join("one/two").exists());
        read(&mut m);
        m.reading.drawn(true);
        press(&mut m, "y");
        assert!(matches!(m.dialog, Dialog::Deleting { .. }));
        until(&mut m, &rx, settled);
        assert!(!dir.path().join("one").exists());
    }

    /// Whenever the question comes up, and with a long delay before the key repeats.
    #[test]
    fn held_y_does_not_confirm() {
        for delay in [30, 660] {
            let (dir, mut m, rx) = live();
            go(&mut m, "one");
            press(&mut m, "dy");
            until(&mut m, &rx, asked);
            m.reading.drawn(true);
            m.pass_time(Duration::from_millis(delay));
            for _ in 0..100 {
                press(&mut m, "y");
                assert!(asked(&m), "{delay}");
                m.reading.drawn(true);
                m.pass_time(Duration::from_millis(30));
            }
            assert!(dir.path().join("one/two").exists());
            pause(&mut m);
            press(&mut m, "y");
            assert!(!asked(&m));
        }
    }

    #[test]
    fn late_esc_does_nothing_else() {
        let late = [KeyCode::Esc, KeyCode::Enter, KeyCode::Esc];
        // Of a delete that went through.
        let (_dir, mut m, rx) = live();
        press(&mut m, "/fi");
        key(&mut m, KeyCode::Enter);
        go(&mut m, "file");
        ask(&mut m, &rx);
        press(&mut m, "y");
        until(&mut m, &rx, settled);
        for code in late {
            assert_eq!(key(&mut m, code), Action::Stay);
            m.pass_time(Duration::from_millis(400));
        }
        assert_eq!(m.local.filter(), "fi");
        assert_eq!(m.notice.as_deref(), Some("Deleted: 1 item"));
        pause(&mut m);
        key(&mut m, KeyCode::Esc);
        assert_eq!(m.local.filter(), "");
        assert_eq!(key(&mut m, KeyCode::Esc), Action::Close);

        // Of one with errors, and of counting.
        let (_dir, mut m, rx, faults) = faulty();
        faults.lock().unwrap().deny_remove = Some(b"file".to_vec());
        go(&mut m, "file");
        press(&mut m, "d");
        until(&mut m, &rx, asked);
        // Only the question itself can be left at once.
        key(&mut m, KeyCode::Enter);
        assert!(asked(&m));
        read(&mut m);
        press(&mut m, "y");
        until(&mut m, &rx, settled);
        for code in late {
            key(&mut m, code);
        }
        assert!(matches!(m.dialog, Dialog::DeleteReport { .. }));

        // Of one whose thread is gone.
        for wait in [false, true] {
            let (_dir, mut m, rx, _) = faulty();
            go(&mut m, "one");
            if wait {
                ask(&mut m, &rx);
            } else {
                press(&mut m, "d");
            }
            m.fail("gone");
            for code in late {
                assert_eq!(key(&mut m, code), Action::Stay);
            }
            pause(&mut m);
            assert_eq!(key(&mut m, KeyCode::Esc), Action::Close);
        }
    }

    /// The pane goes to another folder while the question is open.
    #[test]
    fn delete_refreshes_the_folder_it_was_in() {
        for lost in [false, true] {
            let (_dir, mut m, rx, faults) = faulty();
            let root = m.remote.path.clone();
            go(&mut m, "file");
            ask(&mut m, &rx);
            m.list(Side::Remote, Some(root.join(b"three")), None, false);
            until(&mut m, &rx, settled);
            let (_release, removed) = hold_removals(&faults);
            press(&mut m, "y");
            removed.recv_timeout(Duration::from_secs(10)).unwrap();
            if lost {
                // The thread cannot tell what it has deleted.
                m.fail("gone");
                let Dialog::DeleteReport { errors, .. } = &m.dialog else {
                    panic!()
                };
                assert_eq!(errors[0].0, root);
                m.catch_up();
            }
            drop(_release);
            until(&mut m, &rx, |m| settled(m) && names(&m.local).len() == 3);
            assert_eq!(names(&m.local), ["..", "one", "three"]);
        }
    }

    #[test]
    fn rename_names_its_folder() {
        let (dir, mut m, rx) = live();
        let root = m.local.path.clone();
        go(&mut m, "one");
        press(&mut m, "lr");
        step(&mut m, &rx);
        assert_eq!(m.local.path, root.join(b"one"));
        let screen = screen(&mut m);
        // A long path, as on macOS, is shortened from the left.
        let folder = root.display();
        let folder = &folder[folder.len().saturating_sub(20)..];
        // Unlike in the titles of the panes, the border or a gap follows.
        let named = ["  ", "│", " │"].map(|end| screen.contains(&format!("{folder}{end}")));
        assert!(
            named.contains(&true) && screen.contains("│one "),
            "{screen}"
        );
        submit(&mut m, "new");
        until(&mut m, &rx, |m| settled(m) && current(&m.local) == "new");
        assert!(dir.path().join("new/two").exists());
        assert_eq!((&m.local.path, &*current(&m.local)), (&root, "new"));
    }

    fn screen(m: &mut Manager) -> String {
        let theme = crate::theme::Theme::by_name("dusk", &Default::default());
        let backend = ratatui::backend::TestBackend::new(100, 20);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        let draw = |f: &mut ratatui::Frame| crate::files::view::draw_manager(f, m, None, &theme);
        terminal.draw(draw).unwrap();
        let cells = terminal.backend().buffer().content();
        cells.iter().map(|c| c.symbol()).collect()
    }

    #[test]
    fn abandoned_request_that_fails() {
        let (_dir, mut m, rx, faults) = faulty();
        let abandon = |m: &mut Manager, name: &str| {
            submit(m, name);
            key(m, KeyCode::Esc);
            step(m, &rx);
            m.notice.clone()
        };
        go(&mut m, "file");
        press(&mut m, "r");
        let notice = abandon(&mut m, "one");
        assert_eq!(notice.as_deref(), Some("file: one already exists"));
        faults.lock().unwrap().disconnected = true;
        press(&mut m, "n");
        let notice = abandon(&mut m, "new").unwrap();
        assert!(notice.starts_with("new: disconnected"), "{notice}");
        assert!(matches!(m.link, Remote::Failed(_)));
    }

    #[test]
    fn abandoned_request_refreshes_both_panes() {
        let (_dir, mut m, rx) = live();
        press(&mut m, "n");
        submit(&mut m, "new");
        key(&mut m, KeyCode::Esc);
        step(&mut m, &rx);
        until(&mut m, &rx, settled);
        for pane in [&m.local, &m.remote] {
            assert!(names(pane).contains(&"new".to_string()));
        }
    }

    #[test]
    fn esc_leaves_the_question_at_once() {
        let (dir, mut m, rx) = live();
        go(&mut m, "one");
        press(&mut m, "d");
        until(&mut m, &rx, asked);
        assert_eq!(key(&mut m, KeyCode::Esc), Action::Stay);
        assert!(matches!(m.dialog, Dialog::None));
        // The second one may still have been meant for the counting.
        assert_eq!(key(&mut m, KeyCode::Esc), Action::Stay);
        pause(&mut m);
        assert_eq!(key(&mut m, KeyCode::Esc), Action::Close);
        assert!(dir.path().join("one/two").exists());
    }

    fn copy(sources: &[(&str, bool)], dir: Direction, dest: &str) -> Action {
        Action::Copy {
            dir,
            sources: sources.iter().map(|(s, d)| (p(s), *d)).collect(),
            dest: p(dest),
        }
    }

    #[test]
    fn copy_marked_to_other_pane() {
        let mut m = still();
        m.local.path = p("/here");
        press(&mut m, "j  ");
        let row = m.local.cursor;
        let expected = [("/here/docs", true), ("/here/a", false)];
        let expected = copy(&expected, Direction::Upload, "/work");
        assert_eq!(press(&mut m, "c"), expected);
        assert!(m.local.marks.is_empty() && m.notice.is_none());
        assert_eq!(m.local.cursor, row);
        // Without marks, what is under the cursor.
        key(&mut m, KeyCode::Tab);
        key(&mut m, KeyCode::End);
        let expected = copy(&[("/work/add", false)], Direction::Download, "/here");
        assert_eq!(press(&mut m, "c"), expected);
        key(&mut m, KeyCode::Home);
        assert_eq!(press(&mut m, "c"), Action::Stay);
    }

    /// The first press clears the marks, and the next one would copy what happens to be
    /// under the cursor.
    #[test]
    fn held_c_copies_once() {
        let mut m = still();
        press(&mut m, "j ");
        assert!(matches!(press(&mut m, "c"), Action::Copy { .. }));
        for _ in 0..50 {
            assert_eq!(press(&mut m, "c"), Action::Stay);
        }
        // After any other key it is a new decision.
        key(&mut m, KeyCode::Down);
        assert!(matches!(press(&mut m, "c"), Action::Copy { .. }));
    }

    #[test]
    fn copy_needs_a_connection() {
        for link in [Remote::Connecting, Remote::Failed("gone".into())] {
            for side in [Side::Local, Side::Remote] {
                let mut m = still();
                press(&mut m, "j ");
                m.active = side;
                m.link = link.clone();
                assert_eq!(press(&mut m, "c"), Action::Stay);
                assert!(m.notice.as_deref().unwrap().contains("no connection"));
                assert_eq!(m.local.marks.len(), 1);
            }
        }
    }

    #[test]
    fn copy_tells_what_it_leaves_out() {
        let mut m = still();
        let link = |name: &str, target| Entry {
            target,
            ..entry(name, Kind::Symlink)
        };
        let entries = vec![
            link("broken", None),
            entry("device", Kind::Other),
            link("folder", Some(Kind::Dir)),
            link("file", Some(Kind::File)),
        ];
        m.local.set_listing(p("/work"), entries, None);
        go(&mut m, "broken");
        assert_eq!(press(&mut m, "c"), Action::Stay);
        let text = |m: &Manager| m.notice.clone().unwrap();
        assert!(text(&m).ends_with(": broken"), "{}", text(&m));
        let expected = [("/work/folder", true), ("/work/file", false)];
        assert_eq!(
            press(&mut m, "*c"),
            copy(&expected, Direction::Upload, "/work")
        );
        assert!(text(&m).ends_with(": 2"), "{}", text(&m));
        // They are still marked. What the filter hides is not copied, and stays too.
        assert_eq!(m.local.marks.len(), 2);
        press(&mut m, "*/fi");
        key(&mut m, KeyCode::Enter);
        assert_eq!(
            press(&mut m, "c"),
            copy(&expected[1..], Direction::Upload, "/work")
        );
        assert!(text(&m).contains("not shown"), "{}", text(&m));
        assert_eq!(m.local.marks.len(), 1);
        // A held key does not take the text away.
        assert_eq!(press(&mut m, "c"), Action::Stay);
        assert!(text(&m).contains("not shown"), "{}", text(&m));
        // A second later it is a new press.
        m.copied = m.copied.and_then(|t| t.checked_sub(HELD));
        assert_eq!(press(&mut m, "c"), Action::Stay);
        assert!(text(&m).contains("Nothing to copy"), "{}", text(&m));
    }

    #[test]
    fn copied_folder_is_refreshed() {
        let (dir, mut m, rx) = live();
        let root = m.local.path.clone();
        m.active = Side::Remote;
        go(&mut m, "three");
        press(&mut m, " ");
        go(&mut m, "file");
        std::fs::write(dir.path().join("a"), "").unwrap();
        // Another host, another folder.
        m.copied_to("web-2", Direction::Upload, &root);
        m.copied_to("web-1", Direction::Upload, &root.join(b"one"));
        assert!(settled(&m));
        m.copied_to("web-1", Direction::Upload, &root);
        assert!(!m.local.loading && m.remote.loading);
        until(&mut m, &rx, settled);
        assert_eq!(names(&m.remote), ["..", "one", "three", "a", "file"]);
        assert_eq!(names(&m.local), ["..", "one", "three", "file"]);
        assert_eq!(current(&m.remote), "file");
        assert!(m.remote.marks.contains(&b"three"[..]));
        // Any host can bring something to this machine.
        m.copied_to("web-2", Direction::Download, &root);
        assert!(m.local.loading && !m.remote.loading);
        until(&mut m, &rx, settled);
    }

    #[test]
    fn copied_folder_waits_for_the_counting() {
        let (_dir, mut m, rx) = live();
        let root = m.local.path.clone();
        go(&mut m, "one");
        press(&mut m, "d");
        m.copied_to("web-1", Direction::Download, &root);
        assert!(!m.local.loading && m.local_feed.outdated);
        until(&mut m, &rx, |m| !m.local_feed.outdated);
        assert!(asked(&m));
    }
}
