# 27 — One typed input queue for messages and commands

Status: **in progress** — tier 2 in the [backlog priority order](../backlog.md).
Messages go through `InputQueue` in `hrdr-agent` (see
[messaging.md](../messaging.md), "Send Paths and Their Checks"); queued commands
are left. Slice list to be confirmed against the seam review. Direction recorded
2026-12-18 and 2026-12-20.

**Direction (owner):** every user message and every slash command that interacts
with the model or the transcript goes through one queue, in submission order;
only commands that act on settings or the TUI itself run immediately
(2026-12-18). The steer variant is redundant (2026-12-20): every queued message
already reaches the model at the earliest point it can.

## Current-tree findings (verified 2026-12-21)

- **Delivery point.** `drain_steering` runs at the top of each round in
  `Agent::run` (`crates/hrdr-agent/src/turn_loop.rs`): a queued message reaches
  the model once the current response and its tool round finish; a message
  queued while idle, or after a response that ends the turn, starts the next
  turn. "Steer" adds no behaviour.
- **Parallel input paths, all in the TUI.** `App::submit_input_routed`
  (`crates/hrdr-tui/src/app.rs`) dispatches slash commands through
  `handle_slash` before any busy check; messages go through `App::send_main_ex`
  into the agent's `InputQueue`, which decides whether they start a turn;
  `/compact` has its own `pending_compaction` (`queue_compaction` /
  `drain_pending_compaction`); startup input waiting on the model picker sits in
  `held_startup_input`; commands such as `/model`, `/resume`, `/init`, `/goal`,
  `/new`, `/clear`, `/rename` refuse or act ad hoc when busy
  (`CommandHost::is_busy`). `TurnMsg::Done` launches a queued turn before
  `drain_pending_compaction`, so a queued `/compact` can run after messages
  queued behind it.
- **Merge rule.** `Mailbox::send` (`seam.rs`) merges adjacent user messages;
  commands must never merge into them.
- **Command ordering lives in a frontend.** Messages are ordered and started by
  `InputQueue` (`crates/hrdr-agent/src/input_queue.rs`), but queued commands and
  the decision to run `/compact` after a turn sit in the TUI `App`, so the hub
  cannot share them; they belong in `hrdr-agent` behind the agent seam
  ([plan 28](28-agent-seam.md)).

## Design

- **`InputQueue`** in `hrdr-agent`: ordered items, each a message (with its
  attachments; the TUI still marks inlined `@file` paths read itself, when the
  queue takes the message) or a queued command (`/compact`, a `/model` switch,
  `/new`, `/clear`, `/resume`, …), with the agent's state deciding when the head
  runs. It carries messages today, on the agent's own `Mailbox`; a command is
  not an envelope the turn loop may drain, so the command slices decide where a
  queued command is held so that it stays ordered against the messages around
  it.
- **Command classification.** Every entry in `SLASH_COMMANDS` / `HELP_GROUPS` is
  classified instant or queued, recorded beside the command definition and
  checked by a test that walks the registry. Owner examples: `/model` opens its
  list instantly but the chosen switch queues (picking the current model is a
  no-op); `/usage` / `/cost` are instant.
- **Ordering rules (owner scenarios, 2026-12-18):** (a) messages queued while
  `/compact` runs are sent after it finishes; (b) `/compact` queued during a
  turn, then more messages: when the turn ends `/compact` runs alone first and
  the messages wait for it. Adjacent messages still merge into one turn when
  they drain together; a command is never merged.
- **One prompt route** for both frontends, the same whether the agent is idle or
  busy.

## Slice order

1. **Queued commands: `/compact`** moves into the queue (retiring
   `pending_compaction`), with scenarios (a) and (b) as tests. The
   `TurnMsg::CacheExpiryCompacted` handler relaunches queued messages but never
   calls `drain_pending_compaction`, so a `/compact` typed during the idle
   cache-warming pass waits for the next turn to end; the queue should run it
   when that pass ends.
2. **The command audit and the rest of the queued commands** (`/model` switches,
   `/new`, `/clear`, `/resume`, `/init`, `/goal`, `/rename`, startup held
   input), retiring the ad-hoc busy refusals; the classification test.
3. **The hub uses the same queue** through the agent seam. `submit` answers
   `StartTurn` without reserving the turn: the caller's `begin_turn` runs later,
   under a separate lock, which is safe only while one single-threaded frontend
   submits. A second caller needs `submit` to reserve the turn itself, so two
   idle submits cannot both start one.

## Open decisions

- Whether a queued command can be cancelled or reordered from the UI before it
  runs.
- Whether adjacent messages separated by a queued command merge across it once
  the command has run (proposed: no).
