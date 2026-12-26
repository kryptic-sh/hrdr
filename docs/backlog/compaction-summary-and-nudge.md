# Compaction: summarize only what would be lost, and nudge afterwards

Raised 2026-12-24 by the owner, to keep the agent working smoothly across
compactions.

**Open:** two changes, each shippable alone:

1. **Summary content.** The summary should not keep anything that is already
   saved to disk or to memory, only what the session would otherwise lose.
   `COMPACT_TRIGGER` (`crates/hrdr-agent/src/compaction.rs`) asks for the
   opposite in its "Files & code" section: snippets, signatures and config
   values verbatim, all of which can be read again. Worth keeping instead: the
   user's requests, constraints and rejections; dead ends and diagnoses; CI run
   and pull request ids; what is verified and what is not; ids of live
   sub-agents and background commands; the prompt in progress and the next step.
2. **A nudge after compacting**, only when there are unfinished TODOs or an
   active goal, naming the goal. None for running background commands or
   sub-agents, which report by themselves.

**What it takes:** new trigger text, with its pinned tests, and a measurement on
real sessions that an agent still finds its way back (paths must stay, their
contents need not). For the nudge, first check what the `<session_lists>` block
(`compaction/continuation.rs`) already tells the model, so the two do not repeat
each other.

**Constraints:** the request's shape and parameters stay as they are; see
[compaction.md](../compaction.md#binding-decisions).

**Evidence:** `COMPACT_TRIGGER` read on 2026-12-26. That verbatim snippets cost
more than reading them again is a judgement, not measured.
