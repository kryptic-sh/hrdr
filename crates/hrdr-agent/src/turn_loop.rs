//! The round loop of [`Agent::run`]: its nudges and budget warnings, usage
//! recording and turn-end cleanup. The rest of a turn is in the child modules.

use super::*;
use std::sync::atomic::Ordering;

mod acp;
mod deliver;
mod history;
mod park;
mod repeat;
mod request;
mod tools;

use history::{
    INTERRUPTED_TOOL_RESULT,
    UNPARSED_TOOL_CALL_NOTICE,
    ensure_assistant_has_content,
    looks_like_unparsed_tool_call,
};
pub(crate) use history::{
    repair_dangling_tool_calls,
    repair_dangling_tool_calls_with_reason,
};
use repeat::RepeatGuard;
pub(crate) use request::drain_stream;
use request::{
    Drained,
    RequestHistory,
};
#[cfg(test)]
pub(crate) use tools::tool_error_text;

/// With this many tool rounds left in a turn, the model is told to wrap up
/// (appended to the last tool result of that round).
const WRAP_UP_WARNING_ROUNDS: usize = 3;

/// What the harness tells the model when the tool-round budget runs out, ahead
/// of the final round that is sent with no tools.
pub(crate) const WRAP_UP_PROMPT: &str = "[The tool-call budget for this turn is exhausted. Do      not request more tool calls. Summarize what you accomplished and what remains to be done.]";

/// Fraction of the tool-round budget after which the model gets one *soft*
/// warning — numerator over [`CHECKPOINT_WARNING_DEN`].
///
/// [`WRAP_UP_WARNING_ROUNDS`] is far too late to act on: three rounds is enough
/// to write a summary, not to commit half-finished work and re-plan the rest.
/// Transcripts show the hard stop landing mid-plan with no warning at all — an
/// autonomous run died roughly a quarter of the way through its list, leaving
/// uncommitted edits and nothing sequenced. At 80% there is still real budget
/// left to checkpoint with.
const CHECKPOINT_WARNING_NUM: usize = 4;
const CHECKPOINT_WARNING_DEN: usize = 5;

/// The round after which the soft checkpoint warning fires, or `None` when the
/// budget is too small for it to be worth anything (the 80% mark lands on the
/// last round, where [`WRAP_UP_WARNING_ROUNDS`] already speaks).
pub(crate) fn checkpoint_warning_round(max_steps: usize) -> Option<usize> {
    let at = (max_steps * CHECKPOINT_WARNING_NUM).div_ceil(CHECKPOINT_WARNING_DEN);
    (at >= 1 && at < max_steps).then_some(at)
}

/// Minimum budget worth a pacing reminder: budgets of 1-3 are too short for
/// either note, and budgets of 4-5 already get the three-rounds-left wrap-up
/// note (which only fires at `remaining == 3`).
const PACING_NUDGE_MIN_STEPS: usize = 6;
/// Warn no later than this many rounds before the cap for small budgets.
const PACING_NUDGE_REMAINING: usize = 5;

/// The round after which the one-per-turn pacing nudge fires, or `None` when
/// the budget is too small to be worth one. The earlier of the 75% mark and
/// `PACING_NUDGE_REMAINING` rounds before the cap, guaranteeing at least that
/// many rounds remain and never landing on or inside the wrap-up note's window.
pub(crate) fn pacing_nudge_round(max_steps: usize) -> Option<usize> {
    if max_steps < PACING_NUDGE_MIN_STEPS {
        return None;
    }
    // ceil(3 * max_steps / 4) without overflow: max_steps - floor(max_steps / 4)
    let at_three_quarters = max_steps - max_steps / 4;
    let by_remaining = max_steps.saturating_sub(PACING_NUDGE_REMAINING);
    let at = at_three_quarters.min(by_remaining);
    // Never land on or inside the wrap-up note's "remaining == 3" window.
    (at >= 1 && max_steps - at > WRAP_UP_WARNING_ROUNDS).then_some(at)
}

/// The pacing reminder text pushed after the round [`pacing_nudge_round`]
/// names: how many tool rounds are left and what to spend them on.
pub(crate) fn pacing_nudge_text(used: usize, max_steps: usize) -> String {
    let remaining = max_steps - used;
    format!(
        "[Pacing reminder: {remaining} of {max_steps} tool rounds remain this turn \
         ({used} used). Prioritize finishing the edits you have started, then formatting, \
         then verification, before starting another exploratory sweep. The turn ends at \
         {max_steps} unless a new user message resets the count.]"
    )
}

/// Error classification lives in hrdr-llm, next to the [`hrdr_llm::ChatError`]
/// it reads — the agent decides what to *do* about a failure ("compact and
/// retry", "give up on this round"), not what the failure *is*. `is_transient`
/// and `retry_after_hint` moved with it and are now read only by
/// [`hrdr_llm::RetryBudget`]; overflow is the one classification the agent still
/// acts on itself, so it is re-exported here where its call sites already
/// spell it `crate::is_context_overflow`.
pub(crate) use hrdr_llm::is_context_overflow;

/// Render the not-yet-`completed`/`cancelled` TODO items as `#id [ ] content` /
/// `#id [~] content` lines, one per item — the id the todo tools render
/// (`render_todos` in `hrdr-tools::tools::todo`) so `todo_update` can name each
/// one, minus the completed/cancelled items, since those are exactly what a
/// turn-end nudge needs to call out.
pub(crate) fn render_unfinished_todos(todos: &[TodoItem]) -> String {
    todos
        .iter()
        .filter(|t| t.is_unfinished())
        .map(|t| {
            let mark = if t.status.as_str() == "in_progress" {
                "~"
            } else {
                " "
            };
            format!("#{} [{mark}] {}", t.id, t.content)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Render the goal for the goal reminders (turn-end and mid-turn) as an
/// `○ content` line: the goal counterpart of [`render_unfinished_todos`].
fn render_pending_goal(goal: &Goal) -> String {
    format!("○ {}", goal.content)
}

/// Whether a mid-turn goal reminder is due.
///
/// `None` and `Some(Duration::ZERO)` both mean never — a zero timeout disables
/// the reminder. Otherwise one is due once `timeout` has elapsed since `last`
/// (the turn's start, or the previous reminder).
pub(crate) fn goal_nudge_due(
    last: std::time::Instant,
    now: std::time::Instant,
    timeout: Option<std::time::Duration>,
) -> bool {
    nudge_due(last, now, timeout)
}

/// Whether a timed nudge is due after `timeout` has elapsed since `last`.
/// `None` and `Some(Duration::ZERO)` both mean disabled, never due.
pub(crate) fn nudge_due(
    last: std::time::Instant,
    now: std::time::Instant,
    timeout: Option<std::time::Duration>,
) -> bool {
    timeout.is_some_and(|timeout| !timeout.is_zero() && now.duration_since(last) >= timeout)
}

/// What the mid-turn memory reminder says: a long turn is a chance to write
/// down what the model learned. Soft wording on purpose — the pre-compaction
/// reminder carries the hard deadline and its own text.
pub(crate) fn memory_nudge() -> String {
    format!(
        "[Memory reminder while this turn is still running. Save {}",
        MEMORY_NUDGE_TAIL
    )
}

/// The body of the mid-turn memory reminder: durable facts only, and nothing
/// the repo, git history or `AGENTS.md` already records.
const MEMORY_NUDGE_TAIL: &str = "anything durable you learned with `memory_write` now — user \
preferences, corrections, decisions, gotchas — and nothing the repo, git history or \
AGENTS.md already records.]";

/// The notice emitted for the mid-turn memory reminder, in the same shape as
/// the mid-turn goal reminder's.
pub(crate) const MEMORY_NUDGE_NOTICE: &str = "mid-turn memory reminder sent — saving durable facts";

/// Human-readable elapsed time, magnitude-relative: the two largest adjacent
/// units — hours+minutes, minutes+seconds, or seconds+milliseconds — or just
/// milliseconds under one second. Examples: `53ms`, `5s 12ms`, `1m 31s`,
/// `1h 32m`. The coarse unit gives the magnitude; the finer one keeps
/// precision without a wall of units.
pub(crate) fn format_duration(d: std::time::Duration) -> String {
    let ms = d.as_millis();
    if ms >= 3_600_000 {
        format!("{}h {}m", ms / 3_600_000, (ms % 3_600_000) / 60_000)
    } else if ms >= 60_000 {
        format!("{}m {}s", ms / 60_000, (ms % 60_000) / 1_000)
    } else if ms >= 1_000 {
        format!("{}s {}ms", ms / 1_000, ms % 1_000)
    } else {
        format!("{ms}ms")
    }
}

impl Agent {
    /// Reset the abort intent to [`hrdr_tools::ParkIntent::Kill`].
    ///
    /// Parking is a one-shot instruction for the abort that follows the
    /// frontend's store, so every turn starts kill-only: a `Park` left behind
    /// would otherwise turn a later Esc-Esc into a detach.
    fn reset_park_intent(&self) {
        self.ctx
            .park_intent
            .store(hrdr_tools::ParkIntent::Kill.as_u8(), Ordering::Release);
    }

    /// Why this agent's last completed turn ended. Reset to
    /// [`TurnEndReason::Completed`] when a turn starts, so read it after
    /// [`Agent::run`] returns `Ok`.
    pub fn last_turn_end(&self) -> TurnEndReason {
        self.last_turn_end
    }

    /// Run one user turn to completion, emitting events as it goes. `mailbox` is
    /// the agent's incoming queue; a sender can push to it mid-turn (see
    /// [`Mailbox`]). Pass a fresh [`Mailbox::new`] when there's no interactive
    /// steering.
    pub async fn run<F>(&mut self, mailbox: Arc<Mailbox>, mut on_event: F) -> Result<()>
    where
        F: FnMut(crate::StampedEvent),
    {
        // Stamp every canonical event once, where the turn produces it, so the
        // record, durable transcript and frontends all see the same sequence.
        let stamp = Arc::clone(&self.stamp);
        let mut emit = move |ev: AgentEvent| on_event(stamp.stamp(ev));
        self.last_turn_end = TurnEndReason::Completed;
        // Every turn restarts the shell-failure reminder count, so each turn's
        // first failing `shell` results get the note.
        self.shell_failure_note
            .begin_turn(&self.tools, self.delegated);
        // Every turn starts kill-only: the intent is a one-shot instruction for
        // the abort that follows a frontend's store, never a standing mode.
        self.reset_park_intent();
        // Anything raised when there was no turn to carry it — the model pre-flight,
        // at construction or on a switch — is said before the turn it might explain.
        for notice in self.take_pending_notices() {
            emit(AgentEvent::Notice(notice));
        }
        // A previous turn interrupted mid tool-call can leave the history ending
        // with an assistant `tool_calls` message whose results are missing —
        // strict servers reject that. Backfill stubs before the new user turn.
        repair_dangling_tool_calls_with_reason(
            Arc::make_mut(&mut self.messages),
            INTERRUPTED_TOOL_RESULT,
            Some(&self.ctx.background_tasks),
        );
        // Drain the turn opener from the mailbox — the same queue a mid-turn
        // steer lands on. A normal turn has one waiting (the caller enqueued
        // it); an opener-less turn — nothing queued — exists only to hand the
        // agent something already in its history (a hidden prompt, a landed
        // background result), so it skips delivery and proceeds straight to the
        // loop.
        let prompt_start = self.messages.len();
        let opening = mailbox.take_oldest(|envelope| !envelope.is_peer_control());
        if let Some(opening) = opening {
            self.deliver_user_message(opening, /*opening*/ true, &mut emit)
                .await?;
        }
        if let Some(spec) = self.resolved.acp().cloned() {
            return self.run_acp_turn(&spec, prompt_start, &mut emit).await;
        }
        let defs = self.tools.defs();
        // The tool surface is part of the prompt on every round, so the no-usage
        // token fallback has to count it. Estimated once here, alongside the defs
        // it measures: the registry is fixed for the turn (a `/reload` builds the
        // next turn's defs afresh), and re-serializing every schema each round
        // would be pure waste.
        let tool_tokens = estimate_tokens_in_tools(&defs);
        // Allow one automatic compaction per turn when the context overflows.
        let mut overflow_compacted = false;
        // Anti-loop breaker for verbatim retries — failing (refused) or
        // succeeding-but-going-nowhere (nudged).
        let mut repeat = RepeatGuard::default();
        // At most one turn-end nudge (see below) per turn — a genuinely blocked
        // or deferring model must still be able to stop.
        let mut nudged_this_turn = false;
        // The wall-clock timer behind the mid-turn goal reminder. Starting it
        // here means a turn shorter than the timeout never nudges, and it is
        // reset only when a reminder is actually sent.
        let mut last_goal_nudge = std::time::Instant::now();
        // The same wall-clock timer for the mid-turn memory reminder: started
        // with the turn, reset when any memory nudge is sent (this reminder or
        // the pre-compaction one).
        let mut last_memory_nudge = std::time::Instant::now();
        // One soft checkpoint warning per turn at 80% of the round budget.
        let mut checkpoint_warned = false;
        // One pacing reminder per turn, after the round the pacing helper names.
        let mut pacing_nudged = false;

        let mut step = 0usize;
        while step < self.max_steps {
            // Deliver any steering messages submitted since the last request — a
            // mid-turn correction reaches the model after the current tool round.
            // A steer is the user piling on more work: reset the round budget so
            // the model gets a fresh `max_steps` of tool rounds to take it on,
            // instead of running out mid-way. `step` counts 1-based from here,
            // so the round that follows a reset reads as round 1 of the fresh
            // budget.
            if self.drain_steering(&mailbox, &mut emit).await {
                step = 0;
            }
            step += 1;
            // Fold in any detached background sub-agent results that have landed.
            self.drain_background(&mut emit).await;
            // A long tool-calling turn never reaches the turn-end goal nudge, so
            // remind the model on a wall-clock cadence instead: same delivery
            // channel, but the round budget is left alone. Skipped in the
            // wrap-up tail, where the wrap-up warning already speaks.
            if self.max_steps.saturating_sub(step) > WRAP_UP_WARNING_ROUNDS {
                let timeout = self
                    .goal_nudge_timeout_secs
                    .map(std::time::Duration::from_secs);
                if let Some(pending) = self.active_goal()
                    && goal_nudge_due(last_goal_nudge, std::time::Instant::now(), timeout)
                {
                    last_goal_nudge = std::time::Instant::now();
                    emit(AgentEvent::Notice(
                        "mid-turn goal reminder sent — the goal is still active".to_string(),
                    ));
                    self.push_user_message(
                        format!(
                            "[Goal reminder while this turn is still running. This goal is not \
                             yet achieved:\n{}\nGive a two-sentence terse progress update — \
                             where you are and what is left — then keep working toward it, \
                             pause it with `goal_pause` if you are setting it aside, or clear \
                             it with `goal_clear` (with a `reason`) if you consider it already \
                             achieved or abandoned.]",
                            render_pending_goal(&pending)
                        ),
                        MessageOrigin::Nudge,
                    );
                }
            }
            // Compact before the next request if this agent manages its own
            // context and is close to filling it (a small local model reading a
            // lot of files gets there fast). The only answer to a filling context:
            // tool-output pruning used to get first shot at it and was removed,
            // because it invalidated the prompt cache each time it fired, could
            // fire repeatedly, and still ended here.
            //
            // It also sends the pre-compaction memory nudge whose return says
            // so; a memory nudge resets the mid-turn memory timer below.
            if self.maybe_self_compact(tool_tokens, &mut emit).await {
                last_memory_nudge = std::time::Instant::now();
            }
            // A long tool-calling turn is also a long stretch without the model
            // revisiting what it learned: remind it on the same wall-clock
            // cadence as the goal reminder to save durable facts with
            // `memory_write`. Skipped in the wrap-up tail, where the wrap-up
            // warning already speaks, and for an agent without that tool.
            if self.has_memory_write()
                && self.max_steps.saturating_sub(step) > WRAP_UP_WARNING_ROUNDS
            {
                let timeout = self
                    .memory_nudge_timeout_secs
                    .map(std::time::Duration::from_secs);
                if nudge_due(last_memory_nudge, std::time::Instant::now(), timeout) {
                    last_memory_nudge = std::time::Instant::now();
                    emit(AgentEvent::Notice(MEMORY_NUDGE_NOTICE.to_string()));
                    self.push_user_message(memory_nudge(), MessageOrigin::Nudge);
                }
            }
            // Cost budget: stop before issuing another model call once the
            // session's estimated spend (incl. sub-agents) reaches the cap.
            self.budget_preflight().await?;
            // Stream one assistant turn, accumulating text + tool calls. The
            // connect is retried on transient errors and auto-compacted once on
            // a context-length overflow. Mid-stream failures are retried too
            // (history is unchanged at that point, so re-requesting is safe).
            let Drained { acc, decode } = self
                .connect_and_drain(
                    &defs,
                    RequestHistory::Canonical,
                    &mut overflow_compacted,
                    &mut emit,
                )
                .await?;
            if let Some(warning) = hrdr_llm::take_client_warning() {
                emit(AgentEvent::Notice(warning.render(|path| {
                    hrdr_tools::display_path(path, self.ctx.unix_style_paths)
                })));
            }
            // The sandbox's own degradation channel: a shell command that ran
            // with less OS confinement than its mode promised says so here,
            // once per agent, through the same event the frontends already
            // render. The channel is this agent's own — a sibling's degradation
            // is a sibling's news, and draining a shared queue told whichever
            // session got here first.
            while let Some(warning) = self.ctx.sandbox_notices.take() {
                emit(AgentEvent::Notice(warning));
            }

            // Emit usage for the status bar + auto-compaction. Prefer the
            // server's reported counts; when it doesn't send any (e.g. a server
            // that ignores `stream_options.include_usage`), fall back to a rough
            // estimate so the context bar and compaction still work — an estimate
            // beats a stale/zero reading, and the overflow-retry path covers any
            // under-estimate.
            let spend = self.account_usage(&acc, tool_tokens).await;
            let reasoning_tokens = acc.usage.as_ref().and_then(|u| u.reasoning_tokens());
            self.last_prompt_tokens = Some(spend.prompt_tokens);
            self.record_usage_ledger(
                spend.prompt_tokens,
                spend.completion_tokens,
                spend.cached_prompt_tokens,
                spend.cache_creation_tokens,
                reasoning_tokens,
                spend.cost_usd,
            );
            emit(AgentEvent::Usage {
                prompt_tokens: spend.prompt_tokens,
                completion_tokens: spend.completion_tokens,
                decode_ms: decode.as_millis().min(u32::MAX as u128) as u32,
                cached_prompt_tokens: spend.cached_prompt_tokens,
                cache_creation_tokens: spend.cache_creation_tokens,
                reasoning_tokens,
                cost_usd: spend.cost_usd,
                session_cost_usd: spend.session_cost_usd,
                cost_partial: self.session_cost_partial(),
                rate_limits: spend.rate_limits,
                quota: spend.quota,
            });

            // The reply hit the output cap — warn so a silently-truncated answer
            // or edit isn't mistaken for a complete one (raise `max_tokens` on the
            // Anthropic backend, or the model's cap otherwise). The *model* is
            // told too, on this round's last tool result (see below): it otherwise
            // resumes believing it emitted everything it meant to.
            let truncated = acc.truncated();
            if truncated {
                emit(AgentEvent::Notice(
                    "⚠ response truncated at the output limit — it may be incomplete \
                     (raise max_tokens if this recurs)"
                        .to_string(),
                ));
            }

            let mut assistant = acc.into_message();
            ensure_assistant_has_content(&mut assistant);
            assistant.shrink_to_fit();
            let tool_calls = assistant.tool_calls.clone().unwrap_or_default();
            // A server that isn't parsing tool calls hands the template's raw
            // markup back as ordinary text instead, with a 200 and no error to
            // catch. Say so once, with the flags that fix it — see
            // [`UNPARSED_TOOL_CALL_NOTICE`].
            if !self.tool_syntax_warned
                && tool_calls.is_empty()
                && !defs.is_empty()
                && let Some(text) = assistant.content.as_deref()
                && looks_like_unparsed_tool_call(text)
            {
                self.tool_syntax_warned = true;
                emit(AgentEvent::Notice(UNPARSED_TOOL_CALL_NOTICE.to_string()));
            }
            Arc::make_mut(&mut self.messages).push(assistant);

            if tool_calls.is_empty() {
                // A degraded high-context model sometimes ends its turn on a
                // promise instead of doing the work — "I'll implement now",
                // zero tool calls, TODO items left dangling, and no background
                // work still doing that work. Give it exactly one chance per
                // turn to either finish the list or explicitly defer it,
                // instead of silently accepting the promise as done.
                //
                // Not while background work is running — whatever
                // `has_running_background_work` counts: a background `shell`
                // command, a watch, a sub-agent or a detached tool call. This is
                // the reason the goal backstop below gives: ending the turn to
                // wait for it is the right move, and its report wakes the agent
                // to the list then. A session whose only background work is a
                // repeating watch gets no turn-end nudge here and no idle nudge
                // either; the watch's own runs wake it.
                if !nudged_this_turn && !self.has_running_background_work() {
                    // An item linked to another open todo is waiting, not
                    // neglected; the items linked to a running task never reach
                    // this block, since that task's own row gates the nudge.
                    let watches = self
                        .ctx
                        .background_tasks
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone();
                    let todos = self
                        .ctx
                        .todos
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone();
                    let unfinished: Vec<TodoItem> = todos
                        .iter()
                        .filter(|t| {
                            t.is_unfinished() && !hrdr_tools::todo_is_blocked(t, &watches, &todos)
                        })
                        .cloned()
                        .collect();
                    // Waiting items are not in the list above, but they should
                    // not disappear from the model's view of the turn: name them
                    // separately, with what they wait on.
                    let waiting: Vec<&TodoItem> = todos
                        .iter()
                        .filter(|t| {
                            t.is_unfinished() && hrdr_tools::todo_is_blocked(t, &watches, &todos)
                        })
                        .collect();
                    if !unfinished.is_empty() {
                        nudged_this_turn = true;
                        emit(AgentEvent::Notice(format!(
                            "turn ended with {} unfinished TODOs — nudging the model to \
                             finish or defer explicitly",
                            unfinished.len()
                        )));
                        let waiting_block = if waiting.is_empty() {
                            String::new()
                        } else {
                            let lines = waiting
                                .iter()
                                .map(|t| {
                                    // The filter above admits only blocked
                                    // items, and a blocked item has a link.
                                    let link = t.waits_on.unwrap_or_default();
                                    format!("#{} {} (waits on #{link})", t.id, t.content)
                                })
                                .collect::<Vec<_>>()
                                .join("\n");
                            format!(
                                "\n\nWaiting, not unfinished — leave these blocked until what they \
                                 wait on is done:\n{lines}"
                            )
                        };
                        self.push_user_message(
                            format!(
                                "[Your turn was about to end, but these TODO items are not \
                                 finished:\n{}\nEither continue now and complete them, or \
                                 reconcile them item by item with `todo_update`, naming each \
                                 by its id: mark it `completed` (with the `evidence` you \
                                 checked) or `cancelled` — and say plainly, to the user, why \
                                 you cancelled what you cancelled.{}]",
                                render_unfinished_todos(&unfinished),
                                waiting_block
                            ),
                            MessageOrigin::Nudge,
                        );
                        continue;
                    }
                }
                // The same backstop for the standing goal: a model that ends
                // its turn with the goal still pending either keeps working
                // toward it, pauses it if it is setting it aside
                // (`goal_pause`), or clears it explicitly (achieved or
                // abandoned).
                // Not while background work is running (a long gate in a
                // background `shell`, a sub-agent): ending the turn to wait
                // for it is the right move. An interactive session wakes on
                // its delivery and reconsiders the goal then; `hrdr run` also
                // waits for its main agent's running reporting rows.
                if !nudged_this_turn
                    && !self.has_running_background_work()
                    && let Some(pending) = self.active_goal()
                {
                    nudged_this_turn = true;
                    emit(AgentEvent::Notice(
                        "turn ended with the goal pending — nudging the model to \
                         continue, pause, or clear it explicitly"
                            .to_string(),
                    ));
                    self.push_user_message(
                        format!(
                            "[Your turn was about to end, but this goal is not yet \
                             achieved:\n{}\nEither continue working toward it, pause it \
                             with `goal_pause` if you are setting it aside, or clear it with \
                             `goal_clear` (with a `reason` saying plainly why) if you \
                             consider it already achieved or abandoned. A cleared goal is a \
                             resolved goal — do not just leave it standing.]",
                            render_pending_goal(&pending)
                        ),
                        MessageOrigin::Nudge,
                    );
                    continue;
                }
                // The model answered without calling a tool: the turn is over,
                // even if a steering message is pending. It has no tool result to
                // ride in on, so the frontend sends it as a turn of its own —
                // steering redirects work in progress, it doesn't extend a turn
                // the model already finished.
                self.fire_turn_end_hooks(&mut emit).await;
                self.release_finished_subagents();
                self.age_todos();
                self.reset_park_intent();
                emit(AgentEvent::TurnDone);
                return Ok(());
            }

            // Execute the requested tools, feeding results back. Runs of
            // consecutive concurrency-safe calls (reads/searches/fetches, and
            // `task` sub-agents) execute concurrently; a file-mutating call is a
            // barrier, run alone — so a read after a write still observes the
            // write, and results always land in call order.
            let mut idx = 0;
            while idx < tool_calls.len() {
                let concurrent = self.tools.is_concurrent(&tool_calls[idx].function.name);
                let mut end = idx + 1;
                while concurrent
                    && end < tool_calls.len()
                    && self.tools.is_concurrent(&tool_calls[end].function.name)
                {
                    end += 1;
                }
                let batch = &tool_calls[idx..end];
                idx = end;

                // One path for both: a read-only run executes concurrently, a
                // lone mutating call is a one-element batch. The refusal check,
                // arg parse, streamed output, and in-order results all live in
                // `run_tool_batch`.
                self.run_tool_batch(batch, &mut repeat, &mut emit).await;
            }

            // A truncated reply is the one thing the model cannot notice itself:
            // it was cut off, so whatever it meant to emit after this point never
            // reached us, and next round it reads its own message as complete.
            // Ride this round's last tool result — the same channel as the budget
            // notes below — so it re-issues what is missing instead of assuming it
            // ran. Before the History snapshot, so a resume sees the note too.
            //
            // A truncated reply with *no* tool calls has no result to ride on and
            // ends the turn where it stands; that case is left to the user-facing
            // Notice above, since there is no next round to correct.
            if truncated
                && let Some(last) = Arc::make_mut(&mut self.messages).last_mut()
                && let Some(content) = &mut last.content
            {
                content.push_str(
                    "\n\n[note: your reply was cut off at the output limit — anything you \
                     intended after this point, including further tool calls, was lost and \
                     never ran. Re-issue what is missing rather than assuming it happened, and \
                     keep the next reply shorter.]",
                );
                content.shrink_to_fit();
            }

            // Mid-turn durability: every result of this round is committed, so
            // hand the frontend a history snapshot to persist. A crash from
            // here on loses at most the next round.
            if let Some(event) = self.commit_history() {
                emit(event);
            }

            // 80% of the budget: one soft warning, early enough that the model
            // can still commit what's done and sequence what's left. Rides the
            // last tool result of the round, exactly like the wrap-up note below
            // — the model reads it with that round's results.
            let used = step;
            if !checkpoint_warned
                && checkpoint_warning_round(self.max_steps) == Some(used)
                && let Some(last) = Arc::make_mut(&mut self.messages).last_mut()
                && let Some(content) = &mut last.content
            {
                checkpoint_warned = true;
                content.push_str(&format!(
                    "\n\n[note: you've used {used} of {max} tool rounds this turn — checkpoint \
                     your work (commit what's done) and sequence what remains; the turn ends \
                     at {max} unless a new user message resets the count]",
                    max = self.max_steps
                ));
                content.shrink_to_fit();
            }

            // Near the budget: tell the model so it wraps up instead of
            // getting cut off mid-plan.
            let remaining = self.max_steps - step;
            if remaining == WRAP_UP_WARNING_ROUNDS
                && let Some(last) = Arc::make_mut(&mut self.messages).last_mut()
                && let Some(content) = &mut last.content
            {
                content.push_str(&format!(
                    "\n\n[note: only {remaining} tool rounds remain this turn — finish up \
                     and summarize]"
                ));
                content.shrink_to_fit();
            }

            // The pacing reminder: one per turn, after the round the pacing
            // helper names. A separate synthetic user message (not a note riding
            // a tool result) so it stands out from the checkpoint warning and
            // reaches the model ahead of the next request.
            if !pacing_nudged
                && pacing_nudge_round(self.max_steps)
                    .is_some_and(|at| used >= at && used < self.max_steps)
            {
                pacing_nudged = true;
                let remaining = self.max_steps - used;
                emit(AgentEvent::Notice(format!(
                    "pacing reminder sent — {remaining} of {} tool rounds remain",
                    self.max_steps
                )));
                self.push_user_message(
                    pacing_nudge_text(used, self.max_steps),
                    MessageOrigin::Nudge,
                );
                // The round's snapshot above predates this push; persist it now
                // so a failing next request still leaves the nudge in the
                // transcript.
                if let Some(event) = self.commit_history() {
                    emit(event);
                }
            }
        }

        // Budget exhausted: instead of failing the turn, run one final round
        // with no tools so the model must answer in text.
        self.last_turn_end = TurnEndReason::MaxSteps;
        emit(AgentEvent::Notice(format!(
            "tool-round limit reached ({}) — asking the model to wrap up",
            self.max_steps
        )));
        self.push_user_message(
            WRAP_UP_PROMPT,
            // The harness speaking, not the user: compaction must not count it
            // as a turn when it picks the verbatim tail.
            MessageOrigin::Nudge,
        );
        // The push is a user turn the round's snapshot (emitted at the top of
        // the loop) does not cover — snapshot it now so a failure in the
        // wrap-up round below cannot leave agent history and the persisted
        // transcript diverging. Idempotent when the round succeeds.
        if let Some(event) = self.commit_history() {
            emit(event);
        }
        // No `tools` are sent for this round (the model must answer in text),
        // but the turn's history is full of tool_use/tool_result blocks from
        // the rounds that already ran — the native Anthropic backend 400s any
        // request carrying those without a `tools` definition. Each connection
        // attempt builds a fresh protocol-free request view while canonical
        // history stays in `self.messages`, so overflow recovery compacts the
        // canonical history and the retry flattens that smaller result.
        self.budget_preflight().await?;
        let Drained { acc, decode } = self
            .connect_and_drain(
                &[],
                RequestHistory::ProtocolFree,
                &mut overflow_compacted,
                &mut emit,
            )
            .await?;
        // No `tools` went out on this round (see above), so none are in the
        // prompt to account for.
        let spend = self.account_usage(&acc, 0).await;
        let reasoning_tokens = acc
            .usage
            .as_ref()
            .and_then(|usage| usage.reasoning_tokens());
        self.record_usage_ledger(
            spend.prompt_tokens,
            spend.completion_tokens,
            spend.cached_prompt_tokens,
            spend.cache_creation_tokens,
            reasoning_tokens,
            spend.cost_usd,
        );
        emit(AgentEvent::Usage {
            prompt_tokens: spend.prompt_tokens,
            completion_tokens: spend.completion_tokens,
            decode_ms: decode.as_millis().min(u32::MAX as u128) as u32,
            cached_prompt_tokens: spend.cached_prompt_tokens,
            cache_creation_tokens: spend.cache_creation_tokens,
            reasoning_tokens,
            cost_usd: spend.cost_usd,
            session_cost_usd: spend.session_cost_usd,
            cost_partial: self.session_cost_partial(),
            rate_limits: spend.rate_limits,
            quota: spend.quota,
        });
        let mut wrap_up_reply = acc.into_message();
        // A model (or gateway-side tool parser) can still emit `tool_calls` even
        // though `tools` was omitted. They cannot run in a tools-less round, and
        // keeping them on the reply would both suppress the `"(no response)"`
        // placeholder in `ensure_assistant_has_content` (leaving `content: None`
        // when no text came) and leave a dangling tool-call turn in canonical
        // history that violates the tool protocol on the next turn.
        if let Some(calls) = wrap_up_reply.tool_calls.take()
            && !calls.is_empty()
        {
            let names: Vec<&str> = calls.iter().map(|c| c.function.name.as_str()).collect();
            emit(AgentEvent::Notice(format!(
                "model tried to call tools during the wrap-up round ({}) — ignored",
                names.join(", ")
            )));
        }
        ensure_assistant_has_content(&mut wrap_up_reply);
        wrap_up_reply.shrink_to_fit();
        Arc::make_mut(&mut self.messages).push(wrap_up_reply);
        self.fire_turn_end_hooks(&mut emit).await;
        self.release_finished_subagents();
        self.age_todos();
        self.reset_park_intent();
        emit(AgentEvent::TurnDone);
        Ok(())
    }

    /// Record one completed model call's token and cost delta into the local
    /// per-provider usage ledger. Calls with no tokens and no cost are
    /// skipped.
    pub(crate) fn record_usage_ledger(
        &self,
        prompt_tokens: u32,
        completion_tokens: u32,
        cached_prompt_tokens: Option<u32>,
        cache_creation_tokens: Option<u32>,
        reasoning_tokens: Option<u32>,
        cost_usd: Option<f64>,
    ) {
        let input_tokens = u64::from(prompt_tokens);
        let output_tokens = u64::from(completion_tokens);
        let cache_read_tokens = u64::from(cached_prompt_tokens.unwrap_or(0));
        let cache_write_tokens = u64::from(cache_creation_tokens.unwrap_or(0));
        let reasoning_tokens = u64::from(reasoning_tokens.unwrap_or(0));
        let cost_usd = cost_usd.filter(|c| c.is_finite() && *c > 0.0);
        if input_tokens == 0
            && output_tokens == 0
            && cache_read_tokens == 0
            && cache_write_tokens == 0
            && reasoning_tokens == 0
            && cost_usd.is_none()
        {
            return;
        }
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let entry = crate::UsageLedgerEntry {
            ts,
            provider: self.provider_name().to_string(),
            model: self.model_ref().model().to_string(),
            cost_usd: cost_usd.unwrap_or(0.0),
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_write_tokens,
            reasoning_tokens,
        };
        crate::record_usage_ledger_entry(&entry);
    }

    /// Release sub-agents whose work is done, whose answers the main agent has,
    /// and that nobody is looking at.
    ///
    /// At **turn end**, not per tool round. A blocking sub-agent is marked done and
    /// delivered inside the very round that spawned it (its answer *is* the tool
    /// result), so pruning mid-loop dropped it before the user could so much as see
    /// its row — the retained agent was unreachable in practice unless they were
    /// already looking at it. Holding until the turn ends gives the frontend the
    /// whole turn to pin the one being read.
    ///
    /// Running inside the agent, rather than leaving it to the frontend, is what
    /// keeps a headless run (which pins nothing) from leaking agents.
    fn release_finished_subagents(&mut self) {
        self.registry.prune();
    }

    /// Age out TODOs that have been finished for `todo_ttl` turns.
    ///
    /// The TODO list is the agent's own state — the model re-reads it every turn —
    /// so ageing belongs here, not in a frontend. It used to run only in the TUI,
    /// which meant a headless run and every delegated sub-agent carried their
    /// finished items forever and paid for them in context on every request.
    fn age_todos(&mut self) {
        self.todo_turn += 1;
        if let Ok(mut todos) = self.ctx.todos.lock() {
            age_completed_todos(
                &mut todos,
                &mut self.todo_completed_at,
                self.todo_turn,
                self.todo_ttl,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The mid-turn reminder is time-based: no timeout and a zero timeout both
    /// mean never, and a non-zero one fires exactly when its interval has
    /// elapsed — not a millisecond before.
    #[test]
    fn goal_nudge_due_is_time_based_and_zero_disables() {
        let last = std::time::Instant::now();
        let secs = std::time::Duration::from_secs;

        assert!(!goal_nudge_due(last, last + secs(3600), None));
        assert!(!goal_nudge_due(last, last + secs(3600), Some(secs(0))));
        assert!(!goal_nudge_due(
            last,
            last + secs(1799) + std::time::Duration::from_millis(999),
            Some(secs(1800))
        ));
        assert!(goal_nudge_due(last, last + secs(1800), Some(secs(1800))));
        assert!(goal_nudge_due(last, last + secs(1801), Some(secs(1800))));
    }

    /// `format_duration` shows the two largest adjacent units (or just ms under
    /// a second), matching the requested magnitude-relative shape.
    #[test]
    fn format_duration_is_magnitude_relative() {
        use std::time::Duration;
        assert_eq!(format_duration(Duration::from_millis(53)), "53ms");
        assert_eq!(format_duration(Duration::from_millis(0)), "0ms");
        assert_eq!(format_duration(Duration::from_millis(999)), "999ms");
        assert_eq!(format_duration(Duration::from_millis(5_012)), "5s 12ms");
        assert_eq!(format_duration(Duration::from_millis(91_000)), "1m 31s");
        assert_eq!(format_duration(Duration::from_millis(5_460_000)), "1h 31m");
        // Exactly on a boundary keeps both units (the finer one is zero).
        assert_eq!(format_duration(Duration::from_secs(2)), "2s 0ms");
        assert_eq!(format_duration(Duration::from_secs(7_200)), "2h 0m");
    }

    /// The pacing nudge fires from six rounds up, at the earlier of the 75%
    /// mark and five rounds before the cap, always outside the wrap-up
    /// note's three-round window; tiny budgets stay quiet.
    #[test]
    fn pacing_nudge_round_scales_with_the_budget_and_skips_tiny_caps() {
        use crate::turn_loop::pacing_nudge_round;
        for tiny in 1..=5 {
            assert_eq!(pacing_nudge_round(tiny), None, "max_steps = {tiny}");
        }
        assert_eq!(pacing_nudge_round(6), Some(1));
        assert_eq!(pacing_nudge_round(8), Some(3));
        assert_eq!(pacing_nudge_round(12), Some(7));
        assert_eq!(pacing_nudge_round(35), Some(27));
        assert_eq!(pacing_nudge_round(60), Some(45));
        assert_eq!(pacing_nudge_round(1_000), Some(750));
        // Every budget with a nudge lands outside the wrap-up window, and
        // no budget overflows or underflows computing it.
        for max in 1..=200 {
            if let Some(at) = pacing_nudge_round(max) {
                assert!(
                    at >= 1 && max - at > WRAP_UP_WARNING_ROUNDS,
                    "{max} -> {at}"
                );
            }
        }
        // usize::MAX must not overflow or panic.
        assert!(pacing_nudge_round(usize::MAX).is_some());
    }

    /// The pacing reminder names the rounds remaining, the rounds used, and
    /// the priority order to spend them on.
    #[test]
    fn pacing_nudge_text_names_remaining_rounds_and_the_priority() {
        use crate::turn_loop::pacing_nudge_text;
        let text = pacing_nudge_text(3, 8);
        assert!(text.contains("5 of 8 tool rounds remain"), "{text}");
        assert!(text.contains("(3 used)"), "{text}");
        assert!(text.contains("formatting"), "{text}");
        assert!(text.contains("verification"), "{text}");
    }
}
