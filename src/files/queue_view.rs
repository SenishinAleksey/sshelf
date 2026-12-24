//! Draws the queue: its window, and the line about the progress in other windows.

use super::copy::InPlaceWhy;
use super::fs::{Kind, Meta};
use super::manager::safe;
use super::path::display_name;
use super::queue::{Direction, Item, Page, Progress, Question, Queue, SkipWhy, State};
use super::queue_window::{Ask, NewName, QueueView};
use super::view::{
    Rows, SHORTEST_NAME, clip, date, draw_box, draw_input, human_size, scaled, shorten, tail,
    text_width, wrapped,
};
use crate::theme::Theme;
use crate::ui::{fmt_dur, hints};
use crate::util;
use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Paragraph};

/// Below this width the host is only in the details.
const WITH_HOST: u16 = 70;
const HOST_WIDTH: u16 = 16;
/// "1023K" and two spaces before it.
const SIZE_WIDTH: u16 = 7;
/// The lines about the selected item.
const DETAILS: u16 = 7;
const BAR: usize = 12;
/// Rather than less of a name than this, other parts of the line are left out.
const NAME: usize = 16;

// ---------------------------------------------------------------- progress

/// Whether everything that is left waits for an answer or a login.
pub fn is_idle(p: &Progress) -> bool {
    p.asking + p.logging_in > 0 && p.waiting == 0 && p.size == 0 && !p.incomplete
}

fn percent(p: &Progress) -> u64 {
    (u128::from(p.done) * 100 / u128::from(p.size.max(1))) as u64
}

/// "58%", or "~58%" while there are files whose sizes are not known.
pub fn percent_text(p: &Progress) -> String {
    format!("{}{}%", if p.incomplete { "~" } else { "" }, percent(p))
}

pub fn arrow(dir: Direction) -> &'static str {
    match dir {
        Direction::Upload => "↑",
        Direction::Download => "↓",
    }
}

fn rate(bytes: u64) -> String {
    let (value, power) = scaled(bytes);
    let unit = tr!(fm_rates).split_whitespace().nth(power);
    format!("{value} {}", unit.unwrap_or_default())
}

/// What is copied, how far it is, and how many wait for a login or an answer, in one
/// line.
pub fn progress_line(p: &Progress, width: usize, t: &Theme) -> Line<'static> {
    let asking = (p.asking > 0).then(|| tr!(fm_asking, p.asking));
    let logging_in = (p.logging_in > 0).then(|| tr!(fm_logging_in, p.logging_in));
    let warn = Style::new().fg(t.warn);
    if is_idle(p) {
        let room = width.saturating_sub(1);
        let (first, style) = match (logging_in, asking) {
            (Some(logins), Some(asking)) => {
                let logins = format!("{logins}   ");
                // On a narrow screen only what the user has to do.
                if util::width(&logins) + util::width(&asking) <= room {
                    return Line::from(vec![
                        Span::styled(format!(" {logins}"), t.dim()),
                        Span::styled(asking, warn),
                    ]);
                }
                (asking, warn)
            }
            (Some(logins), None) => (logins, t.accent()),
            (None, asking) => (asking.unwrap_or_default(), warn),
        };
        return Line::styled(format!(" {}", clip(&first, room)), style);
    }
    let full = (percent(p) as usize * BAR / 100).min(BAR);
    let eta = match p.eta {
        Some(eta) => Some(format!("~{}", fmt_dur(eta.as_secs()))),
        // The size is not known yet, and so neither is the time.
        None => p.incomplete.then(|| tr!(fm_counting).to_string()),
    };
    // In the order in which they give way on a narrow screen.
    let mut parts = [
        eta.map(|eta| (4, format!("  {eta}"), t.dim())),
        Some((
            1,
            format!("  {}{}", "█".repeat(full), "░".repeat(BAR - full)),
            t.accent(),
        )),
        (p.rate > 0).then(|| (3, format!("  {}", rate(p.rate)), Style::new())),
        (p.waiting > 0).then(|| (5, format!("   {}", tr!(fm_queued, p.waiting)), t.dim())),
        logging_in.map(|text| (6, format!("   {text}"), t.dim())),
        asking.map(|text| (7, format!("   {text}"), warn)),
        Some((2, format!(" {}", percent_text(p)), Style::new())),
    ];
    let name = util::width(&p.name).min(NAME);
    let taken = |parts: &[Option<(u8, String, Style)>]| {
        let parts = parts.iter().flatten();
        3 + parts.map(|(_, s, _)| util::width(s)).sum::<usize>()
    };
    for i in 0..parts.len() {
        if taken(&parts) + name <= width {
            break;
        }
        parts[i] = None;
    }
    let room = width.saturating_sub(taken(&parts));
    let mut spans = vec![
        Span::styled(format!(" {} ", arrow(p.dir)), t.accent()),
        Span::raw(clip(&p.name, room)),
    ];
    let mut parts: Vec<_> = parts.into_iter().flatten().collect();
    parts.sort_by_key(|(place, ..)| *place);
    spans.extend(
        parts
            .into_iter()
            .map(|(_, s, style)| Span::styled(s, style)),
    );
    Line::from(spans)
}

// ---------------------------------------------------------------- the window

/// Takes the whole screen.
pub fn draw_queue(f: &mut Frame, v: &mut QueueView, queue: &Queue, t: &Theme) {
    let area = f.area();
    f.render_widget(Block::new().style(t.base()), area);
    let progress = queue.progress();
    let keys = key_lines(
        &[
            ("↑↓", tr!(h_move), true),
            ("Enter", tr!(h_answer), true),
            ("d", tr!(h_cancel), true),
            ("D", tr!(h_cancel_all), true),
            ("r", tr!(h_retry), true),
            ("C", tr!(h_clear_done), true),
            ("Esc", tr!(h_close), true),
        ],
        area.width.into(),
        t,
    );
    let details = DETAILS.min(area.height / 3);
    let [main, below, middle, bottom] = Layout::vertical([
        Constraint::Min(3),
        Constraint::Length(details),
        Constraint::Length(progress.is_some().into()),
        Constraint::Length((keys.len() as u16).min(area.height / 4)),
    ])
    .areas(area);
    if let Some(progress) = &progress {
        f.render_widget(progress_line(progress, middle.width.into(), t), middle);
    }
    f.render_widget(Paragraph::new(keys), bottom);

    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(t.accent))
        .title(Span::styled(format!(" {} ", tr!(q_title)), t.title()));
    let inner = block.inner(main);
    let page = v.look(queue, inner.height.into());
    let block = match page.total {
        0 => block,
        n => block.title_bottom(Line::styled(format!(" {} / {n} ", page.row + 1), t.dim())),
    };
    f.render_widget(block, main);
    if page.total == 0 {
        f.render_widget(Line::styled(tr!(q_empty), t.dim()), inner);
    }
    draw_items(f, &page, inner, t);
    if let Some(item) = page.items.get(page.row - page.offset) {
        let width = usize::from(below.width.saturating_sub(2));
        let inside = Rect {
            x: below.x + 1,
            width: width as u16,
            ..below
        };
        f.render_widget(
            Paragraph::new(details_of(item, width, below.height.into(), t)),
            inside,
        );
    }

    let mut whole = false;
    if let Some(ask) = &v.ask {
        match &ask.rename {
            Some(edit) => draw_new_name(f, ask, edit, t),
            None => whole = draw_ask(f, ask, v.reading.done(), t),
        }
    } else if v.confirm_cancel {
        let text = tr!(q_cancel_all, queue.unfinished(None));
        let top = wrapped(&text, text_width(f), Style::new()).collect();
        let keys = Line::from(vec![
            Span::styled(" y", t.key()),
            Span::raw(tr!(yes)),
            Span::styled("n", t.key()),
            Span::raw(tr!(no)),
        ]);
        draw_box(f, tr!(h_cancel_all), top, Rows::none(), vec![keys], t);
    }
    v.reading.drawn(whole);
}

/// The keys in as many lines as they need; those that do nothing now are dim.
fn key_lines(keys: &[(&str, &str, bool)], width: usize, t: &Theme) -> Vec<Line<'static>> {
    let mut lines: Vec<Line> = Vec::new();
    for (key, what, works) in keys {
        let mut one = hints(t, &[(key, what)]);
        if !works {
            one.spans.iter_mut().for_each(|s| s.style = t.dim());
        }
        match lines.last_mut() {
            // The two spaces at its end may be cut off.
            Some(line) if line.width() + one.width() <= width + 3 => {
                line.spans.extend(one.spans.drain(1..));
            }
            _ => lines.push(one),
        }
    }
    lines
}

fn state_text(item: &Item) -> String {
    match &item.state {
        State::Waiting => tr!(q_waiting).into(),
        State::LoggingIn(_) => tr!(q_logging_in).into(),
        State::Copying if item.size > 0 => {
            let percent = u128::from(item.done) * 100 / u128::from(item.size);
            format!("{} {}%", tr!(q_copying), percent.min(100))
        }
        State::Copying => tr!(q_copying).into(),
        State::Asking(_) => tr!(q_asking).into(),
        State::Done(None) => tr!(q_done).into(),
        State::Done(Some(_)) => format!("{} ⚠", tr!(q_done)),
        State::Skipped(_) => tr!(q_skipped).into(),
        State::Failed { .. } => tr!(q_failed).into(),
        State::Cancelled => tr!(q_cancelled).into(),
    }
}

fn state_style(state: &State, t: &Theme) -> Style {
    match state {
        State::Copying | State::LoggingIn(_) => t.accent(),
        State::Asking(_) | State::Done(Some(_)) => Style::new().fg(t.warn),
        State::Done(None) => Style::new().fg(t.ok),
        State::Failed { .. } => Style::new().fg(t.err),
        State::Waiting | State::Skipped(_) | State::Cancelled => t.dim(),
    }
}

fn draw_items(f: &mut Frame, page: &Page, area: Rect, t: &Theme) {
    let states = [
        tr!(q_waiting),
        tr!(q_logging_in),
        tr!(q_asking),
        tr!(q_done),
        tr!(q_skipped),
        tr!(q_failed),
        tr!(q_cancelled),
    ];
    let widest = states.iter().map(|s| util::width(s)).max().unwrap_or(0);
    // Together with " 100%", and two spaces before it.
    let state = widest.max(util::width(tr!(q_copying)) + 5) + 2;
    let host = if area.width < WITH_HOST {
        0
    } else {
        HOST_WIDTH
    };
    let columns = [
        Constraint::Length(2),
        Constraint::Length(host),
        Constraint::Min(0),
        Constraint::Length(SIZE_WIDTH),
        Constraint::Length(state as u16),
    ];
    for (i, (item, line)) in page.items.iter().zip(area.rows()).enumerate() {
        if page.offset + i == page.row {
            f.buffer_mut().set_style(line, t.selected());
        }
        let [dir, host, name, size, state] = Layout::horizontal(columns).areas(line);
        f.render_widget(Span::styled(arrow(item.dir), t.accent()), dir);
        let room = usize::from(host.width.saturating_sub(1));
        let text = clip(&display_name(item.host.as_bytes()), room);
        f.render_widget(Span::styled(text, t.dim()), host);
        let mut text = display_name(item.from.file_name());
        if item.is_dir {
            text.push('/');
        }
        f.render_widget(Span::raw(clip(&text, name.width.into())), name);
        if !item.is_dir {
            let text = Line::raw(human_size(item.size)).alignment(Alignment::Right);
            f.render_widget(text, size);
        }
        let text = format!("  {}", state_text(item));
        f.render_widget(Span::styled(text, state_style(&item.state, t)), state);
    }
}

/// Where the target is, as the texts about it need that: "on web-1".
pub fn target_place(host: &str, dir: Direction) -> String {
    match dir {
        Direction::Upload => tr!(q_on_host, display_name(host.as_bytes())),
        Direction::Download => tr!(q_on_this_computer).into(),
    }
}

fn details_of(item: &Item, width: usize, height: usize, t: &Theme) -> Vec<Line<'static>> {
    let width = width.max(1);
    let host = display_name(item.host.as_bytes());
    let here = tr!(tr_local).to_string();
    let (from, to) = match item.dir {
        Direction::Upload => (here, host),
        Direction::Download => (host, here),
    };
    let path = |before: &str, place: String, path: String| {
        let before = format!("{before}{place}: ");
        let room = width.saturating_sub(util::width(&before));
        Line::raw(clip(&(before + &tail(&path, room)), width))
    };
    let mut lines = vec![
        path("  ", from, item.from.display()),
        path("→ ", to, item.to.display()),
    ];
    let warn = Style::new().fg(t.warn);
    let (reason, style) = match &item.state {
        State::Failed { message, .. } => (safe(message), Style::new().fg(t.err)),
        State::Done(Some(warning)) => (safe(warning), warn),
        State::Skipped(why) => (skip_reason(*why).into(), t.dim()),
        _ => (String::new(), t.dim()),
    };
    // What the user may have to remove, with a line for each path.
    let mut left: Vec<Line> = Vec::new();
    if item.leftovers().next().is_some() {
        let text = tr!(q_leftover, target_place(&item.host, item.dir), "");
        left.extend(wrapped(text.trim_end(), width, warn));
        let paths = item.leftovers().map(|p| tail(&p.display(), width));
        left.extend(paths.map(|p| Line::styled(p, warn)));
    }
    if !reason.is_empty() {
        // A server may say very much, but not at the expense of the rest.
        let room = height.saturating_sub(lines.len() + left.len()).max(1);
        let mut reason: Vec<_> = wrapped(&reason, width, style).collect();
        if reason.len() > room {
            reason.truncate(room);
            if let Some(last) = reason.last_mut() {
                *last = Line::styled(clip(&format!("{last}…"), width), style);
            }
        }
        lines.extend(reason);
    }
    lines.extend(left);
    lines
}

fn skip_reason(why: SkipWhy) -> &'static str {
    match why {
        SkipWhy::User => tr!(q_skip_user),
        SkipWhy::LinkToFolder => tr!(q_skip_link),
        SkipWhy::BrokenLink => tr!(q_skip_broken),
        SkipWhy::Special => tr!(q_skip_special),
        SkipWhy::BadName => tr!(q_skip_name),
    }
}

// ---------------------------------------------------------------- the question

/// "1.2G  2026-12-21 09:15".
fn version(m: &Meta) -> String {
    let what = match m.kind {
        Kind::File => human_size(m.size),
        Kind::Dir => tr!(q_folder).into(),
        Kind::Symlink => tr!(q_skip_broken).into(),
        Kind::Other => tr!(q_skip_special).into(),
    };
    let date = m.mtime.map(date).unwrap_or_default();
    format!("{what}  {date}").trim_end().to_string()
}

/// What is asked, with the name cut to `room` cells.
fn ask_text(ask: &Ask, room: usize, width: usize, t: &Theme) -> Vec<Line<'static>> {
    let item = &ask.item;
    let bold = Style::new().add_modifier(Modifier::BOLD);
    let warn = Style::new().fg(t.warn);
    let name = shorten(&display_name(item.to.file_name()), room);
    let place = target_place(&item.host, item.dir);
    let folder = item.to.parent().map(|p| p.display()).unwrap_or_default();
    let folder = Line::styled(tail(&folder, width), t.dim());
    let mut lines = Vec::new();
    match &ask.question {
        Question::Exists { source, target } => {
            lines.extend(wrapped(&tr!(q_exists, name, place), width, bold));
            lines.push(folder);
            let labels = [tr!(q_new), tr!(q_old)];
            let widest = labels.iter().map(|s| util::width(s)).max().unwrap_or(0);
            for (label, meta) in labels.into_iter().zip([source, target]) {
                let text = format!("{}  {}", util::pad(label, widest), version(meta));
                lines.extend(wrapped(&text, width, Style::new()));
            }
            if item.is_mixed_with(target) {
                lines.extend(wrapped(tr!(q_no_replace), width, warn));
            }
        }
        Question::InPlace(why) => {
            lines.extend(wrapped(&tr!(q_in_place, name, place), width, bold));
            lines.push(folder);
            let why = match why {
                InPlaceWhy::FolderNotWritable => tr!(q_why_folder),
                InPlaceWhy::OwnerChanges => tr!(q_why_owner),
            };
            lines.extend(wrapped(why, width, Style::new()));
            lines.extend(wrapped(tr!(q_in_place_warning), width, warn));
        }
    }
    lines
}

/// Whether all of the question is on the screen, with its keys. On a small one the
/// middle of a long name is left out, and nothing else.
fn draw_ask(f: &mut Frame, ask: &Ask, read: bool, t: &Theme) -> bool {
    let width = text_width(f);
    let what = |key| match key {
        'o' | 'O' => tr!(h_replace),
        'w' | 'W' => tr!(h_overwrite),
        's' | 'S' => tr!(h_skip),
        'N' => tr!(h_number),
        _ => tr!(h_other_name),
    };
    let line = |keys: &str| {
        let keys: Vec<_> = keys.chars().map(|c| (c.to_string(), c)).collect();
        let works = |c| read || !Ask::needs_reading(c);
        let keys: Vec<_> = keys
            .iter()
            .map(|(s, c)| (&**s, what(*c), works(*c)))
            .collect();
        key_lines(&keys, width, t)
    };
    let (one, all) = ask.keys();
    let mut bottom = line(one);
    bottom.extend(wrapped(tr!(q_for_all), width, t.dim()));
    bottom.extend(line(all));

    // Besides the border and the empty line, see `draw_box`.
    let height = usize::from(f.area().height.saturating_sub(5)).saturating_sub(bottom.len());
    let full = util::width(&display_name(ask.item.to.file_name()));
    let rooms = [full, width * 3, width * 2, width, width / 2, SHORTEST_NAME];
    let rooms = rooms.into_iter().filter(|r| *r <= full.min(width * height));
    // Without the spaces at the end.
    let end = |l: &Line| util::width(l.to_string().trim_end());
    let fits = |lines: &Vec<Line>| {
        lines.len() <= height && lines.iter().chain(&bottom).all(|l| end(l) <= width)
    };
    let mut texts = rooms.map(|room| ask_text(ask, room, width, t));
    match texts.find(fits) {
        Some(top) => {
            draw_box(f, tr!(q_title), top, Rows::none(), bottom, t);
            true
        }
        None => {
            let small = wrapped(tr!(fm_too_small), width, Style::new().fg(t.warn));
            draw_box(
                f,
                tr!(q_title),
                small.collect(),
                Rows::none(),
                Vec::new(),
                t,
            );
            false
        }
    }
}

fn draw_new_name(f: &mut Frame, ask: &Ask, edit: &NewName, t: &Theme) {
    let width = text_width(f);
    let item = &ask.item;
    let folder = item.to.parent().map(|p| p.display()).unwrap_or_default();
    let old = clip(&display_name(item.to.file_name()), width);
    let hint = match edit.bad {
        true => Line::styled(tr!(fm_bad_name), Style::new().fg(t.err)),
        false => hints(t, &[("Enter", tr!(h_save)), ("Esc", tr!(h_cancel))]),
    };
    let above = vec![tail(&folder, width), old];
    draw_input(f, tr!(h_other_name), above, &edit.input, hint, t);
}

/// In the last line of the screen, before sshelf waits for the copying to stop.
pub fn draw_stopping(f: &mut Frame, t: &Theme) {
    let bottom = f.area().rows().next_back().unwrap_or_default();
    f.render_widget(Clear, bottom);
    let line = Line::styled(format!(" {}", tr!(st_stopping)), Style::new().fg(t.warn));
    f.render_widget(Paragraph::new(line).style(t.base()), bottom);
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::files::path::FsPath;
    use crate::files::queue_window::tests::Bench;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::KeyCode;
    use std::time::Duration;

    fn theme() -> Theme {
        Theme::by_name("dusk", &Default::default())
    }

    fn draw(b: &mut Bench, w: u16, h: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        let t = theme();
        terminal
            .draw(|f| draw_queue(f, &mut b.view, &b.queue, &t))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let line = |y| (0..w).map(|x| buffer[(x, y)].symbol()).collect();
        (0..h).map(line).collect::<Vec<String>>().join("\n")
    }

    fn progress() -> Progress {
        Progress {
            name: "backup.tar".into(),
            dir: Direction::Upload,
            done: 58,
            size: 100,
            rate: 24 * 1024 * 1024,
            eta: Some(Duration::from_secs(20)),
            waiting: 2,
            logging_in: 0,
            asking: 0,
            incomplete: false,
        }
    }

    fn line(p: &Progress, width: usize) -> String {
        let text = progress_line(p, width, &theme()).to_string();
        assert!(util::width(&text) <= width, "{width}: {text}");
        text
    }

    #[test]
    fn progress_in_a_line() {
        let mut p = progress();
        let text = line(&p, 100);
        assert_eq!(
            text,
            " ↑ backup.tar  ██████░░░░░░ 58%  24 MB/s  ~20s   queued: 2"
        );
        p.asking = 3;
        p.dir = Direction::Download;
        let text = line(&p, 100);
        for part in ["↓", "58%", "queued: 2", "waiting for an answer: 3 — Q"] {
            assert!(text.contains(part), "{part} in {text}");
        }
        // What the user has to do is the last to go.
        let text = line(&p, 55);
        assert!(text.contains("backup.tar") && text.contains("answer: 3 — Q"));
        for width in 0..100 {
            line(&p, width.max(4));
        }
        // The time cannot be known before the size.
        p.incomplete = true;
        p.eta = None;
        assert!(line(&p, 120).contains("counting…"));
        // On a narrow screen only this tells that the number is not final.
        let text = line(&p, 60);
        assert!(
            text.contains(" ~58%") && !text.contains("counting"),
            "{text}"
        );
        // Nothing is being copied.
        (p.incomplete, p.waiting, p.size, p.done) = (false, 0, 0, 0);
        assert_eq!(line(&p, 100), " waiting for an answer: 3 — Q");
    }

    #[test]
    fn login_in_the_line() {
        let mut p = progress();
        p.logging_in = 4;
        p.asking = 3;
        let text = line(&p, 120);
        assert!(
            text.ends_with("queued: 2   logging in: 4   waiting for an answer: 3 — Q"),
            "{text}"
        );
        for width in 0..120 {
            line(&p, width.max(4));
        }
        // Nothing is being copied.
        (p.waiting, p.size, p.done) = (0, 0, 0);
        assert!(is_idle(&p));
        assert_eq!(
            line(&p, 100),
            " logging in: 4   waiting for an answer: 3 — Q"
        );
        assert_eq!(line(&p, 40), " waiting for an answer: 3 — Q");
        p.asking = 0;
        assert!(is_idle(&p));
        assert_eq!(line(&p, 100), " logging in: 4");
    }

    /// The question about writing over `to/a`.
    fn in_place(owner: bool) -> Bench {
        let mut b = Bench::conflicts(&["a"]);
        if owner {
            b.faults.lock().unwrap().owner_override = Some((12345, 12345));
        } else {
            b.faults.lock().unwrap().deny_create = true;
        }
        b.key(KeyCode::Enter);
        b.read();
        b.press("o");
        b.settle();
        b.look();
        b.key(KeyCode::Enter);
        b
    }

    #[test]
    fn in_place_warning_is_drawn() {
        for (owner, why) in [
            (false, "does not allow creating files"),
            (true, "another user or group"),
        ] {
            let mut b = in_place(owner);
            let screen = draw(&mut b, 100, 24);
            for text in [
                "The file will be left incomplete if copying is interrupted.",
                "a on web-1 cannot be replaced",
                "w write over",
                "W write over",
                why,
            ] {
                assert!(screen.contains(text), "{text} in\n{screen}");
            }
            assert!(!screen.contains("o replace") && !screen.contains("other name"));
        }
    }

    #[test]
    fn both_versions_are_drawn() {
        let mut b = Bench::conflicts(&["a"]);
        b.key(KeyCode::Enter);
        let screen = draw(&mut b, 100, 24);
        let year = date(1_800_000_000)[..2].to_string();
        for text in [
            "a already exists on web-1",
            &format!("New       3  {year}"),
            &format!("Existing  3  {year}"),
            "o replace  s skip  r other name",
            "O replace  S skip  N number",
        ] {
            assert!(screen.contains(text), "{text} in\n{screen}");
        }
        b.press("r");
        let screen = draw(&mut b, 100, 24);
        assert!(screen.contains("› a (1)"), "{screen}");
    }

    /// On any screen either the question can be read, or it cannot be answered with
    /// what overwrites.
    #[test]
    fn question_is_whole_or_not_answered() {
        let mut seen = [false, false];
        for (w, h) in (1..110)
            .step_by(9)
            .flat_map(|w| [1, 3, 5, 9, 12, 14, 17, 20, 24, 40].map(|h| (w, h)))
        {
            for mut b in [
                Bench::conflicts(&[&"long-name-".repeat(20)]),
                in_place(false),
            ] {
                b.key(KeyCode::Enter);
                draw(&mut b, w, h);
                b.view.reading.pass_time(Duration::from_secs(2));
                let screen = draw(&mut b, w, h);
                let whole = b.view.reading.done();
                seen[usize::from(whole)] = true;
                assert!(whole || w < 40 || h < 20, "{w}x{h} is enough:\n{screen}");
                if whole {
                    let in_place = b.view.ask.as_ref().unwrap().keys().0 == "ws";
                    let left = usize::from((w - 64.min(w.saturating_sub(2))) / 2) + 1;
                    let inside = |l: &str| {
                        let inside = l.chars().skip(left).take_while(|c| *c != '│');
                        inside.filter(|c| *c != ' ').collect::<String>()
                    };
                    let text: String = screen.lines().map(inside).collect();
                    let parts = match in_place {
                        true => ["incompleteifcopying", "Wwriteover", "Sskip"],
                        false => ["Existing3", "Oreplace", "Nnumberthenames"],
                    };
                    for part in parts {
                        assert!(text.contains(part), "{w}x{h}: {part} in\n{screen}");
                    }
                }
            }
        }
        assert_eq!(seen, [true, true]);
    }

    /// Long paths do not push out why it failed, nor does a long reason the paths.
    #[test]
    fn details_have_the_reason_and_the_leftovers() {
        let mut b = Bench::new();
        b.put("from/a", "text");
        b.copy(&["a"]);
        let mut item = b.queue.items().remove(0);
        let long = |name: &str| FsPath(format!("/{}/{name}", "folder/".repeat(60)).into_bytes());
        for reason in ["disk full".to_string(), "disk full ".repeat(200)] {
            item.leftover = Some(long("one.part"));
            item.state = State::Failed {
                message: reason,
                leftover: Some(long("two.part")),
                no_connection: false,
            };
            for width in [60, 100] {
                let lines = details_of(&item, width, DETAILS.into(), &theme());
                assert!(lines.len() <= DETAILS.into(), "{lines:?}");
                assert!(lines.iter().all(|l| l.width() <= width));
                let texts: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
                assert!(texts[2].starts_with("disk full"), "{texts:?}");
                let n = texts.len();
                assert!(texts[n - 3].contains("temporary file"), "{texts:?}");
                assert!(texts[n - 2].ends_with("/two.part"), "{texts:?}");
                assert!(texts[n - 1].ends_with("/one.part"), "{texts:?}");
            }
        }
    }

    #[test]
    fn leftover_and_reason_are_drawn() {
        let mut b = Bench::new();
        b.put("from/a", "text");
        {
            let mut faults = b.faults.lock().unwrap();
            let lost = crate::files::fs::FsError::Disconnected("bro\x1b[2Jken".into());
            faults.fail_write_after = Some((1, lost));
        }
        b.copy(&["a"]);
        let temp = |b: &Bench| {
            let item = b.queue.items().remove(0);
            let left: Vec<FsPath> = item.leftovers().cloned().collect();
            assert_eq!(left.len(), 1);
            left[0].display()
        };
        let first = temp(&b);
        assert!(first.contains(".sshelf-"));
        let bare = |s: &str| s.replace([' ', '\n'], "");
        // A long path, as on macOS, is shortened from the left.
        let end = bare(&first[first.len().saturating_sub(40)..]);
        let screen = draw(&mut b, 90, 24);
        assert!(screen.contains("error") && screen.contains("bro\u{fffd}[2Jken"));
        assert!(screen.contains("temporary file may be left on web-1"));
        assert!(bare(&screen).contains(&end), "{screen}");
        // Still after a retry that went well.
        *b.faults.lock().unwrap() = Default::default();
        b.queue.retry(b.view.id.unwrap());
        b.settle();
        assert_eq!(temp(&b), first);
        let screen = draw(&mut b, 90, 24);
        assert!(screen.contains("done") && bare(&screen).contains(&end));
    }

    #[test]
    fn list_is_drawn_safely() {
        let evil = "\x1b[2Jevil\u{202e}";
        let mut b = Bench::conflicts(&[evil, "b"]);
        let mut screen = draw(&mut b, 100, 24);
        for text in [
            "evil",
            "web-1",
            "needs an answer",
            " 1 / 2 ",
            "d cancel",
            "C clear",
        ] {
            assert!(screen.contains(text), "{text} in\n{screen}");
        }
        b.key(KeyCode::Enter);
        screen += &draw(&mut b, 100, 24);
        b.press("r");
        screen += &draw(&mut b, 100, 24);
        assert!(!screen.contains(['\x1b', '\u{202e}']));
    }

    #[test]
    fn tiny_screens() {
        for (w, h) in [(1, 1), (3, 2), (10, 4), (12, 7), (50, 3), (200, 5)] {
            draw(&mut Bench::new(), w, h);
            let mut b = Bench::conflicts(&["日本語", "b"]);
            for key in ["", "D", "n"] {
                b.press(key);
                draw(&mut b, w, h);
            }
            b.key(KeyCode::Enter);
            draw(&mut b, w, h);
            b.press("r");
            draw(&mut b, w, h);
        }
        assert!(draw(&mut Bench::new(), 80, 24).contains("The queue is empty"));
    }
}
