//! Tool calls an interrupted turn leaves running: parked, waited out or aborted.

use super::tools::tool_error_text;
use super::*;
use std::sync::atomic::AtomicU8;

/// One tool call's measured outcome: its wall-clock duration and result.
pub(super) type TimedResult = (std::time::Duration, Result<String>);

/// One spawned tool call, plus what the batch guard needs to take it out of the
/// abort if the turn is interrupted while it is still running.
pub(super) struct ToolCallTask {
    pub(super) handle: tokio::task::JoinHandle<TimedResult>,
    /// `None` for a refused call that never ran.
    pub(super) park: Option<ParkSpec>,
}

/// Everything a tool call needs to be taken out of an aborted turn: the
/// [`hrdr_tools::BackgroundKind::Tool`] registry entry it becomes, and whether
/// it can keep going without the turn.
///
/// Built in `run_tool_batch`, from the values the call is running with,
/// because the guard's `Drop` no longer has them: only the task handles are
/// left when the turn is aborted.
pub(super) struct ParkSpec {
    /// The one-line label the registry entry carries — the tool's
    /// [`background_label`](hrdr_tools::Tool::background_label) for a
    /// detachable call, its bare name for one that is only waited out.
    pub(super) label: String,
    /// The call's `tool_calls` id, recorded as the entry's `tool_id` so the
    /// dangling-call repair can answer the call by naming its task.
    pub(super) tool_id: Option<String>,
    /// The tool's name, for the `ToolEnd` that settles the call's block.
    pub(super) name: String,
    /// The agent's own registry entry ([`Agent::attach_live`]) the call's
    /// `ToolEnd` is recorded on when it finishes; `None` when nothing displays
    /// the agent, so there is no block to settle.
    pub(super) live: Option<(AgentRegistry, u64)>,
    /// The registry the collector writes the finished entry into.
    pub(super) background_tasks: Arc<std::sync::Mutex<Vec<hrdr_tools::BackgroundTask>>>,
    /// The call's gate: it refuses the row once a clear has moved it on or a
    /// retirement has closed it.
    pub(super) background_gate: hrdr_tools::BackgroundGate,
    /// The session's id counter the entry's id is minted from.
    pub(super) ids: hrdr_tools::SessionIds,
    /// Whether the tool is [`detachable`](hrdr_tools::Tool::detachable): a
    /// detachable call is parked, one that is not is waited out.
    pub(super) detachable: bool,
    /// Aborts a parked call when its entry is cancelled (`task_cancel`); a
    /// waited-out call has nothing to cancel it with.
    pub(super) cancel: Arc<tokio::sync::Notify>,
    /// This call's shell-failure slot, read when a parked shell call finishes
    /// so its background delivery carries the reminder.
    pub(super) shell_failure: Arc<std::sync::atomic::AtomicBool>,
    /// The agent's background shell-failure ids, keyed by background id.
    pub(super) background_shell_failures: Arc<Mutex<std::collections::HashSet<u64>>>,
}

/// Takes every in-flight tool task out of an aborted turn — or kills it.
///
/// Each tool call in a batch runs as its own spawned task (see
/// `run_tool_batch`), and dropping a [`tokio::task::JoinHandle`] merely
/// detaches the task — the tool would keep running to its own timeout. This
/// guard is the explicit decision: on a cancelled turn (Esc-Esc aborts the turn
/// task, dropping `join_all`) or a panicking sibling (`resume_unwind` in
/// `run_tool_batch`), the guard's `Drop` deals with every handle still in
/// flight:
///
/// - a **detachable** call in [`ParkIntent::Park`] moves to the background
///   registry and finishes there (see [`park_tool_call`]);
/// - a call that **cannot detach** in the same mode keeps running and is
///   counted in [`hrdr_tools::ParkWaitOuts`], so the frontend that interrupted
///   the turn waits for it before launching the next one (see
///   [`wait_out_tool_call`]) — a `write` in flight must finish before the
///   model's next turn touches the same tree;
/// - everything else is aborted, which drops the tool future so a shell tool's
///   `kill_on_drop` kills the child.
///
/// On the normal completion path every handle has already finished, and
/// aborting a completed handle is a no-op.
pub(super) struct ToolBatchGuard {
    pub(super) tasks: Vec<ToolCallTask>,
    /// Kill or park the still-running calls. Read at `Drop`, so the frontend can
    /// set it immediately before aborting the turn.
    pub(super) intent: Arc<AtomicU8>,
    /// The wait-out counter of the agent whose turn this is; see
    /// [`hrdr_tools::ParkWaitOuts`].
    pub(super) waitouts: Arc<hrdr_tools::ParkWaitOuts>,
}

impl Drop for ToolBatchGuard {
    fn drop(&mut self) {
        let intent = hrdr_tools::ParkIntent::from_u8(self.intent.load(Ordering::Acquire));
        for ToolCallTask { handle, park } in std::mem::take(&mut self.tasks) {
            match park {
                // A finished handle has no work left to save; aborting it is the
                // no-op it always was.
                Some(spec) if intent == hrdr_tools::ParkIntent::Park && !handle.is_finished() => {
                    if spec.detachable {
                        park_tool_call(spec, handle);
                    } else {
                        wait_out_tool_call(spec, handle, Arc::clone(&self.waitouts));
                    }
                }
                _ => handle.abort(),
            }
        }
    }
}

/// Move `handle` — a detachable tool call an interrupted turn left running —
/// into the background registry, and spawn the collector that records its
/// result there.
///
/// The entry is pushed before the collector task exists, so a `task_cancel` (or
/// the background panel) sees it the moment the turn is cancelled, and a
/// cancelled entry is never overwritten by a result it no longer wants. The
/// collector is a task of its own on the runtime — not a child of the aborted
/// turn task — which is the whole point of parking: it outlives the turn, and
/// the finished entry is delivered into the conversation by the next
/// `drain_background`.
fn park_tool_call(spec: ParkSpec, handle: tokio::task::JoinHandle<TimedResult>) {
    // `Drop` can run while the runtime is shutting down, where `tokio::spawn`
    // panics ("no reactor running") and the entry would be pushed without a
    // collector. With no runtime there is nothing to park into: abort.
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        handle.abort();
        return;
    };
    let ParkSpec {
        label,
        tool_id,
        name,
        live,
        background_tasks,
        background_gate,
        ids,
        cancel,
        shell_failure,
        background_shell_failures,
        ..
    } = spec;
    let id = ids.next();
    {
        let mut v = background_tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if background_gate.is_closed() {
            handle.abort();
            return;
        }
        v.push(hrdr_tools::BackgroundTask {
            id,
            kind: hrdr_tools::BackgroundKind::Tool,
            tool_id: tool_id.clone(),
            label,
            cancel_notify: Some(Arc::clone(&cancel)),
            started_at: Some(std::time::Instant::now()),
            ..Default::default()
        });
    }
    detach_from_turn(&live, tool_id.as_deref());
    let settle = ParkedSettle {
        id,
        tool_id,
        name,
        live,
        background_tasks: Arc::clone(&background_tasks),
    };
    runtime.spawn(async move {
        // Register for cancellation BEFORE checking the entry's own state, so a
        // `task_cancel` that landed right after the push cannot be missed —
        // the same shape `run_background_command` uses.
        let notified = cancel.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        // A missing row is a cancel too: a clear drops the row it cancels.
        let cancelled = !background_tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .any(|t| t.id == id && !t.cancelled);
        if cancelled {
            handle.abort();
            settle.finish(None);
            return;
        }
        let mut handle = handle;
        let outcome = tokio::select! {
            biased;
            () = &mut notified => None,
            joined = &mut handle => Some(joined),
        };
        match outcome {
            // Cancelled while running: `cancel_background_task` already marked
            // the entry, so stop the work too rather than let it finish unseen.
            None => {
                handle.abort();
                settle.finish(None);
            }
            Some(joined) => {
                crate::shell_failure_note::record_parked_shell_failure(
                    id,
                    &shell_failure,
                    &background_tasks,
                    &background_shell_failures,
                );
                settle.finish(Some(parked_outcome(joined)));
            }
        }
    });
}

/// Tell the agent's registry entry that call `tool_id` left its turn, so a later
/// call reusing the id is not mistaken for it when its end is recorded (see
/// `AgentRegistry::detach_open_tool`).
fn detach_from_turn(live: &Option<(AgentRegistry, u64)>, tool_id: Option<&str>) {
    if let (Some((live, key)), Some(id)) = (live, tool_id) {
        live.detach_open_tool(*key, id);
    }
}

/// A finished call's `(ok, result)`, split the way `finish_tool_call` splits
/// one that finished inside its turn.
fn parked_outcome(joined: Result<TimedResult, tokio::task::JoinError>) -> (bool, String) {
    match joined {
        Ok((_elapsed, Ok(text))) => (true, text),
        Ok((_elapsed, Err(e))) => (false, tool_error_text(&e)),
        Err(e) if e.is_panic() => (false, format!("Error: tool task panicked: {e}")),
        Err(e) => (false, format!("Error: tool task cancelled: {e}")),
    }
}

/// What a call moved out of its turn settles when it ends: its background
/// entry, and its transcript block through the `ToolEnd` the aborted turn could
/// not emit.
struct ParkedSettle {
    id: u64,
    tool_id: Option<String>,
    name: String,
    live: Option<(AgentRegistry, u64)>,
    background_tasks: Arc<std::sync::Mutex<Vec<hrdr_tools::BackgroundTask>>>,
}

impl ParkedSettle {
    /// Settle the call with `outcome`, or as cancelled when it is `None` — the
    /// call was stopped by a cancel (`task_cancel`). The block shows whatever
    /// the call returned even when its entry was cancelled after the work was
    /// done; only the delivery is withdrawn then, so the entry is left as the
    /// cancel marked it.
    ///
    /// The `ToolEnd` is recorded before the entry gets its result, so the
    /// delivery — which reads the result — can never reach the conversation
    /// ahead of the block's own result. It is recorded before the background
    /// lock is taken, so the jsonl write never runs under that lock.
    fn finish(self, outcome: Option<(bool, String)>) {
        let (ok, result) =
            outcome.unwrap_or_else(|| (false, format!("[background task #{} cancelled]", self.id)));
        if let (Some((live, key)), Some(tool_id)) = (&self.live, &self.tool_id) {
            live.record_parked_tool_end(
                *key,
                &AgentEvent::ToolEnd {
                    id: tool_id.clone(),
                    name: self.name,
                    result: result.clone(),
                    ok,
                },
            );
        }
        let mut v = self
            .background_tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = v.iter_mut().find(|t| t.id == self.id)
            && !entry.cancelled
        {
            entry.done = true;
            entry.result = Some(result);
            entry.finished_at = Some(std::time::SystemTime::now());
        }
    }
}

/// Keep `handle` — a tool call an interrupted turn cannot detach — running, and
/// track it until it finishes.
///
/// The turn that owned the call is already gone, so nothing is left to join it.
/// Its registry entry (labelled with the bare tool name: a wait-out has no
/// richer summary to give) keeps the call visible, and the watcher spawned here
/// settles that entry and releases the agent's [`hrdr_tools::ParkWaitOuts`]
/// count. The frontend that interrupted the turn awaits the count before it
/// launches the next turn, so a `write` or `edit` that is still running never
/// overlaps the model's next request. Its result is delivered like a parked
/// call's — the abort's dangling-call repair says the result is still coming.
fn wait_out_tool_call(
    spec: ParkSpec,
    handle: tokio::task::JoinHandle<TimedResult>,
    waitouts: Arc<hrdr_tools::ParkWaitOuts>,
) {
    // Same runtime rule as `park_tool_call`: with no runtime there is nobody to
    // track or settle the call, so kill it rather than leak an entry that can
    // never finish.
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        handle.abort();
        return;
    };
    let ParkSpec {
        label,
        tool_id,
        name,
        live,
        background_tasks,
        background_gate,
        ids,
        ..
    } = spec;
    let id = ids.next();
    {
        let mut v = background_tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if background_gate.is_closed() {
            handle.abort();
            return;
        }
        v.push(hrdr_tools::BackgroundTask {
            id,
            kind: hrdr_tools::BackgroundKind::Tool,
            tool_id: tool_id.clone(),
            label,
            started_at: Some(std::time::Instant::now()),
            ..Default::default()
        });
    }
    detach_from_turn(&live, tool_id.as_deref());
    let settle = ParkedSettle {
        id,
        tool_id,
        name,
        live,
        background_tasks,
    };
    // Counted before the watcher exists, so a `wait` that follows the abort
    // cannot read zero while this call is still live.
    waitouts.begin();
    runtime.spawn(async move {
        settle.finish(Some(parked_outcome(handle.await)));
        // Last, so a frontend woken by this sees the entry already settled.
        waitouts.end();
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// In Park mode the batch guard moves a still-running detachable call into
    /// the background registry instead of aborting it: the entry is pushed while
    /// it runs (visible, cancellable) and the collector settles it with its
    /// result once the call finishes.
    #[tokio::test]
    async fn the_batch_guard_parks_a_live_detachable_call() {
        let registry = Arc::new(Mutex::new(Vec::new()));
        let handle = tokio::spawn(async {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            (
                std::time::Duration::from_millis(50),
                Ok("the parked output".to_string()),
            )
        });
        let guard = ToolBatchGuard {
            tasks: vec![ToolCallTask {
                handle,
                park: Some(ParkSpec {
                    label: "shell: sleep 1".to_string(),
                    tool_id: Some("call_parked".to_string()),
                    name: "shell".to_string(),
                    live: None,
                    background_tasks: Arc::clone(&registry),
                    background_gate: Default::default(),
                    ids: hrdr_tools::SessionIds::new(),
                    detachable: true,
                    cancel: Arc::new(tokio::sync::Notify::new()),
                    shell_failure: Default::default(),
                    background_shell_failures: Default::default(),
                }),
            }],
            intent: Arc::new(AtomicU8::new(hrdr_tools::ParkIntent::Park.as_u8())),
            waitouts: Arc::new(hrdr_tools::ParkWaitOuts::default()),
        };
        drop(guard);

        // The entry is registered while the call is still running, so a
        // `task_cancel` (and the panel) can reach it before it finishes.
        let id = {
            let v = registry.lock().unwrap();
            assert_eq!(v.len(), 1, "the parked call was registered: {v:?}");
            let entry = &v[0];
            assert_eq!(entry.kind, hrdr_tools::BackgroundKind::Tool);
            assert_eq!(entry.tool_id.as_deref(), Some("call_parked"));
            assert_eq!(entry.label, "shell: sleep 1");
            assert!(!entry.done, "the entry starts out running: {entry:?}");
            assert!(entry.cancel_notify.is_some(), "a cancel reaches the call");
            entry.id
        };
        // The collector writes the result the model will be handed.
        let settled = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let done = {
                    let v = registry.lock().unwrap();
                    let entry = v.iter().find(|t| t.id == id).expect("still registered");
                    entry
                        .done
                        .then(|| (entry.result.clone(), entry.finished_at.is_some()))
                };
                if let Some(done) = done {
                    break done;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the parked call's result lands in the registry");
        assert_eq!(
            settled.0.as_deref(),
            Some("the parked output"),
            "the call's own output is the entry's result"
        );
        assert!(settled.1, "a finished entry carries its finish time");
    }

    /// A clear before the collector first runs leaves it no row to read and no
    /// notification to catch: the call is stopped all the same.
    #[tokio::test]
    async fn a_parked_call_cleared_before_its_collector_runs_is_aborted() {
        let registry = Arc::new(Mutex::new(Vec::new()));
        let handle = tokio::spawn(std::future::pending::<TimedResult>());
        let call = handle.abort_handle();
        let cancel = Arc::new(tokio::sync::Notify::new());
        let spec = ParkSpec {
            label: "call".to_string(),
            tool_id: None,
            name: "shell".to_string(),
            live: None,
            background_tasks: Arc::clone(&registry),
            background_gate: Default::default(),
            ids: hrdr_tools::SessionIds::new(),
            detachable: true,
            cancel: Arc::clone(&cancel),
            shell_failure: Default::default(),
            background_shell_failures: Default::default(),
        };

        // The collector cannot run before this test first yields.
        park_tool_call(spec, handle);
        cancel.notify_waiters();
        registry.lock().unwrap().clear();

        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            while !call.is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the call is aborted");
    }

    /// A list a stop closed takes no parked call: both kinds are aborted.
    #[tokio::test]
    async fn the_batch_guard_parks_nothing_into_a_closed_list() {
        let registry = Arc::new(Mutex::new(Vec::new()));
        let gate = hrdr_tools::BackgroundGate::default();
        gate.close();
        let call = |detachable| {
            let handle = tokio::spawn(std::future::pending::<TimedResult>());
            let abort = handle.abort_handle();
            let spec = ParkSpec {
                label: "call".to_string(),
                tool_id: None,
                name: "shell".to_string(),
                live: None,
                background_tasks: Arc::clone(&registry),
                background_gate: gate.clone(),
                ids: hrdr_tools::SessionIds::new(),
                detachable,
                cancel: Arc::new(tokio::sync::Notify::new()),
                shell_failure: Default::default(),
                background_shell_failures: Default::default(),
            };
            (
                ToolCallTask {
                    handle,
                    park: Some(spec),
                },
                abort,
            )
        };
        let (detachable, detachable_abort) = call(true);
        let (waited, waited_abort) = call(false);
        drop(ToolBatchGuard {
            tasks: vec![detachable, waited],
            intent: Arc::new(AtomicU8::new(hrdr_tools::ParkIntent::Park.as_u8())),
            waitouts: Arc::new(hrdr_tools::ParkWaitOuts::default()),
        });

        assert!(registry.lock().unwrap().is_empty());
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            while !(detachable_abort.is_finished() && waited_abort.is_finished()) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("both calls are aborted");
    }

    /// Kill aborting, and a call that never ran, are still aborts: the guard
    /// kills the task — its work never finishes — and the registry stays empty.
    #[tokio::test]
    async fn the_batch_guard_kills_when_parking_is_not_allowed() {
        let ran = || {
            let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let flag = Arc::clone(&ran);
            let handle = tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(80)).await;
                flag.store(true, Ordering::Release);
                (std::time::Duration::from_millis(80), Ok(String::new()))
            });
            (handle, ran)
        };
        let registry = Arc::new(Mutex::new(Vec::new()));
        let ids = hrdr_tools::SessionIds::new();
        let park_spec = |label: &str| ParkSpec {
            label: label.to_string(),
            tool_id: Some(label.to_string()),
            name: "shell".to_string(),
            live: None,
            background_tasks: Arc::clone(&registry),
            background_gate: Default::default(),
            ids: ids.clone(),
            detachable: true,
            cancel: Arc::new(tokio::sync::Notify::new()),
            shell_failure: Default::default(),
            background_shell_failures: Default::default(),
        };
        let (kill_mode, kill_ran) = ran();
        let (refused, refused_ran) = ran();

        // Kill mode: a detachable call is aborted like it always was.
        drop(ToolBatchGuard {
            tasks: vec![ToolCallTask {
                handle: kill_mode,
                park: Some(park_spec("kill mode")),
            }],
            intent: Arc::new(AtomicU8::new(hrdr_tools::ParkIntent::Kill.as_u8())),
            waitouts: Arc::new(hrdr_tools::ParkWaitOuts::default()),
        });
        // A refused call never ran, so it has no spec to take it out of the
        // abort with — still an abort.
        drop(ToolBatchGuard {
            tasks: vec![ToolCallTask {
                handle: refused,
                park: None,
            }],
            intent: Arc::new(AtomicU8::new(hrdr_tools::ParkIntent::Park.as_u8())),
            waitouts: Arc::new(hrdr_tools::ParkWaitOuts::default()),
        });

        // Well past both sleeps: a detached task would have set its flag by now.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(
            !kill_ran.load(Ordering::Acquire),
            "Kill mode aborts the task, it does not detach it"
        );
        assert!(
            !refused_ran.load(Ordering::Acquire),
            "a call with no spec is aborted even in Park mode"
        );
        assert!(
            registry.lock().unwrap().is_empty(),
            "nothing was parked, so the registry stays empty"
        );
    }

    /// Park mode with a tool that cannot detach: the call is **not** killed. It
    /// keeps running under its bare name, its entry settles with its result, and
    /// the agent's wait-out count is held until it does — that count is what the
    /// flush awaits before launching the next turn.
    #[tokio::test]
    async fn the_batch_guard_waits_out_a_non_detachable_call() {
        let registry = Arc::new(Mutex::new(Vec::new()));
        let waitouts = Arc::new(hrdr_tools::ParkWaitOuts::default());
        let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = Arc::clone(&ran);
        let handle = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(80)).await;
            flag.store(true, Ordering::Release);
            (
                std::time::Duration::from_millis(80),
                Ok("wrote it".to_string()),
            )
        });

        drop(ToolBatchGuard {
            tasks: vec![ToolCallTask {
                handle,
                park: Some(ParkSpec {
                    label: "write".to_string(),
                    tool_id: Some("call_write".to_string()),
                    name: "write".to_string(),
                    live: None,
                    background_tasks: Arc::clone(&registry),
                    background_gate: Default::default(),
                    ids: hrdr_tools::SessionIds::new(),
                    detachable: false,
                    cancel: Arc::new(tokio::sync::Notify::new()),
                    shell_failure: Default::default(),
                    background_shell_failures: Default::default(),
                }),
            }],
            intent: Arc::new(AtomicU8::new(hrdr_tools::ParkIntent::Park.as_u8())),
            waitouts: Arc::clone(&waitouts),
        });

        // The entry exists while the call runs, under the bare tool name, and
        // the wait-out count is held.
        let id = {
            let v = registry.lock().unwrap();
            assert_eq!(v.len(), 1, "the waited-out call is registered: {v:?}");
            assert_eq!(v[0].kind, hrdr_tools::BackgroundKind::Tool);
            assert_eq!(v[0].label, "write", "a wait-out has the minimal label");
            assert!(!v[0].done);
            v[0].id
        };
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), waitouts.wait())
                .await
                .is_err(),
            "the flush waits for this call"
        );

        tokio::time::timeout(std::time::Duration::from_secs(5), waitouts.wait())
            .await
            .expect("the call's completion releases the wait");
        assert!(
            ran.load(Ordering::Acquire),
            "the call ran to completion instead of being killed"
        );
        let v = registry.lock().unwrap();
        let entry = v.iter().find(|t| t.id == id).expect("still registered");
        assert!(entry.done);
        assert_eq!(
            entry.result.as_deref(),
            Some("wrote it"),
            "its result is kept, like a parked call's"
        );
        assert!(
            entry.cancel_notify.is_none(),
            "nothing can cancel a wait-out"
        );
    }
}
