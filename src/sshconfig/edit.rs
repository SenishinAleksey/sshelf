//! Minimal-diff edits of a `ConfigFile`: untouched lines keep their raw text.

use super::parse::{BlockKind, ConfigFile, Line, join_args};

fn editable(l: &Line) -> Option<(&str, &str)> {
    l.directive()
        .filter(|(k, _)| !k.eq_ignore_ascii_case("include"))
}

const DEFAULT_INDENT: &str = "    ";

pub type Options = [(String, String)];

/// Rewrite a Host block in place. Lines whose key and value are unchanged
/// keep their exact text; changed values keep the line's indent and key
/// spelling; new options go after the block's last directive.
pub fn update_block(file: &mut ConfigFile, header: usize, patterns: &[String], options: &Options) {
    let Some(block) = file.block_at(header) else {
        return;
    };
    let last = file.last_directive(&block);
    let indent = (header + 1..=last)
        .map(|i| &file.lines[i])
        .find(|l| l.directive().is_some())
        .map(|l| l.indent().to_string())
        .unwrap_or_else(|| DEFAULT_INDENT.to_string());

    let mut used = vec![false; options.len()];
    // Per line: Some(desired index) when the line maps to an option.
    let mut assigned: Vec<Option<usize>> = vec![None; last + 1 - header];

    // Pass 1: exact matches keep their line verbatim.
    for i in header + 1..=last {
        if let Some((k, v)) = editable(&file.lines[i])
            && let Some(d) = (0..options.len())
                .find(|&d| !used[d] && options[d].0.eq_ignore_ascii_case(k) && options[d].1 == v)
        {
            used[d] = true;
            assigned[i - header] = Some(d);
        }
    }
    // Pass 2: same key, new value.
    for i in header + 1..=last {
        if assigned[i - header].is_some() {
            continue;
        }
        if let Some((k, _)) = editable(&file.lines[i])
            && let Some(d) =
                (0..options.len()).find(|&d| !used[d] && options[d].0.eq_ignore_ascii_case(k))
        {
            used[d] = true;
            assigned[i - header] = Some(d);
        }
    }

    let mut region: Vec<Line> = Vec::new();
    let head = &file.lines[header];
    if block.args != patterns {
        let key = head
            .directive()
            .map(|(k, _)| k.to_string())
            .unwrap_or("Host".into());
        region.push(file.make_line(format!("{}{key} {}", head.indent(), join_args(patterns))));
    } else {
        region.push(head.clone());
    }
    for i in header + 1..=last {
        let line = &file.lines[i];
        match (editable(line), assigned[i - header]) {
            (None, _) => region.push(line.clone()),
            (Some((k, v)), Some(d)) => {
                if options[d].1 == v {
                    region.push(line.clone());
                } else {
                    let text = format!("{}{k} {}", line.indent(), options[d].1);
                    region.push(file.make_line(text));
                }
            }
            (Some(_), None) => {} // removed
        }
    }
    for (d, (k, v)) in options.iter().enumerate() {
        if !used[d] {
            region.push(file.make_line(format!("{indent}{k} {v}")));
        }
    }
    file.lines.splice(header..=last, region);
}

/// Remove a block (header through its last directive) and one now-redundant
/// blank separator line.
pub fn delete_block(file: &mut ConfigFile, header: usize) {
    let Some(block) = file.block_at(header) else {
        return;
    };
    let last = file.last_directive(&block);
    file.lines.drain(header..=last);
    let prev_blank = header == 0 || file.lines[header - 1].is_blank();
    if header < file.lines.len() && file.lines[header].is_blank() && prev_blank {
        file.lines.remove(header);
    } else if header == file.lines.len() && header > 0 && file.lines[header - 1].is_blank() {
        file.lines.pop();
    }
}

/// Where a new host goes: before a catch-all `Host *` / `Match all` (and the
/// comment lines attached to it), otherwise at the end.
fn insertion_point(file: &ConfigFile) -> Option<usize> {
    let catch_all = file.blocks().into_iter().find(|b| match b.kind {
        BlockKind::Host => b.args.len() == 1 && b.args[0] == "*",
        BlockKind::Match => b
            .args
            .first()
            .is_some_and(|a| a.eq_ignore_ascii_case("all")),
    })?;
    let mut at = catch_all.header;
    while at > 0 && file.lines[at - 1].is_comment() {
        at -= 1;
    }
    Some(at)
}

/// Insert a new Host block; returns its header line index.
pub fn insert_host(file: &mut ConfigFile, patterns: &[String], options: &Options) -> usize {
    let mut block = vec![file.make_line(format!("Host {}", join_args(patterns)))];
    for (k, v) in options {
        block.push(file.make_line(format!("{DEFAULT_INDENT}{k} {v}")));
    }
    match insertion_point(file) {
        Some(at) => {
            let mut new = Vec::new();
            if at > 0 && !file.lines[at - 1].is_blank() {
                new.push(file.make_line(String::new()));
            }
            let header = at + new.len();
            new.extend(block);
            new.push(file.make_line(String::new()));
            file.lines.splice(at..at, new);
            header
        }
        None => {
            if file.lines.last().is_some_and(|l| !l.is_blank()) {
                file.lines.push(file.make_line(String::new()));
            }
            let header = file.lines.len();
            file.lines.extend(block);
            file.trailing_newline = true;
            header
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts(v: &[(&str, &str)]) -> Vec<(String, String)> {
        v.iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect()
    }

    fn file(s: &str) -> ConfigFile {
        ConfigFile::parse("t".into(), s)
    }

    #[test]
    fn update_keeps_untouched_lines_and_comments() {
        let mut f = file(
            "Host web\n\tHostName=1.2.3.4   \n  # keep me\n\tUser root\n\tLocalForward 1 a:1\n\tLocalForward 2 a:2\n\nHost other\n",
        );
        update_block(
            &mut f,
            0,
            &["web".into()],
            &opts(&[
                ("HostName", "1.2.3.4"),
                ("User", "admin"),
                ("LocalForward", "2 a:2"),
                ("Port", "2222"),
            ]),
        );
        assert_eq!(
            f.render(),
            "Host web\n\tHostName=1.2.3.4   \n  # keep me\n\tUser admin\n\tLocalForward 2 a:2\n\tPort 2222\n\nHost other\n"
        );
    }

    #[test]
    fn update_renames_and_keeps_proxycommand_verbatim() {
        let mut f = file("host old !neg\n  ProxyCommand ssh -W \"%h:%p\" jump\n");
        update_block(
            &mut f,
            0,
            &["new".into(), "!neg".into()],
            &opts(&[("ProxyCommand", "ssh -W \"%h:%p\" jump")]),
        );
        assert_eq!(
            f.render(),
            "host new !neg\n  ProxyCommand ssh -W \"%h:%p\" jump\n"
        );
    }

    #[test]
    fn update_keeps_include_lines() {
        let mut f = file("Host a\n  Include x.conf\n  User u\n");
        update_block(&mut f, 0, &["a".into()], &opts(&[]));
        assert_eq!(f.render(), "Host a\n  Include x.conf\n");
    }

    #[test]
    fn insert_goes_before_catch_all() {
        let mut f = file("Host a\n  User u\n\n# defaults\nHost *\n  User d\n");
        let h = insert_host(&mut f, &["b".into()], &opts(&[("HostName", "b.example")]));
        assert_eq!(
            f.render(),
            "Host a\n  User u\n\nHost b\n    HostName b.example\n\n# defaults\nHost *\n  User d\n"
        );
        assert_eq!(h, 3);
    }

    #[test]
    fn insert_appends_and_respects_crlf() {
        let mut f = file("Host a\r\n  User u\r\n");
        insert_host(&mut f, &["b".into()], &opts(&[("Port", "1")]));
        assert_eq!(
            f.render(),
            "Host a\r\n  User u\r\n\r\nHost b\r\n    Port 1\r\n"
        );
        let mut e = ConfigFile::empty("e".into());
        insert_host(&mut e, &["x".into()], &opts(&[]));
        assert_eq!(e.render(), "Host x\n");
    }

    #[test]
    fn delete_removes_block_and_separator() {
        let mut f = file("Host a\n  User u\n\nHost b\n  User v\n\n# c\nHost c\n");
        delete_block(&mut f, 3);
        assert_eq!(f.render(), "Host a\n  User u\n\n# c\nHost c\n");
        let mut f = file("Host a\n  User u\n\nHost b\n  User v\n");
        delete_block(&mut f, 3);
        assert_eq!(f.render(), "Host a\n  User u\n");
    }
}
