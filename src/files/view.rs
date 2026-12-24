//! Draws the file manager.

use super::fs::{Entry, FsError, Kind};
use super::manager::{Chosen, Dialog, Feed, Manager, NameInput, Remote, Side, chosen_name, safe};
use super::pane::{Pane, Problem, RowRef, SortBy, is_folder};
use super::path::{FsPath, display_name};
use super::queue::Progress;
use super::queue_view::progress_line;
use super::worker::MAX_ERRORS;
use crate::i18n::{Noun, count};
use crate::input::TextArea;
use crate::theme::Theme;
use crate::ui::{centered, hints, modal_block};
use crate::util;
use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Paragraph, Wrap};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::Duration;

/// Below this width dates are not shown.
const WITH_DATES: u16 = 80;
/// Below this width only the active pane is.
const WITH_BOTH: u16 = 50;
/// "1023K" and a space before it.
const SIZE_WIDTH: u16 = 6;
/// "2026-12-22 14:30" and a space before it.
const DATE_WIDTH: u16 = 17;
/// With less of a path than this, it is better left out.
const SHORTEST_PATH: usize = 6;
/// The width of a dialog, and of the text in it.
const DIALOG: u16 = 64;
const DIALOG_TEXT: usize = DIALOG as usize - 2;
/// With less of a name than this, the question would not tell what it is about.
pub(super) const SHORTEST_NAME: usize = 12;
/// How many names or errors a dialog lists.
const MOST_ROWS: usize = 10;
/// A listing that takes longer is said to be loading.
const SLOW: Duration = Duration::from_millis(300);

/// `progress` is that of the queue.
pub fn draw_manager(f: &mut Frame, m: &mut Manager, progress: Option<&Progress>, t: &Theme) {
    let area = f.area();
    f.render_widget(Block::new().style(t.base()), area);
    let copying = Constraint::Length(progress.is_some().into());
    let [main, middle, bottom] =
        Layout::vertical([Constraint::Min(3), copying, Constraint::Length(1)]).areas(area);
    if let Some(progress) = progress {
        f.render_widget(progress_line(progress, middle.width.into(), t), middle);
    }
    let (left, right) = match (area.width < WITH_BOTH, m.active) {
        (true, Side::Local) => (main, Rect::default()),
        (true, Side::Remote) => (Rect::default(), main),
        (false, _) => {
            let half = Constraint::Percentage(50);
            let [left, right] = Layout::horizontal([half, half]).areas(main);
            (left, right)
        }
    };
    for (side, pane_area) in [(Side::Local, left), (Side::Remote, right)] {
        let feed = m.side_mut(side).1;
        feed.area = pane_area;
        feed.rows = Rect::default();
        if !pane_area.is_empty() {
            draw_pane(f, m, side, area.width >= WITH_DATES, t);
        }
    }
    let line = match &m.notice {
        Some(text) => {
            let text = clip(text, usize::from(bottom.width).saturating_sub(1));
            Line::styled(format!(" {text}"), Style::new().fg(t.warn))
        }
        None => hint_line(m, t),
    };
    f.render_widget(Paragraph::new(line), bottom);
    let mut asked = false;
    match &m.dialog {
        Dialog::None | Dialog::Filter => {}
        Dialog::Goto(input) => {
            let hint = Line::styled(tr!(fm_goto_hint), t.dim());
            draw_input(f, tr!(fm_goto), Vec::new(), input, hint, t);
        }
        Dialog::Help => draw_help(f, t),
        Dialog::Mkdir(edit) => {
            draw_name(
                f,
                tr!(fm_mkdir),
                vec![name_folder(m, edit, text_width(f))],
                edit,
                t,
            );
        }
        Dialog::Rename { from, edit } => {
            let width = text_width(f);
            let old = clip(&display_name(from), width);
            let above = vec![name_folder(m, edit, width), old];
            draw_name(f, tr!(fm_rename), above, edit, t);
        }
        Dialog::Counting { .. } => {
            let top = vec![Line::styled(tr!(fm_counting), t.dim())];
            let bottom = vec![hints(t, &[("Esc", tr!(h_cancel))])];
            draw_box(f, tr!(fm_delete), top, Rows::none(), bottom, t);
        }
        Dialog::ConfirmDelete { chosen, count } => {
            asked = draw_question(f, m, chosen, *count, t);
        }
        Dialog::Deleting {
            done,
            total,
            cancel,
            ..
        } => {
            let top = vec![Line::raw(tr!(fm_deleting, done, total))];
            let bottom = match cancel.load(Ordering::Relaxed) {
                true => Line::styled(tr!(fm_stopping), t.dim()),
                false => hints(t, &[("Esc", tr!(h_stop))]),
            };
            draw_box(f, tr!(fm_delete), top, Rows::none(), vec![bottom], t);
        }
        Dialog::DeleteReport {
            done,
            total,
            cancelled,
            errors,
        } => {
            let mut top = vec![Line::raw(tr!(fm_deleting, done, total))];
            if *cancelled {
                top.extend(wrapped(tr!(fm_stopped), text_width(f), Style::new()));
            }
            let width = text_width(f);
            let mut errors: Vec<_> = errors.iter().collect();
            // The loss of the connection comes last, and matters most.
            if let Some((_, FsError::Disconnected(_))) = errors.last() {
                errors.rotate_right(1);
            }
            let row = |i: usize| {
                let (path, e) = errors[i];
                Line::styled(one_error(path, e, width), Style::new().fg(t.err))
            };
            let rows = Rows {
                len: errors.len(),
                and_more: errors.len() >= MAX_ERRORS,
                row: &row,
            };
            let bottom = vec![hints(t, &[("Esc", tr!(h_close))])];
            draw_box(f, tr!(fm_report_title), top, rows, bottom, t);
        }
    }
    m.reading.drawn(asked);
}

fn hint_line(m: &Manager, t: &Theme) -> Line<'static> {
    if m.is_busy() {
        return Line::default();
    }
    if matches!(m.dialog, Dialog::Filter) {
        return hints(
            t,
            &[
                (tr!(h_type), tr!(h_filter)),
                ("↑↓", tr!(h_move)),
                ("Enter", tr!(h_keep_filter)),
                ("Esc", tr!(h_clear)),
            ],
        );
    }
    if !m.is_ready(m.active) {
        return hints(
            t,
            &[
                ("Tab", tr!(h_panel)),
                ("?", tr!(h_help)),
                ("Esc", tr!(h_close)),
                ("Q", tr!(h_queue)),
            ],
        );
    }
    hints(
        t,
        &[
            ("Tab", tr!(h_panel)),
            ("Enter", tr!(h_open)),
            ("Space", tr!(h_mark)),
            ("c", tr!(h_copy)),
            ("/", tr!(h_filter)),
            // These two must not be cut off on a narrow screen.
            ("?", tr!(h_help)),
            ("Esc", tr!(h_close)),
            ("Q", tr!(h_queue)),
            ("r", tr!(h_rename)),
            ("n", tr!(h_new_folder)),
            ("d", tr!(h_del)),
            ("g", tr!(h_path)),
            ("R", tr!(h_refresh)),
            (".", tr!(h_hidden)),
            ("s", tr!(h_sort)),
        ],
    )
}

fn draw_pane(f: &mut Frame, m: &mut Manager, side: Side, dates: bool, t: &Theme) {
    let active = m.active == side;
    let typing = active && matches!(m.dialog, Dialog::Filter);
    let ready = m.is_ready(side);
    let (pane, feed) = m.side(side);
    let border = if active { t.accent } else { t.border };
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(border));
    let inner = block.inner(feed.area);
    // Between the corners.
    let room = inner.width as usize;

    let name = match side {
        Side::Local => format!(" {} ", tr!(tr_local)),
        Side::Remote => format!(" {} ", display_name(m.host.as_bytes())),
    };
    let name = clip(&name, room);
    let path = shown_path(side, &pane.path);
    let path = tail(&path, room.saturating_sub(util::width(&name) + 1));
    let mut title = vec![Span::styled(name, t.title())];
    if !path.is_empty() {
        title.push(Span::styled(format!("{path} "), Style::new().fg(t.fg)));
    }
    let mut block = block.title(Line::from(title));
    if ready {
        let (left, right) = summary(pane, feed, m.is_stuck(side), room, t);
        block = block.title_bottom(left);
        if let Some(right) = right {
            block = block.title_bottom(right.alignment(Alignment::Right));
        }
    }
    f.render_widget(block, feed.area);
    if !ready {
        return draw_link(f, &m.link, m.is_stuck(side), inner, t);
    }

    let mut rows = inner;
    if (typing || !pane.filter().is_empty()) && !inner.is_empty() {
        let [input, rest] =
            Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(inner);
        // The user typed it, but may have pasted anything.
        let text = display_name(pane.filter().as_bytes());
        let text = tail(&text, room.saturating_sub(4));
        let style = if typing { t.accent() } else { t.dim() };
        let x = input.x + 3 + util::width(&text) as u16;
        let line = Line::from(vec![Span::styled(" / ", style), Span::raw(text)]);
        f.render_widget(Paragraph::new(line), input);
        if typing && x < input.right() {
            f.set_cursor_position((x, input.y));
        }
        rows = rest;
    }
    let (pane, feed) = m.side_mut(side);
    feed.rows = rows;
    draw_rows(f, pane, rows, active, dates, t);
}

fn shown_path(side: Side, path: &FsPath) -> String {
    match side {
        Side::Local if !path.0.is_empty() => util::tilde(Path::new(&path.display())),
        _ => path.display(),
    }
}

/// What stands in place of the entries while there is no connection.
fn draw_link(f: &mut Frame, link: &Remote, stuck: bool, area: Rect, t: &Theme) {
    let mut lines = match link {
        Remote::Ready => return,
        Remote::Connecting => vec![Line::styled(tr!(fm_connecting), t.dim())],
        Remote::Failed(why) => vec![Line::styled(why.as_str(), Style::new().fg(t.err))],
    };
    if stuck || matches!(link, Remote::Failed(_)) {
        lines.extend([Line::raw(""), Line::styled(tr!(fm_retry), t.dim())]);
    }
    // ratatui may wrap a line of wide characters one cell too late, and the second
    // half of the last one would be on the border.
    let area = Rect {
        width: area.width.saturating_sub(1),
        ..area
    };
    let text = Paragraph::new(lines).wrap(Wrap { trim: true });
    f.render_widget(text, area);
}

/// The bottom line of a pane: what is in it, and the order if there is room.
fn summary(
    pane: &Pane,
    feed: &Feed,
    stuck: bool,
    room: usize,
    t: &Theme,
) -> (Line<'static>, Option<Line<'static>>) {
    let (text, style) = if let Some(e) = &pane.error {
        (problem(e, room.saturating_sub(2)), Style::new().fg(t.err))
    } else if stuck {
        let both = format!("{} {}", tr!(fm_loading), tr!(fm_retry));
        let fits = util::width(&both) + 2 <= room;
        let text = if fits { both } else { tr!(fm_retry).into() };
        (text, Style::new().fg(t.warn))
    } else if pane.loading && feed.waited() >= SLOW {
        (tr!(fm_loading).to_string(), t.dim())
    } else if !pane.marks.is_empty() {
        let marked = pane.targets();
        let files = marked.iter().filter(|e| e.meta.kind == Kind::File);
        let size = files.fold(0u64, |sum, e| sum.saturating_add(e.meta.size));
        let mut text = tr!(fm_marked, marked.len(), human_size(size));
        let hidden = pane.hidden_marks();
        if hidden > 0 {
            text += " · ";
            text += &tr!(fm_marks_hidden, hidden);
        }
        (text, Style::new().fg(t.warn))
    } else if pane.path.0.is_empty() {
        return (Line::default(), None);
    } else {
        let up = usize::from(pane.path.parent().is_some());
        (count(pane.len() - up, Noun::Item), t.dim())
    };
    let left = format!(" {} ", clip(&text, room.saturating_sub(2)));
    let sort = match pane.sort() {
        SortBy::Name => tr!(sort_name),
        SortBy::Size => tr!(sort_size),
        SortBy::Date => tr!(sort_date),
    };
    let arrow = if pane.reverse() { "↓" } else { "↑" };
    let right = format!(" {sort} {arrow} ");
    let fits = util::width(&left) + util::width(&right) < room;
    (
        Line::styled(left, style),
        fits.then(|| Line::styled(right, t.dim())),
    )
}

/// The reason in full if it fits, and as much of the folder as is left.
fn problem(p: &Problem, room: usize) -> String {
    let Some(folder) = &p.folder else {
        return p.reason.clone();
    };
    let around = util::width(&tr!(err_cannot_read, "", p.reason));
    let left = room.saturating_sub(around);
    match left >= util::width(folder).min(SHORTEST_PATH) {
        true => tr!(err_cannot_read, tail(folder, left), p.reason),
        false => p.reason.clone(),
    }
}

/// Only the entries that fit are looked at: there may be very many.
fn draw_rows(f: &mut Frame, pane: &mut Pane, area: Rect, active: bool, dates: bool, t: &Theme) {
    let height = area.height as usize;
    let first = (pane.cursor + 1).saturating_sub(height);
    let last = pane.cursor.min(pane.len().saturating_sub(height));
    pane.offset = pane.offset.clamp(first.min(last), last);

    // By columns, so that a name whose width is disputed moves nothing.
    let columns = [
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(SIZE_WIDTH),
        Constraint::Length(if dates { DATE_WIDTH } else { 0 }),
    ];
    let shown = (pane.offset..pane.len()).zip(area.rows());
    for (i, line) in shown {
        if active && i == pane.cursor {
            f.buffer_mut().set_style(line, t.selected());
        }
        let [mark, name, size, date_area] = Layout::horizontal(columns).areas(line);
        let Some(RowRef::Entry(e)) = pane.row(i) else {
            f.render_widget(Span::raw(".."), name);
            continue;
        };
        let marked = pane.marks.contains(&e.name);
        let mut style = Style::new();
        if is_folder(e) {
            style = style.fg(t.accent2).add_modifier(Modifier::BOLD);
        }
        if marked {
            style = style.fg(t.warn);
            f.render_widget(Span::styled("*", style), mark);
        }
        f.render_widget(Span::styled(shown_name(e, name.width), style), name);
        if e.meta.kind == Kind::File {
            let text = Line::raw(human_size(e.meta.size)).alignment(Alignment::Right);
            f.render_widget(text, size);
        }
        if dates && let Some(mtime) = e.meta.mtime {
            let text = Line::styled(date(mtime), t.dim()).alignment(Alignment::Right);
            f.render_widget(text, date_area);
        }
    }
    if pane.len() == 0 && !pane.filter().is_empty() {
        f.render_widget(Span::styled(tr!(no_matches), t.dim()), area);
    }
}

fn shown_name(e: &Entry, width: u16) -> String {
    let mut name = display_name(&e.name);
    if is_folder(e) {
        name.push('/');
    }
    clip(&name, width as usize)
}

/// The pane behind the dialog may show another one by now.
fn name_folder(m: &Manager, edit: &NameInput, width: usize) -> String {
    tail(&shown_path(m.active, &edit.parent), width)
}

fn draw_name(f: &mut Frame, title: &str, above: Vec<String>, edit: &NameInput, t: &Theme) {
    let hint = match (&edit.error, edit.request) {
        (Some(e), _) => {
            let text = clip(e, text_width(f));
            Line::styled(text, Style::new().fg(t.err))
        }
        (None, Some(_)) => Line::styled(tr!(fm_working), t.dim()),
        (None, None) => hints(t, &[("Enter", tr!(h_save)), ("Esc", tr!(h_cancel))]),
    };
    draw_input(f, title, above, &edit.input, hint, t);
}

/// `above` is what the text is about.
pub(super) fn draw_input(
    f: &mut Frame,
    title: &str,
    mut above: Vec<String>,
    input: &TextArea,
    hint: Line,
    t: &Theme,
) {
    let area = centered(f.area(), DIALOG, 5 + above.len() as u16);
    f.render_widget(Clear, area);
    let block = modal_block(t, title);
    let inner = block.inner(area);
    f.render_widget(block, area);
    // On a low screen the input and what is below it come first.
    above.truncate(usize::from(inner.height.saturating_sub(2)));
    let one = Constraint::Length(1);
    let first = Constraint::Length(above.len() as u16);
    let [first, line, _, below] =
        Layout::vertical([first, one, Constraint::Min(0), one]).areas(inner);
    let above: Vec<Line> = above.into_iter().map(Line::raw).collect();
    f.render_widget(Paragraph::new(above).style(t.dim()), first);
    let [prompt, text] =
        Layout::horizontal([Constraint::Length(2), Constraint::Min(0)]).areas(line);
    f.render_widget(Span::styled("› ", t.accent()), prompt);
    // It may have been pasted. Each character stays one, but its width may change.
    let typed = display_name(input.value().as_bytes());
    let before: String = typed.chars().take(input.col).collect();
    let cursor = util::width(&before) as u16;
    // A long path scrolls with the cursor.
    let hidden = cursor.saturating_sub(text.width.saturating_sub(1));
    f.render_widget(Paragraph::new(typed).scroll((0, hidden)), text);
    if !text.is_empty() {
        f.set_cursor_position((text.x + cursor - hidden, text.y));
    }
    f.render_widget(hint, below);
}

/// The lines in the middle of a dialog, of which only those that fit are made.
pub(super) struct Rows<'a> {
    len: usize,
    /// There were more than `len`.
    and_more: bool,
    row: &'a dyn Fn(usize) -> Line<'static>,
}

impl Rows<'_> {
    pub fn none() -> Rows<'static> {
        Rows {
            len: 0,
            and_more: false,
            row: &|_| Line::default(),
        }
    }

    /// In at most `room` lines; the last one tells how many are left out.
    fn lines(&self, room: usize) -> Vec<Line<'static>> {
        if self.len <= room && !self.and_more {
            return (0..self.len).map(self.row).collect();
        }
        let shown = room.saturating_sub(1).min(self.len);
        let plus = if self.and_more { "+" } else { "" };
        let left = format!("{}{plus}", self.len - shown);
        let mut lines: Vec<_> = (0..shown).map(self.row).collect();
        lines.extend((room > 0).then(|| Line::raw(tr!(fm_more, left))));
        lines
    }
}

/// How wide the text of a dialog can be on this screen.
pub(super) fn text_width(f: &Frame) -> usize {
    usize::from(f.area().width.saturating_sub(4)).min(DIALOG_TEXT)
}

pub(super) fn wrapped(
    text: &str,
    width: usize,
    style: Style,
) -> impl Iterator<Item = Line<'static>> {
    let lines = wrap(text, width).into_iter();
    lines.map(move |line| Line::styled(line, style))
}

/// The question with as much of the name as fits, but not less than tells something.
/// `None`: there is not enough room.
fn fitting_question(
    m: &Manager,
    chosen: &Chosen,
    count: u64,
    width: usize,
    height: usize,
) -> Option<Vec<String>> {
    let what = chosen.what();
    let ask = |what: &str| wrap(&m.question(what, count), width);
    let fits = |q: &Vec<String>| q.len() <= height && q.iter().all(|l| util::width(l) <= width);
    // A longer name cannot fit however it is wrapped, and a server may send any length.
    let around: usize = ask("").iter().map(|l| util::width(l)).sum();
    let most = (width * height).saturating_sub(around);
    let full = util::width(&what);
    if full <= most {
        let question = ask(&what);
        if fits(&question) {
            return Some(question);
        }
    }
    // How many there are cannot be shortened.
    let least = if chosen.paths.len() == 1 {
        SHORTEST_NAME
    } else {
        usize::MAX
    };
    let mut shorter = (least..=most.min(full)).rev();
    shorter.find_map(|w| Some(ask(&shorten(&what, w))).filter(fits))
}

/// Whether all that matters is on the screen: what, how many, where, what is lost with
/// it, what is kept, and the keys. The list of names and the folder are left out first,
/// then the middle of a long name.
fn draw_question(f: &mut Frame, m: &Manager, chosen: &Chosen, count: u64, t: &Theme) -> bool {
    let width = text_width(f);
    // Not until it counts.
    let key = if m.reading.done() { t.key() } else { t.dim() };
    let keys = Line::from(vec![
        Span::styled(" y", key),
        Span::raw(tr!(yes)),
        Span::styled("n", t.key()),
        Span::raw(tr!(no)),
    ]);
    let mut bottom = Vec::new();
    if m.to_copy > 0 {
        let text = tr!(fm_uncopied, m.to_copy);
        bottom.extend(wrapped(&text, width, Style::new().fg(t.warn)));
    }
    if chosen.hidden > 0 {
        let text = tr!(fm_marks_kept, chosen.hidden);
        bottom.extend(wrapped(&text, width, Style::new().fg(t.warn)));
    }
    bottom.push(keys);
    let height = usize::from(f.area().height.saturating_sub(4)).saturating_sub(bottom.len());
    let question = |height| fitting_question(m, chosen, count, width, height);
    // The other two lines are the folder and an empty one.
    let question = match question(height.saturating_sub(2)) {
        Some(q) => Some((q, true)),
        None => question(height).map(|q| (q, false)),
    };
    let keep = bottom.iter().all(|l| l.width() <= width);
    let Some((question, with_folder)) = question.filter(|_| keep) else {
        let top = wrapped(tr!(fm_too_small), width, Style::new().fg(t.warn)).collect();
        draw_box(f, tr!(fm_delete), top, Rows::none(), Vec::new(), t);
        return false;
    };
    let bold = Style::new().add_modifier(Modifier::BOLD);
    let mut top: Vec<Line> = question
        .into_iter()
        .map(|l| Line::styled(l, bold))
        .collect();
    if with_folder {
        let folder = tail(&shown_path(m.active, &chosen.folder), width);
        top.push(Line::styled(folder, t.dim()));
    }
    let row = |i: usize| Line::raw(clip(&format!("  {}", chosen_name(&chosen.paths[i])), width));
    let rows = Rows {
        // The question names a single one.
        len: Some(chosen.paths.len()).filter(|n| *n > 1).unwrap_or(0),
        and_more: false,
        row: &row,
    };
    draw_box(f, tr!(fm_delete), top, rows, bottom, t);
    true
}

/// "path: reason", with the end of the path if it is too long.
fn one_error(path: &FsPath, e: &FsError, width: usize) -> String {
    let reason = safe(&e.to_string());
    let left = width.saturating_sub(util::width(&reason) + 2);
    match left >= SHORTEST_PATH {
        true => format!("{}: {reason}", tail(&path.display(), left)),
        false => clip(&reason, width),
    }
}

/// On a low screen first the rows give way, then the end of `top`.
pub(super) fn draw_box(
    f: &mut Frame,
    title: &str,
    top: Vec<Line>,
    rows: Rows,
    bottom: Vec<Line>,
    t: &Theme,
) {
    let fixed = top.len() + bottom.len() + 1;
    let room = usize::from(f.area().height.saturating_sub(4)).saturating_sub(fixed);
    let rows = rows.lines(room.min(MOST_ROWS));
    let area = centered(f.area(), DIALOG, (fixed + rows.len() + 2) as u16);
    f.render_widget(Clear, area);
    let block = modal_block(t, title);
    let inner = block.inner(area);
    f.render_widget(block, area);
    let low = (bottom.len() as u16).min(inner.height);
    let [above, below] =
        Layout::vertical([Constraint::Min(0), Constraint::Length(low)]).areas(inner);
    f.render_widget(Paragraph::new([top, rows].concat()), above);
    f.render_widget(Paragraph::new(bottom), below);
}

fn draw_help(f: &mut Frame, t: &Theme) {
    let keys = [
        ("↑↓ j k", tr!(hk_move)),
        ("PgUp PgDn Home End", tr!(hk_jump)),
        ("Enter → l", tr!(hf_open)),
        ("Backspace ← h", tr!(hf_up)),
        ("Tab", tr!(hf_panel)),
        ("Space", tr!(hf_mark)),
        ("*", tr!(hf_invert)),
        ("/", tr!(hf_filter)),
        (".", tr!(hf_hidden)),
        ("s / S", tr!(hk_sort)),
        ("g", tr!(hf_goto)),
        ("c", tr!(hf_copy)),
        ("Q", tr!(hf_queue)),
        ("n", tr!(hf_mkdir)),
        ("r", tr!(hf_rename)),
        ("d Delete", tr!(hf_delete)),
        ("R", tr!(hf_refresh)),
        (tr!(hk_mouse_key), tr!(hf_mouse)),
        ("Esc", tr!(hf_esc)),
        ("q", tr!(h_close)),
    ];
    let area = centered(f.area(), 78, keys.len() as u16 + 2);
    f.render_widget(Clear, area);
    let lines: Vec<Line> = keys
        .iter()
        .map(|(k, d)| {
            Line::from(vec![
                Span::styled(format!(" {}", util::pad(k, 20)), t.key()),
                Span::raw(*d),
            ])
        })
        .collect();
    let block = modal_block(t, tr!(fm_help_title));
    f.render_widget(Paragraph::new(lines).block(block), area);
}

/// Cut to at most `w` cells, without padding.
pub(super) fn clip(s: &str, w: usize) -> String {
    match util::width(s) <= w {
        true => s.to_string(),
        false => util::fit(s, w).trim_end().to_string(),
    }
}

/// Lines of at most `w` cells, broken at spaces where there are any. Nothing is left
/// out but spaces at the break.
pub(crate) fn wrap(s: &str, w: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut line = String::new();
    for word in s.split_inclusive(' ') {
        if !line.is_empty() && util::width(&(line.clone() + word.trim_end())) > w {
            lines.push(std::mem::take(&mut line));
        }
        line.push_str(word);
        while util::width(&line) > w {
            let end = fitting(&line, w);
            let rest = line.split_off(end);
            lines.push(std::mem::replace(&mut line, rest));
            // Only the space at the break is left.
            if line == " " {
                line.clear();
            }
        }
    }
    if !line.is_empty() || lines.is_empty() {
        lines.push(line);
    }
    lines
}

/// How many bytes of `s` fit in `w` cells; at least one character. Several characters
/// together can be wider than each by itself, so only the width of the whole counts.
fn fitting(s: &str, w: usize) -> usize {
    let ends: Vec<usize> = s.char_indices().map(|(i, c)| i + c.len_utf8()).collect();
    let fits = |n: usize| ends.get(n).is_some_and(|end| util::width(&s[..*end]) <= w);
    // Not the whole text again and again: it may be very long.
    let mut above = 1;
    while fits(above) {
        above *= 2;
    }
    let mut below = above / 2;
    while above - below > 1 {
        let middle = (below + above) / 2;
        match fits(middle) {
            true => below = middle,
            false => above = middle,
        }
    }
    ends.get(below).copied().unwrap_or(s.len())
}

/// Without the middle, if it is too long: names often differ only at the end.
pub(super) fn shorten(s: &str, w: usize) -> String {
    if util::width(s) <= w {
        return s.to_string();
    }
    let end = tail(s, w - w / 2);
    let mut used = 0;
    let start = s.chars().take_while(|c| {
        used += util::width(c.encode_utf8(&mut [0; 4]));
        used <= w / 2
    });
    start.collect::<String>() + &end
}

/// The end of a path that is too long says more than its beginning.
pub(super) fn tail(s: &str, w: usize) -> String {
    if util::width(s) <= w {
        return s.to_string();
    }
    let mut start = s.len();
    let mut used = 0;
    for (i, c) in s.char_indices().rev() {
        used += util::width(c.encode_utf8(&mut [0; 4]));
        if used >= w {
            break;
        }
        start = i;
    }
    match w {
        0 => String::new(),
        _ => format!("…{}", &s[start..]),
    }
}

/// As `ls -h` does: "4K", "1.2G".
pub fn human_size(n: u64) -> String {
    let (value, power) = scaled(n);
    value + ["", "K", "M", "G", "T", "P", "E"][power]
}

/// The number to show, and how many times it was divided by 1024.
pub(super) fn scaled(n: u64) -> (String, usize) {
    if n < 1024 {
        return (n.to_string(), 0);
    }
    let mut value = n as f64 / 1024.0;
    let mut power = 1;
    // From here on it would be rounded to 1024.
    while value >= 1023.5 {
        value /= 1024.0;
        power += 1;
    }
    let digits = usize::from(value < 9.95);
    let text = format!("{value:.digits$}");
    let text = text.strip_suffix(".0").unwrap_or(&text);
    (text.to_string(), power)
}

/// "2026-12-22 14:30", local time; empty if there is no such date.
#[cfg(unix)]
pub(super) fn date(secs: i64) -> String {
    let secs = secs as libc::time_t;
    // SAFETY: `tm` is plain data, and all zeros is a valid value of it.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers are to values that live through the call.
    if unsafe { libc::localtime_r(&secs, &mut tm) }.is_null() {
        return String::new();
    }
    let (year, month) = (i64::from(tm.tm_year) + 1900, tm.tm_mon + 1);
    let (day, hour, minute) = (tm.tm_mday, tm.tm_hour, tm.tm_min);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}")
}

#[cfg(not(unix))]
pub(super) fn date(secs: i64) -> String {
    utc(secs)
}

/// The same in UTC, for systems without `localtime_r`.
#[cfg(any(not(unix), test))]
fn utc(secs: i64) -> String {
    let (days, minutes) = (secs.div_euclid(86400), secs.rem_euclid(86400) / 60);
    // Far enough, and nothing below overflows.
    if days.abs() > 1_000_000_000 {
        return String::new();
    }
    // Years that start in March end with the leap day; 400 of them always have
    // 146097 days.
    let days = days + 719_468;
    let (era, day) = (days.div_euclid(146_097), days.rem_euclid(146_097));
    let year = (day - day / 1460 + day / 36_524 - day / 146_096) / 365;
    let day = day - (365 * year + year / 4 - year / 100);
    let month = (5 * day + 2) / 153;
    let day = day - (153 * month + 2) / 5 + 1;
    let month = if month < 10 { month + 3 } else { month - 9 };
    let year = era * 400 + year + i64::from(month <= 2);
    let (hour, minute) = (minutes / 60, minutes % 60);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}")
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::files::fs::{Kind, Meta};
    use crate::files::manager::FilesMsg;
    use crate::files::path::FsPath;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use std::sync::mpsc::channel;

    /// 2026-12-22 14:30, local time.
    fn afternoon() -> i64 {
        // SAFETY: `tm` is plain data, and all zeros is a valid value of it.
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        (tm.tm_year, tm.tm_mon, tm.tm_mday) = (126, 11, 22);
        (tm.tm_hour, tm.tm_min, tm.tm_isdst) = (14, 30, -1);
        // SAFETY: a valid pointer to a value that lives through the call.
        unsafe { libc::mktime(&mut tm) as i64 }
    }

    fn entry(name: &str, kind: Kind, size: u64) -> Entry {
        Entry {
            name: name.as_bytes().to_vec(),
            meta: Meta {
                kind,
                size,
                mtime: Some(afternoon()),
                mode: None,
                owner: None,
            },
            target: None,
        }
    }

    fn manager_with(entries: Vec<Entry>) -> Manager {
        let none = || FsPath(Vec::new());
        let mut m = Manager::new(1, "web-1".into(), (none(), none()), channel().0);
        m.link = Remote::Ready;
        m.local
            .set_listing(FsPath(b"/work".into()), entries.clone(), None);
        m.remote
            .set_listing(FsPath(b"/var/www".into()), entries, None);
        m
    }

    fn manager() -> Manager {
        manager_with(vec![
            entry("assets", Kind::Dir, 4096),
            entry("backup.tar", Kind::File, 1288490189),
        ])
    }

    fn draw(m: &mut Manager, w: u16, h: u16) -> Vec<String> {
        let theme = Theme::by_name("dusk", &Default::default());
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal.draw(|f| draw_manager(f, m, None, &theme)).unwrap();
        let buffer = terminal.backend().buffer();
        let line = |y| (0..w).map(|x| buffer[(x, y)].symbol()).collect();
        (0..h).map(line).collect()
    }

    fn press(m: &mut Manager, code: KeyCode) {
        m.on_key(KeyEvent::new(code, KeyModifiers::NONE));
    }

    #[test]
    fn draws_two_panes() {
        let screen = draw(&mut manager(), 100, 20).join("\n");
        for text in ["/work", "web-1 /var/www", "2 items", "2026-12-22 14:30"] {
            assert!(screen.contains(text), "{text} in\n{screen}");
        }
        for text in ["assets/", "backup.tar", "1.2G"] {
            assert_eq!(screen.matches(text).count(), 2, "{text} in\n{screen}");
        }
    }

    #[test]
    fn narrow_hides_date() {
        let screen = draw(&mut manager(), 70, 20).join("\n");
        assert!(!screen.contains("2026-12-22"));
        assert_eq!(screen.matches("1.2G").count(), 2);
    }

    #[test]
    fn very_narrow_shows_active_only() {
        let mut m = manager();
        let screen = draw(&mut m, 45, 20).join("\n");
        assert!(screen.contains("/work") && !screen.contains("web-1"));
        press(&mut m, KeyCode::Tab);
        let screen = draw(&mut m, 45, 20).join("\n");
        assert!(!screen.contains("/work") && screen.contains("web-1"));
    }

    #[test]
    fn escape_sequence_in_name_is_not_drawn() {
        let evil = "\x1b[2Jevil\u{202e}\n";
        let mut m = manager_with(vec![entry(evil, Kind::File, 1)]);
        m.remote.path = FsPath(evil.as_bytes().to_vec());
        m.local.error = Some(Problem {
            reason: crate::files::manager::safe(evil),
            folder: Some(display_name(evil.as_bytes())),
        });
        let mut screen = draw(&mut m, 100, 20).join("");
        m.fail(evil);
        screen += &draw(&mut m, 100, 20).join("");
        assert!(screen.contains("evil"));
        assert!(!screen.contains(['\x1b', '\u{202e}', '\n']));
    }

    #[test]
    fn wide_names_fit() {
        let name = "とても長い日本語のファイル名です。とても長い日本語のファイル名です";
        let mut m = manager_with(vec![entry(name, Kind::File, 5)]);
        for w in [100, 81, 60, 45, 12] {
            let theme = Theme::by_name("dusk", &Default::default());
            let mut terminal = Terminal::new(TestBackend::new(w, 10)).unwrap();
            terminal
                .draw(|f| draw_manager(f, &mut m, None, &theme))
                .unwrap();
            let buffer = terminal.backend().buffer();
            for y in 1..8 {
                assert_eq!(buffer[(w - 1, y)].symbol(), "│", "{w}x{y}");
            }
        }
    }

    #[test]
    fn wide_failure_fits() {
        let mut m = manager();
        press(&mut m, KeyCode::Tab);
        for text in [
            "サーバーへの接続が拒否されました。".repeat(6),
            "接続が拒否 されました ".repeat(8),
            "接続接続接続接続接続 接続接続接続接続接続接続接続接続接続接続接続接続".into(),
            "あ".repeat(12),
            "ssh: あ".repeat(12),
        ] {
            m.fail(&text);
            for w in 12..70 {
                for line in &draw(&mut m, w, 12)[1..10] {
                    assert!(line.ends_with('│'), "{w}: {line}");
                }
            }
        }
    }

    #[test]
    fn reason_of_an_error_is_not_cut_off() {
        let (tx, rx) = channel();
        let start = (FsPath(Vec::new()), FsPath(Vec::new()));
        let mut m = Manager::new(1, "web-1".into(), start, tx);
        let step = |m: &mut Manager| {
            let msg = rx.recv_timeout(Duration::from_secs(10)).unwrap();
            let FilesMsg::Pane {
                side,
                worker,
                reply,
                ..
            } = msg
            else {
                panic!("no login was started");
            };
            m.on_reply(side, worker, reply);
        };
        m.open_local();
        step(&mut m);
        press(&mut m, KeyCode::Char('g'));
        for c in format!("/{}/last", "long".repeat(30)).chars() {
            press(&mut m, KeyCode::Char(c));
        }
        press(&mut m, KeyCode::Enter);
        step(&mut m);
        for (w, path) in [(100, "/last"), (49, "…/last"), (40, ""), (60, "")] {
            let screen = draw(&mut m, w, 12);
            assert!(
                screen[10].contains("no such file or directory"),
                "{w}: {}",
                screen[10]
            );
            assert!(screen[10].contains(path), "{w}: {}", screen[10]);
        }
    }

    #[test]
    fn typed_path_is_drawn_safely() {
        let cursor = |text: &str| {
            let mut m = manager();
            let mut input = TextArea::new(text);
            input.col -= 1;
            m.dialog = Dialog::Goto(input);
            let theme = Theme::by_name("dusk", &Default::default());
            let mut terminal = Terminal::new(TestBackend::new(100, 20)).unwrap();
            terminal
                .draw(|f| draw_manager(f, &mut m, None, &theme))
                .unwrap();
            let at = terminal.get_cursor_position().unwrap();
            let buffer = terminal.backend().buffer();
            let line: String = (0..100).map(|x| buffer[(x, at.y)].symbol()).collect();
            // The cursor is on the last character.
            assert_eq!(buffer[at].symbol(), "z", "{line}");
            line
        };
        assert!(cursor("a\u{202e}b\x1bz").contains("a\u{fffd}b\u{fffd}z"));
        cursor("フォルダz");
        cursor(&"\u{202e}/".repeat(60).replace("/", "/z"));
    }

    #[test]
    fn tiny_screens_do_not_panic() {
        let draw_all = |m: &mut Manager| {
            for (w, h) in [(1, 1), (3, 2), (10, 4), (50, 3), (200, 5)] {
                draw(m, w, h);
            }
        };
        let keys = ["", "?", "g", "/", "/a", "*", ".*"];
        for side in [KeyCode::Null, KeyCode::Tab] {
            for keys in keys {
                let mut m = manager();
                press(&mut m, side);
                for c in keys.chars() {
                    press(&mut m, KeyCode::Char(c));
                }
                draw_all(&mut m);
                m.link = Remote::Connecting;
                draw_all(&mut m);
                m.fail("Connection refused");
                draw_all(&mut m);
            }
        }
        let none = || FsPath(Vec::new());
        let mut m = Manager::new(1, "web-1".into(), (none(), none()), channel().0);
        for link in [Remote::Connecting, Remote::Ready] {
            m.link = link;
            m.active = Side::Local;
            draw_all(&mut m);
            m.active = Side::Remote;
            draw_all(&mut m);
        }
    }

    #[test]
    fn only_the_page_with_the_cursor() {
        let names = (0..100).map(|i| entry(&format!("f{i:02}"), Kind::File, 1));
        let mut m = manager_with(names.collect());
        press(&mut m, KeyCode::End);
        let screen = draw(&mut m, 100, 20).join("\n");
        assert!(screen.contains("f99") && screen.contains("f83"));
        // Shorter by a filter: the page is filled again.
        press(&mut m, KeyCode::Char('/'));
        press(&mut m, KeyCode::Char('9'));
        let screen = draw(&mut m, 100, 20);
        assert!(screen[1].contains("/ 9"), "{}", screen[1]);
        assert!(screen[1..].concat().contains("f99"));
        let last = screen[17].split('│').nth(1).unwrap();
        assert!(last.contains("f98") || last.contains("f99"), "{last}");
    }

    #[test]
    fn marks_and_failure_are_shown() {
        let mut m = manager();
        press(&mut m, KeyCode::End);
        press(&mut m, KeyCode::Char(' '));
        let screen = draw(&mut m, 100, 20).join("\n");
        assert!(screen.contains("marked: 1, 1.2G"), "{screen}");
        assert!(screen.contains("*backup.tar"));
        m.link = Remote::Connecting;
        assert!(draw(&mut m, 100, 20).concat().contains("connecting…"));
        m.fail("Connection refused");
        let screen = draw(&mut m, 100, 20).concat();
        assert!(screen.contains("Connection refused"));
        assert!(screen.contains("Press R to try again"));
    }

    #[test]
    fn human_sizes() {
        for (n, text) in [
            (0, "0"),
            (1023, "1023"),
            (4096, "4K"),
            (1288490189, "1.2G"),
            (10 * 1024 + 200, "10K"),
            (1024 * 1024 - 1, "1M"),
            (u64::MAX, "16E"),
        ] {
            assert_eq!(human_size(n), text);
        }
    }

    #[test]
    fn dates() {
        assert_eq!(date(afternoon()), "2026-12-22 14:30");
        assert_eq!(date(i64::MAX), "");
        assert_eq!(utc(1_798_122_600), "2026-12-24 14:30");
        assert_eq!(utc(951_782_400), "2000-02-29 00:00");
        assert_eq!(utc(-1), "1969-12-31 23:59");
        assert_eq!(utc(i64::MAX), "");
        assert_eq!(utc(i64::MIN), "");
    }

    #[test]
    fn long_paths_keep_their_end() {
        assert_eq!(tail("/a/b", 4), "/a/b");
        assert_eq!(tail("/usr/share/doc", 6), "…e/doc");
        assert_eq!(tail("/フォルダ", 5), "…ルダ");
        assert_eq!(tail("abc", 0), "");
    }

    fn chosen(names: &[&str], hidden: usize) -> Chosen {
        let path = |n: &&str| {
            let name = n.trim_end_matches('/').as_bytes();
            (FsPath(b"/var/www".into()).join(name), n.ends_with('/'))
        };
        Chosen {
            folder: FsPath(b"/var/www".into()),
            paths: names.iter().map(path).collect(),
            hidden,
        }
    }

    fn asking(names: &[&str], hidden: usize) -> Manager {
        let mut m = manager();
        m.active = Side::Remote;
        m.dialog = Dialog::ConfirmDelete {
            chosen: chosen(names, hidden),
            count: 214,
        };
        m
    }

    #[test]
    fn question_shows_what_is_deleted() {
        let screen = draw(&mut asking(&["old/"], 0), 100, 24).join("\n");
        let text = "Permanently delete old/ (214 items) on web-1?";
        assert!(screen.contains(text), "{screen}");
        assert!(!screen.contains("NOT"));

        let screen = draw(&mut asking(&["a", "b/", "c"], 2), 100, 24).join("\n");
        for text in ["3 selected (214 items) on web-1?", "  a ", "  b/ ", "  c "] {
            assert!(screen.contains(text), "{text} in\n{screen}");
        }
        assert!(screen.contains("will NOT be deleted: 2"), "{screen}");
        assert!(!screen.contains("more"));
    }

    #[test]
    fn question_fits_a_low_screen() {
        let names: Vec<String> = (0..50).map(|i| format!("n{i:02}")).collect();
        let names: Vec<&str> = names.iter().map(|n| &**n).collect();
        for (h, listed) in [(24, 9), (13, 3), (10, 0)] {
            let screen = draw(&mut asking(&names, 2), 80, h).join("\n");
            for text in ["50 selected", "NOT be deleted: 2", "y yes", "n no"] {
                assert!(screen.contains(text), "{h}: {text} in\n{screen}");
            }
            let found = names.iter().filter(|n| screen.contains(**n)).count();
            assert_eq!(found, listed, "{h}:\n{screen}");
            if listed > 0 {
                assert!(screen.contains(&format!("and {} more", 50 - listed)));
            }
        }
    }

    /// In every language, and down to the smallest screen on which `y` counts.
    #[test]
    fn files_still_to_be_copied_are_always_told() {
        let warn = Theme::by_name("dusk", &Default::default()).warn;
        for code in crate::i18n::bundled() {
            crate::i18n::speaking(code, || {
                let text = tr!(fm_uncopied, 12_345);
                let bare = |s: &str| s.replace(' ', "");
                let mut answered = 0;
                for (w, h) in [80, 45, 30, 20]
                    .into_iter()
                    .flat_map(|w| (5..20).map(move |h| (w, h)))
                {
                    let mut m = asking(&["old/", "new"], 7);
                    m.to_copy = 12_345;
                    let screen = draw(&mut m, w, h);
                    m.pass_time(Duration::from_secs(2));
                    press(&mut m, KeyCode::Char('y'));
                    if matches!(m.dialog, Dialog::ConfirmDelete { .. }) {
                        continue;
                    }
                    answered += 1;
                    let left = usize::from((w - DIALOG.min(w - 2)) / 2) + 1;
                    let inside =
                        |l: &String| l.chars().skip(left).take_while(|c| *c != '│').collect();
                    let shown: Vec<String> = screen.iter().map(inside).collect();
                    assert!(
                        bare(&shown.concat()).contains(&bare(&text)),
                        "{code} {w}x{h}: {text}\n{}",
                        screen.join("\n")
                    );
                }
                assert!(answered > 20, "{code}: {answered}");
            });
        }
        // In the colour of a warning, and not at all if there is nothing.
        let theme = Theme::by_name("dusk", &Default::default());
        for (n, told) in [(3, true), (0, false)] {
            let mut m = asking(&["old/"], 0);
            m.to_copy = n;
            let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
            let draw = |f: &mut Frame| draw_manager(f, &mut m, None, &theme);
            terminal.draw(draw).unwrap();
            let buffer = terminal.backend().buffer();
            let cells = buffer.content();
            let text: String = cells.iter().map(|c| c.symbol()).collect();
            let at = text.find("Still to be copied: 3. They will be lost.");
            assert_eq!(at.is_some(), told);
            if let Some(at) = at {
                let cell = text[..at].chars().count();
                assert_eq!(cells[cell].fg, warn);
            }
        }
    }

    /// Otherwise the user would not know what they agree to.
    #[test]
    fn a_long_name_is_asked_about_in_full() {
        let name = "0123456789".repeat(20) + "日本語" + &" x".repeat(20) + "/";
        for w in [100, 50, 40] {
            let screen = draw(&mut asking(&[&name], 0), w, 24);
            let left = usize::from((w - DIALOG.min(w.saturating_sub(2))) / 2) + 1;
            let inside = |l: &String| l.chars().skip(left).take_while(|c| *c != '│').collect();
            let text: Vec<String> = screen.iter().map(inside).collect();
            let bare = |s: &str| s.replace(' ', "");
            let question = format!("{name} (214 items) on web-1?");
            let text = bare(&text.concat());
            assert!(text.contains(&bare(&question)), "{w}: {screen:#?}");
        }
        for w in 1..30 {
            let lines = wrap(&name, w.max(2));
            assert!(lines.iter().all(|l| util::width(l) <= w.max(2)));
            assert_eq!(lines.concat().replace(' ', ""), name.replace(' ', ""));
        }
    }

    #[test]
    fn report_shows_the_loss_first() {
        let error = |i: usize| (FsPath(format!("/var/www/f{i}").into()), FsError::Denied);
        let mut errors: Vec<_> = (0..MAX_ERRORS - 1).map(error).collect();
        let lost = FsError::Disconnected("broken\npipe\x1b".into());
        errors.push((FsPath(b"/var/www/last".into()), lost));
        let mut m = manager();
        m.active = Side::Remote;
        m.dialog = Dialog::DeleteReport {
            done: 5,
            total: 200,
            cancelled: false,
            errors,
        };
        m.fail("broken pipe");
        let screen = draw(&mut m, 100, 24).join("\n");
        for text in [
            "Deleted: 5 of 200",
            "/var/www/last: disconnected: broken pipe\u{fffd}",
            "/var/www/f0: permission denied",
            "and 91+ more",
        ] {
            assert!(screen.contains(text), "{text} in\n{screen}");
        }
        // Then what to do about it.
        press(&mut m, KeyCode::Esc);
        assert!(
            draw(&mut m, 100, 24)
                .concat()
                .contains("Press R to try again")
        );
    }

    fn naming(text: &str, error: Option<&str>) -> NameInput {
        NameInput {
            parent: FsPath(b"/var/www".into()),
            input: TextArea::new(text),
            error: error.map(str::to_string),
            request: None,
        }
    }

    #[test]
    fn name_dialogs() {
        let mut m = manager();
        m.active = Side::Remote;
        m.dialog = Dialog::Rename {
            from: b"caf\xe9".to_vec(),
            edit: naming("", None),
        };
        let screen = draw(&mut m, 100, 24).join("\n");
        assert!(screen.contains("Rename") && screen.contains("caf\u{fffd}"));
        m.dialog = Dialog::Mkdir(naming("a\x1bb", Some("b already exists")));
        let screen = draw(&mut m, 100, 24).join("\n");
        for text in ["New folder", "a\u{fffd}b", "b already exists"] {
            assert!(screen.contains(text), "{text} in\n{screen}");
        }
    }

    #[test]
    fn dialogs_on_tiny_screens() {
        let delete = |request| Dialog::Deleting {
            folder: FsPath(b"/a".into()),
            done: 1,
            total: 2,
            cancel: Default::default(),
            request,
        };
        for i in 0..6 {
            for (w, h) in [(1, 1), (3, 2), (10, 4), (12, 7), (50, 3), (200, 5)] {
                let mut m = asking(&["a/", "日本語"], 3);
                m.notice = Some("日本語".into());
                match i {
                    0 => {}
                    1 => m.dialog = Dialog::Mkdir(naming("日本", None)),
                    2 => m.dialog = delete(1),
                    3 => {
                        m.dialog = Dialog::Counting {
                            chosen: chosen(&["a"], 0),
                            cancel: Default::default(),
                            request: 1,
                        }
                    }
                    4 => {
                        let from = b"a".to_vec();
                        let edit = naming("日本", Some("日本"));
                        m.dialog = Dialog::Rename { from, edit };
                    }
                    _ => {
                        m.dialog = Dialog::DeleteReport {
                            done: 1,
                            total: 3,
                            cancelled: true,
                            errors: vec![(FsPath(b"/a".into()), FsError::Denied)],
                        }
                    }
                }
                draw(&mut m, w, h);
            }
        }
    }

    #[test]
    fn notice_takes_the_place_of_the_hints() {
        let mut m = manager();
        let hints = draw(&mut m, 120, 20)[19].clone();
        for text in ["r rename", "n new folder", "d del"] {
            assert!(hints.contains(text), "{hints}");
        }
        m.notice = Some("Deleted: 2 items".into());
        assert_eq!(draw(&mut m, 120, 20)[19].trim(), "Deleted: 2 items");
        press(&mut m, KeyCode::Down);
        assert_eq!(draw(&mut m, 120, 20)[19], hints);
        press(&mut m, KeyCode::Char('?'));
        let help = draw(&mut m, 80, 24).join("\n");
        for text in ["create a folder", "rename what", "d Delete", "q  "] {
            assert!(help.contains(text), "{text} in\n{help}");
        }
    }

    /// On any screen either all that matters can be read, or `y` does nothing.
    #[test]
    fn question_is_whole_or_not_asked() {
        let long = "0123456789".repeat(25) + "/";
        let wide = "とても長い日本語のフォルダー名".repeat(6) + "/";
        let bare = |s: &str| s.replace(' ', "");
        let mut sizes = (0, 0);
        for names in [
            vec!["a/"],
            vec![&*long],
            vec![&*wide],
            vec!["a", &*wide, "b"],
        ] {
            for (w, h) in (1..70)
                .step_by(11)
                .flat_map(|w| [1, 3, 5, 6, 7, 8, 9, 10, 13, 17].map(|h| (w, h)))
            {
                let mut m = asking(&names, 7);
                let screen = draw(&mut m, w, h);
                m.pass_time(Duration::from_secs(2));
                press(&mut m, KeyCode::Char('y'));
                // There is no thread, so the dialog is just closed.
                if matches!(m.dialog, Dialog::ConfirmDelete { .. }) {
                    sizes.0 += 1;
                    if w > 30 && h > 9 {
                        panic!("{w}x{h} is enough:\n{}", screen.join("\n"));
                    }
                    continue;
                }
                sizes.1 += 1;
                let left = usize::from((w - DIALOG.min(w.saturating_sub(2))) / 2) + 1;
                let inside = |l: &String| l.chars().skip(left).take_while(|c| *c != '│').collect();
                let text = bare(&screen.iter().map(inside).collect::<Vec<String>>().concat());
                let mut parts = vec![
                    "(214 items)",
                    "on web-1?",
                    "NOT be deleted: 7",
                    "y yes n no",
                ];
                let first = if names.len() == 1 {
                    names[0]
                } else {
                    "3 selected"
                };
                let start: String = first.chars().take(3).collect();
                parts.extend([&*start, if names.len() == 1 { "/" } else { "" }]);
                for part in parts {
                    assert!(
                        text.contains(&bare(part)),
                        "{w}x{h}: {part}\n{}",
                        screen.join("\n")
                    );
                }
            }
        }
        assert!(sizes.0 > 0 && sizes.1 > 0);
        let screen = draw(&mut asking(&["a/"], 0), 60, 5).join("\n");
        assert!(screen.contains("too small"), "{screen}");
    }

    #[test]
    fn shortened_names_keep_both_ends() {
        let mut m = asking(&[&("start-".to_string() + &"x".repeat(240) + "-end/")], 1);
        let screen = draw(&mut m, 60, 10).join("\n");
        for text in ["start-", "…", "-end/", "(214 items)"] {
            assert!(screen.contains(text), "{text} in\n{screen}");
        }
    }

    /// Its two characters together are wider than each by itself.
    #[test]
    fn a_heart_can_be_deleted() {
        for name in ["❤️.txt", &"❤️".repeat(60)] {
            for (w, h) in [(100, 24), (60, 24), (40, 24)] {
                let mut m = asking(&[name], 0);
                let screen = draw(&mut m, w, h).join("\n");
                assert!(screen.contains("(214"), "{w}: {screen}");
            }
            for w in 2..20 {
                let lines = wrap(name, w);
                assert!(lines.iter().all(|l| util::width(l) <= w), "{lines:?}");
                assert_eq!(lines.concat(), name);
            }
        }
        assert_eq!(wrap("one two  three", 4), ["one ", "two ", "thre", "e"]);
        assert_eq!(wrap("one two", 3), ["one", "two"]);
        assert_eq!(wrap("", 3), [""]);
    }

    #[test]
    fn folder_of_a_name_keeps_its_end() {
        let mut m = manager();
        m.active = Side::Remote;
        let parent = FsPath(format!("/{}/the-end", "long/".repeat(20)).into());
        for old in [None, Some(b"old".to_vec())] {
            let edit = NameInput {
                parent: parent.clone(),
                ..naming("new", None)
            };
            m.dialog = match old {
                None => Dialog::Mkdir(edit),
                Some(from) => Dialog::Rename { from, edit },
            };
            for w in [100, 60, 40] {
                let screen = draw(&mut m, w, 24).join("\n");
                assert!(screen.contains("/the-end"), "{w}: {screen}");
            }
        }
    }
}
