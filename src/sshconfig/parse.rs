//! Lossless line-based ssh_config representation.
//!
//! Every line keeps its raw text, so a file that is parsed and rendered
//! without edits comes back byte-for-byte identical.

use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LineKind {
    Blank,
    Comment,
    Directive { key: String, value: String },
}

#[derive(Debug, Clone)]
pub struct Line {
    /// Raw text without the trailing `\n` (a `\r` of CRLF files stays here).
    pub raw: String,
    pub kind: LineKind,
}

impl Line {
    pub fn new(raw: String) -> Self {
        let kind = parse_line(&raw);
        Line { raw, kind }
    }

    pub fn is_blank(&self) -> bool {
        self.kind == LineKind::Blank
    }

    pub fn is_comment(&self) -> bool {
        self.kind == LineKind::Comment
    }

    pub fn directive(&self) -> Option<(&str, &str)> {
        match &self.kind {
            LineKind::Directive { key, value } => Some((key, value)),
            _ => None,
        }
    }

    pub fn key_is(&self, name: &str) -> bool {
        self.directive()
            .is_some_and(|(k, _)| k.eq_ignore_ascii_case(name))
    }

    /// Leading whitespace of the raw line.
    pub fn indent(&self) -> &str {
        let trimmed = self.raw.trim_start();
        &self.raw[..self.raw.len() - trimmed.len()]
    }
}

pub fn parse_line(raw: &str) -> LineKind {
    let t = raw.trim_end_matches('\r').trim();
    if t.is_empty() {
        return LineKind::Blank;
    }
    if t.starts_with('#') {
        return LineKind::Comment;
    }
    let end = t
        .find(|c: char| c.is_whitespace() || c == '=')
        .unwrap_or(t.len());
    let key = &t[..end];
    let mut rest = t[end..].trim_start();
    if let Some(r) = rest.strip_prefix('=') {
        rest = r.trim_start();
    }
    LineKind::Directive {
        key: key.to_string(),
        value: rest.trim_end().to_string(),
    }
}

/// Split an argument list the way ssh does: whitespace separated,
/// double quotes group words.
pub fn split_args(value: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut has = false;
    for c in value.chars() {
        match c {
            '"' => {
                in_quotes = !in_quotes;
                has = true;
            }
            c if c.is_whitespace() && !in_quotes => {
                if has {
                    out.push(std::mem::take(&mut cur));
                    has = false;
                }
            }
            c => {
                cur.push(c);
                has = true;
            }
        }
    }
    if has {
        out.push(cur);
    }
    out
}

/// Join args back, quoting those that contain whitespace.
pub fn join_args(args: &[String]) -> String {
    args.iter()
        .map(|a| {
            if a.chars().any(char::is_whitespace) {
                format!("\"{a}\"")
            } else {
                a.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockKind {
    Host,
    Match,
}

/// A `Host`/`Match` section: from its header line up to the next header.
#[derive(Debug, Clone)]
pub struct Block {
    pub header: usize,
    /// Exclusive end: index of the next header or the number of lines.
    pub end: usize,
    pub kind: BlockKind,
    pub args: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct ConfigFile {
    pub path: PathBuf,
    pub lines: Vec<Line>,
    pub trailing_newline: bool,
    pub crlf: bool,
}

impl ConfigFile {
    pub fn parse(path: PathBuf, content: &str) -> Self {
        let crlf = content.contains("\r\n");
        let trailing_newline = content.ends_with('\n');
        let body = if trailing_newline {
            &content[..content.len() - 1]
        } else {
            content
        };
        let lines = if content.is_empty() {
            Vec::new()
        } else {
            body.split('\n').map(|l| Line::new(l.to_string())).collect()
        };
        ConfigFile {
            path,
            lines,
            trailing_newline,
            crlf,
        }
    }

    pub fn empty(path: PathBuf) -> Self {
        ConfigFile {
            path,
            lines: Vec::new(),
            trailing_newline: true,
            crlf: false,
        }
    }

    pub fn render(&self) -> String {
        let mut s = self
            .lines
            .iter()
            .map(|l| l.raw.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        if self.trailing_newline && !self.lines.is_empty() {
            s.push('\n');
        }
        s
    }

    /// Build a line in this file's newline style.
    pub fn make_line(&self, text: String) -> Line {
        if self.crlf {
            Line::new(text + "\r")
        } else {
            Line::new(text)
        }
    }

    pub fn blocks(&self) -> Vec<Block> {
        let mut blocks: Vec<Block> = Vec::new();
        for (i, line) in self.lines.iter().enumerate() {
            let kind = if line.key_is("host") {
                BlockKind::Host
            } else if line.key_is("match") {
                BlockKind::Match
            } else {
                continue;
            };
            if let Some(prev) = blocks.last_mut() {
                prev.end = i;
            }
            let args = split_args(line.directive().map(|(_, v)| v).unwrap_or(""));
            blocks.push(Block {
                header: i,
                end: self.lines.len(),
                kind,
                args,
            });
        }
        blocks
    }

    pub fn block_at(&self, header: usize) -> Option<Block> {
        self.blocks().into_iter().find(|b| b.header == header)
    }

    /// Index of the last directive line of a block (the header if it has none).
    pub fn last_directive(&self, b: &Block) -> usize {
        (b.header..b.end)
            .rev()
            .find(|&i| self.lines[i].directive().is_some())
            .unwrap_or(b.header)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_key_value_forms() {
        assert_eq!(
            parse_line("  HostName=example.com"),
            LineKind::Directive {
                key: "HostName".into(),
                value: "example.com".into()
            }
        );
        assert_eq!(
            parse_line("ProxyCommand  ssh -W %h:%p jump  "),
            LineKind::Directive {
                key: "ProxyCommand".into(),
                value: "ssh -W %h:%p jump".into()
            }
        );
        assert_eq!(
            parse_line("Port = 2222\r"),
            LineKind::Directive {
                key: "Port".into(),
                value: "2222".into()
            }
        );
        assert_eq!(parse_line("   # hi"), LineKind::Comment);
        assert_eq!(parse_line("  \t"), LineKind::Blank);
    }

    #[test]
    fn splits_quoted_args() {
        assert_eq!(
            split_args(r#"a "b c" !d"#),
            vec!["a".to_string(), "b c".into(), "!d".into()]
        );
        assert_eq!(join_args(&["a".into(), "b c".into()]), r#"a "b c""#);
    }

    #[test]
    fn roundtrip_is_lossless() {
        for content in [
            "",
            "\n",
            "Host a\n  HostName b\n",
            "Host a\r\n\tHostName=b\r\n",
            "# c\n\nHost  x   y\nUser u",
            "Host *\n    ServerAliveInterval 60\n\n\n",
        ] {
            let f = ConfigFile::parse("x".into(), content);
            assert_eq!(f.render(), content);
        }
    }

    #[test]
    fn finds_blocks() {
        let f = ConfigFile::parse(
            "x".into(),
            "User g\nHost a\n  Port 1\n\n# about b\nMatch host b\n  User z\n",
        );
        let b = f.blocks();
        assert_eq!(b.len(), 2);
        assert_eq!((b[0].header, b[0].end), (1, 5));
        assert_eq!(f.last_directive(&b[0]), 2);
        assert_eq!(b[1].kind, BlockKind::Match);
        assert_eq!(b[1].args, vec!["host".to_string(), "b".into()]);
    }
}
