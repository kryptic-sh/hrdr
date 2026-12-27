//! Background-task handle registry, the report a settled sub-agent run
//! publishes into its row, and the parent's checks on that work and aborting it.

use super::*;

/// Shared list of background-task `JoinHandle`s, keyed by task id.
pub(crate) type BgHandles = Arc<Mutex<Vec<(u64, tokio::task::JoinHandle<()>)>>>;

/// Create an empty [`BgHandles`] store.
pub(crate) fn bg_handles() -> BgHandles {
    Arc::new(Mutex::new(Vec::new()))
}

#[cfg(test)]
pub(super) struct TaskCancelHandleLockAttempt {
    pub(super) id: u64,
    pub(super) contended: tokio::sync::oneshot::Sender<bool>,
}

#[cfg(test)]
pub(super) static TASK_CANCEL_HANDLE_LOCK_ATTEMPT: std::sync::OnceLock<
    Mutex<Option<TaskCancelHandleLockAttempt>>,
> = std::sync::OnceLock::new();

pub(super) fn lock_task_handles(
    handles: &BgHandles,
    id: u64,
) -> std::sync::MutexGuard<'_, Vec<(u64, tokio::task::JoinHandle<()>)>> {
    #[cfg(not(test))]
    let _ = id;
    #[cfg(test)]
    {
        let hook = TASK_CANCEL_HANDLE_LOCK_ATTEMPT
            .get_or_init(|| Mutex::new(None))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take_if(|hook| hook.id == id);
        if let Some(hook) = hook {
            match handles.try_lock() {
                Ok(guard) => {
                    let _ = hook.contended.send(false);
                    return guard;
                }
                Err(std::sync::TryLockError::WouldBlock) => {
                    let _ = hook.contended.send(true);
                }
                Err(std::sync::TryLockError::Poisoned(err)) => {
                    let _ = hook.contended.send(false);
                    return err.into_inner();
                }
            }
        }
    }
    handles
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Holds the handle registry lock while a visible background-task row is paired
/// with its worker. `task_cancel` takes this lock before reading the row, so it
/// cannot report cancellation until there is a handle to abort and await.
pub(super) struct BackgroundPublication<'a> {
    handles: std::sync::MutexGuard<'a, Vec<(u64, tokio::task::JoinHandle<()>)>>,
}

/// `None` when `gate` refuses the row: nothing was added.
pub(super) fn register_background_task<'a>(
    registry: &Arc<Mutex<Vec<hrdr_tools::BackgroundTask>>>,
    handles: &'a BgHandles,
    gate: &hrdr_tools::BackgroundGate,
    task: hrdr_tools::BackgroundTask,
) -> Option<BackgroundPublication<'a>> {
    // `task_cancel` takes `handles` before `background_tasks`; keep that order
    // here. The guard remains held through `tokio::spawn` and publication, so a
    // cancellation that observes this row waits until it can take the worker.
    let handles = handles
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Ok(mut tasks) = registry.lock() {
        // Under the list's lock, where a stop moves the gate.
        if gate.is_closed() {
            return None;
        }
        tasks.push(task);
    }
    Some(BackgroundPublication { handles })
}

impl BackgroundPublication<'_> {
    pub(super) fn publish(mut self, id: u64, handle: tokio::task::JoinHandle<()>) {
        // Best-effort reaping: drop handles for tasks that have already
        // finished. A finished task's result is already recorded in the
        // registry, so dropping the JoinHandle is safe. This keeps the Vec
        // bounded over a long session without requiring an explicit drain.
        // Note: this is best-effort — a panicked task is also considered
        // finished (is_finished returns true) and is reaped here.
        self.handles.retain(|(_, h)| !h.is_finished());
        self.handles.push((id, handle));
    }
}

/// Spawn `cfg`'s sub-agent detached: it streams into the shared background
/// registry and, on completion, records its result there for the run loop to
/// deliver. Returns immediately with an acknowledgement for the model.
///
/// The task is wrapped in a nested spawn so a panic in the body sets
/// `done = true` with an error message rather than leaving the registry entry
/// live forever. The outer [`JoinHandle`](tokio::task::JoinHandle) is stored in
/// `handles` so [`Agent::clear`] can abort running tasks on session reset.
/// The most of a background sub-agent's final report delivered verbatim into
/// the parent's context, in bytes. The parent needs the answer, not a full
/// re-read of a long run — the durable transcript keeps everything, and an
/// oversized report is middle-truncated (`hrdr_tools::truncate_middle`) with
/// a pointer at the transcript for the rest.
pub(crate) const BACKGROUND_REPORT_MAX_BYTES: usize = 24_000;

/// Appended to a write-capable sub-agent's result, whatever the outcome.
///
/// The spawn acknowledgement already says this, and so does `delegate.md`. Both
/// are far away by the time a background task lands — many turns and several
/// tool calls back — and the moment the parent decides whether to trust the work
/// is the moment it reads the result, not the moment it spawned the task. So the
/// instruction rides on the result.
///
/// It goes on the failure and panic paths too, deliberately: a run that died
/// half-way is exactly when the tree holds a partial edit and the report is
/// least likely to mention it.
pub(crate) const WRITE_HANDBACK_NOTE: &str = "\n\n(Its edits are in the working directory it \
     ran in — REVIEW THEM LIKE A PR there before you build on them or commit them: `git diff`, \
     plus `git status --short --untracked-files=all` for new files, every hunk. In your tree the \
     edits are simply yours; in another working tree commit them there, merging only if it is a \
     worktree of your repository. Then run the project's verification gate through `shell`: the \
     report above says what it claims, the diff says what it did, and a task whose own checks \
     failed can still report success.)";

/// The parent-facing text of one settled stretch: its closing segment (the
/// report) when the turn ended with prose, else the full prose stream, bounded by
/// [`BACKGROUND_REPORT_MAX_BYTES`] with a pointer at the tree rather than at the
/// transcript.
pub(super) fn settled_report_text(out: &str, final_segment: &str) -> String {
    let o = out.trim();
    // Prefer the final segment (the report) over the full prose stream; fall back
    // to `out` if the turn ended mid-tool-call with no closing text (rare, but the
    // segment would be empty).
    let segment = final_segment.trim();
    let report = if segment.is_empty() { o } else { segment };
    if report.is_empty() {
        return "(no text output)".to_string();
    }
    let over_budget = report.len() > BACKGROUND_REPORT_MAX_BYTES;
    let mut text = hrdr_tools::truncate_middle(report, BACKGROUND_REPORT_MAX_BYTES);
    if over_budget {
        // No pointer at the raw transcript,
        // deliberately. It is one JSON record per
        // streamed token — the same run at many
        // times the size — and what the report was
        // too long to say is answered better by the
        // tree: the report claims, `git diff` shows.
        // Naming the file would invite a `read` of
        // it.
        text.push_str(
            "\n\n(truncated — this is the head and tail of a \
             long report. What it changed is in the directory it was \
             given: check `git status --short` and \
             `git diff`.)",
        );
    }
    text
}

/// Publish one settled stretch of a background sub-agent's run: its report into
/// the row the parent's `drain_background` delivers, stamped with when it
/// settled.
///
/// Every settlement publishes, not just the last — the parent has to be woken the
/// moment the run has an answer. The retention window that follows is for a
/// *further* prompt, never a delay on this one. A read-only task changed nothing,
/// so the hand-back note would be noise; a write-capable one handed back a tree
/// it may already have edited.
///
/// The row goes back to **owed** (`delivered = false`) on every publish, including
/// one that follows an earlier delivery: a steered stretch is a new answer, and a
/// report already folded in by `drain_background` must not mark it as spent.
/// An answer still owed when the next stretch settles is **merged**, not
/// overwritten: a continuation can settle before the parent drains what the run
/// already said, and dropping that report would lose work nobody has read.
/// The merge is where the budget applies — one delivery, so one
/// [`BACKGROUND_REPORT_MAX_BYTES`] and one hand-back note, however many stretches
/// are folded into it.
pub(super) fn publish_background_report(
    registry: &Arc<Mutex<Vec<hrdr_tools::BackgroundTask>>>,
    id: u64,
    text: String,
    read_only: bool,
) {
    if let Ok(mut v) = registry.lock()
        && let Some(t) = v.iter_mut().find(|t| t.id == id)
    {
        // A cancelled row is terminal, so it never gains a result: the cancel
        // took what it had, and `CancelledBackground::finished_on_its_own` is
        // read off that. The cancel's bounded abort-await keeps the usual settle
        // path out, but a worker whose abort timed out can still reach here, and
        // writing then would revive a row the cancel already reported on.
        if t.cancelled {
            return;
        }
        // The note and the cap describe the delivery, not a stretch: appended per
        // stretch the note repeats mid-text (after a truncation note that no
        // longer describes what follows it), and each stretch's own cap would add
        // up to one delivery of N × the budget.
        let note = if read_only { "" } else { WRITE_HANDBACK_NOTE };
        // The text stored from an earlier publish already ends with that note, so
        // take it off before merging: the merge owes one note for the delivery,
        // placed after everything it covers.
        let earlier = t
            .result
            .take()
            .map(|earlier| match earlier.strip_suffix(note) {
                Some(body) => body.to_string(),
                None => earlier,
            });
        // Oldest first: the earlier stretch settled first, so its report reads
        // before the one that replaced it as "the latest answer".
        let text = match earlier {
            Some(earlier) if !t.delivered => format!("{earlier}\n\n{text}"),
            _ => text,
        };
        t.done = true;
        t.result = Some(hrdr_tools::truncate_middle(
            &format!("{text}{note}"),
            BACKGROUND_REPORT_MAX_BYTES,
        ));
        t.delivered = false;
        t.finished_at = Some(std::time::SystemTime::now());
    }
}

/// Tell everything running behind the rows of `tasks` to stop, and drop them.
/// `refuse` closes or advances the list's gate, under the list's lock (see
/// [`hrdr_tools::BackgroundGate`]).
fn stop_rows(tasks: &Mutex<Vec<hrdr_tools::BackgroundTask>>, refuse: impl FnOnce()) {
    let mut v = tasks
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    refuse();
    // Notified before the rows go: dropping the unread report of a repeating
    // watch releases the watch, which would start one more run and take an
    // event nobody hears of.
    for notify in v.iter().filter_map(|t| t.cancel_notify.as_ref()) {
        notify.notify_waiters();
    }
    v.clear();
}

/// Everything it takes to stop an agent's background work, none of it behind
/// the agent's lock.
pub(crate) struct BackgroundStop {
    handles: BgHandles,
    tasks: Arc<Mutex<Vec<hrdr_tools::BackgroundTask>>>,
    gate: hrdr_tools::BackgroundGate,
    failures: Arc<Mutex<std::collections::HashSet<u64>>>,
    pub(crate) registry: AgentRegistry,
}

impl BackgroundStop {
    /// [`Agent::abort_background_tasks`].
    fn stop(&self) {
        self.stop_refusing(hrdr_tools::BackgroundGate::advance);
    }

    fn stop_refusing(&self, refuse: fn(&hrdr_tools::BackgroundGate)) {
        // The gate moves before the handles are drained: see `spawn_background`.
        stop_rows(&self.tasks, || refuse(&self.gate));
        let mut handles = self
            .handles
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (_, handle) in handles.drain(..) {
            handle.abort();
        }
        drop(handles);

        // A worker publishes only into the row and entry it already has: both
        // are cleared under their locks, the rows above and the entries below,
        // so no late result recreates either. Nothing on disk needs tearing
        // down: a sub-agent's edits went into the working dir as it made them,
        // and a reset of the conversation must not touch those.
        // A sub-agent's commands are in its own list, which its abort leaves.
        // Closed as well: the abort lands at the worker's next yield, and the
        // tool tasks it spawned can outlast it.
        for (tasks, gate) in self.registry.delegated_background() {
            stop_rows(&tasks, || gate.close());
        }
        self.failures
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        self.registry.with(|v| {
            v.retain(|e| e.key == 0 || e.bg_id.is_none());
        });
    }

    /// [`Agent::prune_stale_restored_runs`].
    pub(crate) fn prune_stale_restored_runs(&self, incoming: &[crate::PersistedSubagentRun]) {
        let removed_bg_ids = self.registry.retain_live_restored(incoming);
        if removed_bg_ids.is_empty() {
            return;
        }
        // Keep the `bg_handles` -> `background_tasks` lock order used everywhere else.
        {
            let mut handles = self
                .handles
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut i = 0;
            while i < handles.len() {
                if removed_bg_ids.contains(&handles[i].0) {
                    let (_, handle) = handles.remove(i);
                    handle.abort();
                } else {
                    i += 1;
                }
            }
        }
        if let Ok(mut tasks) = self.tasks.lock() {
            tasks.retain(|t| !removed_bg_ids.contains(&t.id));
        }
    }

    /// Stop everything for an agent that is replaced or taken away: nothing can
    /// list or stop what its own list would be given afterwards, so that closes
    /// too.
    pub(crate) fn retire(&self) {
        self.stop_refusing(hrdr_tools::BackgroundGate::close);
    }
}

impl Agent {
    pub(crate) fn background_stop(&self) -> BackgroundStop {
        BackgroundStop {
            handles: Arc::clone(&self.bg_handles),
            tasks: Arc::clone(&self.ctx.background_tasks),
            gate: self.ctx.background_gate.clone(),
            failures: Arc::clone(&self.ctx.background_shell_failures),
            registry: self.registry.clone(),
        }
    }

    /// Abort all running background sub-agent tasks and remove every background
    /// registry/live entry. Finished-but-undelivered tasks are discarded too.
    /// The background commands sub-agents started are stopped with them.
    ///
    /// Nothing on disk is touched: a sub-agent's edits went into the working
    /// directory as it made them, and clearing the conversation must not revert
    /// the user's tree.
    pub fn abort_background_tasks(&mut self) {
        self.background_stop().stop();
        // The calls made so far keep the round the stop moved on from.
        self.ctx.background_gate = self.ctx.background_gate.current();
    }

    /// Number of background sub-agent tasks currently tracked (running or
    /// recently finished but not yet reaped). Finished handles are reaped
    /// lazily here and in `spawn_background`, so the count reflects live
    /// tasks after the reap.
    pub fn bg_handle_count(&self) -> usize {
        if let Ok(mut v) = self.bg_handles.lock() {
            // Best-effort reaping (see spawn_background).
            v.retain(|(_, h)| !h.is_finished());
            v.len()
        } else {
            0
        }
    }

    /// Whether any background sub-agent delegated by this agent currently has a
    /// turn in flight.
    ///
    /// Unlike [`Self::bg_handle_count`], which also counts settled sub-agents
    /// lingering for their retention window, this returns `false` once every
    /// delegated sub-agent has settled.
    pub fn has_running_subagent(&self) -> bool {
        self.registry.has_running_subagent()
    }

    /// Whether this agent has background work still in flight that reports
    /// back on its own: a running sub-agent ([`Self::has_running_subagent`]),
    /// or a background `shell` command, detached tool call or sub-agent row
    /// that has neither finished nor been cancelled. A turn that ends while it
    /// runs is waiting, not stalling: an interactive session wakes on its
    /// delivery, and `hrdr run` waits on its main agent's running reporting
    /// rows (a sub-agent does not wait once its turn ends).
    ///
    /// Both checks are needed: [`Self::has_running_subagent`] covers a
    /// retained sub-agent with a queued steer, whose `Task` row is already
    /// done; the row check covers commands, detached calls and a `Task` row
    /// still waiting for a slot. The user's own `!command` reports to the user,
    /// not to this agent, so it does not count.
    pub fn has_running_background_work(&self) -> bool {
        self.has_running_subagent()
            || self
                .ctx
                .background_tasks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .any(|t| {
                    t.status() == hrdr_tools::BackgroundStatus::Running && t.user_command.is_none()
                })
    }
}
