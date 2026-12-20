# 27 — One typed input queue for messages and commands

Status: **planned** — tier 2 in the [backlog priority order](../backlog.md);
slice list to be confirmed against the seam review. Direction recorded
2026-12-18 and 2026-12-20.

**Direction (owner):** every user message and every slash command that interacts
with the model or the transcript goes through one queue, in submission order;
only commands that act on settings or the TUI itself run immediately
(2026-12-18). The steer variant is redundant (2026-12-20): every queued message
already reaches the model at the earliest point it can.

## Current-tree findings (verified 2026-12-20)

- **Delivery point.** `drain_steering` runs at the top of each round in
  `Agent::run` (`crates/hrdr-agent/src/turn_loop.rs`): a queued message reaches
  the model once the current response and its tool round finish; a message
  queued while idle, or after a response that ends the turn, starts the next
  turn. "Steer" adds no behaviour.
- **Parallel input paths, all in the TUI.** `App::submit_input_routed`
  (`crates/hrdr-tui/src/app.rs`) dispatches slash commands through
  `handle_slash` before its `running() || compacting()` branch; messages go
  through `queue_main` into the agent's mailbox (`AgentRegistry::enqueue`);
  `/compact` has its own `pending_compaction` (`queue_compaction` /
  `drain_pending_compaction`); startup input waiting on the model picker sits in
  `held_startup_input`; commands such as `/model`, `/resume`, `/init`, `/goal`,
  `/new`, `/clear`, `/rename` refuse or act ad hoc when busy
  (`CommandHost::is_busy`). `TurnMsg::Done` launches a queued turn before
  `drain_pending_compaction`, so a queued `/compact` can run after messages
  queued behind it.
- **Steer surfaces:** `HubCommand::Steer`, the hub prompt route's `steer` flag,
  `hub_steer`, the PWA "Steer active turn" checkbox, and the steer split in the
  TUI queue path.
- **Merge rule.** `Mailbox::send` (`seam.rs`) merges adjacent user messages;
  commands must never merge into them.
- **The queue lives in a frontend.** Ordering logic sits in the TUI `App`, so
  the hub cannot share it; it belongs in `hrdr-agent` behind the agent seam
  ([plan 28](28-agent-seam.md)).

## Design

- **`InputQueue`** in `hrdr-agent`: ordered items, each a message (with
  attachments and inlined paths) or a queued command (`/compact`, a `/model`
  switch, `/new`, `/clear`, `/resume`, …), with the agent's state deciding when
  the head runs.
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

1. **Remove the steer variant** (backlog: "Remove the steer variant from
   queued-message handling"; runs ahead of the rest of this plan; it no longer
   waits for a release, which is on hold): one prompt route in hub and TUI;
   protocol, PWA, tests and changelog.
2. **`InputQueue` in `hrdr-agent`** carrying messages only, replacing the TUI's
   message path, with the merge rule preserved. Tests: order, merge, idle start,
   delivery at round boundaries.
3. **Queued commands: `/compact`** moves into the queue (retiring
   `pending_compaction`), with scenarios (a) and (b) as tests.
4. **The command audit and the rest of the queued commands** (`/model` switches,
   `/new`, `/clear`, `/resume`, `/init`, `/goal`, `/rename`, startup held
   input), retiring the ad-hoc busy refusals; the classification test.
5. **The hub uses the same queue** through the agent seam.

## Open decisions

- Whether a queued command can be cancelled or reordered from the UI before it
  runs.
- Whether adjacent messages separated by a queued command merge across it once
  the command has run (proposed: no).
