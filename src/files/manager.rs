//! The screen of the file manager: what it shows and what the keys do. The panes'
//! own threads do all the work with files; their replies come back through `App`.

use super::fs::FsError;
use super::local::LocalFs;
use super::pane::{Pane, Problem, RowRef, SortBy, is_folder};
use super::path::{FsPath, display_name};
use super::queue::Connection;
use super::worker::{Cmd, Reply, Worker};
use crate::input::TextArea;
use crate::sftp::session::ConnectError;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::{Position, Rect};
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
}

/// What a key asks `App` to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Stay,
    Close,
    /// Log in again.
    Reconnect,
}

pub type Open = Box<dyn FnOnce() -> Result<Connection, FsError> + Send>;
pub type LogIn = Box<dyn FnOnce() -> Result<(), ConnectError> + Send>;

/// How long a listing may take before the user is offered to start anew.
const PATIENCE: Duration = Duration::from_secs(3);
const CRASHED: &str = "internal error";

pub struct Manager {
    pub id: u64,
    pub host: String,
    pub active: Side,
    pub local: Pane,
    pub remote: Pane,
    pub link: Remote,
    pub dialog: Dialog,
    pub local_feed: Feed,
    pub remote_feed: Feed,
    out: Sender<FilesMsg>,
    last_click: Option<(Instant, Side, usize)>,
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
struct Reporter {
    out: Sender<FilesMsg>,
    crashed: Option<FilesMsg>,
}

impl Reporter {
    fn send(&self, msg: FilesMsg) {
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
            local_feed: Feed::new(start.0),
            remote_feed: Feed::new(start.1),
            out,
            last_click: None,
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
        let crash = FsError::Disconnected(CRASHED.into());
        let reporter = Reporter {
            out,
            crashed: Some(msg(Reply::OpFailed(crash))),
        };
        let worker = Worker::spawn(open, None, move |reply| reporter.send(msg(reply)));
        let (pane, feed) = self.side_mut(side);
        feed.worker = Some(worker);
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
            crashed: Some(msg(Err(ConnectError::Failed(CRASHED.into())))),
        };
        std::thread::spawn(move || reporter.send(msg(log_in())));
    }

    /// There is no connection, for this reason.
    pub fn fail(&mut self, why: &str) {
        self.link = Remote::Failed(safe(why));
        self.remote_feed.worker = None;
        self.remote.loading = false;
        if self.active == Side::Remote && matches!(self.dialog, Dialog::Filter | Dialog::Goto(_)) {
            self.dialog = Dialog::None;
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

    /// Whether the pane has been waiting for a folder for too long.
    pub fn is_stuck(&self, side: Side) -> bool {
        let (pane, feed) = self.side(side);
        pane.loading && feed.waited() >= PATIENCE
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
        pane.loading = true;
        pane.error = None;
        worker.send(Cmd::List {
            r#gen: feed.r#gen,
            path,
            focus,
            or_parent,
        });
    }

    fn refresh(&mut self, side: Side) {
        let (pane, feed) = self.side(side);
        if side == Side::Local && (feed.worker.is_none() || self.is_stuck(side)) {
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
        let (pane, feed) = self.side_mut(side);
        if feed.worker.is_none() || worker != feed.number {
            return;
        }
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
            Reply::OpFailed(FsError::Disconnected(why)) => self.lost(side, &why),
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
        match side {
            Side::Remote => self.fail(why),
            Side::Local => {
                self.local.loading = false;
                self.local.error = Some(Problem {
                    reason: safe(why),
                    folder: None,
                });
                self.local_feed.worker = None;
            }
        }
    }

    // ---------------------------------------------------------------- input

    /// Everything but Ctrl+C, which closes any window.
    pub fn on_key(&mut self, k: KeyEvent) -> Action {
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
        }
        Action::Stay
    }

    fn on_plain_key(&mut self, k: KeyEvent) -> Action {
        if k.modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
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
            KeyCode::Char('R') => {
                self.refresh(Side::Local);
                if self.is_stuck(Side::Remote) {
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
    use ratatui::crossterm::event::KeyModifiers;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;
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
                FilesMsg::Login { .. } => {}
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
            let draw = |f: &mut ratatui::Frame| crate::files::view::draw_manager(f, m, &theme);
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
        assert_eq!(result, Err(ConnectError::Failed(CRASHED.into())));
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
}
