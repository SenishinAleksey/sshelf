//! Import candidates from ~/.ssh/known_hosts (unhashed entries only).

use std::collections::BTreeSet;
use std::fs;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Candidate {
    pub host: String,
    pub port: Option<u16>,
}

impl Candidate {
    pub fn alias(&self) -> String {
        match self.port {
            Some(p) => format!("{}-{p}", self.host),
            None => self.host.clone(),
        }
    }
}

pub fn parse(text: &str) -> Vec<Candidate> {
    let mut out = BTreeSet::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty()
            || line.starts_with('#')
            || line.starts_with('@')
            || line.starts_with('|')
        {
            continue;
        }
        let Some(hosts) = line.split_whitespace().next() else {
            continue;
        };
        // "name,ip" — prefer the first (usually the name the user typed).
        let Some(first) = hosts.split(',').next() else {
            continue;
        };
        if first.starts_with('|') || first.contains(['*', '?', '!']) {
            continue;
        }
        let cand = if let Some(rest) = first.strip_prefix('[') {
            let Some((h, p)) = rest.split_once("]:") else {
                continue;
            };
            Candidate {
                host: h.to_string(),
                port: p.parse().ok().filter(|&p| p != 22),
            }
        } else {
            Candidate {
                host: first.to_string(),
                port: None,
            }
        };
        out.insert(cand);
    }
    out.into_iter().collect()
}

pub fn load() -> Vec<Candidate> {
    let path = crate::sshconfig::home().join(".ssh/known_hosts");
    fs::read_to_string(path)
        .map(|t| parse(&t))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_entries() {
        let t = "github.com,140.82.1.1 ssh-ed25519 AAAA\n|1|hash= ssh-rsa AAA\n[git.local]:2222 ssh-rsa A\n[x]:22 ssh-rsa A\n@cert-authority * ssh-rsa A\n# c\ngithub.com ecdsa-sha2 B\n";
        let c = parse(t);
        assert_eq!(
            c,
            vec![
                Candidate {
                    host: "git.local".into(),
                    port: Some(2222)
                },
                Candidate {
                    host: "github.com".into(),
                    port: None
                },
                Candidate {
                    host: "x".into(),
                    port: None
                },
            ]
        );
        assert_eq!(c[0].alias(), "git.local-2222");
    }
}
