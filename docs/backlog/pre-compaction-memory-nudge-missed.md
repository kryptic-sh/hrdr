# The pre-compaction memory nudge is missed when a user message lands in the same round

2027-01-02. Reported from a live session where compaction ran one round after
the nudge and nothing was saved.

## What happened

The user's message and the nudge arrived in the same round as one user turn:

- the nudge: `notice` "pre-compaction memory reminder sent — saving durable
  facts before the history is summarized"
- the user message: "Status?"
- the model's reasoning treated the user message as the task (no mention of the
  nudge) and made a shell call instead of saving;
- one round later: `notice` "auto_compact_size = 50% reached … compacted 755 → 6
  messages".

`maybe_self_compact` (`crates/hrdr-agent/src/compaction/trigger.rs`) holds
compaction off for exactly one round after sending the nudge, and
`pre_compaction_memory_nudge_due` latches after that send, so the next round
compacts unconditionally — whether or not `memory_write` was ever called.

## What is open

- The nudge is pushed as a plain `MessageOrigin::Nudge` user message in the same
  turn as the user's own message, with no statement that this is the last round
  before compaction, no "call `memory_write` first, before any other tool call",
  and no separation that reads as the harness rather than the user.
- Nothing checks that the model acted on the nudge before compaction proceeds;
  there is no second reminder.
- The nudge text is kept by the compactor and reappears verbatim in the summary,
  a reminder after the history it was about is gone.
- `memory_nudge` in `turn_loop.rs` shares `MEMORY_NUDGE_TAIL`, so both reminders
  use the same soft wording.

## Options

- Word the pre-compaction nudge as a hard deadline ("this reply: call
  `memory_write` before any other tool call; the next round compacts").
- Repeat the nudge while nothing has been saved, or make compaction wait for a
  `memory_write`/`memory_edit` call or a model-declared "nothing to save".
- Give the nudge its own user message so it does not blend into the user's own
  request.
- Drop the nudge text from the compaction summary input.

Pins that encode the current behaviour: the compaction trigger tests in
`crates/hrdr-agent/src/compaction/tests.rs` and the nudge tests under
`crates/hrdr-agent/src/mock_server/`.
