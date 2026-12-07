//! Drawing. Everything here is a pure function of `App` state, except that
//! the list area and scroll offset are recorded for mouse hit-testing.

use crate::app::{App, Level, Mode, Row, Transfer};
use crate::form::{HostForm, Kind};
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
                draw_menu(f, &t, "Pick a key · Enter adds it", items, p.sel, 70, 14);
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
            let area = centered(f.area(), (c.message.chars().count() as u16 + 8).max(40), 5);
            f.render_widget(Clear, area);
            let block = modal_block(&t, "Confirm").border_style(Style::new().fg(t.warn));
            let inner = block.inner(area);
            f.render_widget(block, area);
            f.render_widget(
                Paragraph::new(vec![
                    Line::raw(c.message.as_str()),
                    Line::raw(""),
                    Line::from(vec![
                        Span::styled("y", t.key()),
                        Span::raw(" yes   "),
                        Span::styled("n", t.key()),
                        Span::raw(" no"),
                    ]),
                ]),
                inner,
            );
        }
        Mode::Help => draw_help(f, &t),
        Mode::Tunnels { sel, log } => draw_tunnels(f, app, &t, *sel, *log),
        Mode::Transfer(tr) => draw_transfer(f, app, &t, tr),
        Mode::Keys(v) => {
            let items: Vec<Line> = if v.keys.is_empty() {
                vec![Line::styled(
                    "No keys in ~/.ssh yet. Press n to generate one.",
                    t.dim(),
                )]
            } else {
                v.keys
                    .iter()
                    .map(|k| {
                        Line::from(vec![
                            Span::styled(format!("{:<9}", k.kind), Style::new().fg(t.tag)),
                            Span::raw(format!("{:<34}", k.display_path())),
                            Span::styled(k.comment.clone(), t.dim()),
                            Span::styled(
                                if k.has_private { "" } else { "  (public only)" },
                                Style::new().fg(t.warn),
                            ),
                        ])
                    })
                    .collect()
            };
            let title = match &v.host {
                Some(h) => {
                    format!("SSH keys · Enter copy-id to {h} · i use for {h} · c copy pub · n new")
                }
                None => "SSH keys · c copy pub · n new".to_string(),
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
            draw_menu(
                f,
                &t,
                "Import from known_hosts · Space select · a all · Enter import",
                items,
                v.sel,
                70,
                20,
            );
        }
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
            format!(
                " · {visible} hosts · sort {} {arrow}",
                app.meta.ui.sort.label()
            ),
            t.dim(),
        ),
    ];
    if app.cfg.files.len() > 1 {
        left.push(Span::styled(
            format!(" · {} files", app.cfg.files.len()),
            t.dim(),
        ));
    }
    let mut right = Vec::new();
    let n = app.tunnels.running();
    if n > 0 {
        right.push(Span::styled(
            format!("⇄ {n} tunnel{} ", if n == 1 { "" } else { "s" }),
            Style::new().fg(t.ok),
        ));
    }
    if app.readonly {
        right.push(Span::styled(
            " READ-ONLY ",
            Style::new().fg(t.panel_bg).bg(t.warn),
        ));
    }
    let rw: u16 = right.iter().map(|s| s.width() as u16).sum();
    let [l, r] = Layout::horizontal([Constraint::Min(10), Constraint::Length(rw)]).areas(area);
    f.render_widget(Paragraph::new(Line::from(left)), l);
    f.render_widget(Paragraph::new(Line::from(right)), r);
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
                Span::styled(format!("{ms}ms"), t.dim()),
            )
        }
        Some(Ping::Down(_)) => (
            Span::styled("● ", Style::new().fg(t.err)),
            Span::styled("down", Style::new().fg(t.err)),
        ),
        Some(Ping::Checking) => (Span::styled("◌ ", t.dim()), Span::raw("")),
        Some(Ping::Proxied) => (
            Span::styled("◆ ", Style::new().fg(t.accent2)),
            Span::styled("jump", t.dim()),
        ),
        None => (Span::styled("○ ", t.dim()), Span::raw("")),
    }
}

fn draw_list(f: &mut Frame, app: &mut App, area: Rect, t: &Theme) {
    let searching = matches!(app.mode, Mode::Search);
    let query = app.query();
    let title = if query.is_empty() {
        " Hosts ".to_string()
    } else {
        format!(
            " Hosts · {} match{} ",
            app.rows.len(),
            if app.rows.len() == 1 { "" } else { "es" }
        )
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
                let detail: String = if detail.chars().count() > room {
                    let mut d: String = detail.chars().take(room.saturating_sub(1)).collect();
                    if room > 0 {
                        d.push('…');
                    }
                    d
                } else {
                    format!("{detail:<room$}")
                };
                spans.push(Span::styled(detail, t.dim()));
                spans.push(lat);
                ListItem::new(Line::from(spans))
            }
        })
        .collect();

    if items.is_empty() {
        let msg = if !query.is_empty() {
            "No matches"
        } else {
            "No hosts yet — press a to add one, i to import from known_hosts"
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

fn kv<'a>(t: &Theme, k: &str, v: impl Into<Span<'a>>) -> Line<'a> {
    Line::from(vec![Span::styled(format!("{k:<14}"), t.dim()), v.into()])
}

fn draw_details(f: &mut Frame, app: &App, area: Rect, t: &Theme) {
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(t.border));
    let mut lines: Vec<Line> = Vec::new();
    let title;
    match app.rows.get(app.sel) {
        None => {
            title = " Details ".to_string();
            lines.push(Line::styled("Nothing selected", t.dim()));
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
            lines.push(Line::styled(format!("{count} host(s)"), t.dim()));
            lines.push(Line::raw(""));
            if let Some(g) = key.strip_prefix("group:") {
                lines.push(kv(t, "Group path", Span::raw(g.to_string())));
            }
            lines.push(Line::from(vec![
                Span::styled("Enter", t.key()),
                Span::styled(if *collapsed { " expand" } else { " collapse" }, t.dim()),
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
                lines.push(Line::styled(
                    "Settings here apply to every host that matches.",
                    t.dim(),
                ));
            } else {
                let mut head = vec![Span::styled(name.clone(), t.title())];
                let aliases = h.aliases();
                if !aliases.is_empty() {
                    head.push(Span::styled(
                        format!("  aka {}", aliases.join(", ")),
                        t.dim(),
                    ));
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
                    Some(Ping::Up(d)) => Span::styled(
                        format!("● reachable · {} ms", d.as_millis()),
                        Style::new().fg(t.ok),
                    ),
                    Some(Ping::Down(e)) => {
                        Span::styled(format!("● unreachable · {e}"), Style::new().fg(t.err))
                    }
                    Some(Ping::Checking) => Span::styled("◌ checking…", t.dim()),
                    Some(Ping::Proxied) => Span::styled(
                        "◆ behind a jump host · g to test through it",
                        Style::new().fg(t.accent2),
                    ),
                    None => Span::styled("○ not checked · g to check", t.dim()),
                };
                lines.push(Line::from(status));
                if let Some(j) = h.shadowed_by {
                    lines.push(Line::styled(
                        format!(
                            "⚠ '{name}' is defined earlier ({}:{}); ssh uses that one first",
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
                        "Group",
                        Span::styled(m.group.clone(), Style::new().fg(t.accent2)),
                    ));
                }
                if !m.tags.is_empty() {
                    let mut spans = vec![Span::styled(format!("{:<14}", "Tags"), t.dim())];
                    for tag in &m.tags {
                        spans.push(Span::styled(format!("#{tag} "), Style::new().fg(t.tag)));
                    }
                    lines.push(Line::from(spans));
                }
                if !m.note.is_empty() {
                    lines.push(kv(t, "Note", Span::raw(m.note.clone())));
                }
                lines.push(kv(
                    t,
                    "Last login",
                    Span::raw(format!(
                        "{}{}",
                        ago(m.last_connected),
                        if m.connect_count > 0 {
                            format!(" · {} total", m.connect_count)
                        } else {
                            String::new()
                        }
                    )),
                ));
            }
            lines.push(kv(
                t,
                "Defined in",
                Span::styled(
                    format!("{}:{}", util::tilde(&file.path), h.header + 1),
                    t.dim(),
                ),
            ));
            lines.push(Line::raw(""));
            lines.push(Line::styled("Options", t.title()));
            if h.options.is_empty() {
                lines.push(Line::styled("  (none)", t.dim()));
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
                        lines.push(Line::styled(
                            "Inherited (Host * / patterns / Match)",
                            t.title(),
                        ));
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

fn hints(t: &Theme, pairs: &[(&str, &str)]) -> Line<'static> {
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
                ("type", "filter"),
                ("↑↓", "move"),
                ("Enter", "connect"),
                ("Tab", "keep filter"),
                ("Esc", "clear"),
            ],
        ),
        Mode::Form(..) => hints(
            t,
            &[
                ("Tab/↑↓", "field"),
                ("Ctrl+←/→", "tab"),
                ("Ctrl+S", "save"),
                ("Esc", "cancel"),
            ],
        ),
        _ => hints(
            t,
            &[
                ("Enter", "connect"),
                ("/", "search"),
                ("a", "add"),
                ("e", "edit"),
                ("d", "del"),
                ("p", "pin"),
                ("t", "tags"),
                ("m", "group"),
                ("f", "tunnel"),
                ("x", "files"),
                ("K", "keys"),
                ("?", "help"),
                ("q", "quit"),
            ],
        ),
    };
    f.render_widget(Paragraph::new(line), area);
}

// ------------------------------------------------------------------ modals

fn centered(area: Rect, w: u16, h: u16) -> Rect {
    let w = w.min(area.width.saturating_sub(2));
    let h = h.min(area.height.saturating_sub(2));
    Rect {
        x: area.x + (area.width - w) / 2,
        y: area.y + (area.height - h) / 2,
        width: w,
        height: h,
    }
}

fn modal_block<'a>(t: &Theme, title: &str) -> Block<'a> {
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
        Some(n) => format!("Edit {n}"),
        None => "New host".to_string(),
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
                    "(default)".to_string()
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
                ("Tab", "next"),
                ("Ctrl+←/→", "tabs"),
                ("Ctrl+S", "save"),
                ("Esc", "cancel"),
            ],
        ),
    };
    f.render_widget(Paragraph::new(bottom), err);
}

fn draw_transfer(f: &mut Frame, app: &App, t: &Theme, tr: &Transfer) {
    let area = centered(f.area(), 84, 12);
    f.render_widget(Clear, area);
    let block = modal_block(t, &format!("Files · {}", tr.host));
    let inner = block.inner(area);
    f.render_widget(block, area);
    let rows = Layout::vertical([Constraint::Length(1); 10]).split(inner);
    let label = |i: usize, s: &str| {
        Span::styled(
            format!("{}{s:<12}", if tr.field == i { "› " } else { "  " }),
            if tr.field == i { t.title() } else { t.dim() },
        )
    };
    let dir = if tr.upload {
        "‹ upload: local → remote ›"
    } else {
        "‹ download: remote → local ›"
    };
    f.render_widget(
        Paragraph::new(Line::from(vec![
            label(0, "Direction"),
            Span::styled(dir, t.accent()),
        ])),
        rows[0],
    );
    f.render_widget(
        Paragraph::new(Line::from(vec![
            label(1, "Local"),
            Span::raw(tr.local.value()),
        ])),
        rows[1],
    );
    f.render_widget(
        Paragraph::new(Line::from(vec![
            label(2, "Remote"),
            Span::styled(format!("{}:", tr.host), t.dim()),
            Span::raw(tr.remote.value()),
        ])),
        rows[2],
    );
    f.render_widget(
        Paragraph::new(Line::from(vec![
            label(3, "Recursive"),
            Span::styled(if tr.recursive { "[x]" } else { "[ ]" }, t.accent()),
        ])),
        rows[3],
    );
    match tr.field {
        1 => f.set_cursor_position((rows[1].x + 14 + tr.local.cursor_x(), rows[1].y)),
        2 => f.set_cursor_position((
            rows[2].x + 14 + tr.host.chars().count() as u16 + 1 + tr.remote.cursor_x(),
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
                ("Enter", "run scp"),
                ("Tab", "complete path"),
                ("Ctrl+F", "sftp shell"),
            ],
        )),
        rows[7],
    );
    f.render_widget(
        Paragraph::new(hints(
            t,
            &[
                ("Ctrl+Y", "copy scp cmd"),
                ("Ctrl+O", "copy sshfs mount cmd"),
                ("Esc", "close"),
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
            vec![Line::styled("(no output)", t.dim())]
        } else {
            lines
        })
        .block(modal_block(t, &format!("Log · {} · {}", tn.host, tn.spec)))
        .scroll((n.saturating_sub(inner_h), 0));
        f.render_widget(p, area);
        return;
    }
    let items: Vec<Line> = if app.tunnels.list.is_empty() {
        vec![Line::styled(
            "No tunnels. Select a host and press f to start one.",
            t.dim(),
        )]
    } else {
        app.tunnels
            .list
            .iter()
            .map(|tn| {
                let (dot, state) = match tn.exited {
                    None => (
                        Span::styled("● ", Style::new().fg(t.ok)),
                        format!("up {}", fmt_dur(tn.started.elapsed().as_secs())),
                    ),
                    Some(st) => (
                        Span::styled("● ", Style::new().fg(t.err)),
                        format!(
                            "exited {}",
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
                    Span::styled(format!("{state:<12}"), t.dim()),
                    Span::styled(format!("pid {}  ", tn.child.id()), t.dim()),
                    Span::styled(tn.last_log(), t.dim()),
                ])
            })
            .collect()
    };
    draw_menu(
        f,
        t,
        "Tunnels · Enter log · x stop/remove · Esc close",
        items,
        sel,
        110,
        16,
    );
}

fn fmt_dur(s: u64) -> String {
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m", s / 60)
    } else {
        format!("{}h{}m", s / 3600, (s % 3600) / 60)
    }
}

fn draw_help(f: &mut Frame, t: &Theme) {
    let sections: [(&str, &[(&str, &str)]); 4] = [
        (
            "Navigate",
            &[
                ("↑↓ j k", "move"),
                ("PgUp PgDn Home End", "jump"),
                ("← → h l", "collapse / expand group"),
                ("Enter", "connect / toggle group"),
                ("/", "fuzzy search, Enter connects"),
                ("Esc", "clear search"),
                ("mouse", "click select, double-click connect"),
            ],
        ),
        (
            "Hosts",
            &[
                ("a", "add host"),
                ("e", "edit host"),
                ("C", "clone host"),
                ("d", "delete host (backup kept)"),
                ("i", "import from known_hosts"),
                ("r", "reload config & re-check"),
                ("g", "check reachability, even via jump"),
            ],
        ),
        (
            "Organize",
            &[
                ("p", "pin / unpin"),
                ("t", "edit tags"),
                ("m", "move to group (a/b nests)"),
                ("n", "edit note"),
                ("s / S", "sort field / reverse"),
                ("T", "next theme"),
            ],
        ),
        (
            "Tools",
            &[
                ("c", "copy ssh command"),
                ("f", "start tunnel (port forward)"),
                ("F", "tunnels panel"),
                ("x", "scp / sftp / sshfs"),
                ("K", "keys: copy-id, generate, assign"),
                ("q", "quit"),
            ],
        ),
    ];
    let area = centered(f.area(), 116, 30);
    f.render_widget(Clear, area);
    let block = modal_block(t, "Help · Esc to close");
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
                    Span::styled(format!("  {k:<20}"), t.key()),
                    Span::raw(*d),
                ]));
            }
            lines.push(Line::raw(""));
        }
        f.render_widget(Paragraph::new(lines), col);
    }
}
