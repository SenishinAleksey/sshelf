//! Copies files in the background, one at a time, for all hosts.
//!
//! The state is behind a mutex that is never held during I/O, so the interface can
//! look at it at any time. A single worker thread takes what comes first: folders,
//! whose contents become items of their own, then the sizes of files that are not
//! known yet, then the files.

use super::copy::{self, CopyError, Ctl, How, InPlaceWhy, Outcome, copy_file};
use super::fs::{Entry, Fs, FsError, Kind, Meta};
use super::local::LocalFs;
use super::path::{FsPath, display_name, numbered, valid_local_name, valid_name};
use crate::sftp::session::{ConnectError, KillHandle, Sessions};
use crate::util::cut_reason;
use std::any::Any;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// How deep folders may be nested. A folder copied into itself would never end.
const MAX_DEPTH: usize = 64;
/// How long a cancelled file may go on before its connection is cut.
const PATIENCE: Duration = Duration::from_secs(3);
/// The least time between two updates of the progress.
const UPDATE_EVERY: Duration = Duration::from_millis(100);
/// The speed is an average over this time.
const SPEED_WINDOW: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Direction {
    Upload,
    Download,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Question {
    /// The target's name is taken.
    Exists { source: Meta, target: Meta },
    /// The target cannot be replaced, only written over.
    InPlace(InPlaceWhy),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum State {
    Waiting,
    /// To be started again after the login with this number.
    LoggingIn(u64),
    Copying,
    Asking(Question),
    /// Copied, perhaps with a warning.
    Done(Option<String>),
    Skipped(SkipWhy),
    Failed {
        /// May contain anything a server says, control characters included.
        message: String,
        /// A temporary file that is, or may be, still there.
        leftover: Option<FsPath>,
        /// It was lost or could not be made. Has nothing to do with the item itself, so
        /// a retry is for everything of the host that failed like this.
        no_connection: bool,
    },
    Cancelled,
}

impl State {
    fn no_connection(why: &str) -> State {
        State::Failed {
            message: cut_reason(why).to_string(),
            leftover: None,
            no_connection: true,
        }
    }

    /// Whether nothing more will happen without a retry.
    fn ended(&self) -> bool {
        let goes_on = matches!(
            self,
            State::Waiting | State::LoggingIn(_) | State::Copying | State::Asking(_)
        );
        !goes_on
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkipWhy {
    User,
    LinkToFolder,
    BrokenLink,
    /// Not a file, a folder or a link.
    Special,
    /// The name cannot be used at the target, or is an attempt to leave the folder.
    BadName,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    Replace,
    Skip,
    Rename(Vec<u8>),
    /// `name (1)`, or the next number that is free.
    AutoNumber,
    /// Write over the old file.
    InPlace,
}

#[derive(Clone, Debug)]
pub struct Item {
    pub id: u64,
    /// The `add` call it came from.
    pub batch: u64,
    pub host: String,
    pub dir: Direction,
    pub is_dir: bool,
    pub from: FsPath,
    pub to: FsPath,
    /// 0 until it is known.
    pub size: u64,
    pub done: u64,
    pub state: State,
    /// The last temporary file that a cancelled copy, or one before a retry, may
    /// have left behind.
    pub leftover: Option<FsPath>,
}

impl Item {
    /// Whether one of the two is a folder, so that the target cannot be replaced.
    pub fn is_mixed_with(&self, target: &Meta) -> bool {
        self.is_dir || target.kind == Kind::Dir
    }

    /// The temporary files that are, or may be, still there.
    pub fn leftovers(&self) -> impl Iterator<Item = &FsPath> {
        let last = match &self.state {
            State::Failed { leftover, .. } => leftover.as_ref(),
            _ => None,
        };
        let older = self.leftover.as_ref().filter(|p| Some(*p) != last);
        last.into_iter().chain(older)
    }
}

/// The part of the list that a window shows.
pub struct Page {
    pub items: Vec<Item>,
    /// The number of the first of them in the list.
    pub offset: usize,
    /// The number of the selected one in the list.
    pub row: usize,
    /// How many there are in all.
    pub total: usize,
}

/// Of everything that is being copied, without what waits for an answer.
#[derive(Clone, Debug)]
pub struct Progress {
    /// What is copied now, safe to draw.
    pub name: String,
    pub dir: Direction,
    pub done: u64,
    pub size: u64,
    /// Bytes per second.
    pub rate: u64,
    pub eta: Option<Duration>,
    pub waiting: usize,
    /// They wait for a login to their host.
    pub logging_in: usize,
    pub asking: usize,
    /// There are files whose sizes are not in `size` yet.
    pub incomplete: bool,
}

pub struct Connection {
    pub fs: Box<dyn Fs>,
    /// Makes a call blocked on `fs` return.
    pub kill: Option<KillHandle>,
}

pub trait Connector: Send {
    /// Blocks until the host answers.
    fn connect(&mut self, host: &str) -> Result<Connection, ConnectError>;
}

pub struct SshConnector(pub Sessions);

impl Connector for SshConnector {
    fn connect(&mut self, host: &str) -> Result<Connection, ConnectError> {
        self.0.ensure(host)?;
        let opened = self.0.open(host)?;
        Ok(Connection {
            fs: Box::new(opened.client),
            kill: Some(opened.kill),
        })
    }
}

/// The place in the list: the number of the chosen file or folder, then the number
/// inside of it, and so on. Sorts a folder right before its contents.
type Key = Arc<[u32]>;

/// A folder that files are copied to.
type Place = (String, Direction, FsPath);

/// What the worker has to do with an item.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    List,
    Measure,
    Copy,
}

/// The kinds of questions that `all` answers are remembered for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Class {
    /// A file exists where a file should go.
    File,
    /// A file and a folder: neither can replace the other.
    Mixed,
    InPlace,
}

struct Slot {
    item: Item,
    key: Key,
    /// `item.size` is known.
    measured: bool,
    how: How,
    /// Find a free number for the name.
    auto_number: bool,
    /// The user typed the name: whatever has it, ask, and do not apply an answer for
    /// all to it.
    typed: bool,
    /// The target before an answer changed its name.
    first_to: Option<FsPath>,
}

impl Slot {
    fn stage(&self) -> Stage {
        match (self.item.is_dir, self.measured) {
            (true, _) => Stage::List,
            (false, false) => Stage::Measure,
            (false, true) => Stage::Copy,
        }
    }

    fn place(&self) -> Place {
        let i = &self.item;
        (i.host.clone(), i.dir, folder_of(&i.to))
    }

    fn class(&self, q: &Question) -> Class {
        match q {
            Question::InPlace(_) => Class::InPlace,
            Question::Exists { target, .. } => match self.item.is_mixed_with(target) {
                true => Class::Mixed,
                false => Class::File,
            },
        }
    }

    fn accepts(&self, class: Class, a: &Answer) -> bool {
        match a {
            Answer::Replace => class == Class::File,
            Answer::InPlace => class == Class::InPlace,
            Answer::Rename(name) => usable(self.item.dir, name),
            Answer::Skip | Answer::AutoNumber => true,
        }
    }

    /// Answers `q`. `all`: with an answer for all, so the user may not have seen `q`.
    fn apply(&mut self, a: &Answer, q: &Question, all: bool) {
        // The version that the user agrees to lose. Only a question about writing in
        // place leaves an earlier agreement valid: `Exists` means that it is not, and
        // keeping it would bring the same outcome again and again.
        let seen = match (q, &self.how) {
            (Question::Exists { .. }, _) if all => None,
            (Question::Exists { target, .. }, _) => Some(target.clone()),
            (Question::InPlace(_), How::Replace(seen) | How::InPlace(seen)) => seen.clone(),
            (Question::InPlace(_), How::Ask) => None,
        };
        self.item.state = State::Waiting;
        self.typed = false;
        self.auto_number = false;
        self.how = How::Ask;
        match a {
            Answer::Skip => self.item.state = State::Skipped(SkipWhy::User),
            Answer::Replace => self.how = How::Replace(seen),
            Answer::InPlace => self.how = How::InPlace(seen),
            Answer::AutoNumber => self.auto_number = true,
            Answer::Rename(name) => {
                self.typed = true;
                self.rename(folder_of(&self.item.to).join(name));
            }
        }
    }

    /// Answers the open question.
    fn answer(&mut self, a: &Answer, all: bool) {
        if let State::Asking(q) = self.item.state.clone() {
            self.apply(a, &q, all);
        }
    }

    fn rename(&mut self, to: FsPath) {
        if to != self.item.to {
            let old = std::mem::replace(&mut self.item.to, to);
            self.first_to.get_or_insert(old);
        }
    }

    /// As if it had just been added.
    fn start_over(&mut self) {
        if let Some(to) = self.first_to.take() {
            self.item.to = to;
        }
        let old = std::mem::replace(&mut self.item.state, State::Waiting);
        if let State::Failed {
            leftover: Some(temp),
            ..
        } = old
        {
            self.item.leftover = Some(temp);
        }
        self.item.done = 0;
        self.measured = false;
        self.how = How::Ask;
        self.auto_number = false;
        self.typed = false;
    }
}

fn folder_of(p: &FsPath) -> FsPath {
    p.parent().unwrap_or(FsPath(Vec::new()))
}

/// Whether a file with that name can be created at the target.
fn usable(dir: Direction, name: &[u8]) -> bool {
    match dir {
        Direction::Upload => valid_name(name),
        Direction::Download => valid_local_name(name),
    }
}

#[derive(Default)]
struct Group {
    /// How many are waiting or being copied.
    active: usize,
    changed: bool,
}

/// What the worker is busy with.
struct Current {
    id: u64,
    host: String,
    attempt: u64,
    cancel: Arc<AtomicBool>,
    /// There is a connection and the work has begun.
    attached: bool,
    kill: Option<KillHandle>,
    killed: bool,
}

/// A copy of what the worker needs to know about an item.
struct Job {
    id: u64,
    attempt: u64,
    stage: Stage,
    depth: usize,
    host: String,
    dir: Direction,
    from: FsPath,
    to: FsPath,
    how: How,
    auto_number: bool,
    typed: bool,
    cancel: Arc<AtomicBool>,
}

/// What a job came to, if not to an error.
enum Ended {
    /// The folder `to` exists now, and this is to be copied to it.
    Listed {
        to: FsPath,
        entries: Vec<Entry>,
    },
    Measured(u64),
    Copied {
        to: FsPath,
        bytes: u64,
        warning: Option<String>,
    },
    Skipped(SkipWhy),
    Asks(Question),
}

#[derive(Default)]
struct Speed {
    /// All bytes copied so far.
    total: u64,
    /// The total at some moments, only one of them older than the window.
    samples: VecDeque<(Instant, u64)>,
}

impl Speed {
    fn begin(&mut self, now: Instant) {
        if self.samples.is_empty() {
            self.samples.push_back((now, self.total));
        }
    }

    fn add(&mut self, bytes: u64, now: Instant) {
        self.total += bytes;
        let last = self.samples.back();
        if last.is_none_or(|(t, _)| now.saturating_duration_since(*t) >= UPDATE_EVERY) {
            self.samples.push_back((now, self.total));
        }
        let old = |t: &Instant| now.saturating_duration_since(*t) >= SPEED_WINDOW;
        while self.samples.get(1).is_some_and(|(t, _)| old(t)) {
            self.samples.pop_front();
        }
    }

    fn per_second(&self, now: Instant) -> u64 {
        let old = |t: &Instant| now.saturating_duration_since(*t) >= SPEED_WINDOW;
        let since = self.samples.iter().rev().find(|(t, _)| old(t));
        let Some((t, total)) = since.or(self.samples.front()) else {
            return 0;
        };
        let elapsed = now.saturating_duration_since(*t);
        if elapsed < UPDATE_EVERY {
            return 0;
        }
        ((self.total - total) as f64 / elapsed.as_secs_f64()) as u64
    }
}

/// All items and the indexes that spare looking through them.
#[derive(Default)]
struct Items {
    slots: HashMap<u64, Slot>,
    /// Everything there is, in the order of the keys.
    order: Vec<u64>,
    /// By `Stage`.
    waiting: [BTreeMap<Key, u64>; 3],
    asking: BTreeMap<Key, u64>,
    /// How many have not ended, by host.
    unfinished: HashMap<String, usize>,
    /// How many wait for a login, by its number.
    logging_in: HashMap<u64, usize>,
    /// How many are waiting or being copied, and the sum of their sizes.
    active: usize,
    active_bytes: u64,
    /// The sum of the sizes of files copied since `active` was 0.
    copied_bytes: u64,
    /// Target folders that something is still being copied to.
    groups: HashMap<Place, Group>,
    /// Those that are finished, until somebody asks.
    finished: HashSet<Place>,
    /// Answers for all, by batch.
    answers: HashMap<(u64, Class), Answer>,
    speed: Speed,
    current: Option<Current>,
    /// Numbers the ids, batches, attempts and chosen files.
    last_number: u64,
    chosen: u32,
    /// The worker must exit.
    stop: bool,
    exited: bool,
}

impl Items {
    fn number(&mut self) -> u64 {
        self.last_number += 1;
        self.last_number
    }

    fn add(&mut self, host: &str, dir: Direction, sources: Vec<(FsPath, bool)>, dest: FsPath) {
        let batch = self.number();
        for (from, is_dir) in sources {
            let name = from.file_name();
            let state = match usable(dir, name) {
                true => State::Waiting,
                false => State::Skipped(SkipWhy::BadName),
            };
            let item = Item {
                id: self.number(),
                batch,
                host: host.to_string(),
                dir,
                is_dir,
                to: dest.join(name),
                from,
                size: 0,
                done: 0,
                state,
                leftover: None,
            };
            self.chosen += 1;
            self.order.push(item.id);
            self.insert(item, [self.chosen].into(), false);
        }
    }

    fn insert(&mut self, item: Item, key: Key, measured: bool) {
        let slot = Slot {
            item,
            key,
            measured,
            how: How::Ask,
            auto_number: false,
            typed: false,
            first_to: None,
        };
        self.count(&slot, true);
        self.slots.insert(slot.item.id, slot);
    }

    /// Adds the item to the indexes and the sums, or takes it out.
    fn count(&mut self, slot: &Slot, add: bool) {
        let item = &slot.item;
        let index = match item.state {
            State::Waiting => Some(&mut self.waiting[slot.stage() as usize]),
            State::Asking(_) => Some(&mut self.asking),
            State::Copying | State::LoggingIn(_) => None,
            _ => return,
        };
        if let Some(index) = index {
            match add {
                true => index.insert(slot.key.clone(), item.id),
                false => index.remove(&slot.key),
            };
        }
        let step = |n: &mut usize| match add {
            true => *n += 1,
            false => *n -= 1,
        };
        let unfinished = self.unfinished.entry(item.host.clone()).or_default();
        step(unfinished);
        if *unfinished == 0 {
            self.unfinished.remove(&item.host);
        }
        if let State::LoggingIn(login) = item.state {
            let waiting = self.logging_in.entry(login).or_default();
            step(waiting);
            if *waiting == 0 {
                self.logging_in.remove(&login);
            }
        }
        if matches!(item.state, State::Waiting | State::Copying) {
            step(&mut self.active);
            match add {
                true => self.active_bytes += item.size,
                false => self.active_bytes -= item.size,
            }
            step(&mut self.groups.entry(slot.place()).or_default().active);
        }
    }

    /// The only way to change an item so that the indexes stay right.
    fn update(&mut self, id: u64, change: impl FnOnce(&mut Slot)) {
        let Some(mut slot) = self.slots.remove(&id) else {
            return;
        };
        let was_copying = slot.item.state == State::Copying;
        self.count(&slot, false);
        change(&mut slot);
        self.count(&slot, true);

        // No answer changes the folder, so there is only one place to look at.
        let place = slot.place();
        if let Some(group) = self.groups.get_mut(&place) {
            group.changed |= was_copying && slot.item.state.ended();
            if group.active == 0 {
                let changed = group.changed;
                self.groups.remove(&place);
                if changed {
                    self.finished.insert(place);
                }
            }
        }
        if matches!(slot.item.state, State::Done(_)) {
            self.copied_bytes += slot.item.size;
        }
        if self.active == 0 {
            self.copied_bytes = 0;
            self.speed.samples.clear();
        }
        self.slots.insert(id, slot);
    }

    fn set_state(&mut self, id: u64, state: State) {
        self.update(id, |s| s.item.state = state);
    }

    /// Takes the next thing to do.
    fn next(&mut self) -> Option<Job> {
        let first = |index: &BTreeMap<Key, u64>| index.first_key_value().map(|(_, id)| *id);
        let id = self.waiting.iter().find_map(first)?;
        let attempt = self.number();
        self.update(id, |s| {
            s.item.state = State::Copying;
            s.item.done = 0;
        });
        self.speed.begin(Instant::now());
        let slot = self.slots.get(&id)?;
        let cancel = Arc::new(AtomicBool::new(false));
        self.current = Some(Current {
            id,
            host: slot.item.host.clone(),
            attempt,
            cancel: cancel.clone(),
            attached: false,
            kill: None,
            killed: false,
        });
        Some(Job {
            id,
            attempt,
            stage: slot.stage(),
            depth: slot.key.len() - 1,
            host: slot.item.host.clone(),
            dir: slot.item.dir,
            from: slot.item.from.clone(),
            to: slot.item.to.clone(),
            how: slot.how.clone(),
            auto_number: slot.auto_number,
            typed: slot.typed,
            cancel,
        })
    }

    /// `done` bytes of the item are copied by now.
    fn record(&mut self, id: u64, done: u64, now: Instant) {
        if let Some(slot) = self.slots.get_mut(&id) {
            let more = done.saturating_sub(slot.item.done);
            slot.item.done = done;
            self.speed.add(more, now);
        }
    }

    fn finish(&mut self, current: &Current, result: Result<Ended, CopyError>) {
        let id = current.id;
        let cancelled = current.cancel.load(Ordering::Relaxed);
        let ended = match result {
            // Too late to cancel: the file is in its place.
            Ok(Ended::Copied { to, bytes, warning }) => {
                self.record(id, bytes, Instant::now());
                return self.update(id, |s| {
                    s.rename(to);
                    s.item.size = bytes;
                    s.item.state = State::Done(warning);
                });
            }
            result if cancelled => {
                let leftover = result.err().and_then(|e| e.leftover);
                return self.update(id, |s| {
                    s.item.leftover = leftover.or(s.item.leftover.take());
                    s.item.state = State::Cancelled;
                });
            }
            Ok(ended) => ended,
            Err(CopyError { error, leftover }) => {
                let message = cut_reason(&error.to_string()).to_string();
                let no_connection = matches!(error, FsError::Disconnected(_));
                if no_connection {
                    self.fail_waiting(&current.host, &message);
                }
                let state = State::Failed {
                    message,
                    leftover,
                    no_connection,
                };
                return self.set_state(id, state);
            }
        };
        match ended {
            Ended::Listed { to, entries } => self.unfold(id, &to, entries),
            Ended::Measured(size) => self.update(id, |s| {
                s.item.size = size;
                s.measured = true;
                s.item.state = State::Waiting;
            }),
            Ended::Skipped(why) => self.set_state(id, State::Skipped(why)),
            Ended::Asks(q) => self.ask(id, q),
            Ended::Copied { .. } => unreachable!("handled above"),
        }
    }

    fn ask(&mut self, id: u64, q: Question) {
        let Some(slot) = self.slots.get(&id) else {
            return;
        };
        let class = slot.class(&q);
        let ask_again = slot.typed && class != Class::InPlace;
        let known = self.answers.get(&(slot.item.batch, class));
        match known.filter(|_| !ask_again).cloned() {
            Some(a) => self.update(id, |s| s.apply(&a, &q, true)),
            None => self.update(id, |s| {
                s.item.done = 0;
                s.item.state = State::Asking(q);
            }),
        }
    }

    /// Puts the contents of a folder in its place.
    fn unfold(&mut self, id: u64, to: &FsPath, mut entries: Vec<Entry>) {
        let Some(slot) = self.slots.get(&id) else {
            return;
        };
        let (folder, key) = (slot.item.clone(), slot.key.clone());
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        let mut ids = Vec::with_capacity(entries.len());
        for (i, entry) in (0..).zip(entries) {
            let kind = match entry.meta.kind {
                Kind::Symlink => entry.target,
                kind => Some(kind),
            };
            let is_link = entry.meta.kind == Kind::Symlink;
            let state = match kind {
                _ if !usable(folder.dir, &entry.name) => State::Skipped(SkipWhy::BadName),
                Some(Kind::Dir) if is_link => State::Skipped(SkipWhy::LinkToFolder),
                Some(Kind::File | Kind::Dir) => State::Waiting,
                Some(Kind::Other) => State::Skipped(SkipWhy::Special),
                Some(Kind::Symlink) | None => State::Skipped(SkipWhy::BrokenLink),
            };
            let is_file = entry.meta.kind == Kind::File;
            let item = Item {
                id: self.number(),
                is_dir: entry.meta.kind == Kind::Dir,
                from: folder.from.join(&entry.name),
                to: to.join(&entry.name),
                // Of a link it is the length of the path.
                size: if is_file { entry.meta.size } else { 0 },
                done: 0,
                state,
                ..folder.clone()
            };
            ids.push(item.id);
            let key = key.iter().copied().chain([i]).collect();
            self.insert(item, key, is_file);
        }
        let slots = &self.slots;
        let before = |id: &u64| slots.get(id).is_some_and(|s| s.key < key);
        let at = self.order.partition_point(before);
        self.order.splice(at..=at, ids);
        // After its contents, or the run would seem to be over.
        self.set_state(id, State::Done(None));
        self.slots.remove(&id);
    }

    fn fail_waiting(&mut self, host: &str, message: &str) {
        let ids = self.waiting.iter().flat_map(|index| index.values());
        let same = |id: &u64| self.slots.get(id).is_some_and(|s| s.item.host == host);
        for id in ids.copied().filter(same).collect::<Vec<_>>() {
            self.set_state(id, State::no_connection(message));
        }
    }

    fn connect_failed(&mut self, job: &Job, e: ConnectError) {
        // It was cancelled in the meantime. What was added since then deserves an
        // attempt of its own.
        if !self.is_current(job.attempt) {
            return;
        }
        let message = match e {
            ConnectError::NeedsTerminal => tr!(cp_needs_login).into(),
            ConnectError::Failed(why) => why,
        };
        self.fail_waiting(&job.host, &message);
        self.current = None;
        self.set_state(job.id, State::no_connection(&message));
    }

    fn is_current(&self, attempt: u64) -> bool {
        self.current.as_ref().is_some_and(|c| c.attempt == attempt)
    }

    fn answer(&mut self, id: u64, a: &Answer, all: bool) {
        let Some(slot) = self.slots.get(&id) else {
            return;
        };
        let State::Asking(q) = &slot.item.state else {
            return;
        };
        let (batch, class) = (slot.item.batch, slot.class(q));
        if !slot.accepts(class, a) {
            return;
        }
        // One name cannot be for all.
        if !all || matches!(a, Answer::Rename(_)) {
            return self.update(id, |s| s.answer(a, false));
        }
        self.answers.insert((batch, class), a.clone());
        let same = |id: &u64| {
            self.slots.get(id).is_some_and(|s| match &s.item.state {
                State::Asking(q) => s.item.batch == batch && s.class(q) == class,
                _ => false,
            })
        };
        for id in self
            .asking
            .values()
            .copied()
            .filter(same)
            .collect::<Vec<_>>()
        {
            self.update(id, |s| s.answer(a, true));
        }
    }

    /// Returns the attempt that has been told to stop, if it was not before.
    fn cancel(&mut self, id: u64) -> Option<u64> {
        match self.slots.get(&id)?.item.state {
            State::Waiting | State::LoggingIn(_) | State::Asking(_) => {
                self.set_state(id, State::Cancelled);
            }
            State::Copying => {
                let current = self.current.as_ref()?;
                if current.attached {
                    let before = current.cancel.swap(true, Ordering::Relaxed);
                    return (!before).then_some(current.attempt);
                }
                // Nothing has begun, and connecting can take minutes.
                self.current = None;
                self.set_state(id, State::Cancelled);
            }
            _ => {}
        }
        None
    }

    fn cancel_all(&mut self) -> Option<u64> {
        let indexes = self.waiting.iter().chain([&self.asking]);
        let ids: Vec<u64> = indexes.flat_map(|index| index.values().copied()).collect();
        let logging_in = match self.logging_in.is_empty() {
            true => Vec::new(),
            false => self.all(|s| matches!(s.state, State::LoggingIn(_))),
        };
        for id in ids.into_iter().chain(logging_in) {
            self.cancel(id);
        }
        let current = self.current.as_ref()?.id;
        self.cancel(current)
    }

    /// Marks the connection of the attempt as unusable and returns what ends it.
    fn condemn(&mut self, attempt: u64) -> Option<KillHandle> {
        let current = self.current.as_mut().filter(|c| c.attempt == attempt)?;
        let kill = current.kill.take()?;
        current.killed = true;
        Some(kill)
    }

    fn all(&self, which: impl Fn(&Item) -> bool) -> Vec<u64> {
        let slots = self.slots.iter().filter(|(_, s)| which(&s.item));
        slots.map(|(id, _)| *id).collect()
    }

    /// Lets the item, if it has failed or was cancelled, wait for the login, after which
    /// it starts over. If there was no connection, everything of the host that failed
    /// because of that goes with it. `false` if there is nothing to wait for the login.
    fn retry_after(&mut self, id: u64, login: u64) -> bool {
        // Nobody would copy it after `stop`.
        let Some(item) = self.slots.get(&id).map(|s| &s.item).filter(|_| !self.stop) else {
            return false;
        };
        let cut_off = |i: &Item| {
            matches!(
                i.state,
                State::Failed {
                    no_connection: true,
                    ..
                }
            )
        };
        let ids = match &item.state {
            _ if cut_off(item) => self.all(|i| cut_off(i) && i.host == item.host),
            State::Failed { .. } | State::Cancelled => vec![id],
            _ => return false,
        };
        self.start_over(ids, State::LoggingIn(login));
        true
    }

    fn start_over(&mut self, ids: Vec<u64>, state: State) {
        let batches: HashSet<u64> = ids.iter().map(|id| self.slots[id].item.batch).collect();
        // The targets may be others by now: nothing is replaced without asking again.
        self.answers.retain(|(batch, _), a| {
            !batches.contains(batch) || matches!(a, Answer::Skip | Answer::AutoNumber)
        });
        for id in ids {
            self.update(id, |s| {
                s.start_over();
                s.item.state = state.clone();
            });
        }
    }

    fn login_ended(&mut self, login: u64, result: Result<(), String>) {
        for id in self.all(|i| i.state == State::LoggingIn(login)) {
            let state = match &result {
                Ok(()) => State::Waiting,
                Err(why) => State::no_connection(why),
            };
            self.set_state(id, state);
        }
    }

    /// How many unfinished items have their source at or under one of the paths. A
    /// folder that is not listed yet counts too if one of them is inside of it.
    fn uncopied(&self, host: &str, dir: Direction, paths: &[(FsPath, bool)]) -> usize {
        // There may be very many of both.
        let chosen: HashSet<&[u8]> = paths.iter().map(|(p, _)| &p.0[..]).collect();
        let around: HashSet<&[u8]> = paths.iter().flat_map(|(p, _)| p.with_parents()).collect();
        let affected = |i: &Item| {
            !i.state.ended()
                && i.dir == dir
                // Uploads to any host are from this computer.
                && (dir == Direction::Upload || i.host == host)
                && (i.from.with_parents().any(|p| chosen.contains(p))
                    || i.is_dir && around.contains(&i.from.0[..]))
        };
        self.slots.values().filter(|s| affected(&s.item)).count()
    }

    fn clear_finished(&mut self) {
        self.slots.retain(|_, s| !s.item.state.ended());
        self.order.retain(|id| self.slots.contains_key(id));
        let batches: HashSet<u64> = self.slots.values().map(|s| s.item.batch).collect();
        self.answers.retain(|(batch, _), _| batches.contains(batch));
    }

    fn page(&self, offset: usize, count: usize) -> (Vec<Item>, usize) {
        let ids = self.order.iter().skip(offset).take(count);
        let slots = ids.filter_map(|id| self.slots.get(id));
        (slots.map(|s| s.item.clone()).collect(), self.order.len())
    }

    /// The number of the item in the list.
    fn row_of(&self, id: u64) -> Option<usize> {
        let key = &self.slots.get(&id)?.key;
        let before = |id: &u64| self.slots.get(id).is_some_and(|s| s.key < *key);
        Some(self.order.partition_point(before))
    }

    fn page_with(&self, id: Option<u64>, row: usize, offset: usize, height: usize) -> Page {
        let total = self.order.len();
        let row = id.and_then(|id| self.row_of(id)).unwrap_or(row);
        let row = row.min(total.saturating_sub(1));
        let first = (row + 1).saturating_sub(height);
        let last = row.min(total.saturating_sub(height));
        let offset = offset.clamp(first.min(last), last);
        Page {
            items: self.page(offset, height).0,
            offset,
            row,
            total,
        }
    }

    fn progress(&self, now: Instant) -> Option<Progress> {
        let first = |index: &BTreeMap<Key, u64>| index.first_key_value().map(|(_, id)| *id);
        let current = self.current.as_ref().map(|c| c.id);
        let logs_in = |id: &&u64| {
            let slot = self.slots.get(id);
            slot.is_some_and(|s| matches!(s.item.state, State::LoggingIn(_)))
        };
        let id = current
            .or_else(|| self.waiting.iter().find_map(first))
            .or_else(|| first(&self.asking))
            .or_else(|| match self.logging_in.is_empty() {
                true => None,
                false => self.order.iter().find(logs_in).copied(),
            })?;
        let slot = self.slots.get(&id)?;
        let running = current.and_then(|id| self.slots.get(&id));
        let done = self.copied_bytes + running.map_or(0, |s| s.item.done);
        // A file can grow while it is copied.
        let size = (self.copied_bytes + self.active_bytes).max(done);
        let rate = self.speed.per_second(now);
        let incomplete = running.is_some_and(|s| s.stage() != Stage::Copy)
            || [Stage::List, Stage::Measure]
                .iter()
                .any(|stage| !self.waiting[*stage as usize].is_empty());
        let eta =
            (rate > 0 && !incomplete).then(|| Duration::from_secs((size - done).div_ceil(rate)));
        Some(Progress {
            name: display_name(slot.item.from.file_name()),
            dir: slot.item.dir,
            done,
            size,
            rate,
            eta,
            waiting: self.waiting.iter().map(BTreeMap::len).sum(),
            logging_in: self.logging_in.values().sum(),
            asking: self.asking.len(),
            incomplete,
        })
    }
}

struct Shared {
    items: Mutex<Items>,
    /// Something happened that the worker or someone waiting for it may care about.
    changed: Condvar,
    patience: Duration,
}

impl Shared {
    fn new(patience: Duration) -> Shared {
        Shared {
            items: Mutex::default(),
            changed: Condvar::new(),
            patience,
        }
    }

    /// A panic of the worker must not spread to the interface.
    fn lock(&self) -> MutexGuard<'_, Items> {
        self.items.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Waits while `busy`, but not longer than until `deadline`.
    fn wait_until<'a>(
        &self,
        st: MutexGuard<'a, Items>,
        deadline: Instant,
        busy: impl Fn(&Items) -> bool,
    ) -> MutexGuard<'a, Items> {
        let left = deadline.saturating_duration_since(Instant::now());
        let waited = self.changed.wait_timeout_while(st, left, |st| busy(st));
        waited.unwrap_or_else(PoisonError::into_inner).0
    }

    /// The work begins. `false` if it was cancelled before that.
    fn attach(&self, attempt: u64, kill: Option<KillHandle>) -> bool {
        let mut st = self.lock();
        match st.current.as_mut().filter(|c| c.attempt == attempt) {
            Some(current) => {
                current.attached = true;
                current.kill = kill;
                true
            }
            None => false,
        }
    }

    /// Returns whether the connection can be used again.
    fn finish(&self, attempt: u64, result: Result<Ended, CopyError>) -> bool {
        let mut st = self.lock();
        let Some(current) = st.current.take_if(|c| c.attempt == attempt) else {
            return false;
        };
        let lost = matches!(&result, Err(e) if matches!(e.error, FsError::Disconnected(_)));
        // `kill` takes effect later, so a killed connection may still seem alive.
        let usable = !current.killed && !lost;
        st.finish(&current, result);
        self.changed.notify_all();
        usable
    }

    /// Cuts the connection if the attempt does not end soon.
    fn cut_off(self: &Arc<Self>, attempt: u64) {
        let shared = self.clone();
        let deadline = Instant::now() + self.patience;
        let wait = move || {
            let st = shared.lock();
            let mut st = shared.wait_until(st, deadline, |st| st.is_current(attempt));
            let kill = st.condemn(attempt);
            drop(st);
            if let Some(kill) = kill {
                kill.kill();
            }
        };
        if thread::Builder::new().spawn(wait).is_err() {
            let kill = self.lock().condemn(attempt);
            if let Some(kill) = kill {
                kill.kill();
            }
        }
    }
}

pub struct Queue {
    shared: Arc<Shared>,
    /// `None` once it has been joined.
    worker: Option<JoinHandle<()>>,
}

impl Queue {
    pub fn new(connector: Box<dyn Connector>) -> Queue {
        Queue::with_patience(connector, PATIENCE)
    }

    fn with_patience(connector: Box<dyn Connector>, patience: Duration) -> Queue {
        let shared = Arc::new(Shared::new(patience));
        let mut worker = Worker {
            shared: shared.clone(),
            connector,
            connections: HashMap::new(),
        };
        let worker = thread::spawn(move || {
            let shared = worker.shared.clone();
            // Closing the connections may panic too, or take long.
            let _ = catch_unwind(AssertUnwindSafe(move || worker.run()));
            shared.lock().exited = true;
            shared.changed.notify_all();
        });
        Queue {
            shared,
            worker: Some(worker),
        }
    }

    /// Changes the state and wakes the worker.
    fn change<T>(&self, change: impl FnOnce(&mut Items) -> T) -> T {
        let result = change(&mut self.shared.lock());
        self.shared.changed.notify_all();
        result
    }

    /// Copies files and folders (`true`) into the folder `dest`. Questions about
    /// them can be answered together.
    pub fn add(&self, host: &str, dir: Direction, sources: Vec<(FsPath, bool)>, dest: FsPath) {
        self.change(|st| {
            // Nobody would copy them any more.
            if !st.stop {
                st.add(host, dir, sources, dest);
            }
        });
    }

    /// Everything but the folders whose contents have taken their place.
    pub fn items(&self) -> Vec<Item> {
        self.page(0, usize::MAX).0
    }

    /// A part of `items`, and how many there are in all.
    pub fn page(&self, offset: usize, count: usize) -> (Vec<Item>, usize) {
        self.shared.lock().page(offset, count)
    }

    /// `height` items, the one with this `id` among them, or if it is gone, the one in
    /// this `row`. Starts at `offset` if that is possible.
    pub fn page_with(&self, id: Option<u64>, row: usize, offset: usize, height: usize) -> Page {
        self.shared.lock().page_with(id, row, offset, height)
    }

    pub fn item(&self, id: u64) -> Option<Item> {
        let st = self.shared.lock();
        st.slots.get(&id).map(|s| s.item.clone())
    }

    /// The first item that waits for an answer, or else the one being copied, or the
    /// first that has failed.
    pub fn most_urgent(&self) -> Option<u64> {
        let st = self.shared.lock();
        let asking = st.asking.first_key_value().map(|(_, id)| *id);
        let failed = |id: &&u64| {
            let state = st.slots.get(id).map(|s| &s.item.state);
            matches!(state, Some(State::Failed { .. }))
        };
        asking
            .or_else(|| st.current.as_ref().map(|c| c.id))
            .or_else(|| st.order.iter().find(failed).copied())
    }

    /// How many have failed and were not started again.
    pub fn failed(&self) -> usize {
        let st = self.shared.lock();
        let failed = |s: &&Slot| matches!(s.item.state, State::Failed { .. });
        st.slots.values().filter(failed).count()
    }

    /// `None` if there is nothing to copy and nothing to answer.
    pub fn progress(&self) -> Option<Progress> {
        self.shared.lock().progress(Instant::now())
    }

    /// How many have not ended: they wait for their turn, a login or an answer, or are
    /// being copied.
    pub fn unfinished(&self, host: Option<&str>) -> usize {
        let st = self.shared.lock();
        match host {
            Some(host) => st.unfinished.get(host).copied().unwrap_or(0),
            None => st.unfinished.values().sum(),
        }
    }

    /// Counts what is still to be copied from some paths of a host, or for uploads of
    /// this computer. Looks at every item, so it is not for every frame.
    pub fn uncopied(&self) -> Uncopied {
        let shared = self.shared.clone();
        Box::new(move |host, dir, paths| shared.lock().uncopied(host, dir, paths))
    }

    /// Answers the question of the item, or with `all` all such questions of its
    /// batch, future ones included. What makes no sense as an answer is ignored.
    pub fn answer(&self, id: u64, a: Answer, all: bool) {
        self.change(|st| st.answer(id, &a, all));
    }

    /// What is being copied stops a little later.
    pub fn cancel(&self, id: u64) {
        if let Some(attempt) = self.change(|st| st.cancel(id)) {
            self.shared.cut_off(attempt);
        }
    }

    pub fn cancel_all(&self) {
        if let Some(attempt) = self.change(Items::cancel_all) {
            self.shared.cut_off(attempt);
        }
    }

    /// Starts one item again, if it has failed or was cancelled.
    #[cfg(test)]
    pub fn retry(&self, id: u64) {
        self.change(|st| {
            let ended = |s: &Slot| matches!(s.item.state, State::Failed { .. } | State::Cancelled);
            if !st.stop && st.slots.get(&id).is_some_and(ended) {
                st.start_over(vec![id], State::Waiting);
            }
        });
    }

    /// See `Items::retry_after`. To be followed by `login_ended`.
    pub fn retry_after(&self, id: u64, login: u64) -> bool {
        self.change(|st| st.retry_after(id, login))
    }

    /// Whether an item still waits for this login.
    pub fn needs_login(&self, login: u64) -> bool {
        self.shared.lock().logging_in.contains_key(&login)
    }

    /// Starts what has been waiting for the login, or tells there why it failed.
    pub fn login_ended(&self, login: u64, result: Result<(), String>) {
        self.change(|st| st.login_ended(login, result));
    }

    /// Removes everything that is not `unfinished`, failures included.
    pub fn clear_finished(&self) {
        self.change(Items::clear_finished);
    }

    /// Target folders where everything has ended since the last call, and which may
    /// look different now.
    pub fn take_finished_dirs(&self) -> Vec<(String, Direction, FsPath)> {
        std::mem::take(&mut self.shared.lock().finished)
            .into_iter()
            .collect()
    }

    /// Cancels everything, waits for the temporary files to be removed and ends the
    /// thread. After half of `limit` it cuts the connection. `false`: that did not
    /// help either, and the thread is left behind. Nothing can be added after this.
    pub fn shutdown(&mut self, limit: Duration) -> bool {
        let start = Instant::now();
        let running = |st: &Items| !st.exited;
        self.stop();
        let mut st = self
            .shared
            .wait_until(self.shared.lock(), start + limit / 2, running);
        if running(&st) {
            let attempt = st.current.as_ref().map(|c| c.attempt);
            let kill = attempt.and_then(|a| st.condemn(a));
            drop(st);
            if let Some(kill) = kill {
                kill.kill();
            }
            st = self
                .shared
                .wait_until(self.shared.lock(), start + limit, running);
        }
        let exited = st.exited;
        drop(st);
        if exited && let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        exited
    }

    fn stop(&self) {
        self.change(|st| {
            st.cancel_all();
            st.stop = true;
        });
    }
}

impl Drop for Queue {
    fn drop(&mut self) {
        self.stop();
    }
}

/// See `Queue::uncopied`.
pub type Uncopied = Box<dyn Fn(&str, Direction, &[(FsPath, bool)]) -> usize + Send>;

enum Step {
    Work(Job),
    /// These hosts have nothing left to do.
    Close(Vec<String>),
    Exit,
}

struct Worker {
    shared: Arc<Shared>,
    connector: Box<dyn Connector>,
    connections: HashMap<String, Connection>,
}

impl Worker {
    fn run(&mut self) {
        loop {
            match self.step() {
                Step::Exit => return,
                Step::Close(hosts) => {
                    for host in hosts {
                        let connection = self.connections.remove(&host);
                        let _ = catch_unwind(AssertUnwindSafe(|| drop(connection)));
                    }
                }
                Step::Work(job) => {
                    let worked = catch_unwind(AssertUnwindSafe(|| self.work(&job)));
                    if let Err(panic) = worked {
                        // Its connection is gone: `work` had taken it.
                        let why = tr!(cp_internal, panic_text(&*panic));
                        let failure = FsError::Other(why).into();
                        self.shared.finish(job.attempt, Err(failure));
                    }
                }
            }
        }
    }

    /// Waits for something to do.
    fn step(&self) -> Step {
        let mut st = self.shared.lock();
        loop {
            if st.stop {
                return Step::Exit;
            }
            let hosts = self.connections.keys();
            let unused = hosts.filter(|h| !st.unfinished.contains_key(*h));
            let unused: Vec<String> = unused.cloned().collect();
            if !unused.is_empty() {
                return Step::Close(unused);
            }
            if let Some(job) = st.next() {
                return Step::Work(job);
            }
            let waited = self.shared.changed.wait(st);
            st = waited.unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn work(&mut self, job: &Job) {
        let mut connection = match self.connections.remove(&job.host) {
            Some(connection) => connection,
            None => match self.connector.connect(&job.host) {
                Ok(connection) => connection,
                Err(e) => return self.shared.lock().connect_failed(job, e),
            },
        };
        let usable = !self.shared.attach(job.attempt, connection.kill.clone()) || {
            let mut local = LocalFs;
            let remote = &mut *connection.fs;
            let result = match job.dir {
                Direction::Upload => self.perform(job, &mut local, remote),
                Direction::Download => self.perform(job, remote, &mut local),
            };
            self.shared.finish(job.attempt, result)
        };
        if usable {
            self.connections.insert(job.host.clone(), connection);
        }
    }

    fn perform(&self, job: &Job, src: &mut dyn Fs, dst: &mut dyn Fs) -> Result<Ended, CopyError> {
        match job.stage {
            Stage::List => Ok(list(job, src, dst)?),
            Stage::Measure => Ok(measure(job, src)?),
            Stage::Copy => self.copy(job, src, dst),
        }
    }

    fn copy(&self, job: &Job, src: &mut dyn Fs, dst: &mut dyn Fs) -> Result<Ended, CopyError> {
        for to in job.names() {
            let mut bytes = 0;
            let mut shown = Instant::now();
            let mut progress = |copied| {
                bytes = copied;
                let now = Instant::now();
                if now.duration_since(shown) >= UPDATE_EVERY {
                    shown = now;
                    self.shared.lock().record(job.id, copied, now);
                }
            };
            let ctl = Ctl {
                cancel: &job.cancel,
                progress: &mut progress,
            };
            match copy_file(src, &job.from, dst, &to, job.how.clone(), ctl)? {
                Outcome::Done { warning } => return Ok(Ended::Copied { to, bytes, warning }),
                Outcome::Exists { .. } if job.auto_number => job.check()?,
                Outcome::Exists { source, target } => {
                    return Ok(Ended::Asks(Question::Exists { source, target }));
                }
                Outcome::NeedsInPlace(why) => return Ok(Ended::Asks(Question::InPlace(why))),
            }
        }
        Err(no_free_name().into())
    }
}

impl Job {
    /// The targets to try until one is free.
    fn names(&self) -> impl Iterator<Item = FsPath> {
        let numbers = if self.auto_number { 1..u32::MAX } else { 0..1 };
        numbers.map(|n| match n {
            0 => self.to.clone(),
            n => folder_of(&self.to).join(&numbered(self.to.file_name(), n)),
        })
    }

    fn check(&self) -> Result<(), FsError> {
        match self.cancel.load(Ordering::Relaxed) {
            true => Err(FsError::Cancelled),
            false => Ok(()),
        }
    }
}

fn no_free_name() -> FsError {
    FsError::Other(tr!(cp_no_free_name).into())
}

/// Makes sure that the target folder exists and lists the source.
fn list(job: &Job, src: &mut dyn Fs, dst: &mut dyn Fs) -> Result<Ended, FsError> {
    if job.depth > MAX_DEPTH {
        return Err(FsError::Other(tr!(cp_too_deep).into()));
    }
    // Only a link that was chosen itself is followed.
    let source = match job.depth {
        0 => src.stat(&job.from)?,
        _ => src.lstat(&job.from)?,
    };
    if source.kind != Kind::Dir {
        return Err(FsError::Other(tr!(cp_not_a_folder).into()));
    }
    for to in job.names() {
        job.check()?;
        let there = match copy::find(dst, &to)? {
            Some(target) => Some(target),
            // We have to be able to write to it.
            None => match dst.mkdir(&to, source.mode.map(|m| m & 0o777 | 0o700)) {
                Ok(()) => None,
                Err(e @ FsError::Disconnected(_)) => return Err(e),
                // Perhaps somebody was faster.
                Err(e) => Some(copy::find(dst, &to)?.ok_or(e)?),
            },
        };
        match there {
            Some(_) if job.auto_number => continue,
            // Whoever types another name wants another folder, not to add to one.
            Some(target) if job.typed || target.kind != Kind::Dir => {
                return Ok(Ended::Asks(Question::Exists { source, target }));
            }
            _ => {}
        }
        job.check()?;
        let entries = src.list(&job.from)?;
        return Ok(Ended::Listed { to, entries });
    }
    Err(no_free_name())
}

/// Finds out how big a file is, and whether it is one.
fn measure(job: &Job, src: &mut dyn Fs) -> Result<Ended, FsError> {
    match copy::find(src, &job.from)? {
        None => Err(FsError::NotFound),
        Some(meta) => Ok(match meta.kind {
            Kind::Symlink => Ended::Skipped(SkipWhy::BrokenLink),
            Kind::Other => Ended::Skipped(SkipWhy::Special),
            // Copying will say what is wrong with a folder.
            Kind::File | Kind::Dir => Ended::Measured(meta.size),
        }),
    }
}

fn panic_text(panic: &(dyn Any + Send)) -> &str {
    let text = panic.downcast_ref::<&str>().copied();
    text.or_else(|| panic.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("panic")
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::files::fs::{Entry, FileWriter, WriteHow};
    use crate::files::testing::{Connect, Faults, FaultyFs};
    use std::ffi::OsStr;
    use std::io::{self, Read};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;
    use std::sync::atomic::AtomicUsize;

    const LIMIT: Duration = Duration::from_secs(5);

    fn os(p: &FsPath) -> &Path {
        Path::new(OsStr::from_bytes(&p.0))
    }

    fn put(p: &FsPath, data: &[u8]) {
        std::fs::write(os(p), data).unwrap();
    }

    fn get(p: &FsPath) -> Vec<u8> {
        std::fs::read(os(p)).unwrap()
    }

    fn mkdir(p: &FsPath) {
        std::fs::create_dir(os(p)).unwrap();
    }

    fn symlink(to: &[u8], at: &FsPath) {
        std::os::unix::fs::symlink(OsStr::from_bytes(to), os(at)).unwrap();
    }

    fn names(p: &FsPath) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(os(p))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    fn eventually(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + LIMIT;
        while !done() {
            assert!(Instant::now() < deadline, "never happened: {what}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Something that a thread waits for.
    #[derive(Default)]
    struct Gate {
        /// Whether it is open, and how many have come to it.
        state: Mutex<(bool, usize)>,
        changed: Condvar,
    }

    impl Gate {
        fn open(&self) {
            self.state.lock().unwrap().0 = true;
            self.changed.notify_all();
        }

        fn pass(&self) {
            let mut st = self.state.lock().unwrap();
            st.1 += 1;
            drop(self.changed.wait_while(st, |st| !st.0).unwrap());
        }

        fn arrived(&self) -> bool {
            self.state.lock().unwrap().1 > 0
        }
    }

    /// Opens the gate even if the test fails, so that no thread is left behind.
    struct Opens(Arc<Gate>);

    impl Drop for Opens {
        fn drop(&mut self) {
            self.0.open();
        }
    }

    fn plain(fs: impl Fs + 'static) -> Result<Connection, ConnectError> {
        Ok(Connection {
            fs: Box::new(fs),
            kill: None,
        })
    }

    fn queue(
        connect: impl FnMut(&str) -> Result<Connection, ConnectError> + Send + 'static,
    ) -> Queue {
        Queue::new(Box::new(Connect(connect)))
    }

    /// Servers are this machine.
    fn local_queue() -> Queue {
        queue(|_| plain(LocalFs))
    }

    /// Every connection shares the faults, like one server.
    fn faulty_queue() -> (Queue, Arc<Mutex<Faults>>) {
        let faults: Arc<Mutex<Faults>> = Arc::default();
        let shared = faults.clone();
        let queue = queue(move |_| {
            let mut fs = FaultyFs::new(LocalFs);
            fs.faults = shared.clone();
            plain(fs)
        });
        (queue, faults)
    }

    /// Does what `LocalFs` does, except for what `Trick` says.
    struct Tricky(Trick);

    enum Trick {
        /// Reading waits for the gate. If the flag is set by then, the connection
        /// is gone.
        Stuck(Arc<Gate>, Arc<AtomicBool>),
        /// Reading `bad` panics.
        Panics,
        /// Folders contain these files.
        Names(Vec<&'static [u8]>),
        /// Counts itself while it exists.
        Counted(Arc<AtomicUsize>),
    }

    impl Drop for Tricky {
        fn drop(&mut self) {
            if let Trick::Counted(n) = &self.0 {
                n.fetch_sub(1, Ordering::SeqCst);
            }
        }
    }

    struct StuckReader<'a>(Box<dyn Read + 'a>, Arc<Gate>, Arc<AtomicBool>);

    impl Read for StuckReader<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.1.pass();
            if self.2.load(Ordering::SeqCst) {
                return Err(FsError::Disconnected("killed".into()).into());
            }
            self.0.read(buf)
        }
    }

    impl Fs for Tricky {
        fn realpath(&mut self, p: &FsPath) -> Result<FsPath, FsError> {
            LocalFs.realpath(p)
        }
        fn list(&mut self, p: &FsPath) -> Result<Vec<Entry>, FsError> {
            let Trick::Names(names) = &self.0 else {
                return LocalFs.list(p);
            };
            let meta = Meta {
                kind: Kind::File,
                size: 0,
                mtime: None,
                mode: None,
                owner: None,
            };
            let entry = |name: &&[u8]| Entry {
                name: name.to_vec(),
                meta: meta.clone(),
                target: None,
            };
            Ok(names.iter().map(entry).collect())
        }
        fn stat(&mut self, p: &FsPath) -> Result<Meta, FsError> {
            LocalFs.stat(p)
        }
        fn lstat(&mut self, p: &FsPath) -> Result<Meta, FsError> {
            LocalFs.lstat(p)
        }
        fn mkdir(&mut self, p: &FsPath, mode: Option<u32>) -> Result<(), FsError> {
            LocalFs.mkdir(p, mode)
        }
        fn rmdir(&mut self, p: &FsPath) -> Result<(), FsError> {
            LocalFs.rmdir(p)
        }
        fn remove(&mut self, p: &FsPath) -> Result<(), FsError> {
            LocalFs.remove(p)
        }
        fn rename_new(&mut self, from: &FsPath, to: &FsPath) -> Result<(), FsError> {
            LocalFs.rename_new(from, to)
        }
        fn replace(&mut self, from: &FsPath, to: &FsPath) -> Result<bool, FsError> {
            LocalFs.replace(from, to)
        }
        fn set_attrs(
            &mut self,
            p: &FsPath,
            mode: Option<u32>,
            mtime: Option<i64>,
        ) -> Result<(), FsError> {
            LocalFs.set_attrs(p, mode, mtime)
        }
        fn reader<'a>(&'a mut self, p: &FsPath) -> Result<Box<dyn Read + 'a>, FsError> {
            let file = std::fs::File::open(os(p))?;
            match &self.0 {
                Trick::Stuck(gate, killed) => Ok(Box::new(StuckReader(
                    Box::new(file),
                    gate.clone(),
                    killed.clone(),
                ))),
                Trick::Panics if p.file_name() == b"bad" => panic!("a bug"),
                _ => Ok(Box::new(file)),
            }
        }
        fn writer<'a>(
            &'a mut self,
            _: &FsPath,
            _: WriteHow,
        ) -> Result<Box<dyn FileWriter + 'a>, FsError> {
            unreachable!("only for downloads")
        }
    }

    /// Two folders, `a` to copy from and `b` to copy to.
    struct Setup {
        _dir: tempfile::TempDir,
        a: FsPath,
        b: FsPath,
    }

    fn setup() -> Setup {
        let dir = tempfile::tempdir().unwrap();
        let root = FsPath(dir.path().as_os_str().as_bytes().to_vec());
        let root = LocalFs.realpath(&root).unwrap();
        let [a, b] = [root.join(b"a"), root.join(b"b")];
        mkdir(&a);
        mkdir(&b);
        Setup { _dir: dir, a, b }
    }

    impl Setup {
        /// Files with their own names as contents.
        fn sources(&self, names: &[&str]) -> Vec<(FsPath, bool)> {
            let make = |name: &&str| {
                let path = self.a.join(name.as_bytes());
                put(&path, name.as_bytes());
                (path, false)
            };
            names.iter().map(make).collect()
        }

        fn upload(&self, q: &Queue, sources: Vec<(FsPath, bool)>) {
            q.add("h", Direction::Upload, sources, self.b.clone());
        }

        fn download(&self, q: &Queue, sources: Vec<(FsPath, bool)>) {
            q.add("h", Direction::Download, sources, self.b.clone());
        }

        fn target(&self, name: &str) -> FsPath {
            self.b.join(name.as_bytes())
        }
    }

    /// Waits until nothing more will happen without an answer.
    fn settle(q: &Queue) -> Vec<Item> {
        eventually("the queue settles", || {
            let busy = |i: &Item| matches!(i.state, State::Waiting | State::Copying);
            !q.items().iter().any(busy)
        });
        q.items()
    }

    /// The only item whose source has the name.
    fn item(q: &Queue, name: &str) -> Item {
        let mut found = q.items();
        found.retain(|i| i.from.file_name() == name.as_bytes());
        assert_eq!(found.len(), 1, "{name}");
        found.remove(0)
    }

    fn answer(q: &Queue, name: &str, a: Answer, all: bool) {
        q.answer(item(q, name).id, a, all);
    }

    fn asks(i: &Item) -> bool {
        matches!(i.state, State::Asking(Question::Exists { .. }))
    }

    fn failure(i: &Item) -> &str {
        match &i.state {
            State::Failed { message, .. } => message,
            other => panic!("{other:?}"),
        }
    }

    const DONE: State = State::Done(None);

    #[test]
    fn copies_tree() {
        for dir in [Direction::Upload, Direction::Download] {
            let s = setup();
            let top = s.a.join(b"top");
            for d in ["top", "top/sub", "top/sub/deep", "top/empty"] {
                mkdir(&s.a.join(d.as_bytes()));
            }
            for f in ["top/1", "top/sub/2", "top/sub/deep/3"] {
                put(&s.a.join(f.as_bytes()), f.as_bytes());
            }
            let q = local_queue();
            q.add("h", dir, vec![(top, true)], s.b.clone());
            let items = settle(&q);
            // Finished folders are hidden; the rest is in the order of the tree.
            let names_seen: Vec<_> = items.iter().map(|i| i.from.file_name()).collect();
            assert_eq!(names_seen, [b"1", b"2", b"3"]);
            assert!(items.iter().all(|i| i.state == DONE && i.done == i.size));
            assert_eq!(names(&s.b), ["top"]);
            assert_eq!(names(&s.target("top")), ["1", "empty", "sub"]);
            assert!(names(&s.target("top/empty")).is_empty());
            for f in ["top/1", "top/sub/2", "top/sub/deep/3"] {
                assert_eq!(get(&s.target(f)), f.as_bytes());
            }
            assert_eq!(q.unfinished(None), 0);
            assert!(q.progress().is_none());

            let mut dirs = q.take_finished_dirs();
            dirs.sort_by(|a, b| a.2.cmp(&b.2));
            let expected = ["", "top", "top/sub", "top/sub/deep"].map(|d| match d {
                "" => ("h".to_string(), dir, s.b.clone()),
                d => ("h".to_string(), dir, s.target(d)),
            });
            assert_eq!(dirs, expected);
            assert!(q.take_finished_dirs().is_empty());
        }
    }

    #[test]
    fn folder_stays_writable_while_it_is_filled() {
        use std::os::unix::fs::PermissionsExt;
        let s = setup();
        let top = s.a.join(b"top");
        mkdir(&top);
        put(&top.join(b"f"), b"f");
        std::fs::set_permissions(os(&top), std::fs::Permissions::from_mode(0o555)).unwrap();
        let q = local_queue();
        s.upload(&q, vec![(top, true)]);
        assert_eq!(settle(&q)[0].state, DONE);
        let mode = LocalFs.stat(&s.target("top")).unwrap().mode.unwrap();
        assert_eq!(mode & 0o700, 0o700);
    }

    #[test]
    fn merge_asks_per_file() {
        let s = setup();
        let top = s.a.join(b"top");
        mkdir(&top);
        for f in [b"1", b"2", b"3"] {
            put(&top.join(f), b"new");
        }
        mkdir(&s.target("top"));
        put(&s.target("top/2"), b"old one");
        let q = local_queue();
        s.upload(&q, vec![(top, true)]);
        settle(&q);
        assert_eq!(item(&q, "1").state, DONE);
        assert_eq!(item(&q, "3").state, DONE);
        match item(&q, "2").state {
            State::Asking(Question::Exists { source, target }) => {
                assert_eq!((source.size, target.size), (3, 7));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(get(&s.target("top/2")), b"old one");
        assert_eq!((q.unfinished(None), q.unfinished(Some("h"))), (1, 1));
        assert_eq!(q.unfinished(Some("other")), 0);
        let p = q.progress().unwrap();
        assert_eq!((p.waiting, p.asking, p.incomplete), (0, 1, false));
    }

    #[test]
    fn answer_each() {
        let s = setup();
        let all = ["replace", "skip", "rename", "auto.txt"];
        let sources = s.sources(&all);
        for name in all {
            put(&s.target(name), b"old");
        }
        put(&s.target("auto (1).txt"), b"old");
        let q = local_queue();
        s.upload(&q, sources);
        assert!(settle(&q).iter().all(asks));
        answer(&q, "replace", Answer::Replace, false);
        answer(&q, "skip", Answer::Skip, false);
        answer(&q, "rename", Answer::Rename(b"x".to_vec()), false);
        answer(&q, "auto.txt", Answer::AutoNumber, false);
        settle(&q);
        assert_eq!(item(&q, "skip").state, State::Skipped(SkipWhy::User));
        for (name, to) in [
            ("replace", "replace"),
            ("rename", "x"),
            ("auto.txt", "auto (2).txt"),
        ] {
            let i = item(&q, name);
            assert_eq!((i.state, i.to), (DONE, s.target(to)));
            assert_eq!(get(&s.target(to)), name.as_bytes());
        }
        for name in ["skip", "rename", "auto.txt", "auto (1).txt"] {
            assert_eq!(get(&s.target(name)), b"old");
        }
        assert_eq!(names(&s.b).len(), 7);
    }

    #[test]
    fn answer_for_all_stays_in_batch() {
        let s = setup();
        let first = s.sources(&["1", "2", "3"]);
        for name in ["1", "2", "3", "4"] {
            put(&s.target(name), b"old");
        }
        let q = local_queue();
        s.upload(&q, first.clone());
        s.upload(&q, s.sources(&["4"]));
        assert!(settle(&q).iter().all(asks));
        answer(&q, "2", Answer::Replace, true);
        settle(&q);
        for name in ["1", "2", "3"] {
            assert_eq!(item(&q, name).state, DONE);
            assert_eq!(get(&s.target(name)), name.as_bytes());
        }
        assert!(asks(&item(&q, "4")));
        assert_eq!(get(&s.target("4")), b"old");
        s.upload(&q, first[..1].to_vec());
        assert!(asks(settle(&q).last().unwrap()));
    }

    #[test]
    fn answer_for_all_covers_later_questions() {
        let s = setup();
        let sources = s.sources(&["1", "2"]);
        put(&s.target("1"), b"old");
        put(&s.target("2"), b"old");
        let gate = Arc::new(Gate::default());
        let _opens = Opens(gate.clone());
        let trick = (gate.clone(), Arc::new(AtomicBool::new(false)));
        let q = queue(move |_| plain(Tricky(Trick::Stuck(trick.0.clone(), trick.1.clone()))));
        // Reading a file that has no old version holds the queue between the two.
        let mut all = sources;
        all.insert(1, s.sources(&["between"]).remove(0));
        s.download(&q, all);
        eventually("the second file is read", || gate.arrived());
        answer(&q, "1", Answer::Skip, true);
        gate.open();
        settle(&q);
        for name in ["1", "2"] {
            assert_eq!(item(&q, name).state, State::Skipped(SkipWhy::User));
        }
    }

    #[test]
    fn in_place_question() {
        let s = setup();
        let sources = s.sources(&["1", "2"]);
        put(&s.target("1"), b"old");
        put(&s.target("2"), b"old");
        let (q, faults) = faulty_queue();
        faults.lock().unwrap().deny_create = true;
        s.upload(&q, sources);
        settle(&q);
        let question = State::Asking(Question::InPlace(InPlaceWhy::FolderNotWritable));
        // Answers for all are remembered for each kind of question.
        answer(&q, "1", Answer::InPlace, true);
        assert!(asks(&item(&q, "1")));
        answer(&q, "1", Answer::Replace, true);
        assert!(settle(&q).iter().all(|i| i.state == question));
        answer(&q, "1", Answer::Replace, true);
        assert_eq!(item(&q, "1").state, question);
        assert_eq!(get(&s.target("1")), b"old");
        answer(&q, "1", Answer::InPlace, false);
        settle(&q);
        assert_eq!(item(&q, "1").state, DONE);
        assert_eq!(get(&s.target("1")), b"1");
        assert_eq!(item(&q, "2").state, question);
        answer(&q, "2", Answer::Skip, false);
        assert_eq!(item(&q, "2").state, State::Skipped(SkipWhy::User));
    }

    #[test]
    fn typed_names_are_checked() {
        let s = setup();
        let sources = s.sources(&["f"]);
        put(&s.target("f"), b"old");
        put(&s.target("taken"), b"old");
        let q = local_queue();
        s.upload(&q, sources);
        settle(&q);
        for bad in [&b""[..], b"..", b"a/b", b"a\0"] {
            answer(&q, "f", Answer::Rename(bad.to_vec()), false);
            assert!(asks(&item(&q, "f")));
        }
        answer(&q, "f", Answer::Rename(b"taken".to_vec()), false);
        let i = settle(&q).remove(0);
        assert!(asks(&i));
        assert_eq!(i.to, s.target("taken"));
        assert_eq!(get(&s.target("taken")), b"old");
    }

    #[test]
    fn folder_against_file() {
        let s = setup();
        let mut sources = s.sources(&["file", "plain"]);
        put(&s.target("plain"), b"old");
        mkdir(&s.target("file"));
        for name in ["d1", "d2"] {
            let d = s.a.join(name.as_bytes());
            mkdir(&d);
            put(&d.join(format!("in {name}").as_bytes()), b"child");
            put(&s.target(name), b"old");
            sources.push((d, true));
        }
        put(&s.target("d2 (1)"), b"old");
        let q = local_queue();
        s.upload(&q, sources);
        assert!(settle(&q).iter().all(asks));
        // Only files can be replaced, and only that answer is remembered for them.
        answer(&q, "d1", Answer::Replace, true);
        answer(&q, "file", Answer::Replace, true);
        assert!(settle(&q).iter().all(asks));
        answer(&q, "plain", Answer::Replace, true);
        settle(&q);
        assert_eq!(item(&q, "plain").state, DONE);
        assert!(asks(&item(&q, "d1")) && asks(&item(&q, "file")));

        answer(&q, "d1", Answer::Rename(b"new".to_vec()), false);
        settle(&q);
        assert_eq!(get(&s.target("new/in d1")), b"child");
        answer(&q, "file", Answer::AutoNumber, true);
        settle(&q);
        assert_eq!(get(&s.target("file (1)")), b"file");
        assert_eq!(get(&s.target("d2 (2)/in d2")), b"child");
        assert_eq!(get(&s.target("d2")), b"old");
        assert_eq!(q.unfinished(None), 0);
    }

    #[test]
    fn links_and_cycles() {
        let s = setup();
        let top = s.a.join(b"top");
        mkdir(&top);
        put(&s.a.join(b"outside"), b"data");
        symlink(b"..", &top.join(b"parent"));
        symlink(b"nowhere", &top.join(b"broken"));
        symlink(b"../outside", &top.join(b"link"));
        let _socket = std::os::unix::net::UnixListener::bind(os(&top.join(b"socket"))).unwrap();
        let chosen = s.a.join(b"chosen");
        symlink(b"top", &chosen);
        let q = local_queue();
        s.upload(&q, vec![(chosen, true)]);
        settle(&q);
        for (name, why) in [
            ("parent", SkipWhy::LinkToFolder),
            ("broken", SkipWhy::BrokenLink),
            ("socket", SkipWhy::Special),
        ] {
            assert_eq!(item(&q, name).state, State::Skipped(why));
        }
        assert_eq!(item(&q, "link").state, DONE);
        assert_eq!(names(&s.target("chosen")), ["link"]);
        let copy = LocalFs.lstat(&s.target("chosen/link")).unwrap();
        assert_eq!((copy.kind, copy.size), (Kind::File, 4));

        // The same when they are chosen themselves.
        let q = local_queue();
        let sources = ["broken", "socket"].map(|n| (top.join(n.as_bytes()), false));
        s.upload(&q, sources.to_vec());
        settle(&q);
        let state = |name| item(&q, name).state;
        assert_eq!(state("broken"), State::Skipped(SkipWhy::BrokenLink));
        assert_eq!(state("socket"), State::Skipped(SkipWhy::Special));
    }

    #[test]
    fn bad_names_from_the_server() {
        let s = setup();
        let top = s.a.join(b"top");
        mkdir(&top);
        put(&top.join(b"good"), b"");
        let q = queue(|_| {
            let names: Vec<&[u8]> = vec![b"..", b"../evil", b"good"];
            plain(Tricky(Trick::Names(names)))
        });
        s.download(&q, vec![(top, true)]);
        let states: Vec<_> = settle(&q).into_iter().map(|i| i.state).collect();
        let bad = State::Skipped(SkipWhy::BadName);
        assert_eq!(states, [bad.clone(), bad, DONE]);
        assert_eq!(names(&s.b), ["top"]);
        assert_eq!(names(&s.target("top")), ["good"]);
    }

    #[test]
    fn source_vanished() {
        let s = setup();
        let mut sources = s.sources(&["1", "2", "3"]);
        std::fs::remove_file(os(&sources[1].0)).unwrap();
        sources.push((s.a.join(b"no folder"), true));
        let q = local_queue();
        s.upload(&q, sources);
        settle(&q);
        assert_eq!(item(&q, "1").state, DONE);
        assert_eq!(item(&q, "3").state, DONE);
        assert_eq!(failure(&item(&q, "2")), FsError::NotFound.to_string());
        failure(&item(&q, "no folder"));
        assert_eq!(names(&s.b), ["1", "3"]);
    }

    #[test]
    fn folder_into_itself() {
        let s = setup();
        put(&s.a.join(b"f"), b"f");
        let sub = s.a.join(b"sub");
        mkdir(&sub);
        let q = local_queue();
        q.add("h", Direction::Upload, vec![(s.a.clone(), true)], sub);
        let items = settle(&q);
        let failed: Vec<_> = items.iter().filter(|i| i.state != DONE).collect();
        assert_eq!(failed.len(), 1);
        assert!(failure(failed[0]).contains("deep"));
        // Trying again changes nothing.
        q.retry(failed[0].id);
        settle(&q);
        assert_eq!(q.items().len(), items.len());
    }

    #[test]
    fn disconnect_only_hits_its_host() {
        let s = setup();
        let faults: Arc<Mutex<Faults>> = Arc::default();
        faults.lock().unwrap().fail_write_after = Some((1, FsError::Disconnected("lost".into())));
        let connects = Arc::new(Mutex::new(Vec::new()));
        let gate = Arc::new(Gate::default());
        let (f, c, g) = (faults.clone(), connects.clone(), gate.clone());
        let q = queue(move |host| {
            g.pass();
            c.lock().unwrap().push(host.to_string());
            if host == "b" {
                return plain(LocalFs);
            }
            let mut fs = FaultyFs::new(LocalFs);
            fs.faults = f.clone();
            plain(fs)
        });
        let add = |host, names: &[&str]| {
            q.add(host, Direction::Upload, s.sources(names), s.b.clone());
        };
        put(&s.target("asked"), b"old");
        add("a", &["asked", "a1", "a2"]);
        add("b", &["b1"]);
        add("a", &["a3"]);
        gate.open();
        settle(&q);
        for name in ["a1", "a2", "a3"] {
            match item(&q, name).state {
                State::Failed {
                    message,
                    leftover,
                    no_connection: true,
                } => {
                    assert!(message.contains("lost"), "{message}");
                    assert_eq!(leftover.is_some(), name == "a1");
                }
                other => panic!("{other:?}"),
            }
        }
        assert!(asks(&item(&q, "asked")));
        assert_eq!(item(&q, "b1").state, DONE);
        assert_eq!(*connects.lock().unwrap(), ["a", "b"]);

        *faults.lock().unwrap() = Faults::default();
        q.retry(item(&q, "a1").id);
        q.retry(item(&q, "a2").id);
        settle(&q);
        assert_eq!(item(&q, "a1").state, DONE);
        assert_eq!(item(&q, "a2").state, DONE);
        failure(&item(&q, "a3"));
        assert_eq!(*connects.lock().unwrap(), ["a", "b", "a"]);
    }

    /// Every waiting item gets a copy, and ssh's own words come this way too.
    #[test]
    fn long_reason_is_cut() {
        let long = "ж".repeat(100_000);
        let s = setup();
        let words = long.clone();
        let q = queue(move |_| Err(ConnectError::Failed(words.clone())));
        s.upload(&q, s.sources(&["1", "2", "3"]));
        let login = 1;
        for after_a_login in [false, true] {
            if after_a_login {
                assert!(q.retry_after(q.items()[0].id, login));
                q.login_ended(login, Err(long.clone()));
            }
            let items = settle(&q);
            assert_eq!(items.len(), 3);
            for i in &items {
                assert_eq!(failure(i), "ж".repeat(1000), "{after_a_login}");
            }
        }
        // While a file is copied.
        let faults = Faults {
            fail_read_after: Some((0, FsError::Disconnected(long))),
            ..Faults::default()
        };
        let (q, shared) = faulty_queue();
        *shared.lock().unwrap() = faults;
        s.download(&q, s.sources(&["4", "5"]));
        for i in settle(&q) {
            assert!(failure(&i).chars().count() <= 1000);
        }
    }

    #[test]
    fn sources_that_are_not_copied_yet() {
        let s = setup();
        for dir in ["dir", "dir/sub"] {
            mkdir(&s.a.join(dir.as_bytes()));
        }
        for file in ["dir/1", "dir/sub/2", "dir/sub/3", "dir2", "taken"] {
            put(&s.a.join(file.as_bytes()), b"new");
        }
        put(&s.target("taken"), b"old");
        let gate = Arc::<Gate>::default();
        let _opens = Opens(gate.clone());
        let waits = gate.clone();
        let q = queue(move |_| {
            waits.pass();
            plain(LocalFs)
        });
        let uncopied = q.uncopied();
        let count = |host: &str, dir, names: &[&str]| {
            let path = |n: &&str| (s.a.join(n.as_bytes()), true);
            uncopied(host, dir, &names.iter().map(path).collect::<Vec<_>>())
        };
        let up = Direction::Upload;
        assert_eq!(count("h", up, &["dir"]), 0);
        let sources = [("dir", true), ("dir2", false), ("taken", false)];
        s.upload(&q, sources.map(|(n, d)| (s.a.join(n.as_bytes()), d)).into());
        // Whole names, and what is not listed yet counts as one.
        assert_eq!(count("h", up, &["dir"]), 1);
        assert_eq!(count("h", up, &["dir2"]), 1);
        assert_eq!(count("h", up, &["dir", "taken", "dir2"]), 3);
        assert_eq!(count("h", up, &["di", "dir3", "1", "taken/x"]), 0);
        // It would be missing from the folder.
        assert_eq!(count("h", up, &["dir/sub"]), 1);
        assert_eq!(count("h", up, &["dir/sub", "dir/1"]), 1);
        // This computer is the same for all hosts, a server is not.
        assert_eq!(count("other", up, &["dir"]), 1);
        assert_eq!(count("h", Direction::Download, &["dir"]), 0);
        s.download(&q, vec![(s.a.join(b"dir2"), false)]);
        assert_eq!(count("h", Direction::Download, &["dir2"]), 1);
        assert_eq!(count("other", Direction::Download, &["dir2"]), 0);
        q.cancel(q.items()[3].id);
        assert_eq!(count("h", Direction::Download, &["dir2"]), 0);

        gate.open();
        settle(&q);
        // Copied, except for the one with a question.
        assert_eq!(count("h", up, &["dir", "dir2"]), 0);
        assert_eq!(count("h", up, &["taken"]), 1);
        answer(&q, "taken", Answer::Skip, false);
        assert_eq!(count("h", up, &["taken"]), 0);
    }

    /// Inside of a folder that has been listed.
    #[test]
    fn listed_sources_that_are_not_copied_yet() {
        let s = setup();
        mkdir(&s.a.join(b"dir"));
        mkdir(&s.target("dir"));
        let names: Vec<String> = (0..5).map(|i| format!("dir/{i}")).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        s.sources(&names);
        for name in &names {
            put(&s.target(name), b"old");
        }
        let q = local_queue();
        s.upload(&q, vec![(s.a.join(b"dir"), true)]);
        assert!(settle(&q).iter().all(asks));
        let uncopied = q.uncopied();
        let count = |name: &str| {
            uncopied(
                "h",
                Direction::Upload,
                &[(s.a.join(name.as_bytes()), false)],
            )
        };
        assert_eq!(count("dir"), 5);
        assert_eq!(count("dir/3"), 1);
        answer(&q, "3", Answer::Replace, false);
        settle(&q);
        assert_eq!((count("dir"), count("dir/3")), (4, 0));
    }

    #[test]
    fn retry_after_a_login() {
        let s = setup();
        let (q, faults) = faulty_queue();
        put(&s.target("2"), b"old");
        let lost = FsError::Disconnected("lost".into());
        s.upload(&q, vec![(s.a.join(b"missing"), false)]);
        settle(&q);
        faults.lock().unwrap().fail_write_after = Some((0, lost));
        s.upload(&q, s.sources(&["1", "2", "3"]));
        settle(&q);
        q.cancel_all();
        let ids = ["missing", "1", "2", "3"].map(|n| item(&q, n).id);
        *faults.lock().unwrap() = Faults::default();
        let waits = |login| {
            let items = q.items().into_iter();
            let items = items.filter(move |i| i.state == State::LoggingIn(login));
            items.map(|i| i.id).collect::<Vec<_>>()
        };
        // Not about the connection: alone.
        assert!(q.retry_after(ids[0], 1));
        assert_eq!(waits(1), ids[..1]);
        let p = q.progress().expect("the login is visible");
        assert_eq!((p.logging_in, p.waiting, p.asking), (1, 0, 0));
        assert!(q.needs_login(1) && !q.needs_login(2));
        assert!(!q.retry_after(ids[0], 2), "it waits already");
        q.cancel(ids[0]);
        assert!(!q.needs_login(1) && q.progress().is_none());
        q.login_ended(1, Ok(()));
        assert_eq!(item(&q, "missing").state, State::Cancelled);

        // What the connection took with it: together, and without the one before.
        let lost: Vec<u64> = {
            let failed = |i: &Item| matches!(i.state, State::Failed { .. });
            q.items()
                .iter()
                .filter(|i| failed(i))
                .map(|i| i.id)
                .collect()
        };
        assert!(lost.len() >= 2 && lost.contains(&ids[1]));
        assert!(q.retry_after(ids[1], 2));
        assert_eq!(waits(2), lost);
        assert_eq!(q.progress().unwrap().logging_in, lost.len());
        assert_eq!(q.unfinished(Some("h")), lost.len());
        q.login_ended(2, Err("no route".into()));
        assert_eq!(failure(&item(&q, "1")), "no route");
        assert!(item(&q, "1").leftover.is_some());
        assert!(q.retry_after(ids[1], 3));
        assert_eq!(waits(3), lost);
        q.login_ended(2, Ok(()));
        assert_eq!(waits(3), lost, "that was another login");
        q.login_ended(3, Ok(()));
        settle(&q);
        assert_eq!(item(&q, "1").state, DONE);
        assert_eq!(get(&s.target("2")), b"old");

        q.retry_after(ids[0], 4);
        q.cancel_all();
        assert_eq!((q.unfinished(None), q.needs_login(4)), (0, false));
    }

    #[test]
    fn one_failed_login_is_enough() {
        for e in [
            ConnectError::NeedsTerminal,
            ConnectError::Failed("no \x1b route".into()),
        ] {
            let s = setup();
            let gate = Arc::new(Gate::default());
            let attempts = Arc::new(AtomicUsize::new(0));
            let (g, n, error) = (gate.clone(), attempts.clone(), e.clone());
            let q = queue(move |_| {
                g.pass();
                n.fetch_add(1, Ordering::SeqCst);
                Err(error.clone())
            });
            s.upload(&q, s.sources(&["1", "2", "3"]));
            gate.open();
            for i in settle(&q) {
                match (i.state, &e) {
                    (
                        State::Failed {
                            message,
                            leftover: None,
                            no_connection,
                        },
                        e,
                    ) => {
                        assert!(no_connection);
                        let own = *e == ConnectError::NeedsTerminal;
                        assert!(own || message == "no \x1b route");
                    }
                    other => panic!("{other:?}"),
                }
            }
            assert_eq!(attempts.load(Ordering::SeqCst), 1);
        }
    }

    #[test]
    fn retry_forgets_the_answer() {
        let s = setup();
        let sources = s.sources(&["1", "2"]);
        put(&s.target("1"), b"old");
        put(&s.target("2"), b"old");
        let (q, faults) = faulty_queue();
        let full = || Some((0, FsError::Other("full".into())));
        s.upload(&q, sources);
        settle(&q);
        let id = item(&q, "1").id;
        q.retry(id);
        assert!(asks(&item(&q, "1")), "only what has ended can be retried");
        faults.lock().unwrap().fail_write_after = full();
        answer(&q, "1", Answer::Rename(b"x".to_vec()), false);
        settle(&q);
        assert_eq!(failure(&item(&q, "1")), "full");
        q.retry(id);
        settle(&q);
        let i = item(&q, "1");
        assert!(asks(&i));
        assert_eq!(i.to, s.target("1"));

        // The one for the whole batch too: it was about what was there then.
        answer(&q, "1", Answer::Replace, true);
        settle(&q);
        assert_eq!(failure(&item(&q, "1")), "full");
        faults.lock().unwrap().fail_write_after = None;
        q.retry(id);
        settle(&q);
        assert!(asks(&item(&q, "1")));
        assert_eq!(get(&s.target("1")), b"old");
        answer(&q, "1", Answer::Replace, true);
        settle(&q);
        assert_eq!(item(&q, "1").state, DONE);
        assert_eq!(get(&s.target("1")), b"1");
        q.retry(id);
        assert_eq!(item(&q, "1").state, DONE);
    }

    /// A queue whose downloads wait for the gate. Killing the connection opens it
    /// if `obeys`. Also counts the connections.
    fn stuck_queue(gate: &Arc<Gate>, obeys: bool, patience: Duration) -> (Queue, Arc<AtomicUsize>) {
        let connects = Arc::new(AtomicUsize::new(0));
        let (n, gate) = (connects.clone(), gate.clone());
        let connect = move |_: &str| {
            n.fetch_add(1, Ordering::SeqCst);
            let killed = Arc::new(AtomicBool::new(false));
            let (g, k) = (gate.clone(), killed.clone());
            Ok(Connection {
                fs: Box::new(Tricky(Trick::Stuck(gate.clone(), killed))),
                kill: Some(KillHandle::new(move || {
                    if obeys {
                        k.store(true, Ordering::SeqCst);
                        g.open();
                    }
                })),
            })
        };
        let q = Queue::with_patience(Box::new(Connect(connect)), patience);
        (q, connects)
    }

    #[test]
    fn cancel_waiting_and_running() {
        let s = setup();
        let gate = Arc::new(Gate::default());
        let _opens = Opens(gate.clone());
        let (q, connects) = stuck_queue(&gate, true, LIMIT * 10);
        s.download(&q, s.sources(&["1", "2", "3"]));
        eventually("the first file is read", || gate.arrived());
        assert_eq!(item(&q, "1").state, State::Copying);
        let p = q.progress().unwrap();
        assert_eq!((&*p.name, p.done, p.size), ("1", 0, 3));
        assert_eq!((p.waiting, p.asking, p.incomplete), (2, 0, false));
        q.cancel(item(&q, "2").id);
        assert_eq!(item(&q, "2").state, State::Cancelled);
        q.cancel(item(&q, "1").id);
        assert_eq!(item(&q, "1").state, State::Copying);
        gate.open();
        settle(&q);
        assert_eq!(item(&q, "1").state, State::Cancelled);
        assert_eq!(item(&q, "3").state, DONE);
        assert_eq!(names(&s.b), ["3"]);
        assert_eq!(connects.load(Ordering::SeqCst), 1);
        // What was cancelled can be tried again.
        q.retry(item(&q, "1").id);
        settle(&q);
        assert_eq!(names(&s.b), ["1", "3"]);
        q.clear_finished();
        assert!(q.items().is_empty());
        assert_eq!(q.page(0, 10).1, 0);
    }

    #[test]
    fn stuck_file_loses_its_connection() {
        let s = setup();
        let gate = Arc::new(Gate::default());
        let _opens = Opens(gate.clone());
        let (q, connects) = stuck_queue(&gate, true, Duration::from_millis(50));
        s.download(&q, s.sources(&["1", "2", "3"]));
        eventually("the first file is read", || gate.arrived());
        q.cancel(item(&q, "1").id);
        settle(&q);
        assert_eq!(item(&q, "1").state, State::Cancelled);
        assert_eq!(item(&q, "2").state, DONE);
        assert_eq!(item(&q, "3").state, DONE);
        assert_eq!(names(&s.b), ["2", "3"]);
        assert_eq!(connects.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn cancel_while_connecting() {
        let s = setup();
        let gate = Arc::new(Gate::default());
        let _opens = Opens(gate.clone());
        let g = gate.clone();
        let q = queue(move |_| {
            g.pass();
            plain(LocalFs)
        });
        s.upload(&q, s.sources(&["1", "2"]));
        eventually("the queue connects", || gate.arrived());
        let id = item(&q, "1").id;
        q.cancel(id);
        assert_eq!(item(&q, "1").state, State::Cancelled);
        gate.open();
        settle(&q);
        assert_eq!(item(&q, "1").state, State::Cancelled);
        assert_eq!(names(&s.b), ["2"]);
    }

    #[test]
    fn cancelled_upload_names_what_it_left() {
        let s = setup();
        let sources = s.sources(&["1"]);
        let shared = Shared::new(LIMIT);
        let mut st = shared.lock();
        st.add("h", Direction::Upload, sources, s.b.clone());
        let job = st.next().unwrap();
        drop(st);
        assert!(shared.attach(job.attempt, None));
        shared.lock().cancel(job.id);
        let temp = s.target("x.part");
        let gone = CopyError {
            error: FsError::Disconnected("killed".into()),
            leftover: Some(temp.clone()),
        };
        assert!(!shared.finish(job.attempt, Err(gone)), "not to be reused");
        let i = shared.lock().page(0, 1).0.remove(0);
        assert_eq!((i.state, i.leftover), (State::Cancelled, Some(temp)));
    }

    #[test]
    fn killed_connection_is_not_used_again() {
        let s = setup();
        let sources = s.sources(&["1"]);
        let shared = Shared::new(LIMIT);
        let mut st = shared.lock();
        st.add("h", Direction::Upload, sources, s.b.clone());
        let job = st.next().unwrap();
        drop(st);
        assert!(shared.attach(job.attempt, Some(KillHandle::new(|| {}))));
        let mut st = shared.lock();
        assert_eq!(st.cancel(job.id), Some(job.attempt));
        assert_eq!(st.cancel(job.id), None, "already told");
        assert!(st.condemn(job.attempt).is_some());
        drop(st);
        // The file made it before the kill took effect.
        let copied = Ended::Copied {
            to: job.to,
            bytes: 1,
            warning: None,
        };
        assert!(!shared.finish(job.attempt, Ok(copied)));
        assert_eq!(shared.lock().page(0, 1).0[0].state, DONE);
    }

    #[test]
    fn shutdown_cleans_up() {
        let s = setup();
        let gate = Arc::new(Gate::default());
        let _opens = Opens(gate.clone());
        let (mut q, _) = stuck_queue(&gate, true, LIMIT * 10);
        s.download(&q, s.sources(&["1", "2"]));
        eventually("the first file is read", || gate.arrived());
        assert_eq!(names(&s.b).len(), 1, "the temporary file");
        let start = Instant::now();
        assert!(q.shutdown(Duration::from_millis(400)));
        assert!(start.elapsed() >= Duration::from_millis(200), "killed late");
        assert!(names(&s.b).is_empty());
        assert!(q.items().iter().all(|i| i.state == State::Cancelled));

        // The same with a connection that answers.
        let s = setup();
        let data = vec![7; 64 << 20];
        put(&s.a.join(b"big"), &data);
        let mut q = local_queue();
        s.upload(&q, vec![(s.a.join(b"big"), false)]);
        eventually("the copying starts", || !names(&s.b).is_empty());
        assert!(q.shutdown(LIMIT));
        assert!(!names(&s.b).iter().any(|n| n.ends_with(".part")));
    }

    #[test]
    fn shutdown_keeps_its_limit() {
        let mut q = local_queue();
        let start = Instant::now();
        assert!(q.shutdown(LIMIT * 10));
        assert!(q.shutdown(LIMIT * 10));
        assert!(start.elapsed() < LIMIT);

        let s = setup();
        let gate = Arc::new(Gate::default());
        let _opens = Opens(gate.clone());
        let (mut q, _) = stuck_queue(&gate, false, LIMIT * 10);
        s.download(&q, s.sources(&["1"]));
        eventually("the file is read", || gate.arrived());
        let start = Instant::now();
        assert!(!q.shutdown(Duration::from_millis(100)));
        assert!(start.elapsed() < LIMIT);
    }

    #[test]
    fn panic_fails_one_file() {
        let s = setup();
        let connects = Arc::new(AtomicUsize::new(0));
        let n = connects.clone();
        let q = queue(move |_| {
            n.fetch_add(1, Ordering::SeqCst);
            plain(Tricky(Trick::Panics))
        });
        s.download(&q, s.sources(&["1", "bad", "2"]));
        settle(&q);
        assert!(failure(&item(&q, "bad")).contains("a bug"));
        assert_eq!(item(&q, "1").state, DONE);
        assert_eq!(item(&q, "2").state, DONE);
        assert_eq!(connects.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn unused_connections_are_closed() {
        let s = setup();
        let open = Arc::new(AtomicUsize::new(0));
        let n = open.clone();
        let q = queue(move |_| {
            n.fetch_add(1, Ordering::SeqCst);
            plain(Tricky(Trick::Counted(n.clone())))
        });
        put(&s.target("1"), b"old");
        s.download(&q, s.sources(&["1", "2"]));
        settle(&q);
        assert_eq!(open.load(Ordering::SeqCst), 1, "a question is open");
        q.cancel(item(&q, "1").id);
        eventually("it is closed", || open.load(Ordering::SeqCst) == 0);
        assert_eq!(item(&q, "2").state, DONE);
    }

    #[test]
    fn progress_counts_the_whole_run() {
        let p = |s: &str| FsPath(s.as_bytes().to_vec());
        let shared = Shared::new(LIMIT);
        let sources = vec![(p("/a/1"), false), (p("/a/d"), true), (p("/a/2"), false)];
        shared.lock().add("h", Direction::Upload, sources, p("/b"));
        let step = |from: &str, ended: Ended| {
            let job = shared.lock().next().unwrap();
            assert_eq!(job.from, p(from));
            assert!(shared.attach(job.attempt, None));
            assert!(shared.finish(job.attempt, Ok(ended)));
        };
        let copied = |to: &str, bytes| Ended::Copied {
            to: p(to),
            bytes,
            warning: None,
        };
        let state = |at| {
            let p = shared.lock().progress(at).unwrap();
            (p.done, p.size, p.waiting, p.incomplete)
        };
        let now = Instant::now();
        assert_eq!(state(now), (0, 0, 3, true));
        // Folders first, then the sizes, then the files.
        let (to, entries) = (p("/b/d"), Vec::new());
        step("/a/d", Ended::Listed { to, entries });
        assert_eq!(state(now), (0, 0, 2, true));
        step("/a/1", Ended::Measured(100));
        assert_eq!(state(now), (0, 100, 2, true));
        step("/a/2", Ended::Measured(300));
        assert_eq!(state(now), (0, 400, 2, false));
        step("/a/1", copied("/b/1", 100));
        assert_eq!(state(now), (100, 400, 1, false));

        let job = shared.lock().next().unwrap();
        shared.lock().record(job.id, 200, Instant::now());
        let progress = shared
            .lock()
            .progress(now + Duration::from_secs(1))
            .unwrap();
        assert_eq!((&*progress.name, progress.done), ("2", 300));
        assert!((290..=400).contains(&progress.rate), "{}", progress.rate);
        assert_eq!(progress.eta, Some(Duration::from_secs(1)));
        assert!(shared.attach(job.attempt, None));
        assert!(shared.finish(job.attempt, Ok(copied("/b/2", 300))));
        assert!(shared.lock().progress(now).is_none());
        // The next copying starts from zero.
        let sources = vec![(p("/a/3"), false)];
        shared.lock().add("h", Direction::Upload, sources, p("/b"));
        assert_eq!(state(now), (0, 0, 1, true));
    }

    #[test]
    fn changed_target_is_asked_about_again() {
        let s = setup();
        let sources = s.sources(&["f", "g"]);
        put(&s.target("f"), b"old");
        put(&s.target("g"), b"old");
        let q = local_queue();
        s.upload(&q, sources);
        settle(&q);
        put(&s.target("f"), b"newer than the question");
        answer(&q, "f", Answer::Replace, false);
        answer(&q, "g", Answer::Replace, false);
        settle(&q);
        match item(&q, "f").state {
            State::Asking(Question::Exists { target, .. }) => assert_eq!(target.size, 23),
            other => panic!("{other:?}"),
        }
        assert_eq!(get(&s.target("f")), b"newer than the question");
        assert_eq!(item(&q, "g").state, DONE);
        answer(&q, "f", Answer::Replace, false);
        settle(&q);
        assert_eq!(get(&s.target("f")), b"f");
        assert_eq!(names(&s.b), ["f", "g"]);
    }

    #[test]
    fn in_place_answer_is_for_the_version_seen() {
        let s = setup();
        let sources = s.sources(&["f"]);
        put(&s.target("f"), b"old");
        let (q, faults) = faulty_queue();
        faults.lock().unwrap().deny_create = true;
        s.upload(&q, sources);
        settle(&q);
        answer(&q, "f", Answer::Replace, false);
        settle(&q);
        assert!(matches!(
            item(&q, "f").state,
            State::Asking(Question::InPlace(_))
        ));
        put(&s.target("f"), b"newer");
        answer(&q, "f", Answer::InPlace, false);
        settle(&q);
        assert!(asks(&item(&q, "f")));
        assert_eq!(get(&s.target("f")), b"newer");
    }

    #[test]
    fn answer_for_all_ends_with_a_changed_target() {
        let s = setup();
        let sources = s.sources(&["1", "2", "hold"]);
        put(&s.target("1"), b"old");
        put(&s.target("2"), b"old");
        let gate = Arc::new(Gate::default());
        let _opens = Opens(gate.clone());
        let (q, _) = stuck_queue(&gate, true, LIMIT * 10);
        s.download(&q, sources);
        eventually("the last file is read", || gate.arrived());
        // Both wait until the last file is copied.
        answer(&q, "1", Answer::Replace, false);
        answer(&q, "2", Answer::Replace, true);
        put(&s.target("1"), b"changed since");
        gate.open();
        settle(&q);
        for name in ["1", "2", "hold"] {
            assert_eq!(item(&q, name).state, DONE);
            assert_eq!(get(&s.target(name)), name.as_bytes());
        }
    }

    #[test]
    fn answers_carry_the_version_in_question() {
        let s = setup();
        let sources = s.sources(&["1"]);
        let version = |size| Meta {
            size,
            ..LocalFs.stat(&sources[0].0).unwrap()
        };
        let exists = |size| {
            Ended::Asks(Question::Exists {
                source: version(1),
                target: version(size),
            })
        };
        let in_place = || Ended::Asks(Question::InPlace(InPlaceWhy::FolderNotWritable));
        for replace_all in [false, true] {
            let shared = Shared::new(LIMIT);
            let (dir, dest) = (Direction::Upload, s.b.clone());
            shared.lock().add("h", dir, sources.clone(), dest);
            let id = shared.lock().page(0, 1).0[0].id;
            // Expects the file to be copied like this, which then ends like that.
            let step = |how: How, ended: Ended| {
                let job = shared.lock().next().unwrap();
                assert_eq!((job.stage, job.how), (Stage::Copy, how));
                assert!(shared.attach(job.attempt, None));
                assert!(shared.finish(job.attempt, Ok(ended)));
            };
            let job = shared.lock().next().unwrap();
            assert!(shared.attach(job.attempt, None));
            assert!(shared.finish(job.attempt, Ok(Ended::Measured(1))));

            step(How::Ask, exists(10));
            shared.lock().answer(id, &Answer::Replace, false);
            step(How::Replace(Some(version(10))), in_place());
            shared.lock().answer(id, &Answer::InPlace, true);
            if replace_all {
                // As an answer about another file of the batch would.
                let mut st = shared.lock();
                let batch = st.page(0, 1).0[0].batch;
                st.answers.insert((batch, Class::File), Answer::Replace);
            }
            step(How::InPlace(Some(version(10))), exists(20));
            if !replace_all {
                // The answer about writing in place does not answer this.
                assert!(asks(&shared.lock().page(0, 1).0[0]));
                shared.lock().answer(id, &Answer::Replace, false);
            }
            // With no version left to differ from, the copying can only end.
            let now = (!replace_all).then(|| version(20));
            step(How::Replace(now.clone()), in_place());
            let to = s.target("1");
            let copied = Ended::Copied {
                to,
                bytes: 1,
                warning: None,
            };
            step(How::InPlace(now), copied);
            assert_eq!(shared.lock().page(0, 1).0[0].state, DONE);
        }
    }

    #[test]
    fn renamed_folder_does_not_merge() {
        let s = setup();
        let mut sources = s.sources(&["plain"]);
        put(&s.target("plain"), b"old");
        let d = s.a.join(b"d");
        mkdir(&d);
        put(&d.join(b"f"), b"new");
        put(&s.target("d"), b"a file");
        sources.push((d, true));
        for name in ["taken", "taken (1)"] {
            mkdir(&s.target(name));
            put(&s.target(name).join(b"f"), b"old");
        }
        let q = local_queue();
        s.upload(&q, sources);
        settle(&q);
        answer(&q, "plain", Answer::Replace, true);
        answer(&q, "d", Answer::Rename(b"taken".to_vec()), false);
        settle(&q);
        for a in [Answer::Replace, Answer::InPlace] {
            answer(&q, "d", a, false);
            let i = item(&q, "d");
            assert!(asks(&i));
            assert_eq!(i.to, s.target("taken"));
        }
        answer(&q, "d", Answer::AutoNumber, false);
        settle(&q);
        assert_eq!(get(&s.target("taken (2)/f")), b"new");
        assert_eq!(get(&s.target("taken/f")), b"old");
        assert_eq!(get(&s.target("taken (1)/f")), b"old");
    }

    #[test]
    fn retry_after_shutdown_is_ignored() {
        let s = setup();
        let mut q = local_queue();
        s.upload(&q, vec![(s.a.join(b"missing"), false)]);
        failure(&settle(&q)[0]);
        assert!(q.shutdown(LIMIT));
        q.retry(item(&q, "missing").id);
        failure(&item(&q, "missing"));
    }

    #[test]
    fn stale_login_failure_hits_nobody() {
        let s = setup();
        let sources = s.sources(&["1", "2"]);
        let shared = Shared::new(LIMIT);
        let mut st = shared.lock();
        st.add("h", Direction::Upload, sources[..1].to_vec(), s.b.clone());
        let job = st.next().unwrap();
        st.cancel(job.id);
        st.add("h", Direction::Upload, sources[1..].to_vec(), s.b.clone());
        st.connect_failed(&job, ConnectError::Failed("old".into()));
        let states: Vec<_> = st.page(0, 2).0.into_iter().map(|i| i.state).collect();
        assert_eq!(states, [State::Cancelled, State::Waiting]);
    }

    #[test]
    fn retry_keeps_the_leftover_in_sight() {
        let s = setup();
        let (q, faults) = faulty_queue();
        let lost = FsError::Disconnected("lost".into());
        faults.lock().unwrap().fail_write_after = Some((0, lost));
        s.upload(&q, s.sources(&["f"]));
        settle(&q);
        let State::Failed { leftover, .. } = item(&q, "f").state else {
            panic!("not failed");
        };
        assert!(leftover.is_some());
        *faults.lock().unwrap() = Faults::default();
        q.retry(item(&q, "f").id);
        settle(&q);
        let i = item(&q, "f");
        assert_eq!((i.state, i.leftover), (DONE, leftover));
    }

    #[test]
    fn speed_is_smoothed() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut speed = Speed::default();
        speed.begin(at(0));
        assert_eq!(speed.per_second(at(0)), 0);
        for i in 1..=100 {
            speed.add(100, at(i * 100));
        }
        assert_eq!(speed.per_second(at(10_000)), 1000);
        for i in 101..=115 {
            speed.add(300, at(i * 100));
        }
        assert_eq!(speed.per_second(at(11_500)), 2000);
        assert_eq!(speed.per_second(at(20_000)), 0);
        assert!(speed.samples.len() < 40);
    }

    #[test]
    fn huge_folder_is_cheap() {
        const COUNT: usize = 50_000;
        let p = |s: &str| FsPath(s.as_bytes().to_vec());
        let shared = Shared::new(LIMIT);
        shared
            .lock()
            .add("h", Direction::Upload, vec![(p("/a/d"), true)], p("/b"));
        let next = || {
            let job = shared.lock().next().unwrap();
            assert!(shared.attach(job.attempt, None));
            job
        };
        let meta = Meta {
            kind: Kind::File,
            size: 10,
            mtime: None,
            mode: None,
            owner: None,
        };
        let entry = |i| Entry {
            name: format!("{i:05}").into_bytes(),
            meta: meta.clone(),
            target: None,
        };
        let entries = (0..COUNT).map(entry).collect();
        let to = p("/b/d");
        let start = Instant::now();
        assert!(shared.finish(next().attempt, Ok(Ended::Listed { to, entries })));
        for i in 0..COUNT {
            let job = next();
            assert_eq!(job.from, p(&format!("/a/d/{i:05}")));
            // More often than the screen is drawn.
            if i % 10 == 0 {
                let (page, total) = shared.lock().page(i, 50);
                assert_eq!((page[0].id, total), (job.id, COUNT));
                assert_eq!(page.len(), 50.min(COUNT - i));
            }
            let progress = shared.lock().progress(Instant::now()).unwrap();
            assert_eq!((progress.done, progress.size), (i as u64 * 10, 500_000));
            assert_eq!(progress.waiting, COUNT - i - 1);
            let copied = Ended::Copied {
                to: job.to,
                bytes: 10,
                warning: None,
            };
            assert!(shared.finish(job.attempt, Ok(copied)));
        }
        assert!(shared.lock().page(COUNT, 50).0.is_empty());
        // Milliseconds per file would mean that something looks at all of them.
        assert!(start.elapsed() < Duration::from_secs(20));
    }

    #[test]
    fn page_follows_the_item() {
        let dir = tempfile::tempdir().unwrap();
        let root = FsPath(dir.path().as_os_str().as_bytes().to_vec());
        let (from, to) = (root.join(b"from"), root.join(b"to"));
        for folder in [&from, &from.join(b"big"), &to] {
            mkdir(folder);
        }
        for i in 0..20 {
            put(&from.join(b"big").join(format!("{i:02}").as_bytes()), b"x");
        }
        put(&from.join(b"last"), b"x");
        let gate = Arc::new(Gate::default());
        let _opens = Opens(gate.clone());
        let pass = gate.clone();
        let queue = queue(move |_| {
            pass.pass();
            plain(LocalFs)
        });
        let sources = vec![(from.join(b"big"), true), (from.join(b"last"), false)];
        queue.add("web-1", Direction::Upload, sources, to);
        let page = queue.page_with(None, 1, 0, 5);
        assert_eq!((page.total, page.row, page.offset), (2, 1, 0));
        let [folder, last] = [0, 1].map(|i| page.items[i].id);
        gate.open();
        eventually("copied", || queue.unfinished(None) == 0);
        let page = queue.page_with(Some(last), 1, 0, 5);
        assert_eq!((page.total, page.row, page.offset), (21, 20, 16));
        assert_eq!(page.items[4].id, last);
        // The folder has given way to its contents.
        let page = queue.page_with(Some(folder), 0, 16, 5);
        assert_eq!((page.row, page.offset), (0, 0));
        assert_eq!(page.items[0].from, from.join(b"big").join(b"00"));
        assert!(queue.item(folder).is_none());
        for (row, offset, height) in [(99, 99, 5), (0, 0, 0), (3, 0, 1), (5, 0, 100)] {
            let page = queue.page_with(None, row, offset, height);
            assert!(page.row < 21 && page.offset <= page.row);
            assert!(height == 0 || page.row < page.offset + height);
        }
        queue.clear_finished();
        let page = queue.page_with(Some(last), 20, 16, 5);
        assert_eq!((page.total, page.row, page.offset), (0, 0, 0));
    }
}
