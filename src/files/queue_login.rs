//! Starts again what the queue could not copy. Before that it logs in in the background,
//! which shows whether the user has to do it in the terminal.

use super::manager::{FilesMsg, LogIn, Reporter, safe};
use super::path::display_name;
use super::queue::{Item, Queue, State};
use crate::sftp::session::ConnectError;
use std::collections::HashMap;
use std::sync::mpsc::Sender;

/// The logins that items of the queue wait for, at most one for a host.
#[derive(Default)]
pub struct QueueLogins {
    last: u64,
    /// The numbers of the last ones, by host. What comes from others is ignored.
    running: HashMap<String, u64>,
}

/// What is left to do after a login in the background has ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Next {
    Nothing,
    /// Log in in the terminal, and then call `terminal_ended`.
    Terminal,
    /// The user has to be told that it has failed.
    Tell(String),
    /// The user has to be told that a login in the terminal is needed.
    TellNeeded(String),
}

impl QueueLogins {
    /// Starts the item again, together with others if there was no connection. Returns
    /// the number of the login they wait for. `log_in` is used if there is none yet.
    pub fn retry(
        &mut self,
        queue: &Queue,
        item: &Item,
        log_in: impl FnOnce() -> LogIn,
        out: &Sender<FilesMsg>,
    ) -> Option<u64> {
        if let State::LoggingIn(number) = item.state {
            return Some(number);
        }
        let running = self.running.get(&item.host).copied();
        let running = running.filter(|n| queue.needs_login(*n));
        let number = running.unwrap_or(self.last + 1);
        if !queue.retry_after(item.id, number) {
            return None;
        }
        if running.is_none() {
            self.last = number;
            self.running.insert(item.host.clone(), number);
            start(item.host.clone(), number, log_in(), out.clone());
        }
        Some(number)
    }

    /// Whether it is the login that items of the host wait for.
    fn is_needed(&self, queue: &Queue, host: &str, number: u64) -> bool {
        self.running.get(host) == Some(&number) && queue.needs_login(number)
    }

    /// `may_ask`: the terminal can be taken now.
    pub fn ended(
        &mut self,
        queue: &Queue,
        host: &str,
        number: u64,
        result: Result<(), ConnectError>,
        may_ask: bool,
    ) -> Next {
        if !self.is_needed(queue, host, number) {
            return Next::Nothing;
        }
        let shown = display_name(host.as_bytes());
        let (result, next) = match result {
            Ok(()) => (Ok(()), Next::Nothing),
            Err(ConnectError::NeedsTerminal) if may_ask => return Next::Terminal,
            Err(ConnectError::NeedsTerminal) => {
                let text = tr!(st_login_needed, shown);
                (Err(tr!(cp_needs_login).into()), Next::TellNeeded(text))
            }
            Err(ConnectError::Failed(why)) => {
                let text = format!("{shown}: {}", safe(&why));
                (Err(why), Next::Tell(text))
            }
        };
        self.running.remove(host);
        queue.login_ended(number, result);
        next
    }

    pub fn terminal_ended(&mut self, queue: &Queue, host: &str, number: u64, ok: bool) -> Next {
        let result = match ok {
            true => Ok(()),
            false => Err(ConnectError::Failed(tr!(fm_login_failed).into())),
        };
        self.ended(queue, host, number, result, false)
    }
}

/// Runs `log_in` in the background. Ends with `FilesMsg::QueueLogin`.
fn start(host: String, number: u64, log_in: LogIn, out: Sender<FilesMsg>) {
    let msg = move |result| FilesMsg::QueueLogin {
        host: host.clone(),
        number,
        result,
    };
    let crash = ConnectError::Failed(tr!(fm_crashed).into());
    let reporter = Reporter {
        out,
        crashed: Some(msg(Err(crash))),
    };
    std::thread::spawn(move || reporter.send(msg(log_in())));
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::files::path::FsPath;
    use crate::files::queue::{Direction, SshConnector};
    use crate::files::queue_window::tests::eventually;
    use crate::sftp::session::Sessions;
    use std::path::Path;
    use std::sync::mpsc::{Receiver, channel};
    use std::time::{Duration, Instant};

    /// A queue over an ssh that is a shell script.
    struct Bench {
        dir: tempfile::TempDir,
        sessions: Sessions,
        queue: Queue,
        logins: QueueLogins,
        out: Sender<FilesMsg>,
        results: Receiver<FilesMsg>,
    }

    /// Never answers for web-1 once there is a file `silent`, and refuses all else.
    const SCRIPT: &str = "DIR=${0%/*}
        case \"$*\" in *web-1*) [ -e $DIR/silent ] && echo $$ >> $DIR/pids && exec sleep 60;; esac
        echo 'no route' >&2; exit 255";

    impl Bench {
        fn new(limit: Duration) -> Bench {
            let dir = tempfile::tempdir().unwrap();
            let ssh = dir.path().join("ssh");
            // Written by another process, see the tests of `session`.
            let write = r#"printf '#!/bin/sh\n%s\n' "$2" > "$1" && chmod +x "$1""#;
            let mut cmd = std::process::Command::new("sh");
            cmd.args(["-c", write, "sh"]).arg(&ssh).arg(SCRIPT);
            assert!(cmd.status().unwrap().success());
            let sessions = Sessions::with_limit(ssh.to_str().unwrap().into(), limit);
            let (out, results) = channel();
            Bench {
                queue: Queue::new(Box::new(SshConnector(sessions.clone()))),
                dir,
                sessions,
                logins: QueueLogins::default(),
                out,
                results,
            }
        }

        fn add(&self, host: &str, names: &[&str]) {
            let path = |n: &str| FsPath(format!("/nowhere/{n}").into_bytes());
            let sources = names.iter().map(|n| (path(n), false)).collect();
            self.queue.add(host, Direction::Upload, sources, path(""));
        }

        fn item(&self, name: &str) -> Item {
            let mut items = self.queue.items().into_iter();
            let named = |i: &Item| i.from.file_name() == name.as_bytes();
            items.find(named).unwrap()
        }

        /// Two failed files of web-1, which is silent from now on.
        fn failed(limit: Duration) -> Bench {
            let b = Bench::new(limit);
            b.add("web-1", &["1", "2"]);
            eventually("they fail", || b.queue.failed() == 2);
            std::fs::write(b.dir.path().join("silent"), "").unwrap();
            b
        }

        fn retry(&mut self, name: &str) -> Option<u64> {
            let item = self.item(name);
            let log_in = || -> LogIn {
                let ticket = self.sessions.ticket(&item.host);
                Box::new(move || ticket.ensure())
            };
            self.logins.retry(&self.queue, &item, log_in, &self.out)
        }

        fn result(&self) -> (u64, Result<(), ConnectError>) {
            match self.results.recv_timeout(Duration::from_secs(10)) {
                Ok(FilesMsg::QueueLogin { number, result, .. }) => (number, result),
                _ => panic!("no result"),
            }
        }

        fn ended(&mut self, number: u64, result: Result<(), ConnectError>, may_ask: bool) -> Next {
            let logins = &mut self.logins;
            logins.ended(&self.queue, "web-1", number, result, may_ask)
        }
    }

    impl Drop for Bench {
        fn drop(&mut self) {
            self.sessions.close_all();
        }
    }

    const LONG: Duration = Duration::from_secs(60);

    fn failure(item: &Item) -> &str {
        match &item.state {
            State::Failed { message, .. } => message,
            other => panic!("{other:?}"),
        }
    }

    fn logins_in(dir: &Path) -> usize {
        let pids = std::fs::read_to_string(dir.join("pids")).unwrap_or_default();
        pids.lines().count()
    }

    #[test]
    fn one_login_for_a_host() {
        let mut b = Bench::failed(LONG);
        b.add("web-2", &["other"]);
        eventually("it fails", || b.queue.failed() == 3);
        b.add("web-1", &["3"]);
        b.queue.cancel(b.item("3").id);
        assert_eq!(b.retry("1"), Some(1));
        assert_eq!(b.item("2").state, State::LoggingIn(1));
        assert_eq!(failure(&b.item("other")), "no route");
        // One more joins it, and asking again changes nothing.
        assert_eq!((b.retry("3"), b.retry("1")), (Some(1), Some(1)));
        eventually("ssh runs", || logins_in(b.dir.path()) == 1);
        assert_eq!(
            b.ended(1, Err(ConnectError::NeedsTerminal), true),
            Next::Terminal
        );
        assert_eq!(b.item("1").state, State::LoggingIn(1));
        let Next::Tell(text) = b.logins.terminal_ended(&b.queue, "web-1", 1, false) else {
            panic!("the user is not told");
        };
        assert!(text.starts_with("web-1: ") && b.queue.failed() == 4);
        // Now it takes another one.
        assert_eq!(b.retry("1"), Some(2));
        let next = b.logins.terminal_ended(&b.queue, "web-1", 2, true);
        assert_eq!((next, b.queue.needs_login(2)), (Next::Nothing, false));
    }

    #[test]
    fn late_result_is_ignored() {
        let refused = || Err(ConnectError::NeedsTerminal);
        let mut b = Bench::failed(LONG);
        assert_eq!(b.retry("1"), Some(1));
        b.queue.cancel_all();
        assert_eq!(b.ended(1, refused(), true), Next::Nothing);
        assert_eq!(b.item("1").state, State::Cancelled);
        // Not even by those who wait for the next one.
        assert_eq!(b.retry("1"), Some(2));
        for result in [refused(), Ok(()), Err(ConnectError::Failed("late".into()))] {
            assert_eq!(b.ended(1, result, true), Next::Nothing);
            assert_eq!(b.item("1").state, State::LoggingIn(2));
        }
        // They need the login, but the terminal is not free.
        assert!(matches!(b.ended(2, refused(), false), Next::TellNeeded(_)));
        assert!(failure(&b.item("1")).contains("press r"));
    }

    #[test]
    fn silent_host_is_given_up() {
        let mut b = Bench::failed(Duration::from_millis(500));
        assert_eq!(b.retry("1"), Some(1));
        // Everything else goes on meanwhile.
        b.add("web-2", &["other"]);
        eventually("the other host", || b.item("other").state != State::Waiting);
        let (number, result) = b.result();
        assert!(matches!(b.ended(number, result, true), Next::Tell(_)));
        for name in ["1", "2"] {
            assert!(failure(&b.item(name)).contains("did not answer"));
        }

        // The worker itself is not held up for longer either.
        b.add("web-1", &["new"]);
        eventually("it is its turn", || b.item("new").state == State::Copying);
        b.add("web-2", &["last"]);
        let start = Instant::now();
        eventually("the last one", || {
            matches!(b.item("last").state, State::Failed { .. })
        });
        assert!(start.elapsed() < Duration::from_secs(5));
        assert!(failure(&b.item("new")).contains("did not answer"));
    }
}
