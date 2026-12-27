use super::*;

/// Ring-buffer cap on a background command's live `log` in the registry so a
/// noisy detached command cannot grow memory without bound while still showing
/// live progress.
const COMMAND_LOG_MAX_BYTES: usize = 64 * 1024;

/// Cap on the delivered result for a background command — matches
/// `BACKGROUND_REPORT_MAX_BYTES`. Applied to `bg_ctx.max_output` before
/// `run_streamed_command` runs so truncation happens once and the
/// `overflow_preview` spool pointer is never cut out of the middle.
pub(super) const COMMAND_REPORT_MAX_BYTES: usize = 24_000;

/// Append live output to a background command's `log`, ring-buffered to
/// [`COMMAND_LOG_MAX_BYTES`] so a noisy command cannot grow memory without
/// bound.
fn append_background_log(
    tasks: &std::sync::Mutex<Vec<crate::BackgroundTask>>,
    id: u64,
    chunk: &str,
) {
    let mut v = tasks
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(entry) = v.iter_mut().find(|t| t.id == id) else {
        return;
    };
    if chunk.len() > COMMAND_LOG_MAX_BYTES {
        let mut start = chunk.len() - COMMAND_LOG_MAX_BYTES;
        while !chunk.is_char_boundary(start) {
            start += 1;
        }
        entry.log = chunk[start..].to_string();
        return;
    }
    if entry.log.len().saturating_add(chunk.len()) > COMMAND_LOG_MAX_BYTES {
        let keep = COMMAND_LOG_MAX_BYTES.saturating_sub(chunk.len());
        let mut start = entry.log.len().saturating_sub(keep);
        while start < entry.log.len() && !entry.log.is_char_boundary(start) {
            start += 1;
        }
        entry.log = entry.log[start..].to_string();
    }
    entry.log.push_str(chunk);
}

/// The shortest time between two starts of a repeating watch.
///
/// Every run that exits 0 wakes the model, and a wake costs a request that
/// carries the whole context, so a command that exits 0 at once must not run as
/// fast as it can. Ten seconds caps that at six wakes a minute, about as fast as
/// a model takes its turns, and is a delay a mailbox can bear: a run that
/// waited longer than this for its event starts again at once.
pub(super) const WATCH_REPEAT_MIN_INTERVAL: Duration = Duration::from_secs(10);

/// How many saved outputs of its runs a repeating watch keeps.
///
/// Each run over the display cap saves its whole output, in a directory that is
/// often memory, and a watch can run for days. Five leaves the model time to read
/// a file after it was told of it, since each run waits until the report of the
/// one before was delivered.
pub(super) const WATCH_KEPT_OUTPUTS: usize = 5;

/// How a watch is run again after each run that exits 0.
pub struct RepeatingWatch {
    /// Builds the command of the next run, configured like the first: a
    /// [`tokio::process::Command`] cannot be handed on once it was spawned.
    pub next_command: Box<dyn Fn() -> tokio::process::Command + Send + Sync>,
    /// The shortest time between two starts.
    pub min_interval: Duration,
}

/// A command to run detached: everything [`start_background_command`] needs
/// besides the [`ToolContext`] whose registry it lands in.
pub struct BackgroundCommand {
    /// The configured process — sandboxed by `shell`, unconfined for a
    /// user-typed `!command`.
    pub cmd: tokio::process::Command,
    /// The command string as written, for the label and the wake report.
    pub command: String,
    pub timeout: Duration,
    /// The deadline the caller asked for, when the tool timeout floor raised it
    /// (see `crate::floored_timeout_secs`); reported in the result.
    pub raised_from: Option<u64>,
    pub keep_ansi: bool,
    /// Panel classification (`normal`, `watch` or `verify`).
    pub command_type: crate::ShellCommandType,
    /// Set for a watch that keeps listening; `None` runs the command once.
    pub repeat: Option<RepeatingWatch>,
    /// The tool call that started it, so the panel can jump to that call.
    pub tool_id: Option<String>,
    /// Set by `start_user_command`: the user typed this `!command`, so the row
    /// carries it as `BackgroundTask::user_command`.
    pub user_started: bool,
}

/// What [`start_background_command`] hands back.
pub struct StartedBackgroundCommand {
    /// Registry id: the panel row, `/background <id>`, the wake notice.
    pub id: u64,
    /// The one-line command preview carried in the entry's label.
    pub preview: String,
}

/// The one-line preview of `command` a background command's label and its
/// start acknowledgement both carry.
pub(super) fn command_preview(command: &str) -> String {
    crate::truncate(command.trim(), 60).replace(['\n', '\r'], " ")
}

/// The label a background command entry carries: `<command type>: <preview>`.
/// Shared by [`start_background_command`] and [`Tool::background_label`], so a
/// call moved to the background is labelled exactly like one started detached.
pub(super) fn command_label(command_type: crate::ShellCommandType, preview: &str) -> String {
    format!("{}: {preview}", command_type.label_prefix())
}

/// Start `spec` detached: register its [`crate::BackgroundKind::Command`] entry,
/// pump the run's live output into that entry's ring-buffered log, and spawn the
/// supervisor that records its result on completion. Returns as soon as the
/// entry exists — neither caller waits for the command.
///
/// Push before spawning: `agent_cancel {id}` and the panel have to see the entry
/// as soon as this returns.
pub fn start_background_command(
    ctx: &ToolContext,
    spec: BackgroundCommand,
) -> StartedBackgroundCommand {
    let BackgroundCommand {
        cmd,
        command,
        timeout,
        raised_from,
        keep_ansi,
        command_type,
        repeat,
        tool_id,
        user_started,
    } = spec;
    let id = ctx.ids.next();
    let cancel = std::sync::Arc::new(tokio::sync::Notify::new());
    let preview = command_preview(&command);
    let label = command_label(command_type, &preview);
    {
        let mut v = ctx
            .background_tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // A closed list gets no row, and the supervisor starts no command
        // without one.
        if !ctx.background_gate.is_closed() {
            v.push(crate::BackgroundTask {
                id,
                kind: crate::BackgroundKind::Command,
                command_type,
                repeating_command: repeat.is_some().then(|| command.clone()),
                on_removed: None,
                tool_id,
                label,
                log: String::new(),
                done: false,
                result: None,
                delivered: false,
                cancelled: false,
                finished_at: None,
                cancel_notify: Some(std::sync::Arc::clone(&cancel)),
                started_at: Some(std::time::Instant::now()),
                user_command: user_started.then(|| command.clone()),
                passed: false,
            });
        }
    }
    // Detached context: replace the caller's stream sink with a private bounded
    // channel that feeds `BackgroundTask.log`, so the caller's stream closes
    // immediately when this returns.
    let (log_tx, mut log_rx) = tokio::sync::mpsc::channel::<String>(128);
    let mut bg_ctx = ctx.clone();
    // The detached run reports its own failure; it must not write into the
    // per-call slot the foreground ack is read from.
    bg_ctx.shell_failure = Default::default();
    bg_ctx.stream = Some(log_tx);
    let log_tasks = std::sync::Arc::clone(&bg_ctx.background_tasks);
    tokio::spawn(async move {
        while let Some(chunk) = log_rx.recv().await {
            append_background_log(&log_tasks, id, &chunk);
        }
    });
    let job = BackgroundCommandJob {
        id,
        cmd,
        command,
        timeout,
        raised_from,
        keep_ansi,
        command_type,
        repeat,
        cancel,
        bg_ctx,
    };
    tokio::spawn(async move {
        run_background_command(job).await;
    });
    StartedBackgroundCommand { id, preview }
}

struct BackgroundCommandJob {
    id: u64,
    cmd: tokio::process::Command,
    command: String,
    timeout: Duration,
    raised_from: Option<u64>,
    keep_ansi: bool,
    command_type: crate::ShellCommandType,
    repeat: Option<RepeatingWatch>,
    cancel: std::sync::Arc<tokio::sync::Notify>,
    bg_ctx: ToolContext,
}

/// Drive a detached `shell` command (`background: true`) until it finishes or
/// is cancelled via `cancel`. A repeating watch is run again after every run
/// that exits 0, and finishes with the first one that does not.
async fn run_background_command(job: BackgroundCommandJob) {
    let BackgroundCommandJob {
        id,
        mut cmd,
        command,
        timeout,
        mut raised_from,
        keep_ansi,
        command_type,
        repeat,
        cancel,
        mut bg_ctx,
    } = job;
    // Register for cancellation BEFORE checking `cancelled` in the registry so
    // an `agent_cancel` that landed right after `v.push(...)` cannot be missed.
    // The one registration covers every run and every wait between two.
    let notified = cancel.notified();
    tokio::pin!(notified);
    notified.as_mut().enable();
    {
        let v = bg_ctx
            .background_tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let active = v.iter().any(|t| t.id == id && !t.cancelled);
        if !active {
            return;
        }
    }

    // Cap the display budget before `run_streamed_command` runs so truncation
    // happens once: a second `truncate_middle` pass afterwards would cut out
    // the middle of the already-bounded body — exactly where `overflow_preview`
    // puts the spool pointer.
    bg_ctx.max_output = bg_ctx.max_output.min(COMMAND_REPORT_MAX_BYTES);

    let place = if repeat.is_some() {
        RunPlace::RepeatingWatch
    } else {
        RunPlace::Background
    };
    let mut run_number: u64 = 1;
    let mut saved_outputs = std::collections::VecDeque::new();
    loop {
        let started = tokio::time::Instant::now();
        // The note about a raised deadline is told once, not on every wake.
        let raised_from = raised_from.take();
        let run = run_reported(
            cmd,
            &command,
            timeout,
            raised_from,
            keep_ansi,
            place,
            &bg_ctx,
        );
        let report = tokio::select! {
            biased;
            // Dropping the run kills the process tree via `ProcessGroup`'s
            // `Drop` + `kill_on_drop`.
            _ = &mut notified => return,
            report = run => report,
        };
        let Some(repeat) = repeat.as_ref().filter(|_| report.passed) else {
            settle(&bg_ctx, id, command_type, repeat.is_some(), report);
            return;
        };
        let mut text = report.text;
        if report.saved_output.is_some() {
            text.push_str(&format!(
                "\n[the saved output of this run is deleted once the watch has saved \
                 {WATCH_KEPT_OUTPUTS} newer ones: read it soon if you need it.]"
            ));
        }
        saved_outputs.extend(report.saved_output);
        while saved_outputs.len() > WATCH_KEPT_OUTPUTS {
            if let Some(oldest) = saved_outputs.pop_front() {
                // Best effort: a file somebody holds open is not worth ending
                // the watch for.
                let _ = std::fs::remove_file(oldest);
            }
        }
        let Some(removed) = deliver_watch_run(&bg_ctx, id, run_number, &command, text) else {
            return;
        };
        run_number += 1;
        // One unread report at a time: while the model is busy, events wait at
        // their source instead of piling up here as reports.
        let next_start = async {
            // Nothing is sent: the sender goes with the row.
            let _ = removed.await;
            tokio::time::sleep_until(started + repeat.min_interval).await;
        };
        tokio::select! {
            biased;
            _ = &mut notified => return,
            () = next_start => {}
        }
        cmd = (repeat.next_command)();
    }
}

/// One run of a background command, as the wake report tells it.
struct RunReport {
    text: String,
    /// The run exited 0.
    passed: bool,
    /// The file that holds the whole output, when the report is cut.
    saved_output: Option<std::path::PathBuf>,
}

/// Run `cmd` to its end and write its report: the wrapped output, the sandbox
/// note, the exit status and the note about a raised deadline.
async fn run_reported(
    cmd: tokio::process::Command,
    command: &str,
    timeout: Duration,
    raised_from: Option<u64>,
    keep_ansi: bool,
    place: RunPlace,
    bg_ctx: &ToolContext,
) -> RunReport {
    bg_ctx.clear_shell_failure();
    let run = run_streamed_command(cmd, command, timeout, keep_ansi, place, bg_ctx).await;
    let passed = run.as_ref().is_ok_and(|run| run.passed);
    let mut saved_output = None;
    let mut text = match run {
        Ok(run) => {
            saved_output = run.saved_output;
            let mut text = if bg_ctx.sandbox.wrap_tool_results {
                crate::wrap_untrusted(&format!("$ {command}"), &run.output)
            } else {
                run.output
            };
            if let Some(note) =
                crate::sandbox::sandbox_denial_note(&bg_ctx.sandbox, &text, bg_ctx.unix_style_paths)
            {
                text.push_str(&note);
                bg_ctx.record_shell_failure();
            }
            // Non-zero exits already carry `[exit status: N]` from
            // `run_streamed_command`; include `[exit status: 0]` for clean exits
            // so the wake report always states the exit status explicitly.
            if run.passed {
                if !text.is_empty() && !text.ends_with('\n') {
                    text.push('\n');
                }
                text.push_str("[exit status: 0]");
            }
            text
        }
        Err(e) => format!("{e:#}"),
    };
    if let Some(asked) = raised_from {
        let note = crate::timeout_floor_note(asked, timeout.as_secs());
        text.push('\n');
        text.push_str(&note);
    }
    RunReport {
        text,
        passed,
        saved_output,
    }
}

/// Record the command's last report on its row. A watch's says that the watch
/// has ended: a session that believes it is still listening goes idle and hears
/// nothing.
fn settle(
    bg_ctx: &ToolContext,
    id: u64,
    command_type: crate::ShellCommandType,
    repeating: bool,
    run: RunReport,
) {
    let mut report = run.text;
    if repeating {
        report.push_str(&format!(
            "\n[watch #{id} has ended and is no longer listening: a repeating watch stops at the \
             first run that does not exit 0. Start it again if you still need it.]"
        ));
    } else if command_type == crate::ShellCommandType::Watch {
        let hint = if bg_ctx.after_turn_end == crate::AfterTurnEnd::Woken {
            " For an event that repeats, `repeat: true` keeps one listening."
        } else {
            ""
        };
        report.push_str(&format!(
            "\n[watch #{id} has ended and is no longer listening.{hint}]"
        ));
    }
    let mut v = bg_ctx
        .background_tasks
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(entry) = v.iter_mut().find(|t| t.id == id)
        && !entry.cancelled
    {
        if bg_ctx.shell_failure() {
            bg_ctx.record_background_shell_failure(id);
        }
        entry.done = true;
        entry.passed = run.passed;
        entry.result = Some(report);
        entry.finished_at = Some(std::time::SystemTime::now());
    }
}

/// Deliver one successful run of repeating watch `watch` as a finished row of
/// its own, which wakes the model while the watch's row stays running.
///
/// Returns what resolves once that row is gone, or `None` when the watch was
/// cancelled or cleared: nothing is pushed and the caller stops. The check and
/// the push share one lock with [`crate::cancel_background_task`], so a cancel
/// either comes first and is seen here, or comes after and discards this report.
pub(super) fn deliver_watch_run(
    bg_ctx: &ToolContext,
    watch: u64,
    run_number: u64,
    command: &str,
    mut report: String,
) -> Option<tokio::sync::oneshot::Receiver<()>> {
    report.push_str(&format!(
        "\n[watch #{watch} is still listening and wakes you again on its own: do not start it \
         again. `agent_cancel {watch}` ends it.]"
    ));
    let mut v = bg_ctx
        .background_tasks
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !v.iter().any(|t| t.id == watch && !t.cancelled) {
        return None;
    }
    let (on_removed, removed) = tokio::sync::oneshot::channel();
    let id = bg_ctx.ids.next();
    if bg_ctx.shell_failure() {
        bg_ctx.record_background_shell_failure(id);
    }
    v.push(crate::BackgroundTask {
        id,
        kind: crate::BackgroundKind::WatchRun { watch },
        label: format!(
            "watch #{watch} run {run_number}: {}",
            command_preview(command)
        ),
        done: true,
        result: Some(report),
        finished_at: Some(std::time::SystemTime::now()),
        on_removed: Some(std::sync::Arc::new(on_removed)),
        ..Default::default()
    });
    Some(removed)
}

/// Start a user-typed shell command detached, with no sandbox and no guardrails
/// — the user's own shell, not the model's. It registers the same
/// [`crate::BackgroundKind::Command`] entry a `shell` call with
/// `background: true` does, so it returns immediately and streams into the
/// background panel. Delivering its result is the caller's job
/// ([`crate::BackgroundTask::user_command`]).
///
/// "No guardrails" means the configured command rules in [`ToolContext`], which
/// the caller empties. It does **not** mean unfiltered: the secret-file line
/// filter and the diff redactor live in `run_streamed_command` itself and
/// apply here too, so a `!command` will not show the user a line naming `.env`
/// and `!git diff` comes back redacted. That is deliberate — this output is put
/// into the model's history as well as on the user's screen — but it is not
/// what "no guardrails" says on its own.
pub fn start_user_command(
    shell: Shell,
    command: &str,
    timeout: Duration,
    keep_ansi: bool,
    ctx: &ToolContext,
) -> StartedBackgroundCommand {
    start_background_command(
        ctx,
        BackgroundCommand {
            cmd: shell.command(command),
            command: command.to_string(),
            timeout,
            raised_from: None,
            keep_ansi,
            command_type: crate::ShellCommandType::Normal,
            repeat: None,
            tool_id: None,
            user_started: true,
        },
    )
}
