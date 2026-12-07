//! Backups before every write: a one-time `<file>.sshelf-original` next to
//! the file, plus the last few snapshots in the state directory.

use anyhow::Result;
use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub const KEEP: usize = 10;

pub fn backup(path: &Path, dir: &Path) -> Result<()> {
    if !path.exists() {
        return Ok(());
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "config".into());

    let original = path.with_file_name(format!("{name}.sshelf-original"));
    if !original.exists() {
        // Best effort: the config dir may not be writable for this.
        let _ = fs::copy(path, &original);
    }

    fs::create_dir_all(dir)?;
    // Disambiguate files with the same name in different directories.
    let tag = format!("{name}-{:08x}", hash(&path.to_string_lossy()));
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    fs::copy(path, dir.join(format!("{tag}.{ts}.bak")))?;

    let mut olds: Vec<_> = fs::read_dir(dir)?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with(&format!("{tag}.")))
        })
        .collect();
    olds.sort();
    while olds.len() > KEEP {
        let _ = fs::remove_file(olds.remove(0));
    }
    Ok(())
}

fn hash(s: &str) -> u32 {
    // FNV-1a, stable across runs.
    s.bytes().fold(0x811c9dc5u32, |h, b| {
        (h ^ b as u32).wrapping_mul(0x01000193)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_original_and_rotates() {
        let d = tempfile::tempdir().unwrap();
        let cfg = d.path().join("config");
        let bk = d.path().join("bk");
        fs::write(&cfg, "v0").unwrap();
        for i in 1..=13 {
            backup(&cfg, &bk).unwrap();
            fs::write(&cfg, format!("v{i}")).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(
            fs::read_to_string(d.path().join("config.sshelf-original")).unwrap(),
            "v0"
        );
        assert_eq!(fs::read_dir(&bk).unwrap().count(), KEEP);
    }
}
