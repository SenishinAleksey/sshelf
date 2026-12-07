//! Color themes. `terminal` follows the terminal's own palette.

use ratatui::style::{Color, Modifier, Style};
use std::collections::BTreeMap;
use std::str::FromStr;

#[derive(Debug, Clone)]
pub struct Theme {
    pub name: &'static str,
    pub fg: Color,
    pub dim: Color,
    pub accent: Color,
    pub accent2: Color,
    pub border: Color,
    pub sel_bg: Color,
    pub sel_fg: Color,
    pub ok: Color,
    pub warn: Color,
    pub err: Color,
    pub tag: Color,
    pub panel_bg: Color,
}

pub const NAMES: [&str; 3] = ["dusk", "paper", "terminal"];

impl Theme {
    pub fn by_name(name: &str, overrides: &BTreeMap<String, String>) -> Theme {
        let mut t = match name {
            "paper" => Theme {
                name: "paper",
                fg: Color::Rgb(0x2b, 0x2f, 0x3a),
                dim: Color::Rgb(0x8a, 0x8f, 0x9c),
                accent: Color::Rgb(0x1f, 0x6f, 0xd1),
                accent2: Color::Rgb(0x8e, 0x44, 0xad),
                border: Color::Rgb(0xc5, 0xc9, 0xd3),
                sel_bg: Color::Rgb(0xdd, 0xe7, 0xf7),
                sel_fg: Color::Rgb(0x10, 0x14, 0x1c),
                ok: Color::Rgb(0x2e, 0x8b, 0x57),
                warn: Color::Rgb(0xb8, 0x86, 0x0b),
                err: Color::Rgb(0xc0, 0x39, 0x2b),
                tag: Color::Rgb(0x0e, 0x7c, 0x86),
                panel_bg: Color::Rgb(0xfa, 0xfa, 0xf7),
            },
            "terminal" => Theme {
                name: "terminal",
                fg: Color::Reset,
                dim: Color::DarkGray,
                accent: Color::Cyan,
                accent2: Color::Magenta,
                border: Color::DarkGray,
                sel_bg: Color::Blue,
                sel_fg: Color::White,
                ok: Color::Green,
                warn: Color::Yellow,
                err: Color::Red,
                tag: Color::Cyan,
                panel_bg: Color::Reset,
            },
            _ => Theme {
                name: "dusk",
                fg: Color::Rgb(0xc9, 0xd1, 0xe0),
                dim: Color::Rgb(0x6b, 0x73, 0x86),
                accent: Color::Rgb(0xf0, 0xa4, 0x5d),
                accent2: Color::Rgb(0x9d, 0x8c, 0xf2),
                border: Color::Rgb(0x3a, 0x40, 0x52),
                sel_bg: Color::Rgb(0x2c, 0x33, 0x47),
                sel_fg: Color::Rgb(0xff, 0xff, 0xff),
                ok: Color::Rgb(0x8f, 0xd4, 0x8a),
                warn: Color::Rgb(0xe8, 0xc5, 0x6b),
                err: Color::Rgb(0xf0, 0x71, 0x78),
                tag: Color::Rgb(0x6c, 0xc6, 0xd9),
                panel_bg: Color::Rgb(0x1b, 0x1e, 0x28),
            },
        };
        for (k, v) in overrides {
            let Ok(c) = Color::from_str(v) else { continue };
            match k.as_str() {
                "fg" => t.fg = c,
                "dim" => t.dim = c,
                "accent" => t.accent = c,
                "accent2" => t.accent2 = c,
                "border" => t.border = c,
                "sel_bg" => t.sel_bg = c,
                "sel_fg" => t.sel_fg = c,
                "ok" => t.ok = c,
                "warn" => t.warn = c,
                "err" => t.err = c,
                "tag" => t.tag = c,
                "panel_bg" => t.panel_bg = c,
                _ => {}
            }
        }
        t
    }

    pub fn base(&self) -> Style {
        Style::new().fg(self.fg).bg(self.panel_bg)
    }
    pub fn dim(&self) -> Style {
        Style::new().fg(self.dim)
    }
    pub fn accent(&self) -> Style {
        Style::new().fg(self.accent)
    }
    pub fn title(&self) -> Style {
        Style::new().fg(self.accent).add_modifier(Modifier::BOLD)
    }
    pub fn selected(&self) -> Style {
        Style::new()
            .bg(self.sel_bg)
            .fg(self.sel_fg)
            .add_modifier(Modifier::BOLD)
    }
    pub fn key(&self) -> Style {
        Style::new().fg(self.accent).add_modifier(Modifier::BOLD)
    }
}
