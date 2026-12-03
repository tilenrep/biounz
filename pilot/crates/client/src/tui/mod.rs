pub mod app;
pub mod runtime;
pub mod session;
pub mod view;

use std::io::stdout;
use std::time::Duration;

use anyhow::{Context, Result};
use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use pilot_proto::config::ClientConfig;
use pilot_proto::Identity;
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;
use tokio::sync::mpsc;

use crate::tui::app::{App, Key, Msg, State};
use crate::tui::view::view;

/// Run the interactive TUI. The identity is loaded by the caller so a missing
/// key produces a clear CLI error instead of a broken alternate screen.
pub async fn run(
    config_path: std::path::PathBuf,
    config: ClientConfig,
    identity: Identity,
    identity_fingerprint: String,
) -> Result<()> {
    if std::env::var_os("PILOT_TUI_TEST").is_some() {
        return headless_check();
    }

    enable_raw_mode().context("enable raw mode")?;
    let mut out = stdout();
    execute!(out, EnterAlternateScreen, crossterm::cursor::Hide)
        .context("enter alternate screen")?;
    let guard = TerminalGuard;
    let backend = CrosstermBackend::new(out);
    let mut terminal = Terminal::new(backend).context("create terminal")?;
    terminal.clear().ok();

    let (ui_tx, mut ui_rx) = mpsc::unbounded_channel::<Msg>();

    let input_tx = ui_tx.clone();
    std::thread::spawn(move || loop {
        match crossterm::event::read() {
            Ok(Event::Key(key)) => {
                if key.kind != KeyEventKind::Press {
                    continue;
                }
                if let Some(key) = map_key(key.code, key.modifiers) {
                    if input_tx.send(Msg::Key(key)).is_err() {
                        break;
                    }
                }
            }
            Ok(_) => {}
            Err(_) => break,
        }
    });

    let state = State::new(
        config.profiles.clone(),
        config_path.display().to_string(),
        identity_fingerprint,
        config.last_screen.as_deref(),
        config.last_profile.as_deref(),
    );
    let mut app = App::new(state);
    app.state
        .set_scrollback(config.scrollback_lines.unwrap_or(5000));
    let cmd_tx = runtime::start(config_path, config, identity, ui_tx.clone());

    let mut tick = tokio::time::interval(Duration::from_millis(500));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        terminal
            .draw(|frame| view(&app.state, frame))
            .context("draw terminal")?;
        if app.state.should_quit {
            break;
        }
        tokio::select! {
            msg = ui_rx.recv() => {
                let Some(msg) = msg else { break };
                if let Some(cmd) = app.update(msg) {
                    if cmd_tx.send(cmd).is_err() {
                        break;
                    }
                }
            }
            _ = tick.tick() => {
                app.update(Msg::Tick);
            }
        }
    }

    drop(guard);
    Ok(())
}

struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(stdout(), LeaveAlternateScreen, crossterm::cursor::Show);
    }
}

fn map_key(code: KeyCode, modifiers: KeyModifiers) -> Option<Key> {
    let ctrl = modifiers.contains(KeyModifiers::CONTROL);
    Some(match code {
        KeyCode::Char(c) if ctrl => Key::Ctrl(c.to_ascii_lowercase()),
        KeyCode::Char(c) => Key::Char(c),
        KeyCode::Enter => Key::Enter,
        KeyCode::Esc => Key::Esc,
        KeyCode::Backspace => Key::Backspace,
        KeyCode::Delete => Key::Delete,
        KeyCode::Up => Key::Up,
        KeyCode::Down => Key::Down,
        KeyCode::Left => Key::Left,
        KeyCode::Right => Key::Right,
        KeyCode::Tab => Key::Tab,
        KeyCode::BackTab => Key::BackTab,
        KeyCode::PageUp => Key::PageUp,
        KeyCode::PageDown => Key::PageDown,
        KeyCode::Home => Key::Home,
        KeyCode::End => Key::End,
        _ => return None,
    })
}

/// Headless smoke mode used by CI: render every screen and modal with a
/// ratatui `TestBackend` without touching a real terminal.
fn headless_check() -> Result<()> {
    use ratatui::backend::TestBackend;

    let mut state = State::new(
        Vec::new(),
        "/tmp/client.json".into(),
        "PILOT-TEST".into(),
        None,
        None,
    );
    let mut terminal = Terminal::new(TestBackend::new(120, 40))?;
    for screen in app::Screen::ALL {
        state.screen = screen;
        terminal.draw(|frame| view(&state, frame))?;
    }
    println!(
        "pilot headless ok: rendered {} screens",
        app::Screen::ALL.len()
    );
    Ok(())
}
