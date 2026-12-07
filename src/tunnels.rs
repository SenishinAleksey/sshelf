//! Background port forwards: `ssh -N` child processes we can list and stop.

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Instant;

pub struct Tunnel {
    pub host: String,
    pub spec: String,
    pub child: Child,
    pub started: Instant,
    pub log: Arc<Mutex<Vec<String>>>,
    pub exited: Option<ExitStatus>,
}

impl Tunnel {
    pub fn running(&self) -> bool {
        self.exited.is_none()
    }
    pub fn last_log(&self) -> String {
        self.log.lock().unwrap().last().cloned().unwrap_or_default()
    }
}

#[derive(Default)]
pub struct Tunnels {
    pub list: Vec<Tunnel>,
    next_id: usize,
}

/// Parse "L 8080:localhost:80", "-R 9000:localhost:9000", "D 1080",
/// "8080:host:80" (local) or "1080" (dynamic) into ssh arguments.
pub fn parse_spec(s: &str) -> Result<(String, String), String> {
    let s = s.trim();
    if matches!(
        s.trim_start_matches('-').to_ascii_uppercase().as_str(),
        "" | "L" | "R" | "D"
    ) {
        return Err("empty forward spec".into());
    }
    let (flag, rest) = match s.split_once(char::is_whitespace) {
        Some((f, r)) if matches!(f.trim_start_matches('-'), "L" | "R" | "D" | "l" | "r" | "d") => (
            f.trim_start_matches('-').to_ascii_uppercase(),
            r.trim().to_string(),
        ),
        _ => {
            if s.chars().all(|c| c.is_ascii_digit()) {
                ("D".to_string(), s.to_string())
            } else {
                ("L".to_string(), s.to_string())
            }
        }
    };
    if rest.is_empty() {
        return Err("empty forward spec".into());
    }
    // Config syntax "8080 host:80" -> command line "8080:host:80".
    let rest = rest.split_whitespace().collect::<Vec<_>>().join(":");
    Ok((format!("-{flag}"), rest))
}

impl Tunnels {
    pub fn start(
        &mut self,
        ssh_bin: &str,
        config: Option<&Path>,
        host: &str,
        forwards: &[(String, String)],
    ) -> Result<usize, String> {
        let mut cmd = Command::new(ssh_bin);
        if let Some(c) = config {
            cmd.arg("-F").arg(c);
        }
        cmd.args([
            "-N",
            "-o",
            "ExitOnForwardFailure=yes",
            "-o",
            "BatchMode=yes",
        ]);
        for (flag, spec) in forwards {
            cmd.arg(flag).arg(spec);
        }
        cmd.arg("--").arg(host);
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("{ssh_bin}: {e}"))?;
        let log = Arc::new(Mutex::new(Vec::new()));
        if let Some(err) = child.stderr.take() {
            let log = log.clone();
            std::thread::spawn(move || {
                for line in BufReader::new(err).lines().map_while(Result::ok) {
                    let mut l = log.lock().unwrap();
                    l.push(line);
                    if l.len() > 200 {
                        l.remove(0);
                    }
                }
            });
        }
        let spec = if forwards.is_empty() {
            tr!(configured_forwards).to_string()
        } else {
            forwards
                .iter()
                .map(|(f, s)| format!("{f} {s}"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        self.next_id += 1;
        self.list.push(Tunnel {
            host: host.to_string(),
            spec,
            child,
            started: Instant::now(),
            log,
            exited: None,
        });
        Ok(self.next_id)
    }

    /// Reap finished tunnels; returns those that just exited.
    pub fn poll(&mut self) -> Vec<(String, String)> {
        let mut done = Vec::new();
        for t in &mut self.list {
            if t.exited.is_none()
                && let Ok(Some(st)) = t.child.try_wait()
            {
                t.exited = Some(st);
                // Give the stderr reader a moment to collect the reason.
                std::thread::sleep(std::time::Duration::from_millis(30));
                done.push((t.host.clone(), t.last_log()));
            }
        }
        done
    }

    pub fn running(&self) -> usize {
        self.list.iter().filter(|t| t.running()).count()
    }

    pub fn stop(&mut self, idx: usize) {
        if let Some(t) = self.list.get_mut(idx) {
            if t.running() {
                let _ = t.child.kill();
                t.exited = t.child.wait().ok();
            } else {
                self.list.remove(idx);
            }
        }
    }

    pub fn stop_all(&mut self) {
        for t in &mut self.list {
            if t.running() {
                let _ = t.child.kill();
                let _ = t.child.wait();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::parse_spec;

    #[test]
    fn specs() {
        assert_eq!(
            parse_spec("L 8080 localhost:80").unwrap(),
            ("-L".into(), "8080:localhost:80".into())
        );
        assert_eq!(
            parse_spec("-r 9:a:9").unwrap(),
            ("-R".into(), "9:a:9".into())
        );
        assert_eq!(parse_spec("1080").unwrap(), ("-D".into(), "1080".into()));
        assert_eq!(
            parse_spec("5432:db:5432").unwrap(),
            ("-L".into(), "5432:db:5432".into())
        );
        assert!(parse_spec("L ").is_err());
    }
}
