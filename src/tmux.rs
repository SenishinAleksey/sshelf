//! Show the connected host in the tmux window list.

use std::process::{Command, Stdio};

/// The tmux pane sshelf runs in.
pub struct Pane {
    socket: String,
    id: String,
}

/// A window renamed by us; give it back with [`Pane::restore`].
pub struct Renamed {
    name: String,
    /// `automatic-rename` was set on the window itself, not inherited.
    local: bool,
}

impl Pane {
    pub fn current() -> Option<Pane> {
        Pane::from_env(
            &std::env::var("TMUX").ok()?,
            &std::env::var("TMUX_PANE").ok()?,
        )
    }

    /// `$TMUX` is `socket,pid,session`.
    fn from_env(tmux: &str, pane: &str) -> Option<Pane> {
        let socket = tmux.rsplitn(3, ',').nth(2)?;
        Some(Pane {
            socket: socket.to_string(),
            id: pane.to_string(),
        })
    }

    fn tmux(&self, args: &[&str]) -> Option<String> {
        let out = Command::new("tmux")
            .args(["-S", &self.socket])
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim_end().to_string())
    }

    fn window_name(&self) -> Option<String> {
        self.tmux(&["display-message", "-p", "-t", &self.id, "#{window_name}"])
    }

    /// Value of `automatic-rename`; `flags` pick the window's own or the
    /// effective one.
    fn automatic_rename(&self, flags: &str) -> Option<String> {
        self.tmux(&["show-options", flags, "-t", &self.id, "automatic-rename"])
    }

    /// Name the window `title`, unless the user named it themselves
    /// (tmux turns `automatic-rename` off for such windows).
    pub fn rename(&self, title: &str) -> Option<Renamed> {
        if self.automatic_rename("-wqvA")? != "on" {
            return None;
        }
        let local = !self.automatic_rename("-wqv")?.is_empty();
        // tmux expands formats in the name, and `#(…)` would run a command.
        let title = title.replace('#', "##");
        self.tmux(&["rename-window", "-t", &self.id, "--", &title])?;
        // Read the name back: tmux may have altered it.
        let name = self.window_name()?;
        Some(Renamed { name, local })
    }

    /// Return to automatic naming, unless the window was renamed meanwhile.
    pub fn restore(&self, renamed: Renamed) {
        if self.window_name().as_ref() != Some(&renamed.name) {
            return;
        }
        let mut args = vec!["set-option", "-w", "-t", &self.id];
        if renamed.local {
            args.extend(["automatic-rename", "on"]);
        } else {
            args.extend(["-u", "automatic-rename"]);
        }
        self.tmux(&args);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A private tmux server, stopped on drop.
    struct Server {
        pane: Pane,
        _dir: tempfile::TempDir,
    }

    impl Server {
        /// `None` when tmux is not installed.
        fn start() -> Option<Server> {
            Command::new("tmux").arg("-V").output().ok()?;
            let dir = tempfile::tempdir().unwrap();
            let pane = Pane {
                socket: dir.path().join("s").display().to_string(),
                id: "%0".into(),
            };
            pane.tmux(&["-f", "/dev/null", "new-session", "-d", "sleep 60"])
                .expect("tmux server starts");
            Some(Server { pane, _dir: dir })
        }

        fn name(&self) -> String {
            self.pane
                .tmux(&["display-message", "-p", "-t", "%0", "#{window_name}"])
                .unwrap()
        }

        fn option(&self, flags: &str) -> String {
            self.pane
                .tmux(&["show-options", flags, "-t", "%0", "automatic-rename"])
                .unwrap()
        }
    }

    impl Drop for Server {
        fn drop(&mut self) {
            self.pane.tmux(&["kill-server"]);
        }
    }

    #[test]
    fn reads_pane_from_env() {
        let p = Pane::from_env("/tmp/tmux-1000/default,123,0", "%7").unwrap();
        assert_eq!(
            (p.socket.as_str(), p.id.as_str()),
            ("/tmp/tmux-1000/default", "%7")
        );
        assert!(Pane::from_env("", "%7").is_none());
    }

    #[test]
    fn renames_window_and_restores_automatic_name() {
        let Some(s) = Server::start() else { return };
        let r = s.pane.rename("prod-web").expect("renamed");
        assert_eq!(s.name(), "prod-web");
        s.pane.restore(r);
        assert_eq!(s.option("-wqv"), "", "back to the inherited value");
        assert_eq!(s.option("-wqvA"), "on");
    }

    #[test]
    fn restores_window_local_option() {
        let Some(s) = Server::start() else { return };
        s.pane
            .tmux(&["set-option", "-g", "-w", "automatic-rename", "off"]);
        s.pane
            .tmux(&["set-option", "-w", "-t", "%0", "automatic-rename", "on"]);
        let r = s.pane.rename("prod-web").expect("renamed");
        s.pane.restore(r);
        assert_eq!(s.option("-wqv"), "on");
    }

    #[test]
    fn keeps_name_chosen_by_user() {
        let Some(s) = Server::start() else { return };
        s.pane.tmux(&["rename-window", "-t", "%0", "mine"]);
        assert!(s.pane.rename("prod-web").is_none());
        assert_eq!(s.name(), "mine");
    }

    #[test]
    fn keeps_name_chosen_during_session() {
        let Some(s) = Server::start() else { return };
        let r = s.pane.rename("prod-web").expect("renamed");
        s.pane.tmux(&["rename-window", "-t", "%0", "mine"]);
        s.pane.restore(r);
        assert_eq!(s.name(), "mine");
        assert_eq!(s.option("-wqv"), "off");
    }

    #[test]
    fn title_is_not_expanded_as_tmux_format() {
        let Some(s) = Server::start() else { return };
        s.pane.rename("-a#{pane_id}#(id)").expect("renamed");
        assert_eq!(s.name(), "-a#{pane_id}#(id)");
    }
}
