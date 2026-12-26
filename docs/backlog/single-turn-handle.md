# The single `turn_handle` slot: late `Done`, a main turn over a sub-agent compaction, and per-pane cancellation

Raised 2026-08-02 (per-pane compaction); later parts 2026-12-21.

**Open:** the TUI keeps one turn-handle slot while compaction and turns are
per-pane, which leaves three defects:

- A submit racing a late `Done` can end the turn it started. `RunGuard` clears
  `running` after the turn task has sent `TurnMsg::Done` but before the TUI
  handles it; a message submitted in that window gets `Admitted::StartTurn` from
  `InputQueue::submit` and launches turn 2 (replacing `turn_handle`), then the
  stale `Done` runs `end_turn`, marking turn 2 idle while it runs. Found by
  reading `RunGuard::drop` and the `Done` arm, not reproduced.
- A sub-agent's queued `/compact` can be overrun by a main turn. The TUI queues
  every busy `/compact` on the session agent's queue (`App::queue_compaction`,
  `QueuedCommand::Compact { agent }`), so a sub-agent pane's `/compact` makes
  main's later messages wait for it. When it runs, `spawn_compaction_for` marks
  only the sub-agent running and takes the one `turn_handle`, while main stays
  idle: an idle submit (`InputQueue::submit` answers `StartTurn`, `send_main_ex`
  calls `launch_turn`) or the background-report wake
  (`maybe_deliver_background`, which checks only main's `running`/`compacting`)
  launches a main turn and overwrites `turn_handle`, losing the compaction's
  handle. The overwrite predates [input-queue](../plan/input-queue.md);
  [input-queue](../plan/input-queue.md) adds the held messages released into
  that window. Not reproduced in a test.
- Per-pane compaction (decided 2026-12-23): `Esc` cancels the viewed pane's
  compaction (not main's clock), and the compaction result lines land in the
  pane that was compacted rather than main's transcript. Today `in_flight`,
  `is_busy` and `cancel_turn` are keyed to `MAIN_KEY` (`activity.rs`,
  `interrupt.rs`), so with the clock on the sub key they see nothing in flight,
  and `push_entry` is main-scoped.

**What it takes:** per-agent cancellation state and pane-scoped system lines
(TUI system lines are main-scoped generally; changing that is a wider call); tag
`Done` with the turn's generation and ignore a stale one, or have `submit` treat
an unhandled `Done` as busy; give a sub-agent compaction its own handle, or
count `turn_handle` as busy in both launch paths; tests for each. Fixed when
host-owned per-agent turns/cancel and atomic turn reservation land in
[agent-seam](../plan/agent-seam.md) slices 1 and 4.3.

**Evidence:** `crates/hrdr-tui/src/app/activity.rs`, `interrupt.rs`,
`crates/hrdr-agent/src/input_queue.rs`, `App::queue_compaction`,
`spawn_compaction_for`, `maybe_deliver_background`.
