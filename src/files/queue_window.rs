//! The window of the queue: what is selected, which question is open and what the keys
//! do. The queue itself belongs to `App` and goes on without the window.

use super::manager::{CRASHED, FilesMsg, LogIn, Manager, Reporter, has_modifier};
use super::path::{display_name, numbered, valid_local_name, valid_name};
use super::queue::{Answer, Direction, Item, Page, Question, Queue, State};
use super::reading::Reading;
use crate::input::TextArea;
use crate::sftp::session::ConnectError;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use std::collections::HashSet;
use std::sync::mpsc::Sender;

pub struct QueueView {
    /// The row of the selected item.
    pub sel: usize,
    pub ask: Option<Ask>,
    pub confirm_cancel: bool,
    /// The manager that the window was opened from.
    pub back: Option<Box<Manager>>,
    /// The selected item. Others may be added or go away before it.
    pub id: Option<u64>,
    pub offset: usize,
    /// How many items there was room for.
    pub height: usize,
    /// Of the open question, for the answers that overwrite or are for all.
    pub reading: Reading,
    /// The hosts that `r` was pressed for here and that may take the terminal.
    pub logins: HashSet<String>,
}

/// The open question.
pub struct Ask {
    /// As it was when the question was first drawn.
    pub item: Item,
    pub question: Question,
    pub rename: Option<NewName>,
}

/// Typing another name for the target.
pub struct NewName {
    pub input: TextArea,
    /// It cannot be used.
    pub bad: bool,
}

/// What a key asks `App` to do.
pub enum QueueAction {
    Stay,
    Close,
    /// Perhaps after a login.
    Retry(Box<Item>),
}

impl Ask {
    /// `None` if the item does not ask anything.
    fn about(item: Item) -> Option<Ask> {
        let State::Asking(question) = item.state.clone() else {
            return None;
        };
        Some(Ask {
            item,
            question,
            rename: None,
        })
    }

    /// The keys that answer this question: for this file, and for all.
    pub fn keys(&self) -> (&'static str, &'static str) {
        match &self.question {
            Question::InPlace(_) => ("ws", "WS"),
            Question::Exists { target, .. } if self.item.is_mixed_with(target) => ("sr", "SN"),
            Question::Exists { .. } => ("osr", "OSN"),
        }
    }

    /// Whether the key overwrites something or answers for all, and so must not be
    /// taken before the question was read.
    pub fn needs_reading(key: char) -> bool {
        matches!(key, 'o' | 'O' | 'w' | 'W' | 'S' | 'N')
    }

    fn new_name(&self) -> NewName {
        let name = numbered(self.item.to.file_name(), 1);
        // What cannot be shown as it is would be changed without a word.
        let text = std::str::from_utf8(&name).ok();
        let text = text.filter(|t| display_name(t.as_bytes()) == *t);
        NewName {
            input: TextArea::new(text.unwrap_or_default()),
            bad: false,
        }
    }
}

impl QueueView {
    /// With what needs the user selected, if there is something.
    pub fn new(back: Option<Box<Manager>>, queue: &Queue) -> QueueView {
        QueueView {
            sel: 0,
            ask: None,
            confirm_cancel: false,
            back,
            id: queue.most_urgent(),
            offset: 0,
            height: 1,
            reading: Reading::default(),
            logins: HashSet::new(),
        }
    }

    /// Whether the keys are for the list and not for a question.
    pub fn is_plain(&self) -> bool {
        self.ask.is_none() && !self.confirm_cancel
    }

    /// What to draw in `height` rows.
    pub fn look(&mut self, queue: &Queue, height: usize) -> Page {
        self.height = height;
        self.sync(queue);
        let page = queue.page_with(self.id, self.sel, self.offset, height);
        self.offset = page.offset;
        self.sel = page.row;
        let selected = page.items.get(page.row - page.offset);
        self.id = selected.map(|i| i.id).or(self.id);
        page
    }

    /// Brings the open question up to date. `false` if it was not.
    fn sync(&mut self, queue: &Queue) -> bool {
        let Some(ask) = &self.ask else { return true };
        let now = queue.item(ask.item.id).and_then(Ask::about);
        if now.as_ref().is_some_and(|n| n.question == ask.question) {
            return true;
        }
        self.ask = now;
        self.reading.start_over();
        false
    }

    fn move_by(&mut self, queue: &Queue, delta: isize) {
        let row = queue.page_with(self.id, self.sel, self.offset, 0).row;
        let page = queue.page_with(None, row.saturating_add_signed(delta), self.offset, 1);
        self.sel = page.row;
        self.id = page.items.first().map(|i| i.id);
    }

    /// Everything but Ctrl+C, which closes any window.
    pub fn on_key(&mut self, k: KeyEvent, queue: &Queue) -> QueueAction {
        let action = self.on_any_key(k, queue);
        if let KeyCode::Char(c) = k.code
            && Ask::needs_reading(c)
        {
            self.reading.pressed();
        }
        action
    }

    fn on_any_key(&mut self, k: KeyEvent, queue: &Queue) -> QueueAction {
        // The key was meant for another question.
        if !self.sync(queue) {
            return QueueAction::Stay;
        }
        if let Some(ask) = self.ask.take() {
            self.ask = self.on_ask_key(ask, k, queue);
            return QueueAction::Stay;
        }
        if has_modifier(k) {
            return QueueAction::Stay;
        }
        if self.confirm_cancel {
            match k.code {
                KeyCode::Char('y' | 'Y') => queue.cancel_all(),
                KeyCode::Char('n' | 'N') | KeyCode::Esc => {}
                _ => return QueueAction::Stay,
            }
            self.confirm_cancel = false;
            return QueueAction::Stay;
        }
        let page = self.height.max(2) as isize - 1;
        match k.code {
            KeyCode::Down | KeyCode::Char('j') => self.move_by(queue, 1),
            KeyCode::Up | KeyCode::Char('k') => self.move_by(queue, -1),
            KeyCode::PageDown => self.move_by(queue, page),
            KeyCode::PageUp => self.move_by(queue, -page),
            KeyCode::Home => self.move_by(queue, isize::MIN),
            KeyCode::End => self.move_by(queue, isize::MAX),
            KeyCode::Enter => {
                self.ask = self.selected(queue).and_then(Ask::about);
                self.reading.start_over();
            }
            KeyCode::Char('d') | KeyCode::Delete => {
                if let Some(id) = self.id {
                    queue.cancel(id);
                }
            }
            KeyCode::Char('D') => self.confirm_cancel = queue.unfinished(None) > 0,
            KeyCode::Char('r') => {
                if let Some(item) = self.selected(queue)
                    && matches!(item.state, State::Failed { .. } | State::Cancelled)
                {
                    return QueueAction::Retry(Box::new(item));
                }
            }
            KeyCode::Char('C') => queue.clear_finished(),
            KeyCode::Esc | KeyCode::Char('q' | 'Q') => return QueueAction::Close,
            _ => {}
        }
        QueueAction::Stay
    }

    fn selected(&self, queue: &Queue) -> Option<Item> {
        queue.item(self.id?)
    }

    /// Returns the question if it stays open.
    fn on_ask_key(&mut self, mut ask: Ask, k: KeyEvent, queue: &Queue) -> Option<Ask> {
        if let Some(mut edit) = ask.rename.take() {
            match k.code {
                KeyCode::Esc => return Some(ask),
                KeyCode::Enter => {
                    let name = edit.input.value().into_bytes();
                    let valid = match ask.item.dir {
                        Direction::Upload => valid_name(&name),
                        Direction::Download => valid_local_name(&name),
                    };
                    if valid {
                        queue.answer(ask.item.id, Answer::Rename(name), false);
                        return None;
                    }
                    edit.bad = true;
                }
                _ => edit.bad &= !edit.input.handle(k),
            }
            ask.rename = Some(edit);
            return Some(ask);
        }
        let key = match k.code {
            KeyCode::Esc | KeyCode::Char('q') => return None,
            KeyCode::Char(c) if !has_modifier(k) => c,
            _ => return Some(ask),
        };
        let (one, all) = ask.keys();
        let for_all = all.contains(key);
        let known = for_all || one.contains(key);
        if !known || Ask::needs_reading(key) && !self.reading.done() {
            return Some(ask);
        }
        let answer = match key {
            'o' | 'O' => Answer::Replace,
            'w' | 'W' => Answer::InPlace,
            's' | 'S' => Answer::Skip,
            'N' => Answer::AutoNumber,
            _ => {
                ask.rename = Some(ask.new_name());
                self.reading.start_over();
                return Some(ask);
            }
        };
        queue.answer(ask.item.id, answer, for_all);
        None
    }
}

/// Runs `log_in` in the background. Ends with `FilesMsg::QueueLogin`.
pub fn log_in(host: String, log_in: LogIn, out: Sender<FilesMsg>) {
    let msg = move |result| FilesMsg::QueueLogin {
        host: host.clone(),
        result,
    };
    let reporter = Reporter {
        out,
        crashed: Some(msg(Err(ConnectError::Failed(CRASHED.into())))),
    };
    std::thread::spawn(move || reporter.send(msg(log_in())));
}

#[cfg(all(test, unix))]
pub mod tests {
    use super::*;
    use crate::files::fs::Kind;
    use crate::files::local::LocalFs;
    use crate::files::path::FsPath;
    use crate::files::queue::{Connection, SkipWhy};
    use crate::files::testing::{Connect, Faults, FaultyFs};
    use ratatui::crossterm::event::KeyModifiers;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    /// A queue whose servers are this machine, and a folder with `from` and `to`.
    pub struct Bench {
        pub dir: tempfile::TempDir,
        pub queue: Queue,
        pub faults: Arc<Mutex<Faults>>,
        pub view: QueueView,
    }

    pub fn eventually(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < deadline, "never happened: {what}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    impl Bench {
        pub fn new() -> Bench {
            let dir = tempfile::tempdir().unwrap();
            for name in ["from", "to"] {
                std::fs::create_dir(dir.path().join(name)).unwrap();
            }
            let faults: Arc<Mutex<Faults>> = Arc::default();
            let shared = faults.clone();
            let queue = Queue::new(Box::new(Connect(move |_: &str| {
                let mut fs = FaultyFs::new(LocalFs);
                fs.faults = shared.clone();
                Ok(Connection {
                    fs: Box::new(fs),
                    kill: None,
                })
            })));
            let view = QueueView::new(None, &queue);
            Bench {
                dir,
                queue,
                faults,
                view,
            }
        }

        pub fn put(&self, name: &str, text: &str) {
            std::fs::write(self.dir.path().join(name), text).unwrap();
        }

        pub fn get(&self, name: &str) -> String {
            std::fs::read_to_string(self.dir.path().join(name)).unwrap()
        }

        pub fn at(&self, name: &str) -> FsPath {
            let path: &Path = &self.dir.path().join(name);
            FsPath(path.as_os_str().as_bytes().to_vec())
        }

        /// Copies these from `from` to `to`, and waits until nothing goes on.
        pub fn copy(&mut self, names: &[&str]) {
            let source = |n: &&str| {
                let name = format!("from/{n}");
                (self.at(&name), self.dir.path().join(&name).is_dir())
            };
            let sources = names.iter().map(source).collect();
            self.queue
                .add("web-1", Direction::Upload, sources, self.at("to"));
            self.settle();
        }

        pub fn settle(&self) {
            let rests = |i: &Item| !matches!(i.state, State::Waiting | State::Copying);
            eventually("rest", || self.queue.items().iter().all(rests));
        }

        /// Files with this text in `from`, where `to` has older ones.
        pub fn conflicts(names: &[&str]) -> Bench {
            let mut b = Bench::new();
            for name in names {
                b.put(&format!("from/{name}"), "new");
                b.put(&format!("to/{name}"), "old");
            }
            b.copy(names);
            b.look();
            b
        }

        pub fn look(&mut self) {
            self.view.look(&self.queue, 10);
        }

        pub fn key(&mut self, code: KeyCode) -> QueueAction {
            let key = KeyEvent::new(code, KeyModifiers::NONE);
            self.view.on_key(key, &self.queue)
        }

        pub fn press(&mut self, keys: &str) {
            for c in keys.chars() {
                self.key(KeyCode::Char(c));
            }
        }

        /// As if the question had been drawn and read.
        pub fn read(&mut self) {
            self.look();
            self.view.reading.drawn(true);
            self.view.reading.pass_time(Duration::from_secs(2));
        }

        pub fn states(&self) -> Vec<State> {
            self.queue.items().into_iter().map(|i| i.state).collect()
        }
    }

    fn asks(state: &State) -> bool {
        matches!(state, State::Asking(_))
    }

    const SKIPPED: State = State::Skipped(SkipWhy::User);

    #[test]
    fn question_keys() {
        // A file for a file.
        for (keys, text, state) in [
            ("w", "old", None),
            ("W", "old", None),
            ("o", "new", Some(State::Done(None))),
            ("O", "new", Some(State::Done(None))),
            ("s", "old", Some(SKIPPED)),
            ("S", "old", Some(SKIPPED)),
            ("N", "old", Some(State::Done(None))),
        ] {
            let mut b = Bench::conflicts(&["a"]);
            b.key(KeyCode::Enter);
            b.read();
            b.press(keys);
            b.settle();
            assert_eq!(b.get("to/a"), text, "{keys}");
            match state {
                Some(state) => assert_eq!(b.states(), [state], "{keys}"),
                None => assert!(b.view.ask.is_some() && asks(&b.states()[0]), "{keys}"),
            }
            assert_eq!(b.dir.path().join("to/a (1)").exists(), keys == "N");
        }

        // A folder for a file, and a file for a folder.
        for folder in ["from/a", "to/a"] {
            let mut b = Bench::new();
            let file = if folder == "to/a" { "from/a" } else { "to/a" };
            std::fs::create_dir(b.dir.path().join(folder)).unwrap();
            b.put(file, "text");
            b.copy(&["a"]);
            b.look();
            b.key(KeyCode::Enter);
            for key in ["o", "O", "w", "W"] {
                b.read();
                b.press(key);
                assert!(b.view.ask.is_some() && asks(&b.states()[0]), "{key}");
            }
            b.read();
            b.press("r");
            b.key(KeyCode::Enter);
            b.settle();
            assert!(b.dir.path().join("to/a (1)").exists(), "{folder}");
            assert_eq!(b.get(file), "text");
        }
    }

    /// A question about writing over `to/a`.
    fn in_place() -> Bench {
        let mut b = Bench::conflicts(&["a", "b"]);
        b.faults.lock().unwrap().deny_create = true;
        b.key(KeyCode::Enter);
        b.read();
        b.press("O");
        b.settle();
        b.look();
        b
    }

    #[test]
    fn in_place_question_keys() {
        for (key, a, b_) in [
            ("w", "new", "old"),
            ("W", "new", "new"),
            ("S", "old", "old"),
        ] {
            let mut b = in_place();
            b.key(KeyCode::Enter);
            for wrong in ["o", "O", "r", "N"] {
                b.read();
                b.press(wrong);
                let ask = b.view.ask.as_ref().unwrap();
                assert!(ask.rename.is_none(), "{wrong}");
                assert!(b.states().iter().all(asks), "{wrong}");
            }
            b.read();
            b.press(key);
            b.settle();
            assert_eq!((&*b.get("to/a"), &*b.get("to/b")), (a, b_), "{key}");
        }
    }

    #[test]
    fn early_and_held_keys_overwrite_nothing() {
        for key in ["o", "O", "S", "N"] {
            let mut b = Bench::conflicts(&["a", "b"]);
            b.key(KeyCode::Enter);
            // It was not on the screen yet.
            b.press(key);
            b.view.reading.drawn(true);
            b.view.reading.pass_time(Duration::from_millis(600));
            for _ in 0..50 {
                b.press(key);
                b.view.reading.drawn(true);
                b.view.reading.pass_time(Duration::from_millis(30));
            }
            assert!(b.states().iter().all(asks), "{key}");
            // Nor is it when the window is too small.
            b.read();
            b.view.reading.drawn(false);
            b.press(key);
            assert!(b.states().iter().all(asks), "{key}");
        }
        for key in ["w", "W"] {
            let mut b = in_place();
            b.key(KeyCode::Enter);
            b.press(key);
            assert!(b.states().iter().all(asks), "{key}");
        }
        // The key that answered one question, held until the next one.
        let mut b = Bench::conflicts(&["a", "b"]);
        b.key(KeyCode::Enter);
        b.read();
        b.press("o");
        b.key(KeyCode::Down);
        b.key(KeyCode::Enter);
        b.view.reading.drawn(true);
        b.view.reading.pass_time(Duration::from_millis(600));
        b.press("o");
        b.settle();
        assert_eq!((&*b.get("to/a"), &*b.get("to/b")), ("new", "old"));
        // These do no harm.
        b.press("s");
        assert_eq!(b.states()[1], SKIPPED);
    }

    #[test]
    fn answer_is_for_the_item_and_not_for_the_row() {
        let mut b = Bench::conflicts(&["b"]);
        let id = b.view.id;
        b.key(KeyCode::Enter);
        b.read();
        // The folder comes later and its contents get their rows; the finished one
        // before the question goes away.
        std::fs::create_dir(b.dir.path().join("from/big")).unwrap();
        for i in 0..5 {
            b.put(&format!("from/big/{i}"), "x");
        }
        b.copy(&["big"]);
        b.look();
        assert_eq!(b.view.ask.as_ref().map(|a| a.item.id), id);
        b.press("o");
        b.settle();
        assert_eq!(b.get("to/b"), "new");

        // The selection stays on its item while the ones before it go away.
        let mut b = Bench::conflicts(&["a", "b", "c"]);
        b.key(KeyCode::End);
        let last = b.view.id;
        let first = b.queue.items()[0].id;
        b.queue.answer(first, Answer::Skip, false);
        b.queue.clear_finished();
        b.look();
        assert_eq!((b.view.id, b.view.sel), (last, 1));
        b.press("d");
        let states = b.states();
        assert!(asks(&states[0]) && states[1] == State::Cancelled);
    }

    #[test]
    fn another_question_must_be_read_again() {
        let mut b = Bench::conflicts(&["a"]);
        b.key(KeyCode::Enter);
        b.read();
        // Someone else changes the target, and the same item asks again.
        b.put("to/a", "changed by others");
        let id = b.view.id.unwrap();
        b.queue.answer(id, Answer::Replace, false);
        b.settle();
        assert!(asks(&b.states()[0]));
        // Meant for the first one, whatever it is.
        b.press("s");
        assert!(asks(&b.states()[0]));
        b.press("o");
        assert!(asks(&b.states()[0]));
        let Some(ask) = &b.view.ask else {
            panic!("it is still open");
        };
        assert!(matches!(&ask.question, Question::Exists { target, .. } if target.size == 17));
        b.read();
        b.press("o");
        b.settle();
        assert_eq!(b.get("to/a"), "new");

        // The question has been answered: a late key does nothing.
        let mut b = Bench::conflicts(&["a", "b"]);
        b.key(KeyCode::Enter);
        b.read();
        b.queue.cancel(b.view.id.unwrap());
        b.press("O");
        assert!(b.view.ask.is_none() && asks(&b.states()[1]));
    }

    #[test]
    fn new_name() {
        let mut b = Bench::conflicts(&["a.txt"]);
        b.key(KeyCode::Enter);
        b.press("r");
        let text = |b: &Bench| {
            let ask = b.view.ask.as_ref().unwrap();
            ask.rename.as_ref().map(|r| (r.input.value(), r.bad))
        };
        assert_eq!(text(&b), Some(("a (1).txt".into(), false)));
        b.press("/");
        b.key(KeyCode::Enter);
        assert_eq!(text(&b), Some(("a (1).txt/".into(), true)));
        b.key(KeyCode::Esc);
        assert_eq!(text(&b), None);
        b.press("r");
        b.key(KeyCode::Enter);
        assert!(b.view.ask.is_none());
        b.settle();
        assert_eq!(b.get("to/a (1).txt"), "new");
        assert_eq!(b.get("to/a.txt"), "old");
    }

    #[test]
    fn for_all_is_for_one_copying() {
        let mut b = Bench::conflicts(&["a", "b"]);
        b.put("from/c", "new");
        b.put("to/c", "old");
        b.copy(&["c"]);
        // Of the same copying, but not such a question.
        b.key(KeyCode::Enter);
        b.read();
        b.press("O");
        b.settle();
        let texts = ["to/a", "to/b", "to/c"].map(|n| b.get(n));
        assert_eq!(texts, ["new", "new", "old"]);
        assert!(asks(&b.states()[2]));
    }

    #[test]
    fn cancel_retry_and_clear() {
        let mut b = Bench::conflicts(&["a", "b", "c"]);
        b.press("D");
        assert!(b.view.confirm_cancel);
        b.press("n");
        assert!(!b.view.confirm_cancel && b.states().iter().all(asks));
        b.press("Dy");
        assert!(b.states().iter().all(|s| *s == State::Cancelled));
        // There is nothing to cancel any more.
        b.press("D");
        assert!(!b.view.confirm_cancel);
        let id = b.view.id.unwrap();
        match b.key(KeyCode::Char('r')) {
            QueueAction::Retry(item) => assert_eq!(item.id, id),
            _ => panic!("it was cancelled"),
        }
        b.queue.retry(id);
        b.settle();
        b.press("C");
        b.look();
        assert_eq!(b.queue.items().len(), 1);
        assert!(matches!(b.key(KeyCode::Char('r')), QueueAction::Stay));
        assert!(matches!(b.key(KeyCode::Esc), QueueAction::Close));
    }

    /// Selects the question, wherever it is, or else the failure.
    #[test]
    fn opens_at_the_question() {
        let mut b = Bench::new();
        for i in 0..20 {
            b.put(&format!("from/{i:02}"), "new");
        }
        b.put("to/15", "old");
        let names: Vec<String> = (0..20).map(|i| format!("{i:02}")).collect();
        b.copy(&names.iter().map(|n| &**n).collect::<Vec<_>>());
        b.view = QueueView::new(None, &b.queue);
        b.look();
        assert_eq!(b.view.sel, 15);
        b.key(KeyCode::Enter);
        let ask = b.view.ask.as_ref().unwrap();
        assert_eq!(ask.item.from.file_name(), b"15");
        assert!(
            matches!(&ask.question, Question::Exists { target, .. } if target.kind == Kind::File)
        );
        // The failed one is after the others.
        b.press("s");
        b.copy(&["00", "gone"]);
        b.view = QueueView::new(None, &b.queue);
        b.look();
        assert_eq!(b.view.sel, 20);
        b.queue.cancel_all();
        b.view = QueueView::new(None, &b.queue);
        b.look();
        assert_eq!(b.view.sel, 21);
    }
}
