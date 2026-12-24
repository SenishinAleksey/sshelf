//! Opens SFTP channels through the system `ssh`.
//!
//! On Unix every host gets one background connection (a ControlMaster) that all
//! its channels share, so that a password or a 2FA code is asked for only once.
//! Elsewhere ssh cannot share connections and every channel logs in by itself.

use super::client::Client;
use crate::files::fs::FsError;
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError, Weak};
use std::time::{Duration, Instant};

/// The longest path of a socket. macOS allows 104 bytes with the zero at the end,
/// others a few more, and ssh first creates it under a name 17 bytes longer.
const MAX_SOCKET_PATH: usize = 86;
/// How much of the end of ssh's stderr is kept.
const MAX_STDERR: usize = 8 * 1024;
/// How long to wait for a master, a local process, to answer.
const CONTROL_LIMIT: Duration = Duration::from_secs(5);
/// How long a login in the background may take. A host that never answers must not
/// hold up the copying to others for longer.
const LOGIN_LIMIT: Duration = Duration::from_secs(60);
/// How long a failed ssh gets to exit and to explain itself.
const GRACE: Duration = Duration::from_millis(500);
/// How long `close_all` waits for the connections to end.
const CLOSE_LIMIT: Duration = Duration::from_secs(3);
const POLL: Duration = Duration::from_millis(10);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnectError {
    /// ssh wants to ask something: run `login_argv` in the terminal.
    NeedsTerminal,
    Failed(String),
}

fn cancelled() -> ConnectError {
    ConnectError::Failed("cancelled".into())
}

/// An open channel.
pub struct Opened {
    /// Dropping it ends the channel.
    pub client: Client,
    pub kill: KillHandle,
}

/// Ends a channel from any thread, so that a call blocked on it returns.
/// Does not wait for that: a call made right after `kill` may still succeed.
#[derive(Clone)]
pub struct KillHandle(Arc<dyn Fn() + Send + Sync>);

impl KillHandle {
    pub fn new(kill: impl Fn() + Send + Sync + 'static) -> KillHandle {
        KillHandle(Arc::new(kill))
    }

    pub fn kill(&self) {
        (self.0)();
    }
}

#[derive(Clone)]
pub struct Sessions(Arc<Inner>);

/// Permission to connect to a host until its next `close`. Take it before handing
/// the work to a thread: a `close` that comes before the thread starts counts too.
pub struct Ticket {
    sessions: Sessions,
    host: Arc<Host>,
    epoch: u64,
}

impl Ticket {
    /// `Sessions::ensure`, unless the host has been closed.
    pub fn ensure(&self) -> Result<(), ConnectError> {
        self.sessions.ensure_in(&self.host, self.epoch)
    }

    /// `Sessions::open`, unless the host has been closed.
    pub fn open(&self) -> Result<Opened, ConnectError> {
        self.sessions.open_in(&self.host, self.epoch)
    }
}

struct Inner {
    ssh_bin: String,
    config: Option<PathBuf>,
    /// Channels share a connection.
    shared: bool,
    /// How long ssh may take to log in when it cannot ask anything, and a server to
    /// answer on a channel.
    limit: Duration,
    /// The folder of the sockets, created when first needed.
    sockets: OnceLock<Option<tempfile::TempDir>>,
    hosts: Mutex<HashMap<String, Arc<Host>>>,
    /// Set by `close_all`.
    closed: AtomicBool,
}

struct Host {
    name: String,
    /// The path of its socket; `None` if there is no folder for it.
    socket: OnceLock<Option<String>>,
    number: usize,
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Default)]
struct State {
    /// Goes up with every `close`, which cancels the logins started before it.
    epoch: u64,
    /// A thread is logging in.
    busy: bool,
    /// What the last login came to, for those who waited for it.
    outcome: Option<Result<(), ConnectError>>,
    /// The ssh that `busy` is waiting for.
    login: Weak<Proc>,
    /// Connections still being closed.
    closing: usize,
    channels: Vec<Weak<Proc>>,
    /// How many `ensure` calls wait for another thread.
    #[cfg(test)]
    waiting: usize,
    /// The next login panics when it is done.
    #[cfg(test)]
    crash: bool,
}

impl Host {
    /// Removes a socket that nobody answers on. Not after a `close`: that may
    /// have killed the ssh we asked, and `end_master` needs the socket to reach
    /// a master that is alive.
    fn clear_socket(&self, epoch: u64, path: &Path) {
        let st = self.state.lock().unwrap();
        if st.epoch == epoch {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Ends `State::busy`, also when the login panics: otherwise every later one and
/// `close` would wait for ever.
struct Busy<'a>(&'a Host);

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        // A second panic would end the program.
        let st = self.0.state.lock();
        st.unwrap_or_else(PoisonError::into_inner).busy = false;
        self.0.changed.notify_all();
    }
}

impl Sessions {
    pub fn new(ssh_bin: String, config: Option<PathBuf>) -> Sessions {
        Sessions::with(ssh_bin, config, cfg!(unix), LOGIN_LIMIT)
    }

    /// With another limit than `LOGIN_LIMIT`.
    #[cfg(test)]
    pub fn with_limit(ssh_bin: String, limit: Duration) -> Sessions {
        Sessions::with(ssh_bin, None, cfg!(unix), limit)
    }

    fn with(ssh_bin: String, config: Option<PathBuf>, shared: bool, limit: Duration) -> Sessions {
        Sessions(Arc::new(Inner {
            ssh_bin,
            config,
            shared,
            limit,
            sockets: OnceLock::new(),
            hosts: Mutex::default(),
            closed: AtomicBool::new(false),
        }))
    }

    fn host(&self, name: &str) -> Arc<Host> {
        let mut hosts = self.0.hosts.lock().unwrap();
        let number = hosts.len();
        let host = hosts.entry(name.to_string()).or_insert_with(|| {
            Arc::new(Host {
                name: name.to_string(),
                socket: OnceLock::new(),
                number,
                state: Mutex::default(),
                changed: Condvar::new(),
            })
        });
        host.clone()
    }

    pub fn ticket(&self, host: &str) -> Ticket {
        let host = self.host(host);
        let epoch = host.state.lock().unwrap().epoch;
        Ticket {
            sessions: self.clone(),
            host,
            epoch,
        }
    }

    /// Makes sure that there is a live connection to the host. Blocks for as long
    /// as the login takes; `close` cancels it.
    pub fn ensure(&self, host: &str) -> Result<(), ConnectError> {
        self.ticket(host).ensure()
    }

    /// `ensure`, unless the host was closed since `epoch`.
    fn ensure_in(&self, host: &Host, epoch: u64) -> Result<(), ConnectError> {
        let mut st = host.state.lock().unwrap();
        if st.epoch != epoch {
            return Err(cancelled());
        }
        let mut joined = false;
        while st.busy || st.closing > 0 {
            // A login that is being closed is not worth joining.
            joined = st.closing == 0;
            #[cfg(test)]
            (st.waiting += 1);
            st = host.changed.wait(st).unwrap();
            #[cfg(test)]
            (st.waiting -= 1);
            if st.epoch != epoch {
                return Err(cancelled());
            }
        }
        if joined && let Some(outcome) = &st.outcome {
            return outcome.clone();
        }
        st.busy = true;
        // Whoever waits must not take the last one for this one's if it panics.
        st.outcome = None;
        drop(st);
        let busy = Busy(host);

        let mut outcome = self.0.log_in(host, epoch);
        #[cfg(test)]
        if std::mem::take(&mut host.state.lock().unwrap().crash) {
            panic!("a bug");
        }
        let mut st = host.state.lock().unwrap();
        if st.epoch != epoch {
            outcome = Err(cancelled());
        }
        st.outcome = Some(outcome.clone());
        drop(st);
        drop(busy);
        outcome
    }

    /// The command that logs in with questions on the terminal and leaves the
    /// connection in the background. For use after `ensure` said `NeedsTerminal`.
    pub fn login_argv(&self, host: &str) -> Vec<String> {
        let host = self.host(host);
        let socket = self.0.socket(&host).unwrap_or("none");
        let mut argv = vec![self.0.ssh_bin.clone()];
        argv.extend(self.0.login_args(&host.name, socket, false));
        argv
    }

    /// Opens a channel over the connection made by `ensure`. Blocks until the
    /// server answers; `close` cancels it.
    pub fn open(&self, host: &str) -> Result<Opened, ConnectError> {
        self.ticket(host).open()
    }

    /// `open`, unless the host was closed since `epoch`.
    fn open_in(&self, host: &Host, epoch: u64) -> Result<Opened, ConnectError> {
        let socket = self.0.shared.then(|| self.0.socket(host)).flatten();
        let args = self.0.channel_args(&host.name, socket);
        let mut cmd = background(&self.0.ssh_bin, &args);
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped());
        let proc = {
            let mut st = host.state.lock().unwrap();
            self.0.check_open()?;
            if st.epoch != epoch {
                return Err(cancelled());
            }
            let proc = self.0.spawn(&mut cmd)?;
            st.channels.retain(|c| c.strong_count() > 0);
            st.channels.push(Arc::downgrade(&proc));
            proc
        };
        let (r, w) = proc.streams();
        let watch = Watch::over(&proc, self.0.limit);
        let client = Client::new(Box::new(r), Box::new(w));
        if watch.has_killed() {
            return Err(self.0.no_answer());
        }
        let e = match client {
            Ok(client) => {
                let proc = Arc::downgrade(&proc);
                let kill = KillHandle::new(move || kill(&proc));
                return Ok(Opened { client, kill });
            }
            Err(e) => e,
        };
        if !matches!(e, FsError::Disconnected(_)) {
            // The server did answer, and this says what is wrong with that.
            return Err(ConnectError::Failed(e.to_string()));
        }
        proc.wait(Some(GRACE));
        proc.kill();
        let stderr = proc.stderr();
        if stderr.trim().is_empty() {
            return Err(ConnectError::Failed(e.to_string()));
        }
        let reason = self.0.reason(&stderr);
        if reason == ConnectError::NeedsTerminal && socket.is_some_and(|s| Path::new(s).exists()) {
            // With a live master the text is not about the login, and a login in
            // the terminal has nothing to add. A dead one has to be cleared away
            // first, or that login would not become a master.
            self.ensure_in(host, epoch)?;
            return Err(ConnectError::Failed(last_line(&stderr)));
        }
        Err(reason)
    }

    /// Ends the host's connection with its channels and cancels a login in
    /// progress. Returns at once; the rest happens in the background.
    pub fn close(&self, host: &str) {
        let Some(host) = self.0.hosts.lock().unwrap().get(host).cloned() else {
            return;
        };
        {
            let mut st = host.state.lock().unwrap();
            st.epoch += 1;
            st.closing += 1;
            kill(&st.login);
            for channel in st.channels.drain(..) {
                kill(&channel);
            }
            host.changed.notify_all();
        }
        let inner = self.0.clone();
        std::thread::spawn(move || {
            let st = host.state.lock().unwrap();
            // A login killed too late may have left a master behind.
            drop(host.changed.wait_while(st, |st| st.busy).unwrap());
            inner.end_master(&host);
            host.state.lock().unwrap().closing -= 1;
            host.changed.notify_all();
        });
    }

    /// Closes everything for good, before sshelf exits. Waits for the connections
    /// to end, but not longer than a few seconds.
    pub fn close_all(&self) {
        self.0.closed.store(true, Ordering::SeqCst);
        let hosts: Vec<_> = self.0.hosts.lock().unwrap().values().cloned().collect();
        for host in &hosts {
            self.close(&host.name);
        }
        let deadline = Instant::now() + CLOSE_LIMIT;
        for host in &hosts {
            let left = deadline.saturating_duration_since(Instant::now());
            let st = host.state.lock().unwrap();
            let closing = |st: &mut State| st.closing > 0;
            drop(host.changed.wait_timeout_while(st, left, closing).unwrap());
        }
        if let Some(Some(dir)) = self.0.sockets.get() {
            let _ = std::fs::remove_dir_all(dir.path());
        }
    }
}

impl Inner {
    fn check_open(&self) -> Result<(), ConnectError> {
        match self.closed.load(Ordering::SeqCst) {
            true => Err(cancelled()),
            false => Ok(()),
        }
    }

    fn socket<'a>(&self, host: &'a Host) -> Option<&'a str> {
        let path = host.socket.get_or_init(|| {
            let roots = [
                std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from),
                Some(std::env::temp_dir()),
                Some("/tmp".into()),
            ];
            let dir = self
                .sockets
                .get_or_init(|| socket_dir(roots.into_iter().flatten()));
            let path = dir.as_ref()?.path().join(host.number.to_string());
            path.to_str().map(str::to_string)
        });
        path.as_deref()
    }

    /// `-F`, then `args`, then what every ssh here is given.
    fn args(&self, args: &[&str], batch: bool) -> Vec<String> {
        let mut all = Vec::new();
        if let Some(config) = &self.config {
            all.extend(["-F".to_string(), config.to_string_lossy().into_owned()]);
        }
        all.extend(args.iter().map(|a| a.to_string()));
        let common = [
            // Its ports may be taken, by a session in another window for one.
            "ClearAllForwardings=yes",
            "RemoteCommand=none",
            "RequestTTY=no",
            "ServerAliveInterval=15",
            "ServerAliveCountMax=3",
        ];
        // With `LogLevel QUIET` in the config we would not learn why it failed.
        let quiet = ["BatchMode=yes", "LogLevel=INFO"];
        let quiet = quiet.into_iter().filter(|_| batch);
        for option in common.into_iter().chain(quiet) {
            all.extend(["-o".to_string(), option.to_string()]);
        }
        all
    }

    fn login_args(&self, host: &str, socket: &str, batch: bool) -> Vec<String> {
        let own = ["-M", "-N", "-o", "ControlPersist=60", "-S", socket];
        let mut args = self.args(&own, batch);
        args.extend(["--", host].map(String::from));
        args
    }

    fn channel_args(&self, host: &str, socket: Option<&str>) -> Vec<String> {
        let mut own = vec!["-o", "ControlMaster=no"];
        if let Some(socket) = socket {
            own.extend(["-S", socket]);
        }
        let mut args = self.args(&own, true);
        args.extend(["-T", "-s", "--", host, "sftp"].map(String::from));
        args
    }

    /// Sends a command to the master.
    fn control_args(&self, host: &str, socket: &str, command: &str) -> Vec<String> {
        let mut args = self.args(&["-S", socket, "-O", command], true);
        args.extend(["--", host].map(String::from));
        args
    }

    fn spawn(&self, cmd: &mut Command) -> Result<Arc<Proc>, ConnectError> {
        match Proc::spawn(cmd) {
            Ok(proc) => Ok(Arc::new(proc)),
            Err(e) => Err(ConnectError::Failed(format!("{}: {e}", self.ssh_bin))),
        }
    }

    /// Runs ssh as a part of the login of `epoch`. The inner error is what it
    /// said when it failed.
    fn run(
        &self,
        host: &Host,
        epoch: u64,
        args: &[String],
        limit: Option<Duration>,
    ) -> Result<Result<(), String>, ConnectError> {
        let proc = {
            let mut st = host.state.lock().unwrap();
            self.check_open()?;
            if st.epoch != epoch {
                return Err(cancelled());
            }
            let proc = self.spawn(&mut background(&self.ssh_bin, args))?;
            st.login = Arc::downgrade(&proc);
            proc
        };
        let status = proc.wait(limit);
        if status.is_some_and(|s| s.success()) {
            return Ok(Ok(()));
        }
        proc.kill();
        let stderr = proc.stderr();
        Ok(Err(match status {
            _ if !stderr.trim().is_empty() => stderr,
            Some(status) => format!("ssh: {status}"),
            None => "ssh: no answer".into(),
        }))
    }

    fn no_answer(&self) -> ConnectError {
        ConnectError::Failed(tr!(fm_no_answer, self.limit.as_secs()))
    }

    /// Checks the connection and logs in if there is none.
    fn log_in(&self, host: &Host, epoch: u64) -> Result<(), ConnectError> {
        let deadline = Instant::now() + self.limit;
        // All of them together have to be done by then.
        let run = |args: &[String]| {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.run(host, epoch, args, Some(left))? {
                Err(_) if Instant::now() >= deadline => Err(self.no_answer()),
                result => Ok(result),
            }
        };
        if !self.shared {
            let probe = self.channel_args(&host.name, None);
            let result = run(&probe)?;
            return result.map_err(|stderr| self.reason(&stderr));
        }
        let Some(socket) = self.socket(host) else {
            return Err(ConnectError::Failed(
                "cannot create a folder for the ssh control socket".into(),
            ));
        };
        let path = PathBuf::from(socket);
        if path.exists() {
            let check = self.control_args(&host.name, socket, "check");
            if self.run(host, epoch, &check, Some(CONTROL_LIMIT))?.is_ok() {
                return Ok(());
            }
            // Left by a dead master. With it in place ssh would not become one.
            host.clear_socket(epoch, &path);
        }
        let login = self.login_args(&host.name, socket, true);
        let mut result = run(&login)?;
        // With ControlPersist ssh discards what the ssh of a ProxyJump says, and
        // that may be the reason. A channel of its own lets it through.
        if matches!(&result, Err(stderr) if stderr.contains(PROXIED)) {
            let probe = self.channel_args(&host.name, Some("none"));
            result = match run(&probe)? {
                Ok(()) => run(&login)?,
                refused => refused,
            };
        }
        // A socket that is there now is not ours: ssh makes one only after a login. It
        // can be the one of a login in the terminal.
        result.map_err(|stderr| self.reason(&stderr))
    }

    /// `classify`, except that a login in the terminal is of no use to channels
    /// that do not share it.
    fn reason(&self, stderr: &str) -> ConnectError {
        match classify(stderr) {
            ConnectError::NeedsTerminal if !self.shared => ConnectError::Failed(last_line(stderr)),
            e => e,
        }
    }

    fn end_master(&self, host: &Host) {
        let Some(Some(socket)) = host.socket.get() else {
            return;
        };
        let path = PathBuf::from(socket);
        if !path.exists() {
            return;
        }
        let exit = self.control_args(&host.name, socket, "exit");
        if let Ok(proc) = self.spawn(&mut background(&self.ssh_bin, &exit))
            && proc.wait(Some(CONTROL_LIMIT)).is_some_and(|s| s.success())
        {
            // It answers first and then removes the socket. Should it do that
            // later, it could remove the socket of the next master.
            let deadline = Instant::now() + CONTROL_LIMIT;
            while path.exists() && Instant::now() < deadline {
                std::thread::sleep(POLL);
            }
        }
        let _ = std::fs::remove_file(&path);
    }
}

/// How ssh names the other end when it talks through another program.
const PROXIED: &str = "UNKNOWN port 65535";

fn classify(stderr: &str) -> ConnectError {
    let asks = ["Permission denied", "Host key verification failed"];
    match asks.iter().any(|a| stderr.contains(a)) {
        true => ConnectError::NeedsTerminal,
        false => ConnectError::Failed(last_line(stderr)),
    }
}

/// The last line with something to say. That the proxy hung up is only worth
/// showing when the proxy itself gave no reason.
fn last_line(stderr: &str) -> String {
    let lines = || stderr.lines().map(str::trim).filter(|l| !l.is_empty());
    let line = lines().rfind(|l| !l.contains(PROXIED));
    line.or(lines().next_back()).unwrap_or_default().to_string()
}

/// A folder that only we can enter, in the first suitable one of `roots`.
fn socket_dir(roots: impl IntoIterator<Item = PathBuf>) -> Option<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix("sshelf-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    roots.into_iter().find_map(|root| {
        let longest = root.join("sshelf-XXXXXX").join("99999");
        // ssh expands `%h` and `${VAR}` in the path.
        let plain = |s: &str| s.len() <= MAX_SOCKET_PATH && !s.contains(['%', '$']);
        let suitable = root.is_absolute() && longest.to_str().is_some_and(plain);
        suitable.then(|| builder.tempdir_in(root).ok()).flatten()
    })
}

/// An ssh that can neither ask on the terminal nor get a Ctrl+C from it.
fn background(ssh_bin: &str, args: &[String]) -> Command {
    let mut cmd = Command::new(ssh_bin);
    cmd.args(args)
        // BatchMode does not reach the ssh that ProxyJump starts.
        .env("SSH_ASKPASS_REQUIRE", "force")
        .env("SSH_ASKPASS", "/bin/false")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    cmd
}

/// A background ssh. Killed and reaped when dropped.
struct Proc {
    child: Mutex<Child>,
    stderr: Arc<Stderr>,
}

/// Kills an ssh if this is not dropped in time.
struct Watch {
    late: Arc<AtomicBool>,
    _done: Sender<()>,
}

impl Watch {
    fn over(proc: &Arc<Proc>, limit: Duration) -> Watch {
        let (done, dropped) = channel();
        let late = Arc::new(AtomicBool::new(false));
        let (proc, flag) = (Arc::downgrade(proc), late.clone());
        std::thread::spawn(move || {
            if dropped.recv_timeout(limit) == Err(RecvTimeoutError::Timeout) {
                flag.store(true, Ordering::SeqCst);
                kill(&proc);
            }
        });
        Watch { late, _done: done }
    }

    fn has_killed(&self) -> bool {
        self.late.load(Ordering::SeqCst)
    }
}

/// Kills an ssh that may be gone already.
fn kill(proc: &Weak<Proc>) {
    if let Some(proc) = proc.upgrade() {
        proc.kill();
    }
}

impl Proc {
    /// Expects a `background` command.
    fn spawn(cmd: &mut Command) -> io::Result<Proc> {
        let mut child = cmd.spawn()?;
        let stderr = Arc::new(Stderr::default());
        if let Some(from) = child.stderr.take() {
            let to = stderr.clone();
            std::thread::spawn(move || to.collect(from));
        }
        let child = Mutex::new(child);
        Ok(Proc { child, stderr })
    }

    /// Its stdout and stdin. The process lives as long as one of them does.
    fn streams(self: &Arc<Proc>) -> (Stream<ChildStdout>, Stream<ChildStdin>) {
        let mut child = self.child.lock().unwrap();
        let pipes = (child.stdout.take(), child.stdin.take());
        let (Some(stdout), Some(stdin)) = pipes else {
            unreachable!("`open` asks for pipes and takes them once");
        };
        let (r, w) = (self.clone(), self.clone());
        (
            Stream {
                pipe: stdout,
                _proc: r,
            },
            Stream {
                pipe: stdin,
                _proc: w,
            },
        )
    }

    /// Does not wait for the process to end.
    fn kill(&self) {
        let mut child = self.child.lock().unwrap();
        // Once reaped, the number may belong to another process.
        if !matches!(child.try_wait(), Ok(None)) {
            return;
        }
        // The group includes the ssh that ProxyJump starts.
        #[cfg(unix)]
        // SAFETY: plain system call. The process is not reaped, so the group,
        // which `background` made it the leader of, is still ours.
        unsafe {
            libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL);
        }
        let _ = child.kill();
    }

    /// Waits for the process to end. `None` if it did not within `limit`, or if
    /// its status is lost: with SIGCHLD ignored, which we may have inherited, the
    /// system reaps it by itself.
    fn wait(&self, limit: Option<Duration>) -> Option<ExitStatus> {
        let start = Instant::now();
        loop {
            // Locked only for a moment, so that `kill` gets its turn.
            match self.child.lock().unwrap().try_wait() {
                Ok(None) => {}
                ended => return ended.ok().flatten(),
            }
            if limit.is_some_and(|l| start.elapsed() >= l) {
                return None;
            }
            std::thread::sleep(POLL);
        }
    }

    /// The end of what the process, which has ended, wrote to stderr.
    fn stderr(&self) -> String {
        let text = self.stderr.text.lock().unwrap();
        // Not forever: something it started may still hold the pipe.
        let open = |t: &mut Text| !t.complete;
        let ended = self.stderr.ended.wait_timeout_while(text, GRACE, open);
        let (text, _) = ended.unwrap();
        String::from_utf8_lossy(&text.bytes).into_owned()
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        self.kill();
        if let Ok(child) = self.child.get_mut() {
            let _ = child.wait();
        }
    }
}

#[derive(Default)]
struct Stderr {
    text: Mutex<Text>,
    ended: Condvar,
}

#[derive(Default)]
struct Text {
    bytes: Vec<u8>,
    complete: bool,
}

impl Stderr {
    /// Reads to the end, or ssh would block on a full pipe.
    fn collect(&self, mut from: ChildStderr) {
        let mut buf = [0; 1024];
        while let Ok(n @ 1..) = from.read(&mut buf) {
            let mut text = self.text.lock().unwrap();
            text.bytes.extend_from_slice(&buf[..n]);
            let excess = text.bytes.len().saturating_sub(MAX_STDERR);
            text.bytes.drain(..excess);
        }
        self.text.lock().unwrap().complete = true;
        self.ended.notify_all();
    }
}

/// One end of a channel. The process ends when both are dropped.
struct Stream<T> {
    pipe: T,
    _proc: Arc<Proc>,
}

impl<T: Read> Read for Stream<T> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.pipe.read(buf)
    }
}

impl<T: Write> Write for Stream<T> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.pipe.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.pipe.flush()
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::files::fs::Fs;
    use crate::files::path::FsPath;
    use std::io::Read;
    use std::net::{TcpListener, TcpStream};
    use std::os::unix::fs::PermissionsExt;
    use std::sync::mpsc;

    const COMMON: [&str; 5] = [
        "ClearAllForwardings=yes",
        "RemoteCommand=none",
        "RequestTTY=no",
        "ServerAliveInterval=15",
        "ServerAliveCountMax=3",
    ];

    /// Leaves no connection behind, even when the test fails.
    struct Closing(Sessions);

    impl Drop for Closing {
        fn drop(&mut self) {
            self.0.close_all();
        }
    }

    fn eventually(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < deadline, "never happened: {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn failure<T>(r: Result<T, ConnectError>) -> ConnectError {
        match r {
            Ok(_) => panic!("succeeded"),
            Err(e) => e,
        }
    }

    fn failed(text: &str) -> ConnectError {
        ConnectError::Failed(text.into())
    }

    fn has_option(args: &[String], option: &str) -> bool {
        args.windows(2).any(|w| w[0] == "-o" && w[1] == option)
    }

    fn with_config() -> Sessions {
        Sessions::new("ssh".into(), Some("/tmp/my config".into()))
    }

    #[test]
    fn login_args() {
        let s = with_config();
        let h = s.host("web-1");
        let sock = s.0.socket(&h).unwrap();
        let background = s.0.login_args("web-1", sock, true);
        let interactive = s.login_argv("web-1");
        assert_eq!(interactive[0], "ssh");
        for args in [&background[..], &interactive[1..]] {
            assert_eq!(args[..2], ["-F", "/tmp/my config"]);
            assert_eq!(args[2..4], ["-M", "-N"]);
            assert!(has_option(args, "ControlPersist=60"));
            assert!(args.windows(2).any(|w| w[0] == "-S" && w[1] == sock));
            for option in COMMON {
                assert!(has_option(args, option), "{option}");
            }
            assert!(args.ends_with(&["--".into(), "web-1".into()]));
        }
        assert!(has_option(&background, "BatchMode=yes"));
        assert!(!interactive.iter().any(|a| a.contains("BatchMode")));
    }

    #[test]
    fn channel_args() {
        let args = with_config().0.channel_args("web-1", Some("/run/x/0"));
        assert_eq!(args[..2], ["-F", "/tmp/my config"]);
        assert!(args.windows(2).any(|w| w == ["-S", "/run/x/0"]));
        assert!(has_option(&args, "ControlMaster=no"));
        assert!(has_option(&args, "BatchMode=yes"));
        for option in COMMON {
            assert!(has_option(&args, option), "{option}");
        }
        assert!(args.contains(&"-T".to_string()));
        assert!(args.contains(&"-s".to_string()));
        assert!(args.ends_with(&["--".into(), "web-1".into(), "sftp".into()]));
    }

    #[test]
    fn socket_path_is_short() {
        let s = with_config();
        let long = s.host(&"h".repeat(200));
        let sock = s.0.socket(&long).unwrap();
        assert!(sock.len() <= 90, "{sock}");
        assert_ne!(Some(sock), s.0.socket(&s.host("other")));
        let dir = Path::new(sock).parent().unwrap();
        let mode = dir.metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    #[test]
    fn socket_path_fits_on_macos() {
        // There it may have 104 bytes with the zero at its end, and ssh adds 17.
        const { assert!(MAX_SOCKET_PATH + 17 < 104) };
        let root = tempfile::tempdir_in("/tmp").unwrap();
        // The folder and the number in it add 14 and 6.
        let with = |len: usize| {
            let name = "d".repeat(len - 20 - root.path().as_os_str().len() - 1);
            let path = root.path().join(name);
            std::fs::create_dir(&path).unwrap();
            path
        };
        assert!(socket_dir([with(87)]).is_none());
        assert!(socket_dir([with(86)]).is_some());
    }

    #[test]
    fn unsuitable_socket_folders_are_passed_over() {
        let root = tempfile::tempdir().unwrap();
        let long = root.path().join("d".repeat(90));
        let percent = root.path().join("%h");
        std::fs::create_dir(&long).unwrap();
        std::fs::create_dir(&percent).unwrap();
        let missing = root.path().join("missing");
        let good = tempfile::tempdir_in("/tmp").unwrap();
        let roots = [long, percent, missing, good.path().into()];
        let dir = socket_dir(roots).unwrap();
        assert_eq!(dir.path().parent(), Some(good.path()));
    }

    #[test]
    fn classify_login_errors() {
        for text in [
            "u@h: Permission denied (publickey).\n",
            "No ED25519 host key is known for h.\r\nHost key verification failed.\r\n",
        ] {
            assert_eq!(classify(text), ConnectError::NeedsTerminal);
        }
        let refused = "ssh: connect to host h port 22: Connection refused";
        assert_eq!(classify(&format!("note\n{refused}\r\n\n")), failed(refused));
        // The jump host's own words say more than what the target makes of them.
        let jump = format!("{refused}\nConnection closed by UNKNOWN port 65535\n");
        assert_eq!(classify(&jump), failed(refused));
    }

    #[test]
    fn background_env() {
        let cmd = background("ssh", &[]);
        let env = |name: &str| {
            let found = cmd.get_envs().find(|(k, _)| *k == name);
            found.and_then(|(_, v)| v)
        };
        assert_eq!(env("SSH_ASKPASS_REQUIRE"), Some("force".as_ref()));
        assert_eq!(env("SSH_ASKPASS"), Some("/bin/false".as_ref()));
    }

    #[test]
    fn kill_handle_from_a_closure() {
        let (tx, rx) = mpsc::channel();
        let handle = KillHandle::new(move || tx.send(()).unwrap());
        handle.clone().kill();
        assert!(rx.try_recv().is_ok());
    }

    /// Sessions whose ssh is a shell script; `$DIR` is the test's folder.
    fn fake_ssh(script: &str) -> (tempfile::TempDir, Closing) {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("ssh");
        let text = format!("#!/bin/sh\nDIR='{}'\n{script}\n", dir.path().display());
        // Written by another process: if a test running at the same time forks
        // while we have the file open, it cannot be executed ("text file busy").
        let written = Command::new("sh")
            .args(["-c", r#"printf %s "$1" > "$2" && chmod +x "$2""#, "sh"])
            .arg(text)
            .arg(&bin)
            .status();
        assert!(written.unwrap().success());
        let s = Sessions::new(bin.to_str().unwrap().into(), None);
        (dir, Closing(s))
    }

    /// Answers INIT like a server without extensions, then says nothing.
    const HANDSHAKE: &str = r"echo $$ > $DIR/pid; printf '\000\000\000\005\002\000\000\000\003'";

    fn pid_in(dir: &Path) -> i32 {
        let text = std::fs::read_to_string(dir.join("pid")).unwrap();
        text.trim().parse().unwrap()
    }

    /// Also true for a zombie.
    fn exists(pid: i32) -> bool {
        // SAFETY: signal 0 only checks the process.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    #[test]
    fn dropping_the_client_ends_ssh() {
        let (dir, s) = fake_ssh(&format!("{HANDSHAKE}; exec sleep 60"));
        let opened = s.0.open("h").unwrap();
        let pid = pid_in(dir.path());
        assert!(exists(pid));
        let t = Instant::now();
        drop(opened.client);
        assert!(t.elapsed() < Duration::from_secs(2));
        assert!(!exists(pid));
        opened.kill.kill(); // nothing left to kill
    }

    #[test]
    fn kill_unblocks_a_read() {
        // `sleep` is a child of the script here: the whole group has to go.
        let (_dir, s) = fake_ssh(&format!("{HANDSHAKE}; sleep 60; true"));
        for close in [false, true] {
            let mut opened = s.0.open("h").unwrap();
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || tx.send(opened.client.realpath(&FsPath(b".".into()))));
            assert!(rx.recv_timeout(Duration::from_millis(50)).is_err());
            match close {
                true => s.0.close("h"),
                false => opened.kill.kill(),
            }
            let answer = rx.recv_timeout(Duration::from_secs(5)).unwrap();
            assert!(answer.is_err());
        }
    }

    #[test]
    fn handshake_errors_carry_stderr() {
        let (_dir, s) = fake_ssh("echo 'subsystem request failed on channel 0' >&2; exit 1");
        let e = failure(s.0.open("h"));
        assert_eq!(e, failed("subsystem request failed on channel 0"));

        let (_dir, s) = fake_ssh("echo 'u@h: Permission denied (publickey).' >&2; exit 255");
        assert_eq!(failure(s.0.open("h")), ConnectError::NeedsTerminal);

        let (_dir, s) = fake_ssh("echo 'Welcome to this server'; exec sleep 60");
        let ConnectError::Failed(why) = failure(s.0.open("h")) else {
            panic!("needs no terminal");
        };
        assert!(why.contains("Welcome to this server"), "{why}");
    }

    #[test]
    fn stderr_is_bounded() {
        let (_dir, s) = fake_ssh("head -c 1000000 /dev/zero >&2; echo >&2; echo end >&2; exit 1");
        assert_eq!(failure(s.0.open("h")), failed("end"));
        let mut cmd = background("sh", &["-c".into(), "head -c 1000000 /dev/zero >&2".into()]);
        let proc = Proc::spawn(&mut cmd).unwrap();
        assert!(proc.wait(Some(Duration::from_secs(5))).is_some());
        assert_eq!(proc.stderr().len(), MAX_STDERR);
    }

    /// Finds the argument of `-S`.
    const FIND_SOCKET: &str = r#"prev=; for a; do [ "$prev" = -S ] && sock=$a; prev=$a; done"#;

    fn socket(s: &Sessions) -> PathBuf {
        PathBuf::from(s.0.socket(&s.host("h")).unwrap())
    }

    #[test]
    fn a_cancelled_login_still_ends_the_master() {
        // The master detached, but the ssh that started it lingers.
        let login = "*) touch $sock $DIR/started; exec sleep 60;;";
        // There is a master, but the check is slow.
        let check = "*'-O check'*) touch $DIR/started; exec sleep 60;;";
        for (branch, connected) in [(login, false), (check, true)] {
            let (dir, s) = fake_ssh(&format!(
                "{FIND_SOCKET}; case \"$*\" in \
                 *'-O exit'*) touch $DIR/exited; rm $sock;; {branch} esac"
            ));
            if connected {
                std::fs::write(socket(&s.0), "").unwrap();
            }
            let sessions = s.0.clone();
            let login = std::thread::spawn(move || sessions.ensure("h"));
            eventually("ssh runs", || dir.path().join("started").exists());
            s.0.close("h");
            assert_eq!(login.join().unwrap(), Err(cancelled()));
            eventually("the master is told to exit", || {
                dir.path().join("exited").exists()
            });
            eventually("the socket goes away", || !socket(&s.0).exists());
        }
    }

    #[test]
    fn refused_channel_with_and_without_a_master() {
        let denied = "u@h: Permission denied (password).";
        for (check, expected) in [(1, ConnectError::NeedsTerminal), (0, failed(denied))] {
            let (_dir, s) = fake_ssh(&format!(
                "case \"$*\" in *'-O check'*) exit {check};; *'-O exit'*) exit 1;; esac; \
                 echo '{denied}' >&2; exit 255"
            ));
            std::fs::write(socket(&s.0), "").unwrap();
            assert_eq!(failure(s.0.open("h")), expected);
            // A stale one would keep the terminal login from becoming a master.
            assert_eq!(socket(&s.0).exists(), check == 0);
        }
    }

    /// The user logs in on the terminal while a login in the background is failing.
    #[test]
    fn failing_login_leaves_the_socket_of_another() {
        for words in ["Permission denied (password).", "Connection refused"] {
            let (_dir, s) = fake_ssh(&format!(
                "{FIND_SOCKET}; case \"$*\" in *'-O check'*) exit 0;; *'-O exit'*) rm $sock;; \
                 *) echo terminal > $sock; echo '{words}' >&2; exit 255;; esac"
            ));
            assert!(s.0.ensure("h").is_err());
            let path = socket(&s.0);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "terminal\n");
            // And that connection is the one in use now.
            assert_eq!(s.0.ensure("h"), Ok(()));
        }
    }

    #[test]
    fn login_after_a_crash() {
        let (dir, s) = fake_ssh("touch $DIR/started; while ! [ -e $DIR/go ]; do sleep 0.01; done");
        s.0.host("h").state.lock().unwrap().crash = true;
        let sessions = s.0.clone();
        let crashing = std::thread::spawn(move || sessions.ensure("h"));
        eventually("ssh runs", || dir.path().join("started").exists());
        // One that waits for it, and one that comes later.
        let (tx, rx) = mpsc::channel();
        let (sessions, first) = (s.0.clone(), tx.clone());
        std::thread::spawn(move || first.send(sessions.ensure("h")));
        eventually("it waits", || {
            s.0.host("h").state.lock().unwrap().waiting == 1
        });
        std::fs::write(dir.path().join("go"), "").unwrap();
        assert!(crashing.join().is_err());
        let sessions = s.0.clone();
        std::thread::spawn(move || tx.send(sessions.ensure("h")));
        for _ in 0..2 {
            assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(Ok(())));
        }
    }

    /// One host must not hold up the queue for ever.
    #[test]
    fn silent_ssh_is_given_up() {
        let (dir, s) = fake_ssh("echo $$ > $DIR/pid; exec sleep 60");
        let limit = Duration::from_millis(300);
        for shared in [true, false] {
            let bin = s.0.0.ssh_bin.clone();
            let s = Closing(Sessions::with(bin, None, shared, limit));
            for open in [false, true] {
                let sessions = s.0.clone();
                let (tx, rx) = mpsc::channel();
                std::thread::spawn(move || {
                    let result = match open {
                        true => sessions.open("h").map(drop),
                        false => sessions.ensure("h"),
                    };
                    let _ = tx.send(result);
                });
                let result = rx.recv_timeout(Duration::from_secs(5));
                let why = match result.expect("it is still waiting") {
                    Err(ConnectError::Failed(why)) => why,
                    other => panic!("{other:?}"),
                };
                assert!(why.contains("did not answer"), "{why}");
                let pid = pid_in(dir.path());
                eventually("ssh is gone", || !exists(pid));
            }
        }
    }

    #[test]
    fn wait_ends_when_the_status_is_lost() {
        let proc = Proc::spawn(&mut background("true", &[])).unwrap();
        let pid = proc.child.lock().unwrap().id() as libc::pid_t;
        // SAFETY: the pid is of the child started above.
        assert_eq!(unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) }, pid);
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || tx.send(proc.wait(None)));
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(None));
    }

    #[test]
    fn missing_ssh() {
        let s = Closing(Sessions::new("/nonexistent/ssh".into(), None));
        for e in [failure(s.0.ensure("h")), failure(s.0.open("h"))] {
            let ConnectError::Failed(why) = e else {
                panic!("needs no terminal");
            };
            assert!(why.starts_with("/nonexistent/ssh: "), "{why}");
        }
    }

    #[test]
    fn simultaneous_logins_are_one() {
        // Waits for `go`, then fails.
        let (dir, s) = fake_ssh(
            "echo x >> $DIR/logins; while ! [ -e $DIR/go ]; do sleep 0.01; done; \
             echo 'u@h: Permission denied (publickey).' >&2; exit 255",
        );
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let s = s.0.clone();
                std::thread::spawn(move || s.ensure("h"))
            })
            .collect();
        eventually("everyone waits", || {
            s.0.host("h").state.lock().unwrap().waiting == 3
        });
        std::fs::write(dir.path().join("go"), "").unwrap();
        for t in threads {
            assert_eq!(t.join().unwrap(), Err(ConnectError::NeedsTerminal));
        }
        let logins = std::fs::read_to_string(dir.path().join("logins")).unwrap();
        assert_eq!(logins.lines().count(), 1);
    }

    #[test]
    fn without_a_shared_connection() {
        let refuse = "echo \"$@\" >> $DIR/args; \
                      echo 'u@h: Permission denied (password).' >&2; exit 255";
        let (dir, s) = fake_ssh(refuse);
        let direct = Closing(Sessions::with(
            s.0.0.ssh_bin.clone(),
            None,
            false,
            LOGIN_LIMIT,
        ));
        let refused = failed("u@h: Permission denied (password).");
        assert_eq!(failure(direct.0.ensure("h")), refused);
        assert_eq!(failure(direct.0.open("h")), refused);
        let args = std::fs::read_to_string(dir.path().join("args")).unwrap();
        assert!(args.lines().all(|l| l.ends_with(" -T -s -- h sftp")));
        assert!(!args.contains("-S"));
    }

    #[test]
    fn nothing_opens_after_close_all() {
        let (dir, s) = fake_ssh("touch $DIR/ran");
        s.0.close_all();
        assert!(s.0.ensure("h").is_err());
        assert!(s.0.open("h").is_err());
        assert!(!dir.path().join("ran").exists());
    }

    #[test]
    fn a_ticket_ends_with_close() {
        let (dir, s) = fake_ssh("touch $DIR/ran; exec sleep 60");
        let ticket = s.0.ticket("h");
        s.0.close("h");
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(ticket.ensure());
            let _ = tx.send(ticket.open().map(drop));
        });
        for _ in 0..2 {
            let result = rx.recv_timeout(Duration::from_secs(5));
            assert_eq!(result, Ok(Err(cancelled())));
        }
        assert!(!dir.path().join("ran").exists());
        // A new one is good again, until the next `close`.
        let ticket = s.0.ticket("h");
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || tx.send(ticket.ensure()));
        eventually("ssh runs", || dir.path().join("ran").exists());
        s.0.close("h");
        let result = rx.recv_timeout(Duration::from_secs(5));
        assert_eq!(result, Ok(Err(cancelled())));
    }

    fn installed(program: &str) -> bool {
        let found = Path::new(program).exists();
        if !found {
            println!("skipped: {program} not found");
        }
        found
    }

    #[test]
    fn close_cancels_a_login() {
        if !installed("/usr/bin/ssh") {
            return;
        }
        // Accepts connections and never says a word.
        let silent = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = silent.local_addr().unwrap().port();
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config");
        let text = format!(
            "Host *\n HostName 127.0.0.1\n Port {port}\n IdentityAgent none\n IdentityFile none\n\
             UserKnownHostsFile /dev/null\n GlobalKnownHostsFile /dev/null\n\
             Host far\n ProxyJump near\n"
        );
        std::fs::write(&config, text).unwrap();
        let s = Closing(Sessions::new("/usr/bin/ssh".into(), Some(config)));
        for host in ["near", "far"] {
            let (tx, rx) = mpsc::channel();
            let sessions = s.0.clone();
            std::thread::spawn(move || tx.send(sessions.ensure(host)));
            silent.set_nonblocking(true).unwrap();
            let mut link = None;
            eventually("ssh connects", || {
                link = silent.accept().ok();
                link.is_some()
            });
            s.0.close(host);
            let result = rx.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(result, Err(cancelled()));
            // With `far` this end belongs to the ssh that ProxyJump started.
            let (mut link, _) = link.unwrap();
            link.set_nonblocking(false).unwrap();
            link.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut said = Vec::new();
            link.read_to_end(&mut said).unwrap();
        }
    }

    /// An sshd on 127.0.0.1, stopped when dropped.
    struct Sshd {
        child: Child,
        port: u16,
    }

    impl Sshd {
        fn start(dir: &Path, name: &str, authorized: &Path) -> Sshd {
            let free = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = free.local_addr().unwrap().port();
            drop(free);
            let config = dir.join(name);
            let text = format!(
                "Port {port}\nListenAddress 127.0.0.1\nHostKey {}\nAuthorizedKeysFile {}\n\
                 PidFile none\nStrictModes no\nUsePAM no\nSubsystem sftp internal-sftp\n",
                dir.join("host_key").display(),
                authorized.display(),
            );
            std::fs::write(&config, text).unwrap();
            let child = Command::new("/usr/bin/sshd")
                .arg("-D")
                .arg("-f")
                .arg(&config)
                .arg("-E")
                .arg(dir.join(format!("{name}.log")))
                .spawn()
                .unwrap();
            let sshd = Sshd { child, port };
            eventually("sshd listens", || {
                TcpStream::connect(("127.0.0.1", port)).is_ok()
            });
            sshd
        }

        /// To the processes that serve the connections: children of sshd and
        /// their children.
        fn signal_connections(&self, signal: &str) {
            let mut parents = self.child.id().to_string();
            for _ in 0..2 {
                let found = Command::new("pgrep").args(["-d,", "-P", &parents]).output();
                parents = String::from_utf8(found.unwrap().stdout).unwrap();
                parents.truncate(parents.trim_end().len());
                let sent = Command::new("kill")
                    .arg(signal)
                    .args(parents.split(','))
                    .status();
                assert!(sent.unwrap().success());
            }
        }
    }

    impl Drop for Sshd {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    #[test]
    #[ignore = "starts sshd"]
    fn real_sshd() {
        if !installed("/usr/bin/sshd") {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        for key in ["host_key", "good", "bad"] {
            let made = Command::new("ssh-keygen")
                .args(["-q", "-t", "ed25519", "-N", "", "-f"])
                .arg(dir.join(key))
                .status();
            assert!(made.unwrap().success());
        }
        std::fs::write(dir.join("nobody"), "").unwrap();
        let sshd = Sshd::start(dir, "sshd", &dir.join("good.pub"));
        let strict = Sshd::start(dir, "strict", &dir.join("nobody"));
        // Taken, so that a forward which is not cleared fails.
        let taken = TcpListener::bind("127.0.0.1:0").unwrap();
        let config = dir.join("config");
        let text = format!(
            "Host wrong\n IdentityFile {dir}/bad\n\
             Host stranger\n UserKnownHostsFile /dev/null\n StrictHostKeyChecking yes\n\
             Host jump\n Port {strict}\n\
             Host behind\n ProxyJump jump\n\
             Host through\n ProxyJump web\n\
             Host quiet\n IdentityFile {dir}/bad\n LogLevel QUIET\n\
             Host web jump behind through stranger\n IdentityFile {dir}/good\n\
             Host *\n HostName 127.0.0.1\n Port {port}\n\
             IdentitiesOnly yes\n IdentityAgent none\n UserKnownHostsFile {dir}/known\n\
             GlobalKnownHostsFile /dev/null\n StrictHostKeyChecking no\n\
             Host web\n RemoteCommand echo hello\n RequestTTY yes\n\
             ExitOnForwardFailure yes\n LocalForward {taken} 127.0.0.1:1\n",
            dir = dir.display(),
            strict = strict.port,
            port = sshd.port,
            taken = taken.local_addr().unwrap().port(),
        );
        std::fs::write(&config, text).unwrap();
        let s = Closing(Sessions::new("ssh".into(), Some(config)));
        let s = &s.0;
        let socket = |host: &str| PathBuf::from(s.0.socket(&s.host(host)).unwrap());
        let list = |client: &mut Client| {
            let path = dir.to_str().unwrap().as_bytes().to_vec();
            let entries = client.list(&FsPath(path)).unwrap();
            assert!(entries.iter().any(|e| e.name == b"good.pub"));
        };

        s.ensure("web").unwrap();
        assert!(socket("web").exists());
        s.ensure("web").unwrap();
        let mut one = s.open("web").unwrap();
        let mut two = s.open("web").unwrap();
        list(&mut one.client);
        list(&mut two.client);
        // Ending one channel leaves the connection and the other channel.
        one.kill.kill();
        // The master has the pipes too and closes them a moment later.
        eventually("the channel ends", || {
            one.client.list(&FsPath(b"/".into())).is_err()
        });
        list(&mut two.client);

        // Over a link that hangs, killing the channel still ends a blocked read.
        let Opened { mut client, kill } = s.open("web").unwrap();
        sshd.signal_connections("-STOP");
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || tx.send(client.list(&FsPath(b"/".into())).is_err()));
        let early = rx.recv_timeout(Duration::from_millis(200));
        kill.kill();
        let late = rx.recv_timeout(Duration::from_secs(5));
        // Before any assertion: stopped processes would outlive the test.
        sshd.signal_connections("-CONT");
        assert!(early.is_err());
        assert_eq!(late, Ok(true));
        list(&mut two.client);

        // The master dies and leaves its socket behind.
        let check = Command::new("ssh")
            .args(s.0.control_args("web", socket("web").to_str().unwrap(), "check"))
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&check.stderr).into_owned();
        let pid = said.split("pid=").nth(1).unwrap();
        let pid: i32 = pid.split(')').next().unwrap().parse().unwrap();
        // SAFETY: the pid is of the master started above.
        unsafe { libc::kill(pid, libc::SIGKILL) };
        assert!(two.client.list(&FsPath(b"/".into())).is_err());
        assert!(socket("web").exists());
        s.ensure("web").unwrap();
        list(&mut s.open("web").unwrap().client);

        let t = Instant::now();
        s.close("web");
        assert!(t.elapsed() < Duration::from_millis(500));
        eventually("the socket goes away", || !socket("web").exists());
        // Right after closing, a login waits for the old connection to end.
        s.ensure("web").unwrap();
        s.close("web");
        s.ensure("web").unwrap();
        list(&mut s.open("web").unwrap().client);

        s.ensure("through").unwrap();
        list(&mut s.open("through").unwrap().client);

        for host in ["wrong", "stranger", "quiet", "behind"] {
            let t = Instant::now();
            assert_eq!(s.ensure(host), Err(ConnectError::NeedsTerminal), "{host}");
            assert!(t.elapsed() < Duration::from_secs(10), "{host}");
            assert!(!socket(host).exists());
        }

        // Without a shared connection.
        let direct = Closing(Sessions::with(
            "ssh".into(),
            s.0.config.clone(),
            false,
            LOGIN_LIMIT,
        ));
        direct.0.ensure("web").unwrap();
        list(&mut direct.0.open("web").unwrap().client);

        let folder = socket("web").parent().unwrap().to_path_buf();
        s.close_all();
        assert!(!folder.exists());
    }
}
