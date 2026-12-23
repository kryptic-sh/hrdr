//! The user's `!command`: running it detached, cancelling it, and what the
//! cancel says.

use super::*;

/// How long a `!command` may run: a day, which is to say "until the user stops
/// it".
///
/// The model's tools take `DEFAULT_TOOL_TIMEOUT_SECS` because a stuck tool call
/// hangs a turn. This is the user's own shell — the one thing in the app that
/// answers to nobody — so the only bound here is the one that stops a forgotten
/// process outliving the session.
const USER_SHELL_TIMEOUT_SECS: u64 = 60 * 60 * 24;

impl App {
    /// Run a user-typed `!command` as a detached background command — the same
    /// run a `shell` call with `background: true` gets. The composer comes back
    /// at once, the command streams into a background panel row and the status
    /// count, and its output reaches the model as a normal background delivery
    /// ([`Self::maybe_deliver_background`] → `drain_background`) when it
    /// finishes. It is not a tool call and leaves no transcript block.
    ///
    /// User-initiated, so hrdr's shell guardrails and sandbox don't apply — this
    /// is the user's own shell. Rejected while a turn is running, and while
    /// another `!command` is still running.
    /// `!command` — run it detached, or report why it was refused.
    pub(crate) fn user_shell_command(&mut self, command: String) -> Result<(), String> {
        if self.running() {
            return Err(
                "a turn is running — wait for it (or interrupt with Esc Esc) before running \
                 !commands"
                    .to_string(),
            );
        }
        // A finished command keeps its registry entry for `/background`, so the
        // slot being taken says nothing about whether it is still running.
        if !self.user_command_running() {
            self.user_shell = None;
        }
        // Refuse a second `!command` before anything is registered: a refused
        // command must leave no panel row and no delivery owed.
        if self.user_shell.is_some() {
            return Err(
                "a !command is already running — wait for it (or cancel with Esc Esc)".to_string(),
            );
        }
        let Some(shell) = hrdr_tools::Shell::detect() else {
            return Err(
                "no shell found — !commands need bash or a POSIX shell on PATH (on Windows, \
                 use WSL or Git Bash)"
                    .to_string(),
            );
        };
        let cwd = self.tools_cwd();
        let mut ctx = hrdr_tools::ToolContext::new(&cwd);
        ctx.max_output = 50_000;
        // Raised in step with `max_output`. The default is 50 lines, which is a
        // sensible read for the *model* and absurd for a person who just typed
        // `!git log`: the result would settle to 50 lines and a spool pointer.
        ctx.max_output_lines = 5_000;
        ctx.guardrails = Arc::new(Vec::new()); // user's own shell — no guardrails
        // The registry the panel, `/background` and the agent's
        // `drain_background` all read is the session agent's — not the private
        // one a fresh context starts with.
        ctx.background_tasks = Arc::clone(&self.background_tasks);
        // Its id comes from the session's counter, like every other entry in
        // that registry — a fresh context's own counter would hand out ids the
        // agent's entries already use.
        ctx.ids = self.registry.ids();
        // The user's own shell is not on a leash. The model's tools time out
        // because a stuck tool call hangs a turn; `!command` is the user sitting
        // at their own prompt, and `!tail -f` or `!npm run dev` must not be
        // killed at five minutes. Esc Esc is how this one ends.
        let timeout = std::time::Duration::from_secs(USER_SHELL_TIMEOUT_SECS);
        let started = hrdr_tools::start_user_command(shell, &command, timeout, true, &ctx);
        self.system(format!(
            "started background command #{} — running `{}`; it streams in the background panel, \
             and its output reaches the model when it finishes. Esc Esc cancels it.",
            started.id,
            crate::ui::expand_tabs(&started.preview)
        ));
        self.user_shell = Some(UserShell {
            bg_id: started.id,
            command,
        });
        Ok(())
    }

    /// Cancel the running `!command`: mark its background entry cancelled — so
    /// its result is never delivered, and its supervisor kills the process tree
    /// — and leave a history note saying the command didn't finish.
    pub(crate) fn cancel_user_shell(&mut self) -> UserShellCancelOutcome {
        let Some(shell) = &self.user_shell else {
            return UserShellCancelOutcome::Noop;
        };
        let cancellable = self.background_tasks.lock().is_ok_and(|tasks| {
            tasks.iter().any(|task| {
                task.id == shell.bg_id && !task.cancelled && !(task.done && task.delivered)
            })
        });
        if !cancellable {
            self.user_shell = None;
            return UserShellCancelOutcome::Noop;
        }
        let Some(shell) = self.user_shell.take() else {
            return UserShellCancelOutcome::Noop;
        };
        // What the cancel did, as the user and the model should hear it. A
        // command can end between the running check above and the cancel, and
        // the cancel then reports that from the row as it found it — so this
        // never claims a stop for work that had already finished on its own.
        let outcome = hrdr_tools::cancel_background_task(
            &self.background_tasks,
            shell.bg_id,
            std::time::SystemTime::now(),
        );
        let result = match &outcome {
            Some(hrdr_tools::CancelOutcome::AlreadyFinished(_)) => UserShellCancelOutcome::Noop,
            Some(hrdr_tools::CancelOutcome::Cancelled(row)) if row.finished_on_its_own => {
                UserShellCancelOutcome::FinishedDiscarded
            }
            _ => UserShellCancelOutcome::Stopped,
        };
        let (message, note) = cancel_reply(outcome, shell.bg_id, &shell.command);
        self.system(message);
        let Some(note) = note else {
            // The output had already reached the model, so nothing was stopped
            // and no "I cancelled it" note belongs in history.
            return result;
        };
        match self.agent.try_lock() {
            Ok(mut a) => a.push_user_note(note),
            Err(_) => {
                // A turn started while the command ran and holds the agent. The
                // note waits for the lock, landing after that turn's messages —
                // and its Done autosave persists it.
                let agent = self.agent.clone();
                tokio::spawn(async move {
                    agent.lock().await.push_user_note(note);
                });
                return result;
            }
        }
        self.autosave();
        result
    }

    /// Whether the tracked `!command` is still running.
    ///
    /// Asked of the shared background registry, not kept here: a finished
    /// command keeps its entry for `/background`, so the slot being taken says
    /// nothing about whether the command still is.
    pub(super) fn user_command_running(&self) -> bool {
        let Some(shell) = &self.user_shell else {
            return false;
        };
        self.background_tasks
            .lock()
            .map(|tasks| {
                tasks
                    .iter()
                    .any(|t| t.id == shell.bg_id && !t.done && !t.cancelled)
            })
            .unwrap_or(false)
    }
}

/// What a cancel of `!command` #`bg_id` actually did, worded for both audiences
/// that hear it: the message on screen, and the note pushed into history —
/// `None` when the output had already reached the model and nothing was
/// stopped, so no "I cancelled it" note belongs there.
pub(super) fn cancel_reply(
    outcome: Option<hrdr_tools::CancelOutcome>,
    bg_id: u64,
    command: &str,
) -> (String, Option<String>) {
    match outcome {
        // The row finished — and handed its output to the model — before the
        // cancel reached it: nothing was stopped, so the delivery stands.
        Some(hrdr_tools::CancelOutcome::AlreadyFinished(_)) => (
            format!(
                "background command #{bg_id} had already finished — its output was already \
                 delivered"
            ),
            None,
        ),
        // It had finished, but nothing had read the result yet: the cancel takes
        // that result away. Saying it was cancelled before it finished would
        // claim a subprocess was stopped that had already exited.
        Some(hrdr_tools::CancelOutcome::Cancelled(row)) if row.finished_on_its_own => (
            format!(
                "background command #{bg_id} had already finished — its output was discarded, \
                 not delivered"
            ),
            Some(format!(
                "I ran `{command}` in the shell; it had already finished by the time I cancelled \
                 it, so its output was discarded instead of reaching you."
            )),
        ),
        // Still running when the cancel arrived, so it was stopped and the
        // result it would have produced is gone. `None` is the row already
        // pruned: the process outlived its registry entry, and the cancel is
        // what the user asked for either way.
        Some(hrdr_tools::CancelOutcome::Cancelled(_)) | None => (
            format!("cancelled background command #{bg_id}"),
            Some(format!(
                "I ran `{command}` in the shell but cancelled it before it finished."
            )),
        ),
    }
}
