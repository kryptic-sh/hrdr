//! Where the verbatim tail begins: the cut between what is summarized and what
//! is kept.

use hrdr_llm::TokenTarget;

use super::estimate::estimate_tokens_in_messages;
use crate::{
    ChatMessage,
    MessageOrigin,
    Role,
};

/// Whether `msg` begins a real user turn.
///
/// `Role::User` alone is not the question. hrdr pushes FOUR kinds of user-role
/// message through the one `push_user_message` chokepoint, and only one of them
/// is the user speaking: a [`MessageOrigin::Nudge`] is the harness prompting
/// itself (about unfinished TODOs or an active goal, to wrap up when the
/// tool-round budget runs out, or a mid-turn goal reminder while a long turn is
/// still running), a [`MessageOrigin::Tool`] is a detached
/// sub-agent's report arriving after its round closed, and a
/// [`MessageOrigin::Summary`] is compaction's own output. Counting those as
/// turns spends the verbatim tail budget on messages the user never sent —
/// worst on the busiest sessions, which are the ones compacting.
///
/// A steer is [`MessageOrigin::User`] and so does count: it is the user
/// speaking, only mid-turn. A steer relayed from a main agent to a sub-agent
/// is the same thing, because the main agent acts on the user's behalf.
pub(crate) fn is_user_turn(msg: &ChatMessage) -> bool {
    msg.role == Role::User && matches!(msg.origin, MessageOrigin::User | MessageOrigin::Note)
}

/// Index where the kept-verbatim tail begins for compaction. Keeps the last
/// `tail_turns` turns (a turn begins at a real user message — see
/// [`is_user_turn`]), but no more than `preserve_tokens` estimated tokens —
/// walking newest → oldest, adding whole turns until the budget is hit, always
/// keeping at least the newest turn. Never returns 0 (the system prompt stays);
/// the tail always begins on a user message, so no tool result is orphaned.
/// Everything in `1..start` gets summarized. Mirrors opencode's compaction tail
/// selection.
pub(crate) fn compaction_tail_start(
    msgs: &[ChatMessage],
    tail_turns: usize,
    preserve_tokens: u32,
    target: TokenTarget,
) -> usize {
    if tail_turns == 0 {
        return msgs.len();
    }
    // Turn boundaries: real user messages after the system prompt.
    let starts: Vec<usize> = (1..msgs.len())
        .filter(|&i| is_user_turn(&msgs[i]))
        .collect();
    let Some(&newest) = starts.last() else {
        return msgs.len().max(1);
    };
    let candidates = &starts[starts.len().saturating_sub(tail_turns)..];
    let mut tail_start = msgs.len();
    let mut tokens = 0u32;
    for &start in candidates.iter().rev() {
        let turn_tokens = estimate_tokens_in_messages(&msgs[start..tail_start], target);
        // Always keep the newest turn; stop before an older turn that busts the
        // budget.
        if start != newest && tokens + turn_tokens > preserve_tokens {
            break;
        }
        tokens += turn_tokens;
        tail_start = start;
    }
    tail_start.max(1)
}

/// Where compaction would split this history: the index the kept-verbatim tail
/// begins at, or `None` when a compaction would have nothing to summarize.
///
/// [`Agent::compact`](crate::Agent::compact) returns its `nothing_to_do` report
/// on a `None` here, and the pre-compaction memory nudge asks the same question
/// before promising the model a summary that will never be written — one
/// decision, so the two cannot drift apart.
pub(crate) fn compaction_cut(
    msgs: &[ChatMessage],
    tail_turns: usize,
    preserve_tokens: u32,
    target: TokenTarget,
) -> Option<usize> {
    if msgs.len() <= 2 {
        return None;
    }
    let mut tail_start = compaction_tail_start(msgs, tail_turns, preserve_tokens, target);
    let tail_tokens = estimate_tokens_in_messages(&msgs[tail_start..], target);
    if tail_start < msgs.len() && tail_tokens > preserve_tokens {
        // The newest turn is allowed through `compaction_tail_start` even when
        // it alone exceeds the verbatim-tail budget. Split inside that turn
        // rather than carrying an unbounded tail forward after compaction.
        tail_start = mega_turn_tail_start(msgs, tail_start, preserve_tokens, target);
    }
    if tail_start <= 1 {
        // No earlier turn boundary exists before the tail: the newest (and
        // only) turn *is* the whole history beyond the system prompt. Split
        // *inside* the turn instead — at message granularity, landing only on a
        // non-`Role::Tool` boundary so no tool_use/tool_result pair is torn
        // apart.
        tail_start = mega_turn_tail_start(msgs, 1, preserve_tokens, target);
        if tail_start <= 1 {
            // Splitting bought nothing — the lone turn already fits the tail
            // budget, or there is truly nothing beyond the system prompt to
            // summarize.
            return None;
        }
    }
    Some(tail_start)
}

/// Advance `start` forward past any leading `role:"tool"` messages, so a window
/// beginning at the returned index never starts on a tool result orphaned from
/// its assistant `tool_calls` message (strict servers reject that). Returns
/// `msgs.len()` when everything from `start` on is tool results.
pub(super) fn align_past_tool_results(msgs: &[ChatMessage], mut start: usize) -> usize {
    while start < msgs.len() && msgs[start].role == Role::Tool {
        start += 1;
    }
    start
}

/// Index where a verbatim tail can safely begin *inside a single mega-turn* —
/// used when [`compaction_tail_start`] found no earlier turn boundary to fall
/// back to (the whole history beyond the system prompt is one `role:"user"`
/// turn that grew huge through many tool round-trips; every delegated
/// sub-agent's history is exactly this shape). Same walk as
/// `compaction_tail_start` — newest → oldest, budgeted by `preserve_tokens`,
/// always keeping at least the newest message — but at MESSAGE granularity
/// rather than whole-turn granularity, since the turn itself is the only unit
/// left to split.
///
/// Never lands on a `Role::Tool` message: walks forward past one so a tool
/// result is never torn from its assistant `tool_calls` message (mirrors
/// [`tail_window`](super::shrink::tail_window)'s alignment). That forward walk
/// can consume the entire budgeted window (e.g. the newest message is a lone
/// tool result whose call is now the oldest thing that fits) — in which case
/// this returns `msgs.len()`, meaning: keep nothing verbatim, summarize the
/// whole turn. That is still a valid, useful result (`compact` ends up with
/// just `[system, continuation]`), and never invalid: an empty tail can't
/// orphan anything. Returns `turn_start` when nothing is worth summarizing
/// (the turn already fits the budget, or `turn_start >= msgs.len()`).
pub(crate) fn mega_turn_tail_start(
    msgs: &[ChatMessage],
    turn_start: usize,
    preserve_tokens: u32,
    target: TokenTarget,
) -> usize {
    if turn_start >= msgs.len() {
        return turn_start;
    }
    let mut tail_start = msgs.len();
    let mut tokens = 0u32;
    for i in (turn_start..msgs.len()).rev() {
        let msg_tokens = estimate_tokens_in_messages(&msgs[i..=i], target);
        // Always keep the newest message; stop before an older one that busts
        // the budget.
        if tail_start != msgs.len() && tokens + msg_tokens > preserve_tokens {
            break;
        }
        tokens += msg_tokens;
        tail_start = i;
    }
    align_past_tool_results(msgs, tail_start).max(turn_start)
}
