//! What a pane of the file manager shows. No input or output here.

use super::fs::{Entry, Kind};
use super::path::{FsPath, display_name};
use std::cmp::Ordering;
use std::collections::HashSet;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SortBy {
    #[default]
    Name,
    Size,
    Date,
}

/// Why something did not work. Both are safe to draw.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Problem {
    pub reason: String,
    /// The folder that cannot be read, if it is about one.
    pub folder: Option<String>,
}

/// `cursor` and `offset` are rows as in `rows`, so ".." counts.
pub struct Pane {
    /// Empty until the first listing.
    pub path: FsPath,
    pub cursor: usize,
    pub offset: usize,
    /// Names, some of which may be out of sight now.
    pub marks: HashSet<Vec<u8>>,
    pub loading: bool,
    pub error: Option<Problem>,
    // What `order` depends on is changed only together with it.
    entries: Vec<Entry>,
    filter: String,
    hidden: bool,
    sort: SortBy,
    reverse: bool,
    /// The visible entries in the order they are shown.
    order: Vec<usize>,
}

impl Default for Pane {
    fn default() -> Pane {
        Pane {
            path: FsPath(Vec::new()),
            cursor: 0,
            offset: 0,
            marks: HashSet::new(),
            loading: false,
            error: None,
            entries: Vec::new(),
            filter: String::new(),
            hidden: false,
            sort: SortBy::Name,
            reverse: false,
            order: Vec::new(),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum RowRef<'a> {
    /// "..", the folder above.
    Up,
    Entry(&'a Entry),
}

/// Whether it opens as a folder.
pub fn is_folder(e: &Entry) -> bool {
    e.meta.kind == Kind::Dir || e.target == Some(Kind::Dir)
}

impl Pane {
    /// ".." first unless in a root, then folders, then the rest.
    #[cfg(test)]
    pub fn rows(&self) -> Vec<RowRef<'_>> {
        (0..self.len()).filter_map(|i| self.row(i)).collect()
    }

    /// How many rows there are.
    pub fn len(&self) -> usize {
        self.above() + self.order.len()
    }

    pub fn row(&self, index: usize) -> Option<RowRef<'_>> {
        match index.checked_sub(self.above()) {
            None => Some(RowRef::Up),
            Some(i) => self.order.get(i).map(|&e| RowRef::Entry(&self.entries[e])),
        }
    }

    /// The number of rows before the entries: one for "..", none in a root.
    fn above(&self) -> usize {
        usize::from(self.path.parent().is_some())
    }

    /// Shows a folder. If it is the one shown already, marks stay, and so does the
    /// cursor: on its file, or if that is gone, on its row. `focus` is the name to
    /// put the cursor on instead.
    pub fn set_listing(&mut self, path: FsPath, entries: Vec<Entry>, focus: Option<&[u8]>) {
        let mut current = self.current().map(|e| e.name.clone());
        if path == self.path {
            let names: HashSet<&[u8]> = entries.iter().map(|e| &*e.name).collect();
            self.marks.retain(|m| names.contains(&**m));
        } else {
            self.marks.clear();
            self.cursor = 0;
            self.offset = 0;
            current = None;
        }
        self.path = path;
        self.entries = entries;
        self.loading = false;
        self.error = None;
        self.rebuild();
        self.go_to(focus.into_iter().chain(current.as_deref()));
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    pub fn filter(&self) -> &str {
        &self.filter
    }

    pub fn set_filter(&mut self, filter: String) {
        self.change(|p| p.filter = filter);
    }

    /// Whether hidden files are shown.
    pub fn hidden(&self) -> bool {
        self.hidden
    }

    pub fn set_hidden(&mut self, hidden: bool) {
        self.change(|p| p.hidden = hidden);
    }

    pub fn sort(&self) -> SortBy {
        self.sort
    }

    pub fn set_sort(&mut self, sort: SortBy) {
        self.change(|p| p.sort = sort);
    }

    pub fn reverse(&self) -> bool {
        self.reverse
    }

    pub fn set_reverse(&mut self, reverse: bool) {
        self.change(|p| p.reverse = reverse);
    }

    /// `None` on "..".
    pub fn current(&self) -> Option<&Entry> {
        match self.row(self.cursor)? {
            RowRef::Up => None,
            RowRef::Entry(e) => Some(e),
        }
    }

    /// What an action applies to: the marked entries that are visible, or the current
    /// one if nothing is marked at all. Never "..". Nothing if all the marks are out
    /// of sight, see `hidden_marks`: they must not turn into another file.
    pub fn targets(&self) -> Vec<&Entry> {
        match self.marks.is_empty() {
            true => self.current().into_iter().collect(),
            false => self.visible_marked().collect(),
        }
    }

    /// How many marked entries the filter or the hidden files setting keeps out of
    /// sight, and so out of `targets`.
    pub fn hidden_marks(&self) -> usize {
        // A broken server may list a name twice.
        self.marks
            .len()
            .saturating_sub(self.visible_marked().count())
    }

    fn visible_marked(&self) -> impl Iterator<Item = &Entry> {
        self.visible().filter(|e| self.marks.contains(&e.name))
    }

    /// Marks or unmarks the current entry; the cursor stays.
    pub fn toggle_mark(&mut self) {
        if let Some(name) = self.current().map(|e| e.name.clone()) {
            self.flip_mark(name);
        }
    }

    /// Of the visible entries only.
    pub fn invert_marks(&mut self) {
        let names: Vec<_> = self.visible().map(|e| e.name.clone()).collect();
        for name in names {
            self.flip_mark(name);
        }
    }

    fn flip_mark(&mut self, name: Vec<u8>) {
        if !self.marks.remove(&name) {
            self.marks.insert(name);
        }
    }

    pub fn move_by(&mut self, delta: isize) {
        let last = self.len().saturating_sub(1);
        self.cursor = self.cursor.saturating_add_signed(delta).min(last);
    }

    fn visible(&self) -> impl Iterator<Item = &Entry> {
        self.order.iter().map(|&i| &self.entries[i])
    }

    /// Changes what is visible; the cursor stays on its entry if it can.
    fn change(&mut self, change: impl FnOnce(&mut Pane)) {
        let current = self.current().map(|e| e.name.clone());
        change(self);
        self.rebuild();
        self.go_to(current.as_deref().into_iter());
    }

    /// To the first of the names that is visible, or else the same row. After any
    /// change of `order`: brings `cursor` and `offset` back into range.
    fn go_to<'a>(&mut self, mut names: impl Iterator<Item = &'a [u8]>) {
        match names.find_map(|n| self.visible().position(|e| e.name == n)) {
            Some(i) => self.cursor = self.above() + i,
            None => self.move_by(0),
        }
        self.offset = self.offset.min(self.cursor);
    }

    fn rebuild(&mut self) {
        struct Key {
            file: bool,
            value: i128,
            name: String,
            index: usize,
        }
        let filter = self.filter.to_lowercase();
        let mut keys = Vec::new();
        for (index, e) in self.entries.iter().enumerate() {
            if !self.hidden && e.name.starts_with(b".") {
                continue;
            }
            let name = display_name(&e.name).to_lowercase();
            if !name.contains(&filter) {
                continue;
            }
            let file = !is_folder(e);
            let value = match self.sort {
                // The size of a folder says nothing about its contents.
                SortBy::Size if file => e.meta.size.into(),
                SortBy::Date => e.meta.mtime.map_or(i128::MIN, i128::from),
                SortBy::Name | SortBy::Size => 0,
            };
            keys.push(Key {
                file,
                value,
                name,
                index,
            });
        }
        let turn = |o: Ordering, on: bool| if on { o.reverse() } else { o };
        // Among equal sizes or dates, names are always in the usual order.
        let turn_names = self.reverse && self.sort == SortBy::Name;
        keys.sort_unstable_by(|a, b| {
            let raw = |k: &Key| &self.entries[k.index].name;
            let names = || a.name.cmp(&b.name).then_with(|| raw(a).cmp(raw(b)));
            a.file
                .cmp(&b.file)
                .then_with(|| turn(a.value.cmp(&b.value), self.reverse))
                .then_with(|| turn(names(), turn_names))
        });
        self.order = keys.into_iter().map(|k| k.index).collect();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::fs::Meta;

    fn p(s: &str) -> FsPath {
        FsPath(s.as_bytes().to_vec())
    }

    fn entry(name: &str, kind: Kind, size: u64) -> Entry {
        Entry {
            name: name.as_bytes().to_vec(),
            meta: Meta {
                kind,
                size,
                mtime: Some(1000 - size as i64),
                mode: None,
                owner: None,
            },
            target: None,
        }
    }

    fn file(name: &str, size: u64) -> Entry {
        entry(name, Kind::File, size)
    }

    fn files(names: &[&str]) -> Vec<Entry> {
        names.iter().map(|n| file(n, 1)).collect()
    }

    fn dir(name: &str) -> Entry {
        entry(name, Kind::Dir, 4096)
    }

    fn pane(entries: Vec<Entry>) -> Pane {
        let mut pane = Pane::default();
        pane.set_listing(p("/work"), entries, None);
        pane
    }

    fn shown(pane: &Pane) -> Vec<String> {
        let name = |row: &RowRef<'_>| match row {
            RowRef::Up => "..".to_string(),
            RowRef::Entry(e) => display_name(&e.name),
        };
        pane.rows().iter().map(name).collect()
    }

    fn targets(pane: &Pane) -> Vec<String> {
        let targets = pane.targets();
        targets.iter().map(|e| display_name(&e.name)).collect()
    }

    fn current(pane: &Pane) -> Option<String> {
        pane.current().map(|e| display_name(&e.name))
    }

    fn mark(pane: &mut Pane, name: &str) {
        pane.cursor = shown(pane).iter().position(|n| n == name).unwrap();
        pane.toggle_mark();
    }

    #[test]
    fn folders_first() {
        let mut link = entry("Link", Kind::Symlink, 0);
        link.target = Some(Kind::Dir);
        let all = vec![file("b", 1), dir("z"), file("a", 1), link, file("B", 1)];
        let mut pane = pane(all.clone());
        assert_eq!(shown(&pane), ["..", "Link", "z", "a", "B", "b"]);
        pane.set_reverse(true);
        assert_eq!(shown(&pane), ["..", "z", "Link", "b", "B", "a"]);
        pane.set_reverse(false);
        // There is nothing above a root.
        pane.set_listing(p("/"), all, None);
        assert_eq!(shown(&pane), ["Link", "z", "a", "B", "b"]);
    }

    #[test]
    fn sort_by_size_reversed() {
        let mut pane = pane(vec![file("s", 1), dir("d"), file("l", 9), file("m", 5)]);
        pane.set_sort(SortBy::Size);
        assert_eq!(shown(&pane), ["..", "d", "s", "m", "l"]);
        pane.set_reverse(true);
        assert_eq!(shown(&pane), ["..", "d", "l", "m", "s"]);
        // The larger, the older.
        pane.set_sort(SortBy::Date);
        assert_eq!(shown(&pane), ["..", "d", "s", "m", "l"]);
    }

    #[test]
    fn hidden_toggle() {
        let mut pane = pane(files(&[".env", "a"]));
        assert_eq!(shown(&pane), ["..", "a"]);
        pane.cursor = 1;
        pane.set_hidden(true);
        assert_eq!(shown(&pane), ["..", ".env", "a"]);
        assert_eq!(current(&pane).unwrap(), "a", "the cursor left its file");
    }

    #[test]
    fn filter_is_case_insensitive() {
        let mut pane = pane(files(&["Отчёт.TXT", "notes", "a\x1bb"]));
        pane.set_filter("отчёт.t".into());
        assert_eq!(shown(&pane), ["..", "Отчёт.TXT"]);
        // What is seen is what is matched.
        pane.set_filter("a\u{fffd}B".into());
        assert_eq!(shown(&pane), ["..", "a\u{fffd}b"]);
        pane.set_filter(String::new());
        assert_eq!(shown(&pane).len(), 4);
    }

    #[test]
    fn marks_reset_on_folder_change_kept_on_refresh() {
        let mut pane = pane(files(&["a", "b", "c"]));
        mark(&mut pane, "a");
        mark(&mut pane, "b");
        pane.set_listing(p("/work"), files(&["0", "b", "c"]), None);
        assert_eq!(targets(&pane), ["b"]);
        assert_eq!(pane.marks.len(), 1, "a missing file is still marked");
        pane.set_listing(p("/"), files(&["b"]), None);
        assert!(pane.marks.is_empty());
    }

    #[test]
    fn refresh_keeps_the_cursor() {
        let mut pane = pane(files(&["a", "b", "c"]));
        pane.cursor = 2;
        pane.set_listing(p("/work"), files(&["0", "a", "b", "c"]), None);
        assert_eq!((pane.cursor, current(&pane).unwrap()), (3, "b".into()));
        pane.set_listing(p("/work"), files(&["0", "a", "c", "d"]), None);
        assert_eq!((pane.cursor, current(&pane).unwrap()), (3, "c".into()));
        pane.set_listing(p("/work"), files(&["0"]), None);
        assert_eq!((pane.cursor, current(&pane).unwrap()), (1, "0".into()));
        pane.set_listing(p("/work"), files(&["0", "new"]), Some(b"new"));
        assert_eq!(current(&pane).unwrap(), "new");
        // Another folder: on the focus, or at the top.
        pane.set_listing(p("/"), files(&["etc", "work"]), Some(b"work"));
        assert_eq!(current(&pane).unwrap(), "work");
        pane.set_listing(p("/work"), files(&["0", "work"]), None);
        assert_eq!(pane.cursor, 0);
    }

    #[test]
    fn up_is_never_a_target() {
        let mut pane = pane(files(&["a"]));
        assert_eq!(pane.cursor, 0);
        assert!(pane.current().is_none() && pane.targets().is_empty());
        pane.toggle_mark();
        assert!(pane.marks.is_empty());
        pane.invert_marks();
        assert_eq!(targets(&pane), ["a"]);
        pane.invert_marks();
        assert!(pane.targets().is_empty());
    }

    #[test]
    fn what_is_not_shown_is_not_a_target() {
        let mut pane = pane(files(&[".env", "a", "b"]));
        pane.set_hidden(true);
        mark(&mut pane, ".env");
        mark(&mut pane, "a");
        assert_eq!(targets(&pane), [".env", "a"]);
        pane.set_hidden(false);
        assert_eq!((targets(&pane), pane.hidden_marks()), (vec!["a".into()], 1));
        pane.set_filter("b".into());
        pane.cursor = 1;
        assert_eq!(current(&pane).unwrap(), "b");
        assert!(pane.targets().is_empty(), "marks turned into another file");
        assert_eq!(pane.hidden_marks(), 2);
        // Inverting does not touch what is out of sight either.
        pane.invert_marks();
        pane.set_filter(String::new());
        assert_eq!(targets(&pane), ["a", "b"]);
    }

    #[test]
    fn offset_stays_in_range() {
        let names: Vec<String> = (0..100).map(|i| format!("{i:03}")).collect();
        let names: Vec<&str> = names.iter().map(|n| &**n).collect();
        let scrolled = || {
            let mut pane = pane(files(&names));
            (pane.cursor, pane.offset) = (95, 80);
            pane
        };
        let fits = |pane: &Pane| pane.offset <= pane.cursor && pane.cursor < pane.len();

        let mut pane = scrolled();
        pane.set_filter("09".into());
        assert!(fits(&pane), "filter: {} {}", pane.offset, pane.cursor);
        let mut pane = scrolled();
        pane.set_reverse(true);
        assert!(fits(&pane), "order: {} {}", pane.offset, pane.cursor);
        let mut pane = scrolled();
        pane.set_listing(p("/work"), files(&names[..5]), None);
        assert!(fits(&pane), "refresh: {} {}", pane.offset, pane.cursor);
        // It does not move without need.
        let mut pane = scrolled();
        pane.set_listing(p("/work"), files(&names), None);
        assert_eq!((pane.cursor, pane.offset), (95, 80));
        // Nothing at all to show.
        pane.set_listing(p("/"), Vec::new(), None);
        assert_eq!((pane.cursor, pane.offset, pane.len()), (0, 0, 0));
    }

    #[test]
    fn move_by_stays_inside() {
        let mut pane = Pane::default();
        pane.move_by(1);
        assert_eq!((pane.cursor, pane.len()), (0, 0));
        pane.set_listing(p("/work"), files(&["a", "b"]), None);
        pane.move_by(1);
        assert_eq!(pane.cursor, 1);
        pane.move_by(isize::MAX);
        assert_eq!(pane.cursor, 2);
        pane.move_by(isize::MIN);
        assert_eq!(pane.cursor, 0);
    }
}
