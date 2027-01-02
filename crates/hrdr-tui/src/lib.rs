//! `hrdr-tui` — the interactive terminal UI.
//!
//! Layout: a scrolling transcript (assistant text, reasoning, tool calls) above
//! a vim-keybound input pane. The agent runs on a background task; its
//! [`hrdr_agent::AgentEvent`]s stream over a channel and the UI selects them against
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

mod ansi;
mod app;
mod contrast;
mod cursor_backend;
mod glyphs;
mod hudr_status;
mod theme;
mod trust_prompt;
mod tui;
pub use ansi::parse_line;
pub use trust_prompt::ask_trust;
mod ui;
#[cfg(windows)]
mod vt_input;

use std::collections::HashSet;
use std::io::{
    Stdout,
    stdout,
};
use std::sync::atomic::{
    AtomicBool,
    AtomicU64,
    Ordering,
};
use std::sync::{
    Arc,
    PoisonError,
    TryLockError,
};
use std::time::Duration;

use anyhow::Result;
use crossterm::cursor::SetCursorStyle;
use crossterm::event::{
    DisableBracketedPaste,
    DisableMouseCapture,
    EnableBracketedPaste,
    EnableMouseCapture,
    KeyboardEnhancementFlags,
    PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen,
    LeaveAlternateScreen,
    disable_raw_mode,
    enable_raw_mode,
};
use hjkl_clipboard::Clipboard;
use hrdr_agent::{
    AgentConfig,
    AgentRegistry,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

use app::App;

/// Set crossterm's colour gate to match the resolved depth.
///
/// crossterm reads `NO_COLOR` the first time it prints colour and remembers the
/// answer, so an explicit `color = "always"` has to open the gate before the
/// first draw; [`hrdr_app::ColorDepth::None`] closes it. Process-global, so this
/// runs at startup and on a reload, never per frame.
pub(crate) fn apply_color_policy(depth: hrdr_app::ColorDepth) {
    // The gate is one process-wide flag, and the tests that assert on it hold
    // [`color_gate::lock`] around the write and the read; every other test that
    // reaches this through a reload takes the same lock here, so a sibling test
    // cannot move the flag between those two steps.
    #[cfg(test)]
    let _gate = color_gate::lock();
    crossterm::style::force_color_output(depth != hrdr_app::ColorDepth::None);
}

/// Serialises the tests that write or read crossterm's process-global colour
/// gate.
///
/// nextest runs each test in its own process, so the lock is uncontended there;
/// plain `cargo test` runs them as threads in one process, where a reload test
/// opening the gate could otherwise land between another test's
/// `force_color_output(false)` and its assertion. The lock is reentrant on its
/// own thread, because the test that holds it calls the production code that
/// re-applies the policy.
#[cfg(test)]
mod color_gate {
    use std::cell::Cell;
    use std::sync::{
        Mutex,
        MutexGuard,
        PoisonError,
    };

    thread_local! {
        static HELD: Cell<bool> = const { Cell::new(false) };
    }

    pub(crate) struct Guard(Option<MutexGuard<'static, ()>>);

    impl Drop for Guard {
        fn drop(&mut self) {
            // Only the guard that took the lock may release the thread-local, or
            // a reentrant call would mark the lock free while its owner holds it.
            if let Some(guard) = self.0.take() {
                HELD.set(false);
                drop(guard);
            }
        }
    }

    /// Hold the gate for this thread, or nothing when this thread already does.
    pub(crate) fn lock() -> Guard {
        if HELD.get() {
            return Guard(None);
        }
        static LOCK: Mutex<()> = Mutex::new(());
        // A sibling test's panic must not poison the lock for everyone else.
        let guard = LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        HELD.set(true);
        Guard(Some(guard))
    }

    /// Whether this thread holds the gate. The data-home lock uses this to refuse
    /// the inverted acquisition order instead of deadlocking a sibling that holds
    /// them the other way round.
    pub(crate) fn held() -> bool {
        HELD.get()
    }
}

/// Whether the terminal is taken, so that the drop of the guard and a signal's
/// restore write to it only then. The lock orders them against taking it.
struct TerminalLease(std::sync::Mutex<bool>);

/// How long a restore waits for a take still under way, which a terminal that
/// reads nothing never finishes.
const TERMINAL_LEASE_TIMEOUT: Duration = Duration::from_millis(500);

static TERMINAL: TerminalLease = TerminalLease(std::sync::Mutex::new(false));

impl TerminalLease {
    /// Run `enter` to take the terminal, or answer `None` once a signal is
    /// `ending` the process.
    fn take<T>(&self, ending: fn() -> bool, enter: impl FnOnce() -> T) -> Option<T> {
        let mut taken = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if ending() {
            return None;
        }
        // Before it, so a failed take is restored too.
        *taken = true;
        Some(enter())
    }

    /// Run `restore` if the terminal is taken, or if the take has not finished
    /// within [`TERMINAL_LEASE_TIMEOUT`].
    fn give_back(&self, restore: impl FnOnce()) {
        let start = std::time::Instant::now();
        let taken = loop {
            match self.0.try_lock() {
                Ok(taken) => break Some(taken),
                Err(TryLockError::Poisoned(taken)) => break Some(taken.into_inner()),
                Err(TryLockError::WouldBlock) if start.elapsed() < TERMINAL_LEASE_TIMEOUT => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(TryLockError::WouldBlock) => break None,
            }
        };
        match taken {
            Some(mut taken) if *taken => {
                *taken = false;
                restore();
            }
            Some(_) => {}
            None => restore(),
        }
    }
}

/// Restores the terminal to a sane state on drop, even on panic.
struct TerminalGuard;

impl TerminalGuard {
    /// `None` once a signal is ending the process.
    fn enter() -> Result<Option<Self>> {
        let entered = TERMINAL.take(hrdr_tools::process_groups_ended, || -> Result<()> {
            enable_raw_mode()?;
            let mut out = stdout();
            execute!(
                out,
                EnterAlternateScreen,
                EnableBracketedPaste,
                EnableMouseCapture,
            )?;
            push_keyboard_enhancement(&mut out);
            Ok(())
        });
        match entered {
            Some(Ok(())) => Ok(Some(Self)),
            Some(Err(error)) => {
                // Raw mode may be on already.
                TERMINAL.give_back(leave_stdout);
                Err(error)
            }
            None => Ok(None),
        }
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
        TERMINAL.give_back(leave_stdout);
    }
}

fn leave_stdout() {
    let mut out = stdout();
    let _ = restore_terminal_state(&mut out);
    let _ = disable_raw_mode();
}

type Tui = Terminal<cursor_backend::CursorBackend<CrosstermBackend<Stdout>>>;

/// What a rebirth relaunch needs from the frontend that saved the session: the
/// resumed session id and the continuation prompt the restarted process submits
/// as its first turn. The original TUI startup command is deliberately dropped,
/// because the continuation replaces it. `main.rs` resolves the binary and
/// execs the relaunch from this plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RebirthPlan {
    /// The persisted session id the new process must resume explicitly.
    pub session_id: String,
    /// The continuation prompt sent as the first turn after the restart.
    pub note: String,
}

/// Why this platform cannot perform a rebirth, if it cannot.
///
/// Windows has no verified exec/spawn-and-wait path; any other non-Unix platform
/// lacks the exec implementation too. Both refuse before any save or quit side
/// effect, and `main.rs` checks the same refusal before it execs, rather than
/// silently appearing to restart.
pub fn rebirth_platform_refusal() -> Option<&'static str> {
    #[cfg(windows)]
    {
        Some("rebirth is not supported on Windows yet")
    }
    #[cfg(all(not(windows), not(unix)))]
    {
        Some("rebirth is not supported on this platform: no process exec support")
    }
    #[cfg(unix)]
    {
        None
    }
}

/// How the interactive TUI ended: an ordinary exit, or a rebirth whose session
/// is saved and open-lock released for `main.rs` to relaunch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunOutcome {
    /// The user quit the TUI normally.
    Exit,
    /// The session was saved and closed for an in-place restart; `main.rs`
    /// resolves the binary, rebuilds argv and execs the relaunch (Unix only,
    /// with `HRDR_REBIRTH_SESSION` set).
    Rebirth(RebirthPlan),
}

/// The startup input for a TUI launch: the optional startup line and the rebirth
/// target session id. `main.rs` reads and strips the target from
/// `HRDR_REBIRTH_SESSION` before the runtime; either may be passed directly by a
/// test.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StartupInput {
    /// A line of input to run as soon as the session is up, exactly as if typed
    /// into the input box: `hrdr /new`, `/model`, `!cmd`, `:command`, or a first
    /// message. Ignored when `rebirth_target` resumes a session with a
    /// continuation note.
    pub command: Option<String>,
    /// The exact session id a rebirth relaunch resumes; `None` for an ordinary
    /// launch.
    pub rebirth_target: Option<String>,
    /// Notice lines to show as startup toasts (for example what the one-time
    /// legacy-folder migration moved or left in place).
    pub notices: Vec<String>,
}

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
    let mut left = Ok(());
    TERMINAL.give_back(|| {
        left = leave_screen(terminal);
        if left.is_err() {
            // The terminal is no longer marked taken, so no later restore runs.
            leave_stdout();
        }
    });
    left
}

fn leave_screen(terminal: &mut Tui) -> Result<()> {
    disable_raw_mode()?;
    restore_terminal_state(terminal.backend_mut())?;
    terminal.show_cursor()?;
    Ok(())
}

/// Re-enter the TUI screen after [`suspend_terminal`], or after a caught
/// panic. Never returns once a signal is ending the process: the shutdown thread
/// ends it, and nothing more is to be drawn.
pub(crate) async fn resume_terminal(terminal: &mut Tui) -> Result<()> {
    match TERMINAL.take(hrdr_tools::process_groups_ended, || enter_screen(terminal)) {
        Some(entered) => entered,
        None => std::future::pending().await,
    }
}

fn enter_screen(terminal: &mut Tui) -> Result<()> {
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
/// `startup.command` is a line of input to run as soon as the session is up,
/// exactly as if it had been typed into the input box and submitted: `hrdr /new`
/// starts fresh, `hrdr /model` opens the picker, `hrdr '!git status'` runs the
/// shell escape, `hrdr ':review src/lib.rs'` expands into a prompt command, and
/// anything else is a first message to the model. A launch message waits while
/// `refused`'s picker is open — it is sent when a model is picked, and returned to
/// the input box on cancel — so that message is never sent on the identity the
/// account just refused. A local command that starts its own turn (`!cmd`,
/// `/init`, `/goal`, `/compact`) still does.
///
/// `refused` is a launch identity the account may not run: the session still
/// starts, its transcript says why, and the model picker opens on that provider's
/// usable models so the user chooses. It is ignored when the session is not on that
/// identity (an auto-resumed session brings its own).
/// `explicit_model` is `true` when the user passed `--model` on the CLI:
/// startup `auto_resume` then resumes the latest session's messages/state while
/// preserving the CLI-specified model instead of overwriting it with the saved
/// session's model. Manual `/resume` still adopts the selected session's model.
/// `startup.rebirth_target` is the exact session id read and stripped from
/// `HRDR_REBIRTH_SESSION` by `main.rs` before the Tokio runtime (or passed
/// directly by a test); `None` is an ordinary launch. The relaunch in
/// `main.rs` sets that variable on the exec'd process.
pub async fn run(
    config: AgentConfig,
    ui: hrdr_app::UiConfig,
    logo: &'static str,
    startup: StartupInput,
    refused: Option<RefusedDefault>,
    launch_overrides: hrdr_app::LaunchOverrides,
    explicit_model: bool,
) -> Result<RunOutcome> {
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

    // Before the terminal is taken, so no signal leaves it that way. Ctrl+C is
    // a key here. A SIGTERM or a hangup takes what hrdr started with it, and
    // hands the terminal back.
    hrdr_tools::end_groups_on_shutdown(
        &[
            hrdr_tools::Shutdown::Terminate,
            hrdr_tools::Shutdown::Hangup,
        ],
        || {
            TERMINAL.give_back(|| {
                // Raw mode first: writing to a terminal that reads nothing
                // blocks.
                let _ = disable_raw_mode();
                let _ = restore_terminal_state(&mut stdout());
            });
        },
    )?;
    let Some(_guard) = TerminalGuard::enter()? else {
        // The shutdown thread ends the process.
        return std::future::pending().await;
    };
    let backend = cursor_backend::CursorBackend::new(CrosstermBackend::new(stdout()));
    let mut terminal: Tui = Terminal::new(backend)?;

    // Session retention: a background worker compresses idle sessions and purges
    // old eligible ones. Gated on process uptime (`retention_sweep_start_after`),
    // session idleness (`retention_sweep_idle_after`), and `retention_sweep_interval`
    // (0 disables). Peer-safe via each session's open-lock, so several instances
    // coexist. The sweep is blocking fs I/O, so it runs on a blocking thread —
    // `hrdr_app::sweep_sessions_with_policy_keeping` is the whole of it, with the
    // registry naming the transcripts a live run still appends to.
    let retention_activity = Arc::new(RetentionActivity::new());
    let retention_schedule = retention_schedule_from_config(&config);
    let retention_policy = config.retention_policy();

    let mut app = App::new_with_options(config, ui, logo, explicit_model, true, || {
        Clipboard::new().ok()
    })?;
    app.show_startup_notices(&startup.notices);
    // Spawned after the App so the pass can ask its registry which transcripts
    // this process still holds: a retained run's `End` frame is not final, and a
    // steered stretch appends after it. The worker re-reads the registry every
    // pass, so a run that settles or ages out is picked up on the next one.
    let registry = app.registry.clone();
    let sessions = app.sessions.clone();
    let mut retention_guard = AbortOnDrop(retention_schedule.map(|schedule| {
        let activity = retention_activity.clone();
        let policy = retention_policy;
        tokio::spawn(run_retention_worker(schedule, activity, move || {
            let registry = registry.clone();
            let sessions = sessions.clone();
            async move {
                let _ = tokio::task::spawn_blocking(move || {
                    sweep_pass(&registry, &policy, |policy, keep| {
                        hrdr_app::sweep_sessions_with_policy_keeping_in(&sessions, policy, keep)
                    });
                })
                .await;
            }
        }))
    }));
    app.set_launch_overrides(launch_overrides);
    // A refused launch identity is the one thing to answer before the first frame:
    // say why, then put the user in front of the picker. The startup line runs after,
    // because the picker it may be waiting on is already up.
    apply_refused_default(&mut app, refused);
    app.spawn_connect_mcp();
    app.spawn_discover_extensions();
    let command = app
        .startup_command(startup.command, startup.rebirth_target.as_deref())
        .map_err(anyhow::Error::msg)?;
    app.spawn_auto_connect_hub();
    // Before the first frame, and only on the path that paints one: an explicit
    // `color = "always"` must win over the `NO_COLOR` crossterm memoised, and
    // `never` must close the gate. After the terminal is entered and after every
    // fallible startup step above, because a launch that fails before its first
    // frame has drawn nothing — and crossterm's gate is process-global, so leaving
    // it flipped for a run that never painted is a side effect nobody asked for.
    apply_color_policy(app.color_depth);
    let loop_result =
        tui::run_loop(&mut app, &mut terminal, command, true, &retention_activity).await;
    retention_guard.abort();
    // Restore the terminal and release the session open-lock (dropping `App`)
    // before the caller receives the outcome.
    drop(terminal);
    drop(_guard);
    let outcome = loop_result?;
    report_undelivered_peer_messages(&app);
    report_exit_save_errors(&app);
    drop(app);
    Ok(outcome)
}

/// Retry cadence while the session is busy (turn, compaction, `!command`,
/// sub-agent, or background task in flight), capped by the configured sweep
/// interval.
const RETENTION_BUSY_RETRY_DELAY: Duration = Duration::from_secs(30);

/// Floor on the retry sleep after recent user input, so a sub-second remainder
/// cannot spin-loop if the clock advances in tiny steps.
const RETENTION_MIN_RETRY_DELAY: Duration = Duration::from_secs(1);

/// Lock-free activity telemetry shared between [`tui::run_loop`] (writer) and
/// the background retention worker (reader), so the worker can defer sweeps
/// without blocking the UI thread.
pub(crate) struct RetentionActivity {
    origin: tokio::time::Instant,
    busy: AtomicBool,
    last_input_ms: AtomicU64,
    #[cfg(test)]
    mock_elapsed_ms: Option<Arc<AtomicU64>>,
}

impl RetentionActivity {
    pub(crate) fn new() -> Self {
        Self {
            origin: tokio::time::Instant::now(),
            busy: AtomicBool::new(false),
            last_input_ms: AtomicU64::new(0),
            #[cfg(test)]
            mock_elapsed_ms: None,
        }
    }

    #[cfg(test)]
    fn with_mock_clock(clock: Arc<AtomicU64>) -> Self {
        Self {
            origin: tokio::time::Instant::now(),
            busy: AtomicBool::new(false),
            last_input_ms: AtomicU64::new(0),
            mock_elapsed_ms: Some(clock),
        }
    }

    fn elapsed_ms(&self) -> u64 {
        #[cfg(test)]
        if let Some(clock) = &self.mock_elapsed_ms {
            return clock.load(Ordering::Relaxed);
        }
        u64::try_from(self.origin.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    pub(crate) fn note_user_input(&self) {
        self.last_input_ms
            .store(self.elapsed_ms(), Ordering::Relaxed);
    }

    pub(crate) fn set_busy(&self, busy: bool) {
        self.busy.store(busy, Ordering::Relaxed);
    }

    pub(crate) fn is_busy(&self) -> bool {
        self.busy.load(Ordering::Relaxed)
    }

    pub(crate) fn idle_for(&self) -> Duration {
        let now_ms = self.elapsed_ms();
        let last_ms = self.last_input_ms.load(Ordering::Relaxed);
        Duration::from_millis(now_ms.saturating_sub(last_ms))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RetentionSchedule {
    start_after: Duration,
    idle_after: Duration,
    interval: Duration,
}

/// Resolve the background retention schedule from config, or `None` when no
/// retention policy threshold is enabled or `retention_sweep_interval == 0`.
fn retention_schedule_from_config(config: &AgentConfig) -> Option<RetentionSchedule> {
    let policy = config.retention_policy();
    let policy_enabled = policy.session_compress_after.filter(|&t| t > 0).is_some()
        || policy.session_purge_after.filter(|&t| t > 0).is_some()
        || policy.subagent_compress_after.filter(|&t| t > 0).is_some()
        || policy.subagent_purge_after.filter(|&t| t > 0).is_some();
    if !policy_enabled {
        return None;
    }
    let interval_secs = config
        .retention_sweep_interval
        .unwrap_or(hrdr_agent::DEFAULT_RETENTION_SWEEP_INTERVAL_SECS);
    if interval_secs == 0 {
        return None;
    }
    let start_after = Duration::from_secs(
        config
            .retention_sweep_start_after
            .unwrap_or(hrdr_agent::DEFAULT_RETENTION_SWEEP_START_AFTER),
    );
    let idle_after = Duration::from_secs(
        config
            .retention_sweep_idle_after
            .unwrap_or(hrdr_agent::DEFAULT_RETENTION_SWEEP_IDLE_AFTER),
    );
    Some(RetentionSchedule {
        start_after,
        idle_after,
        interval: Duration::from_secs(interval_secs),
    })
}

/// Background retention worker loop: waits `start_after`, then runs `run_sweep`
/// every `interval` once the session is neither busy nor within `idle_after` of
/// the last user input. A skipped pass retries after a short gap rather than
/// waiting a full `interval`.
async fn run_retention_worker<F, Fut>(
    schedule: RetentionSchedule,
    activity: Arc<RetentionActivity>,
    run_sweep: F,
) where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    run_retention_worker_with_sleep(schedule, activity, tokio::time::sleep, run_sweep).await;
}

async fn run_retention_worker_with_sleep<S, SFut, F, Fut>(
    schedule: RetentionSchedule,
    activity: Arc<RetentionActivity>,
    mut sleep: S,
    mut run_sweep: F,
) where
    S: FnMut(Duration) -> SFut,
    SFut: std::future::Future<Output = ()>,
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    if !schedule.start_after.is_zero() {
        sleep(schedule.start_after).await;
    }
    loop {
        if activity.is_busy() {
            sleep(RETENTION_BUSY_RETRY_DELAY.min(schedule.interval)).await;
            continue;
        }
        let idle = activity.idle_for();
        if idle < schedule.idle_after {
            let remaining = schedule.idle_after.saturating_sub(idle);
            sleep(
                remaining
                    .max(RETENTION_MIN_RETRY_DELAY)
                    .min(schedule.interval),
            )
            .await;
            continue;
        }
        run_sweep().await;
        sleep(schedule.interval).await;
    }
}

/// Run one retention pass: hand the sweep the transcripts a live run still
/// appends to, alongside the policy the worker captured at launch.
///
/// The sweep is a parameter so a test can see exactly what the pass hands over;
/// production passes `hrdr_app::sweep_sessions_with_policy_keeping`. A pass that
/// dropped the set would compress or purge a retained run's transcript under the
/// writer still appending to it.
fn sweep_pass<F>(registry: &AgentRegistry, policy: &hrdr_agent::RetentionPolicy, sweep: F)
where
    F: FnOnce(&hrdr_agent::RetentionPolicy, &HashSet<std::path::PathBuf>),
{
    let keep = registry.retained_transcript_stems();
    sweep(policy, &keep);
}

/// Aborts a spawned background task on explicit [`Self::abort`] or on drop
/// (covering early `?` returns and unwinds).
struct AbortOnDrop(Option<tokio::task::JoinHandle<()>>);

impl AbortOnDrop {
    fn abort(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.abort();
    }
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

/// Report any session-save failures from the graceful-exit flush on the
/// restored terminal so a failed final save or clean-shutdown marker write is
/// never lost silently behind the closed alt screen.
fn report_exit_save_errors(app: &App) {
    for error in &app.exit_save_errors {
        eprintln!("hrdr: {error}");
    }
}

#[cfg(test)]
mod color_policy_tests {
    use super::apply_color_policy;
    use crossterm::style::Colored;
    use hrdr_app::ColorDepth;

    /// Puts crossterm's process-global colour gate back where a test found it,
    /// whichever way that test ends: a failing assertion unwinds through this, so
    /// the closed gate it leaves behind stays inside the test that closed it
    /// instead of reaching every later test in the same binary.
    ///
    /// It holds the gate's own value rather than a depth, because the flag is the
    /// only state crossterm exposes: `None` is how to close it, any other depth
    /// opens it.
    struct RestoreColorGate {
        was_disabled: bool,
    }

    impl RestoreColorGate {
        /// Read the gate. The caller must hold [`crate::color_gate::lock`] for as
        /// long as this lives, so no sibling test can move the flag first.
        fn new() -> Self {
            Self {
                was_disabled: Colored::ansi_color_disabled_memoized(),
            }
        }

        /// Put the gate back. Idempotent, so a test can assert on the value it
        /// restored and still leave this to run again on an unwind.
        fn put_back(&self) {
            apply_color_policy(if self.was_disabled {
                ColorDepth::None
            } else {
                ColorDepth::TrueColor
            });
        }
    }

    impl Drop for RestoreColorGate {
        fn drop(&mut self) {
            self.put_back();
        }
    }

    /// The gate is crossterm's own and reads no terminal, so the only state it
    /// exposes is the memoised flag: a resolved depth other than `None` leaves
    /// colour on, `None` turns it off.
    #[test]
    fn a_resolved_depth_opens_or_closes_crossterms_colour_gate() {
        // Process-global and memoised: hold the gate against the tests that
        // write it, and put back what this process had, so a run that shares one
        // process with the other tests does not leave the gate closed behind it.
        let _gate = crate::color_gate::lock();
        let restore = RestoreColorGate::new();
        apply_color_policy(ColorDepth::Ansi16);
        assert!(
            !Colored::ansi_color_disabled_memoized(),
            "an explicit depth leaves colour on"
        );
        apply_color_policy(ColorDepth::None);
        assert!(
            Colored::ansi_color_disabled_memoized(),
            "no colour closes the gate"
        );
        restore.put_back();
        assert_eq!(
            Colored::ansi_color_disabled_memoized(),
            restore.was_disabled,
            "the gate is back where the test found it"
        );
    }

    /// Whether this process has a terminal crossterm could switch to raw mode on:
    /// stdin, or — when that is not a tty — the `/dev/tty` crossterm opens in its
    /// place. Where one is reachable, [`crate::run`] takes the terminal over and
    /// never returns, so the setup-failure path does not exist there.
    #[cfg(unix)]
    fn terminal_reachable() -> bool {
        use std::io::IsTerminal;

        std::io::stdin().is_terminal() || std::fs::File::open("/dev/tty").is_ok()
    }

    /// A launch whose terminal setup fails draws nothing, so it must not touch
    /// crossterm's process-global colour gate: a caller that keeps the process
    /// afterwards still has to see the gate where it left it.
    ///
    /// The failure is the real one — no terminal to enter — because that is the
    /// path whose ordering is under test, and the only way to reach it in-process.
    /// It therefore runs wherever the process has no controlling terminal (CI, and
    /// any non-tty invocation) and skips on one, where `run` would take it over.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_launch_with_no_terminal_leaves_the_colour_gate_alone() {
        if terminal_reachable() {
            eprintln!(
                "skipping: a terminal is reachable, so `run` would enter it and never return"
            );
            return;
        }
        // Process-global, and this test reads it: hold the gate against the tests
        // that write it, and put it back where this process had it.
        let _gate = crate::color_gate::lock();
        let restore = RestoreColorGate::new();
        apply_color_policy(ColorDepth::TrueColor);
        assert!(
            !Colored::ansi_color_disabled_memoized(),
            "the gate starts open, so a closed one below is this run's doing"
        );

        // `never` is the policy that closes the gate, so it is the one a run that
        // never drew would leave behind.
        let ui = hrdr_app::UiConfig {
            color: Some("never".to_owned()),
            ..Default::default()
        };
        let result = crate::run(
            hrdr_agent::AgentConfig::default(),
            ui,
            "",
            crate::StartupInput::default(),
            None,
            hrdr_app::LaunchOverrides::default(),
            false,
        )
        .await;

        assert!(
            result.is_err(),
            "with no terminal, `run` fails its terminal setup"
        );
        assert!(
            !Colored::ansi_color_disabled_memoized(),
            "a launch that never drew a frame must not close the gate"
        );

        restore.put_back();
        assert_eq!(
            Colored::ansi_color_disabled_memoized(),
            restore.was_disabled,
            "the gate is back where the test found it"
        );
    }

    /// The guard's whole job, on the path that needs it: a test that fails after
    /// closing the gate unwinds through the drop and leaves the gate where it
    /// found it, instead of turning every later test in this binary monochrome.
    #[test]
    fn a_failing_test_restores_the_colour_gate() {
        let _gate = crate::color_gate::lock();
        let was_disabled = Colored::ansi_color_disabled_memoized();
        let flipped = if was_disabled {
            ColorDepth::TrueColor
        } else {
            ColorDepth::None
        };
        let unwound = std::panic::catch_unwind(|| {
            let _restore = RestoreColorGate::new();
            apply_color_policy(flipped);
            assert_ne!(
                Colored::ansi_color_disabled_memoized(),
                was_disabled,
                "the gate really was flipped, so the restore has something to undo"
            );
            panic!("the failing assertion the guard has to survive");
        });
        assert!(unwound.is_err(), "the closure panicked");
        assert_eq!(
            Colored::ansi_color_disabled_memoized(),
            was_disabled,
            "a failed test leaves the gate where it found it"
        );
    }
}

#[cfg(test)]
mod retention_tests {
    use std::sync::Arc;
    use std::sync::atomic::{
        AtomicU64,
        AtomicUsize,
        Ordering,
    };
    use std::time::Duration;

    use hrdr_agent::{
        AgentConfig,
        AgentEntry,
        AgentRegistry,
        MAIN_KEY,
    };
    use tokio::sync::{
        mpsc,
        oneshot,
    };

    use super::{
        App,
        RETENTION_BUSY_RETRY_DELAY,
        RetentionActivity,
        RetentionSchedule,
        retention_schedule_from_config,
        run_retention_worker_with_sleep,
        sweep_pass,
    };

    type SleepFuture = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

    /// Deterministic fake sleep + monotonic clock for testing the retention
    /// worker without real-time sleeps or tokio's `test-util` feature.
    struct StepClock {
        now_ms: Arc<AtomicU64>,
        rx: mpsc::UnboundedReceiver<(Duration, oneshot::Sender<()>)>,
    }

    impl StepClock {
        fn new() -> (
            Self,
            Arc<RetentionActivity>,
            impl FnMut(Duration) -> SleepFuture,
        ) {
            let now_ms = Arc::new(AtomicU64::new(0));
            let activity = Arc::new(RetentionActivity::with_mock_clock(now_ms.clone()));
            let (tx, rx) = mpsc::unbounded_channel();
            let sleep = move |dur: Duration| -> SleepFuture {
                let tx = tx.clone();
                Box::pin(async move {
                    let (wake_tx, wake_rx) = oneshot::channel();
                    let _ = tx.send((dur, wake_tx));
                    let _ = wake_rx.await;
                })
            };
            (Self { now_ms, rx }, activity, sleep)
        }

        fn advance(&self, dur: Duration) {
            let add = u64::try_from(dur.as_millis()).unwrap_or(u64::MAX);
            self.now_ms.fetch_add(add, Ordering::Relaxed);
        }

        async fn next_sleep(&mut self) -> (Duration, oneshot::Sender<()>) {
            self.rx.recv().await.expect("worker stopped unexpectedly")
        }
    }

    #[test]
    fn retention_schedule_respects_policy_and_interval_zero() {
        let mut cfg = AgentConfig::default();
        // Default config has retention enabled and default sweep cadence.
        assert_eq!(
            retention_schedule_from_config(&cfg),
            Some(RetentionSchedule {
                start_after: Duration::from_secs(hrdr_agent::DEFAULT_RETENTION_SWEEP_START_AFTER),
                idle_after: Duration::from_secs(hrdr_agent::DEFAULT_RETENTION_SWEEP_IDLE_AFTER),
                interval: Duration::from_secs(hrdr_agent::DEFAULT_RETENTION_SWEEP_INTERVAL_SECS),
            })
        );

        // `retention_sweep_interval = 0` disables the background worker even when
        // retention policy thresholds are set.
        cfg.retention_sweep_interval = Some(0);
        assert_eq!(retention_schedule_from_config(&cfg), None);

        // All four policy thresholds disabled (`None` / `Some(0)`) also disables
        // the worker even when interval is positive.
        cfg.retention_sweep_interval = Some(3600);
        cfg.retention_session_compress_after = Some(0);
        cfg.retention_session_purge_after = None;
        cfg.retention_subagent_compress_after = None;
        cfg.retention_subagent_purge_after = Some(0);
        assert_eq!(retention_schedule_from_config(&cfg), None);
    }

    #[tokio::test]
    async fn retention_worker_waits_for_start_after_then_runs_when_idle() {
        let (mut clock, activity, sleep) = StepClock::new();
        let runs = Arc::new(AtomicUsize::new(0));
        let schedule = RetentionSchedule {
            start_after: Duration::from_secs(600),
            idle_after: Duration::from_secs(120),
            interval: Duration::from_secs(3600),
        };

        let runs_cb = runs.clone();
        let handle = tokio::spawn(run_retention_worker_with_sleep(
            schedule,
            activity,
            sleep,
            move || {
                let runs_cb = runs_cb.clone();
                async move {
                    runs_cb.fetch_add(1, Ordering::SeqCst);
                }
            },
        ));

        // First sleep is `start_after` (600s); no sweep has run yet.
        let (dur, wake) = clock.next_sleep().await;
        assert_eq!(dur, Duration::from_secs(600));
        assert_eq!(
            runs.load(Ordering::SeqCst),
            0,
            "worker must not run before start_after elapses"
        );

        // Once `start_after` elapses while idle, sweep runs immediately and
        // schedules the next pass at `interval`.
        clock.advance(dur);
        let _ = wake.send(());
        let (next_dur, _next_wake) = clock.next_sleep().await;
        assert_eq!(
            runs.load(Ordering::SeqCst),
            1,
            "worker must run once start_after elapses when idle"
        );
        assert_eq!(next_dur, Duration::from_secs(3600));

        handle.abort();
    }

    #[tokio::test]
    async fn retention_worker_skips_while_busy_and_runs_promptly_after_clearing() {
        let (mut clock, activity, sleep) = StepClock::new();
        activity.set_busy(true);
        let runs = Arc::new(AtomicUsize::new(0));
        let schedule = RetentionSchedule {
            start_after: Duration::from_secs(600),
            idle_after: Duration::from_secs(120),
            interval: Duration::from_secs(3600),
        };

        let runs_cb = runs.clone();
        let handle = tokio::spawn(run_retention_worker_with_sleep(
            schedule,
            activity.clone(),
            sleep,
            move || {
                let runs_cb = runs_cb.clone();
                async move {
                    runs_cb.fetch_add(1, Ordering::SeqCst);
                }
            },
        ));

        // Complete `start_after` while busy -> must skip and retry after the
        // short busy retry delay (not 3600s).
        let (dur, wake) = clock.next_sleep().await;
        assert_eq!(dur, Duration::from_secs(600));
        clock.advance(dur);
        let _ = wake.send(());

        let (retry_dur, retry_wake) = clock.next_sleep().await;
        assert_eq!(runs.load(Ordering::SeqCst), 0);
        assert_eq!(retry_dur, RETENTION_BUSY_RETRY_DELAY);

        // Clear busy during the short retry sleep -> runs promptly when it wakes.
        activity.set_busy(false);
        clock.advance(retry_dur);
        let _ = retry_wake.send(());

        let (next_dur, _next_wake) = clock.next_sleep().await;
        assert_eq!(
            runs.load(Ordering::SeqCst),
            1,
            "worker should run promptly after busy clears without waiting a full interval"
        );
        assert_eq!(next_dur, Duration::from_secs(3600));

        handle.abort();
    }

    #[tokio::test]
    async fn retention_worker_waits_for_idle_after_recent_user_input() {
        let (mut clock, activity, sleep) = StepClock::new();
        let runs = Arc::new(AtomicUsize::new(0));
        let schedule = RetentionSchedule {
            start_after: Duration::from_secs(600),
            idle_after: Duration::from_secs(120),
            interval: Duration::from_secs(3600),
        };

        let runs_cb = runs.clone();
        let handle = tokio::spawn(run_retention_worker_with_sleep(
            schedule,
            activity.clone(),
            sleep,
            move || {
                let runs_cb = runs_cb.clone();
                async move {
                    runs_cb.fetch_add(1, Ordering::SeqCst);
                }
            },
        ));

        // User interacts at t=550s (50s before `start_after`).
        let (dur, wake) = clock.next_sleep().await;
        assert_eq!(dur, Duration::from_secs(600));
        clock.advance(Duration::from_secs(550));
        activity.note_user_input();
        clock.advance(Duration::from_secs(50));
        let _ = wake.send(());

        // At t=600s, idle_for is 50s (< 120s), so worker defers for remaining 70s
        // (not the full 3600s interval).
        let (grace_dur, grace_wake) = clock.next_sleep().await;
        assert_eq!(
            runs.load(Ordering::SeqCst),
            0,
            "worker must defer while within idle_after of recent user input"
        );
        assert_eq!(grace_dur, Duration::from_secs(70));

        // Once the remaining 70s elapses, sweep runs and schedules `interval`.
        clock.advance(grace_dur);
        let _ = grace_wake.send(());
        let (next_dur, _next_wake) = clock.next_sleep().await;
        assert_eq!(
            runs.load(Ordering::SeqCst),
            1,
            "worker must run once remaining idle_after grace elapses"
        );
        assert_eq!(next_dur, Duration::from_secs(3600));

        handle.abort();
    }

    #[tokio::test]
    async fn retention_worker_repeats_on_interval_and_defers_if_busy_at_repeat_mark() {
        let (mut clock, activity, sleep) = StepClock::new();
        let runs = Arc::new(AtomicUsize::new(0));
        let schedule = RetentionSchedule {
            start_after: Duration::from_secs(0),
            idle_after: Duration::from_secs(0),
            interval: Duration::from_secs(600),
        };

        let runs_cb = runs.clone();
        let handle = tokio::spawn(run_retention_worker_with_sleep(
            schedule,
            activity.clone(),
            sleep,
            move || {
                let runs_cb = runs_cb.clone();
                async move {
                    runs_cb.fetch_add(1, Ordering::SeqCst);
                }
            },
        ));

        // First run immediately (start_after == 0, idle_after == 0), then sleeps `interval`.
        let (dur, wake) = clock.next_sleep().await;
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert_eq!(dur, Duration::from_secs(600));

        // Second run after `interval` when idle.
        clock.advance(dur);
        let _ = wake.send(());
        let (dur2, wake2) = clock.next_sleep().await;
        assert_eq!(runs.load(Ordering::SeqCst), 2);
        assert_eq!(dur2, Duration::from_secs(600));

        // Busy at the third repeat mark -> deferred with short retry gap.
        activity.set_busy(true);
        clock.advance(dur2);
        let _ = wake2.send(());
        let (retry_dur, retry_wake) = clock.next_sleep().await;
        assert_eq!(
            runs.load(Ordering::SeqCst),
            2,
            "repeat pass must defer while busy"
        );
        assert_eq!(retry_dur, RETENTION_BUSY_RETRY_DELAY);

        // Busy clears -> runs at next short retry wake.
        activity.set_busy(false);
        clock.advance(retry_dur);
        let _ = retry_wake.send(());
        let (dur3, _wake3) = clock.next_sleep().await;
        assert_eq!(runs.load(Ordering::SeqCst), 3);
        assert_eq!(dur3, Duration::from_secs(600));

        handle.abort();
    }

    #[test]
    fn app_is_retention_busy_tracks_turns_compaction_subagents_and_background_tasks() {
        let tmp = tempfile::tempdir().unwrap();
        let config = AgentConfig {
            base_url: "http://127.0.0.1:1/v1".to_string(),
            model: "local://test-model".parse().unwrap(),
            cwd: tmp.path().to_path_buf(),
            sandbox: hrdr_tools::SandboxMode::None,
            ..Default::default()
        };
        let ui = hrdr_app::UiConfig {
            auto_resume: false,
            ..Default::default()
        };
        let app = App::new(config.clone(), ui, "logo").unwrap();

        // Fresh idle app is not busy.
        assert!(!app.is_retention_busy());

        // Main turn running -> busy.
        app.registry.begin_turn(MAIN_KEY);
        assert!(app.is_retention_busy());
        app.registry.end_turn(MAIN_KEY);
        assert!(!app.is_retention_busy());

        // Main compacting -> busy.
        app.registry.update(MAIN_KEY, |e| e.compacting = true);
        assert!(app.is_retention_busy());
        app.registry.update(MAIN_KEY, |e| e.compacting = false);
        assert!(!app.is_retention_busy());

        // Active (not yet done) sub-agent -> busy; once done -> idle.
        let sub = hrdr_agent::Agent::new(config).expect("minimal sub-agent");
        let sub_key = app.registry.next_id();
        app.registry.register(AgentEntry {
            key: sub_key,
            bg_id: None,
            tool_id: None,
            label: "sub".to_string(),
            profile: None,
            model: sub.model_name(),
            provider: Some(sub.provider_name().to_string()),
            base_url: sub.endpoint_base_url(),
            effort: None,
            auto_compact: true,
            compaction_reserved: 0,
            auto_compact_at: None,
            sandbox: hrdr_tools::SandboxMode::None,
            todos: Default::default(),
            goal: Default::default(),
            background_tasks: Default::default(),
            usage: Default::default(),
            events: hrdr_agent::event_log(),
            stamp: std::sync::Arc::new(hrdr_agent::StampSource::new()),
            reasoning_open: false,
            pending_notices: Vec::new(),
            turn: hrdr_agent::TurnStats::default(),
            agent: hrdr_agent::AgentState::Loaded(hrdr_agent::AgentHandle::new(sub)),
            mailbox: hrdr_agent::Mailbox::new(),
            running: false,
            compacting: false,
            done: false,
            delivered: false,
            pinned: false,
            transcript: None,
            transcript_dir: None,
            transcript_stem: None,
            restored: None,
            retention: Default::default(),
            peer_access: false,
            residency: None,
        });
        assert!(app.is_retention_busy());
        app.registry.update(sub_key, |e| e.done = true);
        assert!(!app.is_retention_busy());

        // Running background task -> busy; once done -> idle.
        app.background_tasks
            .lock()
            .unwrap()
            .push(hrdr_tools::BackgroundTask {
                id: 1,
                kind: hrdr_tools::BackgroundKind::Task,
                tool_id: None,
                label: "bg".to_string(),
                log: String::new(),
                done: false,
                result: None,
                delivered: false,
                cancelled: false,
                ..Default::default()
            });
        assert!(app.is_retention_busy());
        app.background_tasks.lock().unwrap()[0].done = true;
        assert!(!app.is_retention_busy());

        // A repeating watch listens all session long, so it is not work to wait for.
        app.background_tasks
            .lock()
            .unwrap()
            .push(hrdr_tools::BackgroundTask {
                id: 2,
                kind: hrdr_tools::BackgroundKind::Command,
                repeat: Some(hrdr_tools::RepeatSpec::Command("listen".to_string())),
                ..Default::default()
            });
        assert!(!app.is_retention_busy());
    }

    /// The pass the worker runs hands the sweep the transcripts a live run still
    /// appends to — and an empty set when nothing is held. Dropping the set from
    /// the pass is how the round-1 loss happened: the sweep compressed or purged a
    /// retained run's transcript under the writer still appending to it.
    #[test]
    fn a_retention_pass_keeps_the_transcripts_a_live_run_still_appends_to() {
        let dir = std::path::Path::new("/sessions/p/subagents/s");
        let transcript_dir = hrdr_agent::ChildTranscriptDir::resolve(
            std::path::Path::new("/sessions/p"),
            hrdr_agent::SessionRelativePath::parse("subagents/s").unwrap(),
        );
        let live = AgentRegistry::new();
        live.register(AgentEntry {
            key: 1,
            bg_id: Some(1),
            tool_id: None,
            label: "explorer".to_string(),
            profile: None,
            model: String::new(),
            provider: None,
            base_url: String::new(),
            effort: None,
            auto_compact: true,
            compaction_reserved: 0,
            auto_compact_at: None,
            sandbox: hrdr_tools::SandboxMode::None,
            todos: Default::default(),
            goal: Default::default(),
            background_tasks: Default::default(),
            usage: Default::default(),
            events: hrdr_agent::event_log(),
            stamp: std::sync::Arc::new(hrdr_agent::StampSource::new()),
            reasoning_open: false,
            pending_notices: Vec::new(),
            turn: hrdr_agent::TurnStats::default(),
            agent: hrdr_agent::AgentState::Unloaded,
            mailbox: hrdr_agent::Mailbox::new(),
            running: true,
            compacting: false,
            done: false,
            delivered: false,
            pinned: false,
            transcript: None,
            transcript_dir: Some(transcript_dir),
            transcript_stem: Some(hrdr_agent::SubagentId::new("000-held")),
            restored: None,
            retention: Default::default(),
            peer_access: false,
            residency: None,
        });

        let policy = hrdr_agent::RetentionPolicy::default();
        let mut handed = Vec::new();
        sweep_pass(&live, &policy, |_, keep| handed.push(keep.clone()));
        // Nothing held: the same pass hands over an empty set.
        sweep_pass(&AgentRegistry::new(), &policy, |_, keep| {
            handed.push(keep.clone());
        });

        assert_eq!(
            handed,
            vec![
                std::iter::once(dir.join("000-held")).collect(),
                std::collections::HashSet::new(),
            ],
            "a held run's transcript is kept; a pass with nothing held keeps nothing"
        );
    }
}

#[cfg(test)]
mod terminal_lease_tests {
    use super::*;

    fn lease() -> TerminalLease {
        TerminalLease(std::sync::Mutex::new(false))
    }

    /// Whether `give_back` ran its restore.
    fn restores(lease: &TerminalLease) -> bool {
        let mut restored = false;
        lease.give_back(|| restored = true);
        restored
    }

    #[test]
    fn a_terminal_is_restored_once_and_only_when_taken() {
        let lease = lease();
        assert!(!restores(&lease), "never taken");

        assert_eq!(lease.take(|| false, || 1), Some(1));

        assert!(restores(&lease));
        assert!(!restores(&lease), "already given back");
    }

    #[test]
    fn nothing_is_taken_once_a_signal_is_ending_the_process() {
        let lease = lease();

        let entered = lease.take(|| true, || panic!("entered"));

        assert_eq!(entered, None::<()>);
        assert!(!restores(&lease));
    }

    /// As `$EDITOR` leaves the screen and hrdr takes it again.
    #[test]
    fn a_restore_while_suspended_writes_nothing() {
        let lease = lease();
        lease.take(|| false, || ());
        assert!(restores(&lease), "suspending");

        assert!(!restores(&lease), "restored while suspended");
    }

    #[test]
    fn a_resume_after_ending_takes_nothing() {
        let lease = lease();
        lease.take(|| false, || ());
        assert!(restores(&lease), "suspending");

        let resumed = lease.take(|| true, || panic!("resumed"));

        assert_eq!(resumed, None::<()>);
        assert!(!restores(&lease));
    }

    /// The panic hook leaves the screen without telling the lease.
    #[test]
    fn a_terminal_still_marked_taken_is_taken_again() {
        let lease = lease();
        lease.take(|| false, || ());

        assert_eq!(lease.take(|| false, || 1), Some(1));
    }

    /// A take stuck in a write does not keep the restore for good.
    #[test]
    fn a_take_that_never_finishes_is_restored_over() {
        let lease = lease();
        let (taking, taken) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        std::thread::scope(|scope| {
            let lease_taken = &lease;
            scope.spawn(move || {
                lease_taken.take(
                    || false,
                    || {
                        taking.send(()).expect("send");
                        // Ends on the send below, or when a failure drops it.
                        let _ = released.recv_timeout(Duration::from_secs(30));
                    },
                )
            });
            taken.recv().expect("the take is under way");
            let start = std::time::Instant::now();

            assert!(restores(&lease));

            assert!(start.elapsed() < Duration::from_secs(10));
            release.send(()).expect("release");
        });
    }
}
