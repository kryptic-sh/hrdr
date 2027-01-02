//! Running a batch of tool calls and recording each result.

use super::park::{
    ParkSpec,
    TimedResult,
    ToolBatchGuard,
    ToolCallTask,
};
use super::repeat::RepeatGuard;
use super::*;

/// Capacity of the per-tool and shared live-output channels used to forward
/// [`ToolContext::stream`](hrdr_tools::ToolContext::stream) chunks to the UI
/// (see `run_tool_batch`). This is advisory progress output, not the
/// authoritative tool result, so both channels are bounded rather than
/// unbounded: a tool that emits output faster than the UI drains it (e.g. a
/// shell command printing millions of lines) must never queue without limit.
/// The cap is generous for a normal burst — far more than a screen's worth
/// — while keeping the per-in-flight-tool buffer small and fixed; anything past
/// the cap is dropped (`try_send` returns `Full`), never queued or blocked on.
///
/// This bounds the two channels this pipeline owns (`ctx.stream` and the shared
/// forwarder), which fully defeats a synchronous emit tight-loop. The hop past
/// them is the frontend's: the TUI's `EventSender` feeds a bounded channel and
/// coalesces streaming deltas into its backlog tail, so a flood grows that
/// backlog by events, not by output.
const UI_STREAM_CAP: usize = 1024;

/// How long a finished tool batch waits for its live-output forwarders to close
/// before dropping what they still hold (see `run_tool_batch`). They close as
/// soon as every tool's context is dropped, so this is reached only if a tool
/// detaches a clone of its stream — a bug the batch's `debug_assert` reports.
const STREAM_DRAIN_GRACE: std::time::Duration = std::time::Duration::from_secs(1);

/// Render a tool's error for the model: the full `anyhow` context chain, not
/// just the outermost frame.
///
/// `{e}` prints only the last `.context(...)`, which is the summary a *human*
/// wants and the opposite of what the model needs — "invalid edit args" without
/// "missing field `old_string`" gives it nothing to correct. `{e:#}` appends
/// each source, `outer: inner: root`.
pub(crate) fn tool_error_text(e: &anyhow::Error) -> String {
    format!("Error: {e:#}")
}

impl Agent {
    /// Emit the `ToolEnd` event and push the tool-result message for a
    /// completed call (shared by the sequential and concurrent paths). Feeds
    /// the repeat breaker, appending its nudge to a repeated call — failing or
    /// succeeding.
    fn finish_tool_call<F: FnMut(AgentEvent)>(
        &mut self,
        call: &hrdr_llm::ToolCall,
        elapsed: std::time::Duration,
        result: Result<String>,
        shell_failure: bool,
        repeat: &mut RepeatGuard,
        on_event: &mut F,
    ) {
        let (ok, mut body) = match result {
            Ok(s) => (true, s),
            Err(e) => (false, tool_error_text(&e)),
        };
        let repeatable = self.tools.is_repeatable(&call.function.name);
        if let Some(nudge) = repeat.record(
            &call.function.name,
            &call.function.arguments,
            ok,
            repeatable,
        ) {
            body.push_str(&nudge);
        }
        // Record the call's wall-clock cost for the MODEL, appended after
        // (outside) any untrusted-content wrapper the tool added — trusted
        // harness metadata, present on failures too. Kept out of the ToolEnd
        // display event below: `(took 0ms)` on every instant tool is just noise
        // in the transcript, and the model is what asked for the timing.
        //
        // The mutation result is handed to the model in full: the diff is how
        // it verifies its own edit landed as intended and repairs what it did
        // wrong.
        let shell_note = self
            .shell_failure_note
            .on_tool_result(&call.function.name, shell_failure)
            .unwrap_or_default();
        let recorded = format!("{body}{shell_note}\n\n(took {})", format_duration(elapsed));
        on_event(AgentEvent::ToolEnd {
            id: call.id.clone(),
            name: call.function.name.clone(),
            result: body, // moved, not cloned
            ok,
        });
        // A todo tool changed the shared list; emit the whole new list so every
        // listener — including this agent's own event log — records the update.
        if matches!(call.function.name.as_str(), "todo_create" | "todo_update") {
            let todos = self
                .ctx
                .todos
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            on_event(AgentEvent::TodoUpdated(todos));
        }
        let mut message = ChatMessage::tool_result(call.id.clone(), recorded);
        message.shrink_to_fit();
        Arc::make_mut(&mut self.messages).push(message);
    }

    /// Run a batch of tool calls, forwarding each call's streamed output as
    /// `ToolOutput` events (attributed by call id) while they run. A read-only
    /// run executes concurrently; a lone mutating call is a one-element batch.
    /// Results are emitted and recorded in call order.
    ///
    /// Each call runs as its own spawned task — so CPU-bound tools run in
    /// parallel across workers instead of serializing inside this turn task —
    /// and is joined through a [`ToolBatchGuard`], which owns two behaviors:
    ///
    /// - **Panic containment**: a panicking tool no longer unwinds this task,
    ///   because `spawn` captures the panic into the handle. It is resumed
    ///   after the join (see the body) so the turn task's `catch_unwind` still
    ///   records the `panicked` outcome and closes the open tool calls.
    /// - **Cancellation**: on a cancelled turn the guard's `Drop` aborts every
    ///   in-flight handle, dropping the tool futures (and killing shell
    ///   children via `kill_on_drop`) instead of silently detaching them.
    pub(super) async fn run_tool_batch<F: FnMut(AgentEvent)>(
        &mut self,
        batch: &[hrdr_llm::ToolCall],
        repeat: &mut RepeatGuard,
        on_event: &mut F,
    ) {
        // One shared (id, chunk) channel; each call gets a private sink whose
        // chunks a forwarder task tags with the call id.
        //
        // Both channels are bounded — this is advisory live-progress output,
        // not the tool result, so a producer that outruns the UI consumer
        // (e.g. a shell command emitting millions of lines) must never queue
        // unboundedly. UI_STREAM_CAP buffers a normal burst; past that,
        // `ctx.emit`'s `try_send` (see `ToolContext::emit`) drops lines
        // rather than blocking the tool, and the forwarder below does the
        // same into `shared_tx` — dropping at either stage just means the UI
        // sees gaps in the live stream, never the model or the tool result.
        let (shared_tx, mut shared_rx) =
            tokio::sync::mpsc::channel::<(String, String)>(UI_STREAM_CAP);
        let mut tasks = Vec::with_capacity(batch.len());
        let mut call_failures = Vec::with_capacity(batch.len());
        for call in batch {
            // Record the arguments the call will RUN with, not the ones it was
            // typed with: every optional value the tool falls back to is frozen in
            // here, so a session read back after a default changes still describes
            // what actually happened. Unparseable arguments are passed through —
            // the tool is about to reject them, and the record should show what it
            // was given.
            // Parse once; the recorded form borrows the result and the spawned task
            // consumes it — no second parse, no clone of the raw string for the future.
            // Empty arguments still record as the raw string (a parse of `""` fails,
            // exactly as before) and execute as `{}` via `args_are_empty` below.
            let raw_args = &call.function.arguments;
            let parsed: Result<serde_json::Value, serde_json::Error> =
                serde_json::from_str(raw_args);
            let args_are_empty = raw_args.trim().is_empty();
            let recorded = parsed
                .as_ref()
                .ok()
                .and_then(|p| {
                    let tool = self.tools.get(&call.function.name)?;
                    serde_json::to_string(&tool.recorded_args(p, &self.ctx)).ok()
                })
                .unwrap_or_else(|| raw_args.clone());
            on_event(AgentEvent::ToolStart {
                id: call.id.clone(),
                name: call.function.name.clone(),
                args: recorded,
            });
            let (tx, mut rx) = tokio::sync::mpsc::channel::<String>(UI_STREAM_CAP);
            let fwd_tx = shared_tx.clone();
            let fwd_id = call.id.clone();
            tokio::spawn(async move {
                while let Some(chunk) = rx.recv().await {
                    let _ = fwd_tx.try_send((fwd_id.clone(), chunk));
                }
            });
            let mut ctx = self.ctx.clone();
            ctx.stream = Some(tx);
            // Each concurrent call gets its own shell-failure slot, so the
            // agent reads the failure of THIS call and never another's.
            ctx.shell_failure = Default::default();
            let call_shell_failure = Arc::clone(&ctx.shell_failure);
            // So a `task` call can tag the background entry it spawns with the
            // transcript entry it came from.
            ctx.call_id = Some(call.id.clone());
            let name = call.function.name.clone();
            // Cheap clone (Arc-backed registry) so the futures don't borrow
            // `self` — results are recorded with `&mut self` right after.
            let tools = self.tools.clone();
            let hooks = Arc::clone(&self.event_hooks);
            // What the guard needs to take this call out of the abort if the
            // turn is interrupted while it runs. A refused call never runs, so
            // it has nothing to take back; every other call carries a spec —
            // a detachable tool's is parked (with the tool's own label), and a
            // tool that cannot detach is waited out under its bare name.
            let refused = repeat.refusal(&name, raw_args);
            let park = if refused.is_some() {
                None
            } else {
                let tool = self.tools.get(&name);
                let detachable = tool.is_some_and(|tool| tool.detachable());
                let label = match tool {
                    Some(tool) if detachable => tool.background_label(
                        parsed.as_ref().unwrap_or(&serde_json::Value::Null),
                        self.ctx.unix_style_paths,
                    ),
                    _ => name.clone(),
                };
                Some(ParkSpec {
                    label,
                    tool_id: ctx.call_id.clone(),
                    name: name.clone(),
                    live: self.live_home.clone(),
                    background_tasks: Arc::clone(&ctx.background_tasks),
                    background_gate: ctx.background_gate.clone(),
                    ids: ctx.ids.clone(),
                    detachable,
                    cancel: Arc::new(tokio::sync::Notify::new()),
                    shell_failure: Arc::clone(&call_shell_failure),
                    background_shell_failures: Arc::clone(&ctx.background_shell_failures),
                })
            };
            // A refused call (repeat breaker) resolves immediately instead of
            // executing; boxing keeps the join order == call order.
            let fut: std::pin::Pin<Box<dyn std::future::Future<Output = TimedResult> + Send>> =
                match refused {
                    // A refused call never ran, so its cost is zero.
                    Some(msg) => {
                        Box::pin(
                            async move { (std::time::Duration::ZERO, Err(anyhow::anyhow!(msg))) },
                        )
                    }
                    None => Box::pin(async move {
                        let start = std::time::Instant::now();
                        let res: Result<String> = async move {
                            let args = if args_are_empty {
                                serde_json::json!({})
                            } else {
                                match parsed {
                                    Ok(v) => v,
                                    Err(e) => {
                                        return Err(anyhow::anyhow!(
                                            "invalid tool arguments JSON: {e}"
                                        ));
                                    }
                                }
                            };
                            // `pre_tool` hooks can veto the call (exit 2) and
                            // fail closed on timeout, spawn failure, or crash:
                            // the model sees the hook's reason as the tool error.
                            if hooks
                                .iter()
                                .any(|h| h.event == hrdr_tools::HookEvent::PreTool)
                            {
                                let payload = serde_json::json!({
                                    "event": "pre_tool",
                                    "tool": name,
                                    "args": args,
                                    "cwd": ctx.cwd.display().to_string(),
                                });
                                let out = hrdr_tools::run_event_hooks(
                                    &hooks,
                                    hrdr_tools::HookEvent::PreTool,
                                    Some(&name),
                                    &payload,
                                    &ctx.cwd,
                                )
                                .await;
                                if let Some(reason) = out.block {
                                    return Err(anyhow::anyhow!(
                                        "blocked by pre_tool hook: {reason}"
                                    ));
                                }
                                for note in out.notes {
                                    ctx.emit(format!("{note}\n"));
                                }
                            }
                            let mut res = tools.execute(&name, args.clone(), &ctx).await;
                            // `post_tool` hooks see the (bounded) result; their
                            // complaints ride back to the model with it.
                            if hooks
                                .iter()
                                .any(|h| h.event == hrdr_tools::HookEvent::PostTool)
                            {
                                let (ok, result_text) = match &res {
                                    Ok(r) => (true, hrdr_tools::truncate_inline(r, 30_000)),
                                    Err(e) => (false, e.to_string()),
                                };
                                let payload = serde_json::json!({
                                    "event": "post_tool",
                                    "tool": name,
                                    "args": args,
                                    "ok": ok,
                                    "result": result_text,
                                    "cwd": ctx.cwd.display().to_string(),
                                });
                                let out = hrdr_tools::run_event_hooks(
                                    &hooks,
                                    hrdr_tools::HookEvent::PostTool,
                                    Some(&name),
                                    &payload,
                                    &ctx.cwd,
                                )
                                .await;
                                let notes: Vec<String> =
                                    out.notes.into_iter().chain(out.block).collect();
                                if !notes.is_empty() {
                                    let joined = notes.join("\n");
                                    res = match res {
                                        Ok(r) => Ok(format!("{r}\n{joined}")),
                                        Err(e) => Err(anyhow::anyhow!("{e}\n{joined}")),
                                    };
                                }
                            }
                            res
                        }
                        .await;
                        (start.elapsed(), res)
                    }),
                };
            // Each call runs as its own task, so a CPU-bound tool executes on a
            // worker thread of its own instead of blocking this turn task's
            // turn. The handle keeps join order == call order.
            let handle = tokio::spawn(fut);
            tasks.push(ToolCallTask { handle, park });
            call_failures.push(call_shell_failure);
        }
        drop(shared_tx); // forwarders hold the remaining senders

        // The spawned tasks are awaited through `&mut` handles, so `joined`
        // borrows the guard's tasks: on unwind — the `resume_unwind` below or the
        // whole turn task being aborted (Esc-Esc) — `joined` drops first,
        // releasing the borrow, and the guard's `Drop` then deals with every
        // in-flight handle: abort it (dropping the tool future, so a shell tool's
        // `kill_on_drop` kills the child) or park it (see `ToolBatchGuard`).
        let mut guard = ToolBatchGuard {
            tasks,
            intent: Arc::clone(&self.ctx.park_intent),
            waitouts: Arc::clone(&self.ctx.park_waitouts),
        };
        let joined =
            futures_util::future::join_all(guard.tasks.iter_mut().map(|task| &mut task.handle));
        tokio::pin!(joined);
        let joined_results = loop {
            tokio::select! {
                r = &mut joined => break r,
                Some((id, chunk)) = shared_rx.recv() => {
                    on_event(AgentEvent::ToolOutput { id, chunk });
                }
            }
        };
        // Drain until the forwarders close, not just what is already queued: a
        // forwarder still holds whatever its tool emitted right before
        // returning, and it moves only a scheduler budget's worth of chunks
        // before yielding — a fast command's tail would otherwise be lost. The
        // channel closes once every tool's context is dropped; the grace bounds
        // the wait should a tool ever detach a clone of its stream (background
        // `shell` commands clear theirs for exactly this reason).
        let closed = tokio::time::timeout(STREAM_DRAIN_GRACE, async {
            while let Some((id, chunk)) = shared_rx.recv().await {
                on_event(AgentEvent::ToolOutput { id, chunk });
            }
        })
        .await
        .is_ok();
        debug_assert!(
            closed,
            "a tool kept a clone of its live-output stream past its own run"
        );
        // A panicking tool no longer unwinds the turn task directly: `spawn`
        // captures the panic into the handle, and `join_all` hands it back as a
        // `JoinError`. Resume it here so it propagates exactly as before —
        // through `Agent::run` to the turn task's `catch_unwind`, which records
        // `TurnOutcome { panicked: true }` and closes the open tool calls. A
        // cancelled handle is defensive only (nothing in this scope aborts an
        // individual task): surface it as a normal tool error.
        let results: Vec<TimedResult> = joined_results
            .into_iter()
            .map(|r| match r {
                Ok(r) => r,
                Err(e) if e.is_panic() => {
                    // A panicking sibling kills the whole batch, and the guard's
                    // `Drop` runs during the unwind below: parking anything on
                    // this path would leak work out of a turn that just died, so
                    // it is kill-only however the frontend left the intent.
                    self.ctx
                        .park_intent
                        .store(hrdr_tools::ParkIntent::Kill.as_u8(), Ordering::Release);
                    std::panic::resume_unwind(e.into_panic())
                }
                Err(e) => (
                    std::time::Duration::ZERO,
                    Err(anyhow::anyhow!("tool task cancelled: {e}")),
                ),
            })
            .collect();
        for ((call, (elapsed, result)), shell_failure) in
            batch.iter().zip(results).zip(call_failures)
        {
            let shell_failure = shell_failure.load(Ordering::Acquire);
            self.finish_tool_call(call, elapsed, result, shell_failure, repeat, on_event);
        }
    }
}

#[cfg(test)]
mod tests {
    /// A tool's error reaches the model with its **whole** context chain, not
    /// just the outermost frame. `anyhow`'s default `Display` prints only the
    /// last `.context(...)`, so `serde_json::from_value(..).context("invalid
    /// write args")` would tell the model "invalid write args" and hide the one
    /// fact it needs — *which field* was missing.
    #[test]
    fn a_tool_error_carries_its_whole_context_chain() {
        let root = anyhow::anyhow!("missing field `path` at line 1 column 12");
        let err = root.context("invalid write args");

        // What the model used to be told.
        assert_eq!(format!("{err}"), "invalid write args");
        // What it is told now: the cause is spelled out.
        let shown = format!("{err:#}");
        assert!(shown.contains("invalid write args"), "{shown}");
        assert!(shown.contains("missing field `path`"), "{shown}");

        // And that is exactly what `record_tool_result` formats.
        assert_eq!(super::tool_error_text(&err), format!("Error: {shown}"));
    }
}
