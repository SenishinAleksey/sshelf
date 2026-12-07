//! SSH keys in ~/.ssh: listing for pickers, plus ssh-keygen / ssh-copy-id.

use std::fs;
use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct Key {
    /// Private key path (may not exist if only the .pub is there).
    pub path: PathBuf,
    pub kind: String,
    pub comment: String,
    pub has_private: bool,
}

impl Key {
    pub fn pub_path(&self) -> PathBuf {
        let mut p = self.path.clone().into_os_string();
        p.push(".pub");
        p.into()
    }

    /// `~/.ssh/id_ed25519` style path for writing into a config.
    pub fn display_path(&self) -> String {
        crate::util::tilde(&self.path)
    }
}

pub fn ssh_dir() -> PathBuf {
    crate::sshconfig::home().join(".ssh")
}

pub fn list() -> Vec<Key> {
    let Ok(rd) = fs::read_dir(ssh_dir()) else {
        return Vec::new();
    };
    let mut keys: Vec<Key> = rd
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "pub"))
        .filter_map(|pubp| {
            let text = fs::read_to_string(&pubp).ok()?;
            let mut parts = text.split_whitespace();
            let kind = parts.next()?.to_string();
            parts.next()?; // the key material
            let comment = parts.collect::<Vec<_>>().join(" ");
            let path = pubp.with_extension("");
            Some(Key {
                has_private: path.exists(),
                path,
                kind: kind.trim_start_matches("ssh-").to_string(),
                comment,
            })
        })
        .collect();
    keys.sort_by(|a, b| a.path.cmp(&b.path));
    keys
}
