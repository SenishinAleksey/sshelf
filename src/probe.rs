//! Background work: `ssh -G` (effective settings) and reachability checks,
//! on a small thread pool so the UI never blocks.

use std::collections::VecDeque;
use std::net::{TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const WORKERS: usize = 8;

#[derive(Debug, Clone)]
pub struct Effective {
    /// Everything `ssh -G` reports, in its order.
    pub values: Vec<(String, String)>,
    /// Values that come from other blocks (`Host *`, patterns, Match) rather
    /// than the host's own block or ssh defaults.
    pub inherited: Vec<(String, String)>,
}

impl Effective {
    pub fn get(&self, key: &str) -> Option<&str> {
        self.values
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    pub fn proxied(&self) -> bool {
        self.get("proxyjump").is_some_and(|v| v != "none")
            || self.get("proxycommand").is_some_and(|v| v != "none")
    }
}

#[derive(Debug, Clone)]
pub enum Ping {
    Checking,
    Up(Duration),
    Down(String),
    /// Behind ProxyJump/ProxyCommand: a TCP check would be meaningless.
    Proxied,
}

pub enum BgMsg {
    Effective(String, Result<Effective, String>),
    Ping(String, Ping),
}

#[derive(Clone)]
pub struct ProbeCtx {
    pub ssh_bin: String,
    pub config: Option<PathBuf>,
    pub timeout: Duration,
}

pub struct Job {
    pub name: String,
    /// Explicit option keys of the host's own block (lowercase).
    pub own_keys: Vec<String>,
    pub ping: bool,
    /// Also check proxied hosts by really connecting (BatchMode).
    pub deep: bool,
}

type Queue = Arc<(Mutex<VecDeque<Job>>, Condvar)>;

pub struct Pool {
    queue: Queue,
}

impl Pool {
    pub fn new(ctx: ProbeCtx, tx: Sender<BgMsg>) -> Pool {
        let queue: Queue = Arc::new((Mutex::new(VecDeque::new()), Condvar::new()));
        for _ in 0..WORKERS {
            let q = queue.clone();
            let tx = tx.clone();
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                loop {
                    let job = {
                        let (lock, cv) = &*q;
                        let mut g = lock.lock().unwrap();
                        loop {
                            if let Some(j) = g.pop_front() {
                                break j;
                            }
                            g = cv.wait(g).unwrap();
                        }
                    };
                    if !run_job(&ctx, job, &tx) {
                        return;
                    }
                }
            });
        }
        Pool { queue }
    }

    pub fn submit(&self, job: Job) {
        let (lock, cv) = &*self.queue;
        lock.lock().unwrap().push_back(job);
        cv.notify_one();
    }
}

/// Returns false when the UI side is gone.
fn run_job(ctx: &ProbeCtx, job: Job, tx: &Sender<BgMsg>) -> bool {
    let eff = effective(ctx, &job.name, &job.own_keys);
    let ping = job.ping.then(|| match &eff {
        Ok(e) if e.proxied() && job.deep => deep_check(ctx, &job.name),
        Ok(e) if e.proxied() => Ping::Proxied,
        Ok(e) => tcp_ping(
            e.get("hostname").unwrap_or(&job.name),
            e.get("port").and_then(|p| p.parse().ok()).unwrap_or(22),
            ctx.timeout,
        ),
        Err(err) => Ping::Down(err.clone()),
    });
    if tx.send(BgMsg::Effective(job.name.clone(), eff)).is_err() {
        return false;
    }
    if let Some(p) = ping {
        return tx.send(BgMsg::Ping(job.name, p)).is_ok();
    }
    true
}

fn ssh_g(
    ctx: &ProbeCtx,
    name: &str,
    config: Option<&str>,
) -> Result<Vec<(String, String)>, String> {
    let mut cmd = Command::new(&ctx.ssh_bin);
    cmd.arg("-G");
    match (config, &ctx.config) {
        (Some(c), _) => {
            cmd.args(["-F", c]);
        }
        (None, Some(c)) => {
            cmd.arg("-F").arg(c);
        }
        _ => {}
    }
    cmd.arg("--").arg(name);
    let out = cmd
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("{}: {e}", ctx.ssh_bin))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(err.lines().next().unwrap_or("ssh -G failed").to_string());
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            let (k, v) = l.split_once(' ')?;
            Some((k.to_string(), v.to_string()))
        })
        .collect())
}

fn effective(ctx: &ProbeCtx, name: &str, own_keys: &[String]) -> Result<Effective, String> {
    let values = ssh_g(ctx, name, None)?;
    let baseline = ssh_g(ctx, name, Some("/dev/null")).unwrap_or_default();
    let mut base = baseline.clone();
    let inherited = values
        .iter()
        .filter(|(k, v)| {
            if own_keys.iter().any(|o| o == k) {
                return false;
            }
            // Multiset difference against the defaults.
            if let Some(i) = base.iter().position(|(bk, bv)| bk == k && bv == v) {
                base.remove(i);
                return false;
            }
            true
        })
        .cloned()
        .collect();
    Ok(Effective { values, inherited })
}

pub fn tcp_ping(host: &str, port: u16, timeout: Duration) -> Ping {
    let addrs = match (host, port).to_socket_addrs() {
        Ok(a) => a.collect::<Vec<_>>(),
        Err(e) => return Ping::Down(format!("resolve: {e}")),
    };
    let mut last = String::from("no address");
    for addr in addrs {
        let t = Instant::now();
        match TcpStream::connect_timeout(&addr, timeout) {
            Ok(_) => return Ping::Up(t.elapsed()),
            Err(e) => last = e.to_string(),
        }
    }
    Ping::Down(last)
}

fn deep_check(ctx: &ProbeCtx, name: &str) -> Ping {
    let mut cmd = Command::new(&ctx.ssh_bin);
    if let Some(c) = &ctx.config {
        cmd.arg("-F").arg(c);
    }
    let secs = ctx.timeout.as_secs().max(3).to_string();
    cmd.args([
        "-o",
        "BatchMode=yes",
        "-o",
        &format!("ConnectTimeout={secs}"),
        "--",
        name,
        "true",
    ]);
    let t = Instant::now();
    match cmd.stdin(Stdio::null()).stdout(Stdio::null()).output() {
        Ok(out) => {
            let err = String::from_utf8_lossy(&out.stderr);
            if out.status.success() || err.contains("Permission denied") {
                Ping::Up(t.elapsed())
            } else {
                Ping::Down(err.lines().last().unwrap_or("unreachable").to_string())
            }
        }
        Err(e) => Ping::Down(e.to_string()),
    }
}
