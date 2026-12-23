# One unified message router (plan 26)

Raised 2026-12-21.

**Open:** replace `Router`, `SessionRouter` and the unused `Transport` /
`InProcess` / `Address` layer with one
`MessageRouter::send(Destination, Message)` that checks policy once, carries
attachments on every route (same-session sub-agent messages are text-only today:
the sub-agent `session_message` rejects `attachments`, and
`relay_subagent_to_main` / `relay_sibling_dm` carry none) and takes inbound
messages too, ending in the agent's `InputQueue`. Still open: whether
`session_rename`'s cross-session request and `hrdr __peer send` move onto it.

**What it takes:** the four slices in [plan 26](../plan/26-messaging-router.md):
front over today's internals, inbound through it, in-session attachments, delete
the old layer.

**Evidence:** `crates/hrdr-agent/src/router.rs` (`Router`, `SessionRouter`),
`crates/hrdr-agent/src/seam.rs` (`Transport`, `InProcess`); decision in
`docs/messaging.md#decided-one-message-router`.
