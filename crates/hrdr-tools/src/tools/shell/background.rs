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
    /// The tool call that started it, so the panel can jump to that call.
    pub tool_id: Option<String>,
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
        tool_id,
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
        v.push(crate::BackgroundTask {
            id,
            kind: crate::BackgroundKind::Command,
            command_type,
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
        });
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
    cancel: std::sync::Arc<tokio::sync::Notify>,
    bg_ctx: ToolContext,
}

/// Drive a detached `shell` command (`background: true`) until it finishes or
/// is cancelled via `cancel`.
async fn run_background_command(job: BackgroundCommandJob) {
    let BackgroundCommandJob {
        id,
        cmd,
        command,
        timeout,
        raised_from,
        keep_ansi,
        cancel,
        mut bg_ctx,
    } = job;
    // Register for cancellation BEFORE checking `cancelled` in the registry so
    // an `agent_cancel` that landed right after `v.push(...)` cannot be missed.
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

    let outcome = tokio::select! {
        biased;
        _ = &mut notified => None,
        run = run_streamed_command(cmd, &command, timeout, keep_ansi, &bg_ctx) => Some(run),
    };
    let Some(run) = outcome else {
        // Cancelled: dropping `run_streamed_command` already killed the process
        // tree via `ProcessGroup`'s `Drop` + `kill_on_drop`.
        return;
    };

    let mut result = match run {
        Ok(run) => {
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
        result.push('\n');
        result.push_str(&note);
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
        entry.result = Some(result);
        entry.finished_at = Some(std::time::SystemTime::now());
    }
}

/// Start a user-typed shell command detached, with no sandbox and no guardrails
/// — the user's own shell, not the model's. It registers the same
/// [`crate::BackgroundKind::Command`] entry a `shell` call with
/// `background: true` does, so it returns immediately, streams into the
/// background panel, and its output reaches the conversation as a normal
/// background delivery when it finishes.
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
            tool_id: None,
        },
    )
}
