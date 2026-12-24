use std::path::Path;

/// Show paths under $HOME as `~/...`.
pub fn tilde(p: &Path) -> String {
    let home = crate::sshconfig::home();
    match p.strip_prefix(&home) {
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => p.display().to_string(),
    }
}

/// How many characters of a reason that a server or ssh gives are kept. It is drawn
/// in every frame, and in the queue every file that waits for the host gets a copy.
const LONGEST_REASON: usize = 1000;

pub fn cut_reason(text: &str) -> &str {
    match text.char_indices().nth(LONGEST_REASON) {
        Some((end, _)) => &text[..end],
        None => text,
    }
}

/// Quote for display in a copyable shell command.
pub fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./:@%+=,~".contains(c))
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

/// Copy text to the clipboard: native tools first, OSC 52 as fallback
/// (works over SSH and in most modern terminals).
pub fn copy_to_clipboard(text: &str) -> &'static str {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let mut tools: Vec<(&'static str, &[&str])> = Vec::new();
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        tools.push(("wl-copy", &[]));
    }
    if std::env::var_os("DISPLAY").is_some() {
        tools.push(("xclip", &["-selection", "clipboard"]));
        tools.push(("xsel", &["--clipboard", "--input"]));
    }
    if cfg!(target_os = "macos") {
        tools.push(("pbcopy", &[]));
    }
    for (bin, args) in tools {
        let Ok(mut child) = Command::new(bin)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            continue;
        };
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(text.as_bytes());
        }
        if child.wait().is_ok_and(|s| s.success()) {
            return bin;
        }
    }
    use base64::Engine;
    let b64 = base64::engine::general_purpose::STANDARD.encode(text);
    let mut out = std::io::stdout();
    let _ = write!(out, "\x1b]52;c;{b64}\x07");
    let _ = out.flush();
    "OSC 52"
}

/// Complete a local path prefix (Tab in path inputs).
pub fn complete_path(input: &str) -> Option<String> {
    let expanded = crate::sshconfig::expand_tilde(input);
    let (dir, prefix) = if input.ends_with('/') {
        (expanded.clone(), String::new())
    } else {
        let parent = expanded.parent().map(Path::to_path_buf).unwrap_or_default();
        let name = expanded
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        (parent, name)
    };
    let read_dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        &dir
    };
    let mut matches: Vec<(String, bool)> = std::fs::read_dir(read_dir)
        .ok()?
        .filter_map(Result::ok)
        .map(|e| {
            (
                e.file_name().to_string_lossy().to_string(),
                e.path().is_dir(),
            )
        })
        .filter(|(n, _)| n.starts_with(&prefix) && (prefix.starts_with('.') || !n.starts_with('.')))
        .collect();
    if matches.is_empty() {
        return None;
    }
    matches.sort();
    // Longest common prefix.
    let first = &matches[0].0;
    let mut common = first.len();
    for (m, _) in &matches[1..] {
        common = common.min(
            first
                .char_indices()
                .zip(m.chars())
                .take_while(|((_, a), b)| a == b)
                .map(|((i, a), _)| i + a.len_utf8())
                .last()
                .unwrap_or(0),
        );
    }
    let mut completed = first[..common].to_string();
    if matches.len() == 1 && matches[0].1 {
        completed.push('/');
    }
    let head = &input[..input.len() - prefix.len()];
    Some(format!("{head}{completed}"))
}

/// Display width in terminal cells (CJK characters take two).
pub fn width(s: &str) -> usize {
    unicode_width::UnicodeWidthStr::width(s)
}

/// Left-align `s` in `w` cells.
pub fn pad(s: &str, w: usize) -> String {
    let n = width(s);
    format!("{s}{}", " ".repeat(w.saturating_sub(n)))
}

/// Cut `s` to at most `w` cells, ending with `…` when shortened, else pad.
pub fn fit(s: &str, w: usize) -> String {
    if width(s) <= w {
        return pad(s, w);
    }
    let mut out = String::new();
    let mut used = 0;
    for c in s.chars() {
        let cw = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
        if used + cw + 1 > w {
            break;
        }
        out.push(c);
        used += cw;
    }
    if w > 0 {
        out.push('…');
        used += 1;
    }
    out + &" ".repeat(w.saturating_sub(used))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn widths() {
        assert_eq!(width("ホスト"), 6);
        assert_eq!(pad("ホ", 4), "ホ  ");
        assert_eq!(fit("abcdef", 4), "abc…");
        assert_eq!(fit("ホストです", 5), "ホス…");
        assert_eq!(fit("ab", 4), "ab  ");
    }
}
