//! The status row's renderers: the custom `statusline_command` runner (one shell
//! command at a time, its stdout parsed into the bar's spans, its failure kept
//! beside the last good line instead of blanking the row) and the embedded hudr
//! bar's cached render.
//!
//! Nothing here runs on the UI thread. [`App::refresh_statusline`] builds the
//! payload and, when the line it describes has moved, spawns the command and
//! returns; the child's result comes back as [`TurnMsg::StatusLine`] and is
//! painted by a later frame. The payload carries every input the bar shows —
//! turn state, usage, sub-agent and task counts, session name, cwd, terminal
//! width — so a changed document *is* the "the line is stale" signal, and a
//! command that renders time-varying output also re-runs on the configured
//! interval while a turn is in flight.

use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::path::{
    Path,
    PathBuf,
};
use std::time::{
    Duration,
    Instant,
};

use futures_util::FutureExt;
use ratatui::text::Span;
use tokio::io::{
    AsyncReadExt,
    AsyncWriteExt,
};
use tokio::process::Command;
use tokio::sync::mpsc;

use super::{
    App,
    StatusBarRenderer,
    TurnMsg,
};

/// How long one run may take before it is killed and its previous line kept.
const TIMEOUT: Duration = Duration::from_secs(2);

/// The limit for a test about anything but the limit: on a loaded machine a
/// shell can need more than [`TIMEOUT`] just to start.
#[cfg(test)]
pub(super) const TEST_TIMEOUT: Duration = Duration::from_secs(60);

/// Most stdout bytes one run may produce. A command that floods its output is
/// reported as a failure — the reader is told, rather than the run sitting on a
/// full pipe until the timeout — and its child is killed; whatever a line longer
/// than the terminal would draw is truncated on the way to the row.
const MAX_OUTPUT: u64 = 64 * 1024;

/// Where the status-line command starts.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum StatusLineDir {
    /// Inherit hrdr's working directory — the open folder outside jail.
    #[default]
    Inherit,
    /// Start in the user's home directory. `None` means there is no home
    /// directory, so the command does not run.
    Home(Option<PathBuf>),
}

/// The custom status-line command: what to run, how often, and what the last run
/// produced.
pub(crate) struct StatusLine {
    /// The shell command; `None` keeps the built-in bar.
    command: Option<String>,
    /// Minimum spacing between the extra runs made while a turn is in flight;
    /// zero re-runs on events only.
    interval: Duration,
    /// How long one run may take: [`TIMEOUT`], except where a test raises it.
    timeout: Duration,
    /// The last good line, parsed from the command's ANSI stdout.
    line: Option<Vec<Span<'static>>>,
    /// Why the last run produced no line, shown as a muted suffix. Kept across
    /// runs so the reader sees it beside the line that is still on screen.
    error: Option<String>,
    /// The failure a notice has already been raised for. One notice per distinct
    /// error: a command that fails on every interval is not a toast storm.
    notified: Option<String>,
    /// A run is in flight: at most one at a time, so a slow command cannot
    /// pile up processes behind the UI.
    in_flight: bool,
    /// Bumped for every run. A result carries the generation it was started
    /// under, so one whose command has since been reloaded away — or that a
    /// newer run has replaced — is dropped instead of painted over the state it
    /// no longer describes.
    generation: u64,
    /// The payload the in-flight (or last completed) run was given, and when it
    /// started — the pair the staleness check compares against.
    last_payload: Option<String>,
    last_started: Option<Instant>,
}

impl StatusLine {
    pub(crate) fn new(command: Option<String>, interval_secs: u64) -> Self {
        Self {
            command,
            interval: Duration::from_secs(interval_secs),
            timeout: TIMEOUT,
            line: None,
            error: None,
            notified: None,
            in_flight: false,
            generation: 0,
            last_payload: None,
            last_started: None,
        }
    }

    /// Adopt a reloaded command/interval. A different command (or none) starts
    /// from nothing: the line on screen was produced for a command that is no
    /// longer configured, and painting it would describe the old renderer. The
    /// generation carries over, so a run still in flight under the old command
    /// is recognisable as stale when it lands.
    pub(crate) fn reconfigure(&mut self, command: Option<String>, interval_secs: u64) {
        if self.command == command {
            self.interval = Duration::from_secs(interval_secs);
            return;
        }
        let generation = self.generation.wrapping_add(1);
        let timeout = self.timeout;
        *self = Self::new(command, interval_secs);
        self.generation = generation;
        self.timeout = timeout;
    }

    /// Whether a command is configured at all. The cheap answer to "is any of
    /// this worth doing", asked before the payload is built.
    pub(crate) fn active(&self) -> bool {
        self.command.is_some()
    }

    #[cfg(test)]
    pub(crate) fn command(&self) -> Option<&str> {
        self.command.as_deref()
    }

    #[cfg(test)]
    pub(crate) fn interval(&self) -> Duration {
        self.interval
    }

    /// Give the command longer than [`TIMEOUT`]. A reload keeps it.
    #[cfg(test)]
    pub(super) fn set_timeout(&mut self, timeout: Duration) {
        self.timeout = timeout;
    }

    /// The line to paint, once a run has produced one. `None` means the native
    /// bar draws the row.
    pub(crate) fn line(&self) -> Option<&[Span<'static>]> {
        self.line.as_deref()
    }

    /// Why the last run produced no line, if it failed.
    pub(crate) fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Whether the bare failure has to take the row: a command is configured, no
    /// good line has ever landed, and the last run failed. Then there is no line
    /// to keep, and the native bar would report the command as working when it
    /// is not — so the muted reason is painted in its place.
    pub(crate) fn shows_error(&self) -> bool {
        self.active() && self.line.is_none() && self.error.is_some()
    }

    /// Force the next frame to re-run the command, whatever the payload.
    ///
    /// Called while the bar is hidden: nothing is painted there, so the payload
    /// this remembers is one no reader ever saw, and letting it stand would make
    /// the first visible frame compare equal and keep the stale line.
    pub(crate) fn invalidate(&mut self) {
        self.last_payload = None;
    }

    /// Adopt one run's result: a line replaces the previous one, a failure keeps
    /// it and records why.
    ///
    /// Returns the notice to raise, when the failure is one the reader has not
    /// already been told about. A result from a superseded generation is ignored
    /// outright: it describes a document nothing paints any more, and clearing
    /// `in_flight` for it would let a second run start beside the current one.
    pub(crate) fn on_result(
        &mut self,
        generation: u64,
        result: Result<Vec<Span<'static>>, String>,
    ) -> Option<String> {
        if generation != self.generation {
            return None;
        }
        self.in_flight = false;
        match result {
            Ok(spans) if !spans.is_empty() => {
                self.line = Some(spans);
                self.error = None;
                // A good run re-arms the notice: the next failure is news again.
                self.notified = None;
                None
            }
            // An empty line is a failure, not a blank bar: a command that prints
            // nothing has said nothing about the session, and blanking the row
            // would hide the figures that were there.
            Ok(_) => self.fail("no output".to_string()),
            Err(reason) => self.fail(reason),
        }
    }

    /// Record why a run produced no line, and say whether the reader needs to
    /// hear about it — once per distinct failure, not once per frame.
    fn fail(&mut self, reason: String) -> Option<String> {
        let notice = (self.notified.as_deref() != Some(reason.as_str()))
            .then(|| format!("status line command failed: {reason}"));
        self.notified = Some(reason.clone());
        self.error = Some(reason);
        notice
    }

    /// Spawn the command if the line it would draw has moved, or the interval is
    /// due while a turn runs. Never waits on the child and never runs two at
    /// once.
    #[cfg(test)]
    fn refresh(&mut self, payload: String, running: bool, tx: &mpsc::Sender<TurnMsg>) {
        self.refresh_in(payload, running, StatusLineDir::Inherit, tx);
    }

    /// The same as `refresh`, with the working directory the command starts in.
    /// In jail that is the user's home directory instead of the open folder;
    /// with no home directory the command does not run at all.
    pub(crate) fn refresh_in(
        &mut self,
        payload: String,
        running: bool,
        dir: StatusLineDir,
        tx: &mpsc::Sender<TurnMsg>,
    ) {
        let Some(command) = self.command.as_deref() else {
            return;
        };
        let cwd = match dir {
            StatusLineDir::Inherit => None,
            StatusLineDir::Home(Some(home)) => Some(home),
            StatusLineDir::Home(None) => return,
        };
        if self.in_flight {
            // The next frame sees the still-changed payload and spawns again.
            return;
        }
        let changed = self.last_payload.as_deref() != Some(payload.as_str());
        let tick = running
            && !self.interval.is_zero()
            && self
                .last_started
                .is_none_or(|started| started.elapsed() >= self.interval);
        if !changed && !tick {
            return;
        }
        self.generation += 1;
        let generation = self.generation;
        self.last_payload = Some(payload.clone());
        self.last_started = Some(Instant::now());
        self.in_flight = true;
        spawn(
            generation,
            command.to_string(),
            payload,
            cwd,
            self.timeout,
            tx.clone(),
        );
    }
}

impl App {
    /// Whether the embedded hudr bar owns the row: the renderer is `hudr` and no
    /// `statusline_command` is configured. A custom command outranks the
    /// renderer, so it keeps the row from its first run — and the built-in
    /// sections draw until then.
    pub(crate) fn hudr_bar_active(&self) -> bool {
        !self.status_line.active() && self.statusbar_renderer == StatusBarRenderer::Hudr
    }

    /// Let the status-line command render the session, if one is configured.
    ///
    /// Called once per frame by [`crate::ui::draw`], and only while the status
    /// row is actually shown. Building the document reads only in-memory state
    /// (the TODO list's lock is taken and released here, before anything
    /// renders), and the child is spawned, never awaited.
    pub(crate) fn refresh_statusline(&mut self) {
        if !self.status_line.active() {
            return;
        }
        let payload = payload_for(self);
        // The spinner's own predicate: a sub-agent still working under an idle
        // main keeps an animating renderer ticking.
        let running = self.any_pane_running();
        let dir = if self.session_jailed() {
            StatusLineDir::Home(hrdr_tools::program_start_dir())
        } else {
            StatusLineDir::Inherit
        };
        self.status_line.refresh_in(payload, running, dir, &self.tx);
    }
}

/// The JSON document the command reads on stdin, built from the same inputs the
/// native bar is built from plus the figures the bar does not show.
pub(super) fn payload_for(app: &App) -> String {
    let session = crate::ui::truncate_chars(&app.state().name, 28);
    let (inputs, extras) = frame_inputs(app, &session);
    hrdr_app::statusline_json(&hrdr_app::statusline_payload(&inputs, &extras))
}

/// The typed hudr input for this frame, with the payload document it describes.
///
/// The same [`StatusInputs`](hrdr_app::StatusInputs) and
/// [`UsageExtras`](hrdr_app::UsageExtras) the custom command's document is built
/// from, mapped into hudr's input instead of serialised: hudr then derives the
/// same state its JSON ingester would, without the round trip.
pub(crate) fn hudr_input(app: &App) -> (hudr::state::HudInput, String) {
    let session = crate::ui::truncate_chars(&app.state().name, 28);
    let (inputs, extras) = frame_inputs(app, &session);
    let payload = hrdr_app::statusline_payload(&inputs, &extras);
    let json = hrdr_app::statusline_json(&payload);
    (crate::hudr_status::input(&payload, &extras), json)
}

/// The bar's inputs plus the figures it does not show — the pair every
/// status-line renderer is built from. Shared so the custom command's document
/// and the embedded hudr bar cannot describe different sessions.
fn frame_inputs<'a>(
    app: &'a App,
    session: &'a str,
) -> (hrdr_app::StatusInputs<'a>, hrdr_app::UsageExtras) {
    let pane = app.panes.active_pane();
    let inputs = crate::ui::status_inputs(app, session);
    let rows = hrdr_app::pane_rows(&app.panes);
    let subs = rows.iter().filter(|row| !row.id.is_main());
    let task_count = app
        .todos
        .lock()
        .map(|todos| {
            todos
                .iter()
                .filter(|task| !crate::ui::todo_is_finished(&task.status))
                .count()
        })
        .unwrap_or(0);
    let extras = hrdr_app::UsageExtras {
        // The absolute path, never the `~`-collapsed display form: a renderer
        // resolves the branch and repository from it.
        cwd: app.dir_cwd.to_string_lossy().into_owned(),
        // The raw session name, not the bar's truncated display copy.
        session: (!app.state().name.is_empty()).then(|| app.state().name.clone()),
        // The session's spend, not the focused agent's: the main entry carries
        // the live total every agent adds to (`AgentRegistry::record`).
        cost_usd: app.panes.main().state().usage.cost_usd,
        cost_partial: app.panes.main().state().usage.cost_partial,
        cache_read_tokens: pane.state().usage.cache_read_tokens,
        cache_write_tokens: pane.state().usage.cache_write_tokens,
        subagents_running: subs
            .clone()
            .filter(|row| row.status == hrdr_app::PaneStatus::Running)
            .count(),
        subagents_total: subs.count(),
        task_count,
        // The plain editor has no vim modes, so it reports none rather than
        // claiming everyone is in "text" mode.
        vim_mode: app
            .vim_mode
            .then(|| app.editor.mode_label().to_ascii_lowercase()),
        agent_state: Some(
            if pane.compacting {
                "compacting"
            } else if pane.status == hrdr_app::PaneStatus::Running {
                "working"
            } else {
                "idle"
            }
            .to_string(),
        ),
        terminal_width: Some(app.terminal_width),
        // The focused pane's own provider quota report (live rate limits, its
        // live plan windows, or cached ones for that same provider). Never
        // leaks another provider's quota onto a focused sub-agent.
        quota: app.focused_provider_quota(),
    };
    (inputs, extras)
}

/// The embedded hudr bar's current render, cached by everything it is a
/// function of: the payload, the width, hrdr's `[hudr]` table, the frame's
/// glyph and colour decisions, and the sandbox mode.
///
/// hudr's renderer reads its config file and resolves its colour mode, so
/// re-running it for a frame that changed nothing is pure waste: the cache is
/// what makes "the payload is the staleness signal" cheap. hudr's config
/// files are watched beside hrdr's own: an event for one drops the key
/// ([`HudrBar::invalidate`]) and the next frame loads them again, while a
/// config reload ([`HudrBar::reset`]) drops the notice history too — a
/// `/reload` is the reader asking for the config again.
#[derive(Default)]
pub(crate) struct HudrBar {
    /// The key the cached spans were rendered under; `None` before the first
    /// render, after a reset and after a config-file event.
    key: Option<HudrKey>,
    line: Vec<Span<'static>>,
    /// The problems the last render reported, one per faulty file or rejected
    /// table, so each is noticed once — not once per frame — and one that goes
    /// away and comes back is news again.
    notified: Vec<String>,
    /// Problems raised this frame and the reader has not been told yet.
    notice: Option<String>,
    /// How many times hudr's renderer has run: a test counts these instead of
    /// comparing pointers a freed allocation could hand out again.
    #[cfg(test)]
    renders: u64,
}

/// What a rendered line is a function of. A frame that changes none of these
/// paints the same spans.
#[derive(PartialEq)]
struct HudrKey {
    payload: String,
    width: u16,
    facts: crate::hudr_status::Facts,
}

impl HudrBar {
    /// Drop the cached render and the notice history: nothing painted describes
    /// the config that is loaded now.
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }

    /// Drop only the cached render: the next frame loads hudr's config again,
    /// but what the reader has already been told stays told — an automatic
    /// config event says nothing new; `/reload` ([`HudrBar::reset`]) does.
    pub(crate) fn invalidate(&mut self) {
        self.key = None;
    }

    /// The spans to paint for this frame, rendering through hudr only when the
    /// payload, the width, the override table, the frame's decisions or the
    /// sandbox mode moved.
    pub(crate) fn line(
        &mut self,
        input: &hudr::state::HudInput,
        payload: String,
        width: u16,
        facts: crate::hudr_status::Facts,
    ) -> &[Span<'static>] {
        let stale = self
            .key
            .as_ref()
            .is_none_or(|key| key.payload != payload || key.width != width || key.facts != facts);
        if stale {
            let (line, problems) = crate::hudr_status::render(input, width, &facts);
            self.report(problems);
            self.line = line;
            self.key = Some(HudrKey {
                payload,
                width,
                facts,
            });
            #[cfg(test)]
            {
                self.renders += 1;
            }
        }
        &self.line
    }

    /// Raise the problems the reader has not been told about yet — each new
    /// message once — and forget the ones that are gone, so a message that
    /// returns later is news again. A notice nobody has taken yet survives a
    /// report with nothing new in it.
    fn report(&mut self, problems: Vec<String>) {
        if problems == self.notified {
            return;
        }
        let fresh: Vec<&str> = problems
            .iter()
            .map(String::as_str)
            .filter(|problem| !self.notified.iter().any(|old| old == problem))
            .collect();
        if !fresh.is_empty() {
            self.notice = Some(format!("hudr status bar: {}", fresh.join("; ")));
        }
        self.notified = problems;
    }

    /// The notice this frame's render raised, if it raised one.
    pub(crate) fn take_notice(&mut self) -> Option<String> {
        self.notice.take()
    }
}

/// Run the command off-thread and post its parsed line back to the UI loop.
fn spawn(
    generation: u64,
    command: String,
    payload: String,
    dir: Option<PathBuf>,
    timeout: Duration,
    tx: mpsc::Sender<TurnMsg>,
) {
    tokio::spawn(async move {
        let result = caught(run_in(&command, &payload, dir.as_deref(), timeout)).await;
        let _ = tx.send(TurnMsg::StatusLine(generation, result)).await;
    });
}

/// One command exchange, with a panic inside it turned into a failure.
///
/// The result message is what clears [`StatusLine::in_flight`]; a task that
/// panicked would never send one, and the command would never run again.
async fn caught(
    exchange: impl Future<Output = Result<Vec<Span<'static>>, String>>,
) -> Result<Vec<Span<'static>>, String> {
    AssertUnwindSafe(exchange)
        .catch_unwind()
        .await
        .unwrap_or_else(|_| Err("the runner panicked".to_string()))
}

/// Feed `payload` to the command's stdin, close it, and read the ANSI line it
/// prints. Any failure — it would not start, exited non-zero, said nothing,
/// flooded [`MAX_OUTPUT`], or outlived `timeout` — comes back as the reason the
/// previous line is kept.
async fn run_in(
    command: &str,
    payload: &str,
    cwd: Option<&Path>,
    timeout: Duration,
) -> Result<Vec<Span<'static>>, String> {
    let expired = async {
        tokio::time::sleep(timeout).await;
        format!("timed out after {}s", timeout.as_secs())
    };
    run_until(command, payload, cwd, expired).await
}

/// [`run_in`], cut short when `expired` resolves, with the reason it gives.
async fn run_until(
    command: &str,
    payload: &str,
    cwd: Option<&Path>,
    expired: impl Future<Output = String>,
) -> Result<Vec<Span<'static>>, String> {
    let (mut child, mut group) = shell(command, cwd)?;
    let exchange = async {
        if let Some(mut stdin) = child.stdin.take() {
            match stdin.write_all(payload.as_bytes()).await {
                Ok(()) => {
                    // Closing stdin is how the command learns the document is
                    // complete. A command that closed it first is fine — some
                    // only print, and never read.
                    let _ = stdin.shutdown().await;
                }
                // A command that never reads its stdin closes the pipe under
                // us; that says nothing about the line it prints.
                Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => {}
                Err(e) => return Err(format!("stdin: {e}")),
            }
        }
        let mut out = Vec::new();
        if let Some(mut stdout) = child.stdout.take() {
            let mut buf = [0u8; 8192];
            loop {
                let read = stdout
                    .read(&mut buf)
                    .await
                    .map_err(|e| format!("stdout: {e}"))?;
                if read == 0 {
                    break;
                }
                // Refusing the bytes past the cap (rather than reading them and
                // cutting) is what stops a flooding command: it blocks on a full
                // pipe, and this run ends instead of waiting out the timeout.
                if out.len() + read > MAX_OUTPUT as usize {
                    return Err("output too large".to_string());
                }
                out.extend_from_slice(&buf[..read]);
            }
        }
        let status = child.wait().await.map_err(|e| format!("wait: {e}"))?;
        Ok::<_, String>((status, out))
    };
    let outcome = tokio::select! {
        // A run that finished counts, even when its time is up as well.
        biased;
        finished = exchange => finished,
        // Unconstrained, as in `tokio::time::timeout`: an exchange that always
        // has something to read uses up the task's budget, and the timer would
        // then report that it is not due.
        reason = tokio::task::unconstrained(expired) => Err(reason),
    };
    // A run cut short (the timeout, flooded output, a stdin error other than a
    // broken pipe, a failed stdout read or wait) takes down the whole tree the
    // command started, not just the shell: a child it backgrounded would
    // otherwise outlive the kill. A panic inside the exchange unwinds through
    // `group`'s drop, which does the same. A run that finished releases the
    // group instead, so a child the command detached on purpose (stdout
    // redirected away) survives.
    match outcome {
        Ok(_) => group.release(),
        Err(_) => group.kill(),
    }
    let (status, out) = outcome?;
    if !status.success() {
        // `ExitStatus`'s Display is platform prose ("exit status: 3",
        // "exit code: 3"); the row says the number and nothing else.
        return Err(match status.code() {
            Some(code) => format!("exited with {code}"),
            None => format!("killed by signal: {status}"),
        });
    }
    let spans = crate::ansi::parse_line(&String::from_utf8_lossy(&out));
    if spans.is_empty() {
        return Err("no output".to_string());
    }
    Ok(spans)
}

/// The child, wired to the payload on stdin and the line on stdout, and the
/// handle that kills everything it starts (its own process group on Unix, a Job
/// Object on Windows). stderr is the command's own business and is dropped.
fn shell(
    command: &str,
    cwd: Option<&Path>,
) -> Result<(tokio::process::Child, hrdr_tools::GroupKill), String> {
    let mut cmd = shell_command(command)?;
    if let Some(cwd) = cwd {
        cmd.current_dir(cwd);
    }
    cmd.stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    hrdr_tools::spawn_group(&mut cmd).map_err(|e| format!("could not start: {e}"))
}

#[cfg(unix)]
fn shell_command(command: &str) -> Result<Command, String> {
    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c").arg(command);
    Ok(cmd)
}

/// Windows runs the command through `cmd /C`. The quoting below is `cmd`'s, and
/// is exercised only by CI's Windows runners. `cmd` is resolved through the
/// absolute `PATH` entries, so a relative entry in the open folder cannot
/// supply it.
#[cfg(windows)]
fn shell_command(command: &str) -> Result<Command, String> {
    let program = hrdr_tools::find_program("cmd.exe", None)
        .ok_or_else(|| "could not start: cmd.exe not found on PATH".to_string())?;
    let mut cmd = Command::new(program);
    cmd.arg("/C").arg(command);
    Ok(cmd)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    fn text(line: Option<&[Span<'static>]>) -> String {
        line.unwrap_or_default()
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    /// The embedded hudr bar is rendered once per (payload, width, facts): an
    /// unchanged frame reuses the cached spans — the render count does not
    /// move, so hudr's renderer did not run again — and a moved key re-renders.
    #[test]
    fn the_hudr_render_is_cached_until_a_key_component_moves() {
        let mut input = hudr::state::HudInput::default();
        input.model = Some(hudr::state::RawModel::Name("test-model".to_string()));
        input.tokens_in = Some(1_200);
        let overrides: toml::Value = toml::from_str("color = \"never\"").expect("a valid table");
        let facts =
            |overrides: Option<toml::Value>, glyphs, depth, sandbox| crate::hudr_status::Facts {
                overrides: overrides.map(Arc::new),
                glyphs,
                depth,
                sandbox,
            };
        let plain = facts(
            None,
            hrdr_app::Glyphs::Unicode,
            hrdr_app::ColorDepth::None,
            hrdr_tools::SandboxMode::Write,
        );
        let mut bar = HudrBar::default();

        bar.line(&input, "{\"a\":1}".to_string(), 80, plain.clone());
        assert_eq!(bar.renders, 1, "the first frame renders");
        bar.line(&input, "{\"a\":1}".to_string(), 80, plain.clone());
        assert_eq!(
            bar.renders, 1,
            "an unchanged frame reuses the cached render instead of re-running hudr"
        );

        bar.line(&input, "{\"a\":2}".to_string(), 80, plain.clone());
        assert_eq!(bar.renders, 2, "a changed payload re-renders");
        bar.line(&input, "{\"a\":2}".to_string(), 40, plain.clone());
        assert_eq!(bar.renders, 3, "a changed width re-renders");
        bar.line(
            &input,
            "{\"a\":2}".to_string(),
            40,
            facts(
                Some(overrides.clone()),
                hrdr_app::Glyphs::Unicode,
                hrdr_app::ColorDepth::None,
                hrdr_tools::SandboxMode::Write,
            ),
        );
        assert_eq!(bar.renders, 4, "a changed override table re-renders");
        bar.line(
            &input,
            "{\"a\":2}".to_string(),
            40,
            facts(
                Some(overrides.clone()),
                hrdr_app::Glyphs::Ascii,
                hrdr_app::ColorDepth::None,
                hrdr_tools::SandboxMode::Write,
            ),
        );
        assert_eq!(bar.renders, 5, "a changed glyph decision re-renders");
        bar.line(
            &input,
            "{\"a\":2}".to_string(),
            40,
            facts(
                Some(overrides.clone()),
                hrdr_app::Glyphs::Ascii,
                hrdr_app::ColorDepth::TrueColor,
                hrdr_tools::SandboxMode::Write,
            ),
        );
        assert_eq!(bar.renders, 6, "a changed colour depth re-renders");
        bar.line(
            &input,
            "{\"a\":2}".to_string(),
            40,
            facts(
                Some(overrides),
                hrdr_app::Glyphs::Ascii,
                hrdr_app::ColorDepth::TrueColor,
                hrdr_tools::SandboxMode::None,
            ),
        );
        assert_eq!(bar.renders, 7, "a sandbox mode change re-renders");

        bar.reset();
        assert!(bar.key.is_none(), "a config reload drops the cached render");
        assert!(bar.notified.is_empty(), "and re-arms the notices");
    }

    /// An event for hudr's config file re-renders the unchanged payload — the
    /// config is loaded again — but says nothing: the notice history stands,
    /// unlike a `/reload` (`reset`), which arms it again.
    #[test]
    fn an_event_drops_the_cache_but_keeps_the_notice_history() {
        let input = hudr::state::HudInput::default();
        let facts = crate::hudr_status::Facts {
            // A table hudr rejects: every render reports it once.
            overrides: Some(Arc::new(
                toml::from_str("theme = { name = \"nord\" }").expect("a TOML value"),
            )),
            glyphs: hrdr_app::Glyphs::Unicode,
            depth: hrdr_app::ColorDepth::None,
            sandbox: hrdr_tools::SandboxMode::Write,
        };
        let mut bar = HudrBar::default();

        bar.line(&input, "{\"a\":1}".to_string(), 80, facts.clone());
        assert_eq!(bar.renders, 1);
        assert!(
            bar.take_notice().is_some(),
            "the rejected table is reported"
        );

        bar.invalidate();
        bar.line(&input, "{\"a\":1}".to_string(), 80, facts);
        assert_eq!(bar.renders, 2, "the event re-renders the unchanged payload");
        assert_eq!(
            bar.take_notice(),
            None,
            "an automatic event does not say the fault again"
        );
    }

    /// No event, no load: frames that changed nothing reuse the cached render,
    /// so hudr's config files — which only a render reads — are not read again
    /// behind their back.
    #[test]
    fn a_frame_without_an_event_does_not_load_the_config_again() {
        let input = hudr::state::HudInput::default();
        let facts = crate::hudr_status::Facts {
            overrides: None,
            glyphs: hrdr_app::Glyphs::Unicode,
            depth: hrdr_app::ColorDepth::None,
            sandbox: hrdr_tools::SandboxMode::Write,
        };
        let mut bar = HudrBar::default();

        bar.line(&input, "{\"a\":1}".to_string(), 80, facts.clone());
        assert_eq!(bar.renders, 1, "the first frame loads the config");
        for _ in 0..3 {
            bar.line(&input, "{\"a\":1}".to_string(), 80, facts.clone());
        }
        assert_eq!(
            bar.renders, 1,
            "an unchanged frame does not load the config again"
        );
    }

    /// Two faulty files give one joined notice, the same problems again are
    /// silent, a notice nobody has taken yet survives a report with nothing
    /// new in it, and `reset` — what `/reload` does — arms it again.
    #[test]
    fn a_notice_is_raised_once_and_a_reload_arms_it_again() {
        let mut bar = HudrBar::default();
        let both = [
            "config.toml: unknown key `old`".to_string(),
            "layout.toml: unknown key `padding`".to_string(),
        ];
        let joined = "hudr status bar: config.toml: unknown key `old`; \
                      layout.toml: unknown key `padding`";

        bar.report(both.to_vec());
        assert_eq!(
            bar.take_notice().as_deref(),
            Some(joined),
            "two faulty files give one joined notice"
        );

        bar.report(both.to_vec());
        assert_eq!(bar.take_notice(), None, "the same again is silent");

        // A report with nothing new in it does not drop a notice not taken yet.
        bar.reset();
        bar.report(both.to_vec());
        bar.report(vec![both[0].clone()]);
        assert_eq!(
            bar.take_notice().as_deref(),
            Some(joined),
            "a notice nobody has taken yet survives"
        );

        bar.reset();
        bar.report(vec![both[0].clone()]);
        assert_eq!(
            bar.take_notice().as_deref(),
            Some("hudr status bar: config.toml: unknown key `old`"),
            "reset arms it again: /reload says the same fault once more"
        );
    }

    /// A failure — a non-zero exit, a timeout, or an empty line — keeps the last
    /// good line and records why; only a new line replaces it. A blank bar on a
    /// broken command would hide the figures that were there a second ago.
    #[test]
    fn a_failed_or_empty_run_keeps_the_last_good_line() {
        let mut line = StatusLine::new(Some("hudr".to_string()), 0);
        line.on_result(0, Ok(vec![Span::raw("first")]));
        assert_eq!(text(line.line()), "first");

        line.on_result(0, Err("timed out after 2s".to_string()));
        assert_eq!(text(line.line()), "first");
        assert_eq!(line.error(), Some("timed out after 2s"));

        line.on_result(0, Ok(Vec::new()));
        assert_eq!(text(line.line()), "first", "an empty line is a failure");
        assert_eq!(line.error(), Some("no output"));

        line.on_result(0, Ok(vec![Span::raw("second")]));
        assert_eq!(text(line.line()), "second");
        assert_eq!(line.error(), None, "a good run clears the error");
    }

    /// A failure is raised as a notice once, not on every frame it stays true —
    /// and a good run re-arms it, so the next failure is news again.
    #[test]
    fn each_distinct_failure_is_noticed_once() {
        let mut line = StatusLine::new(Some("hudr".to_string()), 0);
        assert_eq!(
            line.on_result(0, Err("exited with 3".to_string()))
                .as_deref(),
            Some("status line command failed: exited with 3")
        );
        assert_eq!(
            line.on_result(0, Err("exited with 3".to_string())),
            None,
            "the same failure is old news"
        );
        assert_eq!(
            line.on_result(0, Err("timed out after 2s".to_string()))
                .as_deref(),
            Some("status line command failed: timed out after 2s"),
            "a different failure is worth saying"
        );
        line.on_result(0, Ok(vec![Span::raw("line")]));
        assert!(
            line.on_result(0, Err("exited with 3".to_string()))
                .is_some(),
            "a good run re-arms the notice"
        );
    }

    /// A reload that keeps the command keeps what it painted; only the interval
    /// moves.
    #[test]
    fn reconfiguring_the_same_command_keeps_the_line() {
        let mut line = StatusLine::new(Some("hudr".to_string()), 1);
        line.on_result(0, Ok(vec![Span::raw("line")]));
        line.on_result(0, Err("exited with 3".to_string()));

        line.reconfigure(Some("hudr".to_string()), 5);
        assert_eq!(text(line.line()), "line");
        assert_eq!(line.error(), Some("exited with 3"));
        assert_eq!(line.interval, Duration::from_secs(5));
    }

    /// A reload that changes the command — or drops it — discards what the old
    /// one painted: the line and the error both describe a renderer that is gone.
    #[test]
    fn reconfiguring_a_different_command_drops_the_line_and_the_error() {
        let mut line = StatusLine::new(Some("hudr".to_string()), 1);
        line.on_result(0, Ok(vec![Span::raw("old line")]));
        line.on_result(0, Err("exited with 3".to_string()));
        assert_eq!(line.timeout, Duration::from_secs(2), "the shipped limit");
        line.set_timeout(TEST_TIMEOUT);

        line.reconfigure(Some("other".to_string()), 1);
        assert_eq!(line.timeout, TEST_TIMEOUT, "a reload keeps the limit");
        assert!(line.line().is_none(), "the old renderer's line is gone");
        assert_eq!(line.error(), None, "and so is its failure");
        assert!(
            !line.shows_error(),
            "there is nothing to report until the new command runs"
        );
        assert_eq!(line.interval, Duration::from_secs(1));

        line.on_result(line.generation, Ok(vec![Span::raw("new line")]));
        assert_eq!(text(line.line()), "new line", "the new command paints");
        line.reconfigure(None, 0);
        assert!(line.line().is_none(), "no command, nothing painted");
        assert!(!line.active());
        assert_eq!(line.interval, Duration::from_secs(0));
    }

    /// A run the command was reloaded out from under is stale when it lands: its
    /// line is not painted, and it does not clear the flight flag of the run the
    /// new command started.
    #[tokio::test]
    async fn a_result_from_before_a_reload_is_dropped() {
        let (tx, _rx) = mpsc::channel(4);
        let mut line = StatusLine::new(Some("first".to_string()), 0);
        line.refresh("one".to_string(), false, &tx);
        let stale = line.generation;

        line.reconfigure(Some("second".to_string()), 0);
        line.refresh("one".to_string(), false, &tx);
        assert!(line.in_flight);

        assert_eq!(line.on_result(stale, Ok(vec![Span::raw("old")])), None);
        assert_eq!(text(line.line()), "", "the old command's line is dropped");
        assert_eq!(line.error(), None, "and its failure is not recorded");
        assert!(
            line.in_flight,
            "the new command's run is still the one in flight"
        );

        assert_eq!(
            line.on_result(line.generation, Ok(vec![Span::raw("new")])),
            None
        );
        assert_eq!(text(line.line()), "new");
        assert!(!line.in_flight);
    }

    /// The reload bumps the generation itself, so a result that lands before the
    /// new command has even run is still recognised as the old one — carrying the
    /// number over would let it paint the line the reload was meant to drop.
    #[tokio::test]
    async fn a_reload_supersedes_a_run_before_the_new_one_starts() {
        let (tx, _rx) = mpsc::channel(4);
        let mut line = StatusLine::new(Some("first".to_string()), 0);
        line.refresh("one".to_string(), false, &tx);
        let stale = line.generation;

        line.reconfigure(Some("second".to_string()), 0);
        assert_eq!(line.on_result(stale, Ok(vec![Span::raw("old")])), None);
        assert!(
            line.line().is_none(),
            "the old command's line is not painted"
        );
        assert_eq!(line.error(), None);
        assert!(line.active(), "the new command is configured");
    }

    /// Hiding the bar invalidates the remembered payload, so the first visible
    /// frame runs the command again instead of trusting a payload nobody saw.
    #[tokio::test]
    async fn invalidating_a_hidden_bars_payload_reruns_the_command() {
        let (tx, _rx) = mpsc::channel(4);
        let mut line = StatusLine::new(Some("true".to_string()), 0);
        line.refresh("one".to_string(), false, &tx);
        line.on_result(line.generation, Ok(vec![Span::raw("line")]));
        line.refresh("one".to_string(), false, &tx);
        assert!(!line.in_flight, "unchanged: nothing to do");

        line.invalidate();
        line.refresh("one".to_string(), false, &tx);
        assert!(line.in_flight, "the same payload runs again after a hide");
    }

    /// One run at a time, and an unchanged payload does not re-run the command:
    /// a frame that changed nothing must not spawn a process every 120ms.
    #[tokio::test]
    async fn an_unchanged_payload_does_not_rerun_and_only_one_run_is_in_flight() {
        let (tx, _rx) = mpsc::channel(4);
        let mut line = StatusLine::new(Some("true".to_string()), 0);

        line.refresh("one".to_string(), false, &tx);
        assert!(line.in_flight, "the first payload starts a run");
        line.refresh("two".to_string(), false, &tx);
        assert_eq!(
            line.last_payload.as_deref(),
            Some("one"),
            "no second run while one is in flight"
        );

        line.on_result(line.generation, Ok(vec![Span::raw("line")]));
        line.refresh("one".to_string(), false, &tx);
        assert!(
            !line.in_flight,
            "the same payload on the next frame spawns nothing"
        );
        line.refresh("two".to_string(), false, &tx);
        assert!(line.in_flight, "a changed payload runs the command again");
    }

    /// `statusline_interval_secs = 0` means events only: with a turn in flight
    /// but nothing changed, no run is made.
    #[tokio::test]
    async fn a_zero_interval_never_reruns_on_a_tick() {
        let (tx, _rx) = mpsc::channel(4);
        let mut line = StatusLine::new(Some("true".to_string()), 0);
        line.refresh("one".to_string(), true, &tx);
        line.on_result(line.generation, Ok(vec![Span::raw("line")]));
        line.refresh("one".to_string(), true, &tx);
        assert!(!line.in_flight, "the ticker is off at zero");
    }

    /// A panic inside the run must not take the result with it: the message is
    /// what clears `in_flight`, so a lost one would leave the command never
    /// running again.
    #[tokio::test]
    async fn a_panicking_run_comes_back_as_a_failure() {
        async fn boom() -> Result<Vec<Span<'static>>, String> {
            panic!("boom");
        }
        let result = caught(boom()).await;
        assert_eq!(result.unwrap_err(), "the runner panicked");
    }

    /// No command, no runs: the built-in bar is untouched.
    #[tokio::test]
    async fn no_command_spawns_nothing() {
        let (tx, _rx) = mpsc::channel(4);
        let mut line = StatusLine::new(None, 1);
        line.refresh("anything".to_string(), true, &tx);
        assert!(!line.in_flight);
        assert!(line.line().is_none());
    }

    /// In jail with no home directory there is nowhere safe to start the
    /// command, so it does not run at all.
    #[tokio::test]
    async fn a_jailed_status_line_with_no_home_does_not_run() {
        let (tx, mut rx) = mpsc::channel(4);
        let mut line = StatusLine::new(Some("true".to_string()), 0);
        line.refresh_in(
            "anything".to_string(),
            false,
            StatusLineDir::Home(None),
            &tx,
        );
        assert!(!line.in_flight, "no home directory means no run");
        assert!(line.line().is_none());
        assert!(rx.try_recv().is_err(), "and no result was posted");
    }
}

/// The command exchange itself, through the real shell.
#[cfg(all(test, unix))]
mod unix_tests {
    use super::*;

    /// The exchanges below pass no explicit directory, inheriting the test
    /// process's working directory.
    async fn run(command: &str, payload: &str) -> Result<Vec<Span<'static>>, String> {
        run_in(command, payload, None, TEST_TIMEOUT).await
    }

    #[tokio::test]
    async fn the_stdout_line_is_parsed_into_spans() {
        let spans = run("printf '\\033[32mok\\033[0m'", "{}")
            .await
            .expect("a zero exit with output");
        let text: String = spans.iter().map(|span| span.content.as_ref()).collect();
        assert_eq!(text, "ok");
        assert_eq!(spans[0].style.fg, Some(ratatui::style::Color::Indexed(2)));
    }

    #[tokio::test]
    async fn the_payload_reaches_the_command_on_stdin() {
        // `cat` echoes the document back, so the parsed line is what was written.
        let spans = run("cat", "{\"product\":\"hrdr\"}")
            .await
            .expect("cat succeeds");
        let text: String = spans.iter().map(|span| span.content.as_ref()).collect();
        assert_eq!(text, "{\"product\":\"hrdr\"}");
    }

    #[tokio::test]
    async fn a_non_zero_exit_is_an_error() {
        let error = run("exit 3", "{}").await.expect_err("a failed command");
        assert!(error.contains("exited with"), "{error}");
    }

    #[tokio::test]
    async fn an_empty_line_is_an_error() {
        let error = run("true", "{}").await.expect_err("no output");
        assert_eq!(error, "no output");
    }

    /// A command that does not finish is killed at the shipped limit instead of
    /// holding the line hostage forever.
    #[tokio::test]
    async fn a_slow_command_times_out() {
        let (tx, mut rx) = mpsc::channel(4);
        let mut line = StatusLine::new(Some("sleep 30; printf late".to_string()), 0);
        line.refresh("{}".to_string(), false, &tx);
        // The run has a sender of its own: without this one, a run that posts
        // nothing ends the wait.
        drop(tx);
        let Some(TurnMsg::StatusLine(_, result)) = rx.recv().await else {
            panic!("the run posts its result");
        };
        let error = result.expect_err("a command past the timeout");
        assert_eq!(error, "timed out after 2s");
    }

    /// The timeout kills everything the command started, not just the shell: a
    /// child it backgrounded (`hudr &`, a wrapper that forks) is gone too.
    #[tokio::test]
    async fn the_timeout_kills_what_the_command_backgrounded() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pid_file = dir.path().join("pid");
        let command = format!("sleep 30 & echo $! > '{}'; wait", pid_file.display());
        let read_pid = || {
            let text = std::fs::read_to_string(&pid_file).ok()?;
            text.strip_suffix('\n')?.parse::<u32>().ok()
        };
        // The time is up once the child is known to exist, however long the
        // shell took to start it.
        let expired = async {
            let started = Instant::now();
            while read_pid().is_none() && started.elapsed() < TEST_TIMEOUT {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            "the time is up".to_string()
        };
        let error = run_until(&command, "{}", None, expired)
            .await
            .expect_err("a command past the timeout");
        assert_eq!(error, "the time is up");
        let pid = read_pid().expect("the command wrote its child's pid");
        // The kill is synchronous, but the orphan still has to be reaped, and
        // `kill -0` succeeds on a zombie: wait for it, bounded.
        let deadline = Instant::now() + Duration::from_secs(5);
        while hrdr_tools::process_alive(pid) {
            assert!(
                Instant::now() < deadline,
                "the backgrounded child {pid} outlived the timeout"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    /// A run that finishes leaves alone a child the command detached on
    /// purpose (its stdout sent elsewhere): only a run cut short kills the tree.
    #[tokio::test]
    async fn a_finished_run_leaves_a_detached_child_running() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pid_file = dir.path().join("pid");
        let command = format!(
            "sleep 30 >/dev/null 2>&1 & echo $! > '{}'; printf ok",
            pid_file.display()
        );
        let spans = run(&command, "{}").await.expect("the command finished");
        let text: String = spans.iter().map(|span| span.content.as_ref()).collect();
        assert_eq!(text, "ok");
        let pid: u32 = std::fs::read_to_string(&pid_file)
            .expect("the command wrote its child's pid")
            .trim()
            .parse()
            .expect("a pid");
        // Give a stray group-kill the time it would need to land.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let alive = hrdr_tools::process_alive(pid);
        let _ = std::process::Command::new("kill")
            .arg(pid.to_string())
            .status();
        assert!(alive, "the detached child {pid} was killed with the run");
    }

    /// A command that floods stdout is cut off at the cap and reported as that,
    /// rather than blocking on a full pipe until the timeout has passed.
    #[tokio::test]
    async fn flooded_output_is_reported_rather_than_read_until_the_timeout() {
        // Far past the cap, and then still running: the run has to end on its own.
        // The flood is finite, so that a broken cap costs a megabyte and not all
        // memory.
        let command = "yes | head -c 1000000; sleep 30";
        let error = run_in(command, "{}", None, Duration::from_secs(10))
            .await
            .expect_err("a command that floods its output");
        assert_eq!(error, "output too large");
    }
}
