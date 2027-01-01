# One typed input queue for messages and commands

Status: **in progress** — in the [backlog's Next list](../backlog/README.md).
Slice 2 (turn reservation in the host) landed with [agent-seam](agent-seam.md)
slice 1 (2026-12-29); slice 1 landed 2027-01-01 as far as the command
classification, the `AgentRef`-named queued commands, the line-split drafts and
the queued `!command` — what is left of it (the other queued commands' variants,
cancel restore and peer order) is in the
[backlog item](../backlog/input-queue.md). Its prerequisite
[transcript-core](transcript-core.md) slice 2b landed 2026-12-29. Slice list
confirmed against the seam review. Direction recorded 2026-12-18 and 2026-12-20.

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
  (`crates/hrdr-tui/src/app/input.rs`) dispatches slash commands through
  `handle_slash` before any busy check; messages go through `App::send_main_ex`
  into the agent's `InputQueue`, which decides whether they start a turn; a busy
  `/compact` is queued there too (`QueuedCommand::Compact`, held in the
  `Mailbox` apart from what a turn drains), and `App::run_due_input` runs
  whatever `InputQueue::take_due` says is next; startup input waiting on the
  model picker sits in `held_startup_input`; commands such as `/model`,
  `/resume`, `/init`, `/goal`, `/new`, `/clear`, `/rename` refuse or act ad hoc
  when busy (`CommandHost::is_busy`).
- **Merge rule.** `Mailbox::send` (`seam.rs`) merges adjacent user messages;
  commands must never merge into them.
- **Command ordering lives in `hrdr-agent` for `/compact` only.** Messages and a
  queued `/compact` are ordered by `InputQueue`
  (`crates/hrdr-agent/src/input_queue.rs`); the TUI still decides, through
  `CommandHost::is_busy`, whether a command queues or runs, and the other
  commands' busy handling sits in the TUI `App`, so the hub cannot share it; it
  belongs in `hrdr-agent` behind the agent seam ([agent-seam](agent-seam.md)).

## Design

- **`QueuedCommand::Compact` carries a registry `u64` key today**
  (`Compact { agent: u64, instructions }` in
  `crates/hrdr-agent/src/input_queue.rs`); slice 1 changes it to `AgentRef`.

- **`InputQueue`** in `hrdr-agent`: ordered items, each a message (with its
  attachments; the TUI still marks inlined `@file` paths read itself, when the
  queue takes the message) or a queued command (`/compact`, a `/model` switch,
  `/new`, `/clear`, `/resume`, …), with the agent's state deciding when the head
  runs. A further command is a further `QueuedCommand` variant; see
  [messaging.md](../messaging.md) for where commands are held and how they run.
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

1. **The command audit, the queued variants and line splitting.** The
   classification type — instant or queued — goes into `hrdr-agent`; each
   `SLASH_COMMANDS`/`HELP_GROUPS` entry's value and a registry-walking test stay
   beside those tables in `crates/hrdr-app/src/lib.rs`; the queued commands
   (`/model` switches, `/new`, `/clear`, `/resume`, `/init`, `/goal`, `/rename`,
   startup held input) become ordered `QueuedCommand` variants with `AgentRef`,
   which the frontend still executes from `take_due`; cancellation returns
   restored items; ad-hoc busy refusals go. Drafts split by line (`/`, `!`, `:!`
   items) in `Mailbox`/`InputQueue` and the TUI, with tests pinning the owner's
   four-item example and the round-trip, and the provisional notes in
   [messaging.md](../messaging.md#send-paths-and-their-checks) are updated.
   **Done (part, 2027-01-01):** classification is recorded beside every command
   and enforced by the walking test; the line-split drafts and their round-trips
   are pinned; `QueuedCommand::Compact` and `QueuedCommand::Shell` name an
   `AgentRef` and a queued `!command` runs its own turn; the provisional notes
   in [messaging.md](../messaging.md#send-paths-and-their-checks) are updated.
   **Still open**, in the [backlog item](../backlog/input-queue.md): the other
   queued commands' variants and the removal of their ad-hoc busy refusals,
   cancel restoring a queued command to the composer, and peers waiting behind a
   queued command. **Depends:** [transcript-core](transcript-core.md) slice 2b
   (`AgentRef`) — done 2026-12-29. Prerequisite for [agent-seam](agent-seam.md)
   slice 4.4, which moves command execution into `hrdr-agent` and makes
   `CommandHost` UI-only.
2. **Turn reservation folded into the seam.** — **done** (2026-12-29, with
   [agent-seam](agent-seam.md) slice 1). `submit` reserves and launches the turn
   atomically under the host's registry lock so two idle submits cannot both
   start one; no caller invokes `begin_turn`. This replaces this slice's
   separate "hub uses the same queue" work and lands in
   [agent-seam](agent-seam.md) slice 1. Per-pane cancellation and queued-command
   work are absorbed by the host's per-agent turns ([agent-seam](agent-seam.md)
   slice 4.3).

## Open decisions

- Cancel returning everything queued, one queue in order, drafts split by line,
  messages never merging across a command, and peer messages waiting behind a
  queued command are the owner's direction (2026-12-21), in the
  [input-queue item](../backlog/input-queue.md).
- Whether a queued command can be cancelled or reordered from the UI before it
  runs. Today only cancelling the turn drops it, with the rest of the queue.
