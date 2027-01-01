# Typed input queue: the remaining queued commands, cancel restore and peer order

Raised 2026-12-18.

**Open:** slice 1 of [input-queue](../plan/input-queue.md) landed 2027-01-01, so
the command classification, the line-split drafts and a queued `!command` are in
place. What is still open about the queue:

- **The other queued commands do not take the queue yet.** Only
  `QueuedCommand::Compact` and `QueuedCommand::Shell` exist; `/new`, `/clear`,
  `/resume`, `/init`, `/goal`, `/rename`, a picked `/model` switch and the
  startup input held on the model picker are classified queued but still
  dispatch from `App::handle_slash_origin` and refuse ad hoc when busy. Their
  `QueuedCommand` variants and the removal of those busy refusals belong here,
  with execution moving into `hrdr-agent` at [agent-seam](../plan/agent-seam.md)
  slice 4.4 so the hub shares it.
- **A cancel drops a queued command.** Cancel returns a queued user message to
  the input box and keeps special deliveries queued, but still drops a queued
  command. The owner's direction (2026-12-21) is that `/compact <instructions>`
  comes back as typed, in submission order, one item per line
  (`App::cancel_model_turn`; check the hub's Cancel and `/clear` the same way).
- **Peer messages skip the hold.** A peer delivery goes onto the queue behind a
  queued command instead of waiting behind it, so a steady peer stream can take
  a turn before the command. The owner's direction is that peers wait behind the
  queued command too, so the order is total (`Mailbox::send`).

**Evidence:** `crates/hrdr-agent/src/input_queue.rs`, `seam.rs` (`Mailbox`),
`crates/hrdr-tui/src/app/input.rs`, `interrupt.rs`,
`hrdr-app/src/commands/model.rs` (`ProviderSwitchError::Busy`), and
[messaging.md](../messaging.md#send-paths-and-their-checks) for the two
behaviours still marked provisional.
