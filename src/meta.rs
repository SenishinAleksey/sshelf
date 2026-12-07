//! sshelf's own per-host data (tags, groups, pins, history), kept apart from
//! ssh_config so the config stays clean.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct HostMeta {
    pub tags: Vec<String>,
    pub group: String,
    pub pinned: bool,
    pub note: String,
    /// Unix seconds.
    pub last_connected: Option<u64>,
    pub connect_count: u64,
}

impl HostMeta {
    fn is_empty(&self) -> bool {
        self.tags.is_empty()
            && self.group.is_empty()
            && !self.pinned
            && self.note.is_empty()
            && self.last_connected.is_none()
            && self.connect_count == 0
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SortBy {
    #[default]
    Name,
    Recent,
    Frequent,
}

impl SortBy {
    pub fn next(self) -> SortBy {
        match self {
            SortBy::Name => SortBy::Recent,
            SortBy::Recent => SortBy::Frequent,
            SortBy::Frequent => SortBy::Name,
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            SortBy::Name => "name",
            SortBy::Recent => "recent",
            SortBy::Frequent => "frequent",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct UiState {
    pub sort: SortBy,
    pub reverse: bool,
    pub collapsed: BTreeSet<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Meta {
    pub hosts: BTreeMap<String, HostMeta>,
    pub ui: UiState,
    #[serde(skip)]
    path: PathBuf,
}

impl Meta {
    pub fn load(path: &Path) -> Result<Meta> {
        let mut m: Meta = match fs::read_to_string(path) {
            Ok(s) => serde_json::from_str(&s)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Meta::default(),
            Err(e) => return Err(e.into()),
        };
        m.path = path.to_path_buf();
        Ok(m)
    }

    pub fn save(&mut self) -> Result<()> {
        self.hosts.retain(|_, h| !h.is_empty());
        if let Some(d) = self.path.parent() {
            fs::create_dir_all(d)?;
        }
        crate::sshconfig::atomic_write(&self.path, serde_json::to_string_pretty(self)?.as_bytes())
    }

    pub fn get(&self, name: &str) -> HostMeta {
        self.hosts.get(name).cloned().unwrap_or_default()
    }

    pub fn entry(&mut self, name: &str) -> &mut HostMeta {
        self.hosts.entry(name.to_string()).or_default()
    }

    pub fn rename(&mut self, from: &str, to: &str) {
        if from != to
            && let Some(m) = self.hosts.remove(from)
        {
            self.hosts.insert(to.to_string(), m);
        }
    }

    pub fn touch(&mut self, name: &str) {
        let e = self.entry(name);
        e.last_connected = Some(now());
        e.connect_count += 1;
    }

    pub fn groups(&self) -> Vec<String> {
        let set: BTreeSet<_> = self
            .hosts
            .values()
            .filter(|h| !h.group.is_empty())
            .map(|h| h.group.clone())
            .collect();
        set.into_iter().collect()
    }
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// "5m ago", "3d ago", "never".
pub fn ago(ts: Option<u64>) -> String {
    let Some(ts) = ts else {
        return "never".into();
    };
    let d = now().saturating_sub(ts);
    match d {
        0..60 => "just now".into(),
        60..3600 => format!("{}m ago", d / 60),
        3600..86400 => format!("{}h ago", d / 3600),
        86400..2_592_000 => format!("{}d ago", d / 86400),
        2_592_000..31_536_000 => format!("{}mo ago", d / 2_592_000),
        _ => format!("{}y ago", d / 31_536_000),
    }
}
