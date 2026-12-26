# One unified message router

Raised 2026-12-21.

**Open:** replace `Router`, `SessionRouter` and the unused `Transport` /
`InProcess` / `Address` layer with one
`MessageRouter::send(Destination, Message)` that checks policy once, carries
attachments on every route (same-session sub-agent messages are text-only today:
the sub-agent `session_message` rejects `attachments`, and
`relay_subagent_to_main` / `relay_sibling_dm` carry none) and takes inbound
messages too, ending in the agent's `InputQueue`. Still open: whether
`session_rename`'s cross-session request and `hrdr __peer send` move onto it.

**What it takes:** [messaging-router](../plan/messaging-router.md) slices 1–4
(front over today's internals with `Message` carrying `Steer`, local-IPC and
network inbound through the router, in-session attachments, and deleting
`Transport`/`InProcess`), [input-queue](../plan/input-queue.md) slice 1
(classification in `hrdr-agent`, needed by [agent-seam](../plan/agent-seam.md)
slice 4.4), and [agent-seam](../plan/agent-seam.md) slice 1
(`SessionCommand::Submit` calls `MessageRouter::send`). Still open: whether
`session_rename`'s cross-session request and `hrdr __peer send` move onto it;
hub commands are seam commands, not a router transport.

**Evidence:** `crates/hrdr-agent/src/router.rs` (`Router`, `SessionRouter`),
`crates/hrdr-agent/src/seam.rs` (`Transport`, `InProcess`); decision in
`docs/messaging.md#decided-one-message-router`.
