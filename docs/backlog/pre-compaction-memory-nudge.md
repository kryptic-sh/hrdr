# Nudge the model to save memories before it compacts and on an interval

Raised 2027-01-01 by the owner, prioritized to the top of the work queue so it
lands with the next batch.

**Open:** nothing ever asks the model to write what it has learned into durable
memory. When its context is close to compacting, `Agent::maybe_self_compact`
(`crates/hrdr-agent/src/compaction/trigger.rs`, called each round from
`crates/hrdr-agent/src/turn_loop.rs`) summarizes the moment
`should_auto_compact` turns true, so facts the model knew but had not written
down are lost with the history — only what the summarizer keeps survives. Long
turns also run for a long time without the model revisiting memory.

**What it would take:** two nudges, one `MessageOrigin::Nudge` message each
through `push_user_message`, the way the goal reminder and TODO nudge are:

1. **Before compaction** — one heads-up round so the model can call
   `memory_write` while it still holds the context. Keep the compaction trigger
   unchanged. Context can jump past the threshold in a single round, so the
   nudge has to hold off `maybe_self_compact` for that one round rather than
   only firing inside a band below it; a latch cleared when a compaction
   replaces the history gives exactly one nudge per compaction cycle.
2. **On an interval** — the mid-turn wall-clock reminder pattern
   (`goal_nudge_timeout_secs` / `idle_nudge_timeout_secs`), reset when a memory
   nudge is sent, with the same config/env ladder (`memory_nudge_timeout_secs`,
   `HRDR_MEMORY_NUDGE_TIMEOUT_SECS`, `0` disables).

Both must be gated on `memory_write` being registered — the check
`memory_section` in `crates/hrdr-agent/src/prompt.rs` makes — or a sub-agent or
read-only agent without memory tools gets told to call a tool it lacks. The
nudge text should name only durable facts (user preferences, corrections,
decisions, gotchas) and not what the repo, git history or AGENTS.md already
records.

**Evidence:** `maybe_self_compact`, `should_auto_compact` and
`CompactionPolicy::fire_at` in `crates/hrdr-agent/src/compaction/trigger.rs`;
`crates/hrdr-agent/src/mock_server/compaction_trigger.rs` drives compaction
directly and holds the tests to extend; `docs/compaction.md` owns the topic;
`crates/hrdr-agent/src/config/mod.rs` `goal_nudge_timeout_secs` is the sibling
knob to mirror.

**Related:** [compaction-summary-and-nudge.md](compaction-summary-and-nudge.md)
(what the summary keeps, and a nudge after compacting for unfinished work);
[saving-stated-and-machine-facts.md](saving-stated-and-machine-facts.md).
