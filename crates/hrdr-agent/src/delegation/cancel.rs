//! The `agent_cancel` tool.

use super::*;

/// The sentence every cancel reply shares: cancelling a run never undid what
/// it wrote, because it worked in the directory it was given — the caller's
/// own tree unless a `cwd` named another. The tool's description states the
/// same fact in its own words, so it does not share this spelling.
const WROTE_NOTE: &str = "It worked in the directory it was given, so anything it wrote is still \
                          there; check `git diff` there and keep or revert it.";

/// What `task_cancel`'s row looked like when it read it — the state the caller
/// asked to stop, taken before the abort can stamp it.
#[derive(Default)]
struct CancelSnapshot {
    /// A report nobody has read is on the row.
    owed: bool,
    /// The row was still running when the cancel read it, rather than settled
    /// with its answer already recorded.
    mid_flight: bool,
    /// A settled run whose wait is already gone: the cancel takes nothing.
    already_released: bool,
    /// The row had already ended and owes no report, so there is nothing left
    /// to stop. A sub-agent row is never this: cancelling its retention is
    /// still something to do.
    finished: Option<hrdr_tools::FinishedBackground>,
    /// The row is a repeating watch, which may be waiting between two runs.
    repeating: bool,
    /// A native `nurture` watch's persisted watch id, when the repeating row is
    /// one.
    native_watch: Option<String>,
}

/// The persisted watch id of a native watch row, if `repeat` names one.
fn native_watch_id(repeat: &Option<hrdr_tools::RepeatSpec>) -> Option<String> {
    match repeat {
        Some(hrdr_tools::RepeatSpec::Watch(id)) => Some(id.to_string()),
        _ => None,
    }
}

/// The reply for a cancel that found the row already ended with nothing
/// running. Claiming a cancel happened would be false — and for a finished
/// command the row it would rewrite is one `/background` still shows.
fn already_finished_reply(
    id: u64,
    row: &hrdr_tools::FinishedBackground,
    repeating: bool,
    native_watch: Option<&str>,
) -> String {
    let subject = match (row.kind, native_watch) {
        (_, Some(watch_id)) => format!("Native nurture watch {watch_id:?}"),
        (hrdr_tools::BackgroundKind::Task, None) => "Background task".to_string(),
        (hrdr_tools::BackgroundKind::Command, None) if repeating => "Repeating watch".to_string(),
        (hrdr_tools::BackgroundKind::Command, None) => "Background command".to_string(),
        (hrdr_tools::BackgroundKind::Tool, None) => "Background detached tool call".to_string(),
        (hrdr_tools::BackgroundKind::WatchRun { .. }, None) => "Background watch run".to_string(),
    };
    let ending = if row.cancelled {
        // Not "its result was discarded": a row cancelled mid-flight never
        // produced one.
        "had already been cancelled, and nothing it had was left to deliver"
    } else {
        "had already finished, and its result already reached you"
    };
    format!(
        "{subject} #{id} {ending}. Nothing was running, so there was nothing to cancel \
         and nothing was changed: it keeps the state and finish time it had."
    )
}

/// Mark background row `id` cancelled unless it is still live right now, and say
/// which happened: `true` means a report is owed, or the row was re-armed and is
/// running again, so it was left deliverable — a report is not what a cancel
/// takes.
///
/// The check and the mark share one acquisition. `cancel_background_task`
/// decides under its own lock and returns, so re-locking to stamp the row
/// leaves a window where a steered continuation re-arms it (`done` cleared while
/// a new stretch runs) or publishes a new report: the row would then be marked
/// cancelled and pruned with that report dropped, while the reply said nothing
/// had changed. So only a row still finished, with nothing owed, is marked.
pub(super) fn mark_cancelled_unless_owed(
    tasks: &std::sync::Mutex<Vec<hrdr_tools::BackgroundTask>>,
    id: u64,
) -> bool {
    let mut v = tasks
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match v.iter_mut().find(|t| t.id == id) {
        Some(t) if !t.done || hrdr_tools::report_is_owed(t) => true,
        Some(t) => {
            t.cancelled = true;
            false
        }
        None => false,
    }
}

/// `agent_cancel`: abort one background sub-agent.
pub(crate) struct TaskCancelTool {
    pub(crate) bg_handles: BgHandles,
    pub(crate) live: AgentRegistry,
}

#[async_trait::async_trait]
impl hrdr_tools::Tool for TaskCancelTool {
    fn name(&self) -> &'static str {
        "agent_cancel"
    }
    fn description(&self) -> &'static str {
        "Cancel a running background sub-agent or background `shell` command by its `id` (the one \
         `agent` or `shell` with `background: true` returned). This stops the run, and for a \
         sub-agent the background commands it started; it does NOT undo what the sub-agent or \
         command already wrote. A command ran in your working directory, a sub-agent in the \
         directory it was given: anything written is still there; check `git diff` there and \
         keep or revert it. Use when the user asks to stop a task/command or it is no longer \
         needed."
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "id": { "type": "integer", "description": "The id, as returned by `agent` or `shell` (with `background: true`)." }
            },
            "required": ["id"]
        })
    }
    fn read_only(&self) -> bool {
        false
    }
    async fn execute(
        &self,
        args: serde_json::Value,
        ctx: &hrdr_tools::ToolContext,
    ) -> anyhow::Result<String> {
        let id = required_id_arg("agent_cancel", &args, &self.live)?;
        // **Snapshot the classification BEFORE aborting.** This is the state the
        // caller asked to stop, and the abort below races the worker's own settle:
        // aborting drops the worker's future, and `RunGuard::drop` stamps
        // `done = true` on the way out. Read after the abort, a genuinely running
        // continuation therefore looks settled, and the cancel answers "nothing was
        // discarded" for a report it just threw away instead of naming the aborted
        // stretch. (Seen on macOS, where the dropped future won that race; on Linux
        // teardown usually lost it.)
        //
        // A row that is already `done` but not yet delivered is a **settled,
        // retained** run: an answer the parent has not read. So is a row back in
        // flight on a steered continuation — `done` is cleared for the new stretch
        // while the earlier stretch's answer stays owed. Stopping either cancels
        // the retention (no further prompt reaches a task that is gone), but it
        // must not cancel the report — `cancel_background_task` marks the row
        // cancelled, which suppresses its delivery for good.
        //
        // `mid_flight` is the same distinction from the row's own state, and the
        // two answer differently: a settled run lost nothing but its retention,
        // while a running stretch is aborted below.
        //
        // `already_released` is a cancel that finds nothing left to stop: a
        // repeated cancel (of a run cancelled mid-flight too, whose row is
        // terminal but still marked cancelled), or the first one to arrive after
        // the retention window closed. The row is terminal and its entry no longer
        // waits for a prompt, so there is nothing here to discard. Re-stamping
        // would slide both retention windows forward and answer as though the run
        // had just been stopped.
        //
        // `finished` is the same nothing-left-to-stop answer for every other kind,
        // and it is the shape a finished command leaves behind: `/background`
        // keeps its row for the configured window, so a cancel arriving after its
        // result came back is a plausible follow-up. Marking it cancelled would
        // rewrite that row and slide its expiry, and the reply would claim a
        // subprocess was terminated; the row is left exactly as it is instead. A
        // sub-agent row is deliberately not this: taking its retention away is a
        // real effect even though the run itself is over.
        let cancelled_at = std::time::SystemTime::now();
        let CancelSnapshot {
            owed,
            mid_flight,
            already_released,
            finished,
            repeating,
            native_watch,
        } = {
            let v = ctx
                .background_tasks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match v.iter().find(|t| t.id == id) {
                Some(t)
                    if t.kind != hrdr_tools::BackgroundKind::Task
                        && t.done
                        && !hrdr_tools::report_is_owed(t) =>
                {
                    CancelSnapshot {
                        finished: Some(hrdr_tools::FinishedBackground::from(t)),
                        repeating: t.repeat.is_some(),
                        native_watch: native_watch_id(&t.repeat),
                        ..Default::default()
                    }
                }
                Some(t)
                    if t.kind == hrdr_tools::BackgroundKind::Task
                        && hrdr_tools::report_is_owed(t) =>
                {
                    let mid_flight = !t.done;
                    // Released means no entry holds a wait any more: an entry
                    // pruned after its window closed is exactly that, and so is no
                    // entry at all. Looking only for an entry *without* a linger
                    // read a pruned one as still stopping — re-stamping the row's
                    // window and answering as though the cancel had just landed.
                    let already_released = !mid_flight
                        && self.live.with(|entries| {
                            !entries
                                .iter()
                                .any(|e| e.bg_id == Some(id) && e.retention.linger.is_some())
                        });
                    CancelSnapshot {
                        owed: true,
                        mid_flight,
                        already_released,
                        ..Default::default()
                    }
                }
                // A task row with nothing owed: either it has not produced an
                // answer yet (its first stretch is still running) or its answer
                // already reached the parent. `mid_flight` is what tells the two
                // apart, and only the first is a stretch this cancel discards.
                // `cancelled` is a repeat cancel of a run one already stopped:
                // nothing is left to stop, and its report was discarded then.
                Some(t) if t.kind == hrdr_tools::BackgroundKind::Task => CancelSnapshot {
                    owed: false,
                    mid_flight: !t.done,
                    already_released: t.cancelled,
                    ..Default::default()
                },
                Some(t) => CancelSnapshot {
                    repeating: t.repeat.is_some(),
                    native_watch: native_watch_id(&t.repeat),
                    ..Default::default()
                },
                None => CancelSnapshot::default(),
            }
        };
        // Nothing was running, so nothing is aborted, cancelled or stamped.
        if let Some(row) = finished {
            return Ok(already_finished_reply(
                id,
                &row,
                repeating,
                native_watch.as_deref(),
            ));
        }
        // Abort the worker if it is still running, and AWAIT the aborted task so
        // its future is fully dropped before we report — otherwise the worker could
        // still be mid-write while we tell the caller it has stopped. Bounded so a
        // wedged task can't hang the cancel; abort resolves promptly for the
        // I/O-bound sub-agent in the common case.
        let handle = {
            let mut handles = lock_task_handles(&self.bg_handles, id);
            handles
                .iter()
                .position(|(hid, _)| *hid == id)
                .map(|pos| handles.remove(pos).1)
        };
        let aborted = handle.is_some();
        if let Some(h) = handle {
            h.abort();
            let _ = tokio::time::timeout(std::time::Duration::from_secs(10), h).await;
        }
        // Mark the registry entry cancelled. A write sub-agent or background
        // command works in the working dir directly, so cancelling it does NOT
        // undo what it already wrote — whatever it managed before the abort is
        // in the tree, and the caller is told so below rather than left to
        // assume a clean rollback. The kind field separates the kinds — never a
        // label sniff.
        //
        // This runs before the terminal stamps below: `cancel_background_task`
        // hands back a row that had already finished with nothing owed without
        // touching it, and that reply says it keeps the state and finish time it
        // had — so nothing may stamp the row before that answer is formed.
        let (kind, finished_on_its_own) = if owed || already_released {
            // A released row is already terminal and does not get its windows
            // stamped again by this cancel: there is nothing left to stop.
            (hrdr_tools::BackgroundKind::Task, false)
        } else {
            match hrdr_tools::cancel_background_task(&ctx.background_tasks, id, cancelled_at) {
                Some(hrdr_tools::CancelOutcome::Cancelled(row)) => {
                    ctx.take_background_shell_failure(id);
                    (row.kind, row.finished_on_its_own)
                }
                // The row ended between the snapshot above and the cancel: it
                // had nothing left to take, so the call left it as it was, and
                // claiming a cancel landed would rewrite what the caller reads.
                Some(hrdr_tools::CancelOutcome::AlreadyFinished(row))
                    if row.kind != hrdr_tools::BackgroundKind::Task =>
                {
                    return Ok(already_finished_reply(
                        id,
                        &row,
                        repeating,
                        native_watch.as_deref(),
                    ));
                }
                // A sub-agent row whose report already reached the parent owes
                // nothing, so the cancel itself took nothing from it — and the
                // arms below say so. The row is still marked cancelled, with no
                // new finish time: that is what `drain_background` reads to
                // prune a sub-agent row at once instead of keeping it for its
                // retention window, and there is nothing left to steer to a run
                // whose answer is delivered.
                Some(hrdr_tools::CancelOutcome::AlreadyFinished(_)) => {
                    if mark_cancelled_unless_owed(&ctx.background_tasks, id) {
                        // Something landed between the decision above and this
                        // mark: a steered continuation can publish a new report
                        // in that window, or re-arm the row for another stretch
                        // (`done` cleared with the earlier answer still on it).
                        // Either way the cancel found a live row, and a report is
                        // not what a cancel takes — so it is left deliverable,
                        // and the reply does not claim the run was pruned.
                        return Ok(format!(
                            "Background task #{id} was still live when the cancel reached it — a \
                             report had just landed, or a steer had started another stretch — so \
                             it was not stopped: its report is still owed to you and will be \
                             delivered. {}",
                            WROTE_NOTE
                        ));
                    }
                    (hrdr_tools::BackgroundKind::Task, false)
                }
                None if !aborted => anyhow::bail!(
                    "no background task #{id}. Ids come from `agent` or `shell` (with \
                     `background: true`). {}",
                    running_tasks_hint(&self.live)
                ),
                None => (hrdr_tools::BackgroundKind::Task, false),
            }
        };
        // The task is aborted above, so no settle will ever stamp this row again:
        // make it terminal here or it would sit there claiming to run for the rest
        // of the session. Only the terminal stamps — what was running, and whether
        // a report was owed, is the snapshot taken before the abort. A row this
        // cancel did not end is left alone: an aborted worker's own drop stamps
        // `done` and nothing else, so a row left without a finish time is filled
        // in here, while one that was already finished keeps the time it had
        // (and a missing one is not invented for it, which would give it a
        // window it never earned).
        if !already_released && (owed || mid_flight) {
            let mut v = ctx
                .background_tasks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(t) = v.iter_mut().find(|t| t.id == id) {
                t.done = true;
                if t.finished_at.is_none() {
                    t.finished_at = Some(cancelled_at);
                }
            }
        }
        // Clear its live panel entry. A retained run whose wait was aborted is not
        // addressable any more either: the retention marker is what `send_prompt`
        // accepts a prompt through, and its task is gone. A report it already
        // produced stays owed — only the retention is cancelled.
        self.live.with(|v| {
            for e in v.iter_mut().filter(|e| e.bg_id == Some(id)) {
                e.running = false;
                e.done = true;
                e.peer_access = false;
                if !owed {
                    e.delivered = true;
                    // Read off the abort, not off "nothing was owed": a run that
                    // settled and was drained owes nothing either, and cancelling
                    // it discarded nothing — only an aborted running stretch loses
                    // a report. Kept on the entry because the row is pruned long
                    // before this entry is, and a later `session_message` has to say
                    // which of the two happened.
                    e.retention.cancelled |= mid_flight;
                }
                e.retention.linger = None;
                if !already_released {
                    e.retention.finished_at = Some(cancelled_at);
                }
            }
        });
        // The commands the run started are in its own list, which its abort
        // leaves, and the entry that leads to that list goes below.
        let agents: Vec<_> = self.live.with(|v| {
            v.iter()
                .filter(|e| e.bg_id == Some(id))
                .filter_map(|e| e.agent.loaded().cloned())
                .collect()
        });
        for agent in agents {
            agent.retire_background_work();
        }
        // The aborted worker may still hold the agent: the unload waits until
        // it has really ended.
        let keys: Vec<u64> = self.live.with(|v| {
            v.iter()
                .filter(|e| e.bg_id == Some(id))
                .map(|e| e.key)
                .collect()
        });
        for key in keys {
            self.live.unload_when_idle(key);
        }
        // A cancelled run is never stamped by its own settle path — the abort
        // above drops that future — so its persisted pointer records the cancel
        // as the time it ended. Only a sub-agent has such a pointer: a command
        // or detached call that was cancelled stamps nothing.
        if kind == hrdr_tools::BackgroundKind::Task {
            self.live.finish_subagent_run(id, cancelled_at);
        }
        let dependents = hrdr_tools::watch_dependents_note(
            &ctx.todos
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            id,
            hrdr_tools::WaitState::Ended,
        )
        .unwrap_or_default();
        match kind {
            // A command can finish on its own between the snapshot above and the
            // cancel, which then takes the result it had already produced. The
            // cancel reports that from the row as it found it — read under the
            // lock that marked it, so a result the worker writes afterwards
            // cannot turn a killed subprocess into one that exited on its own.
            hrdr_tools::BackgroundKind::Command => {
                if finished_on_its_own && repeating {
                    if let Some(watch_id) = &native_watch {
                        Ok(format!(
                            "Stopped repeating watch #{id} (`nurture` watch {watch_id}). It had \
                             just finished on its own, so its last report will not be delivered; \
                             its saved spec, cursors and pending events are kept.{dependents}"
                        ))
                    } else {
                        Ok(format!(
                            "Stopped repeating watch #{id}. It had just finished on its own, so \
                             its last report will not be delivered; anything it had already \
                             written to your working directory remains there.{dependents}"
                        ))
                    }
                } else if finished_on_its_own {
                    Ok(format!(
                        "Stopped background command #{id}. It had just finished on its own, so \
                         its result will not be delivered; anything it had already written to \
                         your working directory remains there.{dependents}"
                    ))
                } else if repeating {
                    if let Some(watch_id) = &native_watch {
                        Ok(format!(
                            "Cancelled repeating watch #{id} (`nurture` watch {watch_id}). It will \
                             not run again, and the report of its last run will not be delivered \
                             if you have not received it; its saved spec, cursors and pending \
                             events are kept, so a later `nurture_arm` or `nurture_poll` \
                             re-emits unacknowledged events.{dependents}"
                        ))
                    } else {
                        Ok(format!(
                            "Cancelled repeating watch #{id}. It will not run again, any run in \
                             progress was terminated, and the report of its last run will not be \
                             delivered if you have not received it; anything it had already \
                             written to your working directory remains there.{dependents}"
                        ))
                    }
                } else {
                    Ok(format!(
                        "Cancelled background command #{id}. Its subprocess was terminated and \
                         its result will not be delivered; anything it had already written to \
                         your working directory remains there.{dependents}"
                    ))
                }
            }
            // The report is not the thing being cancelled: the run had already
            // finished, so its answer is still on its way and saying otherwise
            // would invite the parent to redo work it is about to receive.
            hrdr_tools::BackgroundKind::Task if owed && already_released => Ok(format!(
                "Background task #{id} was already stopped — it is not retained any more, and \
                 the result it produced is still owed to you and will be delivered. Cancelling \
                 it discarded nothing, so there is nothing further to do here.{dependents}"
            )),
            // A repeat cancel of a run one already stopped: its report was
            // discarded by the cancel that stopped it, so nothing was discarded
            // now and nothing further was stopped. Not worded as a repeat, because
            // the row's own state is all this reads — a first cancel that arrives
            // after such a run left the panel gets the same answer.
            hrdr_tools::BackgroundKind::Task if already_released => Ok(format!(
                "Background task #{id} was already cancelled — there is nothing further to stop, \
                 and no result is coming from it. {}{dependents}",
                WROTE_NOTE
            )),
            // An in-flight continuation: the earlier stretch's report is still
            // owed, but this abort does discard the stretch that was running.
            hrdr_tools::BackgroundKind::Task if owed && mid_flight => Ok(format!(
                "Stopped background task #{id}. The stretch it was running has been aborted, so \
                 nothing it was still doing will finish — but the result from its earlier \
                 stretch is still owed to you and will be delivered. {}{dependents}",
                WROTE_NOTE
            )),
            hrdr_tools::BackgroundKind::Task if owed => Ok(format!(
                "Stopped retaining background task #{id}. It had already finished, so the result \
                 it produced is still owed to you and will be delivered — nothing was discarded. \
                 {}{dependents}",
                WROTE_NOTE
            )),
            // Nothing owed and nothing running: a run that settled and whose
            // report already reached the parent. This cancel takes the retention
            // away, and the abort above had no live stretch to stop — claiming it
            // aborted the run would say a delivered answer had been lost.
            hrdr_tools::BackgroundKind::Task if !mid_flight => Ok(format!(
                "Stopped retaining background task #{id}. It had already finished and its \
                 result was delivered when it settled, so nothing was discarded — this stopped \
                 its retention, it did not abort a run. {}{dependents}",
                WROTE_NOTE
            )),
            // A first stretch was still running with nothing owed for it, so the
            // abort above did discard the report it would have produced.
            hrdr_tools::BackgroundKind::Task => Ok(format!(
                "Cancelled background task #{id} — this aborted the run, it did not undo the \
                 edits. {}{dependents}",
                WROTE_NOTE
            )),
            hrdr_tools::BackgroundKind::WatchRun { watch } => Ok(format!(
                "Discarded report #{id}, one run of watch #{watch}. This does not end the watch \
                 itself: `agent_cancel {watch}` does."
            )),
            hrdr_tools::BackgroundKind::Tool => Ok(format!(
                "Cancelled detached tool call #{id}. Its result will not be delivered."
            )),
        }
    }
}
