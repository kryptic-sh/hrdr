# One typed input queue for slash commands and the owner's ordering rules

Raised 2026-12-18.

**Open:** two parts: slash commands bypass the input queue, and the owner's
ordering rules for queued input (2026-12-18/21) are not all implemented.

- `App::submit_input_routed` dispatches slash commands before the busy branch,
  so `/model` opens the picker mid-turn but the switch is refused
  (`busy_generic`); other commands that interact with the model or transcript
  bypass the message queue and are refused instead of queued. Only messages and
  `/compact` are in `InputQueue` today.
- Cancel puts every queued item back in the input box — messages and queued
  commands alike (`/compact <instructions>` back as typed), in submission order,
  one item per line, instead of dropping commands (`App::cancel_model_turn`,
  `Mailbox::drain_all`, the hub's Cancel and `/clear`). Drop the goal split's
  note to the agent ("The user set the goal") as not user input.
- A draft is split by line on submit: each line starting with `/`, `!` or `:!`
  is one queued item, each run of other lines one message, order kept. The
  owner's example: two message lines, `/some command`, `! some cli command`, one
  more message line — four items: the two-line message, the command, the shell
  escape, the last message. A `!` while a turn runs is queued in order like the
  rest instead of running detached at once.
- Messages never merge across a command (kept; `Mailbox::take_due_command`).
- Peer messages wait behind a queued command too, so order is total
  (`Mailbox::send` today lets a peer turn run first, and a steady peer stream
  can starve the queued command).

**What it takes:** [input-queue](../plan/input-queue.md) slice 1 adds
classification and `QueuedCommand` variants with `AgentRef`, splits drafts by
line (`/`, `!`, `:!` items) with tests pinning the owner's four-item example and
the round-trip, and updates the provisional notes in
[messaging.md](../messaging.md#send-paths-and-their-checks); command execution
moves into `hrdr-agent` and `CommandHost` becomes UI-only at
[agent-seam](../plan/agent-seam.md) slice 4.4; cancellation returns restored
items at [agent-seam](../plan/agent-seam.md) slice 1.

**Evidence:** `crates/hrdr-tui/src/app/input.rs`, `interrupt.rs`,
`crates/hrdr-agent/src/input_queue.rs`, `seam.rs` (`Mailbox`),
`hrdr-app/src/commands/model.rs` (`ProviderSwitchError::Busy`).
