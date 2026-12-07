pub mod edit;
pub mod load;
pub mod parse;

pub use load::{Config, HostEntry, expand_tilde, home, is_wildcard};

use anyhow::{Context, Result};
use std::fs;
use std::io::Write;
use std::path::Path;

impl Config {
    /// Apply new patterns/options to an existing host; returns the file index.
    pub fn update_host(
        &mut self,
        idx: usize,
        patterns: &[String],
        options: &edit::Options,
    ) -> usize {
        let h = &self.hosts[idx];
        let (fi, header) = (h.file, h.header);
        edit::update_block(&mut self.files[fi], header, patterns, options);
        fi
    }

    /// Add a host to the root file; returns the file index.
    pub fn add_host(&mut self, patterns: &[String], options: &edit::Options) -> usize {
        edit::insert_host(&mut self.files[0], patterns, options);
        0
    }

    pub fn delete_host(&mut self, idx: usize) -> usize {
        let h = &self.hosts[idx];
        let (fi, header) = (h.file, h.header);
        edit::delete_block(&mut self.files[fi], header);
        fi
    }

    /// Write one file atomically, after taking a backup.
    pub fn write_file(&self, fi: usize, backup_dir: &Path) -> Result<()> {
        let file = &self.files[fi];
        crate::backup::backup(&file.path, backup_dir)?;
        atomic_write(&file.path, file.render().as_bytes())
    }
}

/// Write via temp file + rename into the *resolved* path so a symlinked
/// config stays a symlink, and keep the original permissions.
pub fn atomic_write(path: &Path, data: &[u8]) -> Result<()> {
    let target = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let dir = target
        .parent()
        .context("config path has no parent directory")?;
    if !dir.exists() {
        fs::create_dir_all(dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        }
    }
    let perms = fs::metadata(&target).map(|m| m.permissions()).ok();
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(data)?;
    tmp.as_file().sync_all()?;
    match perms {
        Some(p) => fs::set_permissions(tmp.path(), p)?,
        None => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o600))?;
            }
        }
    }
    tmp.persist(&target)
        .with_context(|| format!("cannot write {}", target.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(unix)]
    fn write_through_symlink_keeps_link_and_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real_config");
        let link = dir.path().join("config");
        fs::write(&real, "Host a\n").unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o640)).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let mut cfg = Config::load(&link).unwrap();
        let fi = cfg.add_host(&["b".into()], &[("Port".into(), "2".into())]);
        cfg.write_file(fi, &dir.path().join("backups")).unwrap();

        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::read_to_string(&real).unwrap(),
            "Host a\n\nHost b\n    Port 2\n"
        );
        assert_eq!(
            fs::metadata(&real).unwrap().permissions().mode() & 0o777,
            0o640
        );
        let reloaded = Config::load(&link).unwrap();
        assert_eq!(reloaded.hosts.len(), 2);
    }

    #[test]
    fn edits_go_to_the_defining_file() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        fs::write(d.join("config"), "Include inc\nHost root\n").unwrap();
        fs::write(d.join("inc"), "Host inner\n  User a\n").unwrap();
        let mut cfg = Config::load(&d.join("config")).unwrap();
        let i = cfg.find("inner").unwrap();
        let fi = cfg.update_host(i, &["inner".into()], &[("User".into(), "b".into())]);
        cfg.write_file(fi, &d.join("bk")).unwrap();
        assert_eq!(
            fs::read_to_string(d.join("inc")).unwrap(),
            "Host inner\n  User b\n"
        );
        assert_eq!(
            fs::read_to_string(d.join("config")).unwrap(),
            "Include inc\nHost root\n"
        );
    }
}
