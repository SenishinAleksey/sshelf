//! Loading a config tree: the root file plus everything it `Include`s.

use super::parse::{BlockKind, ConfigFile, split_args};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

const MAX_DEPTH: usize = 16;

#[derive(Debug, Clone)]
pub struct HostEntry {
    /// Index into `Config::files`.
    pub file: usize,
    /// Header line index inside that file.
    pub header: usize,
    pub kind: BlockKind,
    pub patterns: Vec<String>,
    pub options: Vec<(String, String)>,
    /// An earlier entry defines the same name; ssh will use that one first.
    pub shadowed_by: Option<usize>,
}

impl HostEntry {
    /// The name used to connect: the first pattern without wildcards.
    pub fn name(&self) -> String {
        if self.kind == BlockKind::Match {
            return format!("Match {}", self.patterns.join(" "));
        }
        self.patterns
            .iter()
            .find(|p| !is_wildcard(p))
            .cloned()
            .unwrap_or_else(|| self.patterns.join(" "))
    }

    /// Other concrete names of the same block (`Host web web.prod`).
    pub fn aliases(&self) -> Vec<String> {
        let name = self.name();
        self.patterns
            .iter()
            .filter(|p| !is_wildcard(p) && **p != name)
            .cloned()
            .collect()
    }

    /// Wildcard / negated / Match entries apply to other hosts and are not
    /// connectable on their own.
    pub fn is_pattern(&self) -> bool {
        self.kind == BlockKind::Match || self.patterns.iter().all(|p| is_wildcard(p))
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.options
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.as_str())
    }

    pub fn get_all(&self, key: &str) -> Vec<&str> {
        self.options
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.as_str())
            .collect()
    }
}

pub fn is_wildcard(p: &str) -> bool {
    p.contains(['*', '?']) || p.starts_with('!')
}

#[derive(Debug, Clone)]
pub struct Config {
    pub files: Vec<ConfigFile>,
    pub hosts: Vec<HostEntry>,
    pub warnings: Vec<String>,
}

impl Config {
    pub fn load(root: &Path) -> anyhow::Result<Config> {
        let mut cfg = Config {
            files: Vec::new(),
            hosts: Vec::new(),
            warnings: Vec::new(),
        };
        let base = root.parent().map(Path::to_path_buf).unwrap_or_default();
        let mut visited = HashSet::new();
        if root.exists() {
            cfg.load_file(root, &base, 0, &mut visited)?;
        } else {
            cfg.files.push(ConfigFile::empty(root.to_path_buf()));
        }
        cfg.mark_shadowed();
        Ok(cfg)
    }

    fn load_file(
        &mut self,
        path: &Path,
        base: &Path,
        depth: usize,
        visited: &mut HashSet<PathBuf>,
    ) -> anyhow::Result<()> {
        let canon = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        if !visited.insert(canon) {
            self.warnings
                .push(format!("Include cycle skipped: {}", path.display()));
            return Ok(());
        }
        let content = fs::read_to_string(path)
            .map_err(|e| anyhow::anyhow!("cannot read {}: {e}", path.display()))?;
        let file = ConfigFile::parse(path.to_path_buf(), &content);
        let blocks = file.blocks();
        let idx = self.files.len();
        self.files.push(file);

        // Walk lines in order so hosts from included files land exactly where
        // ssh would see them.
        let n = self.files[idx].lines.len();
        for i in 0..n {
            let line = &self.files[idx].lines[i];
            if let Some(b) = blocks.iter().find(|b| b.header == i) {
                let file = &self.files[idx];
                let options = (b.header + 1..b.end)
                    .filter_map(|j| file.lines[j].directive())
                    .filter(|(k, _)| !k.eq_ignore_ascii_case("include"))
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect();
                self.hosts.push(HostEntry {
                    file: idx,
                    header: i,
                    kind: b.kind,
                    patterns: b.args.clone(),
                    options,
                    shadowed_by: None,
                });
            } else if line.key_is("include") {
                let value = line
                    .directive()
                    .map(|(_, v)| v.to_string())
                    .unwrap_or_default();
                if depth >= MAX_DEPTH {
                    self.warnings.push(format!("Include too deep: {value}"));
                    continue;
                }
                for arg in split_args(&value) {
                    for p in expand_include(&arg, base) {
                        if let Err(e) = self.load_file(&p, base, depth + 1, visited) {
                            self.warnings.push(e.to_string());
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn mark_shadowed(&mut self) {
        for i in 0..self.hosts.len() {
            if self.hosts[i].is_pattern() {
                continue;
            }
            let name = self.hosts[i].name();
            self.hosts[i].shadowed_by = (0..i).find(|&j| {
                !self.hosts[j].is_pattern()
                    && self.hosts[j].kind == BlockKind::Host
                    && self.hosts[j].patterns.contains(&name)
            });
        }
    }

    pub fn find(&self, name: &str) -> Option<usize> {
        self.hosts
            .iter()
            .position(|h| !h.is_pattern() && h.name() == name)
    }
}

pub fn expand_tilde(p: &str) -> PathBuf {
    if p == "~" {
        return home();
    }
    if let Some(rest) = p.strip_prefix("~/") {
        return home().join(rest);
    }
    PathBuf::from(p)
}

pub fn home() -> PathBuf {
    directories::BaseDirs::new()
        .map(|b| b.home_dir().to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Resolve an `Include` argument to the existing files it names, sorted the
/// way ssh does (lexical glob order).
fn expand_include(arg: &str, base: &Path) -> Vec<PathBuf> {
    let mut p = expand_tilde(arg);
    if p.is_relative() {
        p = base.join(p);
    }
    let pattern = p.to_string_lossy().to_string();
    let mut out: Vec<PathBuf> = match glob::glob(&pattern) {
        Ok(paths) => paths
            .filter_map(Result::ok)
            .filter(|p| p.is_file())
            .collect(),
        Err(_) => Vec::new(),
    };
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_includes_in_order_and_detects_cycles() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        fs::create_dir(d.join("conf.d")).unwrap();
        fs::write(
            d.join("config"),
            "Host first\n  HostName 1.1.1.1\nInclude conf.d/*.conf\nHost last\n  User x\nInclude config\n",
        )
        .unwrap();
        fs::write(d.join("conf.d/b.conf"), "Host bee\n  Port 2\n").unwrap();
        fs::write(
            d.join("conf.d/a.conf"),
            "Host aye ay\n  Port 1\nHost first\n",
        )
        .unwrap();
        let cfg = Config::load(&d.join("config")).unwrap();
        let names: Vec<_> = cfg.hosts.iter().map(|h| h.name()).collect();
        // `Include` inside the `first` block applies after its header.
        assert_eq!(names, ["first", "aye", "first", "bee", "last"]);
        assert_eq!(cfg.hosts[1].aliases(), ["ay"]);
        assert_eq!(cfg.hosts[2].shadowed_by, Some(0));
        assert!(cfg.files[cfg.hosts[1].file].path.ends_with("a.conf"));
        assert_eq!(cfg.warnings.len(), 1, "{:?}", cfg.warnings);
    }

    #[test]
    fn patterns_are_detected() {
        let cfg_text = "Host *\nHost !bad *.prod\nHost web\nMatch all\n";
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("c"), cfg_text).unwrap();
        let cfg = Config::load(&dir.path().join("c")).unwrap();
        let p: Vec<_> = cfg.hosts.iter().map(|h| h.is_pattern()).collect();
        assert_eq!(p, [true, true, false, true]);
    }
}
