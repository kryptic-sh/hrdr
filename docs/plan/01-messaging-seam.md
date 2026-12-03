# 01 — One messaging seam

Status: **investigation** (started 2026-12-02). Nothing implemented.

## What is wanted

One messaging seam that both kinds of conversation use, with the transport as
the only difference:

- **In process** — the main (orchestrating) agent and a sub-agent it started. No
  OS pipe, no network.
- **Cross agent** — two sessions on the same machine, over the existing
  `local_ipc` transport.

The same capabilities on both sides: a child can be asked something while it
works and can ask the main agent something back, and sessions keep the identity,
discovery, wake and provenance they have today. The session transport is a
transport, not the layer that owns messaging.

## What exists today (verified 2026-12-02)

- **Shared at the last hop only.** `hrdr-agent::events::Steer` (`sent`,
  `display`, attachments) is the value every delivery ends in.
  `Messaging::dequeue` returns `Option<Steer>`
  (`crates/hrdr-agent/src/messaging/mod.rs`), and a sub-agent's run loop drains
  a queue of the same type (`delegation.rs`: `steering_queue`, the `SteerTool`).
- **Session layer** (`crates/hrdr-agent/src/messaging/`,
  `hrdr_tools::local_ipc`): identity and registration
  (`Messaging::{start, refresh, descriptor}`), discovery (`discover`,
  `discover_detailed`), the pipe transport and its per-client authentication,
  the inbox, `wait`/`arrival`, `close`, and the `sessions` / `message_session`
  tools in `hrdr-tui`'s `app::messaging_tools`.
- **Sub-agent layer** (`crates/hrdr-agent/src/delegation.rs`): every `task` runs
  detached; the parent steers it by task id (`task_steer`); the child has no
  identity, no messaging tools, and no way to address the parent. Its result is
  delivered by `drain_background` as a user message, not as a message on a
  channel.
- **Provenance** is a concern the session layer already solves; the sub-agent
  path carries none.

## Design questions to settle

1. **The seam's shape.** A channel/envelope abstraction with an addressable
   endpoint (`send`, `receive`/dequeue, wake), with transports behind it rather
   than baked in: in-process (keyed by a task/session handle), local IPC, framed
   TCP under Noise IK, and an SSH-exec path. **Decided 2026-12-03:** the first
   remote transport is a custom framed TCP protocol; HTTP is a later transport
   and must fit the same seam without changing the envelope. Still open: which
   layer owns the queue — the channel, or the agent run loop as today?
2. **Identity and authentication.** A sub-agent needs an address and a
   provenance marker the parent (and, if policy allows, other sessions) can see.
   **Decided 2026-12-03:** a child is addressable by the other sub-agents in its
   own session, so they coordinate directly instead of through the main agent;
   the main agent sees every such exchange and can intervene. The session is a
   group chat, and identity is a three-level chain: the install (machine) key is
   the peer-pinned anchor, it certifies each session key, and the session key
   certifies a short-lived key for each sub-agent (expiring with its task). The
   main signs with the session key. The envelope names the sender — session id,
   agent id (`main` or the sub-agent's task id), machine and key fingerprint —
   plus the recipient, so it cannot be re-aimed; a sub-agent's message carries
   its certificate. A receiver verifies machine key → session certificate →
   agent certificate → message signature, and checks the certificate's agent id
   against `from.agent`. The sender is still stamped by the runtime, never taken
   from a model-supplied `from` field: the certificate proves that identity to a
   peer, and the runtime is what keeps the model from choosing it. In-process
   the certificate buys nothing (the process can read any sibling's key); across
   a process or machine boundary it is what makes the agent id meaningful. Still
   open: whether a child is also reachable through discovery outside its
   session, where the install key lives, and what a changed fingerprint does.
3. **Replies.** **Decided 2026-12-03:** messages are SMS/email-shaped, not RPC.
   A send reports that it was sent (`accepted` today) and nothing more — no read
   receipt, no blocking ask, no wait for an answer. A reply is just another
   message, delivered at the receiver's next round through the same steering
   drain; the child keeps working after sending, and the parent answers without
   cancelling the child's work. Open: what a send that cannot be delivered says
   synchronously (decided in [03](03-remote-messaging.md): a durable outbox, a
   10 s wait, then "queued, peer offline"), and how an undelivered message is
   reported on exit/rotation (the session layer already reports those).
4. **Capabilities.** **Decided 2026-12-03:** every agent gets the same peer chat
   interface as a main session (`sessions` / `message_session`); a sub-agent's
   access is off by default and the main agent (or an orchestrator) grants it
   when it helps the work. The session is a group chat: main ↔ sub-agent traffic
   is visible to the session, a granted child DMs another sub-agent directly
   (and, once remote messaging exists, a peer in another session or on another
   machine), and the main agent reads those DMs and can intervene or send
   guidance. Still open: how the grant is represented and revoked, how the main
   agent's copy of a child-to-child exchange is surfaced (message, notice or
   transcript entry), whether a child sees another's DM to the main agent, and
   what all of that does to the per-repo sub-agent caps and to provenance.
5. **Delivery guarantees.** Ordering, one message at a time on a busy agent,
   undelivered messages on rotation/exit, wake of an idle runtime — the session
   layer's rules, and whether the in-process transport inherits them unchanged.
6. **The existing seams to keep.** `task_steer` (parent → child) and
   `drain_background` (child result → parent) must keep working or be expressed
   as the new seam; decide which, and migrate rather than duplicate.

## Order of work

1. Finish the investigation: trace both layers end to end, list every place a
   message enters or leaves an agent, and settle questions 1–3 with the owner.
2. Design note in this file: the seam's types and the two transports.
3. Implement the seam with the in-process transport first (parent ↔ child), then
   move the IPC transport behind it without changing its behaviour.
4. Tests: a child asking the parent and being answered; a session and a
   sub-agent exchanging through the same code path; the IPC suite unchanged.
