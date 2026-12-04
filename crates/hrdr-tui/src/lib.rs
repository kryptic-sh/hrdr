//! `hrdr-tui` — the interactive terminal UI.
//!
//! Layout: a scrolling transcript (assistant text, reasoning, tool calls) above
//! a vim-keybound input pane. The agent runs on a background task; its
//! [`AgentEvent`]s stream over a channel and the UI selects them against
//! crossterm's async `EventStream`, so input stays responsive during a turn.
//!
//! Workflow: type in the input (Insert mode), `Esc` to Normal, `Enter` to send.

// Every test in this crate — including one written tomorrow by someone who read none
// of this — runs with `$HOME` and the XDG roots pointed at a throwaway directory. The
// `extern crate` is what links `hrdr-test-support`'s life-before-main ctor into this
// test binary; rustc drops a dependency nothing references, and a dropped ctor is a
// test writing the developer's real sessions. Do not remove it.
#[cfg(test)]
extern crate hrdr_test_support;

mod app;
mod cursor_backend;
mod theme;
mod trust_prompt;
mod tui;
pub use trust_prompt::ask_trust;
mod ui;
#[cfg(windows)]
mod vt_input;

use std::io::{Stdout, stdout};

use anyhow::Result;
use crossterm::cursor::SetCursorStyle;
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use hrdr_agent::AgentConfig;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

use app::App;

/// Restores the terminal to a sane state on drop, even on panic.
struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> Result<Self> {
        enable_raw_mode()?;
        let mut out = stdout();
        execute!(
            out,
            EnterAlternateScreen,
            EnableBracketedPaste,
            EnableMouseCapture,
        )?;
        push_keyboard_enhancement(&mut out);
        Ok(Self)
    }
}

/// Ask for keyboard enhancement, and carry on without it if refused.
///
/// Enhancement is a *nicety*: with it, `Shift+Enter` and friends arrive
/// unambiguously; without it, they don't, and everything else works exactly as
/// before. So it must never be the reason hrdr fails to start — and it was.
/// crossterm implements neither the push nor the pop for Windows at all (both
/// report `Unsupported` on every Windows terminal, VT-capable or not), and a
/// `?` on it made hrdr print "Keyboard progressive enhancement not implemented
/// for the legacy Windows API" and exit 1 before painting a single frame.
fn push_keyboard_enhancement(out: &mut impl std::io::Write) {
    let _ = execute!(
        out,
        PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES),
    );
}

/// Restore the terminal to its normal state: the cursor style, keyboard
/// enhancement flags, mouse capture, alternate screen and bracketed paste
/// hrdr switched on. Idempotent; errors are the caller's to handle.
fn restore_terminal_state(out: &mut impl std::io::Write) -> std::io::Result<()> {
    // Hand the cursor back the way we found it.
    execute!(out, SetCursorStyle::DefaultUserShape)?;
    // Popped before leaving the alternate screen, whose flag stack it belongs to,
    // and on its own: it fails on every Windows terminal (see
    // [`push_keyboard_enhancement`]), and inside one `execute!` that error
    // short-circuits every command after it — the alternate screen was never
    // left, mouse capture never released, and suspending for `$EDITOR` quit hrdr.
    let _ = execute!(out, PopKeyboardEnhancementFlags);
    execute!(
        out,
        DisableMouseCapture,
        LeaveAlternateScreen,
        DisableBracketedPaste,
    )
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let mut out = stdout();
        let _ = restore_terminal_state(&mut out);
        let _ = disable_raw_mode();
    }
}

type Tui = Terminal<cursor_backend::CursorBackend<CrosstermBackend<Stdout>>>;

/// A startup identity that was refused for access, and what the TUI should do
/// about it: explain, then open the model picker on its provider's usable models.
///
/// `main` builds this when the launch identity cannot run. The TUI never
/// substitutes a model itself — a person is at the keyboard, so the picker is
/// the answer. Until they choose, the session stays on the refused identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefusedDefault {
    /// The identity this launch settled on and the account refused. Also the
    /// check the TUI makes before acting: an auto-resumed session adopts its own
    /// model, and a refused LAUNCH identity says nothing about what that runs.
    pub refused: hrdr_agent::ModelRef,
    /// The line explaining the refusal, naming the identity that failed.
    pub notice: String,
}

/// Leave the TUI screen so an external program (e.g. `$EDITOR`) can use the
/// terminal: drop raw mode, the alt screen, and the keyboard enhancements.
pub(crate) fn suspend_terminal(terminal: &mut Tui) -> Result<()> {
    disable_raw_mode()?;
    restore_terminal_state(terminal.backend_mut())?;
    terminal.show_cursor()?;
    Ok(())
}

/// Re-enter the TUI screen after [`suspend_terminal`].
pub(crate) fn resume_terminal(terminal: &mut Tui) -> Result<()> {
    enable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        EnterAlternateScreen,
        EnableBracketedPaste,
        EnableMouseCapture,
    )?;
    push_keyboard_enhancement(terminal.backend_mut());
    Ok(())
}

/// Launch the interactive TUI against the configured agent, with `ui` holding
/// the display knobs (theme, icons, vim mode, …) split out of the agent config.
///
/// `logo` is the ASCII art the session header animates — the caller owns it (the
/// binary also prints it above `--help`), so the TUI never embeds one.
///
/// `command` is a line of input to run as soon as the session is up, exactly as if
/// it had been typed into the input box and submitted: `hrdr /new` starts fresh,
/// `hrdr /model` opens the picker, `hrdr '!git status'` runs the shell escape,
/// `hrdr ':review src/lib.rs'` expands into a prompt command, and anything else is
/// a first message to the model. A launch message waits while `refused`'s picker is
/// open — it is sent when a model is picked, and returned to the input box on
/// cancel — so that message is never sent on the identity the account just refused.
/// A local command that starts its own turn (`!cmd`, `/init`, `/goal`, `/compact`)
/// still does.
///
/// `refused` is a launch identity the account may not run: the session still
/// starts, its transcript says why, and the model picker opens on that provider's
/// usable models so the user chooses. It is ignored when the session is not on that
/// identity (an auto-resumed session brings its own).
pub async fn run(
    config: AgentConfig,
    ui: hrdr_app::UiConfig,
    logo: &'static str,
    command: Option<String>,
    refused: Option<RefusedDefault>,
    launch_overrides: hrdr_agent::LaunchOverrides,
) -> Result<()> {
    // Install a panic hook that restores the terminal to its normal state
    // *before* the panic message and backtrace are printed.  Without this the
    // message lands inside the alt screen and is immediately cleared on exit —
    // the crash looks like a silent exit.  `TerminalGuard::drop` performs the
    // same cleanup during the unwind, so a double-restore is harmless: every
    // crossterm operation used here is idempotent and errors are ignored.
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // Best-effort restore; errors are intentionally swallowed so we never
        // mask the real panic message with a secondary I/O failure.
        let mut out = stdout();
        let _ = restore_terminal_state(&mut out);
        let _ = disable_raw_mode();
        prev_hook(info);
    }));

    let _guard = TerminalGuard::enter()?;
    let backend = cursor_backend::CursorBackend::new(CrosstermBackend::new(stdout()));
    let mut terminal: Tui = Terminal::new(backend)?;

    // Session retention: a background worker compresses idle sessions and purges
    // old eligible ones. First pass 30s after start (out of the way of launch),
    // then hourly. Peer-safe via each session's open-lock, so several instances
    // coexist. The sweep is blocking fs I/O, so it runs on a blocking thread —
    // `hrdr_agent::sweep_sessions_with_policy` is the whole of it.
    let policy = config.retention_policy();
    if policy.session_compress_after.filter(|&t| t > 0).is_some()
        || policy.session_purge_after.filter(|&t| t > 0).is_some()
        || policy.subagent_compress_after.filter(|&t| t > 0).is_some()
        || policy.subagent_purge_after.filter(|&t| t > 0).is_some()
    {
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            loop {
                let _ = tokio::task::spawn_blocking(move || {
                    hrdr_app::sweep_sessions_with_policy(&policy)
                })
                .await;
                tokio::time::sleep(std::time::Duration::from_secs(60 * 60)).await;
            }
        });
    }

    let mut app = App::new(config, ui, logo)?;
    app.set_launch_overrides(launch_overrides);
    // A refused launch identity is the one thing to answer before the first frame:
    // say why, then put the user in front of the picker. The startup line runs after,
    // because the picker it may be waiting on is already up.
    apply_refused_default(&mut app, refused);
    app.connect_mcp().await;
    tui::run_loop(&mut app, &mut terminal, command, true).await?;
    drop(terminal);
    drop(_guard);
    report_undelivered_peer_messages(&app);
    Ok(())
}

/// Act on the launch identity's recovery: `Some(refused)` explains it and opens the
/// picker before the first frame; `None` — the ordinary launch — does nothing.
///
/// A free function so a test can drive the exact wiring production takes. The e2e
/// helpers call [`App::recover_refused_default`] directly, which would stay green if
/// `run` stopped calling it.
pub(crate) fn apply_refused_default(app: &mut App, refused: Option<RefusedDefault>) {
    if let Some(refused) = refused {
        app.recover_refused_default(refused);
    }
}

/// Say, on the restored terminal, how many peer messages the exiting session
/// accepted but never handed its agent — their senders were told "accepted".
fn report_undelivered_peer_messages(app: &App) {
    let undelivered = app.messaging.undelivered_on_exit;
    if undelivered > 0 {
        eprintln!("hrdr: {undelivered} peer message(s) were not delivered before exit");
    }
}
