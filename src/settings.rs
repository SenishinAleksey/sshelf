//! User settings from `config.toml`.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Theme name: `dusk`, `paper` or `terminal`.
    pub theme: String,
    /// Never modify ssh_config files.
    pub readonly: bool,
    /// ssh_config to manage; empty means `~/.ssh/config`.
    pub ssh_config: String,
    pub ssh_bin: String,
    /// Quit sshelf after an interactive session ends.
    pub exit_after_session: bool,
    /// Stop running tunnels when sshelf quits.
    pub kill_tunnels_on_exit: bool,
    pub ping_on_start: bool,
    pub ping_timeout_ms: u64,
    /// Set the terminal title to the host while connected, and the tmux
    /// window name too unless the window was named by hand.
    pub set_terminal_title: bool,
    /// Interface language: `auto` (system locale) or a locale code (`en`, `ru`, …).
    pub language: String,
    /// Per-theme color overrides, e.g. `accent = "#7aa2f7"`.
    pub colors: std::collections::BTreeMap<String, String>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            theme: "dusk".into(),
            readonly: false,
            ssh_config: String::new(),
            ssh_bin: "ssh".into(),
            exit_after_session: false,
            kill_tunnels_on_exit: true,
            ping_on_start: true,
            ping_timeout_ms: 1500,
            set_terminal_title: true,
            language: "auto".into(),
            colors: Default::default(),
        }
    }
}

impl Settings {
    pub fn load(path: &Path) -> Result<Settings> {
        match fs::read_to_string(path) {
            Ok(s) => Ok(toml::from_str(&s)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Settings::default()),
            Err(e) => Err(e.into()),
        }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(d) = path.parent() {
            fs::create_dir_all(d)?;
        }
        fs::write(path, toml::to_string_pretty(self)?)?;
        Ok(())
    }
}
