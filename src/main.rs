// Most tests need Unix, so elsewhere their helpers stay unused.
#![cfg_attr(all(test, not(unix)), allow(dead_code))]

#[macro_use]
mod i18n;
mod app;
mod backup;
mod files;
mod form;
mod input;
mod keys;
mod known_hosts;
mod meta;
mod paths;
mod probe;
mod settings;
mod sftp;
mod sshconfig;
mod theme;
mod tmux;
mod tunnels;
mod ui;
mod util;

use anyhow::Result;
use app::{App, External};
use clap::Parser;
use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{self, DisableMouseCapture, EnableMouseCapture};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use std::io::{Write, stdout};
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

/// How long the copying may take to stop and to clean up after itself.
const STOP_COPYING: Duration = Duration::from_secs(5);

/// A friendly TUI for your ~/.ssh/config.
#[derive(Parser, Debug)]
#[command(version, about)]
struct Cli {
    /// ssh_config file to manage (default: ~/.ssh/config, or `ssh_config` in config.toml)
    #[arg(short = 'F', long = "config", value_name = "PATH")]
    config: Option<PathBuf>,
    /// Never modify ssh_config files
    #[arg(long)]
    readonly: bool,
    /// Theme: dusk, paper or terminal
    #[arg(long)]
    theme: Option<String>,
    /// Quit after an ssh session ends
    #[arg(long)]
    exit_after: bool,
    /// Interface language: auto (from the system locale) or a locale code such as en, ru
    #[arg(long, value_name = "LANG")]
    lang: Option<String>,
    /// Print host names and exit (for scripts and shell completion)
    #[arg(long)]
    list: bool,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let paths = paths::Paths::new();
    let mut settings = settings::Settings::load(&paths.settings)
        .map_err(|e| anyhow::anyhow!("{}: {e}", paths.settings.display()))?;
    let locale_warnings = i18n::init(
        cli.lang.as_deref().unwrap_or(&settings.language),
        Some(&paths.locales),
    );
    if cli.readonly || std::env::var("SSHELF_READONLY").is_ok_and(|v| v == "1") {
        settings.readonly = true;
    }
    if let Some(t) = cli.theme {
        settings.theme = t;
    }
    if cli.exit_after {
        settings.exit_after_session = true;
    }
    let default_path = sshconfig::home().join(".ssh/config");
    let config_path = cli
        .config
        .or_else(|| {
            (!settings.ssh_config.is_empty()).then(|| sshconfig::expand_tilde(&settings.ssh_config))
        })
        .unwrap_or_else(|| default_path.clone());
    let custom = config_path != default_path;

    if cli.list {
        let cfg = sshconfig::Config::load(&config_path)?;
        for h in cfg.hosts.iter().filter(|h| !h.is_pattern()) {
            println!("{}", h.name());
        }
        return Ok(());
    }

    // Ctrl+C / Ctrl+\ during a foreground ssh session go to the whole
    // process group; catch them here so only the child reacts. A caught
    // (not ignored) signal is reset to default in the child on exec.
    #[cfg(unix)]
    for sig in [signal_hook::consts::SIGINT, signal_hook::consts::SIGQUIT] {
        signal_hook::flag::register(
            sig,
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )?;
    }

    let mut app = App::new(settings, paths, config_path, custom)?;
    if let Some(w) = locale_warnings.first() {
        app.set_status(w.clone(), app::Level::Warn);
    }
    let mut terminal = ratatui::init();
    restore_only_for_this_thread();
    execute!(stdout(), EnableMouseCapture)?;
    let res = run(&mut terminal, &mut app);
    if app.queue.unfinished(None) > 0 {
        // The terminal may be gone, but the copying has to be stopped all the same.
        let _ = terminal.draw(|f| {
            ui::draw(f, &mut app);
            files::queue_view::draw_stopping(f, &app.theme);
        });
    }
    let left = app.stop_copying(STOP_COPYING);
    let _ = execute!(stdout(), DisableMouseCapture);
    ratatui::restore();
    for line in left {
        // `eprintln` would panic without a terminal, and the connections would stay.
        let _ = writeln!(std::io::stderr(), "{line}");
    }
    app.sessions.close_all();
    if app.settings.kill_tunnels_on_exit {
        app.tunnels.stop_all();
    } else if app.tunnels.running() > 0 {
        eprintln!(
            "{} tunnel(s) left running in the background",
            app.tunnels.running()
        );
    }
    res
}

/// ratatui's panic hook restores the terminal whichever thread panics. In the
/// background that is reported on the screen, which has to stay as it is.
fn restore_only_for_this_thread() {
    let main = std::thread::current().id();
    let restore = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if std::thread::current().id() == main {
            restore(info);
        }
    }));
}

fn run(terminal: &mut DefaultTerminal, app: &mut App) -> Result<()> {
    while !app.quit {
        terminal.draw(|f| ui::draw(f, app))?;
        if event::poll(Duration::from_millis(120))? {
            app.on_event(event::read()?);
            // Coalesce bursts (fast typing, scroll) into one redraw.
            while event::poll(Duration::ZERO)? {
                app.on_event(event::read()?);
            }
        }
        app.tick();
        if let Some(ext) = app.pending.take() {
            run_external(terminal, app, ext)?;
        }
    }
    Ok(())
}

fn set_title(title: &str) {
    let mut out = stdout();
    let _ = write!(out, "\x1b]0;{title}\x07");
    let _ = out.flush();
}

/// Suspend the TUI, run a command in the foreground, then come back.
fn run_external(terminal: &mut DefaultTerminal, app: &mut App, ext: External) -> Result<()> {
    execute!(stdout(), DisableMouseCapture, LeaveAlternateScreen)?;
    disable_raw_mode()?;
    // Drawing hides the cursor, and leaving the alternate screen does not
    // bring it back. The next draw hides it again.
    terminal.show_cursor()?;
    if app.settings.set_terminal_title {
        set_title(&ext.title);
    }
    let window = app
        .settings
        .set_terminal_title
        .then(tmux::Pane::current)
        .flatten()
        .and_then(|pane| pane.rename(&ext.title).map(|renamed| (pane, renamed)));
    println!(
        "\x1b[2m$ {}\x1b[0m",
        ext.argv
            .iter()
            .map(|a| util::shell_quote(a))
            .collect::<Vec<_>>()
            .join(" ")
    );
    let status = Command::new(&ext.argv[0]).args(&ext.argv[1..]).status();
    let (ok, code) = match &status {
        Ok(s) => (s.success(), s.code()),
        Err(e) => {
            eprintln!("cannot run {}: {e}", ext.argv[0]);
            (false, None)
        }
    };
    // What ssh said about a failed login is only here.
    let login_failed = ext.login.is_some() && !ok;
    if ext.pause || login_failed || status.is_err() {
        print!("\n\x1b[2mPress Enter to return to sshelf…\x1b[0m");
        let _ = stdout().flush();
        let mut s = String::new();
        let _ = std::io::stdin().read_line(&mut s);
    }
    if app.settings.set_terminal_title {
        set_title("sshelf");
    }
    if let Some((pane, renamed)) = window {
        pane.restore(renamed);
    }
    enable_raw_mode()?;
    execute!(stdout(), EnterAlternateScreen, EnableMouseCapture)?;
    terminal.clear()?;
    app.after_external(&ext, ok, code);
    Ok(())
}
