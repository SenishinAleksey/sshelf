//! Byte paths and file names, the same for the local and the server side.

/// A `/`-separated path. Names need not be UTF-8; Windows local paths are
/// normalised to `/`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FsPath(pub Vec<u8>);

impl FsPath {
    pub fn join(&self, name: &[u8]) -> FsPath {
        let mut path = self.0.clone();
        if !path.is_empty() && !path.ends_with(b"/") {
            path.push(b'/');
        }
        path.extend_from_slice(name);
        FsPath(path)
    }

    /// `None` for a root (`/`, `C:/`) and for a bare relative name.
    pub fn parent(&self) -> Option<FsPath> {
        let path = self.trimmed();
        if is_root(path) {
            return None;
        }
        let slash = path.iter().rposition(|&b| b == b'/')?;
        // The slash is part of a root: `/a` -> `/`, `C:/a` -> `C:/`.
        let end = if is_root(&path[..=slash]) {
            slash + 1
        } else {
            slash
        };
        Some(FsPath(path[..end].to_vec()))
    }

    /// The last component; empty for a root.
    pub fn file_name(&self) -> &[u8] {
        let path = self.trimmed();
        if is_root(path) {
            return b"";
        }
        path.rsplit(|&b| b == b'/').next().unwrap_or(path)
    }

    /// The path itself and all folders it is in, except for a root.
    pub fn with_parents(&self) -> impl Iterator<Item = &[u8]> {
        let path = self.trimmed();
        let slashes = (1..path.len()).filter(|&i| path[i] == b'/');
        slashes.chain([path.len()]).map(|end| &path[..end])
    }

    pub fn display(&self) -> String {
        display_name(&self.0)
    }

    /// Without trailing slashes, except the one that makes a root.
    fn trimmed(&self) -> &[u8] {
        let mut path = &self.0[..];
        while path.ends_with(b"/") && !is_root(path) {
            path = &path[..path.len() - 1];
        }
        path
    }
}

fn is_root(path: &[u8]) -> bool {
    match path {
        b"/" => true,
        [drive, b':', b'/'] => drive.is_ascii_alphabetic(),
        // A Windows share (`//server/share`) has nothing browsable above it.
        [b'/', b'/', share @ ..] if cfg!(windows) => {
            share
                .split(|&b| b == b'/')
                .filter(|c| !c.is_empty())
                .count()
                <= 2
        }
        _ => false,
    }
}

/// A name that is safe to draw: a file name must not control the terminal or
/// reorder the text around it.
pub fn display_name(name: &[u8]) -> String {
    String::from_utf8_lossy(name)
        .chars()
        .map(|c| match c {
            '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' => '\u{fffd}',
            '\u{2066}'..='\u{2069}' => '\u{fffd}',
            c if c.is_control() => '\u{fffd}',
            c => c,
        })
        .collect()
}

/// A single path component that names an entry of its folder.
pub fn valid_name(name: &[u8]) -> bool {
    !matches!(name, b"" | b"." | b"..") && !name.iter().any(|&b| b == b'/' || b == 0)
}

/// `valid_name` for a file about to be created on this machine.
pub fn valid_local_name(name: &[u8]) -> bool {
    #[cfg(windows)]
    let ok = valid_windows_name(name);
    #[cfg(not(windows))]
    let ok = true;
    ok && valid_name(name)
}

/// The extra rules of Windows, where such a name either fails or silently means
/// something else (a drive, a stream, a device, another file).
#[cfg(any(windows, test))]
fn valid_windows_name(name: &[u8]) -> bool {
    let Ok(name) = std::str::from_utf8(name) else {
        return false;
    };
    if name.ends_with(['.', ' ']) || name.chars().any(|c| c < ' ' || "<>:\"/\\|?*".contains(c)) {
        return false;
    }
    let stem = name.split('.').next().unwrap_or(name).trim_end_matches(' ');
    let stem = stem.to_ascii_uppercase();
    if matches!(&*stem, "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$") {
        return false;
    }
    let port = stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"));
    !port.is_some_and(|n| {
        let mut chars = n.chars();
        matches!(chars.next(), Some('1'..='9' | '¹' | '²' | '³')) && chars.next().is_none()
    })
}

/// `name (n).ext`; a leading dot is not an extension.
pub fn numbered(name: &[u8], n: u32) -> Vec<u8> {
    let dot = name.iter().rposition(|&b| b == b'.').filter(|&i| i > 0);
    let (stem, ext) = name.split_at(dot.unwrap_or(name.len()));
    [stem, format!(" ({n})").as_bytes(), ext].concat()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> FsPath {
        FsPath(s.as_bytes().to_vec())
    }

    #[test]
    fn numbered_goes_before_the_extension() {
        assert_eq!(numbered(b"a.tar", 1), b"a (1).tar");
        assert_eq!(numbered(b".env", 2), b".env (2)");
        assert_eq!(numbered(b"dir", 1), b"dir (1)");
        assert_eq!(numbered(b".a.txt", 3), b".a (3).txt");
        assert_eq!(numbered(b"\xff.log", 10), b"\xff (10).log");
    }

    #[test]
    fn display_name_hides_control_characters() {
        assert_eq!(display_name(b"a\x1b[2Jb"), "a�[2Jb");
        assert_eq!(display_name("a\u{202e}b".as_bytes()), "a�b");
        assert_eq!(display_name("a\u{9b}\u{2067}\u{200f}b".as_bytes()), "a���b");
        assert_eq!(display_name(b"a\n\x7f\xffb"), "a���b");
        assert_eq!(display_name("файл 1.txt".as_bytes()), "файл 1.txt");
        assert_eq!(p("/a/b\rc").display(), "/a/b�c");
    }

    #[test]
    fn valid_name_is_one_component() {
        assert!(
            !valid_name(b"..") && !valid_name(b"a/b") && !valid_name(b"a\0") && !valid_name(b"")
        );
        assert!(!valid_name(b"."));
        assert!(valid_name(b"...") && valid_name(b".env") && valid_name(b"\xff"));
        assert!(!valid_local_name(b".."));
        assert!(valid_local_name(b"notes.md"));
    }

    #[test]
    fn windows_names() {
        for bad in [
            &b"a:b"[..],
            b"a\\b",
            b"a*",
            b"a?",
            b"a\"b",
            b"<a",
            b"a>",
            b"a|b",
            b"a\x01",
            b"a.",
            b"a ",
            b"con",
            b"NUL.txt",
            b"Com1",
            b"lpt9.log",
            b"aux .c",
            "COM¹".as_bytes(),
            b"CONIN$",
            b"\xff",
        ] {
            assert!(!valid_windows_name(bad), "{}", display_name(bad));
        }
        for good in [&b"a.b"[..], b"console", b"com", b"com10", b".env", b" a"] {
            assert!(valid_windows_name(good), "{}", display_name(good));
        }
    }

    #[cfg(unix)]
    #[test]
    fn windows_rules_apply_only_on_windows() {
        assert!(valid_local_name(b"a:b") && valid_local_name(b"nul") && valid_local_name(b"\xff"));
    }

    #[test]
    fn join_and_parent() {
        assert_eq!(p("/").join(b"a"), p("/a"));
        assert_eq!(p("/a").join(b"b"), p("/a/b"));
        assert_eq!(p("C:/").join(b"a"), p("C:/a"));
        assert!(p("/").parent().is_none());
        assert!(p("C:/").parent().is_none());
        assert_eq!(p("/a").parent(), Some(p("/")));
        assert_eq!(p("/a/b/").parent(), Some(p("/a")));
        assert_eq!(p("C:/a").parent(), Some(p("C:/")));
        assert_eq!(p("C:/a/b").parent(), Some(p("C:/a")));
        assert!(p("a").parent().is_none());
    }

    #[test]
    fn with_parents_goes_by_whole_names() {
        let all = |s: &str| {
            let path = p(s);
            let texts = path.with_parents().map(|b| String::from_utf8(b.to_vec()));
            texts.collect::<Result<Vec<_>, _>>().unwrap()
        };
        assert_eq!(all("/a/bc/d"), ["/a", "/a/bc", "/a/bc/d"]);
        assert_eq!(all("/a/bc/"), ["/a", "/a/bc"]);
        assert_eq!(all("C:/a"), ["C:", "C:/a"]);
    }

    #[test]
    fn file_name_is_the_last_component() {
        assert_eq!(p("/a/b.txt").file_name(), b"b.txt");
        assert_eq!(p("/a/b/").file_name(), b"b");
        assert_eq!(p("a").file_name(), b"a");
        assert_eq!(p("/").file_name(), b"");
        assert_eq!(p("C:/").file_name(), b"");
    }
}
