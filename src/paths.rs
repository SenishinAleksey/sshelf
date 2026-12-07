//! XDG locations: config.toml in the config dir, metadata in the data dir,
//! backups and logs in the state dir.

use directories::ProjectDirs;
use std::path::PathBuf;

pub struct Paths {
    pub settings: PathBuf,
    pub meta: PathBuf,
    pub backups: PathBuf,
    /// Extra or overriding translations: `<code>.toml`.
    pub locales: PathBuf,
}

impl Paths {
    pub fn new() -> Paths {
        let fallback = || crate::sshconfig::home().join(".sshelf");
        match ProjectDirs::from("", "", "sshelf") {
            Some(p) => {
                let state = p
                    .state_dir()
                    .map(|s| s.to_path_buf())
                    .unwrap_or_else(|| p.data_local_dir().to_path_buf());
                Paths {
                    settings: p.config_dir().join("config.toml"),
                    meta: p.data_dir().join("meta.json"),
                    backups: state.join("backups"),
                    locales: p.config_dir().join("locales"),
                }
            }
            None => Paths {
                settings: fallback().join("config.toml"),
                meta: fallback().join("meta.json"),
                backups: fallback().join("backups"),
                locales: fallback().join("locales"),
            },
        }
    }
}
