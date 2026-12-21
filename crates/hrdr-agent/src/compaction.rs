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

use anyhow::{Result, bail};
use hrdr_llm::{CompactionReason, TokenTarget, ToolDef};
use hrdr_tools::{Goal, TodoItem};

use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::config::{AutoCompactSize, auto_compact_floor};
use crate::{
    Agent, AgentEvent, AgentRegistry, ChatMessage, MessageOrigin, RetryBudget, Role, drain_stream,
    is_context_overflow,
};

/// The context-usage token count at which proactive compaction fires when no
/// [`AutoCompactSize`] is configured: `context_window − reserved`. The reserve is
/// clamped to a quarter of the window so a `reserved` larger than a small model's
/// context still leaves a sane trigger (a trigger of 0 would compact every turn).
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
fn cache_expiry_due(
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
    /// unset size and an unknown window) — the same "unknown means don't" rule
    /// the context-full trigger has always had.
    pub fn threshold(&self) -> Option<AutoCompactThreshold> {
        match self.size {
            None => self
                .window
                .filter(|window| *window > 0)
                .map(|window| AutoCompactThreshold::At(compaction_trigger(window, self.reserved))),
            Some(size) => Some(auto_compact_threshold(
                size,
                self.window,
                self.reserved,
                self.floor,
            )),
        }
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

/// What one compaction did, and what it cost.
///
/// The cache figures are the whole point of compacting against the live prefix
/// (see [`Agent::compact`]) and a cache hit cannot be unit-tested — it needs a
/// real provider and two sequential requests. So the mechanism reports on
/// itself: every compaction puts its cache-read fraction in the transcript, and
/// a run where that stays near zero says the change stopped working on the first
/// compaction rather than at the end of a billing period.
#[derive(Debug, Clone, Copy)]
pub struct CompactionReport {
    /// What triggered this compaction.
    pub reason: CompactionReason,
    /// History length before and after. Equal means nothing was compacted.
    pub before: usize,
    pub after: usize,
    /// Estimated prompt tokens the next turn would send after this
    /// compaction — the compacted system prompt + summary + preserved tail,
    /// plus the `tools[]` block, on the same ~4 bytes/token basis as every
    /// local figure. This is what the context gauge should show once the
    /// history has been rewritten: the previous reading described the
    /// pre-compaction history and must not be kept, and a cleared gauge
    /// claimed the context was empty. `0` on a no-op compaction, which the
    /// frontend ignores (the existing reading is still accurate).
    pub context_after: u32,
    /// Prompt tokens the summarization request was billed for, and how many of
    /// them the provider served from its cache. `None` means the provider
    /// reported no cache figure at all — which is not the same as zero, and
    /// must not be rendered as one.
    pub prompt_tokens: u32,
    pub cached_prompt_tokens: Option<u32>,
    /// The summary's own output tokens — unchanged by prefix caching, and the
    /// honest denominator for "what did this cost".
    pub output_tokens: u32,
    /// Estimated cost of the summarization call, when the model is priced.
    pub cost_usd: Option<f64>,
    /// Which rung of the shrink ladder produced the summary, and how many
    /// requests it took to get there.
    ///
    /// These are what make [`cached_prompt_tokens`](Self::cached_prompt_tokens)
    /// readable. Below [`ShrinkStage::Full`] a near-zero cache fraction is the
    /// shrink working as designed; after a retry a near-total one may be the
    /// identical previous request warming the cache rather than the live
    /// session's prefix matching. Without them the same number means opposite
    /// things and there is no way to tell which.
    pub stage: ShrinkStage,
    pub attempts: usize,
}

impl CompactionReport {
    /// The report for a compaction that had nothing to summarize.
    fn nothing_to_do(reason: CompactionReason, messages: usize) -> Self {
        Self {
            reason,
            before: messages,
            after: messages,
            context_after: 0,
            prompt_tokens: 0,
            cached_prompt_tokens: None,
            output_tokens: 0,
            cost_usd: None,
            stage: ShrinkStage::Full,
            attempts: 0,
        }
    }

    /// Whether this compaction actually shrank the history.
    pub fn shrank(&self) -> bool {
        self.after < self.before
    }

    /// The transcript line for this compaction — one renderer for every caller,
    /// so a `/compact`, a proactive pass and an overflow rescue cannot describe
    /// the same numbers in three drifting ways.
    ///
    /// The cost figures describe the summarization request ONLY. Compaction
    /// rewrites the history and refreshes the system prompt, so the turn after
    /// it starts cold no matter what this says.
    pub fn notice(&self) -> String {
        if !self.shrank() {
            return "nothing to compact yet".to_string();
        }
        let mut line = format!(
            "{} {} → {} messages",
            self.reason.as_str(),
            self.before,
            self.after
        );
        // What it took to get the summary, when that was not the plain case —
        // and it is not decoration: each of these changes how the cache
        // fraction below should be read.
        let mut how: Vec<String> = Vec::new();
        if self.attempts > 1 {
            how.push(format!("{} attempts", self.attempts));
        }
        if self.stage.rewrites_the_prompt() {
            how.push(format!("{} stage", self.stage.label()));
        }
        if !how.is_empty() {
            line.push_str(&format!(" · {}", how.join(", ")));
        }
        // Everything past here describes the summarization request and nothing
        // else, so it says so. Unscoped, "90% from cache" reads as a claim about
        // the session — while in fact the turn AFTER a compaction starts cold,
        // because compaction rewrites the history and refreshes the system
        // prompt. The figures are joined by commas rather than the `·` used
        // above, so the scope covers all of them rather than only the first.
        // The scoped block goes on its own line: the clause above can already
        // carry " · 2 attempts · full-history stage", and one long line wraps
        // awkwardly in the transcript.
        line.push('\n');
        line.push_str("summary call: ");
        match self.cached_prompt_tokens {
            Some(cached) if self.prompt_tokens > 0 => {
                let percent = f64::from(cached) / f64::from(self.prompt_tokens) * 100.0;
                line.push_str(&format!(
                    "{} prompt tokens, {percent:.0}% from cache",
                    self.prompt_tokens
                ));
            }
            // Absent and zero mean opposite things, and one of them looks like
            // this whole mechanism failed. Say which it is.
            _ => line.push_str(&format!(
                "{} prompt tokens, cache not reported",
                self.prompt_tokens
            )),
        }
        line.push_str(&format!(", {} output", self.output_tokens));
        if let Some(cost) = self.cost_usd {
            line.push_str(&format!(", ${cost:.4}"));
        }
        line
    }
}

/// The prose that introduces a reinjected summary.
///
/// Framing matters more than it looks. The model reading this has no memory of
/// the conversation the summary describes, so without being told what the text
/// IS it treats the contents as a plan rather than as a record — and redoes work
/// that is already finished, which is the characteristic failure of a compacted
/// agent. Two things it therefore has to say: the summary is a record of work
/// ALREADY DONE, and where the summary and the verbatim tail disagree the tail
/// wins.
///
/// That last point is load-bearing since the summarization request covers the
/// whole history rather than just the head: the tail is described by the summary
/// AND present verbatim, so the model sees the same events twice, at different
/// levels of detail and possibly with the summary's own inaccuracies.
///
/// `reason` opens it honestly — "ran out of context" is simply untrue of a
/// `/compact` the user chose to run.
fn continuation_framing(reason: CompactionReason, has_tail: bool) -> String {
    let opening = match reason {
        CompactionReason::UserRequested => "This conversation was compacted at the user's request.",
        CompactionReason::ContextFilling => {
            "This conversation was compacted because it was filling the context window."
        }
        CompactionReason::ContextOverflow => {
            "This conversation was compacted because it exceeded the context window."
        }
        CompactionReason::ModelSwitch => {
            "This conversation was compacted so it could move to a model with a smaller context window."
        }
        CompactionReason::CacheExpiry => {
            "This conversation was compacted while its prompt cache was still warm, so the next turn would not have to re-read the whole history."
        }
    };
    let tail = if has_tail {
        " The most recent messages follow it verbatim: where they and the summary describe the \
         same events, the verbatim messages are authoritative and the summary is the condensed \
         account."
    } else {
        ""
    };
    format!(
        "{opening} The summary below was written by a model reading the full history, and it \
         REPLACES that history — it is a record of what has already happened, not a plan.{tail} \
         Work the summary describes as done IS done: continue from where it leaves off, and do \
         not repeat it. If you need a detail the summary does not carry, read it from the \
         source rather than assuming."
    )
}

/// The whole message that replaces the history ahead of the verbatim tail: the
/// framing, the summary, then the live lists from [`render_carried_lists`]. The
/// projection that decides whether a proactive pass is worth it builds it with
/// an empty summary, so it is charged for the lists too.
fn continuation_message(
    reason: CompactionReason,
    has_tail: bool,
    summary: &str,
    lists: Option<&str>,
) -> String {
    let mut out = format!("{}\n\n{summary}", continuation_framing(reason, has_tail));
    if let Some(lists) = lists {
        out.push_str("\n\n");
        out.push_str(lists);
    }
    out
}

/// The most open todos the continuation message lists. Past it the rest are
/// counted, not shown: the store still holds them, and the section says how
/// many it left out.
const CARRIED_LIST_MAX_ITEMS: usize = 50;

/// The most characters of rows one list (the open todos, or the goal) adds to
/// the continuation message. Rows are shown whole until this or
/// [`CARRIED_LIST_MAX_ITEMS`] would be passed, and the rest are counted. An item
/// is never cut to fit: a model that rewords an item from what it is shown
/// would store the cut text in place of the whole one.
const CARRIED_LIST_MAX_CHARS: usize = 8_000;

/// How the carried todo list is changed — the one part of the carried section
/// that depends on the todo tools' shape. `todo_update` changes only the items
/// it names, so a todo the section only counts stays as it is; the model is
/// pointed at `todo_list` to see those.
const CARRIED_TODO_UPDATE_RULE: &str = "Change a todo with `todo_update`, naming it by its id: \
     it changes only the items it names and leaves every other todo as it is, including those \
     counted below but not shown. Add new work with `todo_create`, and read the whole list, \
     finished items included, with `todo_list`.";

/// The live todo list and goal, rendered for the continuation message that
/// replaces the history — `None` when there are no open todos and no goal.
///
/// A summary is a model's account of the session, and the todo list in it is
/// whatever that model chose to keep. Reading the list from the summary is how a
/// compacted agent lost every open item: it rebuilt the list from memory and the
/// replacing call dropped the rest. The store never lost them; the model's view
/// of it did. So the list comes from the store, verbatim, with ids, and says it
/// is authoritative.
///
/// Open todos (`pending`, `in_progress`) are listed with their status and wait
/// links; finished ones (`completed`, `cancelled`) are only counted, since
/// nothing is left to do on them, and [`CARRIED_TODO_UPDATE_RULE`] says how to
/// read them. The open todos are shown as whole rows within
/// [`CARRIED_LIST_MAX_ITEMS`] and [`CARRIED_LIST_MAX_CHARS`], and the rest are
/// counted. The goal, `pending` or `paused`, is listed with its status, whole,
/// when it fits [`CARRIED_LIST_MAX_CHARS`]; otherwise the section says it is
/// set and points at `goal_show`.
fn render_carried_lists(todos: &[TodoItem], goal: Option<&Goal>) -> Option<String> {
    let open: Vec<&TodoItem> = todos
        .iter()
        .filter(|t| matches!(t.status.as_str(), "pending" | "in_progress"))
        .collect();
    let finished = todos.len() - open.len();
    if open.is_empty() && goal.is_none() {
        return None;
    }
    let mut out = format!(
        "<session_lists>\nThe session's live todo list and goal, read from the session \
         itself at this compaction — not from the summary. They are authoritative: where the \
         summary says something else about tasks, this list wins. Keep working from it; never \
         rebuild the list from the summary. {CARRIED_TODO_UPDATE_RULE}\n"
    );
    if !open.is_empty() || finished > 0 {
        out.push_str("\nTodos (open):\n");
        let rows = open.iter().map(|t| {
            let mut row = format!("- #{} [{}] {}", t.id, t.status, carried_content(&t.content));
            if let Some(target) = t.waits_on {
                row.push_str(&format!(" (waits on #{target})"));
            }
            row.push('\n');
            row
        });
        let shown = push_bounded_rows(&mut out, rows);
        if open.is_empty() {
            out.push_str("(none)\n");
        }
        let hidden = open.len() - shown;
        if hidden > 0 {
            out.push_str(&format!("{} not shown.\n", counted(hidden, "open todo")));
        }
        if finished > 0 {
            out.push_str(&format!(
                "{} not shown.\n",
                counted(finished, "completed or cancelled todo")
            ));
        }
    }
    if let Some(goal) = goal {
        out.push_str("\nGoal:\n");
        if goal.is_paused() {
            out.push_str("A `paused` goal is on hold until it is resumed.\n");
        }
        let row = format!(
            "- [{}] {}\n",
            goal.status.as_str(),
            carried_content(&goal.content)
        );
        if push_bounded_rows(&mut out, std::iter::once(row)) == 0 {
            out.push_str("The goal is set but too long to show; read it with `goal_show`.\n");
        }
    }
    out.push_str("</session_lists>");
    Some(out)
}

/// `n` and `noun`, with the noun's plural `s` when `n` is not one, and the verb
/// that agrees with it: "1 open todo is", "2 open todos are".
fn counted(n: usize, noun: &str) -> String {
    if n == 1 {
        format!("1 {noun} is")
    } else {
        format!("{n} {noun}s are")
    }
}

/// Appends whole `rows` to `out` until the next one would pass
/// [`CARRIED_LIST_MAX_ITEMS`] or [`CARRIED_LIST_MAX_CHARS`], and returns how
/// many it appended. It stops at the first row that does not fit rather than
/// skipping to a shorter one, so what is shown is always a prefix of the list.
fn push_bounded_rows(out: &mut String, rows: impl Iterator<Item = String>) -> usize {
    let mut shown = 0;
    let mut chars = 0;
    for row in rows.take(CARRIED_LIST_MAX_ITEMS) {
        chars += row.chars().count();
        if chars > CARRIED_LIST_MAX_CHARS {
            break;
        }
        out.push_str(&row);
        shown += 1;
    }
    shown
}

/// One item's content for [`render_carried_lists`], whole, on one line: every
/// control character (a newline among them) becomes a space, so a row cannot
/// break the list or forge another row. That is the one way the shown text
/// differs from the stored text: an item resent from this list stores its
/// newlines and tabs back as spaces.
fn carried_content(content: &str) -> String {
    content
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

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
    const LADDER: [Self; 5] = [
        Self::Full,
        Self::Elided,
        Self::Half,
        Self::Quarter,
        Self::Eighth,
    ];

    /// The next-smaller stage, or `None` when there is nothing left to shrink.
    fn next(self) -> Option<Self> {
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
const COMPACT_ASSUMED_OUTPUT_TOKENS: u32 = 32_768;

/// Fixed estimator-error slack held back when sizing the summarization request.
/// The system prompt, `tools[]`, and complete trigger message are charged
/// separately — see [`Agent::first_viable_compact_stage`]'s
/// `fixed_request_tokens`.
const COMPACT_INPUT_SLACK: u32 = 8_192;

/// Token estimate for the history a shrink stage would send, without building
/// it: the sizing pass in [`Agent::first_viable_compact_stage`] used to
/// construct each stage's full `Vec` just to count it — a whole-history clone
/// for `Full`, another for `Elided`, and a fresh window per shrink stage. The
/// estimator is a per-message sum, so slices plus the carried summary estimate
/// equal the built request exactly.
fn estimate_stage_history(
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
fn compact_stage_history(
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
    msg.role == Role::User && msg.origin == MessageOrigin::User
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

/// Advance `start` forward past any leading `role:"tool"` messages, so a window
/// beginning at the returned index never starts on a tool result orphaned from
/// its assistant `tool_calls` message (strict servers reject that). Returns
/// `msgs.len()` when everything from `start` on is tool results.
fn align_past_tool_results(msgs: &[ChatMessage], mut start: usize) -> usize {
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
/// [`tail_window`]'s alignment). That forward walk can consume the entire
/// budgeted window (e.g. the newest message is a lone tool result whose
/// call is now the oldest thing that fits) — in which case this returns
/// `msgs.len()`, meaning: keep nothing verbatim, summarize the whole turn.
/// That is still a valid, useful result (`compact` ends up with just
/// `[system, continuation]`), and never invalid: an empty tail can't orphan
/// anything. Returns `turn_start` when nothing is worth summarizing (the
/// turn already fits the budget, or `turn_start >= msgs.len()`).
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

/// Very rough token estimate (~4 characters per token) for `text`. Used only as
/// a fallback when the server reports no usage — good enough for the context bar
/// + auto-compaction, not for billing.
pub(crate) fn estimate_tokens(text: &str) -> u32 {
    (text.len() / 4) as u32
}

/// Estimate the prompt tokens of the request's `tools[]` block, on the same
/// ~4-bytes-per-token basis as [`estimate_tokens`]: each tool's name,
/// description and JSON-serialized parameter schema, plus a small per-tool
/// structural overhead for the wrapper object's keys.
///
/// These are counted because they *ride on every request*. hrdr advertises a
/// large tool surface whose schemas run to several thousand tokens, and the
/// server charges for them on every single call — so leaving them out of the
/// no-usage fallback understated `last_prompt_tokens` by a constant multi-thousand
/// token offset, exactly on the endpoints that have no counter of their own. That
/// figure drives auto-compaction, pruning and the frontends' context gauge, so the
/// omission made compaction fire late (a hard context-overflow 400, recoverable
/// only by burning a request) while the gauge quietly lied.
///
/// Serializing the schemas is not free, so callers estimate once per turn from
/// the `defs` the turn already built rather than per round.
pub(crate) fn estimate_tokens_in_tools(tools: &[ToolDef]) -> u32 {
    tools
        .iter()
        .map(|t| {
            let schema = serde_json::to_string(&t.function.parameters)
                .map(|s| s.len())
                .unwrap_or(0);
            (t.function.name.len() + t.function.description.len() + schema) as u32 / 4 + 4
        })
        .sum()
}

/// Estimate the prompt tokens of a whole request: each message's content and any
/// tool-call names/arguments, plus a small per-message overhead for the role and
/// structural tokens the chat template adds, plus what any attachments cost.
///
/// The attachments are counted because they contribute no *text*: a screenshot
/// costs the request more than a page of prose and was landing in this sum as
/// zero, so an image-heavy session's gauge read near-empty and its compaction
/// trigger fired late or never.
///
/// `target` is what an image costs where this history is going — the endpoint's
/// dialect, from `Client::token_target` at every call site that has an agent to
/// ask. The two dialects charge an image differently enough to move the
/// compaction trigger (a 4K screenshot is ~3× dearer on Anthropic than on
/// OpenAI), so pricing every attachment at the dearer one made an
/// OpenAI-endpoint session compact early on nothing but its own arithmetic. It
/// is a parameter rather than a property of the attachment because the same
/// bytes outlive any one estimate: a `/model` switch to another provider
/// re-prices the whole history.
///
/// Messages only — the `tools[]` block is [`estimate_tokens_in_tools`]'s job,
/// because it is per-turn state rather than per-message and callers cache it.
pub(crate) fn estimate_tokens_in_messages(messages: &[ChatMessage], target: TokenTarget) -> u32 {
    messages
        .iter()
        .map(|m| {
            let content = m.content.as_deref().map(str::len).unwrap_or(0);
            let calls = m
                .tool_calls
                .as_ref()
                .map(|tcs| {
                    tcs.iter()
                        .map(|c| c.function.name.len() + c.function.arguments.len())
                        .sum::<usize>()
                })
                .unwrap_or(0);
            let attached: u32 = m
                .attachments
                .iter()
                .map(|a| a.estimated_tokens(target))
                .fold(0, u32::saturating_add);
            ((content + calls) as u32 / 4 + 4).saturating_add(attached)
        })
        .sum()
}

impl Agent {
    /// Estimate the next request's prompt against a specific provider token
    /// target, including the tool schemas and provider-priced attachments.
    pub(crate) fn estimated_context_for(&self, target: TokenTarget) -> u32 {
        estimate_tokens_in_messages(&self.messages, target)
            .saturating_add(estimate_tokens_in_tools(&self.tools.defs()))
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
        // `false`: a fresh-session boundary announces every file it could not
        // load; compaction repeats on one session, so it raises only the ones that
        // were not skipped in the snapshot it replaces. The docs-changed flag
        // belongs to `/clear`, so it is kept rather than raised here.
        let docs_changed = self.project_docs_changed;
        self.refresh_system(false);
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

    /// This agent's own todo list and goal for the continuation message — a
    /// sub-agent's are its own, since it compacts through this same path.
    fn carried_lists(&self) -> Option<String> {
        let todos = self.todos_owned();
        let goal = self
            .goal()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        render_carried_lists(&todos, goal.as_ref())
    }

    /// What the request after a compaction starting the tail at `tail_start`
    /// would cost, tools aside: the system prompt, the continuation (framing
    /// and the carried lists, with the summary charged at the full output
    /// allowance instead) and the verbatim tail.
    pub(crate) fn projected_prompt_tokens(
        &self,
        reason: CompactionReason,
        tail_start: usize,
    ) -> u32 {
        let target = self.client.token_target();
        let continuation = ChatMessage::user(continuation_message(
            reason,
            tail_start < self.messages.len(),
            "",
            self.carried_lists().as_deref(),
        ));
        estimate_tokens_in_messages(&self.messages[..1], target)
            .saturating_add(estimate_tokens_in_messages(
                std::slice::from_ref(&continuation),
                target,
            ))
            .saturating_add(estimate_tokens_in_messages(
                &self.messages[tail_start..],
                target,
            ))
            .saturating_add(self.compact_output_allowance())
    }

    fn compact_output_allowance(&self) -> u32 {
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
    fn first_viable_compact_stage(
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

    /// Run one request to completion, returning the assistant message the model
    /// streamed back and what the call was billed. Silent: the shared
    /// [`drain_stream`] gets a no-op event sink.
    ///
    /// The whole message, not just its text, because the caller has to see
    /// whether the model called a tool — [`Agent::compact`] sends the session's
    /// `tools[]` for the prefix cache and must never execute what comes back.
    ///
    /// A parameter this endpoint rejects is dropped and the request retried,
    /// through the same [`Agent::drop_unsupported_param`] the turn path uses.
    /// The loop terminates because each rejection can be honoured once: a
    /// parameter already dropped makes the helper return `false` and the error
    /// propagate. No other 400 is retried here.
    async fn plain_completion<F: FnMut(AgentEvent)>(
        &mut self,
        req: Vec<ChatMessage>,
        defs: &[ToolDef],
        on_event: &mut F,
    ) -> Result<(ChatMessage, crate::usage::CallSpend)> {
        // Compaction can run before any normal turn (notably `/compact` after
        // resuming a process), so it cannot rely on `connect_stream` having
        // refreshed and injected ChatGPT OAuth. Do it at the actual request
        // boundary, after every no-op compaction exit and before cloning the
        // client. The non-OAuth branch also retains the shared helper's stale
        // account-header cleanup semantics.
        self.refresh_oauth_if_needed().await;
        loop {
            // NOTHING about the request parameters is overridden, and that is
            // the point: the compaction call has to be byte-identical to an
            // ordinary turn or the prefix cache [`Agent::compact`] exists to hit
            // is gone. Anthropic's invalidation table puts `output_config.effort`
            // and the `thinking` config in the same class as `tool_choice` —
            // each "always invalidates message blocks", and on models that
            // render the config ahead of them, `tools` and `system` too.
            //
            // `max_tokens` is not on that table itself, and this call used to cap
            // it as a runaway-summarizer guard. That guard was removed because on
            // the MANUAL thinking dialect the cap was not neutral: `thinking_budget`
            // in `hrdr-llm`'s Anthropic backend derives `thinking.budget_tokens`
            // from `max_tokens`, so capping the output rewrote the thinking block
            // and cost the cache on every one of those models. The summarizer now
            // runs with the session's own allowance, which is what makes the
            // request identical; a summary that runs to that limit is still
            // refused rather than accepted truncated, below.
            let client = self.client.clone();
            let output_cap = client.params().max_tokens;
            match self
                .plain_completion_inner(&client, &req, defs, output_cap, on_event)
                .await
            {
                Err(error) if self.drop_unsupported_param(&error) => continue,
                result => return result,
            }
        }
    }

    async fn plain_completion_inner<F: FnMut(AgentEvent)>(
        &mut self,
        client: &hrdr_llm::Client,
        req: &[ChatMessage],
        defs: &[ToolDef],
        output_cap: Option<u32>,
        on_event: &mut F,
    ) -> Result<(ChatMessage, crate::usage::CallSpend)> {
        self.last_request_at = Some(std::time::Instant::now());
        let mut stream = client.chat_stream(req, defs).await?;
        // The stream's own sink is a no-op — the summary's text is not the
        // user's to read — but the round is TIMED like any other, because its
        // tokens are reported below and throughput measured over tokens with
        // no time against them is not throughput.
        let drained = drain_stream(&mut stream, &mut |_| {}).await?;
        let acc = drained.acc;
        // The compaction request carries the session's own `tools[]` — the same
        // surface a normal round pays for, and the same estimate when the server
        // reports no usage.
        let spend = self
            .account_usage(&acc, estimate_tokens_in_tools(defs))
            .await;
        // Emitted per ATTEMPT, not once per compaction. A retry after the model
        // answered with a tool call is a billed call like any other, and the
        // counters have to see it or they under-report exactly when compaction
        // cost most.
        let reasoning_tokens = acc.usage.as_ref().and_then(|u| u.reasoning_tokens());
        self.record_usage_ledger(
            spend.prompt_tokens,
            spend.completion_tokens,
            spend.cached_prompt_tokens,
            spend.cache_creation_tokens,
            reasoning_tokens,
            spend.cost_usd,
        );
        on_event(AgentEvent::Usage {
            prompt_tokens: spend.prompt_tokens,
            completion_tokens: spend.completion_tokens,
            decode_ms: drained.decode.as_millis().min(u32::MAX as u128) as u32,
            cached_prompt_tokens: spend.cached_prompt_tokens,
            cache_creation_tokens: spend.cache_creation_tokens,
            reasoning_tokens,
            cost_usd: spend.cost_usd,
            session_cost_usd: spend.session_cost_usd,
            cost_partial: self.session_cost_partial(),
            rate_limits: spend.rate_limits,
            quota: spend.quota.clone(),
        });
        // A summary cut off at the output cap is the one truncation that must
        // never be accepted quietly: this text REPLACES the conversation, so
        // half of it is not a degraded answer but a permanently missing half of
        // the session — and it would read as complete to every later turn.
        // Refusing leaves the real history in place, which is recoverable.
        if acc.truncated() {
            if let Some(output_cap) = output_cap {
                bail!(
                    "the summary was cut off at the output limit ({output_cap} tokens) — \
                     refusing to replace the conversation with a partial summary"
                );
            }
            bail!(
                "the uncapped summary ended at the model's output limit — refusing to replace \
                 the conversation with a partial summary"
            );
        }
        Ok((acc.into_message(), spend))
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
    pub(crate) async fn maybe_self_compact<F: FnMut(AgentEvent)>(
        &mut self,
        tool_tokens: u32,
        on_event: &mut F,
    ) {
        if !self.auto_compact {
            return;
        }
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
        let threshold = policy.threshold();
        // Report a configured size that cannot be used as written — clamped,
        // below the floor, or with no room — once per decision. The latch covers
        // every input to that decision (window, reserve, floor), so a model
        // switch or a reload reports again exactly when the answer changes.
        let noted = (policy.window, policy.reserved, policy.floor);
        if let Some(size) = self.auto_compact_size
            && self.auto_compact_size_noted != Some(noted)
            && let Some(notice) = threshold.and_then(|t| t.notice(size, policy.window))
        {
            self.auto_compact_size_noted = Some(noted);
            on_event(AgentEvent::Notice(notice));
        }
        if !should_auto_compact(effective_prompt_tokens, &policy) {
            return;
        }
        if self.self_compact_suppressed(effective_prompt_tokens) {
            return;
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
                    "could not compact a filling context ({e}) — continuing"
                )));
            }
        }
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
    fn self_compact_retry_growth(&self) -> u32 {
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

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::mock_server::assistant_with_calls;
    use crate::{DEFAULT_PRESERVE_RECENT_TOKENS, DEFAULT_TAIL_TURNS};
    use hrdr_llm::ChatMessage;

    fn policy(
        size: Option<AutoCompactSize>,
        window: Option<u32>,
        reserved: u32,
        floor: u32,
    ) -> CompactionPolicy {
        CompactionPolicy {
            enabled: true,
            size,
            window,
            reserved,
            floor,
        }
    }

    #[test]
    fn cache_expiry_due_covers_the_lead_window_and_the_twenty_percent_floor() {
        let now = Instant::now();
        let ttl = Some(Duration::from_secs(300));
        let inside = now.checked_sub(Duration::from_secs(250));
        let check = |elapsed_secs: u64, window: Option<u32>, estimate: u32| {
            cache_expiry_due(
                now,
                now.checked_sub(Duration::from_secs(elapsed_secs)),
                None,
                ttl,
                window,
                estimate,
            )
        };
        // 50s remain: inside the 60s lead, at exactly the 20% floor.
        assert!(cache_expiry_due(
            now,
            inside,
            None,
            ttl,
            Some(100_000),
            20_000
        ));
        assert!(!cache_expiry_due(
            now,
            inside,
            None,
            ttl,
            Some(100_000),
            19_999
        ));
        // 61s left is outside the lead; exactly 60s is inside.
        assert!(!check(239, Some(100_000), 50_000));
        assert!(check(240, Some(100_000), 50_000));
        // Expired: the summary would read at full price.
        assert!(!check(300, Some(100_000), 50_000));
        // No TTL, no request, and no window all keep the trigger off.
        assert!(!cache_expiry_due(
            now,
            inside,
            None,
            None,
            Some(100_000),
            50_000
        ));
        assert!(!cache_expiry_due(
            now,
            None,
            None,
            ttl,
            Some(100_000),
            50_000
        ));
        assert!(!cache_expiry_due(now, inside, None, ttl, None, 50_000));
        // A window already summarized is not summarized twice.
        assert!(!cache_expiry_due(
            now,
            inside,
            inside,
            ttl,
            Some(100_000),
            50_000
        ));
    }

    #[test]
    fn auto_compact_threshold_resolves_a_share_and_a_count() {
        const WINDOW: u32 = 200_000;
        const RESERVED: u32 = 16_384;
        const FLOOR: u32 = 16_384;
        // Context-full trigger = 200_000 − 16_384.
        let threshold = |size| auto_compact_threshold(size, Some(WINDOW), RESERVED, FLOOR);

        assert_eq!(
            threshold(AutoCompactSize::Percent(50)),
            AutoCompactThreshold::At(100_000)
        );
        assert_eq!(
            threshold(AutoCompactSize::Tokens(120_000)),
            AutoCompactThreshold::At(120_000)
        );
        assert_eq!(
            threshold(AutoCompactSize::Percent(100)),
            AutoCompactThreshold::Clamped {
                at: 183_616,
                requested: 200_000,
            }
        );
        assert_eq!(
            threshold(AutoCompactSize::Tokens(1_000_000)),
            AutoCompactThreshold::Clamped {
                at: 183_616,
                requested: 1_000_000,
            }
        );

        // The clamped value says exactly what it did, once.
        let clamped = threshold(AutoCompactSize::Percent(100));
        assert_eq!(
            clamped.notice(AutoCompactSize::Percent(100), Some(WINDOW)),
            Some(
                "auto_compact_size = 100% is above this model's context-full trigger — \
                 compacting at 183616 of 200000 tokens instead"
                    .to_string()
            )
        );
        assert_eq!(clamped.at(), Some(183_616));
        // A value used as written says nothing.
        assert_eq!(
            threshold(AutoCompactSize::Percent(50))
                .notice(AutoCompactSize::Percent(50), Some(WINDOW)),
            None
        );
    }

    #[test]
    fn auto_compact_threshold_defers_a_share_without_a_window() {
        assert_eq!(
            auto_compact_threshold(AutoCompactSize::Percent(50), None, 16_384, 16_384),
            AutoCompactThreshold::Defer
        );
        assert_eq!(
            auto_compact_threshold(AutoCompactSize::Percent(50), None, 16_384, 16_384)
                .notice(AutoCompactSize::Percent(50), None),
            None
        );
    }

    #[test]
    fn auto_compact_threshold_refuses_a_threshold_it_cannot_use() {
        // 1% of a 64k window is below the floor.
        let below =
            auto_compact_threshold(AutoCompactSize::Percent(1), Some(64_000), 1_000, 16_384);
        assert_eq!(
            below,
            AutoCompactThreshold::BelowFloor {
                resolved: 640,
                floor: 16_384,
            }
        );
        assert_eq!(
            below.notice(AutoCompactSize::Percent(1), Some(64_000)),
            Some(
                "auto_compact_size = 1% resolves to 640 tokens, below the 16384-token \
                 minimum — ignored; compaction keeps the context-full trigger"
                    .to_string()
            )
        );
        assert_eq!(below.at(), None);

        // The reserve is clamped to a quarter of this window (5_000), so the
        // context-full trigger is 15_000 — itself below the floor: there is
        // nowhere safe to put a threshold.
        let no_room = auto_compact_threshold(
            AutoCompactSize::Tokens(18_000),
            Some(20_000),
            16_384,
            16_384,
        );
        assert_eq!(
            no_room,
            AutoCompactThreshold::NoRoom {
                trigger: 15_000,
                floor: 16_384,
            }
        );
        assert_eq!(
            no_room.notice(AutoCompactSize::Tokens(18_000), Some(20_000)),
            Some(
                "auto_compact_size cannot apply to this 20000-token window: no safe threshold \
                 exists below its context-full trigger (15000 tokens) — leaving compaction at \
                 the context-full trigger"
                    .to_string()
            )
        );
        assert_eq!(no_room.at(), None);
    }

    #[test]
    fn should_auto_compact_fires_at_the_configured_size_on_both_sides() {
        let configured = policy(
            Some(AutoCompactSize::Tokens(100_000)),
            Some(200_000),
            16_384,
            16_384,
        );
        assert!(should_auto_compact(Some(100_000), &configured));
        assert!(!should_auto_compact(Some(99_999), &configured));

        // Unset keeps the context-full trigger.
        let unset = policy(None, Some(200_000), 16_384, 16_384);
        assert!(!should_auto_compact(Some(100_000), &unset));
        assert!(should_auto_compact(Some(183_616), &unset));
    }

    #[test]
    fn should_auto_compact_is_unchanged_when_no_size_is_configured() {
        // Reserved 200 → fires at window − reserved = 800.
        let p = policy(None, Some(1_000), 200, 16_384);
        assert!(should_auto_compact(Some(800), &p));
        assert!(should_auto_compact(Some(950), &p));
        assert!(!should_auto_compact(Some(799), &p));
        assert!(!should_auto_compact(None, &p));
        assert!(!should_auto_compact(
            Some(999),
            &policy(None, None, 200, 16_384)
        ));

        // Reserved larger than a quarter-window is clamped, so the trigger never
        // collapses to 0: window 1000 fires at 75% (750), not 0.
        assert!(should_auto_compact(
            Some(750),
            &policy(None, Some(1_000), 5_000, 16_384)
        ));
        assert!(!should_auto_compact(
            Some(749),
            &policy(None, Some(1_000), 5_000, 16_384)
        ));

        // A zero window still means "don't".
        assert!(!should_auto_compact(
            Some(1),
            &policy(None, Some(0), 0, 16_384)
        ));
    }

    #[test]
    fn should_auto_compact_is_inert_when_auto_compact_is_off() {
        let mut p = policy(
            Some(AutoCompactSize::Tokens(1)),
            Some(200_000),
            16_384,
            16_384,
        );
        p.enabled = false;
        assert!(!should_auto_compact(Some(1_000_000), &p));

        let mut p = policy(None, Some(1_000), 200, 16_384);
        p.enabled = false;
        assert!(!should_auto_compact(Some(1_000), &p));
    }

    /// A refused size falls back to the exact context-full trigger — not the
    /// floor, not zero — and a share with no window has nothing to fire at.
    #[test]
    fn a_refused_size_fires_at_the_context_full_trigger() {
        let policy = |size, window| CompactionPolicy {
            enabled: true,
            size,
            window,
            reserved: 16_384,
            floor: 16_384,
        };
        assert_eq!(
            policy(Some(AutoCompactSize::Percent(1)), Some(64_000)).fire_at(),
            Some(48_000),
            "1% of 64k is below the floor, so the trigger (64k − 16k) applies"
        );
        assert_eq!(
            policy(Some(AutoCompactSize::Tokens(18_000)), Some(20_000)).fire_at(),
            Some(15_000),
            "no room above the floor: the trigger applies, as its notice says"
        );
        assert_eq!(
            policy(Some(AutoCompactSize::Percent(50)), None).fire_at(),
            None,
            "a share without a window defers"
        );
        assert_eq!(
            policy(Some(AutoCompactSize::Tokens(1_000)), None).fire_at(),
            None,
            "an absolute below the floor with no window has nothing to fall back to"
        );
        assert_eq!(
            policy(None, Some(64_000)).fire_at(),
            Some(48_000),
            "unset keeps today's trigger"
        );
    }

    #[test]
    fn should_auto_compact_accepts_an_absolute_size_without_a_window() {
        let p = policy(Some(AutoCompactSize::Tokens(50_000)), None, 16_384, 16_384);
        assert_eq!(p.threshold(), Some(AutoCompactThreshold::At(50_000)));
        assert!(!should_auto_compact(Some(49_999), &p));
        assert!(should_auto_compact(Some(50_000), &p));
    }

    /// A message of roughly `tokens` estimated size (~4 bytes per token).
    fn sized(role: Role, tokens: usize) -> ChatMessage {
        let body = "x".repeat(tokens * 4);
        match role {
            Role::Tool => ChatMessage::tool_result("call-1", body),
            Role::User => ChatMessage::user(body),
            _ => ChatMessage::assistant(body),
        }
    }

    /// A PNG whose `IHDR` declares `width × height`, so it has a real visual
    /// cost rather than the unreadable-header fallback.
    pub(crate) fn png_sized(width: u32, height: u32) -> Vec<u8> {
        let mut v = b"\x89PNG\r\n\x1a\n".to_vec();
        v.extend_from_slice(&13u32.to_be_bytes());
        v.extend_from_slice(b"IHDR");
        v.extend_from_slice(&width.to_be_bytes());
        v.extend_from_slice(&height.to_be_bytes());
        v.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
        v
    }

    /// An attachment weighs on the estimate, because it weighs on the request:
    /// it contributes no text at all, so before this a screenshot-heavy history
    /// was measured as if the screenshots were not there.
    #[test]
    fn the_estimator_counts_what_attachments_cost() {
        let plain = ChatMessage::user("look at this");
        let text_only =
            estimate_tokens_in_messages(std::slice::from_ref(&plain), TokenTarget::Anthropic);

        let shot = hrdr_llm::media::Attachment::new(
            png_sized(1_000, 1_000),
            hrdr_llm::media::MediaType::Png,
            "shot.png",
        )
        .expect("a valid png");
        let cost = shot.estimated_tokens(TokenTarget::Anthropic);
        assert!(cost > 1_000, "a 1000x1000 image is not a rounding error");

        let mut with_image = plain.clone();
        with_image.attachments = vec![shot.clone(), shot];
        assert_eq!(
            estimate_tokens_in_messages(std::slice::from_ref(&with_image), TokenTarget::Anthropic),
            text_only + 2 * cost,
            "every attachment on the message counts, and the text still does"
        );

        // And the target reaches the attachments rather than being carried and
        // dropped: the same two images cost 36×36 patches of 28 px each on
        // Anthropic and 32×32 patches of 32 px each on OpenAI, with the text
        // unchanged between them.
        let openai = estimate_tokens_in_messages(
            std::slice::from_ref(&with_image),
            hrdr_llm::TokenTarget::OpenAi,
        );
        assert_eq!(openai, text_only + 2 * 32 * 32);
        assert_eq!(cost, 36 * 36);
        assert!(
            openai < text_only + 2 * cost,
            "an OpenAI-bound history is not charged Anthropic's patch size"
        );

        // A message with no attachments estimates exactly what it always did:
        // its text over four bytes, plus the per-message structural overhead.
        assert_eq!(text_only, ("look at this".len() / 4 + 4) as u32);
    }

    /// The stage ladder: full history, elided tool results, then successively
    /// smaller tails — and the elision is computed once and reused, not rebuilt
    /// per stage.
    #[test]
    fn compact_stage_history_shrinks_and_memoizes_the_elision() {
        let full: Vec<ChatMessage> = (0..8)
            .map(|i| {
                if i % 2 == 0 {
                    sized(Role::User, 100)
                } else {
                    sized(Role::Tool, 1_000)
                }
            })
            .collect();
        let mut elided = None;

        let whole = compact_stage_history(ShrinkStage::Full, &full, &mut elided);
        assert_eq!(whole.len(), full.len(), "the first stage is the whole head");
        assert!(
            elided.is_none(),
            "the first stage must not pay for the elision"
        );

        let elided_stage = compact_stage_history(ShrinkStage::Elided, &full, &mut elided);
        assert_eq!(
            elided_stage.len(),
            full.len(),
            "elision keeps every message"
        );
        assert!(elided.is_some(), "the elided copy is memoized");
        assert!(
            estimate_tokens_in_messages(&elided_stage, TokenTarget::Anthropic)
                < estimate_tokens_in_messages(&whole, TokenTarget::Anthropic),
            "eliding tool results must shrink the request"
        );

        // Each later stage keeps a smaller tail, and none of them rebuilds the
        // elided copy (the memo is already populated and is reused as-is).
        let half = compact_stage_history(ShrinkStage::Half, &full, &mut elided);
        let quarter = compact_stage_history(ShrinkStage::Quarter, &full, &mut elided);
        assert!(half.len() <= elided_stage.len());
        assert!(quarter.len() <= half.len());

        // The ladder ends, and that is how the escalation knows to stop rather
        // than by comparing against a bound written down somewhere else.
        assert_eq!(ShrinkStage::Eighth.next(), None);
        assert_eq!(ShrinkStage::LADDER.last(), Some(&ShrinkStage::Eighth));
    }

    /// The sizing estimator (`estimate_stage_history`) must agree with actually
    /// building each stage's history and counting it — it exists to avoid those
    /// builds, so a drift between the two would start the ladder at the wrong
    /// rung. Asserted across every stage on a history with tool results, with
    /// and without a prior compaction summary (the case that exercises the
    /// carry logic).
    #[test]
    fn the_ladder_estimator_matches_the_built_histories() {
        let with_summary: Vec<ChatMessage> = {
            let mut v = vec![ChatMessage {
                origin: MessageOrigin::Summary(CompactionReason::ContextOverflow),
                ..ChatMessage::user("EVERYTHING BEFORE THE LAST COMPACTION")
            }];
            v.extend((0..16).map(|i| {
                if i % 2 == 0 {
                    sized(Role::User, 100)
                } else {
                    sized(Role::Tool, 1_000)
                }
            }));
            v
        };

        for full in [with_summary.clone(), with_summary[1..].to_vec()] {
            for stage in ShrinkStage::LADDER {
                let mut built_elided = None;
                let built = compact_stage_history(stage, &full, &mut built_elided);
                let mut est_elided = None;
                let estimate =
                    estimate_stage_history(stage, &full, &mut est_elided, TokenTarget::Anthropic);
                assert_eq!(
                    estimate,
                    estimate_tokens_in_messages(&built, TokenTarget::Anthropic),
                    "{}: the estimator agrees with the built history",
                    stage.label()
                );
            }
        }
    }

    /// A shrink stage drops the front of the history — but never the previous
    /// compaction's summary.
    ///
    /// That summary is the only record of everything before the last
    /// compaction, and `compact` replaces it whatever the summarizer saw. Let a
    /// shrink window drop it and the older half of the session is gone with
    /// nothing erroring: the history simply starts later than it used to.
    #[test]
    fn a_shrink_stage_carries_the_previous_summary_it_would_otherwise_drop() {
        let mut full = vec![ChatMessage {
            origin: MessageOrigin::Summary(CompactionReason::ContextOverflow),
            ..ChatMessage::user("EVERYTHING BEFORE THE LAST COMPACTION")
        }];
        full.extend((0..16).map(|i| {
            if i % 2 == 0 {
                sized(Role::User, 100)
            } else {
                sized(Role::Tool, 1_000)
            }
        }));

        let carried = |stage: ShrinkStage| -> Vec<ChatMessage> {
            let mut elided = None;
            compact_stage_history(stage, &full, &mut elided)
        };
        // The first two stages send every message, so the summary is already
        // there.
        for stage in [ShrinkStage::Full, ShrinkStage::Elided] {
            assert_eq!(carried(stage).len(), full.len(), "{}", stage.label());
        }
        // The windowing stages cut the front. Each must still open with the
        // summary, and must not have grown a second copy of it.
        for stage in [ShrinkStage::Half, ShrinkStage::Quarter, ShrinkStage::Eighth] {
            let label = stage.label();
            let history = carried(stage);
            assert!(
                history.len() < full.len(),
                "precondition: the {label} stage shrinks the history"
            );
            assert_eq!(
                history[0].origin,
                MessageOrigin::Summary(CompactionReason::ContextOverflow),
                "the {label} stage dropped the only record of the older session"
            );
            assert_eq!(
                history
                    .iter()
                    .filter(|m| matches!(m.origin, MessageOrigin::Summary(_)))
                    .count(),
                1,
                "the {label} stage carried it twice"
            );
        }

        // A history with no prior summary is untouched: nothing is prepended to
        // the window just because it was cut.
        let plain: Vec<ChatMessage> = full[1..].to_vec();
        let mut elided = None;
        let history = compact_stage_history(ShrinkStage::Eighth, &plain, &mut elided);
        assert!(
            history
                .iter()
                .all(|m| !matches!(m.origin, MessageOrigin::Summary(_))),
            "nothing to carry, nothing carried"
        );
    }

    /// The notice says what it took to get the summary, because that is what
    /// decides how to read its cache fraction.
    ///
    /// The same percentage means opposite things depending on two facts the
    /// line used to omit. Below `Full` the request rewrites message bodies, so
    /// a near-zero reading is the shrink ladder working, not the cache failing.
    /// And after a retry the winning attempt's prefix was warmed by the
    /// identical attempt before it, so a near-total reading may say nothing
    /// about the live session's prefix at all. Neither is decoration: without
    /// them a reader cannot tell a healthy compaction from a broken one, which
    /// is the only reason the fraction is printed.
    #[test]
    fn the_notice_says_what_it_took_to_produce_the_summary() {
        let report = |stage, attempts| CompactionReport {
            reason: CompactionReason::ContextOverflow,
            before: 40,
            after: 6,
            context_after: 0,
            prompt_tokens: 1_000,
            cached_prompt_tokens: Some(30),
            output_tokens: 900,
            cost_usd: None,
            stage,
            attempts,
        };

        // The plain case says neither — one attempt at the full history is what
        // every healthy compaction does, and naming it would be noise.
        let plain = report(ShrinkStage::Full, 1).notice();
        assert!(!plain.contains("attempts"), "{plain}");
        assert!(!plain.contains("stage"), "{plain}");
        assert!(plain.contains("3% from cache"), "{plain}");

        // A rescue that escalated: the stage explains the 3%.
        let escalated = report(ShrinkStage::Quarter, 1).notice();
        assert!(
            escalated.contains("quarter-history stage"),
            "a low cache fraction below the full stage is expected, and the line \
             has to say so: {escalated}"
        );
        assert!(!escalated.contains("attempts"), "{escalated}");

        // A retried one: the attempt count explains a fraction that may have
        // been warmed by the previous attempt rather than by the session.
        let retried = report(ShrinkStage::Full, 2).notice();
        assert!(retried.contains("2 attempts"), "{retried}");
        assert!(!retried.contains("stage"), "{retried}");

        // Both, and they read as one clause rather than two stray fields.
        let both = report(ShrinkStage::Eighth, 3).notice();
        assert!(both.contains("3 attempts, eighth-history stage"), "{both}");
    }

    /// The reinjected summary is framed as a RECORD, and says which of the two
    /// accounts of the overlapping messages wins.
    ///
    /// Without framing, a model with no memory of the conversation reads the
    /// summary as a plan and redoes finished work — the characteristic failure
    /// of a compacted agent. And since the summarization request now covers the
    /// whole history rather than just the head, the tail is described by the
    /// summary AND present verbatim; the model has to be told which to trust.
    #[test]
    fn the_reinjected_summary_is_framed_for_the_model_that_reads_it() {
        let framed = continuation_framing(CompactionReason::UserRequested, true);
        assert!(framed.contains("at the user's request"), "{framed}");
        assert!(
            framed.contains("record of what has already happened, not a plan"),
            "{framed}"
        );
        assert!(framed.contains("do not repeat it"), "{framed}");
        assert!(
            framed.contains("verbatim messages are authoritative"),
            "the tail wins where the two overlap: {framed}"
        );

        // No tail kept: there is nothing for the summary to disagree with, so
        // the precedence sentence would be describing messages that aren't there.
        let no_tail = continuation_framing(CompactionReason::ContextOverflow, false);
        assert!(no_tail.contains("exceeded the context window"), "{no_tail}");
        assert!(!no_tail.contains("verbatim"), "{no_tail}");

        // The opening states the real trigger — "ran out of context" is simply
        // untrue of a compaction the user chose to run.
        assert!(
            continuation_framing(CompactionReason::ContextFilling, true)
                .contains("filling the context window")
        );
        let switching = continuation_framing(CompactionReason::ModelSwitch, true);
        assert!(switching.contains("move to a model"), "{switching}");
        assert!(
            CompactionReason::ModelSwitch
                .as_str()
                .contains("switching models")
        );
    }

    fn todo(id: u64, status: &str, content: &str) -> TodoItem {
        TodoItem {
            content: content.to_string(),
            id,
            status: status.to_string(),
            evidence: None,
            waits_on: None,
        }
    }

    fn goal(status: hrdr_tools::GoalStatus, content: &str) -> Goal {
        Goal {
            content: content.to_string(),
            status,
        }
    }

    /// The carried section lists every open todo with its id, status and wait
    /// links, counts the finished ones instead of listing them, lists the
    /// goal, and tells the model the list is authoritative.
    #[test]
    fn the_carried_lists_show_open_todos_and_the_goal_and_count_the_finished() {
        use hrdr_tools::GoalStatus::{Paused, Pending};
        let waiting = TodoItem {
            waits_on: Some(3),
            ..todo(7, "pending", "ship the release")
        };
        let todos = [
            todo(3, "in_progress", "fix the parser"),
            waiting,
            todo(4, "completed", "FINISHED_ITEM"),
            todo(5, "cancelled", "CANCELLED_ITEM"),
        ];
        let paused = goal(Paused, "rewrite the docs");
        let text = render_carried_lists(&todos, Some(&paused)).expect("open items are carried");
        assert!(text.starts_with("<session_lists>"), "{text}");
        assert!(text.ends_with("</session_lists>"), "{text}");
        assert!(text.contains("authoritative"), "{text}");
        assert!(text.contains("never rebuild the list"), "{text}");
        // `todo_update` changes only what it names, so the section says the
        // todos it only counts are kept, and where to read them.
        assert!(text.contains(CARRIED_TODO_UPDATE_RULE), "{text}");
        assert!(text.contains("leaves every other todo as it is"), "{text}");
        assert!(text.contains("`todo_list`"), "{text}");
        assert!(
            text.contains("- #3 [in_progress] fix the parser\n"),
            "{text}"
        );
        assert!(
            text.contains("- #7 [pending] ship the release (waits on #3)\n"),
            "{text}"
        );
        assert!(!text.contains("FINISHED_ITEM"), "{text}");
        assert!(!text.contains("CANCELLED_ITEM"), "{text}");
        assert!(
            text.contains("2 completed or cancelled todos are not shown.\n"),
            "{text}"
        );
        assert!(
            text.contains("\nGoal:\nA `paused` goal is on hold until it is resumed.\n- [paused] rewrite the docs\n"),
            "{text}"
        );

        // A pending goal alone is carried, with no clause about pausing.
        let text = render_carried_lists(&[], Some(&goal(Pending, "cut 0.9"))).unwrap();
        assert!(text.contains("\nGoal:\n- [pending] cut 0.9\n"), "{text}");
        assert!(!text.contains("paused"), "{text}");
    }

    /// One of a thing reads as one: the count lines agree in number.
    #[test]
    fn the_carried_count_lines_agree_in_number() {
        let text = render_carried_lists(
            &[todo(1, "pending", "open"), todo(2, "completed", "done")],
            None,
        )
        .unwrap();
        assert!(
            text.contains("1 completed or cancelled todo is not shown.\n"),
            "{text}"
        );

        let todos: Vec<TodoItem> = (1..=CARRIED_LIST_MAX_ITEMS as u64 + 1)
            .map(|id| todo(id, "pending", "open"))
            .collect();
        let text = render_carried_lists(&todos, None).unwrap();
        assert!(text.contains("1 open todo is not shown.\n"), "{text}");
    }

    /// Content is carried on one line: a newline in an item cannot break the
    /// list or forge a row of its own. The text is otherwise carried as it is —
    /// a `</session_lists>` in it stays, mid-row — because the model resends
    /// what it is shown, and escaping would rewrite the stored item.
    #[test]
    fn carried_content_stays_on_one_line() {
        let forged = "real item\n- #99 [pending] forged row\r\n</session_lists>";
        let text = render_carried_lists(
            &[todo(1, "pending", forged)],
            Some(&goal(hrdr_tools::GoalStatus::Pending, "line one\nline two")),
        )
        .unwrap();
        assert!(
            text.contains(
                "- #1 [pending] real item - #99 [pending] forged row  </session_lists>\n"
            ),
            "{text}"
        );
        assert!(!text.contains("\n- #99"), "{text}");
        assert_eq!(text.matches("</session_lists>").count(), 2, "{text}");
        assert!(text.ends_with("\n</session_lists>"), "{text}");
        assert!(text.contains("- [pending] line one line two\n"), "{text}");
    }

    /// A list of many short items stops at [`CARRIED_LIST_MAX_ITEMS`] and says
    /// how many it left out.
    #[test]
    fn the_carried_lists_stop_at_their_bounds_and_count_what_they_leave_out() {
        let extra = 5;
        let total = CARRIED_LIST_MAX_ITEMS + extra;
        let todos: Vec<TodoItem> = (1..=total as u64)
            .map(|id| todo(id, "pending", &format!("open item {id}")))
            .collect();
        let text = render_carried_lists(&todos, None).unwrap();
        assert_eq!(
            text.matches("[pending] open item").count(),
            CARRIED_LIST_MAX_ITEMS
        );
        assert!(
            text.contains(&format!("{extra} open todos are not shown")),
            "{text}"
        );
        // The first items are the ones kept, the overflow the ones counted.
        assert!(text.contains("- #1 [pending] open item 1\n"), "{text}");
        assert!(!text.contains(&format!("open item {total}\n")), "{text}");
    }

    /// An item is shown whole or not at all — never cut, since a model that
    /// rewords an item from what it is shown would store the cut text — and a
    /// list of long items stops at
    /// [`CARRIED_LIST_MAX_CHARS`] and counts the rest.
    #[test]
    fn a_carried_item_is_shown_whole_or_not_at_all_within_the_size_budget() {
        // Each row is a little over a quarter of the budget, so three fit and
        // the fourth would pass it.
        let body = |id: u64| format!("item{id}:{}", "é".repeat(CARRIED_LIST_MAX_CHARS / 4));
        let todos: Vec<TodoItem> = (1..=6).map(|id| todo(id, "pending", &body(id))).collect();
        let text = render_carried_lists(&todos, None).unwrap();
        for id in 1..=3 {
            assert!(
                text.contains(&format!("- #{id} [pending] {}\n", body(id))),
                "todo #{id} shown whole"
            );
        }
        for id in 4..=6 {
            assert!(
                !text.contains(&format!("item{id}:")),
                "todo #{id} not shown"
            );
        }
        assert!(text.contains("3 open todos are not shown.\n"), "{text}");
        let row_chars = |heading: &str, end: &str| {
            let from = text.find(heading).unwrap() + heading.len();
            let to = from + text[from..].find(end).unwrap();
            text[from..to].chars().count()
        };
        assert!(row_chars("Todos (open):\n", "3 open todos") <= CARRIED_LIST_MAX_CHARS);

        // One item bigger than the whole budget is counted, not cut.
        let huge = "x".repeat(CARRIED_LIST_MAX_CHARS + 1);
        let text = render_carried_lists(&[todo(1, "pending", &huge)], None).unwrap();
        assert!(!text.contains("xxxx"), "no part of it is shown");
        assert!(text.contains("1 open todo is not shown.\n"), "{text}");
        assert!(!text.contains('…'), "{text}");

        // A goal that big is not cut either: the section says it is set and
        // where to read it.
        let huge_goal = goal(hrdr_tools::GoalStatus::Pending, &huge);
        let text = render_carried_lists(&[], Some(&huge_goal)).unwrap();
        assert!(!text.contains("xxxx"), "no part of the goal is shown");
        assert!(
            text.contains("The goal is set but too long to show; read it with `goal_show`.\n"),
            "{text}"
        );
    }

    /// No open todo and no goal means no section at all — not an empty one —
    /// whatever finished items the store still holds.
    #[test]
    fn nothing_is_carried_without_an_open_todo_or_a_goal() {
        assert_eq!(render_carried_lists(&[], None), None);
        assert_eq!(
            render_carried_lists(
                &[
                    todo(1, "completed", "done"),
                    todo(2, "cancelled", "dropped")
                ],
                None,
            ),
            None
        );
        assert_eq!(
            continuation_message(CompactionReason::UserRequested, true, "SUMMARY", None),
            format!(
                "{}\n\nSUMMARY",
                continuation_framing(CompactionReason::UserRequested, true)
            )
        );
    }

    /// Pre-sizing skips the stages that cannot fit, so a doomed request is never
    /// uploaded — but only when a window is actually known, and it never
    /// over-shrinks past the last stage.
    #[test]
    fn first_viable_stage_skips_what_cannot_fit() {
        let mut agent = crate::Agent::new(crate::AgentConfig::default()).unwrap();
        // ~40k estimated tokens of tool output in the history.
        let full: Vec<ChatMessage> = (0..10)
            .map(|i| {
                if i % 2 == 0 {
                    sized(Role::User, 50)
                } else {
                    sized(Role::Tool, 8_000)
                }
            })
            .collect();

        // No window: nothing to size against, so behaviour is unchanged.
        agent.set_context_window(None);
        let mut elided = None;
        assert_eq!(
            agent.first_viable_compact_stage(&full, &mut elided, 0),
            ShrinkStage::Full
        );

        // A window with ample room for the whole history still starts at 0.
        agent.set_context_window(Some(400_000));
        let mut elided = None;
        assert_eq!(
            agent.first_viable_compact_stage(&full, &mut elided, 0),
            ShrinkStage::Full
        );

        // Headroom tracks the session's own output allowance rather than a
        // fixed cap, so read it off the agent instead of restating it here.
        let headroom = |agent: &crate::Agent| {
            agent
                .client
                .params()
                .max_tokens
                .unwrap_or(COMPACT_ASSUMED_OUTPUT_TOKENS)
                .saturating_add(COMPACT_INPUT_SLACK)
        };

        // A window the whole history cannot fit skips straight past the first
        // stage.
        let window = headroom(&agent) + 20_000;
        agent.set_context_window(Some(window));
        let mut elided = None;
        let stage = agent.first_viable_compact_stage(&full, &mut elided, 0);
        assert!(
            stage.rewrites_the_prompt(),
            "a doomed first stage must be skipped, got {stage:?}"
        );

        // The prefix — system prompt and tools — rides on every stage, so it
        // comes off the budget: a window that fits the history alone does not
        // fit it once the prefix is charged.
        let window = headroom(&agent) + 60_000;
        agent.set_context_window(Some(window));
        let mut elided = None;
        assert_eq!(
            agent.first_viable_compact_stage(&full, &mut elided, 0),
            ShrinkStage::Full
        );
        let mut elided = None;
        assert!(
            agent
                .first_viable_compact_stage(&full, &mut elided, 40_000)
                .rewrites_the_prompt(),
            "the prefix must be charged against the same budget"
        );

        // The summarizer runs with the session's own `max_tokens` (nothing caps
        // it any more), so the allowance it reserves has to move with it: the
        // window that just fit at the smaller allowance stops fitting once the
        // session asks for more output.
        let params = hrdr_llm::RequestParams {
            max_tokens: Some(headroom(&agent) + 40_000),
            ..agent.client.params().clone()
        };
        agent.client.set_params(params);
        let mut elided = None;
        assert!(
            agent
                .first_viable_compact_stage(&full, &mut elided, 0)
                .rewrites_the_prompt(),
            "the output allowance must be charged against the same budget"
        );

        // A window smaller than the headroom has nothing to size against and
        // must not throw the history away on a guess.
        agent.set_context_window(Some(1_000));
        let mut elided = None;
        assert_eq!(
            agent.first_viable_compact_stage(&full, &mut elided, 0),
            ShrinkStage::Full
        );
    }

    #[test]
    fn token_estimate_scales_with_content() {
        use super::{estimate_tokens, estimate_tokens_in_messages};
        // ~4 chars/token.
        assert_eq!(estimate_tokens(&"x".repeat(40)), 10);
        assert_eq!(estimate_tokens(""), 0);
        // Per-message overhead + content; more content ⇒ strictly more tokens.
        let small = estimate_tokens_in_messages(&[ChatMessage::user("hi")], TokenTarget::Anthropic);
        let big = estimate_tokens_in_messages(
            &[ChatMessage::user("word ".repeat(100))],
            TokenTarget::Anthropic,
        );
        assert!(big > small);
        assert!(small >= 4, "per-message overhead applies");
    }

    // ---- compaction shrink helpers ----

    #[test]
    fn elide_tool_results_truncates_only_bulky_tool_bodies() {
        let big = "x".repeat(ELIDE_TOOL_RESULT_BYTES + 100);
        let msgs = vec![
            ChatMessage::user(big.clone()),
            ChatMessage::tool_result("a", big),
            ChatMessage::tool_result("b", "small"),
        ];
        let out = elide_tool_results(&msgs);
        // User content untouched, small tool result untouched, big one cut.
        assert_eq!(out[0].content, msgs[0].content);
        assert!(out[1].content.as_ref().unwrap().contains("elided"));
        assert!(out[1].content.as_ref().unwrap().len() < msgs[1].content.as_ref().unwrap().len());
        assert_eq!(out[2].content.as_deref(), Some("small"));
    }

    #[test]
    fn tail_window_never_starts_on_a_tool_result() {
        // Halving this history would start the window on a tool result,
        // orphaning it from its assistant tool_calls message.
        let msgs = vec![
            ChatMessage::user("1"),
            ChatMessage::user("2"),
            assistant_with_calls(&["a"]),
            ChatMessage::tool_result("a", "r"),
            ChatMessage::assistant("done"),
            ChatMessage::user("3"),
        ];
        let out = tail_window(&msgs, 2);
        assert!(out[0].role != Role::Tool, "window starts on a tool result");
        assert!(!out.is_empty() && out.len() < msgs.len());
    }

    #[test]
    fn compaction_tail_start_keeps_turns_within_token_budget() {
        let big = "x".repeat(20_000); // ~5000 tokens each (len/4)
        let msgs = vec![
            ChatMessage::system("sys"),          // 0
            ChatMessage::user("u1"),             // 1
            ChatMessage::assistant(big.clone()), // 2
            ChatMessage::user("u2"),             // 3
            ChatMessage::assistant(big.clone()), // 4
            ChatMessage::user("u3"),             // 5
            ChatMessage::assistant(big.clone()), // 6
        ];
        // Generous budget: keep the last 2 whole turns → tail starts at u2 (3).
        assert_eq!(
            compaction_tail_start(&msgs, 2, 1_000_000, TokenTarget::Anthropic),
            3
        );
        // One turn only → starts at u3 (5).
        assert_eq!(
            compaction_tail_start(&msgs, 1, 1_000_000, TokenTarget::Anthropic),
            5
        );
        // Budget caps it to the newest turn even when tail_turns allows more
        // (each turn is ~5k tokens; two would bust an 8k budget).
        assert_eq!(
            compaction_tail_start(&msgs, 3, 8_000, TokenTarget::Anthropic),
            5
        );
        // tail_turns = 0 keeps nothing verbatim (whole history summarized).
        assert_eq!(
            compaction_tail_start(&msgs, 0, 8_000, TokenTarget::Anthropic),
            msgs.len()
        );
        // The tail always begins on a user message — never orphans a tool result.
        let start = compaction_tail_start(&msgs, 2, 1_000_000, TokenTarget::Anthropic);
        assert_eq!(msgs[start].role, Role::User);
    }

    #[test]
    fn mega_turn_tail_start_splits_an_oversized_newest_turn() {
        let big = "x".repeat(20_000); // ~5000 tokens each (len/4)
        let msgs = vec![
            ChatMessage::system("sys"),                 // 0
            ChatMessage::user("u1"),                    // 1
            ChatMessage::assistant("small"),            // 2
            ChatMessage::user("u2"),                    // 3 — newest turn starts here
            assistant_with_calls(&["a"]),               // 4
            ChatMessage::tool_result("a", big.clone()), // 5
            ChatMessage::assistant(big.clone()),        // 6
            assistant_with_calls(&["b"]),               // 7
            ChatMessage::tool_result("b", big.clone()), // 8
            ChatMessage::assistant("final answer"),     // 9
        ];
        let turn_start = compaction_tail_start(&msgs, 2, 8_000, TokenTarget::Anthropic);
        assert_eq!(turn_start, 3, "the whole newest turn is the initial tail");
        assert!(
            estimate_tokens_in_messages(&msgs[turn_start..], TokenTarget::Anthropic) > 8_000,
            "precondition: newest turn exceeds the verbatim-tail budget"
        );

        let split = mega_turn_tail_start(&msgs, turn_start, 8_000, TokenTarget::Anthropic);
        assert!(
            split > turn_start,
            "must split inside the newest turn, got {split}"
        );
        assert!(split < msgs.len(), "must still keep a suffix, got {split}");
        assert_ne!(
            msgs[split].role,
            Role::Tool,
            "tail must not start on a tool result"
        );
        assert!(
            estimate_tokens_in_messages(&msgs[split..], TokenTarget::Anthropic) <= 8_000,
            "split tail should fit the budget"
        );
    }

    /// Only a real user turn is a turn boundary. A nudge, a background task's
    /// report and a compaction summary are all `Role::User` messages the
    /// HARNESS wrote, and counting them shortens the verbatim tail to almost
    /// nothing on exactly the busiest sessions — the ones that compact.
    #[test]
    fn compaction_tail_start_ignores_synthetic_user_messages() {
        let big = "x".repeat(20_000); // ~5000 tokens each (len/4)
        let synthetic = |origin: crate::MessageOrigin, text: &str| ChatMessage {
            origin,
            ..ChatMessage::user(text)
        };
        let msgs = vec![
            ChatMessage::system("sys"),                                      // 0
            ChatMessage::user("u1"),                                         // 1
            ChatMessage::assistant(big.clone()),                             // 2
            ChatMessage::user("u2"),                                         // 3
            ChatMessage::assistant(big.clone()),                             // 4
            synthetic(crate::MessageOrigin::Tool, "background #1 finished"), // 5
            ChatMessage::assistant(big.clone()),                             // 6
            synthetic(crate::MessageOrigin::Nudge, "unfinished TODOs"),      // 7
            ChatMessage::assistant(big.clone()),                             // 8
        ];
        // Two turns back from the newest REAL turn is u1 (1), not the nudge at
        // 7 and the background result at 5 — which is what a role-only filter
        // would have picked, leaving one real turn's worth of tail.
        assert_eq!(
            compaction_tail_start(&msgs, 2, 1_000_000, TokenTarget::Anthropic),
            1
        );
        assert_eq!(
            compaction_tail_start(&msgs, 1, 1_000_000, TokenTarget::Anthropic),
            3
        );
        let start = compaction_tail_start(&msgs, 2, 1_000_000, TokenTarget::Anthropic);
        assert_eq!(msgs[start].origin, crate::MessageOrigin::User);

        // A summary does not open a turn either: the message right after a
        // compaction is the summary, and treating it as a turn is what let the
        // NEXT compaction summarize it again.
        let after_compaction = vec![
            ChatMessage::system("sys"),
            synthetic(
                crate::MessageOrigin::Summary(crate::CompactionReason::UserRequested),
                "summary of the earlier session",
            ),
            ChatMessage::user("u1"),
            ChatMessage::assistant(big.clone()),
        ];
        assert_eq!(
            compaction_tail_start(&after_compaction, 2, 1_000_000, TokenTarget::Anthropic),
            2
        );
    }

    #[test]
    fn mega_turn_tail_start_shrinks_a_single_oversized_turn() {
        // Sub-agent-shaped history: exactly one `role:"user"` message overall
        // (index 1), followed by many tool round-trips — `compaction_tail_start`
        // can never find an earlier turn boundary here (there isn't one), so it
        // always returns 1. Before the fix this meant `compact()` no-op'd no
        // matter how huge the turn grew.
        let big = "x".repeat(20_000); // ~5000 tokens each (len/4)
        let msgs = vec![
            ChatMessage::system("sys"),                 // 0
            ChatMessage::user("do the big task"),       // 1 — the only user turn
            assistant_with_calls(&["a"]),               // 2
            ChatMessage::tool_result("a", big.clone()), // 3
            ChatMessage::assistant(big.clone()),        // 4
            assistant_with_calls(&["b"]),               // 5
            ChatMessage::tool_result("b", big.clone()), // 6
            ChatMessage::assistant("final answer"),     // 7
        ];
        assert_eq!(
            compaction_tail_start(
                &msgs,
                DEFAULT_TAIL_TURNS,
                DEFAULT_PRESERVE_RECENT_TOKENS,
                TokenTarget::Anthropic
            ),
            1,
            "only one user turn exists — compaction_tail_start can't split further"
        );

        // A tight budget forces a real split inside the turn.
        let split = mega_turn_tail_start(&msgs, 1, 8_000, TokenTarget::Anthropic);
        assert!(split > 1, "must find something to summarize, got {split}");
        assert!(
            split < msgs.len(),
            "must keep something verbatim, got {split}"
        );
        // Never lands on a tool result — that would orphan it from its call.
        assert_ne!(
            msgs[split].role,
            Role::Tool,
            "must not start the tail on a tool result"
        );

        // A generous budget covering the whole turn is a genuine no-op (nothing
        // to gain by summarizing).
        assert_eq!(
            mega_turn_tail_start(&msgs, 1, 1_000_000, TokenTarget::Anthropic),
            1
        );

        // turn_start at/after the end of the slice: nothing to split.
        assert_eq!(
            mega_turn_tail_start(&msgs, msgs.len(), 8_000, TokenTarget::Anthropic),
            msgs.len()
        );
    }

    #[test]
    fn mega_turn_tail_start_walks_past_a_trailing_tool_result() {
        // The very last message is a lone tool result awaiting the next
        // assistant turn (exactly the shape compact() sees when
        // context-overflow strikes mid tool-round). A tight budget that would
        // otherwise keep only that one message must instead walk forward past
        // it — landing on `msgs.len()` (summarize the whole turn, keep nothing
        // verbatim) rather than orphaning the result from its `tool_calls` call.
        let msgs = vec![
            ChatMessage::system("sys"),
            ChatMessage::user("go"),
            assistant_with_calls(&["a"]),
            ChatMessage::tool_result("a", "x".repeat(80_000)), // ~20k tokens alone
        ];
        let split = mega_turn_tail_start(&msgs, 1, 1_000, TokenTarget::Anthropic);
        assert_eq!(
            split,
            msgs.len(),
            "must not start the tail on the trailing tool result"
        );
    }

    #[test]
    fn compaction_tail_never_orphans_tool_round() {
        // Regression: `compaction_tail_start` must always return an index that
        // lands on a `Role::User` message so that the verbatim tail contains only
        // well-formed turn boundaries. A tail that begins mid-tool-round (on an
        // assistant `tool_calls` message or a `role:"tool"` result) would force
        // strict servers to reject the next request — the results would have no
        // corresponding `tool_calls` message inside the summarized head.
        //
        // History (7 messages):
        //   0 system, 1 user/u1, 2 assistant/text, 3 user/u2,
        //   4 assistant/tool_calls(["c"]), 5 role:tool/result("c"), 6 assistant/done
        let msgs = vec![
            ChatMessage::system("sys"),
            ChatMessage::user("u1"),
            ChatMessage::assistant("think…"),
            ChatMessage::user("u2"),
            assistant_with_calls(&["c"]),
            ChatMessage::tool_result("c", "file contents"),
            ChatMessage::assistant("done"),
        ];
        // Keep the last 1 turn (tail_turns=1, generous token budget).
        // Turn 2 starts at index 3 (u2), so the tail must begin there —
        // NOT at index 4 (the tool-calling assistant) or 5 (the result).
        let tail_start = compaction_tail_start(&msgs, 1, 1_000_000, TokenTarget::Anthropic);
        assert_eq!(
            msgs[tail_start].role,
            Role::User,
            "tail must begin on a User message, got {:?} at {tail_start}",
            msgs[tail_start].role
        );
        // The extracted tail must contain the tool_calls and its result (full
        // tool round), so no orphaned results exist in the head that's summarized.
        let tail = &msgs[tail_start..];
        let has_calls = tail
            .iter()
            .any(|m| m.role == Role::Assistant && m.tool_calls.is_some());
        let has_result = tail
            .iter()
            .any(|m| m.role == Role::Tool && m.tool_call_id.as_deref() == Some("c"));
        assert!(
            has_calls,
            "tail must include the tool-calling assistant turn"
        );
        assert!(has_result, "tail must include the matching tool result");
        // Everything before the tail (the head to be summarized) must start with
        // the system prompt at index 0 and end before the last user turn.
        assert!(tail_start > 1, "something before the tail to summarize");
    }

    // ---- estimate_tokens ----

    #[test]
    fn estimate_tokens_in_messages_per_message_overhead() {
        // Even a message with no content should contribute at least 4 tokens
        // (the per-message overhead the implementation adds).
        use hrdr_llm::Role;
        let msg = ChatMessage {
            role: Role::User,
            content: None,
            reasoning_content: None,
            anthropic_thinking_blocks: vec![],
            responses_reasoning_items: vec![],
            attachments: vec![],
            origin: MessageOrigin::User,
            tool_calls: None,
            tool_call_id: None,
            name: None,
        };
        let estimate = estimate_tokens_in_messages(&[msg], TokenTarget::Anthropic);
        assert!(
            estimate >= 4,
            "per-message overhead must be at least 4, got {estimate}"
        );
    }

    #[test]
    fn estimate_tokens_monotonic_with_content_length() {
        let short = estimate_tokens("hi");
        let long = estimate_tokens(&"word ".repeat(1000));
        assert!(long > short, "longer text must produce more tokens");
    }

    /// A schema with `fields` string properties, each described at `desc_len`
    /// bytes — a stand-in for the real tools' parameter schemas.
    fn tool_with_schema(name: &str, fields: usize, desc_len: usize) -> hrdr_llm::ToolDef {
        let mut props = serde_json::Map::new();
        for i in 0..fields {
            props.insert(
                format!("field_{i}"),
                serde_json::json!({"type": "string", "description": "d".repeat(desc_len)}),
            );
        }
        hrdr_llm::ToolDef::function(
            name,
            "does a thing",
            serde_json::json!({"type": "object", "properties": props}),
        )
    }

    #[test]
    fn estimate_tokens_in_tools_empty_is_zero() {
        // No tools advertised, nothing added to the prompt estimate — a
        // no-tools round (the wrap-up round, the summarizer call) must not be
        // charged for a tool surface it never sent.
        assert_eq!(estimate_tokens_in_tools(&[]), 0);
    }

    #[test]
    fn estimate_tokens_in_tools_counts_the_schema() {
        // The whole point: a big parameter schema is thousands of prompt tokens,
        // so it must dominate the estimate rather than being invisible.
        let tiny = estimate_tokens_in_tools(&[tool_with_schema("t", 0, 0)]);
        let big = estimate_tokens_in_tools(&[tool_with_schema("t", 40, 400)]);
        assert!(
            big > tiny + 1000,
            "a large schema must materially raise the estimate: {big} vs {tiny}"
        );
    }

    #[test]
    fn estimate_tokens_in_tools_monotonic_in_schema_size() {
        let sizes: Vec<u32> = [1usize, 4, 16, 64]
            .iter()
            .map(|&n| estimate_tokens_in_tools(&[tool_with_schema("t", n, 50)]))
            .collect();
        assert!(
            sizes.windows(2).all(|w| w[1] > w[0]),
            "estimate must grow with schema size, got {sizes:?}"
        );
        // And with the number of tools, at the same schema size.
        let one = estimate_tokens_in_tools(&[tool_with_schema("t", 8, 50)]);
        let three = estimate_tokens_in_tools(&[
            tool_with_schema("a", 8, 50),
            tool_with_schema("b", 8, 50),
            tool_with_schema("c", 8, 50),
        ]);
        assert!(
            three > one * 2,
            "three tools cost more than one: {three} vs {one}"
        );
    }
}
