//! When compaction fires: the thresholds, the policy, and the agent's proactive
//! and cache-expiry passes.

use std::time::{
    Duration,
    Instant,
};

use hrdr_llm::{
    CompactionReason,
    TokenTarget,
};

use super::CompactionReport;
use super::cut::compaction_cut;
use super::estimate::{
    estimate_tokens_in_messages,
    estimate_tokens_in_tools,
};
use crate::config::{
    AutoCompactSize,
    DEFAULT_AUTO_COMPACT_PERCENT,
    DEFAULT_AUTO_COMPACT_SIZE_MIN_WINDOW,
    auto_compact_floor,
};
use crate::{
    Agent,
    AgentEvent,
    ChatMessage,
    MessageOrigin,
    Role,
    strip_user_timestamp,
};

/// The context-full trigger: `context_window − reserved`. It is what an agent
/// that configured no [`AutoCompactSize`] fires at on a model under
/// [`DEFAULT_AUTO_COMPACT_SIZE_MIN_WINDOW`], and where a configured size falls
/// back to when it is clamped, below the floor, or has no room. The reserve is
/// clamped to a quarter of the window so a `reserved` larger than a small
/// model's context still leaves a sane trigger (a trigger of 0 would compact
/// every turn).
///
/// The agent resolves it through its [`CompactionPolicy`] and publishes the result
/// as [`AgentEntry::auto_compact_at`](crate::AgentEntry::auto_compact_at), so a
/// frontend draws the gauge from the same figure the agent actually decides with —
/// a configured size included — rather than recomputing a threshold of its own.
pub fn compaction_trigger(window: u32, reserved: u32) -> u32 {
    window.saturating_sub(reserved.min(window / 4))
}

/// How much of the provider prompt-cache lifetime may remain when the idle
/// cache-expiry compaction starts. A whole minute leaves room for the
/// summarization request to reach the provider before the prefix lapses.
const CACHE_EXPIRY_LEAD: Duration = Duration::from_secs(60);

/// Anthropic's default prompt-cache lifetime (`prompt_cache_ttl` unset).
const ANTHROPIC_CACHE_TTL: Duration = Duration::from_secs(5 * 60);

/// The lifetime selected by `prompt_cache_ttl = "1h"`.
const ANTHROPIC_CACHE_TTL_1H: Duration = Duration::from_secs(60 * 60);

/// The share of the context window below which a cache-expiry compaction is
/// not worth its summary: the re-read is cheap enough to skip. A fifth is the
/// owner's 20% rule.
const CACHE_EXPIRY_MIN_SHARE: u32 = 5;

/// Whether an idle session's warm prompt cache is close enough to expiry, with
/// a large enough context, to summarize now. Pure so both the agent method and
/// its boundary tests read the same arithmetic.
pub(super) fn cache_expiry_due(
    now: Instant,
    last_request_at: Option<Instant>,
    compacted_at: Option<Instant>,
    ttl: Option<Duration>,
    window: Option<u32>,
    estimate: u32,
) -> bool {
    let (Some(ttl), Some(last)) = (ttl, last_request_at) else {
        return false;
    };
    // This warm window was already summarized; a new request starts the next.
    if compacted_at == Some(last) {
        return false;
    }
    let elapsed = now.saturating_duration_since(last);
    // Only while the prefix is still cached: before expiry, inside the lead
    // window. Past expiry the summary would read the history at full price.
    if elapsed + CACHE_EXPIRY_LEAD < ttl || elapsed >= ttl {
        return false;
    }
    let Some(window) = window else {
        return false;
    };
    estimate >= window / CACHE_EXPIRY_MIN_SHARE
}

/// Where proactive compaction fires for a configured
/// [`AutoCompactSize`], resolved against the model's own window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoCompactThreshold {
    /// Fire at this token count.
    At(u32),
    /// Requested above the context-full trigger; this is what it fires at.
    Clamped { at: u32, requested: u32 },
    /// Requested below the floor; ignored.
    BelowFloor { resolved: u32, floor: u32 },
    /// The window leaves no safe threshold above the floor.
    NoRoom { trigger: u32, floor: u32 },
    /// A share was requested but the window is not known yet.
    Defer,
}

impl AutoCompactThreshold {
    /// The token count at which a proactive compaction fires, when there is one.
    pub fn at(self) -> Option<u32> {
        match self {
            Self::At(at) | Self::Clamped { at, .. } => Some(at),
            Self::BelowFloor { .. } | Self::NoRoom { .. } | Self::Defer => None,
        }
    }

    /// The one-line explanation for a configured size that cannot be used as
    /// written, or `None` when it is used exactly as written (or deferred until
    /// a window is known). The agent latches it per decision — window, reserve
    /// and floor — so a model switch or a reload that changes the answer reports
    /// once more.
    pub fn notice(self, size: AutoCompactSize, window: Option<u32>) -> Option<String> {
        match self {
            Self::At(_) | Self::Defer => None,
            Self::Clamped { at, .. } => Some(format!(
                "auto_compact_size = {} is above this model's context-full trigger — \
                 compacting at {at} of {} tokens instead",
                size.as_str(),
                window.unwrap_or_default(),
            )),
            Self::BelowFloor { resolved, floor } => Some(format!(
                "auto_compact_size = {} resolves to {resolved} tokens, below the {floor}-token \
                 minimum — ignored; compaction keeps the context-full trigger{}",
                size.as_str(),
                if window.is_some() {
                    ""
                } else {
                    " once the window is known"
                },
            )),
            Self::NoRoom { trigger, .. } => Some(format!(
                "auto_compact_size cannot apply to this {}-token window: no safe threshold \
                 exists below its context-full trigger ({trigger} tokens) — leaving compaction \
                 at the context-full trigger",
                window.unwrap_or_default(),
            )),
        }
    }
}

/// Everything the single auto-compaction decision reads: the toggle, the
/// configured size, the model's window, the reserve and the floor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactionPolicy {
    pub enabled: bool,
    pub size: Option<AutoCompactSize>,
    pub window: Option<u32>,
    pub reserved: u32,
    pub floor: u32,
}

impl CompactionPolicy {
    /// Where this policy would compact, or `None` when it cannot decide yet (an
    /// unknown window and nothing configured) — the same "unknown means don't"
    /// rule the context-full trigger has always had.
    ///
    /// A configured size resolves through [`auto_compact_threshold`] exactly as
    /// written. An unconfigured one (`None`) is the default share, resolved
    /// against the window by `default_threshold`.
    pub fn threshold(&self) -> Option<AutoCompactThreshold> {
        match self.size {
            Some(size) => Some(auto_compact_threshold(
                size,
                self.window,
                self.reserved,
                self.floor,
            )),
            None => self.default_threshold(),
        }
    }

    /// Where an unconfigured (`None`) policy fires: [`DEFAULT_AUTO_COMPACT_PERCENT`]
    /// of the window on a model with at least
    /// [`DEFAULT_AUTO_COMPACT_SIZE_MIN_WINDOW`] tokens of context, and the
    /// context-full trigger below that window, where the share would give up too
    /// much of a small model's working room.
    ///
    /// The share is judged by the same floor and clamping rules a configured size
    /// gets, so a floor it cannot clear leaves compaction on the context-full
    /// trigger — silently, since the user configured nothing to be told about.
    fn default_threshold(&self) -> Option<AutoCompactThreshold> {
        let window = self.window.filter(|window| *window > 0)?;
        if window < DEFAULT_AUTO_COMPACT_SIZE_MIN_WINDOW {
            return Some(AutoCompactThreshold::At(compaction_trigger(
                window,
                self.reserved,
            )));
        }
        Some(auto_compact_threshold(
            AutoCompactSize::Percent(DEFAULT_AUTO_COMPACT_PERCENT),
            Some(window),
            self.reserved,
            self.floor,
        ))
    }
}

/// Resolve a configured size against a window: an absolute count works without
/// one, a share waits for it. Anything below the floor is refused, anything
/// above the context-full trigger is clamped to it, and a window whose trigger
/// itself falls below the floor has no room for a threshold at all.
pub fn auto_compact_threshold(
    size: AutoCompactSize,
    window: Option<u32>,
    reserved: u32,
    floor: u32,
) -> AutoCompactThreshold {
    let Some(requested) = size.tokens(window) else {
        return AutoCompactThreshold::Defer;
    };
    if requested < floor {
        return AutoCompactThreshold::BelowFloor {
            resolved: requested,
            floor,
        };
    }
    let Some(window) = window else {
        return AutoCompactThreshold::At(requested);
    };
    let trigger = compaction_trigger(window, reserved);
    if trigger < floor {
        return AutoCompactThreshold::NoRoom { trigger, floor };
    }
    if requested > trigger {
        return AutoCompactThreshold::Clamped {
            at: trigger,
            requested,
        };
    }
    AutoCompactThreshold::At(requested)
}

impl CompactionPolicy {
    /// The token count a proactive pass actually fires at: a configured size
    /// that cannot be used — below the floor, or in a window with no room above
    /// it — falls back to the context-full trigger, which is what its notice
    /// says happens. `None` when there is nothing to decide against (a share
    /// with no window yet, or no window and no size).
    pub fn fire_at(&self) -> Option<u32> {
        match self.threshold() {
            Some(AutoCompactThreshold::At(at) | AutoCompactThreshold::Clamped { at, .. }) => {
                Some(at)
            }
            Some(AutoCompactThreshold::BelowFloor { .. } | AutoCompactThreshold::NoRoom { .. }) => {
                self.window
                    .filter(|window| *window > 0)
                    .map(|window| compaction_trigger(window, self.reserved))
            }
            Some(AutoCompactThreshold::Defer) | None => None,
        }
    }
}

/// Whether context usage warrants compacting before the next request.
/// `last_prompt_tokens` is the latest model call's prompt size; `policy` owns
/// the toggle, the configured size and the window it resolves against.
pub fn should_auto_compact(last_prompt_tokens: Option<u32>, policy: &CompactionPolicy) -> bool {
    if !policy.enabled {
        return false;
    }
    let Some(prompt) = last_prompt_tokens else {
        return false;
    };
    policy.fire_at().is_some_and(|at| prompt >= at)
}

/// How many times the pre-compaction memory nudge may hold compaction off in
/// one compaction cycle: the first nudge and its repeats while the model has
/// not answered it. Bounds the wait so a model that never answers — one that
/// only calls other tools, round after round — cannot delay compaction forever.
pub(crate) const PRE_COMPACTION_NUDGE_MAX_ROUNDS: u8 = 3;

/// What the pre-compaction memory reminder says: a hard deadline, worded as
/// the harness speaking rather than the user — the summary is about to replace
/// this history, so durable facts go to memory in this reply, before any other
/// tool call, or the model says there is nothing to save.
pub(crate) const MEMORY_PRE_COMPACTION_NUDGE: &str = "[Harness: this conversation is about to be compacted, which summarizes this \
     history away. This reply: call `memory_write` before any other tool call to \
     save anything durable you learned — user preferences, corrections, \
     decisions, gotchas — and nothing the repo, git history or AGENTS.md already \
     records. If there is nothing to save, reply with no tool call. Compaction \
     runs on the next round once you have answered, and regardless after a few \
     reminders.]";

/// The notice emitted for the pre-compaction memory reminder, in the same
/// shape as the mid-turn goal reminder's.
pub(crate) const MEMORY_PRE_COMPACTION_NOTICE: &str =
    "pre-compaction memory reminder sent — saving durable facts before the history is summarized";

/// Whether `message` is a pre-compaction memory nudge this harness pushed: a
/// [`MessageOrigin::Nudge`] message carrying [`MEMORY_PRE_COMPACTION_NUDGE`]
/// verbatim behind the entry-time stamp the push adds.
pub(crate) fn is_pre_compaction_nudge(message: &ChatMessage) -> bool {
    message.origin == MessageOrigin::Nudge
        && message
            .content
            .as_deref()
            .is_some_and(|content| strip_user_timestamp(content) == MEMORY_PRE_COMPACTION_NUDGE)
}

/// Where one compaction cycle's pre-compaction memory nudge stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CompactionNudge {
    /// How many times the nudge has been pushed this cycle, the first included
    /// — bounded by [`PRE_COMPACTION_NUDGE_MAX_ROUNDS`].
    sent: u8,
    /// Index in `messages` just past the last copy, so the gate reads only
    /// what the model has said since it.
    after: usize,
}

/// What the pre-compaction memory nudge asks for on a round that would
/// otherwise compact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CompactionNudgeStep {
    /// Push the nudge — the cycle's first, or a repeat while the model has not
    /// answered it — and hold compaction off this round.
    Nudge,
    /// Let the compaction run.
    Compact,
}

/// Whether the model answered the pre-compaction nudge in what it said since:
/// it called a memory tool (`memory_write` or `memory_edit`), or replied with
/// no tool calls at all, which reads as "nothing to save". A reply that only
/// called other tools is not an answer.
pub(crate) fn pre_compaction_nudge_answered(replies: &[ChatMessage]) -> bool {
    replies.iter().any(|message| {
        message.role == Role::Assistant
            && match message.tool_calls.as_deref() {
                None | Some([]) => true,
                Some(calls) => calls.iter().any(|call| {
                    matches!(call.function.name.as_str(), "memory_write" | "memory_edit")
                }),
            }
    })
}

/// What the pre-compaction memory nudge asks for at a compaction trigger that
/// would actually compact. `sent` is how many times this cycle has pushed it
/// and `answered` whether the model has answered the last copy. Only an agent
/// holding `memory_write` is nudged — the caller checks that. An answer or the
/// round cap lets the compaction run, so the nudge can never delay it past
/// [`PRE_COMPACTION_NUDGE_MAX_ROUNDS`] rounds.
pub(crate) fn pre_compaction_memory_nudge_step(sent: u8, answered: bool) -> CompactionNudgeStep {
    if sent == 0 || (!answered && sent < PRE_COMPACTION_NUDGE_MAX_ROUNDS) {
        CompactionNudgeStep::Nudge
    } else {
        CompactionNudgeStep::Compact
    }
}

/// Everything a proactive-compaction decision starts from: the effective
/// prompt reading for the request about to be sent, and the policy it is
/// judged against.
struct CompactionInputs {
    effective_prompt_tokens: Option<u32>,
    policy: CompactionPolicy,
}

impl Agent {
    /// The readings one proactive-compaction decision starts from, computed
    /// once per round so the pre-compaction memory nudge and the compaction
    /// itself judge the same figure.
    fn compaction_inputs(&mut self, tool_tokens: u32) -> CompactionInputs {
        // Judge the request that is about to be sent, not only the preceding
        // server reading. History can grow substantially between rounds, and a
        // resumed session has no reading at all. Keep a larger server count as
        // the floor because it includes tokenizer and prefix overhead the rough
        // local estimate cannot see.
        let current_estimate =
            estimate_tokens_in_messages(&self.messages, self.client.token_target())
                .saturating_add(tool_tokens);
        let effective_prompt_tokens = Some(
            self.last_prompt_tokens
                .unwrap_or_default()
                .max(current_estimate),
        );
        // Learn our own window before judging how full it is. Without this the
        // trigger is `None` for most agents and this whole path is dead code —
        // exactly for the small-context models it exists to protect.
        self.ensure_context_window();
        let policy = CompactionPolicy {
            enabled: self.auto_compact,
            size: self.auto_compact_size,
            window: self.context_window,
            reserved: self.compaction_reserved,
            floor: auto_compact_floor(self.preserve_recent_tokens),
        };
        CompactionInputs {
            effective_prompt_tokens,
            policy,
        }
    }

    /// Whether this agent holds `memory_write` — the check
    /// [`crate::prompt::memory_section`] makes before telling the model how to
    /// save a fact, so an agent without the tool is never told to call it.
    pub(crate) fn has_memory_write(&self) -> bool {
        self.tools.get("memory_write").is_some()
    }

    /// Whether the model has answered this cycle's pre-compaction nudge — a
    /// memory tool call, or a reply with no tool calls — in what it has said
    /// since the last copy was pushed.
    fn pre_compaction_nudge_was_answered(&self) -> bool {
        self.compaction_memory_nudge.is_some_and(|state| {
            self.messages
                .get(state.after..)
                .is_some_and(pre_compaction_nudge_answered)
        })
    }

    /// Whether this agent compacts itself when its context fills, and the buffer it
    /// keeps below its window — which is also the threshold its context gauge turns
    /// red at.
    ///
    /// Live-changeable (`/reload`). Before this the frontend kept its own copies and
    /// a reload updated only those: the gauge moved, while the agent went on
    /// compacting (or not) exactly as it had at launch.
    pub fn set_auto_compact(&mut self, on: bool) {
        self.auto_compact = on;
        self.publish_chrome();
    }

    pub fn set_compaction_reserved(&mut self, tokens: u32) {
        self.compaction_reserved = tokens;
        self.publish_chrome();
    }

    /// Test hook: pin the prompt-cache lifetime and the request timestamps so
    /// the idle cache-expiry trigger can be driven without waiting minutes.
    /// Production code never calls this; `None` restores the provider-derived
    /// TTL, and the timestamps behave as after a real request.
    #[doc(hidden)]
    pub fn set_cache_expiry_for_test(
        &mut self,
        ttl: Option<Duration>,
        last_request_at: Option<Instant>,
        compacted_at: Option<Instant>,
    ) {
        self.cache_ttl_override = ttl;
        self.last_request_at = last_request_at;
        self.cache_compacted_at = compacted_at;
    }

    /// Set the configured proactive-compaction size. Clears the notice latch so
    /// a new value is judged afresh — but only when it changed: a config reload
    /// hands over the same value on every unrelated edit, and repeating an
    /// identical notice then would be noise.
    pub fn set_auto_compact_size(&mut self, size: Option<AutoCompactSize>) {
        if self.auto_compact_size != size {
            self.auto_compact_size_noted = None;
        }
        self.auto_compact_size = size;
        // The resolved threshold this publishes moves with the size, so a reload
        // that changes only `auto_compact_size` moves the gauge with it.
        self.publish_chrome();
    }

    /// Compact this agent's own history when it is close to filling its context
    /// window — *before* the next request, rather than after one has failed.
    ///
    /// Every agent does this for itself — main, sub-agent, headless. Context
    /// management is the agent's own business, not a feature of whatever is
    /// watching it: an agent driven by no UI at all (the CLI, a delegated task)
    /// fills its window exactly like one with a frontend, and a 64k local model
    /// reading its way through a codebase gets there fast. Without this, such an
    /// agent's only safety net is overflow recovery, which fires *after* a request
    /// has already been rejected — paying for the round trip and risking the task.
    ///
    /// Failure is non-fatal: if the summarising call fails, the turn proceeds and
    /// overflow recovery is still there to catch it.
    ///
    /// Returns whether it sent the pre-compaction memory nudge — the caller
    /// resets its mid-turn memory-nudge timer on that, the same as for one of
    /// its own.
    pub(crate) async fn maybe_self_compact<F: FnMut(AgentEvent)>(
        &mut self,
        tool_tokens: u32,
        on_event: &mut F,
    ) -> bool {
        if !self.auto_compact {
            return false;
        }
        let CompactionInputs {
            effective_prompt_tokens,
            policy,
        } = self.compaction_inputs(tool_tokens);
        let threshold = policy.threshold();
        // Report a configured size that cannot be used as written — clamped,
        // below the floor, or with no room — once per decision. The latch covers
        // every input to that decision (window, reserve, floor), so a model
        // switch or a reload reports again exactly when the answer changes. Only
        // a configured size is reported: the default share (`None`) falls back to
        // the context-full trigger silently, since the user set nothing to be
        // told about.
        let noted = (policy.window, policy.reserved, policy.floor);
        if let Some(size) = self.auto_compact_size
            && self.auto_compact_size_noted != Some(noted)
            && let Some(notice) = threshold.and_then(|t| t.notice(size, policy.window))
        {
            self.auto_compact_size_noted = Some(noted);
            on_event(AgentEvent::Notice(notice));
        }
        if !should_auto_compact(effective_prompt_tokens, &policy) {
            return false;
        }
        // A summarizer that failed for a reason a retry won't fix is not called
        // again until usage grows, so there is no compaction coming this round
        // for a nudge to warn about either.
        if self.self_compact_suppressed(effective_prompt_tokens) {
            return false;
        }
        // A hard-deadline reminder before the summary replaces this history,
        // holding compaction off until the model answers it, so durable facts
        // reach memory while the model still holds the context they came from.
        // The context can jump past the trigger in a single round, so this
        // holds compaction off rather than waiting for a band below it. The
        // nudge is a hard deadline, and compaction waits for the model's answer
        // — a memory tool call, or a reply with no tool calls — repeating the
        // reminder while the model only calls other tools, bounded by
        // PRE_COMPACTION_NUDGE_MAX_ROUNDS so a model that never answers cannot
        // delay compaction forever. The state clears only when a compaction
        // actually replaces the history (`Agent::compact`), giving one nudge
        // cycle per compaction. It fires only when the compaction would
        // actually run: a nudge `Agent::compact` would answer with
        // `nothing_to_do` tells the model its context is about to be summarized
        // away when nothing happens.
        if self.has_memory_write()
            && self.compaction_would_run(effective_prompt_tokens.unwrap_or_default(), tool_tokens)
        {
            let sent = self.compaction_memory_nudge.map_or(0, |state| state.sent);
            if pre_compaction_memory_nudge_step(sent, self.pre_compaction_nudge_was_answered())
                == CompactionNudgeStep::Nudge
            {
                on_event(AgentEvent::Notice(MEMORY_PRE_COMPACTION_NOTICE.to_string()));
                self.push_user_message(MEMORY_PRE_COMPACTION_NUDGE, MessageOrigin::Nudge);
                self.compaction_memory_nudge = Some(CompactionNudge {
                    sent: sent + 1,
                    after: self.messages.len(),
                });
                return true;
            }
        }
        // `compact` clears `last_prompt_tokens` on entry whatever the outcome, so
        // the effective reading the failure happened at has to be captured before
        // the call — read it afterwards and it is always `None`, the suppression
        // never engages, and a failing summarizer is retried on every single round.
        let attempted_at = effective_prompt_tokens;
        match self
            .compact(CompactionReason::ContextFilling, None, on_event)
            .await
        {
            // `compact` clears `last_prompt_tokens` itself: the reading described
            // the history we just replaced, and leaving it set would re-trigger on
            // the next round against a history that is already small.
            Ok(report) if report.shrank() => {
                let notice = match (self.auto_compact_size, threshold) {
                    (Some(size), Some(AutoCompactThreshold::At(at))) => format!(
                        "auto_compact_size = {} reached ({at} tokens)\n{}",
                        size.as_str(),
                        report.notice(),
                    ),
                    (Some(size), Some(AutoCompactThreshold::Clamped { at, .. })) => format!(
                        "auto_compact_size = {} clamped — compacting at {at} tokens\n{}",
                        size.as_str(),
                        report.notice(),
                    ),
                    _ => report.notice(),
                };
                on_event(AgentEvent::Notice(notice));
            }
            Ok(_) => {}
            Err(e) => {
                // Don't retry a summariser that failed for a reason a retry won't
                // fix: it would burn a model call and a notice on every round.
                // Overflow recovery is still there if the context really is too big.
                self.self_compact_failed_at = attempted_at;
                on_event(AgentEvent::Notice(format!(
                    "could not compact a filling context ({e:#}) — continuing"
                )));
            }
        }
        false
    }

    /// Whether a proactive `ContextFilling` compaction at these readings would
    /// actually run: the history holds a head a summary would replace, and that
    /// summary buys enough headroom for the pass to be worth its model call.
    ///
    /// These are the two questions [`Agent::compact`] refuses on, so the
    /// pre-compaction memory nudge asks them through here instead of keeping a
    /// copy that could drift from the no-op conditions `compact` enforces.
    ///
    /// The cut is judged on the history as it stands, before the dangling
    /// tool-call repair [`Agent::compact`] runs ahead of its own cut: a dangling
    /// assistant `tool_calls` message at the end can therefore put the two a
    /// stub message apart.
    fn compaction_would_run(&self, current_prompt_tokens: u32, tool_tokens: u32) -> bool {
        let Some(tail_start) = compaction_cut(
            &self.messages,
            self.compaction_tail_turns,
            self.preserve_recent_tokens,
            self.client.token_target(),
        ) else {
            return false;
        };
        self.compaction_buys_headroom(tail_start, current_prompt_tokens, tool_tokens)
    }

    /// Whether a `ContextFilling` compaction whose cut is `tail_start` would buy
    /// at least [`Self::self_compact_retry_growth`] of headroom at these
    /// readings. Proactive compaction is optional optimization, so it does not
    /// spend a model call when the best conservative outcome cannot buy even the
    /// same retry-growth headroom required before retrying a failed proactive
    /// pass. The unknown summary is charged at the session's full output
    /// allowance; manual and overflow-triggered compactions still attempt the
    /// request so the explicit user action or provider error gets a definitive
    /// result.
    ///
    /// The sentinel growth means there is no window and no absolute configured
    /// size to derive a growth unit from — the old no-window behaviour, where
    /// this gate could not judge the benefit at all. A proactive
    /// `ContextFilling` pass in that state is unreachable through
    /// `maybe_self_compact`; a direct caller still gets its attempt.
    pub(super) fn compaction_buys_headroom(
        &self,
        tail_start: usize,
        current_prompt_tokens: u32,
        tool_tokens: u32,
    ) -> bool {
        let projected_prompt_tokens = self
            .projected_prompt_tokens(CompactionReason::ContextFilling, tail_start)
            .saturating_add(tool_tokens);
        let projected_gain = current_prompt_tokens.saturating_sub(projected_prompt_tokens);
        let growth = self.self_compact_retry_growth();
        growth == u32::MAX || projected_gain >= growth
    }

    /// Whether the session's warm prompt cache is about to lapse while its
    /// context is large enough to be worth summarizing. Cheap and pure: a
    /// frontend polls it under a `try_lock` on an idle tick, and only a `true`
    /// answer spends a model call.
    pub fn cache_expiry_compaction_due(&self) -> bool {
        if !self.auto_compact {
            return false;
        }
        let estimate = estimate_tokens_in_messages(&self.messages, self.client.token_target())
            .saturating_add(estimate_tokens_in_tools(&self.tools.defs()));
        cache_expiry_due(
            Instant::now(),
            self.last_request_at,
            self.cache_compacted_at,
            self.prompt_cache_ttl(),
            self.context_window,
            estimate,
        )
    }

    /// Compact while the idle session's prompt cache is still warm, so the next
    /// turn sends a summary instead of re-reading the whole history at full
    /// price. Returns the report when it fired; `None` means not due, refused
    /// by the budget, or nothing to shrink.
    ///
    /// Called by a frontend on its idle tick. A headless run has no idle period
    /// and never calls it; a turn's own compaction is
    /// `Self::maybe_self_compact`. The two triggers cannot fire for the same
    /// history: `compact` replaces it and clears the readings both judge.
    pub async fn maybe_compact_expiring_cache<F: FnMut(AgentEvent)>(
        &mut self,
        on_event: &mut F,
    ) -> Option<CompactionReport> {
        if !self.cache_expiry_compaction_due() {
            return None;
        }
        // Proactive compaction is optional optimization: a budget refusal should
        // not spend a call it will only reject, and must not be reported as a
        // failure. The next idle tick re-checks if the budget changes.
        if self.budget_preflight().await.is_err() {
            return None;
        }
        let result = self
            .compact(CompactionReason::CacheExpiry, None, on_event)
            .await;
        // The window is handled whatever came of it: a failed or empty summary
        // must not be retried on every idle tick until the cache lapses.
        self.cache_compacted_at = self.last_request_at;
        match result {
            Ok(report) if report.shrank() => {
                on_event(AgentEvent::Notice(format!(
                    "prompt cache about to expire — {}",
                    report.notice()
                )));
                Some(report)
            }
            _ => None,
        }
    }

    /// The provider's explicit prompt-cache lifetime, when it publishes one.
    /// Only the native Anthropic backend exposes a TTL to the client; an
    /// OpenAI-style endpoint documents none, so the trigger stays off there
    /// rather than guessing a timer.
    fn prompt_cache_ttl(&self) -> Option<Duration> {
        if let Some(ttl) = self.cache_ttl_override {
            return Some(ttl);
        }
        (self.client.token_target() == TokenTarget::Anthropic).then(|| {
            if self.client.cache_ttl_1h() {
                ANTHROPIC_CACHE_TTL_1H
            } else {
                ANTHROPIC_CACHE_TTL
            }
        })
    }

    /// Whether an earlier proactive-compaction failure still suppresses this
    /// attempt.
    ///
    /// Bounded, unlike the flag it replaces. A failure used to disable proactive
    /// compaction for the entire session, and the only thing that could re-enable
    /// it was a *successful* `compact` — which nothing else would call, because
    /// the caller that would have was the one just disabled. The suppression
    /// therefore lifted only after the context had actually overflowed and
    /// reactive recovery had cleaned up, which is the event proactive compaction
    /// exists to prevent.
    ///
    /// Now the failure is remembered against the context reading it happened at,
    /// and a re-probe is allowed once usage has grown by
    /// [`Self::self_compact_retry_growth`] since — so a summarizer that failed
    /// for a passing reason gets another chance while the window is still
    /// filling, and one that is genuinely broken costs a bounded handful of
    /// calls rather than one per round.
    fn self_compact_suppressed(&self, effective_prompt_tokens: Option<u32>) -> bool {
        let (Some(failed_at), Some(now)) = (self.self_compact_failed_at, effective_prompt_tokens)
        else {
            return false;
        };
        now < failed_at.saturating_add(self.self_compact_retry_growth())
    }

    /// How much the context must grow after a failed proactive compaction before
    /// another is attempted.
    ///
    /// A sixteenth of the window, against a headroom above the trigger that
    /// [`compaction_trigger`] caps at a quarter of it — so at most four further
    /// attempts before the request overflows and reactive recovery takes the
    /// wheel. Without a window an absolute configured size supplies the same
    /// unit; only a share that cannot resolve keeps the indefinite sentinel.
    pub(super) fn self_compact_retry_growth(&self) -> u32 {
        match self.context_window {
            Some(window) => window / 16,
            // An absolute configured size still gives a meaningful growth unit
            // without a window; a share cannot resolve one, so it keeps the
            // old "don't re-probe" sentinel.
            None => self
                .auto_compact_size
                .and_then(|size| size.tokens(None))
                .map_or(u32::MAX, |tokens| (tokens / 16).max(1)),
        }
    }
}
