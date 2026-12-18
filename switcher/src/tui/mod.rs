//! Interactive terminal UI: terminal lifecycle and the input event loop.

mod app;
mod ui;

use std::io::{self, Stdout};

use crossterm::cursor::MoveTo;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{disable_raw_mode, enable_raw_mode, Clear, ClearType};
use ratatui::backend::CrosstermBackend;
use ratatui::{Terminal, TerminalOptions, Viewport};

use crate::error::Result;
use crate::manager::Manager;

use app::{App, LoginKind, LoginLaunch, Mode};
use crate::profile::Provider;
use ui::{CHROME_LINES, COMPACT_ROWS_PER_PROFILE, ROWS_PER_PROFILE};

/// Entry point from `main` when no subcommand is given.
pub fn run(manager: &mut Manager) -> Result<()> {
    if manager.profiles().is_empty() && manager.codex_profiles().is_empty() {
        eprintln!("No accounts yet. Add one with:");
        eprintln!("  accts-switcher add <name>           (Claude)");
        eprintln!("  accts-switcher codex login <name>   (Codex)");
        return Ok(());
    }

    let home = manager.paths().home.clone();
    let mut app = App::new(manager);
    // Start on a clean screen: clear the terminal and home the cursor so the
    // inline viewport anchors at the top rather than wherever the shell prompt
    // happened to sit. Clear::All (not Purge) keeps the prior output in
    // scrollback, so scrolling up still recovers it.
    execute!(io::stdout(), Clear(ClearType::All), MoveTo(0, 0))?;
    // The inline viewport's height is fixed at creation, so toggling the view
    // mode (which changes the per-profile height) rebuilds the terminal at the
    // new size while `app` — selection, usage, timers — lives across rebuilds.
    loop {
        let height = viewport_height(app.profiles().len(), app.compact());
        let mut terminal = setup_terminal(height)?;
        let result = event_loop(&mut terminal, &mut app);
        restore_terminal(&mut terminal)?;
        result?;
        if app.should_quit {
            break;
        }
    }
    // Once the TUI is fully torn down (raw mode off, viewport cleared), run any
    // sign-in the user asked for — a just-added account, or a re-login.
    let launch = app.take_launch_login();
    drop(app);
    match launch {
        Some(l) if l.provider == Provider::Claude => launch_claude_login(&l, &home),
        Some(l) => {
            // accts-switcher runs the ChatGPT sign-in itself (no CLI to hand
            // off to); the account is created/updated only if it succeeds.
            let method = crate::codex_oauth::Method::default_for_env();
            if let Err(e) = crate::commands::codex_login(manager, &l.name, method) {
                eprintln!("accts-switcher: Codex sign-in for '{}' failed: {e}", l.name);
            }
        }
        None => {}
    }
    Ok(())
}

/// Run the queued sign-in. Mirrors `claude-switcher-exec`: pins
/// `CLAUDE_CONFIG_DIR` to the resolved profile dir (not the `~/.claude-switcher`
/// symlink) so the OAuth token lands in this account's own slot — on macOS that
/// slot is keyed by a hash of the dir, so a re-login can only ever touch the
/// profile it was launched for. `claude` inherits the terminal for the
/// interactive flow.
fn launch_claude_login(launch: &LoginLaunch, home: &std::path::Path) {
    let mut cmd = std::process::Command::new("claude");
    cmd.env("CLAUDE_CONFIG_DIR", &launch.dir);
    // Also the command to print if `claude` turns out not to be on PATH.
    let manual = match launch.kind {
        LoginKind::NewProfile => {
            eprintln!("Launching Claude to sign in… (Ctrl-C to cancel)");
            "claude".to_string()
        }
        LoginKind::Relogin => {
            let mut manual = "claude auth login".to_string();
            cmd.args(["auth", "login"]);
            // Pre-populating the email makes it harder to sign the profile back
            // into the wrong account.
            if let Some(email) = &launch.email {
                cmd.args(["--email", email]);
                manual.push_str(&format!(" --email {email}"));
            }
            let as_who = launch.email.as_deref().map(|e| format!(" as {e}")).unwrap_or_default();
            eprintln!(
                "Signing '{}' in{as_who} — a browser window will open. (Ctrl-C to cancel)",
                launch.name
            );
            manual
        }
    };
    match cmd.status() {
        Ok(_) => report_login_result(launch, home),
        Err(e) => eprintln!(
            "accts-switcher: could not launch `claude` ({e}). Sign in yourself with:\n  \
             CLAUDE_CONFIG_DIR={} {manual}",
            launch.dir.display()
        ),
    }
}

/// After the flow exits, re-read the profile dir and say which account it now
/// holds. A re-login is usually there to correct a wrong account, so landing on
/// the wrong one again is worth naming here rather than leaving it to be noticed
/// on the next TUI launch.
fn report_login_result(launch: &LoginLaunch, home: &std::path::Path) {
    let account = crate::detect::inspect(&launch.dir, home);
    match (account.email.as_deref(), launch.email.as_deref()) {
        (Some(signed_in), Some(bound)) if signed_in != bound => eprintln!(
            "accts-switcher: '{}' is signed in as {signed_in}, but it's bound to {bound}.",
            launch.name
        ),
        (Some(signed_in), _) => {
            eprintln!("accts-switcher: '{}' is signed in as {signed_in}.", launch.name)
        }
        (None, _) if account.authenticated => {
            eprintln!("accts-switcher: '{}' is signed in.", launch.name)
        }
        (None, _) => eprintln!("accts-switcher: '{}' is still not signed in.", launch.name),
    }
}

/// Size the inline viewport to the content, capped so it never dominates the
/// terminal. The list scrolls if there are more profiles than fit.
fn viewport_height(profiles: usize, compact: bool) -> u16 {
    let per = if compact { COMPACT_ROWS_PER_PROFILE } else { ROWS_PER_PROFILE };
    let content = CHROME_LINES + per * profiles.max(1) as u16;
    content.clamp(CHROME_LINES + per, 28)
}

fn setup_terminal(height: u16) -> Result<Terminal<CrosstermBackend<Stdout>>> {
    enable_raw_mode()?;
    let backend = CrosstermBackend::new(io::stdout());
    let terminal = Terminal::with_options(
        backend,
        TerminalOptions {
            viewport: Viewport::Inline(height),
        },
    )?;
    Ok(terminal)
}

fn restore_terminal(terminal: &mut Terminal<CrosstermBackend<Stdout>>) -> Result<()> {
    disable_raw_mode()?;
    // Clear the inline viewport so no stale UI is left in the scrollback.
    terminal.clear()?;
    terminal.show_cursor()?;
    Ok(())
}

/// Run the input loop against the current viewport. Returns when the user quits
/// or toggles the view mode; the caller rebuilds the viewport in the latter
/// case (signaled via `App::take_view_dirty`).
fn event_loop(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    app: &mut App,
) -> Result<()> {
    loop {
        app.pump_usage();
        app.tick_auto_refresh();
        terminal.draw(|f| ui::draw(f, app))?;

        // Poll so the UI keeps refreshing as background usage lookups land,
        // rather than blocking indefinitely on a keypress.
        if !event::poll(std::time::Duration::from_millis(200))? {
            continue;
        }
        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        handle_key(app, key);
        // A view toggle needs a differently sized viewport; hand back so the
        // caller can rebuild it.
        if app.should_quit || app.take_view_dirty() {
            break;
        }
    }
    Ok(())
}

fn handle_key(app: &mut App, key: KeyEvent) {
    // Ctrl-C always quits, whatever the mode.
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
        app.should_quit = true;
        return;
    }

    match app.mode.clone() {
        Mode::Normal => handle_normal(app, key),
        Mode::Settings => handle_settings(app, key),
        Mode::Input { .. } => handle_input(app, key),
        Mode::ConfirmDelete { .. } => handle_confirm(app, key, App::confirm_delete),
        Mode::ConfirmRelogin { .. } => handle_confirm(app, key, App::confirm_relogin),
        Mode::PostAdd { .. } => handle_post_add(app, key),
        Mode::ChooseProvider { .. } => match key.code {
            KeyCode::Char('c') | KeyCode::Char('C') => app.choose_add_provider(Provider::Claude),
            KeyCode::Char('g') | KeyCode::Char('G') | KeyCode::Char('o') | KeyCode::Char('O') => {
                app.choose_add_provider(Provider::Codex)
            }
            KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => app.cancel(),
            _ => {}
        },
    }
}

fn handle_post_add(app: &mut App, key: KeyEvent) {
    match key.code {
        KeyCode::Enter => app.continue_to_login(),
        KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => app.skip_login(),
        _ => {}
    }
}

fn handle_normal(app: &mut App, key: KeyEvent) {
    // Any keypress clears a lingering status message.
    app.status = None;
    match key.code {
        KeyCode::Char('q') | KeyCode::Esc => app.should_quit = true,
        KeyCode::Down | KeyCode::Char('j') => app.select_next(),
        KeyCode::Up | KeyCode::Char('k') => app.select_prev(),
        KeyCode::Enter => app.activate(),
        KeyCode::Char('d') | KeyCode::Char('D') if !app.header_focused() => app.set_default(),
        KeyCode::Char('r') | KeyCode::Char('R') => app.manual_refresh(),
        KeyCode::Char('m') | KeyCode::Char('M') => app.toggle_compact(),
        KeyCode::Char('s') | KeyCode::Char('S') => app.open_settings(),
        _ => {}
    }
}

// The add / edit / delete actions live behind the settings menu so a stray
// keypress on the main list can't add, rename, or remove a profile. Esc backs
// out to the normal list.
fn handle_settings(app: &mut App, key: KeyEvent) {
    app.status = None;
    match key.code {
        KeyCode::Esc | KeyCode::Char('s') | KeyCode::Char('S') => app.cancel(),
        KeyCode::Down | KeyCode::Char('j') => app.select_next(),
        KeyCode::Up | KeyCode::Char('k') => app.select_prev(),
        KeyCode::Char('a') | KeyCode::Char('A') => app.begin_add(),
        KeyCode::Char('e') | KeyCode::Char('E') => app.begin_rename(),
        KeyCode::Char('l') | KeyCode::Char('L') => app.begin_relogin(),
        KeyCode::Char('d') | KeyCode::Char('D') => app.begin_delete(),
        _ => {}
    }
}

fn handle_input(app: &mut App, key: KeyEvent) {
    match key.code {
        KeyCode::Esc => app.cancel(),
        KeyCode::Enter => app.commit_input(),
        KeyCode::Backspace => app.input_backspace(),
        KeyCode::Char(c) => app.input_push(c),
        _ => {}
    }
}

// Shared y/n prompt; `confirm` is the action the current mode is asking about.
fn handle_confirm<'m>(app: &mut App<'m>, key: KeyEvent, confirm: fn(&mut App<'m>)) {
    match key.code {
        KeyCode::Char('y') | KeyCode::Char('Y') => confirm(app),
        KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => app.cancel(),
        _ => {}
    }
}
