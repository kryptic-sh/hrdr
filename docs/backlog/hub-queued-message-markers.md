# The hub does not mark queued messages

2027-01-01

In the TUI a user message queued behind a running turn is rendered before its
turn with a `Queued` badge (`BlockKind::Queued`,
`crates/hrdr-tui/src/ui/assembly.rs`, from the pane's pending list). The hub PWA
has no equivalent: neither the wire state it receives nor `stream-core.js`
carries a queued prompt, so a message sent mid-turn appears only when its turn
starts, and the sender cannot tell whether it is queued.

## What it would take

- The node reports the session's queued prompts in its hub state snapshot and
  pushes a change when the queue changes (send, drain at the round boundary).
- The hub server stores it beside the session's live state (hub restart
  included) and serves it to each connected PWA.
- The PWA renders queued prompts like the TUI does, labelled the same way per
  origin (`Queued`, `Queued peer`, `Queued tool result`), removing each as its
  turn starts.

## Options

- Send queued prompts as transcript items with a `queued` flag from the shared
  transcript core (one model for TUI, hub and future renderers).
- A separate session-level `pending` array in the hub state (smaller change,
  second representation of the same thing).
