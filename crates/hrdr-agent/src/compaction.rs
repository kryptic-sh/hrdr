//! Compaction and context management — extracted from [`Agent`] into its own
//! module to keep `lib.rs` manageable.
//!
//! Holds the proactive/auto compaction machinery ([`Agent::compact`],
//! [`Agent::maybe_self_compact`], the summarizer prompt, tail-window selection)
//! and the rough token estimators the context gauge and triggers rely on.
//!
//! Compaction is the ONLY answer to a filling context. Pressure-gated tool-output
//! pruning lived here too and was removed: it invalidated the prompt prefix cache
//! every time it fired, could fire repeatedly across a conversation, still ended
//! in a compaction, and — unlike compaction — dropped information permanently.
//! One cache invalidation that summarizes beats several that only defer.

use anyhow::{
    Result,
    bail,
};
use hrdr_llm::CompactionReason;

use std::sync::Arc;

use crate::{
    Agent,
    AgentEvent,
    AgentRegistry,
    ChatMessage,
    MessageOrigin,
    RetryBudget,
    is_context_overflow,
};

mod continuation;
mod cut;
mod estimate;
mod report;
mod request;
mod shrink;
mod trigger;

pub(crate) use cut::{
    compaction_tail_start,
    is_user_turn,
    mega_turn_tail_start,
};
pub(crate) use estimate::{
    estimate_tokens,
    estimate_tokens_in_messages,
    estimate_tokens_in_tools,
};
pub use report::CompactionReport;
pub use shrink::ShrinkStage;
#[cfg(test)]
pub(crate) use shrink::tail_window;
pub(crate) use trigger::MEMORY_NUDGE_TAIL;
pub use trigger::{
    AutoCompactThreshold,
    CompactionPolicy,
    auto_compact_threshold,
    compaction_trigger,
    should_auto_compact,
};

use continuation::continuation_message;
use shrink::compact_stage_history;

/// Marks an agent as compacting for as long as it is, and clears the flag on every
/// exit — a summarization that fails or is cancelled must not leave its pane
/// spinning "compacting…" forever.
struct CompactingGuard(Option<(AgentRegistry, u64)>);

impl CompactingGuard {
    fn new(home: Option<(AgentRegistry, u64)>) -> Self {
        if let Some((live, key)) = &home {
            live.update(*key, |e| e.compacting = true);
        }
        Self(home)
    }
}

impl Drop for CompactingGuard {
    fn drop(&mut self) {
        if let Some((live, key)) = &self.0 {
            live.update(*key, |e| e.compacting = false);
        }
    }
}

/// How many times the model may answer the compaction request with a tool call
/// before compaction gives up. The request carries the session's `tools[]` (see
/// [`Agent::compact`]), so a tool call is possible even though the instruction
/// forbids it; it is never executed, only asked again.
pub(crate) const COMPACT_TOOL_CALL_ATTEMPTS: usize = 2;

/// User-turn instruction that triggers the structured summary.
pub(crate) const COMPACT_TRIGGER: &str = "\
Summarize the conversation so far. Write the summary as your reply: return prose only, \
and do not call a tool — a tool call cannot be a summary and will not be run. \
The summary REPLACES the full history, so it must \
let the agent continue seamlessly. Use these sections:

1. **Intent & requirements** — what the user asked for, in their own terms, including \
   explicit constraints and preferences.
2. **Technical context** — languages, frameworks, key APIs, architecture decisions.
3. **Files & code** — every file created or modified (with paths) and the gist of the \
   changes; include important snippets, signatures, and config values verbatim.
4. **Commands & results** — notable commands run and their outcomes (builds, tests, \
   commits, pushes).
5. **Errors & fixes** — problems hit and how they were resolved.
6. **Current state** — what is done and verified vs. in progress.
7. **Pending tasks & next step** — what remains, and the single most immediate next \
   action.

Be specific: prefer exact names, paths, and values over paraphrase. Output only the \
summary.";

impl Agent {
    /// Compact the conversation: ask the model for a structured summary and
    /// replace the history with `[system prompt, summary, …recent tail]`, so the
    /// context shrinks while continuity is preserved.
    ///
    /// `reason` is what triggered this; it rides on the summary message and on
    /// the returned [`CompactionReport`], so a caller's notice and a resumed
    /// session both know whether this was a `/compact` or a rescue.
    /// `instructions` optionally steers the summary's focus. A no-op report
    /// (`before == after`) means there was nothing beyond the system prompt and
    /// one message to summarize.
    ///
    /// `on_event` receives an [`AgentEvent::Usage`] per summarization attempt
    /// and nothing else — compaction stays silent about the summary's content,
    /// which is not the user's to read, but its model calls are accounted like
    /// any other. They were not: the tokens went into the session's cost total
    /// while its token counters never saw them, so `/cost` under-reported by
    /// exactly the largest calls a session makes.
    pub async fn compact<F: FnMut(AgentEvent)>(
        &mut self,
        reason: CompactionReason,
        instructions: Option<&str>,
        on_event: &mut F,
    ) -> Result<CompactionReport> {
        // Whatever the outcome, the last prompt reading describes the history as it
        // was *before* this call. Clearing it here (rather than in one caller) stops
        // a frontend-driven `/compact` from leaving a stale, over-the-trigger figure
        // that makes the agent immediately compact the history it just compacted.
        let prior_prompt_tokens = self.last_prompt_tokens.take();
        let before = self.messages.len();
        if before <= 2 {
            return Ok(CompactionReport::nothing_to_do(reason, before));
        }
        // The agent is the one that knows it is summarizing — including when it
        // decided to on its own, which no frontend is told about. The guard clears
        // the flag on every exit, error and cancellation included.
        let _compacting = CompactingGuard::new(self.live_home.clone());
        // A `/compact` landing right after an Esc-cancelled tool round leaves an
        // assistant `tool_calls` message with no results, which strict servers
        // reject. Backfill the stubs the same way the turn loop does at turn
        // start, rather than flattening the tool protocol out of the request:
        // flattening rewrote every message and so guaranteed a cache miss, and
        // with the session's `tools[]` now in the request there is nothing to
        // flatten it for.
        //
        // BEFORE the tail is chosen, not after: the repair inserts messages, so
        // an index taken first would slide backwards underneath it and could
        // land the tail on an orphaned tool result.
        crate::turn_loop::repair_dangling_tool_calls(Arc::make_mut(&mut self.messages));
        // Keep the most recent messages verbatim — compaction usually fires
        // mid-task, and the summary alone loses exactly the detail the model
        // is working with. Only the head (everything older) is summarized.
        let mut tail_start = compaction_tail_start(
            &self.messages,
            self.compaction_tail_turns,
            self.preserve_recent_tokens,
            self.client.token_target(),
        );
        let target = self.client.token_target();
        let tail_tokens = estimate_tokens_in_messages(&self.messages[tail_start..], target);
        if tail_start < self.messages.len() && tail_tokens > self.preserve_recent_tokens {
            // The newest turn is allowed through `compaction_tail_start` even when
            // it alone exceeds the verbatim-tail budget. Split inside that turn
            // rather than carrying an unbounded tail forward after compaction.
            tail_start = mega_turn_tail_start(
                &self.messages,
                tail_start,
                self.preserve_recent_tokens,
                target,
            );
        }
        if tail_start <= 1 {
            // No earlier turn boundary exists before the tail: the newest (and
            // only) turn *is* the whole history beyond the system prompt. That
            // still may be worth shrinking — a single turn balloons through many
            // tool round-trips without ever adding a second `role:"user"`
            // message (every delegated sub-agent's history is exactly this
            // shape), and can itself bust the context window. Simply no-op'ing
            // here used to let context-overflow recovery retry an identical,
            // still-too-big request until the retry budget was exhausted. Split
            // *inside* the turn instead: walk it the same way
            // `compaction_tail_start` walks whole turns, but at message
            // granularity (the turn itself is the only unit available), landing
            // only on a non-`Role::Tool` boundary so no tool_use/tool_result
            // pair is torn apart.
            tail_start = mega_turn_tail_start(
                &self.messages,
                1,
                self.preserve_recent_tokens,
                self.client.token_target(),
            );
            if tail_start <= 1 {
                // Splitting bought nothing — the lone turn already fits the
                // tail budget, or there's truly nothing beyond the system
                // prompt to summarize.
                return Ok(CompactionReport::nothing_to_do(reason, before));
            }
        }

        // The request is an ORDINARY turn: the session's own system prompt, its
        // own `tools[]`, its own history, with the instruction appended as one
        // more user message. Nothing about its shape differs from the request
        // sent a moment ago, so the provider's prefix cache still matches and
        // compaction pays cached rates on the history instead of full rate on
        // all of it — at the most expensive moment in a session, and again on
        // each shrink stage.
        //
        // It used to be a one-off: a dedicated summarizer system prompt, the
        // head only, and no `tools[]` at all. Four independent reasons the
        // cached prefix could not match.
        //
        // `tool_choice` is deliberately NOT used to forbid a tool call.
        // Anthropic's cache hierarchy is tools → system → messages, and their
        // documentation has `tool_choice` invalidating message blocks — it
        // would keep the cheap half valid and throw away the expensive half,
        // exactly backwards for a long conversation. The instruction plus the
        // guard on the response below cover it, and cost nothing anywhere.
        let mut trigger = COMPACT_TRIGGER.to_string();
        if let Some(extra) = instructions.map(str::trim).filter(|s| !s.is_empty()) {
            trigger.push_str("\n\nAdditional instructions for the summary, follow them closely:\n");
            trigger.push_str(extra);
        }
        // The whole history, not just the head. Truncating at `tail_start`
        // would end the request in the middle of the conversation, where no
        // earlier request ended and so no cached prefix reaches — the point of
        // this call is that its prefix is the one that was just cached. The
        // tail being summarized as well as kept verbatim is redundant, not
        // wrong: the summary covers the session and the tail follows it in
        // full.
        let defs = self.tools.defs();
        // Proactive compaction is optional optimization, so do not spend a model
        // call when the best conservative outcome cannot buy even the same
        // retry-growth headroom required before retrying a failed proactive pass
        // (a sixteenth of the window, or of an absolute configured size).
        // The unknown summary is charged at the session's full output allowance;
        // manual and overflow-triggered compactions still attempt the request so
        // the explicit user action or provider error gets a definitive result.
        if reason == CompactionReason::ContextFilling {
            let target = self.client.token_target();
            let tool_tokens = estimate_tokens_in_tools(&defs);
            let current_prompt_tokens = prior_prompt_tokens.unwrap_or_default().max(
                estimate_tokens_in_messages(&self.messages, target).saturating_add(tool_tokens),
            );
            let projected_prompt_tokens = self
                .projected_prompt_tokens(reason, tail_start)
                .saturating_add(tool_tokens);
            let projected_gain = current_prompt_tokens.saturating_sub(projected_prompt_tokens);
            // The sentinel means there is no window and no absolute configured
            // size to derive a growth unit from — the old no-window behaviour,
            // where this gate could not judge the benefit at all. A proactive
            // `ContextFilling` pass in that state is unreachable through
            // `maybe_self_compact`; a direct caller still gets its attempt.
            let growth = self.self_compact_retry_growth();
            if growth != u32::MAX && projected_gain < growth {
                return Ok(CompactionReport::nothing_to_do(reason, before));
            }
        }
        // When compaction is overflow-triggered, the summarization request is
        // itself over the limit. If it overflows, shrink what the summarizer
        // sees and retry: first elide bulky tool results, then keep only the
        // most recent half/quarter/eighth of the conversation. Every stage
        // above 0 rewrites message bodies and so gives the cache up — which is
        // the cost of a rescue, and the reason proactive compaction (which
        // fires while stage 0 still fits) is where the saving lands.
        let full: Vec<ChatMessage> = self.messages[1..].to_vec();
        // Elision is O(history) and allocates a copy of it; the stages above 0
        // all start from the same elided copy, so build it at most once instead
        // of once per attempt (stage 3 used to rebuild it, then window it).
        let mut elided: Option<Vec<ChatMessage>> = None;
        // Start at the first stage that stands a chance rather than always at
        // stage 0. Compaction is usually triggered *by* a context overflow, so
        // the summarization request is near the limit too — and each doomed
        // attempt is a full upload of the whole history to be told, one round
        // trip later, what could have been computed locally. The estimator
        // under-counts (~4 bytes/token, and code is denser than that), so a
        // wrong guess errs toward starting too early, which the escalation
        // below still handles: this only skips stages that plainly cannot fit.
        // The request fields that ride on every stage cannot be shrunk, so they
        // come off the budget rather than being sized against it. Charge the
        // complete trigger message explicitly: optional instructions can be much
        // larger than the base trigger and must move the starting rung too.
        let fixed_request_tokens =
            estimate_tokens_in_messages(&self.messages[..1], self.client.token_target())
                .saturating_add(estimate_tokens_in_tools(&defs))
                .saturating_add(estimate_tokens_in_messages(
                    std::slice::from_ref(&ChatMessage::user(trigger.clone())),
                    self.client.token_target(),
                ));
        let mut stage = self.first_viable_compact_stage(&full, &mut elided, fixed_request_tokens);
        // Bounded retry (with the same backoff the main turn loop uses) for a
        // transient 429/503 hitting the summarization request itself — without
        // this, compaction (often triggered *because* the model is under
        // pressure) aborts the whole turn on a hiccup that a plain retry would
        // have ridden out. Separate from `stage`, which is about shrinking the
        // request on overflow, not retrying it unchanged.
        //
        // Its own budget, deliberately: summarizing is a *different* model call
        // from the round that may have triggered it, so a round that already
        // burned nine retries has not thereby decided that compaction gets
        // none. The budgets that must not stack are the ones retrying the SAME
        // request (connect and drain) — see `connect_and_drain`.
        let mut budget = RetryBudget::new(self.retry_policy);
        // Attempts spent on a model that answered with a tool call instead of
        // the summary. Counted apart from `budget`, which only retries
        // transient network and server failures — this is neither.
        let mut tool_call_attempts = 0usize;
        // Every request this compaction issued, whatever became of it. Reported
        // so a reader can tell a cache fraction warmed by an identical retry
        // from one the live session's prefix actually produced.
        let mut attempts = 0usize;
        // The summary and what the attempt that produced it was billed, bound
        // together: a spend exists only where a request succeeded, so there is
        // no zeroed placeholder to mistake for a real reading.
        let (summary, spend) = loop {
            attempts += 1;
            let history = compact_stage_history(stage, &full, &mut elided);
            let mut req = Vec::with_capacity(history.len() + 2);
            req.push(self.messages[0].clone());
            req.extend(history);
            // The instruction exists only in this request. The rebuilt history
            // below is assembled from the system prompt, the summary and the
            // tail — so a fake "summarize the conversation so far" user turn
            // cannot survive into the session, which the model would otherwise
            // read as something the user asked for.
            req.push(ChatMessage::user(trigger.clone()));
            self.budget_preflight().await?;
            match self.plain_completion(req, &defs, on_event).await {
                Ok((msg, spend)) => {
                    // A tool call returned during compaction is NEVER executed.
                    // The tools are in the request for the prefix cache, not
                    // for use: running one here would be a side effect the user
                    // never asked for, at the worst possible moment in a
                    // session. Treat it as a failed attempt and ask again.
                    if msg.tool_calls.is_some_and(|calls| !calls.is_empty()) {
                        tool_call_attempts += 1;
                        if tool_call_attempts > COMPACT_TOOL_CALL_ATTEMPTS {
                            bail!(
                                "the model answered the compaction request with a tool call \
                                 {tool_call_attempts} times instead of writing the summary — \
                                 refusing to replace the conversation"
                            );
                        }
                        continue;
                    }
                    break (msg.content.unwrap_or_default(), spend);
                }
                Err(e) if is_context_overflow(&e) => match stage.next() {
                    Some(smaller) => stage = smaller,
                    // Out of ladder: the request cannot be made to fit, and the
                    // retry budget below would refuse a non-transient error
                    // anyway. Say so here rather than routing it through a
                    // helper that only looks like it might retry.
                    None => return Err(e),
                },
                Err(e) => {
                    // Silent: `compact` has no event sink (it is called from
                    // overflow recovery and from `/compact` alike), so the retry
                    // is reported to nobody — the caller's own notice covers the
                    // outcome. The driver still sleeps and counts.
                    if !budget.retry(&e, &mut |_| {}).await {
                        return Err(e);
                    }
                }
            }
        };
        if summary.trim().is_empty() {
            bail!("compaction produced an empty summary");
        }

        // Replace history: the system prompt, a user message carrying the
        // summary as the continuation seed, then the recent tail verbatim.
        //
        // The system prompt is rebuilt rather than cloned, for two reasons.
        //
        // The memory index must reflect notes saved during THIS session. It has
        // to happen here specifically: the agent's own `memory_write` call is
        // visible to it only as a tool exchange in the history, and compaction
        // is the moment that exchange is summarized away. Cloning the old
        // prompt forward would leave the note on disk, absent from the index,
        // and no longer in the conversation — saved and then invisible.
        //
        // The project docs — and the commands, skills and gate re-discovered
        // beside them — must be gathered from disk again, because compaction is a
        // fresh session plus a summary: an `AGENTS.md` edited during the session
        // applies to the next prompt the way it would at launch. The docs held
        // since launch are a snapshot, and carrying it forward would keep an
        // edited rule invisible for the rest of the session.
        //
        // Refreshing costs nothing here because compaction rewrites the history
        // anyway, so the prefix cache is already gone. (A turn's own bookkeeping
        // never re-seeds a running session from `AGENTS.md`; compaction and a
        // `/cwd` switch are what do — see `refresh_system`'s callers.)
        //
        // Compaction repeats on one session; `refresh_system` announces only a
        // skipped-doc notice whose text has not been announced before. The
        // docs-changed flag belongs to `/clear`, so it is kept rather than raised
        // here.
        let docs_changed = self.project_docs_changed;
        self.refresh_system();
        self.project_docs_changed = docs_changed;
        let system = self.messages[0].clone();
        let tail: Vec<ChatMessage> = self.messages[tail_start..].to_vec();
        // Read again here rather than reusing the projection's copy: the
        // frontend's `/goal pause|resume|clear` writes the shared goal
        // while the summary is being written, and the continuation must carry
        // the lists as they are now.
        let continuation = continuation_message(
            reason,
            !tail.is_empty(),
            &summary,
            self.carried_lists().as_deref(),
        );
        let mut messages = Vec::with_capacity(2 + tail.len());
        messages.push(system);
        // Tagged, not a plain user message. Nothing but the prose opening used
        // to mark it apart from something the user typed, and the code that
        // asks "is this a turn?" asked `role == User` — so once the summary was
        // old enough to fall in the head, the next compaction summarized it
        // again, degrading a summary of a summary with nothing erroring.
        //
        // The tag also makes the one-summary invariant hold by construction:
        // the tail always begins at a real user turn, which is always after
        // index 1, so an existing summary is always in the head. The summarizer
        // therefore sees it as context and folds it into the new summary, and
        // this line replaces it. Exactly one summary is in history at any time,
        // always covering the session start through the tail.
        messages.push(ChatMessage {
            origin: MessageOrigin::Summary(reason),
            ..ChatMessage::user(continuation)
        });
        messages.extend(tail);
        self.messages = Arc::new(messages);
        // The history this cycle's pre-compaction memory nudge warned about is
        // gone, so the next time the context fills the model is nudged again.
        self.compaction_memory_nudged = false;
        // A summarization call just succeeded — whatever previously made
        // `maybe_self_compact` latch itself off no longer holds, so let
        // proactive compaction try again instead of staying silently disabled
        // for the rest of the session (only `invalidate_context_window`, on a
        // model switch, used to clear this).
        self.self_compact_failed_at = None;
        // What the next turn would actually send: the compacted system +
        // summary + tail, plus the tools block. The pre-compaction provider
        // reading described the history that was just replaced, so this
        // estimate is the figure a frontend gauge should show once it lands.
        let context_after = estimate_tokens_in_messages(&self.messages, self.client.token_target())
            .saturating_add(estimate_tokens_in_tools(&self.tools.defs()));
        Ok(CompactionReport {
            reason,
            before,
            after: self.messages.len(),
            context_after,
            prompt_tokens: spend.prompt_tokens,
            cached_prompt_tokens: spend.cached_prompt_tokens,
            output_tokens: spend.completion_tokens,
            cost_usd: spend.cost_usd,
            stage,
            attempts,
        })
    }
}

#[cfg(test)]
pub(crate) mod tests;
