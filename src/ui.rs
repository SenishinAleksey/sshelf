//! Drawing. Everything here is a pure function of `App` state, except that
//! the list area and scroll offset are recorded for mouse hit-testing.

use crate::app::{App, Level, Mode, Row, Transfer};
use crate::files::queue_view::{draw_queue, is_idle, percent_text};
use crate::files::view::{draw_manager, wrap};
use crate::form::{HostForm, Kind};
use crate::i18n::{Noun, count};
use crate::meta::ago;
use crate::probe::Ping;
use crate::sshconfig::parse::BlockKind;
use crate::theme::Theme;
use crate::util;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, List, ListItem, ListState, Paragraph, Wrap};

pub fn draw(f: &mut Frame, app: &mut App) {
    let t = app.theme.clone();
    let whole_screen = match &mut app.mode {
        Mode::Files(m) => {
            draw_manager(f, m, app.queue.progress().as_ref(), &t);
            true
        }
        Mode::Queue(v) => {
            draw_queue(f, v, &app.queue, &t);
            true
        }
        _ => false,
    };
    if whole_screen {
        if app.status.is_some() {
            let bottom = f.area().rows().next_back().unwrap_or_default();
            f.render_widget(Clear, bottom);
            f.render_widget(Block::new().style(t.base()), bottom);
            draw_bottom(f, app, bottom, &t);
        }
        return;
    }
    f.render_widget(Block::new().style(t.base()), f.area());
    let [top, main, bottom] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(3),
        Constraint::Length(1),
    ])
    .areas(f.area());
    draw_top(f, app, top, &t);
    let [left, right] =
        Layout::horizontal([Constraint::Percentage(42), Constraint::Percentage(58)]).areas(main);
    draw_list(f, app, left, &t);
    draw_details(f, app, right, &t);
    draw_bottom(f, app, bottom, &t);

    let mode = std::mem::replace(&mut app.mode, Mode::Normal);
    match &mode {
        Mode::Form(form, picker) => {
            draw_form(f, form, &t);
            if let Some(p) = picker {
                let items: Vec<Line> = p
                    .keys
                    .iter()
                    .map(|k| {
                        Line::from(vec![
                            Span::styled(format!("{:<8}", k.kind), t.dim()),
                            Span::raw(k.display_path()),
                            Span::styled(format!("  {}", k.comment), t.dim()),
                        ])
                    })
                    .collect();
                draw_menu(f, &t, tr!(pick_key_title), items, p.sel, 70, 14);
            }
        }
        Mode::Prompt(p) => {
            let area = centered(f.area(), 64, 7);
            f.render_widget(Clear, area);
            let block = modal_block(&t, &p.title);
            let inner = block.inner(area);
            f.render_widget(block, area);
            let [_, input, _, hint] = Layout::vertical([Constraint::Length(1); 4]).areas(inner);
            f.render_widget(
                Paragraph::new(Line::from(vec![
                    Span::styled("› ", t.accent()),
                    Span::raw(p.input.value()),
                ])),
                input,
            );
            f.set_cursor_position((input.x + 2 + p.input.cursor_x(), input.y));
            f.render_widget(Paragraph::new(Span::styled(p.hint.as_str(), t.dim())), hint);
        }
        Mode::Confirm(c) => {
            let width = (util::width(&c.message) as u16 + 8).max(40);
            let room = width
                .min(f.area().width.saturating_sub(2))
                .saturating_sub(2);
            let message = wrap(&c.message, room.max(1).into());
            let area = centered(f.area(), width, message.len() as u16 + 4);
            f.render_widget(Clear, area);
            let block = modal_block(&t, tr!(confirm_title)).border_style(Style::new().fg(t.warn));
            let inner = block.inner(area);
            f.render_widget(block, area);
            f.render_widget(
                Paragraph::new(
                    message
                        .into_iter()
                        .map(Line::raw)
                        .chain([
                            Line::raw(""),
                            Line::from(vec![
                                Span::styled("y", t.key()),
                                Span::raw(tr!(yes)),
                                Span::styled("n", t.key()),
                                Span::raw(tr!(no)),
                            ]),
                        ])
                        .collect::<Vec<_>>(),
                ),
                inner,
            );
        }
        Mode::Help => draw_help(f, &t),
        Mode::Tunnels { sel, log } => draw_tunnels(f, app, &t, *sel, *log),
        Mode::Transfer(tr) => draw_transfer(f, app, &t, tr),
        Mode::Keys(v) => {
            let items: Vec<Line> = if v.keys.is_empty() {
                vec![Line::styled(tr!(keys_empty), t.dim())]
            } else {
                v.keys
                    .iter()
                    .map(|k| {
                        Line::from(vec![
                            Span::styled(format!("{:<9}", k.kind), Style::new().fg(t.tag)),
                            Span::raw(format!("{:<34}", k.display_path())),
                            Span::styled(k.comment.clone(), t.dim()),
                            Span::styled(
                                if k.has_private { "" } else { tr!(public_only) },
                                Style::new().fg(t.warn),
                            ),
                        ])
                    })
                    .collect()
            };
            let title = match &v.host {
                Some(h) => tr!(keys_title_host, h, h),
                None => tr!(keys_title).to_string(),
            };
            draw_menu(f, &t, &title, items, v.sel, 96, 16);
        }
        Mode::Import(v) => {
            let items: Vec<Line> = v
                .items
                .iter()
                .map(|(c, on)| {
                    Line::from(vec![
                        Span::styled(if *on { "[x] " } else { "[ ] " }, t.accent()),
                        Span::raw(c.alias()),
                        Span::styled(
                            match c.port {
                                Some(p) => format!("  {}:{p}", c.host),
                                None => String::new(),
                            },
                            t.dim(),
                        ),
                    ])
                })
                .collect();
            draw_menu(f, &t, tr!(import_title), items, v.sel, 70, 20);
        }
        // These two take the whole screen, see above.
        Mode::Files(_) | Mode::Queue(_) => {}
        Mode::Normal | Mode::Search => {}
    }
    app.mode = mode;
}

fn draw_top(f: &mut Frame, app: &App, area: Rect, t: &Theme) {
    let visible = app.cfg.hosts.iter().filter(|h| !h.is_pattern()).count();
    let arrow = if app.meta.ui.reverse { "↓" } else { "↑" };
    let mut left = vec![
        Span::styled(
            " ⌁ sshelf ",
            Style::new()
                .fg(t.panel_bg)
                .bg(t.accent)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        Span::styled(util::tilde(&app.config_path), t.dim()),
        Span::styled(
            tr!(
                top_summary,
                count(visible, Noun::Host),
                app.meta.ui.sort.label(),
                arrow
            ),
            t.dim(),
        ),
    ];
    if app.cfg.files.len() > 1 {
        left.push(Span::styled(
            format!(" · {}", count(app.cfg.files.len(), Noun::File)),
            t.dim(),
        ));
    }
    let mut right = top_right(app, t);
    // Nothing is cut off. The login gives way first, then the name of the program and
    // the rest. The question stays: it needs the user.
    let width = |parts: &[Option<Span>]| parts.iter().flatten().map(Span::width).sum::<usize>();
    let all = usize::from(area.width);
    let beside_name = all.saturating_sub(NAME_WIDTH.into());
    let order = [
        (LOGIN, beside_name),
        (PROGRESS, all),
        (TUNNELS, all),
        (BADGE, all),
    ];
    for (part, room) in order {
        if width(&right) > room {
            right[part] = None;
        }
    }
    let rw = width(&right) as u16;
    let [l, r] = Layout::horizontal([Constraint::Min(0), Constraint::Length(rw)]).areas(area);
    if l.width >= NAME_WIDTH {
        f.render_widget(Paragraph::new(Line::from(left)), l);
    }
    let right: Vec<Span> = right.into_iter().flatten().collect();
    f.render_widget(Paragraph::new(Line::from(right)), r);
}

/// " ⌁ sshelf "
const NAME_WIDTH: u16 = 10;
/// The places of `top_right`.
const PROGRESS: usize = 0;
const LOGIN: usize = 1;
const TUNNELS: usize = 3;
const BADGE: usize = 4;

/// The right side of the top bar: the progress of the queue, its logins and its
/// questions, the tunnels and whether the config is read-only.
fn top_right(app: &App, t: &Theme) -> [Option<Span<'static>>; 5] {
    let progress = app.queue.progress();
    let queue = progress.as_ref();
    let n = app.tunnels.running();
    [
        queue.filter(|p| !is_idle(p)).map(|p| {
            let mut text = format!("↑↓ {}", percent_text(p));
            if p.waiting > 0 {
                text += &format!(" · {}", p.waiting);
            }
            Span::styled(text + "  ", t.accent())
        }),
        queue.filter(|p| p.logging_in > 0).map(|p| {
            let text = format!("{}  ", tr!(fm_logging_in, p.logging_in));
            Span::styled(text, t.accent())
        }),
        queue.filter(|p| p.asking > 0).map(|p| {
            let text = format!("{}  ", tr!(top_asking, p.asking));
            Span::styled(text, Style::new().fg(t.warn))
        }),
        (n > 0).then(|| {
            let text = format!("⇄ {} ", count(n, Noun::Tunnel));
            Span::styled(text, Style::new().fg(t.ok))
        }),
        app.readonly.then(|| {
            let style = Style::new().fg(t.panel_bg).bg(t.warn);
            Span::styled(tr!(readonly_badge), style)
        }),
    ]
}

fn ping_dot(app: &App, name: &str, t: &Theme) -> (Span<'static>, Span<'static>) {
    match app.ping.get(name) {
        Some(Ping::Up(d)) => {
            let ms = d.as_millis();
            let c = if ms < 80 {
                t.ok
            } else if ms < 250 {
                t.warn
            } else {
                t.err
            };
            (
                Span::styled("● ", Style::new().fg(c)),
                Span::styled(tr!(ms_short, ms), t.dim()),
            )
        }
        Some(Ping::Down(_)) => (
            Span::styled("● ", Style::new().fg(t.err)),
            Span::styled(tr!(ping_down_short), Style::new().fg(t.err)),
        ),
        Some(Ping::Checking) => (Span::styled("◌ ", t.dim()), Span::raw("")),
        Some(Ping::Proxied) => (
            Span::styled("◆ ", Style::new().fg(t.accent2)),
            Span::styled(tr!(ping_jump_short), t.dim()),
        ),
        None => (Span::styled("○ ", t.dim()), Span::raw("")),
    }
}

fn draw_list(f: &mut Frame, app: &mut App, area: Rect, t: &Theme) {
    let searching = matches!(app.mode, Mode::Search);
    let query = app.query();
    let title = if query.is_empty() {
        tr!(hosts_title).to_string()
    } else {
        tr!(hosts_title_matches, count(app.rows.len(), Noun::Match))
    };
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(if searching { t.accent } else { t.border }))
        .title(Span::styled(title, t.title()));
    let inner = block.inner(area);
    f.render_widget(block, area);

    let mut list_area = inner;
    if searching || !query.is_empty() {
        let [s, _, rest] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
        ])
        .areas(inner);
        let style = if searching { t.accent() } else { t.dim() };
        f.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(" / ", style),
                Span::raw(query.clone()),
            ])),
            s,
        );
        if searching {
            f.set_cursor_position((s.x + 3 + app.search.cursor_x(), s.y));
        }
        list_area = rest;
    }

    let width = list_area.width as usize;
    let items: Vec<ListItem> = app
        .rows
        .iter()
        .map(|row| match row {
            Row::Header {
                label,
                count,
                depth,
                collapsed,
                key,
            } => {
                let icon = if *collapsed { "▸" } else { "▾" };
                let color = if key == "pinned" {
                    t.warn
                } else if key.starts_with("group:") {
                    t.accent2
                } else {
                    t.dim
                };
                let glyph = if key == "pinned" { "★ " } else { "" };
                ListItem::new(Line::from(vec![
                    Span::raw("  ".repeat(*depth)),
                    Span::styled(
                        format!("{icon} {glyph}{label}"),
                        Style::new().fg(color).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(format!(" {count}"), t.dim()),
                ]))
            }
            Row::Host { idx, depth } => {
                let h = &app.cfg.hosts[*idx];
                let name = h.name();
                let mut spans = vec![Span::raw("  ".repeat(*depth))];
                if h.is_pattern() {
                    spans.push(Span::styled("✱ ", t.dim()));
                    spans.push(Span::styled(
                        name,
                        Style::new().fg(t.fg).add_modifier(Modifier::ITALIC),
                    ));
                    return ListItem::new(Line::from(spans));
                }
                let (dot, lat) = ping_dot(app, &name, t);
                spans.push(dot);
                spans.push(Span::styled(
                    name.clone(),
                    Style::new().fg(t.fg).add_modifier(Modifier::BOLD),
                ));
                if h.shadowed_by.is_some() {
                    spans.push(Span::styled(" ⚠", Style::new().fg(t.warn)));
                }
                let m = app.meta.get(&name);
                let host = h.get("hostname").unwrap_or("");
                let user = h.get("user").map(|u| format!("{u}@")).unwrap_or_default();
                let mut detail = format!("  {user}{host}");
                for tag in &m.tags {
                    detail.push_str(&format!(" #{tag}"));
                }
                let used: usize = spans.iter().map(|s| s.width()).sum::<usize>() + lat.width() + 1;
                let room = width.saturating_sub(used);
                let detail = util::fit(&detail, room);
                spans.push(Span::styled(detail, t.dim()));
                spans.push(lat);
                ListItem::new(Line::from(spans))
            }
        })
        .collect();

    if items.is_empty() {
        let msg = if !query.is_empty() {
            tr!(no_matches)
        } else {
            tr!(no_hosts)
        };
        f.render_widget(
            Paragraph::new(Span::styled(msg, t.dim())).wrap(Wrap { trim: true }),
            list_area,
        );
    }
    let list = List::new(items).highlight_style(t.selected());
    let mut state = ListState::default()
        .with_offset(app.list_offset)
        .with_selected(Some(app.sel));
    f.render_stateful_widget(list, list_area, &mut state);
    app.list_offset = state.offset();
    app.list_area = list_area;
}

/// Width of the label column in the details pane: fits the longest label.
fn label_width() -> usize {
    [
        tr!(lbl_group),
        tr!(lbl_tags),
        tr!(lbl_note),
        tr!(lbl_last_login),
        tr!(lbl_defined_in),
        tr!(group_path),
    ]
    .iter()
    .map(|s| util::width(s))
    .max()
    .unwrap_or(12)
        + 2
}

fn kv<'a>(t: &Theme, k: &str, v: impl Into<Span<'a>>) -> Line<'a> {
    let w = label_width();
    Line::from(vec![Span::styled(util::pad(k, w), t.dim()), v.into()])
}

fn draw_details(f: &mut Frame, app: &App, area: Rect, t: &Theme) {
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(t.border));
    let mut lines: Vec<Line> = Vec::new();
    let title;
    match app.rows.get(app.sel) {
        None => {
            title = tr!(details_title).to_string();
            lines.push(Line::styled(tr!(nothing_selected), t.dim()));
        }
        Some(Row::Header {
            label,
            count,
            key,
            collapsed,
            ..
        }) => {
            title = format!(" {label} ");
            lines.push(Line::styled(label.clone(), t.title()));
            lines.push(Line::styled(
                crate::i18n::count(*count, Noun::Host),
                t.dim(),
            ));
            lines.push(Line::raw(""));
            if let Some(g) = key.strip_prefix("group:") {
                lines.push(kv(t, tr!(group_path), Span::raw(g.to_string())));
            }
            lines.push(Line::from(vec![
                Span::styled("Enter", t.key()),
                Span::styled(
                    if *collapsed {
                        tr!(expand)
                    } else {
                        tr!(collapse)
                    },
                    t.dim(),
                ),
            ]));
        }
        Some(Row::Host { idx, .. }) => {
            let h = &app.cfg.hosts[*idx];
            let name = h.name();
            title = format!(" {name} ");
            let file = &app.cfg.files[h.file];
            if h.is_pattern() {
                let kw = if h.kind == BlockKind::Match {
                    "Match"
                } else {
                    "Host"
                };
                lines.push(Line::styled(
                    format!("{kw} {}", h.patterns.join(" ")),
                    t.title(),
                ));
                lines.push(Line::styled(tr!(pattern_note), t.dim()));
            } else {
                let mut head = vec![Span::styled(name.clone(), t.title())];
                let aliases = h.aliases();
                if !aliases.is_empty() {
                    head.push(Span::styled(tr!(aka, aliases.join(", ")), t.dim()));
                }
                lines.push(Line::from(head));
                let eff = app.effective.get(&name).and_then(|e| e.as_ref().ok());
                let get = |k: &str| {
                    h.get(k).map(str::to_string).or_else(|| {
                        eff.and_then(|e| e.get(&k.to_lowercase()))
                            .map(str::to_string)
                    })
                };
                let target = format!(
                    "{}{}:{}",
                    get("User").map(|u| format!("{u}@")).unwrap_or_default(),
                    get("HostName").unwrap_or_else(|| name.clone()),
                    get("Port").unwrap_or_else(|| "22".into())
                );
                lines.push(Line::styled(target, Style::new().fg(t.fg)));
                let status = match app.ping.get(&name) {
                    Some(Ping::Up(d)) => {
                        Span::styled(tr!(ping_up, d.as_millis()), Style::new().fg(t.ok))
                    }
                    Some(Ping::Down(e)) => Span::styled(tr!(ping_down, e), Style::new().fg(t.err)),
                    Some(Ping::Checking) => Span::styled(tr!(ping_checking), t.dim()),
                    Some(Ping::Proxied) => {
                        Span::styled(tr!(ping_proxied), Style::new().fg(t.accent2))
                    }
                    None => Span::styled(tr!(ping_unknown), t.dim()),
                };
                lines.push(Line::from(status));
                if let Some(j) = h.shadowed_by {
                    lines.push(Line::styled(
                        tr!(
                            shadowed,
                            name,
                            util::tilde(&app.cfg.files[app.cfg.hosts[j].file].path),
                            app.cfg.hosts[j].header + 1
                        ),
                        Style::new().fg(t.warn),
                    ));
                }
                lines.push(Line::raw(""));
                let m = app.meta.get(&name);
                if !m.group.is_empty() {
                    lines.push(kv(
                        t,
                        tr!(lbl_group),
                        Span::styled(m.group.clone(), Style::new().fg(t.accent2)),
                    ));
                }
                if !m.tags.is_empty() {
                    let w = label_width();
                    let mut spans = vec![Span::styled(util::pad(tr!(lbl_tags), w), t.dim())];
                    for tag in &m.tags {
                        spans.push(Span::styled(format!("#{tag} "), Style::new().fg(t.tag)));
                    }
                    lines.push(Line::from(spans));
                }
                if !m.note.is_empty() {
                    lines.push(kv(t, tr!(lbl_note), Span::raw(m.note.clone())));
                }
                lines.push(kv(
                    t,
                    tr!(lbl_last_login),
                    Span::raw(format!(
                        "{}{}",
                        ago(m.last_connected),
                        if m.connect_count > 0 {
                            tr!(total, m.connect_count)
                        } else {
                            String::new()
                        }
                    )),
                ));
            }
            lines.push(kv(
                t,
                tr!(lbl_defined_in),
                Span::styled(
                    format!("{}:{}", util::tilde(&file.path), h.header + 1),
                    t.dim(),
                ),
            ));
            lines.push(Line::raw(""));
            lines.push(Line::styled(tr!(options_title), t.title()));
            if h.options.is_empty() {
                lines.push(Line::styled(tr!(none), t.dim()));
            }
            for (k, v) in &h.options {
                lines.push(Line::from(vec![
                    Span::styled(format!("  {k:<22} "), Style::new().fg(t.accent2)),
                    Span::raw(v.clone()),
                ]));
            }
            if !h.is_pattern() {
                match app.effective.get(&name) {
                    Some(Ok(e)) if !e.inherited.is_empty() => {
                        lines.push(Line::raw(""));
                        lines.push(Line::styled(tr!(inherited_title), t.title()));
                        for (k, v) in &e.inherited {
                            lines.push(Line::styled(format!("  {k:<22} {v}"), t.dim()));
                        }
                    }
                    Some(Err(e)) => {
                        lines.push(Line::raw(""));
                        lines.push(Line::styled(format!("ssh -G: {e}"), Style::new().fg(t.err)));
                    }
                    _ => {}
                }
                lines.push(Line::raw(""));
                lines.push(Line::from(vec![
                    Span::styled("$ ", t.dim()),
                    Span::styled(app.ssh_command_line(&name), t.accent()),
                ]));
            }
        }
    }
    let block = block.title(Span::styled(title, t.title()));
    f.render_widget(
        Paragraph::new(lines)
            .block(block)
            .wrap(Wrap { trim: false }),
        area,
    );
}

pub(crate) fn hints(t: &Theme, pairs: &[(&str, &str)]) -> Line<'static> {
    let mut spans = vec![Span::raw(" ")];
    for (k, d) in pairs {
        spans.push(Span::styled(k.to_string(), t.key()));
        spans.push(Span::styled(format!(" {d}  "), t.dim()));
    }
    Line::from(spans)
}

fn draw_bottom(f: &mut Frame, app: &App, area: Rect, t: &Theme) {
    if let Some((msg, level, _)) = &app.status {
        let c = match level {
            Level::Info => t.accent,
            Level::Ok => t.ok,
            Level::Warn => t.warn,
            Level::Error => t.err,
        };
        f.render_widget(
            Paragraph::new(Line::from(vec![Span::styled(
                format!(" {msg}"),
                Style::new().fg(c),
            )])),
            area,
        );
        return;
    }
    let line = match app.mode {
        Mode::Search => hints(
            t,
            &[
                (tr!(h_type), tr!(h_filter)),
                ("↑↓", tr!(h_move)),
                ("Enter", tr!(h_connect)),
                ("Tab", tr!(h_keep_filter)),
                ("Esc", tr!(h_clear)),
            ],
        ),
        Mode::Form(..) => hints(
            t,
            &[
                ("Tab/↑↓", tr!(h_field)),
                ("Ctrl+←/→", tr!(h_tab)),
                ("Ctrl+S", tr!(h_save)),
                ("Esc", tr!(h_cancel)),
            ],
        ),
        _ => hints(
            t,
            &[
                ("Enter", tr!(h_connect)),
                ("/", tr!(h_search)),
                ("a", tr!(h_add)),
                ("e", tr!(h_edit)),
                ("d", tr!(h_del)),
                ("p", tr!(h_pin)),
                ("t", tr!(h_tags)),
                ("m", tr!(h_group)),
                ("f", tr!(h_tunnel)),
                ("x", tr!(h_files)),
                ("Q", tr!(h_queue)),
                ("K", tr!(h_keys)),
                ("?", tr!(h_help)),
                ("q", tr!(h_quit)),
            ],
        ),
    };
    f.render_widget(Paragraph::new(line), area);
}

// ------------------------------------------------------------------ modals

pub(crate) fn centered(area: Rect, w: u16, h: u16) -> Rect {
    let w = w.min(area.width.saturating_sub(2));
    let h = h.min(area.height.saturating_sub(2));
    Rect {
        x: area.x + (area.width - w) / 2,
        y: area.y + (area.height - h) / 2,
        width: w,
        height: h,
    }
}

pub(crate) fn modal_block<'a>(t: &Theme, title: &str) -> Block<'a> {
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(t.accent))
        .title(Span::styled(format!(" {title} "), t.title()))
        .style(t.base())
}

fn draw_menu(f: &mut Frame, t: &Theme, title: &str, items: Vec<Line>, sel: usize, w: u16, h: u16) {
    let area = centered(f.area(), w, h.min(items.len() as u16 + 2).max(5));
    f.render_widget(Clear, area);
    let list = List::new(items.into_iter().map(ListItem::new).collect::<Vec<_>>())
        .block(modal_block(t, title))
        .highlight_style(t.selected());
    let mut st = ListState::default().with_selected(Some(sel));
    f.render_stateful_widget(list, area, &mut st);
}

fn draw_form(f: &mut Frame, form: &HostForm, t: &Theme) {
    let area = centered(f.area(), 100, f.area().height.saturating_sub(2));
    f.render_widget(Clear, area);
    let title = match &form.original_name {
        Some(n) => tr!(form_edit, n),
        None => tr!(form_new).to_string(),
    };
    let block = modal_block(t, &title);
    let inner = block.inner(area);
    f.render_widget(block, area);
    let [tabs, _, body, hint, err] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(3),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(inner);

    let mut spans = vec![Span::raw(" ")];
    for (i, tab) in form.tabs.iter().enumerate() {
        let style = if i == form.tab { t.selected() } else { t.dim() };
        spans.push(Span::styled(format!(" {} ", tab.name), style));
        spans.push(Span::raw(" "));
    }
    f.render_widget(Paragraph::new(Line::from(spans)), tabs);

    let label_w = 26u16;
    let fields = &form.tabs[form.tab].fields;
    let heights: Vec<u16> = fields
        .iter()
        .map(|fl| match fl.kind {
            Kind::Multi => fl.input.lines.len().max(1) as u16,
            Kind::Advanced => (fl.input.lines.len() as u16 + 1).max(body.height.saturating_sub(1)),
            _ => 1,
        })
        .collect();
    // Scroll so the focused field is visible.
    let mut start = 0;
    loop {
        let used: u16 = heights[start..=form.field].iter().map(|h| h + 1).sum();
        if used <= body.height || start == form.field {
            break;
        }
        start += 1;
    }
    let mut y = body.y;
    for (i, fl) in fields.iter().enumerate().skip(start) {
        let h = heights[i].min(body.y + body.height - y.min(body.y + body.height));
        if y >= body.y + body.height {
            break;
        }
        let focused = i == form.field;
        let label_style = if focused { t.title() } else { t.dim() };
        let marker = if focused { "› " } else { "  " };
        f.render_widget(
            Paragraph::new(Span::styled(format!("{marker}{}", fl.label), label_style)),
            Rect {
                x: body.x,
                y,
                width: label_w,
                height: 1,
            },
        );
        let vx = body.x + label_w;
        let vw = body.width.saturating_sub(label_w);
        let value_area = Rect {
            x: vx,
            y,
            width: vw,
            height: h.max(1),
        };
        match fl.kind {
            Kind::Choice(_) => {
                let v = fl.input.value();
                let shown = if v.is_empty() {
                    tr!(choice_default).to_string()
                } else {
                    v
                };
                let style = if focused {
                    t.accent()
                } else {
                    Style::new().fg(t.fg)
                };
                f.render_widget(
                    Paragraph::new(Span::styled(format!("‹ {shown} ›"), style)),
                    value_area,
                );
            }
            _ => {
                let lines: Vec<Line> = fl
                    .input
                    .lines
                    .iter()
                    .map(|l| Line::styled(l.clone(), Style::new().fg(t.fg)))
                    .collect();
                let empty = fl.input.value().is_empty();
                let mut p = Paragraph::new(if empty && !focused {
                    vec![Line::styled("—", t.dim())]
                } else {
                    lines
                });
                if focused {
                    p = p.style(Style::new().bg(t.sel_bg));
                }
                f.render_widget(p, value_area);
                if focused {
                    let cy = y + fl.input.row as u16;
                    if cy < body.y + body.height {
                        f.set_cursor_position((vx + fl.input.cursor_x(), cy));
                    }
                }
            }
        }
        y += h.max(1) + 1;
    }
    let field = &fields[form.field];
    f.render_widget(
        Paragraph::new(Span::styled(format!(" {}", field.hint), t.dim())),
        hint,
    );
    let bottom = match &form.error {
        Some(e) => Line::styled(format!(" ✖ {e}"), Style::new().fg(t.err)),
        None => hints(
            t,
            &[
                ("Tab", tr!(h_next)),
                ("Ctrl+←/→", tr!(h_tabs)),
                ("Ctrl+S", tr!(h_save)),
                ("Esc", tr!(h_cancel)),
            ],
        ),
    };
    f.render_widget(Paragraph::new(bottom), err);
}

fn draw_transfer(f: &mut Frame, app: &App, t: &Theme, tr: &Transfer) {
    let area = centered(f.area(), 84, 12);
    f.render_widget(Clear, area);
    let block = modal_block(t, &tr!(files_title, tr.host));
    let inner = block.inner(area);
    f.render_widget(block, area);
    let rows = Layout::vertical([Constraint::Length(1); 10]).split(inner);
    let lw = [
        tr!(tr_direction),
        tr!(tr_local),
        tr!(tr_remote),
        tr!(tr_recursive),
    ]
    .iter()
    .map(|s| util::width(s))
    .max()
    .unwrap_or(10)
        + 2;
    let label = |i: usize, s: &str| {
        Span::styled(
            format!(
                "{}{}",
                if tr.field == i { "› " } else { "  " },
                util::pad(s, lw)
            ),
            if tr.field == i { t.title() } else { t.dim() },
        )
    };
    let dir = if tr.upload {
        tr!(tr_upload)
    } else {
        tr!(tr_download)
    };
    f.render_widget(
        Paragraph::new(Line::from(vec![
            label(0, tr!(tr_direction)),
            Span::styled(dir, t.accent()),
        ])),
        rows[0],
    );
    f.render_widget(
        Paragraph::new(Line::from(vec![
            label(1, tr!(tr_local)),
            Span::raw(tr.local.value()),
        ])),
        rows[1],
    );
    f.render_widget(
        Paragraph::new(Line::from(vec![
            label(2, tr!(tr_remote)),
            Span::styled(format!("{}:", tr.host), t.dim()),
            Span::raw(tr.remote.value()),
        ])),
        rows[2],
    );
    f.render_widget(
        Paragraph::new(Line::from(vec![
            label(3, tr!(tr_recursive)),
            Span::styled(if tr.recursive { "[x]" } else { "[ ]" }, t.accent()),
        ])),
        rows[3],
    );
    match tr.field {
        1 => f.set_cursor_position((rows[1].x + 2 + lw as u16 + tr.local.cursor_x(), rows[1].y)),
        2 => f.set_cursor_position((
            rows[2].x + 2 + lw as u16 + util::width(&tr.host) as u16 + 1 + tr.remote.cursor_x(),
            rows[2].y,
        )),
        _ => {}
    }
    let cmd = app
        .transfer_argv(tr)
        .iter()
        .map(|s| util::shell_quote(s))
        .collect::<Vec<_>>()
        .join(" ");
    f.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled("  $ ", t.dim()),
            Span::styled(cmd, t.dim()),
        ]))
        .wrap(Wrap { trim: false }),
        Rect {
            height: 2,
            ..rows[4]
        },
    );
    f.render_widget(
        Paragraph::new(hints(
            t,
            &[
                ("Enter", tr!(h_run_scp)),
                ("Tab", tr!(h_complete)),
                ("Ctrl+F", tr!(h_sftp)),
            ],
        )),
        rows[7],
    );
    f.render_widget(
        Paragraph::new(hints(
            t,
            &[
                ("Ctrl+Y", tr!(h_copy_scp)),
                ("Ctrl+O", tr!(h_copy_sshfs)),
                ("Esc", tr!(h_close)),
            ],
        )),
        rows[8],
    );
}

fn draw_tunnels(f: &mut Frame, app: &App, t: &Theme, sel: usize, log: bool) {
    if log && let Some(tn) = app.tunnels.list.get(sel) {
        let lines: Vec<Line> = tn
            .log
            .lock()
            .unwrap()
            .iter()
            .map(|l| Line::raw(l.clone()))
            .collect();
        let area = centered(f.area(), 100, 24);
        f.render_widget(Clear, area);
        let n = lines.len() as u16;
        let inner_h = area.height.saturating_sub(2);
        let p = Paragraph::new(if lines.is_empty() {
            vec![Line::styled(tr!(no_output), t.dim())]
        } else {
            lines
        })
        .block(modal_block(t, &tr!(log_title, tn.host, tn.spec)))
        .scroll((n.saturating_sub(inner_h), 0));
        f.render_widget(p, area);
        return;
    }
    let items: Vec<Line> = if app.tunnels.list.is_empty() {
        vec![Line::styled(tr!(no_tunnels), t.dim())]
    } else {
        app.tunnels
            .list
            .iter()
            .map(|tn| {
                let (dot, state) = match tn.exited {
                    None => (
                        Span::styled("● ", Style::new().fg(t.ok)),
                        tr!(tun_up, fmt_dur(tn.started.elapsed().as_secs())),
                    ),
                    Some(st) => (
                        Span::styled("● ", Style::new().fg(t.err)),
                        tr!(
                            tun_exited,
                            st.code().map(|c| c.to_string()).unwrap_or_default()
                        ),
                    ),
                };
                Line::from(vec![
                    dot,
                    Span::styled(
                        format!("{:<18}", tn.host),
                        Style::new().add_modifier(Modifier::BOLD),
                    ),
                    Span::raw(format!("{:<34}", tn.spec)),
                    Span::styled(util::pad(&state, 14), t.dim()),
                    Span::styled(format!("pid {}  ", tn.child.id()), t.dim()),
                    Span::styled(tn.last_log(), t.dim()),
                ])
            })
            .collect()
    };
    draw_menu(f, t, tr!(tunnels_title), items, sel, 110, 16);
}

pub(crate) fn fmt_dur(s: u64) -> String {
    if s < 60 {
        tr!(dur_s, s)
    } else if s < 3600 {
        tr!(dur_m, s / 60)
    } else {
        tr!(dur_hm, s / 3600, (s % 3600) / 60)
    }
}

fn draw_help(f: &mut Frame, t: &Theme) {
    let sections: [(&str, &[(&str, &str)]); 4] = [
        (
            tr!(sec_navigate),
            &[
                ("↑↓ j k", tr!(hk_move)),
                ("PgUp PgDn Home End", tr!(hk_jump)),
                ("← → h l", tr!(hk_collapse)),
                ("Enter", tr!(hk_enter)),
                ("/", tr!(hk_search)),
                ("Esc", tr!(hk_esc)),
                (tr!(hk_mouse_key), tr!(hk_mouse)),
            ],
        ),
        (
            tr!(sec_hosts),
            &[
                ("a", tr!(hk_add)),
                ("e", tr!(hk_edit)),
                ("C", tr!(hk_clone)),
                ("d", tr!(hk_delete)),
                ("i", tr!(hk_import)),
                ("r", tr!(hk_reload)),
                ("g", tr!(hk_check)),
            ],
        ),
        (
            tr!(sec_organize),
            &[
                ("p", tr!(hk_pin)),
                ("t", tr!(hk_tags)),
                ("m", tr!(hk_group)),
                ("n", tr!(hk_note)),
                ("s / S", tr!(hk_sort)),
                ("T", tr!(hk_theme)),
            ],
        ),
        (
            tr!(sec_tools),
            &[
                ("c", tr!(hk_copy)),
                ("f", tr!(hk_tunnel)),
                ("F", tr!(hk_tunnels)),
                ("x", tr!(hk_files)),
                ("X", "scp / sftp / sshfs"),
                ("Q", tr!(hk_queue)),
                ("K", tr!(hk_keys)),
                ("q", tr!(hk_quit)),
            ],
        ),
    ];
    let area = centered(f.area(), 116, 30);
    f.render_widget(Clear, area);
    let block = modal_block(t, tr!(help_title));
    let inner = block.inner(area);
    f.render_widget(block, area);
    let [l, r] =
        Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)]).areas(inner);
    for (col, secs) in [(l, &sections[..2]), (r, &sections[2..])] {
        let mut lines = Vec::new();
        for (name, keys) in secs {
            lines.push(Line::styled(*name, t.title()));
            for (k, d) in *keys {
                lines.push(Line::from(vec![
                    Span::styled(format!("  {}", util::pad(k, 20)), t.key()),
                    Span::raw(*d),
                ]));
            }
            lines.push(Line::raw(""));
        }
        f.render_widget(Paragraph::new(lines), col);
    }
}
