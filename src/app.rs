//! Application state and input handling. Drawing lives in `ui.rs`.

use crate::files::fs::FsError;
use crate::files::manager::{Action, FilesMsg, LogIn, Manager};
use crate::files::path::FsPath;
use crate::files::queue::{Connection, Item, Queue, SshConnector, State};
use crate::files::queue_login::{Next, QueueLogins};
use crate::files::queue_view::target_place;
use crate::files::queue_window::{QueueAction, QueueView};
use crate::form::{FKey, HostForm, Kind};
use crate::input::TextArea;
use crate::keys::{self, Key};
use crate::known_hosts::{self, Candidate};
use crate::meta::{Meta, SortBy};
use crate::paths::Paths;
use crate::probe::{BgMsg, Effective, Job, Ping, Pool, ProbeCtx};
use crate::settings::Settings;
use crate::sftp::session::{ConnectError, Sessions};
use crate::sshconfig::{Config, HostEntry};
use crate::theme::{self, Theme};
use crate::tunnels::{self, Tunnels};
use crate::util::{self, shell_quote};
use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Matcher, Utf32Str};
use ratatui::crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
};
use ratatui::layout::Rect;
use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub enum Row {
    Header {
        label: String,
        key: String,
        count: usize,
        depth: usize,
        collapsed: bool,
    },
    Host {
        idx: usize,
        depth: usize,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Info,
    Ok,
    Warn,
    Error,
}

pub enum PromptKind {
    Tags(String),
    Group(String),
    Note(String),
    Forward(String),
    Keygen(Option<String>),
}

pub struct Prompt {
    pub title: String,
    pub hint: String,
    pub input: TextArea,
    pub kind: PromptKind,
    pub completions: Vec<String>,
}

pub enum ConfirmAction {
    Delete(usize, String),
    Quit,
}

pub struct Confirm {
    pub message: String,
    pub action: ConfirmAction,
}

pub struct KeyPicker {
    pub keys: Vec<Key>,
    pub sel: usize,
}

pub struct Transfer {
    pub host: String,
    pub upload: bool,
    pub local: TextArea,
    pub remote: TextArea,
    pub recursive: bool,
    /// 0 direction, 1 local, 2 remote, 3 recursive
    pub field: usize,
}

pub struct KeysView {
    pub host: Option<String>,
    pub keys: Vec<Key>,
    pub sel: usize,
}

pub struct ImportView {
    pub items: Vec<(Candidate, bool)>,
    pub sel: usize,
}

pub enum Mode {
    Normal,
    Search,
    Form(Box<HostForm>, Option<KeyPicker>),
    Prompt(Prompt),
    Confirm(Confirm),
    Help,
    Tunnels { sel: usize, log: bool },
    Transfer(Transfer),
    Keys(KeysView),
    Import(ImportView),
    Files(Box<Manager>),
    Queue(Box<QueueView>),
}

/// A command to run in the foreground with the TUI suspended.
pub struct External {
    pub argv: Vec<String>,
    pub title: String,
    /// Wait for Enter before returning (for short commands whose output
    /// the user wants to read).
    pub pause: bool,
    pub session: bool,
    /// Logs in to a host. If that fails, waits for Enter as `pause` does.
    pub login: Option<Login>,
}

/// A login in the terminal that the user asked for.
#[derive(Debug, PartialEq, Eq)]
pub enum Login {
    /// For the file manager on the screen.
    Manager(String),
    /// To try again what the queue could not copy, with the number of the login.
    Queue(String, u64),
}

pub struct App {
    pub settings: Settings,
    pub paths: Paths,
    pub meta: Meta,
    pub cfg: Config,
    pub config_path: PathBuf,
    /// Pass `-F` to ssh tools (a non-default config is in use).
    pub custom_config: bool,
    pub readonly: bool,
    pub theme: Theme,

    pub rows: Vec<Row>,
    pub sel: usize,
    pub list_offset: usize,
    pub list_area: Rect,
    pub search: TextArea,
    pub mode: Mode,

    pub effective: HashMap<String, Result<Effective, String>>,
    pub ping: HashMap<String, Ping>,
    pool: Pool,
    rx: Receiver<BgMsg>,
    pub tunnels: Tunnels,
    pub sessions: Sessions,
    /// Goes on whatever is on the screen.
    pub queue: Queue,
    /// The hosts that may have a connection, or a login in progress.
    connected: BTreeSet<String>,
    queue_logins: QueueLogins,
    /// Something was being copied, or asked about, the last time we looked.
    copying: bool,
    files_tx: Sender<FilesMsg>,
    files_rx: Receiver<FilesMsg>,
    /// The id of the last file manager.
    last_manager: u64,
    /// The folders each host's file manager was left in, local and remote.
    last_dirs: HashMap<String, (FsPath, FsPath)>,

    pub status: Option<(String, Level, Instant)>,
    pub pending: Option<External>,
    pub quit: bool,
    last_click: Option<(Instant, usize)>,
}

impl App {
    pub fn new(
        settings: Settings,
        paths: Paths,
        config_path: PathBuf,
        custom_config: bool,
    ) -> anyhow::Result<App> {
        let meta = Meta::load(&paths.meta).unwrap_or_else(|e| {
            eprintln!("warning: {}: {e}", paths.meta.display());
            Meta::default()
        });
        let cfg = Config::load(&config_path)?;
        let (tx, rx) = channel();
        let pool = Pool::new(
            ProbeCtx {
                ssh_bin: settings.ssh_bin.clone(),
                config: custom_config.then(|| config_path.clone()),
                timeout: Duration::from_millis(settings.ping_timeout_ms),
            },
            tx,
        );
        let (files_tx, files_rx) = channel();
        let sessions = Sessions::new(
            settings.ssh_bin.clone(),
            custom_config.then(|| config_path.clone()),
        );
        let theme = Theme::by_name(&settings.theme, &settings.colors);
        let mut app = App {
            readonly: settings.readonly,
            settings,
            paths,
            meta,
            cfg,
            config_path,
            custom_config,
            theme,
            rows: Vec::new(),
            sel: 0,
            list_offset: 0,
            list_area: Rect::default(),
            search: TextArea::new(""),
            mode: Mode::Normal,
            effective: HashMap::new(),
            ping: HashMap::new(),
            pool,
            rx,
            tunnels: Tunnels::default(),
            queue: Queue::new(Box::new(SshConnector(sessions.clone()))),
            sessions,
            connected: BTreeSet::new(),
            queue_logins: QueueLogins::default(),
            copying: false,
            files_tx,
            files_rx,
            last_manager: 0,
            last_dirs: HashMap::new(),
            status: None,
            pending: None,
            quit: false,
            last_click: None,
        };
        app.rebuild_rows(None);
        if let Some(w) = app.cfg.warnings.first() {
            app.set_status(w.clone(), Level::Warn);
        }
        let ping = app.settings.ping_on_start;
        app.probe_all(ping);
        Ok(app)
    }

    // ---------------------------------------------------------------- data

    pub fn set_status(&mut self, msg: impl Into<String>, level: Level) {
        self.status = Some((msg.into(), level, Instant::now()));
    }

    fn probe_all(&mut self, ping: bool) {
        let names: Vec<_> = self
            .cfg
            .hosts
            .iter()
            .filter(|h| !h.is_pattern() && h.shadowed_by.is_none())
            .map(|h| (h.name(), own_keys(h)))
            .collect();
        for (name, own_keys) in names {
            if ping {
                self.ping.insert(name.clone(), Ping::Checking);
            }
            self.pool.submit(Job {
                name,
                own_keys,
                ping,
                deep: false,
            });
        }
    }

    fn probe_one(&mut self, name: &str, deep: bool) {
        let Some(i) = self.cfg.find(name) else { return };
        let own = own_keys(&self.cfg.hosts[i]);
        self.ping.insert(name.to_string(), Ping::Checking);
        self.pool.submit(Job {
            name: name.to_string(),
            own_keys: own,
            ping: true,
            deep,
        });
    }

    pub fn reload(&mut self) {
        match Config::load(&self.config_path) {
            Ok(cfg) => {
                self.cfg = cfg;
                let keep = self.selected_key();
                self.rebuild_rows(keep);
            }
            Err(e) => self.set_status(tr!(st_reload_failed, e), Level::Error),
        }
    }

    /// Drain background results and reap tunnels; called every tick.
    pub fn tick(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                BgMsg::Effective(name, eff) => {
                    self.effective.insert(name, eff);
                }
                BgMsg::Ping(name, p) => {
                    self.ping.insert(name, p);
                }
            }
        }
        while let Ok(msg) = self.files_rx.try_recv() {
            self.on_files(msg);
        }
        self.watch_queue();
        for (host, reason) in self.tunnels.poll() {
            let reason = if reason.is_empty() {
                tr!(st_exited).to_string()
            } else {
                reason
            };
            self.set_status(tr!(st_tunnel_stopped, host, reason), Level::Warn);
        }
        if let Some((_, _, t)) = &self.status
            && t.elapsed() > Duration::from_secs(6)
        {
            self.status = None;
        }
    }

    fn save_meta(&mut self) {
        if let Err(e) = self.meta.save() {
            self.set_status(tr!(st_meta_save, e), Level::Error);
        }
    }

    pub fn ssh_base(&self, bin: &str) -> Vec<String> {
        let mut v = vec![bin.to_string()];
        if self.custom_config {
            v.push("-F".into());
            v.push(self.config_path.display().to_string());
        }
        v
    }

    pub fn ssh_command_line(&self, name: &str) -> String {
        let mut v: Vec<String> = self
            .ssh_base(&self.settings.ssh_bin)
            .iter()
            .map(|s| shell_quote(s))
            .collect();
        // Show the config as ~/... when that stays a plain shell word.
        if self.custom_config {
            let short = util::tilde(&self.config_path);
            if shell_quote(&short) == short
                && let Some(last) = v.last_mut()
            {
                *last = short;
            }
        }
        v.push(shell_quote(name));
        v.join(" ")
    }

    // ---------------------------------------------------------------- rows

    pub fn query(&self) -> String {
        self.search.value()
    }

    pub fn selected_host(&self) -> Option<usize> {
        match self.rows.get(self.sel) {
            Some(Row::Host { idx, .. }) => Some(*idx),
            _ => None,
        }
    }

    fn selected_key(&self) -> Option<String> {
        match self.rows.get(self.sel)? {
            Row::Host { idx, .. } => Some(format!("h:{}", self.cfg.hosts.get(*idx)?.name())),
            Row::Header { key, .. } => Some(key.clone()),
        }
    }

    fn row_key(&self, r: &Row) -> String {
        match r {
            Row::Host { idx, .. } => format!("h:{}", self.cfg.hosts[*idx].name()),
            Row::Header { key, .. } => key.clone(),
        }
    }

    fn is_collapsed(&self, key: &str) -> bool {
        let set = &self.meta.ui.collapsed;
        if key == "patterns" {
            !set.contains("patterns:open")
        } else {
            set.contains(key)
        }
    }

    fn toggle_collapsed(&mut self, key: &str) {
        let set = &mut self.meta.ui.collapsed;
        let k = if key == "patterns" {
            "patterns:open"
        } else {
            key
        };
        if !set.remove(k) {
            set.insert(k.to_string());
        }
        self.save_meta();
        self.rebuild_rows(Some(key.to_string()));
    }

    fn sort_hosts(&self, v: &mut [usize]) {
        let ui = &self.meta.ui;
        let name = |i: &usize| self.cfg.hosts[*i].name().to_lowercase();
        match ui.sort {
            SortBy::Name => v.sort_by_key(name),
            SortBy::Recent => v.sort_by(|a, b| {
                let (ma, mb) = (
                    self.meta.get(&self.cfg.hosts[*a].name()),
                    self.meta.get(&self.cfg.hosts[*b].name()),
                );
                mb.last_connected
                    .cmp(&ma.last_connected)
                    .then_with(|| name(a).cmp(&name(b)))
            }),
            SortBy::Frequent => v.sort_by(|a, b| {
                let (ma, mb) = (
                    self.meta.get(&self.cfg.hosts[*a].name()),
                    self.meta.get(&self.cfg.hosts[*b].name()),
                );
                mb.connect_count
                    .cmp(&ma.connect_count)
                    .then_with(|| name(a).cmp(&name(b)))
            }),
        }
        if ui.reverse {
            v.reverse();
        }
    }

    fn haystack(&self, h: &HostEntry) -> String {
        let name = h.name();
        let m = self.meta.get(&name);
        let hostname = h.get("hostname").map(str::to_string).or_else(|| {
            self.effective
                .get(&name)
                .and_then(|e| e.as_ref().ok())
                .and_then(|e| e.get("hostname").map(str::to_string))
        });
        [
            name,
            h.aliases().join(" "),
            hostname.unwrap_or_default(),
            h.get("user").unwrap_or_default().to_string(),
            m.group,
            m.tags.join(" "),
            m.note,
        ]
        .join(" ")
    }

    pub fn rebuild_rows(&mut self, keep: Option<String>) {
        let mut rows = Vec::new();
        let hosts: Vec<usize> = (0..self.cfg.hosts.len())
            .filter(|&i| !self.cfg.hosts[i].is_pattern())
            .collect();
        let q = self.query();
        if !q.trim().is_empty() {
            let pattern = Pattern::parse(&q, CaseMatching::Ignore, Normalization::Smart);
            let mut matcher = Matcher::new(nucleo_matcher::Config::DEFAULT);
            let mut buf = Vec::new();
            let mut scored: Vec<(u32, usize)> = hosts
                .iter()
                .filter_map(|&i| {
                    let hay = self.haystack(&self.cfg.hosts[i]);
                    pattern
                        .score(Utf32Str::new(&hay, &mut buf), &mut matcher)
                        .map(|s| (s, i))
                })
                .collect();
            scored.sort_by(|a, b| {
                b.0.cmp(&a.0)
                    .then_with(|| self.cfg.hosts[a.1].name().cmp(&self.cfg.hosts[b.1].name()))
            });
            rows.extend(
                scored
                    .into_iter()
                    .map(|(_, idx)| Row::Host { idx, depth: 0 }),
            );
        } else {
            let mut pinned = Vec::new();
            let mut grouped: std::collections::BTreeMap<Vec<String>, Vec<usize>> =
                Default::default();
            let mut loose = Vec::new();
            for &i in &hosts {
                let m = self.meta.get(&self.cfg.hosts[i].name());
                if m.pinned {
                    pinned.push(i);
                } else if !m.group.is_empty() {
                    grouped
                        .entry(m.group.split('/').map(str::to_string).collect())
                        .or_default()
                        .push(i);
                } else {
                    loose.push(i);
                }
            }
            if !pinned.is_empty() {
                self.sort_hosts(&mut pinned);
                let collapsed = self.is_collapsed("pinned");
                rows.push(Row::Header {
                    label: tr!(sec_pinned).into(),
                    key: "pinned".into(),
                    count: pinned.len(),
                    depth: 0,
                    collapsed,
                });
                if !collapsed {
                    rows.extend(pinned.iter().map(|&idx| Row::Host { idx, depth: 1 }));
                }
            }
            // All group paths including ancestors, in component order.
            let mut paths: std::collections::BTreeSet<Vec<String>> = Default::default();
            for p in grouped.keys() {
                for n in 1..=p.len() {
                    paths.insert(p[..n].to_vec());
                }
            }
            for path in &paths {
                let hidden = (1..path.len())
                    .any(|n| self.is_collapsed(&format!("group:{}", path[..n].join("/"))));
                if hidden {
                    continue;
                }
                let key = format!("group:{}", path.join("/"));
                let count: usize = grouped
                    .iter()
                    .filter(|(k, _)| k.starts_with(path))
                    .map(|(_, v)| v.len())
                    .sum();
                let collapsed = self.is_collapsed(&key);
                rows.push(Row::Header {
                    label: path.last().cloned().unwrap_or_default(),
                    key,
                    count,
                    depth: path.len() - 1,
                    collapsed,
                });
                if !collapsed && let Some(v) = grouped.get(path) {
                    let mut v = v.clone();
                    self.sort_hosts(&mut v);
                    rows.extend(v.into_iter().map(|idx| Row::Host {
                        idx,
                        depth: path.len(),
                    }));
                }
            }
            self.sort_hosts(&mut loose);
            let structured = !rows.is_empty();
            if structured && !loose.is_empty() {
                let collapsed = self.is_collapsed("hosts");
                rows.push(Row::Header {
                    label: tr!(sec_ungrouped).into(),
                    key: "hosts".into(),
                    count: loose.len(),
                    depth: 0,
                    collapsed,
                });
                if !collapsed {
                    rows.extend(loose.iter().map(|&idx| Row::Host { idx, depth: 1 }));
                }
            } else {
                rows.extend(loose.iter().map(|&idx| Row::Host { idx, depth: 0 }));
            }
            let patterns: Vec<usize> = (0..self.cfg.hosts.len())
                .filter(|&i| self.cfg.hosts[i].is_pattern())
                .collect();
            if !patterns.is_empty() {
                let collapsed = self.is_collapsed("patterns");
                rows.push(Row::Header {
                    label: tr!(sec_patterns).into(),
                    key: "patterns".into(),
                    count: patterns.len(),
                    depth: 0,
                    collapsed,
                });
                if !collapsed {
                    rows.extend(patterns.into_iter().map(|idx| Row::Host { idx, depth: 1 }));
                }
            }
        }
        self.rows = rows;
        let found = keep.and_then(|k| self.rows.iter().position(|r| self.row_key(r) == k));
        self.sel = match found {
            Some(i) => i,
            None if !self.query().is_empty() => 0,
            None => self.sel.min(self.rows.len().saturating_sub(1)),
        };
    }

    fn move_sel(&mut self, delta: isize) {
        if self.rows.is_empty() {
            return;
        }
        let n = self.rows.len() as isize;
        self.sel = (self.sel as isize + delta).clamp(0, n - 1) as usize;
    }

    // ---------------------------------------------------------------- input

    pub fn on_event(&mut self, ev: Event) {
        match ev {
            Event::Key(k) if k.kind != KeyEventKind::Release => self.on_key(k),
            Event::Mouse(m) => {
                if let Mode::Files(files) = &mut self.mode {
                    return files.on_mouse(m);
                }
                if !matches!(self.mode, Mode::Normal | Mode::Search) {
                    return;
                }
                match m.kind {
                    MouseEventKind::ScrollDown => self.move_sel(1),
                    MouseEventKind::ScrollUp => self.move_sel(-1),
                    MouseEventKind::Down(MouseButton::Left) => {
                        let a = self.list_area;
                        if m.column >= a.x
                            && m.column < a.x + a.width
                            && m.row >= a.y
                            && m.row < a.y + a.height
                        {
                            let i = self.list_offset + (m.row - a.y) as usize;
                            if i < self.rows.len() {
                                let double = self.last_click.is_some_and(|(t, r)| {
                                    r == i && t.elapsed() < Duration::from_millis(400)
                                });
                                self.sel = i;
                                self.last_click = Some((Instant::now(), i));
                                if double {
                                    self.activate();
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn on_key(&mut self, key: KeyEvent) {
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            if matches!(self.mode, Mode::Normal | Mode::Search) {
                self.request_quit();
                return;
            }
            match std::mem::replace(&mut self.mode, Mode::Normal) {
                Mode::Files(m) => self.close_files(&m),
                Mode::Queue(v) => self.mode = after_queue(*v),
                _ => {}
            }
            return;
        }
        let mode = std::mem::replace(&mut self.mode, Mode::Normal);
        self.mode = match mode {
            Mode::Normal => {
                self.on_normal(key);
                return;
            }
            Mode::Search => self.on_search(key),
            Mode::Form(form, picker) => self.on_form(form, picker, key),
            Mode::Prompt(p) => self.on_prompt(p, key),
            Mode::Confirm(c) => self.on_confirm(c, key),
            Mode::Help => match key.code {
                KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('?') | KeyCode::Enter => {
                    Mode::Normal
                }
                _ => Mode::Help,
            },
            Mode::Tunnels { sel, log } => self.on_tunnels(sel, log, key),
            Mode::Transfer(t) => self.on_transfer(t, key),
            Mode::Keys(k) => self.on_keys(k, key),
            Mode::Import(v) => self.on_import(v, key),
            Mode::Files(mut m) => match m.on_key(key) {
                Action::Stay => Mode::Files(m),
                Action::Reconnect => {
                    self.log_in(&mut m);
                    Mode::Files(m)
                }
                Action::Copy { dir, sources, dest } => {
                    self.queue.add(&m.host, dir, sources, dest);
                    self.connected.insert(m.host.clone());
                    self.copying = true;
                    Mode::Files(m)
                }
                Action::OpenQueue => self.queue_window(Some(m)),
                Action::Close => {
                    self.close_files(&m);
                    Mode::Normal
                }
            },
            Mode::Queue(mut v) => match v.on_key(key, &self.queue) {
                QueueAction::Stay => Mode::Queue(v),
                QueueAction::Retry(item) => {
                    self.retry(&mut v, &item);
                    Mode::Queue(v)
                }
                QueueAction::Close => after_queue(*v),
            },
        };
    }

    fn request_quit(&mut self) {
        let copies = self.queue.unfinished(None);
        // The others are not affected.
        let tunnels = match self.settings.kill_tunnels_on_exit {
            true => self.tunnels.running(),
            false => 0,
        };
        let message = match (copies, tunnels) {
            (0, 0) => {
                self.quit = true;
                return;
            }
            (0, _) => tr!(confirm_quit, tunnels),
            (_, 0) => tr!(confirm_quit_copies, copies),
            _ => tr!(confirm_quit_both, copies, tunnels),
        };
        self.mode = Mode::Confirm(Confirm {
            message,
            action: ConfirmAction::Quit,
        });
    }

    fn guard_write(&mut self) -> bool {
        if self.readonly {
            self.set_status(tr!(st_readonly), Level::Warn);
            return false;
        }
        true
    }

    /// Selected connectable host name, or a status message.
    fn need_host(&mut self) -> Option<String> {
        match self.selected_host() {
            Some(i) if !self.cfg.hosts[i].is_pattern() => Some(self.cfg.hosts[i].name()),
            Some(_) => {
                self.set_status(tr!(st_pattern), Level::Warn);
                None
            }
            None => {
                self.set_status(tr!(st_select_host), Level::Info);
                None
            }
        }
    }

    fn activate(&mut self) {
        match self.rows.get(self.sel).cloned() {
            Some(Row::Header { key, .. }) => self.toggle_collapsed(&key),
            Some(Row::Host { .. }) => self.connect(),
            None => {}
        }
    }

    fn connect(&mut self) {
        let Some(name) = self.need_host() else { return };
        let mut argv = self.ssh_base(&self.settings.ssh_bin);
        argv.push(name.clone());
        self.meta.touch(&name);
        self.save_meta();
        self.pending = Some(External {
            argv,
            title: name,
            pause: false,
            session: true,
            login: None,
        });
    }

    fn on_normal(&mut self, key: KeyEvent) {
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        match key.code {
            KeyCode::Char('q') => self.request_quit(),
            KeyCode::Down | KeyCode::Char('j') => self.move_sel(1),
            KeyCode::Up | KeyCode::Char('k') => self.move_sel(-1),
            KeyCode::PageDown => self.move_sel(self.list_area.height.max(2) as isize - 1),
            KeyCode::PageUp => self.move_sel(-(self.list_area.height.max(2) as isize - 1)),
            KeyCode::Home => self.sel = 0,
            KeyCode::End => self.sel = self.rows.len().saturating_sub(1),
            KeyCode::Enter => self.activate(),
            KeyCode::Char(' ') => {
                if let Some(Row::Header { key, .. }) = self.rows.get(self.sel).cloned() {
                    self.toggle_collapsed(&key);
                }
            }
            KeyCode::Left | KeyCode::Char('h') => match self.rows.get(self.sel).cloned() {
                Some(Row::Header {
                    key,
                    collapsed: false,
                    ..
                }) => self.toggle_collapsed(&key),
                Some(Row::Host { depth, .. }) if depth > 0 => {
                    // Jump to the enclosing header.
                    if let Some(i) = (0..self.sel).rev().find(
                        |&i| matches!(self.rows[i], Row::Header { depth: d, .. } if d < depth),
                    ) {
                        self.sel = i;
                    }
                }
                _ => {}
            },
            KeyCode::Right | KeyCode::Char('l') => {
                if let Some(Row::Header {
                    key,
                    collapsed: true,
                    ..
                }) = self.rows.get(self.sel).cloned()
                {
                    self.toggle_collapsed(&key);
                }
            }
            KeyCode::Char('/') => {
                self.mode = Mode::Search;
            }
            KeyCode::Esc => {
                if !self.query().is_empty() {
                    self.search.set("");
                    let keep = self.selected_key();
                    self.rebuild_rows(keep);
                }
            }
            KeyCode::Char('?') => self.mode = Mode::Help,
            KeyCode::Char('a') => self.open_form(None, None),
            KeyCode::Char('e') => {
                if let Some(i) = self.selected_host() {
                    self.open_form(Some(i), None);
                }
            }
            KeyCode::Char('C') => {
                if let Some(i) = self.selected_host() {
                    let name = format!("{}-copy", self.cfg.hosts[i].name());
                    self.open_form(Some(i), Some(name));
                }
            }
            KeyCode::Char('d') | KeyCode::Delete => {
                if let Some(i) = self.selected_host()
                    && self.guard_write()
                {
                    let h = &self.cfg.hosts[i];
                    self.mode = Mode::Confirm(Confirm {
                        message: tr!(
                            confirm_delete,
                            h.name(),
                            util::tilde(&self.cfg.files[h.file].path)
                        ),
                        action: ConfirmAction::Delete(i, h.name()),
                    });
                }
            }
            KeyCode::Char('p') => {
                if let Some(name) = self.need_host() {
                    let e = self.meta.entry(&name);
                    e.pinned = !e.pinned;
                    let pinned = e.pinned;
                    self.save_meta();
                    self.rebuild_rows(Some(format!("h:{name}")));
                    self.set_status(
                        if pinned {
                            tr!(st_pinned, name)
                        } else {
                            tr!(st_unpinned, name)
                        },
                        Level::Info,
                    );
                }
            }
            KeyCode::Char('t') => self.open_meta_prompt(0),
            KeyCode::Char('m') => self.open_meta_prompt(1),
            KeyCode::Char('n') => self.open_meta_prompt(2),
            KeyCode::Char('s') if !shift => {
                self.meta.ui.sort = self.meta.ui.sort.next();
                self.save_meta();
                let keep = self.selected_key();
                self.rebuild_rows(keep);
            }
            KeyCode::Char('S') => {
                self.meta.ui.reverse = !self.meta.ui.reverse;
                self.save_meta();
                let keep = self.selected_key();
                self.rebuild_rows(keep);
            }
            KeyCode::Char('g') => {
                if let Some(name) = self.need_host() {
                    self.probe_one(&name, true);
                }
            }
            KeyCode::Char('r') => {
                self.reload();
                self.effective.clear();
                self.probe_all(true);
                self.set_status(tr!(st_reloaded), Level::Info);
            }
            KeyCode::Char('c') => {
                if let Some(name) = self.need_host() {
                    let cmd = self.ssh_command_line(&name);
                    let via = util::copy_to_clipboard(&cmd);
                    self.set_status(tr!(st_copied, cmd, via), Level::Ok);
                }
            }
            KeyCode::Char('f') => {
                if let Some(name) = self.need_host() {
                    let i = self.selected_host().unwrap_or_default();
                    let h = &self.cfg.hosts[i];
                    let configured: Vec<String> =
                        ["LocalForward", "RemoteForward", "DynamicForward"]
                            .iter()
                            .flat_map(|k| {
                                h.get_all(k)
                                    .into_iter()
                                    .map(move |v| format!("{} {v}", &k[..1]))
                            })
                            .collect();
                    let hint = if configured.is_empty() {
                        tr!(fwd_hint_example).to_string()
                    } else {
                        tr!(fwd_hint_configured, configured.join(", "))
                    };
                    self.mode = Mode::Prompt(Prompt {
                        title: tr!(fwd_title, name),
                        hint,
                        input: TextArea::new(""),
                        kind: PromptKind::Forward(name),
                        completions: Vec::new(),
                    });
                }
            }
            KeyCode::Char('F') => self.mode = Mode::Tunnels { sel: 0, log: false },
            KeyCode::Char('x') => {
                if let Some(name) = self.need_host() {
                    self.open_files(name);
                }
            }
            KeyCode::Char('Q') => self.mode = self.queue_window(None),
            KeyCode::Char('X') => {
                if let Some(name) = self.need_host() {
                    self.mode = Mode::Transfer(Transfer {
                        host: name,
                        upload: true,
                        local: TextArea::new(""),
                        remote: TextArea::new(""),
                        recursive: false,
                        field: 1,
                    });
                }
            }
            KeyCode::Char('K') => {
                let host = self
                    .selected_host()
                    .filter(|&i| !self.cfg.hosts[i].is_pattern())
                    .map(|i| self.cfg.hosts[i].name());
                self.mode = Mode::Keys(KeysView {
                    host,
                    keys: keys::list(),
                    sel: 0,
                });
            }
            KeyCode::Char('i') => {
                if !self.guard_write() {
                    return;
                }
                let items: Vec<(Candidate, bool)> = known_hosts::load()
                    .into_iter()
                    .filter(|c| !self.already_configured(c))
                    .map(|c| (c, false))
                    .collect();
                if items.is_empty() {
                    self.set_status(tr!(st_nothing_import), Level::Info);
                } else {
                    self.mode = Mode::Import(ImportView { items, sel: 0 });
                }
            }
            KeyCode::Char('T') => {
                let i = theme::NAMES
                    .iter()
                    .position(|n| *n == self.theme.name)
                    .unwrap_or(0);
                let next = theme::NAMES[(i + 1) % theme::NAMES.len()];
                self.theme = Theme::by_name(next, &self.settings.colors);
                self.settings.theme = next.to_string();
                if let Err(e) = self.settings.save(&self.paths.settings) {
                    self.set_status(tr!(st_settings_save, e), Level::Error);
                } else {
                    self.set_status(tr!(st_theme, next), Level::Info);
                }
            }
            _ => {}
        }
    }

    fn already_configured(&self, c: &Candidate) -> bool {
        self.cfg.hosts.iter().any(|h| {
            let port_ok = c.port.map(|p| p.to_string()) == h.get("port").map(str::to_string);
            (h.patterns.contains(&c.host) && c.port.is_none())
                || (h.get("hostname") == Some(c.host.as_str()) && port_ok)
        })
    }

    fn on_search(&mut self, key: KeyEvent) -> Mode {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => {
                self.search.set("");
                let keep = self.selected_key();
                self.rebuild_rows(keep);
                return Mode::Normal;
            }
            KeyCode::Tab => return Mode::Normal,
            KeyCode::Enter => {
                self.connect();
                return Mode::Normal;
            }
            KeyCode::Down => self.move_sel(1),
            KeyCode::Up => self.move_sel(-1),
            KeyCode::Char('n') | KeyCode::Char('j') if ctrl => self.move_sel(1),
            KeyCode::Char('p') | KeyCode::Char('k') if ctrl => self.move_sel(-1),
            _ => {
                if self.search.handle(key) {
                    self.rebuild_rows(None);
                    self.sel = 0;
                }
            }
        }
        Mode::Search
    }

    // ---------------------------------------------------------------- form

    fn open_form(&mut self, idx: Option<usize>, clone_name: Option<String>) {
        if !self.guard_write() {
            return;
        }
        if let Some(i) = idx
            && self.cfg.hosts[i].kind == crate::sshconfig::parse::BlockKind::Match
        {
            self.set_status(tr!(st_match_ro), Level::Warn);
            return;
        }
        let meta = idx
            .map(|i| self.meta.get(&self.cfg.hosts[i].name()))
            .unwrap_or_default();
        let cloning = clone_name.is_some();
        let mut form = HostForm::new(idx.map(|i| (&self.cfg.hosts[i], i)), &meta, clone_name);
        if cloning {
            form.editing = None;
            form.original_name = None;
        }
        form.allow_wildcards = idx.is_some_and(|i| self.cfg.hosts[i].is_pattern()) && !cloning;
        self.mode = Mode::Form(Box::new(form), None);
    }

    fn on_form(
        &mut self,
        mut form: Box<HostForm>,
        picker: Option<KeyPicker>,
        key: KeyEvent,
    ) -> Mode {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        if let Some(mut p) = picker {
            match key.code {
                KeyCode::Esc => return Mode::Form(form, None),
                KeyCode::Down | KeyCode::Char('j') => {
                    p.sel = (p.sel + 1).min(p.keys.len().saturating_sub(1))
                }
                KeyCode::Up | KeyCode::Char('k') => p.sel = p.sel.saturating_sub(1),
                KeyCode::Enter => {
                    if let Some(k) = p.keys.get(p.sel) {
                        let path = k.display_path();
                        let field = form.current();
                        let mut vals = field.input.values();
                        if !vals.contains(&path) {
                            vals.push(path);
                        }
                        field.input.set(&vals.join("\n"));
                    }
                    return Mode::Form(form, None);
                }
                _ => {}
            }
            return Mode::Form(form, Some(p));
        }
        form.error = None;
        match key.code {
            KeyCode::Esc => return Mode::Normal,
            KeyCode::Char('s') if ctrl => match self.save_form(&form) {
                Ok(()) => return Mode::Normal,
                Err(e) => form.error = Some(e),
            },
            KeyCode::Char('o') if ctrl => {
                if matches!(
                    form.current().key,
                    FKey::Opt("IdentityFile") | FKey::Opt("CertificateFile")
                ) {
                    let keys = keys::list();
                    if keys.is_empty() {
                        form.error = Some(tr!(err_no_keys).into());
                    } else {
                        return Mode::Form(form, Some(KeyPicker { keys, sel: 0 }));
                    }
                }
            }
            KeyCode::Right if ctrl || alt => form.set_tab((form.tab + 1) % form.tabs.len()),
            KeyCode::Left if ctrl || alt => {
                form.set_tab((form.tab + form.tabs.len() - 1) % form.tabs.len())
            }
            KeyCode::PageDown => form.set_tab((form.tab + 1) % form.tabs.len()),
            KeyCode::PageUp => form.set_tab((form.tab + form.tabs.len() - 1) % form.tabs.len()),
            KeyCode::Char(c @ '1'..='5') if alt => form.set_tab(c as usize - '1' as usize),
            KeyCode::Tab => form.next_field(),
            KeyCode::BackTab => form.prev_field(),
            _ => {
                let kind = form.current().kind;
                match (kind, key.code) {
                    (Kind::Choice(_), KeyCode::Right | KeyCode::Char(' ')) => {
                        form.cycle_choice(true)
                    }
                    (Kind::Choice(_), KeyCode::Left) => form.cycle_choice(false),
                    (Kind::Choice(_), KeyCode::Backspace | KeyCode::Delete) => {
                        form.current().input.set("")
                    }
                    (Kind::Choice(_), KeyCode::Down | KeyCode::Enter) => form.next_field(),
                    (Kind::Choice(_), KeyCode::Up) => form.prev_field(),
                    (Kind::Choice(_), _) => {}
                    (Kind::Text, KeyCode::Enter | KeyCode::Down) => form.next_field(),
                    (Kind::Text, KeyCode::Up) => form.prev_field(),
                    _ => {
                        if !form.current().input.handle(key) {
                            match key.code {
                                KeyCode::Down => form.next_field(),
                                KeyCode::Up => form.prev_field(),
                                _ => {}
                            }
                        }
                    }
                }
            }
        }
        Mode::Form(form, None)
    }

    fn save_form(&mut self, form: &HostForm) -> Result<(), String> {
        let r = form.result()?;
        let new_name = r
            .patterns
            .iter()
            .find(|p| !crate::sshconfig::is_wildcard(p))
            .cloned();
        if let Some(n) = &new_name
            && let Some(other) = self.cfg.find(n)
            && Some(other) != form.editing
        {
            return Err(tr!(err_host_exists, n));
        }
        let fi = match form.editing {
            Some(i) => self.cfg.update_host(i, &r.patterns, &r.options),
            None => self.cfg.add_host(&r.patterns, &r.options),
        };
        if let Err(e) = self.cfg.write_file(fi, &self.paths.backups) {
            self.reload();
            return Err(tr!(err_save_failed, e));
        }
        let name = new_name.unwrap_or_else(|| r.patterns.join(" "));
        if let Some(old) = &form.original_name {
            self.meta.rename(old, &name);
            if old != &name {
                self.effective.remove(old);
                self.ping.remove(old);
            }
        }
        let e = self.meta.entry(&name);
        e.group = r.group;
        e.tags = r.tags;
        e.note = r.note;
        self.save_meta();
        self.reload();
        self.rebuild_rows(Some(format!("h:{name}")));
        self.effective.remove(&name);
        self.probe_one(&name, false);
        let file = util::tilde(&self.cfg.files[fi].path);
        self.set_status(tr!(st_saved, name, file), Level::Ok);
        Ok(())
    }

    // ---------------------------------------------------------------- prompts

    fn open_meta_prompt(&mut self, which: u8) {
        let Some(name) = self.need_host() else { return };
        let m = self.meta.get(&name);
        let (title, value, kind, hint, completions) = match which {
            0 => (
                tr!(pr_tags_title, name),
                m.tags.join(", "),
                PromptKind::Tags(name),
                tr!(pr_tags_hint),
                Vec::new(),
            ),
            1 => (
                tr!(pr_group_title, name),
                m.group,
                PromptKind::Group(name),
                tr!(pr_group_hint),
                self.meta.groups(),
            ),
            _ => (
                tr!(pr_note_title, name),
                m.note,
                PromptKind::Note(name),
                tr!(pr_note_hint),
                Vec::new(),
            ),
        };
        self.mode = Mode::Prompt(Prompt {
            title,
            hint: hint.into(),
            input: TextArea::new(&value),
            kind,
            completions,
        });
    }

    fn on_prompt(&mut self, mut p: Prompt, key: KeyEvent) -> Mode {
        match key.code {
            KeyCode::Esc => return Mode::Normal,
            KeyCode::Tab => {
                let v = p.input.value();
                if !p.completions.is_empty() {
                    let matches: Vec<&String> =
                        p.completions.iter().filter(|c| c.starts_with(&v)).collect();
                    if let Some(first) = matches.first() {
                        let next = matches
                            .iter()
                            .position(|m| **m == v)
                            .map(|i| matches[(i + 1) % matches.len()])
                            .unwrap_or(first);
                        p.input.set(next);
                    }
                }
            }
            KeyCode::Enter => {
                let v = p.input.value().trim().to_string();
                return self.submit_prompt(p.kind, v);
            }
            _ => {
                p.input.handle(key);
            }
        }
        Mode::Prompt(p)
    }

    fn submit_prompt(&mut self, kind: PromptKind, v: String) -> Mode {
        match kind {
            PromptKind::Tags(name) => {
                self.meta.entry(&name).tags = v
                    .split(',')
                    .map(|t| t.trim().to_string())
                    .filter(|t| !t.is_empty())
                    .collect();
                self.save_meta();
                self.rebuild_rows(Some(format!("h:{name}")));
            }
            PromptKind::Group(name) => {
                self.meta.entry(&name).group = v
                    .split('/')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join("/");
                self.save_meta();
                self.rebuild_rows(Some(format!("h:{name}")));
            }
            PromptKind::Note(name) => {
                self.meta.entry(&name).note = v;
                self.save_meta();
            }
            PromptKind::Forward(name) => {
                let forwards = if v.is_empty() {
                    let i = self.cfg.find(&name);
                    let has = i.is_some_and(|i| {
                        let h = &self.cfg.hosts[i];
                        ["LocalForward", "RemoteForward", "DynamicForward"]
                            .iter()
                            .any(|k| h.get(k).is_some())
                    });
                    if !has {
                        self.set_status(tr!(st_no_forwards, name), Level::Warn);
                        return Mode::Normal;
                    }
                    Vec::new()
                } else {
                    match v
                        .split(',')
                        .map(tunnels::parse_spec)
                        .collect::<Result<Vec<_>, _>>()
                    {
                        Ok(f) => f,
                        Err(e) => {
                            self.set_status(e, Level::Error);
                            return Mode::Normal;
                        }
                    }
                };
                let cfg = self.custom_config.then(|| self.config_path.clone());
                match self
                    .tunnels
                    .start(&self.settings.ssh_bin, cfg.as_deref(), &name, &forwards)
                {
                    Ok(_) => self.set_status(tr!(st_tunnel_started, name), Level::Ok),
                    Err(e) => self.set_status(e, Level::Error),
                }
            }
            PromptKind::Keygen(host) => {
                if v.is_empty() {
                    return Mode::Normal;
                }
                let path = if v.contains('/') {
                    crate::sshconfig::expand_tilde(&v)
                } else {
                    keys::ssh_dir().join(&v)
                };
                if path.exists() {
                    self.set_status(tr!(st_exists, util::tilde(&path)), Level::Error);
                    return Mode::Normal;
                }
                let comment = format!(
                    "{}@{}",
                    std::env::var("USER").unwrap_or_else(|_| "user".into()),
                    host.as_deref().unwrap_or("sshelf")
                );
                self.pending = Some(External {
                    argv: vec![
                        "ssh-keygen".into(),
                        "-t".into(),
                        "ed25519".into(),
                        "-f".into(),
                        path.display().to_string(),
                        "-C".into(),
                        comment,
                    ],
                    title: "ssh-keygen".into(),
                    pause: true,
                    session: false,
                    login: None,
                });
            }
        }
        Mode::Normal
    }

    fn on_confirm(&mut self, c: Confirm, key: KeyEvent) -> Mode {
        match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') => match c.action {
                ConfirmAction::Delete(i, name) => {
                    if self.cfg.hosts.get(i).map(|h| h.name()) == Some(name.clone()) {
                        let fi = self.cfg.delete_host(i);
                        match self.cfg.write_file(fi, &self.paths.backups) {
                            Ok(()) => {
                                self.meta.hosts.remove(&name);
                                self.save_meta();
                                self.set_status(tr!(st_deleted, name), Level::Ok);
                            }
                            Err(e) => self.set_status(tr!(st_delete_failed, e), Level::Error),
                        }
                        self.reload();
                    }
                    Mode::Normal
                }
                ConfirmAction::Quit => {
                    self.quit = true;
                    Mode::Normal
                }
            },
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => Mode::Normal,
            _ => Mode::Confirm(c),
        }
    }

    // ---------------------------------------------------------------- files

    fn open_files(&mut self, host: String) {
        self.last_manager += 1;
        let nowhere = || (FsPath(Vec::new()), FsPath(Vec::new()));
        let dirs = self.last_dirs.get(&host).cloned().unwrap_or_else(nowhere);
        let mut m = Manager::new(self.last_manager, host, dirs, self.files_tx.clone());
        m.uncopied = self.queue.uncopied();
        m.open_local();
        self.log_in(&mut m);
        self.mode = Mode::Files(Box::new(m));
    }

    /// In the background, without questions.
    fn log_in(&mut self, m: &mut Manager) {
        self.connected.insert(m.host.clone());
        let ticket = self.sessions.ticket(&m.host);
        m.log_in(Box::new(move || ticket.ensure()));
    }

    fn close_files(&mut self, m: &Manager) {
        self.last_dirs.insert(m.host.clone(), m.dirs());
        self.close_unused(None);
    }

    /// `open` is the host of the file manager, if there is one.
    fn close_unused(&mut self, open: Option<&str>) {
        let unfinished = |h: &str| self.queue.unfinished(Some(h)) > 0;
        for host in hosts_to_close(open, &self.connected, unfinished) {
            self.sessions.close(&host);
            self.connected.remove(&host);
        }
    }

    // ---------------------------------------------------------------- queue

    fn queue_window(&mut self, back: Option<Box<Manager>>) -> Mode {
        // It may have been about the queue, and would hide the keys.
        self.status = None;
        Mode::Queue(Box::new(QueueView::new(back, &self.queue)))
    }

    /// Called every tick.
    fn watch_queue(&mut self) {
        for (host, dir, folder) in self.queue.take_finished_dirs() {
            if let Some(m) = manager(&mut self.mode) {
                m.copied_to(&host, dir, &folder);
            }
        }
        let open = manager(&mut self.mode).map(|m| m.host.clone());
        self.close_unused(open.as_deref());

        let copying = self.queue.unfinished(None) > 0;
        if self.copying && !copying && !matches!(self.mode, Mode::Queue(_)) {
            let failed = self.queue.failed();
            if failed > 0 {
                self.set_status(tr!(st_not_copied, failed), Level::Error);
            }
        }
        self.copying = copying;
    }

    fn retry(&mut self, v: &mut QueueView, item: &Item) {
        self.connected.insert(item.host.clone());
        self.copying = true;
        let log_in = || -> LogIn {
            let ticket = self.sessions.ticket(&item.host);
            Box::new(move || ticket.ensure())
        };
        let logins = &mut self.queue_logins;
        let number = logins.retry(&self.queue, item, log_in, &self.files_tx);
        v.logins.extend(number);
    }

    fn on_queue_login(&mut self, host: String, number: u64, result: Result<(), ConnectError>) {
        // Only for the window where the user asked for it, and not while they type
        // something that ssh would take for the password.
        let may_ask = match &self.mode {
            Mode::Queue(v) => v.logins.contains(&number) && v.is_plain() && self.pending.is_none(),
            _ => false,
        };
        let logins = &mut self.queue_logins;
        let next = logins.ended(&self.queue, &host, number, result, may_ask);
        if next == Next::Terminal {
            self.status = None;
            self.pending = Some(External {
                argv: self.sessions.login_argv(&host),
                title: host.clone(),
                pause: false,
                session: false,
                login: Some(Login::Queue(host, number)),
            });
        } else {
            self.tell(next);
        }
    }

    /// Why what waited for a login was not copied.
    fn tell(&mut self, next: Next) {
        let (text, level) = match next {
            Next::Nothing | Next::Terminal => return,
            Next::Tell(text) => (text, Level::Error),
            Next::TellNeeded(text) => (text, Level::Warn),
        };
        self.set_status(text, level);
        // This says more than the number of failures, see `watch_queue`.
        self.copying = false;
    }

    /// Cancels all copying before sshelf exits, and waits for that. Returns what the
    /// user has to know about files left behind.
    pub fn stop_copying(&mut self, limit: Duration) -> Vec<String> {
        let stopped = self.queue.shutdown(limit);
        let mut left = Vec::new();
        for item in self.queue.items() {
            let place = target_place(&item.host, item.dir);
            for temp in item.leftovers() {
                left.push(tr!(q_leftover, place, temp.display()));
            }
            if !stopped && item.state == State::Copying {
                let folder = item.to.parent().map(|p| p.display()).unwrap_or_default();
                left.push(tr!(st_not_stopped, place, folder));
            }
        }
        left
    }

    fn on_files(&mut self, msg: FilesMsg) {
        match msg {
            FilesMsg::Pane {
                manager,
                side,
                worker,
                reply,
            } => {
                if let Some(m) = self::manager(&mut self.mode)
                    && m.id == manager
                {
                    m.on_reply(side, worker, reply);
                }
            }
            FilesMsg::QueueLogin {
                host,
                number,
                result,
            } => self.on_queue_login(host, number, result),
            FilesMsg::Login {
                manager,
                host,
                result,
            } => {
                let on_screen = matches!(self.mode, Mode::Files(_));
                let Some(m) = open_manager(&mut self.mode, &host) else {
                    return;
                };
                if m.id != manager {
                    return;
                }
                match result {
                    Ok(()) => open_channel(&self.sessions, m),
                    Err(ConnectError::Failed(why)) => m.fail(&why),
                    // Behind the window of the queue, or another program is about to
                    // take the terminal: the user can ask again.
                    Err(ConnectError::NeedsTerminal) if !on_screen || self.pending.is_some() => {
                        m.fail(tr!(fm_login_again));
                    }
                    Err(ConnectError::NeedsTerminal) => {
                        self.pending = Some(External {
                            argv: self.sessions.login_argv(&host),
                            title: host.clone(),
                            pause: false,
                            session: false,
                            login: Some(Login::Manager(host)),
                        });
                    }
                }
            }
        }
    }

    // ---------------------------------------------------------------- panels

    fn on_tunnels(&mut self, mut sel: usize, mut log: bool, key: KeyEvent) -> Mode {
        let n = self.tunnels.list.len();
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('F') => {
                if log {
                    log = false;
                } else {
                    return Mode::Normal;
                }
            }
            KeyCode::Down | KeyCode::Char('j') => sel = (sel + 1).min(n.saturating_sub(1)),
            KeyCode::Up | KeyCode::Char('k') => sel = sel.saturating_sub(1),
            KeyCode::Enter | KeyCode::Char('l') => log = !log && n > 0,
            KeyCode::Char('x') | KeyCode::Char('d') | KeyCode::Delete => {
                self.tunnels.stop(sel);
                sel = sel.min(self.tunnels.list.len().saturating_sub(1));
            }
            _ => {}
        }
        Mode::Tunnels { sel, log }
    }

    pub fn transfer_argv(&self, t: &Transfer) -> Vec<String> {
        let mut argv = self.ssh_base("scp");
        if t.recursive {
            argv.push("-r".into());
        }
        let local = crate::sshconfig::expand_tilde(t.local.value().trim())
            .display()
            .to_string();
        let remote = format!("{}:{}", t.host, t.remote.value().trim());
        if t.upload {
            argv.push(local);
            argv.push(remote);
        } else {
            argv.push(remote);
            argv.push(local);
        }
        argv
    }

    fn on_transfer(&mut self, mut t: Transfer, key: KeyEvent) -> Mode {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => return Mode::Normal,
            KeyCode::Char('f') if ctrl => {
                let mut argv = self.ssh_base("sftp");
                argv.push(t.host.clone());
                self.pending = Some(External {
                    argv,
                    title: format!("sftp {}", t.host),
                    pause: false,
                    session: true,
                    login: None,
                });
                return Mode::Normal;
            }
            KeyCode::Char('y') if ctrl => {
                let cmd = self
                    .transfer_argv(&t)
                    .iter()
                    .map(|s| shell_quote(s))
                    .collect::<Vec<_>>()
                    .join(" ");
                let via = util::copy_to_clipboard(&cmd);
                self.set_status(tr!(st_copied, cmd, via), Level::Ok);
                return Mode::Normal;
            }
            KeyCode::Char('o') if ctrl => {
                let local = t.local.value();
                let local = if local.trim().is_empty() {
                    format!("~/mnt/{}", t.host)
                } else {
                    local
                };
                let remote = t.remote.value();
                let mut parts = vec!["sshfs".to_string()];
                if self.custom_config {
                    parts.push(format!(
                        "-F {}",
                        shell_quote(&self.config_path.display().to_string())
                    ));
                }
                parts.push(shell_quote(&format!("{}:{}", t.host, remote.trim())));
                parts.push(shell_quote(local.trim()));
                let cmd = parts.join(" ");
                let via = util::copy_to_clipboard(&cmd);
                self.set_status(tr!(st_copied, cmd, via), Level::Ok);
                return Mode::Normal;
            }
            KeyCode::Enter => {
                if t.local.value().trim().is_empty() || t.remote.value().trim().is_empty() {
                    if t.field < 2 {
                        t.field += 1;
                    }
                    return Mode::Transfer(t);
                }
                let argv = self.transfer_argv(&t);
                self.pending = Some(External {
                    argv,
                    title: format!("scp {}", t.host),
                    pause: true,
                    session: false,
                    login: None,
                });
                return Mode::Normal;
            }
            KeyCode::Down => t.field = (t.field + 1).min(3),
            KeyCode::Up | KeyCode::BackTab => t.field = t.field.saturating_sub(1),
            KeyCode::Tab => {
                if t.field == 1 {
                    if let Some(c) = util::complete_path(&t.local.value()) {
                        t.local.set(&c);
                    }
                } else {
                    t.field = (t.field + 1) % 4;
                }
            }
            _ => match t.field {
                0 => {
                    if matches!(
                        key.code,
                        KeyCode::Left | KeyCode::Right | KeyCode::Char(' ')
                    ) {
                        t.upload = !t.upload;
                    }
                }
                1 => {
                    t.local.handle(key);
                }
                2 => {
                    t.remote.handle(key);
                }
                _ => {
                    if matches!(
                        key.code,
                        KeyCode::Left | KeyCode::Right | KeyCode::Char(' ')
                    ) {
                        t.recursive = !t.recursive;
                    }
                }
            },
        }
        Mode::Transfer(t)
    }

    fn on_keys(&mut self, mut v: KeysView, key: KeyEvent) -> Mode {
        let selected = v.keys.get(v.sel).cloned();
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => return Mode::Normal,
            KeyCode::Down | KeyCode::Char('j') => {
                v.sel = (v.sel + 1).min(v.keys.len().saturating_sub(1))
            }
            KeyCode::Up | KeyCode::Char('k') => v.sel = v.sel.saturating_sub(1),
            KeyCode::Char('n') => {
                let default = match &v.host {
                    Some(h) => format!(
                        "id_ed25519_{}",
                        h.replace(|c: char| !c.is_ascii_alphanumeric() && c != '-', "_")
                    ),
                    None => "id_ed25519".into(),
                };
                return Mode::Prompt(Prompt {
                    title: tr!(kg_title).into(),
                    hint: tr!(kg_hint).into(),
                    input: TextArea::new(&default),
                    kind: PromptKind::Keygen(v.host.clone()),
                    completions: Vec::new(),
                });
            }
            KeyCode::Char('c') => {
                if let Some(k) = selected
                    && let Ok(text) = std::fs::read_to_string(k.pub_path())
                {
                    let via = util::copy_to_clipboard(text.trim());
                    self.set_status(tr!(st_copied_pub, k.display_path(), via), Level::Ok);
                }
            }
            KeyCode::Enter => {
                if let (Some(k), Some(host)) = (selected, v.host.clone()) {
                    let mut argv = vec![
                        "ssh-copy-id".to_string(),
                        "-i".into(),
                        k.pub_path().display().to_string(),
                    ];
                    if self.custom_config {
                        argv.push("-F".into());
                        argv.push(self.config_path.display().to_string());
                    }
                    argv.push(host.clone());
                    self.pending = Some(External {
                        argv,
                        title: format!("ssh-copy-id {host}"),
                        pause: true,
                        session: false,
                        login: None,
                    });
                    return Mode::Normal;
                }
            }
            KeyCode::Char('i') => {
                if let (Some(k), Some(host)) = (selected, v.host.clone()) {
                    if !self.guard_write() {
                        return Mode::Keys(v);
                    }
                    if let Some(i) = self.cfg.find(&host) {
                        let h = self.cfg.hosts[i].clone();
                        let path = k.display_path();
                        let mut opts = h.options.clone();
                        if !h.get_all("IdentityFile").contains(&path.as_str()) {
                            opts.push(("IdentityFile".into(), path.clone()));
                        }
                        if h.get("IdentitiesOnly").is_none() {
                            opts.push(("IdentitiesOnly".into(), "yes".into()));
                        }
                        let fi = self.cfg.update_host(i, &h.patterns, &opts);
                        match self.cfg.write_file(fi, &self.paths.backups) {
                            Ok(()) => self.set_status(tr!(st_now_uses, host, path), Level::Ok),
                            Err(e) => self.set_status(tr!(err_save_failed, e), Level::Error),
                        }
                        self.reload();
                        self.probe_one(&host, false);
                        return Mode::Normal;
                    }
                }
            }
            _ => {}
        }
        Mode::Keys(v)
    }

    fn on_import(&mut self, mut v: ImportView, key: KeyEvent) -> Mode {
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => return Mode::Normal,
            KeyCode::Down | KeyCode::Char('j') => {
                v.sel = (v.sel + 1).min(v.items.len().saturating_sub(1))
            }
            KeyCode::Up | KeyCode::Char('k') => v.sel = v.sel.saturating_sub(1),
            KeyCode::Char(' ') => {
                if let Some(it) = v.items.get_mut(v.sel) {
                    it.1 = !it.1;
                }
                v.sel = (v.sel + 1).min(v.items.len().saturating_sub(1));
            }
            KeyCode::Char('a') => {
                let all = v.items.iter().all(|i| i.1);
                v.items.iter_mut().for_each(|i| i.1 = !all);
            }
            KeyCode::Enter => {
                let chosen: Vec<Candidate> = v
                    .items
                    .iter()
                    .filter(|i| i.1)
                    .map(|i| i.0.clone())
                    .collect();
                if chosen.is_empty() {
                    self.set_status(tr!(st_select_space), Level::Warn);
                    return Mode::Import(v);
                }
                let mut added = 0;
                for c in &chosen {
                    let mut alias = c.alias();
                    if self.cfg.find(&alias).is_some() {
                        alias = format!("{alias}-imported");
                    }
                    let mut opts = vec![("HostName".to_string(), c.host.clone())];
                    if let Some(p) = c.port {
                        opts.push(("Port".into(), p.to_string()));
                    }
                    self.cfg.add_host(&[alias], &opts);
                    added += 1;
                }
                match self.cfg.write_file(0, &self.paths.backups) {
                    Ok(()) => self.set_status(
                        tr!(
                            st_imported,
                            crate::i18n::count(added, crate::i18n::Noun::Host)
                        ),
                        Level::Ok,
                    ),
                    Err(e) => self.set_status(tr!(st_import_failed, e), Level::Error),
                }
                self.reload();
                self.probe_all(true);
                return Mode::Normal;
            }
            _ => {}
        }
        Mode::Import(v)
    }

    /// Called after an external command returns.
    pub fn after_external(&mut self, ext: &External, ok: bool, code: Option<i32>) {
        if let Some(Login::Manager(host)) = &ext.login {
            // If it is not there any more, `tick` closes the connection.
            match open_manager(&mut self.mode, host) {
                // The user has answered the questions: no more of them.
                Some(m) if ok => open_channel(&self.sessions, m),
                Some(m) => m.fail(tr!(fm_login_failed)),
                None => {}
            }
        } else if let Some(Login::Queue(host, number)) = &ext.login {
            let logins = &mut self.queue_logins;
            let next = logins.terminal_ended(&self.queue, host, *number, ok);
            self.tell(next);
        } else if ext.session {
            if code == Some(255) {
                self.set_status(tr!(st_conn_failed, ext.title), Level::Error);
            } else if self.settings.exit_after_session {
                self.request_quit();
            }
        } else if !ok {
            self.set_status(tr!(st_cmd_failed, ext.title), Level::Error);
        }
    }
}

/// The file manager that is open, perhaps behind the window of the queue.
fn manager(mode: &mut Mode) -> Option<&mut Manager> {
    match mode {
        Mode::Files(m) => Some(m),
        Mode::Queue(v) => v.back.as_deref_mut(),
        _ => None,
    }
}

/// The same, if it is of this host.
fn open_manager<'a>(mode: &'a mut Mode, host: &str) -> Option<&'a mut Manager> {
    manager(mode).filter(|m| m.host == host)
}

/// Where the window of the queue was opened from.
fn after_queue(v: QueueView) -> Mode {
    match v.back {
        Some(m) => Mode::Files(m),
        None => Mode::Normal,
    }
}

/// The hosts whose connections nobody needs. A connection is needed by the file manager
/// of its host and by everything that is not copied yet, questions included.
fn hosts_to_close(
    open_manager: Option<&str>,
    connected: &BTreeSet<String>,
    unfinished: impl Fn(&str) -> bool,
) -> Vec<String> {
    let unused = |h: &&String| open_manager != Some(h.as_str()) && !unfinished(h);
    connected.iter().filter(unused).cloned().collect()
}

/// Over a connection that is there.
fn open_channel(sessions: &Sessions, m: &mut Manager) {
    let ticket = sessions.ticket(&m.host);
    m.open_remote(Box::new(move || match ticket.open() {
        Ok(channel) => Ok(Connection {
            fs: Box::new(channel.client),
            kill: Some(channel.kill),
        }),
        Err(e) => Err(FsError::Disconnected(match e {
            ConnectError::NeedsTerminal => tr!(fm_login_again).into(),
            ConnectError::Failed(why) => why,
        })),
    }));
}

fn own_keys(h: &HostEntry) -> Vec<String> {
    h.options
        .iter()
        .map(|(k, _)| k.to_ascii_lowercase())
        .collect()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::files::manager::{Dialog, Remote, Side};
    use std::sync::mpsc::RecvTimeoutError;

    /// An app with two hosts, and an ssh that is a shell script.
    struct Bench {
        _dir: tempfile::TempDir,
        app: App,
        ssh: PathBuf,
    }

    /// With an ssh that only says why it failed.
    fn bench(ssh_says: &str) -> Bench {
        bench_with(&saying(ssh_says))
    }

    fn bench_with(ssh_script: &str) -> Bench {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        std::fs::write(at("config"), "Host web-1\nHost web-2\n").unwrap();
        let ssh = at("ssh");
        script(&ssh, ssh_script);
        let settings = Settings {
            ssh_bin: ssh.display().to_string(),
            ping_on_start: false,
            ..Settings::default()
        };
        let paths = Paths {
            settings: at("config.toml"),
            meta: at("meta.json"),
            backups: at("backups"),
            locales: at("locales"),
        };
        let app = App::new(settings, paths, at("config"), true).unwrap();
        Bench {
            _dir: dir,
            app,
            ssh,
        }
    }

    /// Written by another process: if this one had it open, a child that another
    /// test starts at that moment would too, and it could not be run.
    fn script(ssh: &std::path::Path, body: &str) {
        let write = r#"printf %s "$2" > "$1.new" && chmod 755 "$1.new" && mv "$1.new" "$1""#;
        let written = std::process::Command::new("sh")
            .args(["-c", write, "sh"])
            .arg(ssh)
            .arg(format!("#!/bin/sh\n{body}\n"))
            .status();
        assert!(written.unwrap().success());
    }

    fn saying(text: &str) -> String {
        format!("echo '{text}' >&2; exit 255")
    }

    const REFUSED: &str = "me@web-1: Permission denied (publickey,password).";

    impl Bench {
        fn press(&mut self, code: KeyCode) {
            self.app.on_key(KeyEvent::new(code, KeyModifiers::NONE));
        }

        fn manager(&mut self) -> &mut Manager {
            match &mut self.app.mode {
                Mode::Files(m) => m,
                _ => panic!("no file manager"),
            }
        }

        fn wait(&mut self, what: &str, done: impl Fn(&App) -> bool) {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !done(&self.app) {
                assert!(Instant::now() < deadline, "never happened: {what}");
                std::thread::sleep(Duration::from_millis(5));
                self.app.tick();
            }
        }
    }

    impl Bench {
        /// Runs `act` and waits for all the threads it started for file managers.
        fn threads_end(&mut self, act: impl FnOnce(&mut Bench)) {
            let (tx, rx) = channel();
            self.app.files_tx = tx;
            act(self);
            // Now only those threads have it.
            self.app.files_tx = channel().0;
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                    Ok(_) => {}
                    Err(RecvTimeoutError::Disconnected) => return,
                    Err(RecvTimeoutError::Timeout) => panic!("a thread is still waiting for ssh"),
                }
            }
        }
    }

    #[test]
    fn closing_at_once_cancels_the_login() {
        let mut b = bench_with("exec sleep 60");
        b.threads_end(|b| {
            for _ in 0..20 {
                b.press(KeyCode::Char('x'));
                b.press(KeyCode::Esc);
            }
        });
    }

    #[test]
    fn closing_at_once_cancels_the_channel() {
        let mut b = bench_with("exec sleep 60");
        b.threads_end(|b| {
            for _ in 0..20 {
                b.press(KeyCode::Char('x'));
                let manager = b.manager().id;
                b.app.on_files(FilesMsg::Login {
                    manager,
                    host: "web-1".into(),
                    result: Ok(()),
                });
                b.press(KeyCode::Esc);
            }
        });
    }

    fn link(app: &App) -> Option<&Remote> {
        match &app.mode {
            Mode::Files(m) => Some(&m.link),
            _ => None,
        }
    }

    #[test]
    fn terminal_login_once_per_key() {
        let mut b = bench(REFUSED);
        b.press(KeyCode::Char('x'));
        for _ in 0..2 {
            assert_eq!(link(&b.app), Some(&Remote::Connecting));
            b.wait("the terminal is asked for", |a| a.pending.is_some());
            let ext = b.app.pending.take().unwrap();
            assert_eq!(ext.login, Some(Login::Manager("web-1".into())));
            assert!(ext.argv.ends_with(&["--".into(), "web-1".into()]));
            assert!(!ext.session);
            b.app.after_external(&ext, false, Some(255));
            assert_eq!(link(&b.app), Some(&Remote::Failed("Login failed".into())));
            b.app.tick();
            assert!(b.app.pending.is_none());
            b.press(KeyCode::Char('R'));
        }
        // It worked in the terminal, but then the server does not let us in.
        b.wait("the terminal is asked for", |a| a.pending.is_some());
        let ext = b.app.pending.take().unwrap();
        b.app.after_external(&ext, true, Some(0));
        b.wait("the channel fails", |a| {
            matches!(link(a), Some(Remote::Failed(_)))
        });
        assert!(b.app.pending.is_none());
    }

    #[test]
    fn failed_login_shows_the_reason() {
        let mut b = bench("ssh: connect to host web-1 port 22: \u{1b}[2JConnection refused");
        b.press(KeyCode::Char('x'));
        b.wait("it fails", |a| matches!(link(a), Some(Remote::Failed(_))));
        let Remote::Failed(why) = &b.manager().link else {
            panic!("it was failed");
        };
        assert!(why.contains("Connection refused") && !why.contains('\u{1b}'));
        assert!(b.app.pending.is_none());
    }

    #[test]
    fn closed_manager_asks_for_nothing() {
        let mut b = bench(REFUSED);
        b.press(KeyCode::Char('x'));
        let first = b.manager().id;
        b.press(KeyCode::Esc);
        assert!(matches!(b.app.mode, Mode::Normal));
        let login = |manager, host: &str, result| FilesMsg::Login {
            manager,
            host: host.into(),
            result,
        };
        let refused = || Err(ConnectError::NeedsTerminal);
        b.app.on_files(login(first, "web-1", refused()));
        assert!(b.app.pending.is_none());
        // Nor does it speak for the next one.
        script(&b.ssh, &saying("Connection refused"));
        b.press(KeyCode::Down);
        b.press(KeyCode::Char('x'));
        let second = b.manager().id;
        assert_ne!(first, second);
        b.app.on_files(login(first, "web-1", refused()));
        b.app.on_files(login(first, "web-2", refused()));
        b.app.on_files(login(first, "web-2", Ok(())));
        assert_eq!(link(&b.app), Some(&Remote::Connecting));
        assert!(b.app.pending.is_none());
        let error = FsError::Disconnected("old".into());
        b.app.on_files(FilesMsg::Pane {
            manager: first,
            side: Side::Remote,
            worker: 1,
            reply: crate::files::worker::Reply::ListFailed { r#gen: 0, error },
        });
        assert_eq!(link(&b.app), Some(&Remote::Connecting));
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        b.app.on_key(ctrl_c);
        assert!(matches!(b.app.mode, Mode::Normal) && !b.app.quit);
    }

    #[test]
    fn folders_are_remembered_for_the_host() {
        let mut b = bench("Connection refused");
        let folder = b._dir.path().canonicalize().unwrap();
        b.press(KeyCode::Char('x'));
        let listed = |a: &App| matches!(&a.mode, Mode::Files(m) if !m.local.loading);
        b.wait("the folder is listed", listed);
        let start = b.manager().local.path.clone();
        b.press(KeyCode::Char('g'));
        for c in folder.to_str().unwrap().chars() {
            b.press(KeyCode::Char(c));
        }
        b.press(KeyCode::Enter);
        b.wait("the folder is listed", listed);
        let there = b.manager().local.path.clone();
        assert_eq!(there.display(), folder.to_str().unwrap());
        b.press(KeyCode::Char('q'));
        b.press(KeyCode::Char('x'));
        b.wait("the folder is listed", listed);
        assert_eq!(b.manager().local.path, there);
        b.press(KeyCode::Esc);
        b.press(KeyCode::Down);
        b.press(KeyCode::Char('x'));
        b.wait("the folder is listed", listed);
        assert_eq!(b.manager().local.path, start);
    }

    #[test]
    fn capital_x_opens_scp() {
        let mut b = bench("Connection refused");
        b.press(KeyCode::Char('X'));
        assert!(matches!(b.app.mode, Mode::Transfer(_)));
    }

    #[test]
    fn ctrl_c_closes_a_manager_that_deletes() {
        let mut b = bench_with("exec sleep 60");
        b.press(KeyCode::Char('x'));
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let shared = cancel.clone();
        b.manager().dialog = Dialog::Deleting {
            folder: FsPath(Vec::new()),
            done: 0,
            total: 1,
            cancel: shared,
            request: 1,
        };
        for code in [KeyCode::Char('q'), KeyCode::Char('c')] {
            b.press(code);
            assert!(matches!(b.app.mode, Mode::Files(_)));
        }
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        b.app.on_key(ctrl_c);
        assert!(matches!(b.app.mode, Mode::Normal));
        // The manager is dropped, which stops the thread.
        assert_eq!(std::sync::Arc::strong_count(&cancel), 1);
    }

    // ------------------------------------------------------------- the queue

    use crate::files::local::LocalFs;
    use crate::files::queue::{Answer, Direction, Question};
    use crate::files::testing::Connect;
    use std::os::unix::ffi::OsStrExt;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn this_machine() -> Connection {
        Connection {
            fs: Box::new(LocalFs),
            kill: None,
        }
    }

    /// The file manager of web-1 is open and ready: `here` is on the left and `there`,
    /// also on this machine, on the right. The queue copies on this machine too.
    fn copying_bench() -> Bench {
        copying_bench_with(Queue::new(Box::new(Connect(|_: &str| Ok(this_machine())))))
    }

    fn copying_bench_with(queue: Queue) -> Bench {
        let mut b = bench_with("exec sleep 60");
        b.app.queue = queue;
        let root = b._dir.path().canonicalize().unwrap();
        for name in ["here", "there"] {
            std::fs::create_dir(root.join(name)).unwrap();
        }
        for name in ["a", "b", "c"] {
            std::fs::write(root.join("here").join(name), "new").unwrap();
        }
        let dirs = ["here", "there"].map(|n| fs_path(&root.join(n)));
        b.app.last_dirs.insert("web-1".into(), dirs.into());
        b.press(KeyCode::Char('x'));
        b.manager().open_remote(Box::new(|| Ok(this_machine())));
        b.wait("both folders are listed", |a| {
            matches!(&a.mode, Mode::Files(m)
                if m.link == Remote::Ready && !m.local.loading && !m.remote.loading)
        });
        b
    }

    fn fs_path(p: &std::path::Path) -> FsPath {
        FsPath(p.as_os_str().as_bytes().to_vec())
    }

    impl Bench {
        fn there(&self, name: &str) -> PathBuf {
            self._dir.path().join("there").join(name)
        }

        fn type_keys(&mut self, keys: &str) {
            for c in keys.chars() {
                self.press(KeyCode::Char(c));
            }
        }

        fn copied(&mut self) {
            self.wait("copied", |a| a.queue.unfinished(None) == 0);
        }

        /// Copies `a`, which is there already, and waits for the question.
        fn copy_a_taken_name(&mut self) -> u64 {
            std::fs::write(self.there("a"), "old").unwrap();
            self.type_keys("jc");
            self.wait("it asks", |a| {
                a.queue.progress().is_some_and(|p| p.asking == 1)
            });
            self.app.queue.items()[0].id
        }

        fn window(&mut self) -> &mut QueueView {
            match &mut self.app.mode {
                Mode::Queue(v) => v,
                _ => panic!("no window of the queue"),
            }
        }

        fn draw(&mut self) -> String {
            self.draw_in(120, 30)
        }

        fn draw_in(&mut self, width: u16, height: u16) -> String {
            let backend = ratatui::backend::TestBackend::new(width, height);
            let mut terminal = ratatui::Terminal::new(backend).unwrap();
            let draw = |f: &mut ratatui::Frame| crate::ui::draw(f, &mut self.app);
            terminal.draw(draw).unwrap();
            let cells = terminal.backend().buffer().content();
            cells.iter().map(|c| c.symbol()).collect()
        }
    }

    /// `c` on a file and `d` before it is copied.
    #[test]
    fn deleting_what_is_still_to_be_copied() {
        let gate = Arc::new(std::sync::Mutex::new(()));
        let (closed, waits) = (gate.lock().unwrap(), gate.clone());
        let connect = Connect(move |_: &str| {
            drop(waits.lock());
            Ok(this_machine())
        });
        let mut b = copying_bench_with(Queue::new(Box::new(connect)));
        b.type_keys("j c");
        b.type_keys("kd");
        let asks = |a: &App| {
            let Mode::Files(m) = &a.mode else {
                return false;
            };
            matches!(m.dialog, Dialog::ConfirmDelete { .. })
        };
        b.wait("it asks", asks);
        assert!(
            b.draw()
                .contains("Still to be copied: 1. They will be lost.")
        );
        b.type_keys("n");
        drop(closed);
        b.copied();
        assert!(b.there("a").exists());
        // Now there is nothing to warn about.
        b.type_keys("d");
        b.wait("it asks", asks);
        assert!(!b.draw().contains("Still to be copied"));
    }

    /// What needs the user must not be cut off because of what does not.
    #[test]
    fn login_gives_way_in_the_top_bar() {
        let mut b = copying_bench();
        // web-1 needs a login, and on web-2 the name is taken.
        b.app.queue = Queue::new(Box::new(Connect(|host: &str| match host {
            "web-1" => Err(ConnectError::NeedsTerminal),
            _ => Ok(this_machine()),
        })));
        std::fs::write(b.there("a"), "old").unwrap();
        let source = fs_path(&b._dir.path().join("here/a"));
        for host in ["web-1", "web-2"] {
            let sources = vec![(source.clone(), false)];
            let dest = fs_path(&b.there(""));
            b.app.queue.add(host, Direction::Upload, sources, dest);
        }
        b.wait("one fails and one asks", |a| {
            a.queue.failed() == 1 && a.queue.progress().is_some_and(|p| p.asking == 1)
        });
        let failed = b.app.queue.items()[0].id;
        assert!(b.app.queue.retry_after(failed, 1));
        b.press(KeyCode::Esc);
        b.app.readonly = true;
        let mut top = |width: u16| {
            let screen = b.draw_in(width, 30);
            screen.chars().take(width.into()).collect::<String>()
        };
        for (code, login, asking, badge) in [
            ("en", "logging in: 1", "answers needed: 1", "READ-ONLY"),
            (
                "fr",
                "connexion en cours : 1",
                "attendent une réponse : 1",
                "LECTURE SEULE",
            ),
        ] {
            crate::i18n::speaking(code, || {
                let text = top(100);
                assert!([login, asking, badge].iter().all(|s| text.contains(s)));
                let text = top(45);
                assert!(!text.contains(login), "{text}");
                assert!(text.contains(asking) && text.contains(badge), "{text}");
            });
        }
        let started = b.app.tunnels.start("sleep", None, "60", &[]);
        assert!(started.is_ok());
        let text: String = b.draw_in(45, 30).chars().take(45).collect();
        for part in ["answers needed: 1", "1 tunnel", "READ-ONLY"] {
            assert!(text.contains(part), "{text}");
        }
        // Too narrow for all that: only whole parts, and the question last of all.
        crate::i18n::speaking("fr", || {
            let text: String = b.draw_in(45, 30).chars().take(45).collect();
            assert!(text.contains("attendent une réponse : 1"), "{text}");
            assert!(text.contains("LECTURE SEULE"), "{text}");
            assert!(!text.contains('⇄'), "{text}");
            let text: String = b.draw_in(30, 30).chars().take(30).collect();
            assert!(text.contains("attendent une réponse : 1"), "{text}");
        });
        b.app.tunnels.stop_all();
    }

    #[test]
    fn copy_dest_is_fixed() {
        let mut b = copying_bench();
        let gate = Arc::new(std::sync::Mutex::new(()));
        let (closed, waits) = (gate.lock().unwrap(), gate.clone());
        b.app.queue = Queue::new(Box::new(Connect(move |_: &str| {
            drop(waits.lock());
            Ok(this_machine())
        })));
        b.type_keys("j  c");
        // Both panes go elsewhere before anything is copied.
        b.press(KeyCode::Backspace);
        b.press(KeyCode::Tab);
        b.press(KeyCode::Backspace);
        let root = fs_path(&b._dir.path().canonicalize().unwrap());
        b.wait(
            "the folders are left",
            |a| matches!(&a.mode, Mode::Files(m) if m.dirs() == (root.clone(), root.clone())),
        );
        drop(closed);
        b.copied();
        for (name, there) in [("a", true), ("b", true), ("c", false)] {
            assert_eq!(b.there(name).exists(), there, "{name}");
        }
    }

    #[test]
    fn copied_files_appear_even_behind_the_queue() {
        let mut b = copying_bench();
        b.manager().remote.cursor = 0;
        b.type_keys("jjcQ");
        b.copied();
        b.wait("the pane is refreshed", |a| match &a.mode {
            Mode::Queue(v) => v.back.as_ref().unwrap().remote.entries().len() == 1,
            _ => false,
        });
        b.press(KeyCode::Esc);
        let m = b.manager();
        assert_eq!((m.local.cursor, m.remote.cursor), (2, 0));
        assert_eq!(m.remote.entries()[0].name, b"b");
        assert!(m.local.marks.is_empty());
    }

    #[test]
    fn queue_returns_to_origin() {
        let mut b = copying_bench();
        let (id, dirs) = (b.manager().id, b.manager().dirs());
        for close in ["q", "Q"] {
            b.type_keys("Q");
            assert!(b.window().back.is_some());
            b.app.tick();
            b.type_keys(close);
            assert_eq!((b.manager().id, b.manager().dirs()), (id, dirs.clone()));
        }
        b.type_keys("Q");
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        b.app.on_key(ctrl_c);
        assert_eq!(b.manager().id, id);
        b.press(KeyCode::Esc);
        assert!(matches!(b.app.mode, Mode::Normal));
        b.type_keys("Q");
        assert!(b.window().back.is_none());
        b.press(KeyCode::Esc);
        assert!(matches!(b.app.mode, Mode::Normal) && !b.app.quit);
    }

    #[test]
    fn unneeded_connections() {
        let connected: BTreeSet<String> = ["a", "b", "c"].map(String::from).into();
        let close = |open, busy: &[&str]| hosts_to_close(open, &connected, |h| busy.contains(&h));
        assert_eq!(close(None, &[]), ["a", "b", "c"]);
        assert_eq!(close(Some("a"), &["b"]), ["c"]);
        assert_eq!(close(Some("other"), &["a", "b", "c"]), [""; 0]);
    }

    #[test]
    fn connection_kept_while_asking() {
        let mut b = copying_bench();
        let id = b.copy_a_taken_name();
        b.type_keys("Q");
        b.app.tick();
        assert!(b.app.connected.contains("web-1"));
        b.press(KeyCode::Esc);
        b.press(KeyCode::Esc);
        assert!(matches!(b.app.mode, Mode::Normal));
        b.app.tick();
        assert!(b.app.connected.contains("web-1"));
        assert!(b.draw().contains("answers needed: 1"));
        b.app.queue.answer(id, Answer::Replace, false);
        b.copied();
        b.app.tick();
        assert!(b.app.connected.is_empty());
        assert_eq!(std::fs::read_to_string(b.there("a")).unwrap(), "new");
        assert!(!b.draw().contains("answers needed"));
        // With a retry it is needed again.
        assert!(b.app.status.is_none());
    }

    /// The login of a manager that is closed goes on if the queue needs the host.
    #[test]
    fn closing_leaves_the_login_to_the_queue() {
        let mut b = bench_with("exec sleep 60");
        b.press(KeyCode::Char('x'));
        let ticket = b.app.sessions.ticket("web-1");
        let source = fs_path(&b._dir.path().join("config"));
        let dest = fs_path(b._dir.path());
        let sources = vec![(source, false)];
        b.app.queue.add("web-1", Direction::Upload, sources, dest);
        b.press(KeyCode::Esc);
        b.app.tick();
        assert!(b.app.connected.contains("web-1"));
        b.app.queue.cancel_all();
        b.app.tick();
        assert!(b.app.connected.is_empty());
        let cancelled = ConnectError::Failed("cancelled".into());
        assert_eq!(ticket.ensure(), Err(cancelled));
    }

    /// A queue that needs a login in the terminal until the flag is set, with one item
    /// that failed because of that.
    fn needs_login() -> (Bench, Arc<AtomicBool>) {
        let mut b = bench(REFUSED);
        let open = Arc::new(AtomicBool::new(false));
        let is_open = open.clone();
        b.app.queue = Queue::new(Box::new(Connect(move |_: &str| {
            match is_open.load(Ordering::SeqCst) {
                true => Ok(this_machine()),
                false => Err(ConnectError::NeedsTerminal),
            }
        })));
        std::fs::create_dir(b.there("")).unwrap();
        for name in ["one", "two"] {
            let source = b._dir.path().join(name);
            std::fs::write(&source, "new").unwrap();
            let sources = vec![(fs_path(&source), false)];
            let dest = fs_path(&b.there(""));
            b.app.queue.add("web-1", Direction::Upload, sources, dest);
        }
        b.app.copying = true;
        b.wait("it fails", |a| a.queue.failed() == 2);
        b.app.tick();
        (b, open)
    }

    #[test]
    fn retry_logs_in_first() {
        let (mut b, open) = needs_login();
        assert!(b.draw().contains("Not copied because of errors: 2"));
        b.type_keys("Q");
        b.draw();
        assert!(b.app.pending.is_none());
        // Pressed twice, and still one login.
        b.type_keys("rr");
        assert!(b.app.connected.contains("web-1"));
        b.wait("the terminal is asked for", |a| a.pending.is_some());
        let ext = b.app.pending.take().unwrap();
        assert_eq!(ext.login, Some(Login::Queue("web-1".into(), 1)));
        for _ in 0..20 {
            std::thread::sleep(Duration::from_millis(5));
            b.app.tick();
        }
        // A second one would ask for the terminal too, or say that it is needed.
        assert!(b.app.pending.is_none() && b.app.status.is_none());
        b.app.after_external(&ext, false, Some(255));
        assert_eq!(b.app.queue.failed(), 2);
        b.app.tick();
        assert!(b.app.pending.is_none() && b.app.connected.is_empty());

        b.type_keys("r");
        b.wait("the terminal is asked for", |a| a.pending.is_some());
        let ext = b.app.pending.take().unwrap();
        open.store(true, Ordering::SeqCst);
        b.app.after_external(&ext, true, Some(0));
        b.copied();
        assert!(b.there("one").exists() && b.there("two").exists());
    }

    /// The user has gone elsewhere, or is typing: the terminal is not taken.
    #[test]
    fn late_login_does_not_take_the_terminal() {
        for leave in ["\x1b", "\x1bQ"] {
            let (mut b, _) = needs_login();
            b.type_keys("Q");
            b.draw();
            b.type_keys("r");
            for c in leave.chars() {
                b.press(match c {
                    '\x1b' => KeyCode::Esc,
                    c => KeyCode::Char(c),
                });
            }
            b.wait("it is told", |a| {
                let text = a.status.as_ref().map(|s| &s.0);
                text.is_some_and(|t| t.contains("a login in the terminal is needed"))
            });
            assert!(b.app.pending.is_none(), "{leave:?}");
            assert_eq!(b.app.queue.failed(), 2);
            b.app.tick();
            assert!(b.app.connected.is_empty());
        }
    }

    #[test]
    fn manager_behind_the_queue_does_not_take_the_terminal() {
        let mut b = bench(REFUSED);
        b.type_keys("xQ");
        b.wait("the login fails", |a| match &a.mode {
            Mode::Queue(v) => matches!(v.back.as_ref().unwrap().link, Remote::Failed(_)),
            _ => false,
        });
        assert!(b.app.pending.is_none());
        b.press(KeyCode::Esc);
        b.type_keys("R");
        b.wait("the terminal is asked for", |a| a.pending.is_some());
    }

    #[test]
    fn quit_asks_with_unfinished_queue() {
        for kill_tunnels in [true, false] {
            let mut b = copying_bench();
            b.app.settings.kill_tunnels_on_exit = kill_tunnels;
            b.copy_a_taken_name();
            b.press(KeyCode::Esc);
            let message = |b: &Bench| match &b.app.mode {
                Mode::Confirm(c) => c.message.clone(),
                _ => panic!("nothing is asked"),
            };
            b.type_keys("q");
            assert!(message(&b).contains("Unfinished copies: 1"));
            assert!(b.draw().contains("Unfinished copies: 1. Quit"));
            // As with any other window.
            let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
            b.app.on_key(ctrl_c);
            assert!(!b.app.quit && matches!(b.app.mode, Mode::Normal));
            // A tunnel that runs: named only if it would be stopped.
            let started = b.app.tunnels.start("sleep", None, "60", &[]);
            assert!(started.is_ok());
            b.type_keys("q");
            assert_eq!(message(&b).contains("Tunnels running"), kill_tunnels);
            assert!(message(&b).contains("Unfinished copies: 1"));
            b.type_keys("n");
            assert!(!b.app.quit);
            b.type_keys("qy");
            assert!(b.app.quit);
            assert!(b.app.stop_copying(Duration::from_secs(5)).is_empty());
            assert_eq!(std::fs::read_to_string(b.there("a")).unwrap(), "old");
            b.app.tunnels.stop_all();
        }
        let mut b = bench("Connection refused");
        b.type_keys("q");
        assert!(b.app.quit);
    }

    /// `R` after the loss of the pane's connection.
    #[test]
    fn reconnecting_leaves_the_queue_alone() {
        let mut b = copying_bench();
        let id = b.copy_a_taken_name();
        b.manager().fail("connection lost");
        b.type_keys("R");
        assert_eq!(link(&b.app), Some(&Remote::Connecting));
        b.app.tick();
        let item = b.app.queue.item(id).unwrap();
        assert!(matches!(item.state, State::Asking(Question::Exists { .. })));
        assert!(b.app.connected.contains("web-1"));
    }

    #[test]
    fn waiting_for_a_login_is_shown() {
        let mut b = lost(NO_ROUTE, SILENT);
        b.type_keys("r");
        // Both of them, and the line below the list.
        let screen = b.draw();
        assert_eq!(screen.matches("logging in").count(), 3);
        assert!(screen.contains("logging in: 2"));
        b.type_keys("d");
        let screen = b.draw();
        assert_eq!(screen.matches("logging in").count(), 2);
        assert!(screen.contains("logging in: 1"));
        assert!(screen.contains("cancelled"));
        // It is not finished: quitting asks.
        b.press(KeyCode::Esc);
        b.type_keys("q");
        assert!(b.draw().contains("Unfinished copies: 1"));
    }

    #[test]
    fn unknown_total_is_marked() {
        let mut b = copying_bench();
        let gate = Arc::new(std::sync::Mutex::new(()));
        let (closed, waits) = (gate.lock().unwrap(), gate.clone());
        b.app.queue = Queue::new(Box::new(Connect(move |_: &str| {
            drop(waits.lock());
            Ok(this_machine())
        })));
        b.type_keys("jc");
        assert!(b.draw().contains("~0%"));
        b.press(KeyCode::Esc);
        assert!(b.draw().contains("↑↓ ~0%"));
        drop(closed);
        b.copied();
    }

    #[test]
    fn progress_is_on_every_screen() {
        let mut b = copying_bench();
        b.copy_a_taken_name();
        assert!(b.draw().contains("waiting for an answer: 1 — Q"));
        b.type_keys("Q");
        let screen = b.draw();
        assert!(screen.contains("needs an answer"), "{screen}");
        b.press(KeyCode::Esc);
        b.type_keys("?");
        let screen = b.draw();
        for text in ["copy to the folder", "queue: progress"] {
            assert!(screen.contains(text), "{text} in {screen}");
        }
        b.press(KeyCode::Esc);
        b.press(KeyCode::Esc);
        assert!(b.draw().contains("Q queue"));
        b.type_keys("?");
        assert!(b.draw().contains("queue of copies"));
    }

    const NO_ROUTE: &str = "ssh: connect to host web-1 port 22: No route to host";

    /// Two files that could not be copied because of what ssh `said`, with the window of
    /// the queue open. From now on ssh is `then`.
    fn lost(said: &str, then: &str) -> Bench {
        let mut b = bench(said);
        for name in ["one", "two"] {
            b.add("web-1", name);
        }
        b.wait("it fails", |a| a.queue.failed() == 2);
        script(&b.ssh, then);
        b.type_keys("Q");
        b.draw();
        b
    }

    impl Bench {
        fn add(&mut self, host: &str, name: &str) {
            let source = fs_path(&self._dir.path().join(name));
            let sources = vec![(source, false)];
            let dest = fs_path(self._dir.path());
            // As `Action::Copy` does.
            self.app.queue.add(host, Direction::Upload, sources, dest);
            self.app.connected.insert(host.into());
        }

        fn starts(&self) -> Vec<i32> {
            let pids = std::fs::read_to_string(self._dir.path().join("pids"));
            let pids = pids.unwrap_or_default();
            pids.lines().map(|l| l.parse().unwrap()).collect()
        }

        fn ticks(&mut self, n: usize) {
            for _ in 0..n {
                std::thread::sleep(Duration::from_millis(5));
                self.app.tick();
            }
        }
    }

    /// An ssh that never answers and tells who it is.
    const SILENT: &str = "echo $$ >> ${0%/*}/pids; exec sleep 60";

    fn runs(pid: i32) -> bool {
        // SAFETY: signal 0 only checks the process.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    #[test]
    fn one_r_is_enough_after_a_lost_connection() {
        let mut b = lost(NO_ROUTE, &saying(REFUSED));
        // The user did not want this one.
        b.add("web-1", "three");
        let third = b.app.queue.items()[2].id;
        b.app.queue.cancel(third);
        b.type_keys("r");
        b.wait("the terminal is asked for", |a| a.pending.is_some());
        let states: Vec<_> = b.app.queue.items().into_iter().map(|i| i.state).collect();
        assert_eq!(states[2], State::Cancelled);
        assert!(
            !states[..2]
                .iter()
                .any(|s| matches!(s, State::Failed { .. }))
        );

        // And so it is for one that was cancelled.
        let mut b = lost(NO_ROUTE, &saying(REFUSED));
        b.app.queue.clear_finished();
        b.add("web-1", "three");
        b.app.queue.cancel_all();
        b.draw();
        b.type_keys("r");
        b.wait("the terminal is asked for", |a| a.pending.is_some());
    }

    #[test]
    fn unneeded_login_of_the_queue_ends() {
        for keys in ["dd", "Dy", "DyC"] {
            let mut b = lost(REFUSED, SILENT);
            b.type_keys("r");
            let deadline = Instant::now() + Duration::from_secs(10);
            while b.starts().is_empty() {
                assert!(Instant::now() < deadline, "ssh was not started");
                b.ticks(1);
            }
            match keys {
                "dd" => {
                    b.type_keys("d");
                    b.ticks(5);
                    assert!(runs(b.starts()[0]), "the other one still needs it");
                    b.type_keys("jd");
                }
                keys => b.type_keys(keys),
            }
            b.press(KeyCode::Esc);
            let pids = b.starts();
            b.wait("ssh is gone", |_| !pids.iter().any(|p| runs(*p)));
            assert!(b.app.connected.is_empty(), "{keys}");
            assert!(b.app.pending.is_none());
        }
        // Only leaving the window changes nothing.
        let mut b = lost(REFUSED, SILENT);
        b.type_keys("rC");
        b.press(KeyCode::Esc);
        b.wait("ssh runs", |a| a.connected.contains("web-1"));
        b.ticks(40);
        assert!(runs(b.starts()[0]) && b.starts().len() == 1);
        assert_eq!(b.app.queue.unfinished(Some("web-1")), 2);
        // It is still visible, and nothing claims to be copied.
        let screen = b.draw();
        assert!(screen.contains("logging in: 2") && !screen.contains("↑↓"));
        b.type_keys("x");
        assert!(b.draw().contains("logging in: 2"));
    }

    /// The manager keeps the login going, so it does end, but too late for the queue.
    #[test]
    fn terminal_is_not_taken_for_nothing() {
        let wait = "while ! [ -e ${0%/*}/go ]; do sleep 0.01; done";
        let mut b = lost(REFUSED, &format!("{wait}; {}", saying(REFUSED)));
        b.press(KeyCode::Esc);
        b.type_keys("xQ");
        b.draw();
        b.type_keys("rDy");
        std::fs::write(b._dir.path().join("go"), "").unwrap();
        b.wait("the login fails", |a| match &a.mode {
            Mode::Queue(v) => matches!(v.back.as_ref().unwrap().link, Remote::Failed(_)),
            _ => false,
        });
        b.ticks(20);
        assert!(b.app.pending.is_none());
    }

    #[test]
    fn silent_host_does_not_hold_up_another() {
        let says = saying("no route to web-2");
        let mut b = lost(
            REFUSED,
            &format!("case \"$*\" in *web-2*) {says};; esac\n{SILENT}"),
        );
        let ids: Vec<u64> = b.app.queue.items().iter().map(|i| i.id).collect();
        b.app.queue.clear_finished();
        for name in ["three", "four"] {
            b.add("web-1", name);
        }
        b.app.queue.cancel_all();
        assert!(ids.iter().all(|id| b.app.queue.item(*id).is_none()));
        b.wait("the first attempt is over", |a| a.connected.is_empty());
        b.draw();
        // One is retried, the other retried and cancelled again.
        b.type_keys("rjrd");
        b.ticks(5);
        b.add("web-2", "five");
        b.wait("the other host gets its turn", |a| {
            let last = a.queue.items().pop().unwrap();
            last.host == "web-2" && matches!(last.state, State::Failed { .. })
        });
    }
}
