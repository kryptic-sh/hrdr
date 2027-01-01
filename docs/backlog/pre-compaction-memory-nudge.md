# Nudge the model to save memories before it compacts

Raised 2027-01-01 by the owner, prioritized to the top of the work queue so it
lands with the next batch.

**Open:** when the model's context is close to compacting, nothing tells it to
save what it has learned into durable memory first. `Agent::maybe_self_compact`
(`crates/hrdr-agent/src/compaction/trigger.rs`, called each round from
`crates/hrdr-agent/src/turn_loop.rs`) summarizes the moment
`should_auto_compact` turns true, so facts the model knew but had not written
down are lost with the history — only what the summarizer keeps survives.

**What it would take:** one round of heads-up before compaction fires, so the
model can call `memory_write` while it still holds the context. A `Nudge`
message pushed the way the goal reminder and TODO nudge are (`push_user_message`
with `MessageOrigin::Nudge` in `turn_loop.rs`), a latch so it fires once per
compaction cycle (cleared when history is replaced), and the prompt must name a
tool the agent has: gate it on `memory_write` being registered, the same test
`memory_section` in `crates/hrdr-agent/src/prompt.rs` makes, so a sub-agent or
read-only agent without memory tools gets no nudge. Because context can jump
past the threshold in one round, the nudge has to hold off `maybe_self_compact`
for that one round rather than only firing inside a band below it; the
compaction trigger itself is unchanged.

**Evidence:** `maybe_self_compact`, `should_auto_compact` and
`CompactionPolicy::fire_at` in `crates/hrdr-agent/src/compaction/trigger.rs`;
`crates/hrdr-agent/src/mock_server/compaction_trigger.rs` drives compaction
directly and holds the tests to extend; `docs/compaction.md` owns the topic.

**Related:** [compaction-summary-and-nudge.md](compaction-summary-and-nudge.md)
(what the summary keeps, and a nudge after compacting for unfinished work);
[saving-stated-and-machine-facts.md](saving-stated-and-machine-facts.md).
