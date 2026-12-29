//! The shrink ladder: how much of the history a summary request sends when the
//! whole of it does not fit.

use hrdr_llm::TokenTarget;

use super::cut::align_past_tool_results;
use super::estimate::estimate_tokens_in_messages;
use crate::{
    Agent,
    ChatMessage,
    MessageOrigin,
    Role,
};

/// Max bytes of a tool-result body kept when shrinking a compaction request.
pub(crate) const ELIDE_TOOL_RESULT_BYTES: usize = 400;

/// How much of the history one compaction attempt sends — the ladder
/// [`Agent::compact`] escalates down when the summarization request is itself
/// too big for the context window.
///
/// A type rather than an index because advancing the ladder and running out of
/// it are one decision: `Self::next` returns `None` at the end, where an
/// increment sitting beside a separate `<` bound could drift from it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShrinkStage {
    /// The whole history, verbatim — the only stage whose request still extends
    /// the prefix the live session just cached, and so the only one compacting
    /// in place is cheap at.
    Full,
    /// Bulky tool-result bodies truncated. Tool output is the usual context hog
    /// and the summarizer mostly needs the turns around it.
    Elided,
    /// The most recent half, quarter, eighth of the elided history.
    Half,
    Quarter,
    Eighth,
}

impl ShrinkStage {
    /// The ladder in order, for the sizing pass that picks a starting rung.
    pub(super) const LADDER: [Self; 5] = [
        Self::Full,
        Self::Elided,
        Self::Half,
        Self::Quarter,
        Self::Eighth,
    ];

    /// The next-smaller stage, or `None` when there is nothing left to shrink.
    pub(super) fn next(self) -> Option<Self> {
        match self {
            Self::Full => Some(Self::Elided),
            Self::Elided => Some(Self::Half),
            Self::Half => Some(Self::Quarter),
            Self::Quarter => Some(Self::Eighth),
            Self::Eighth => None,
        }
    }

    /// Whether this stage rewrites message bodies — and so gives up the prompt
    /// cache the whole in-place design exists to hit.
    ///
    /// This is what makes a compaction's cache fraction readable: below `Full`
    /// a near-zero reading is the shrink working as designed, not the cache
    /// failing.
    pub fn rewrites_the_prompt(self) -> bool {
        self != Self::Full
    }

    /// How a notice names it.
    pub fn label(self) -> &'static str {
        match self {
            Self::Full => "full-history",
            Self::Elided => "elided-history",
            Self::Half => "half-history",
            Self::Quarter => "quarter-history",
            Self::Eighth => "eighth-history",
        }
    }
}

/// The output allowance assumed when the endpoint reports no `max_tokens` at
/// all, so the shrink ladder still has a figure to reserve against. Only ever a
/// sizing estimate — nothing caps the response at this.
pub(super) const COMPACT_ASSUMED_OUTPUT_TOKENS: u32 = 32_768;

/// Fixed estimator-error slack held back when sizing the summarization request.
/// The system prompt, `tools[]`, and complete trigger message are charged
/// separately — see [`Agent::first_viable_compact_stage`]'s
/// `fixed_request_tokens`.
pub(super) const COMPACT_INPUT_SLACK: u32 = 8_192;

/// Token estimate for the history a shrink stage would send, without building
/// it: the sizing pass in [`Agent::first_viable_compact_stage`] used to
/// construct each stage's full `Vec` just to count it — a whole-history clone
/// for `Full`, another for `Elided`, and a fresh window per shrink stage. The
/// estimator is a per-message sum, so slices plus the carried summary estimate
/// equal the built request exactly.
pub(super) fn estimate_stage_history(
    stage: ShrinkStage,
    full: &[ChatMessage],
    elided: &mut Option<Vec<ChatMessage>>,
    target: TokenTarget,
) -> u32 {
    if stage == ShrinkStage::Full {
        return estimate_tokens_in_messages(full, target);
    }
    let elided = elided.get_or_insert_with(|| elide_tool_results(full));
    match stage {
        // `Full` returned above; naming it (rather than a catch-all) is what
        // makes a new stage a compile error here instead of silently taking
        // whichever arm was written last.
        ShrinkStage::Full | ShrinkStage::Elided => estimate_tokens_in_messages(elided, target),
        ShrinkStage::Half => estimate_tail_window(elided, 2, target),
        ShrinkStage::Quarter => estimate_tail_window(elided, 4, target),
        ShrinkStage::Eighth => estimate_tail_window(elided, 8, target),
    }
}

/// The token estimate of [`tail_window`] plus [`carry_prior_summary`] for
/// `div`, without building either: the window is a slice and the carried
/// summary is one message, both counted in place.
fn estimate_tail_window(msgs: &[ChatMessage], div: usize, target: TokenTarget) -> u32 {
    let keep = (msgs.len() / div.max(1))
        .min(msgs.len())
        .max(2.min(msgs.len()));
    let start = align_past_tool_results(msgs, msgs.len() - keep);
    let mut est = estimate_tokens_in_messages(&msgs[start..], target);
    // Mirror `carry_prior_summary`: a cut window dropped the previous summary
    // at its front, and the request would re-attach it.
    if start > 0
        && let Some(summary) = msgs
            .first()
            .filter(|m| matches!(m.origin, MessageOrigin::Summary(_)))
    {
        est = est.saturating_add(estimate_tokens_in_messages(
            std::slice::from_ref(summary),
            target,
        ));
    }
    est
}

/// The history a given shrink stage sends: the whole head, the head with bulky
/// tool results elided, then the most recent 1/2, 1/4, 1/8 of the elided head.
///
/// `elided` memoizes the (O(n), allocating) elision across stages, since every
/// stage above 0 starts from it.
pub(super) fn compact_stage_history(
    stage: ShrinkStage,
    full: &[ChatMessage],
    elided: &mut Option<Vec<ChatMessage>>,
) -> Vec<ChatMessage> {
    if stage == ShrinkStage::Full {
        return full.to_vec();
    }
    let elided = elided.get_or_insert_with(|| elide_tool_results(full));
    let div = match stage {
        // `Full` returned above; naming it (rather than a catch-all) is what
        // makes a new stage a compile error here instead of silently taking
        // whichever arm was written last.
        ShrinkStage::Full | ShrinkStage::Elided => return elided.clone(),
        ShrinkStage::Half => 2,
        ShrinkStage::Quarter => 4,
        ShrinkStage::Eighth => 8,
    };
    carry_prior_summary(elided, tail_window(elided, div))
}

/// Put the previous compaction's summary back at the front of a `window` that
/// dropped it.
///
/// The shrink stages keep the most recent slice of the history, so they drop
/// its front — and that is exactly where the last compaction's summary sits (it
/// is always the message straight after the system prompt, so always `full[0]`
/// here). Dropping it does not shrink anything, because [`Agent::compact`]
/// replaces that message unconditionally: the summarizer would write a new
/// summary having never seen the old one, and everything before the previous
/// compaction's tail would be gone from the session for good. That is a silent
/// loss — nothing errors, the history simply starts later than it did.
///
/// Carrying it costs one message on a request that is being shrunk precisely
/// because it is too big; the summary is bounded by the summarizer's own output
/// and is the only record of the older half of the session, which makes it the
/// last thing worth dropping rather than the first.
fn carry_prior_summary(full: &[ChatMessage], window: Vec<ChatMessage>) -> Vec<ChatMessage> {
    // `tail_window` returns a suffix, so an equal length means nothing was cut
    // and the summary is already in there.
    if window.len() >= full.len() {
        return window;
    }
    let Some(summary) = full
        .first()
        .filter(|m| matches!(m.origin, MessageOrigin::Summary(_)))
    else {
        return window;
    };
    let mut carried = Vec::with_capacity(window.len() + 1);
    carried.push(summary.clone());
    carried.extend(window);
    carried
}

/// Copy of `msgs` with bulky tool-result bodies truncated — tool output is the
/// usual context hog, and the summarizer mostly needs the surrounding turns.
pub(crate) fn elide_tool_results(msgs: &[ChatMessage]) -> Vec<ChatMessage> {
    msgs.iter()
        .map(|m| {
            let Some(c) = &m.content else {
                return m.clone();
            };
            if m.role != Role::Tool || c.len() <= ELIDE_TOOL_RESULT_BYTES {
                return m.clone();
            }
            let cut = hrdr_tools::floor_char_boundary(c, ELIDE_TOOL_RESULT_BYTES);
            let mut m = m.clone();
            m.content = Some(format!(
                "{}\n…[tool output elided for compaction]",
                &c[..cut]
            ));
            m
        })
        .collect()
}

/// The most recent `1/div` of `msgs` (at least two messages, or all of them
/// when there are fewer than two), aligned forward past any leading
/// `role:"tool"` results so no result is orphaned from its assistant
/// `tool_calls` message (strict servers reject that).
pub(crate) fn tail_window(msgs: &[ChatMessage], div: usize) -> Vec<ChatMessage> {
    let keep = (msgs.len() / div.max(1))
        .min(msgs.len())
        .max(2.min(msgs.len()));
    let start = align_past_tool_results(msgs, msgs.len() - keep);
    msgs[start..].to_vec()
}

impl Agent {
    pub(super) fn compact_output_allowance(&self) -> u32 {
        self.client
            .params()
            .max_tokens
            .unwrap_or(COMPACT_ASSUMED_OUTPUT_TOKENS)
    }

    /// The first shrink stage whose request plausibly fits the context window,
    /// so the doomed attempts before it are never uploaded.
    ///
    /// `None` window (an endpoint that never said, and no configured value)
    /// means there is nothing to size against: start at 0 and let the escalation
    /// discover the limit the slow way, exactly as before.
    ///
    /// `fixed_request_tokens` is what the request carries no matter which stage
    /// it sends — the session's system prompt, its `tools[]`, and the complete
    /// trigger message. No stage can shrink them, so they come off the budget
    /// rather than being sized against it.
    ///
    /// The output allowance comes off it too, and is the session's own
    /// `max_tokens` because [`Agent::plain_completion`] no longer overrides it.
    /// A model whose endpoint reports none is sized against
    /// [`COMPACT_ASSUMED_OUTPUT_TOKENS`] instead — a guess for the ladder, not a
    /// limit on the response.
    pub(super) fn first_viable_compact_stage(
        &self,
        full: &[ChatMessage],
        elided: &mut Option<Vec<ChatMessage>>,
        fixed_request_tokens: u32,
    ) -> ShrinkStage {
        let Some(window) = self.context_window else {
            return ShrinkStage::Full;
        };
        let headroom = self
            .compact_output_allowance()
            .saturating_add(COMPACT_INPUT_SLACK);
        let budget = window
            .saturating_sub(headroom)
            .saturating_sub(fixed_request_tokens);
        if budget == 0 {
            // A window smaller than the headroom: nothing can be sized, and
            // guessing the smallest stage would throw away the history for a
            // model that may still have room. Let the escalation decide.
            return ShrinkStage::Full;
        }
        let target = self.client.token_target();
        ShrinkStage::LADDER
            .into_iter()
            .find(|&stage| estimate_stage_history(stage, full, elided, target) <= budget)
            .unwrap_or(ShrinkStage::Eighth)
    }
}
