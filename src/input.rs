//! A small text editor used by every input: single- or multi-line.

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

#[derive(Debug, Clone, Default)]
pub struct TextArea {
    pub lines: Vec<String>,
    pub row: usize,
    /// Cursor position in chars.
    pub col: usize,
    pub multiline: bool,
}

fn byte_idx(s: &str, col: usize) -> usize {
    s.char_indices().nth(col).map(|(i, _)| i).unwrap_or(s.len())
}

impl TextArea {
    pub fn new(value: &str) -> TextArea {
        let mut t = TextArea {
            lines: vec![String::new()],
            ..Default::default()
        };
        t.set(value);
        t
    }

    pub fn multi(value: &str) -> TextArea {
        let mut t = TextArea::new(value);
        t.multiline = true;
        t
    }

    pub fn set(&mut self, value: &str) {
        self.lines = value.split('\n').map(str::to_string).collect();
        if self.lines.is_empty() {
            self.lines.push(String::new());
        }
        self.row = self.lines.len() - 1;
        self.col = self.lines[self.row].chars().count();
    }

    pub fn value(&self) -> String {
        self.lines.join("\n")
    }

    /// Non-empty trimmed lines.
    pub fn values(&self) -> Vec<String> {
        self.lines
            .iter()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect()
    }

    pub fn line(&self) -> &str {
        &self.lines[self.row]
    }

    fn cur(&mut self) -> &mut String {
        &mut self.lines[self.row]
    }

    fn insert(&mut self, c: char) {
        let col = self.col;
        let line = self.cur();
        let i = byte_idx(line, col);
        line.insert(i, c);
        self.col += 1;
    }

    /// Handle an editing key. Returns false when the key is not for us
    /// (so the caller can use it, e.g. Up on the first line).
    pub fn handle(&mut self, key: KeyEvent) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Char('a') if ctrl => self.col = 0,
            KeyCode::Char('e') if ctrl => self.col = self.line().chars().count(),
            KeyCode::Char('u') if ctrl => {
                let col = self.col;
                let line = self.cur();
                let i = byte_idx(line, col);
                line.drain(..i);
                self.col = 0;
            }
            KeyCode::Char('k') if ctrl => {
                let col = self.col;
                let line = self.cur();
                let i = byte_idx(line, col);
                line.truncate(i);
            }
            KeyCode::Char('w') if ctrl => {
                let col = self.col;
                let line = self.cur();
                let chars: Vec<char> = line.chars().collect();
                let mut start = col;
                while start > 0 && chars[start - 1].is_whitespace() {
                    start -= 1;
                }
                while start > 0 && !chars[start - 1].is_whitespace() {
                    start -= 1;
                }
                let (a, b) = (byte_idx(line, start), byte_idx(line, col));
                line.drain(a..b);
                self.col = start;
            }
            KeyCode::Char(c) if !ctrl && !alt => self.insert(c),
            KeyCode::Backspace => {
                if self.col > 0 {
                    let col = self.col;
                    let line = self.cur();
                    let i = byte_idx(line, col - 1);
                    line.remove(i);
                    self.col -= 1;
                } else if self.row > 0 {
                    let rest = self.lines.remove(self.row);
                    self.row -= 1;
                    self.col = self.line().chars().count();
                    self.cur().push_str(&rest);
                }
            }
            KeyCode::Delete => {
                let col = self.col;
                let n = self.line().chars().count();
                if col < n {
                    let line = self.cur();
                    let i = byte_idx(line, col);
                    line.remove(i);
                } else if self.row + 1 < self.lines.len() {
                    let next = self.lines.remove(self.row + 1);
                    self.cur().push_str(&next);
                }
            }
            KeyCode::Left => {
                if self.col > 0 {
                    self.col -= 1;
                } else if self.multiline && self.row > 0 {
                    self.row -= 1;
                    self.col = self.line().chars().count();
                }
            }
            KeyCode::Right => {
                if self.col < self.line().chars().count() {
                    self.col += 1;
                } else if self.multiline && self.row + 1 < self.lines.len() {
                    self.row += 1;
                    self.col = 0;
                }
            }
            KeyCode::Home => self.col = 0,
            KeyCode::End => self.col = self.line().chars().count(),
            KeyCode::Enter if self.multiline => {
                let col = self.col;
                let line = self.cur();
                let i = byte_idx(line, col);
                let rest = line.split_off(i);
                self.lines.insert(self.row + 1, rest);
                self.row += 1;
                self.col = 0;
            }
            KeyCode::Up if self.multiline && self.row > 0 => {
                self.row -= 1;
                self.col = self.col.min(self.line().chars().count());
            }
            KeyCode::Down if self.multiline && self.row + 1 < self.lines.len() => {
                self.row += 1;
                self.col = self.col.min(self.line().chars().count());
            }
            _ => return false,
        }
        true
    }

    /// Cursor column in display cells, for the current line.
    pub fn cursor_x(&self) -> u16 {
        let before: String = self.line().chars().take(self.col).collect();
        crate::util::width(&before) as u16
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::crossterm::event::KeyEvent;

    fn k(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn edits_unicode_and_lines() {
        let mut t = TextArea::multi("привет");
        t.handle(k(KeyCode::Left));
        t.handle(k(KeyCode::Backspace));
        t.handle(k(KeyCode::Enter));
        t.handle(k(KeyCode::Char('x')));
        assert_eq!(t.value(), "прив\nxт");
        t.handle(k(KeyCode::Home));
        t.handle(k(KeyCode::Backspace));
        assert_eq!(t.value(), "привxт");
        t.handle(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
        assert_eq!(t.value(), "xт");
    }
}
