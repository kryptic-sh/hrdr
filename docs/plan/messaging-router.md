# Messaging through one transport router

Status: **in progress** — in the [backlog's Next list](../backlog/README.md),
which links the work. Slice 1 (the types and the `MessageRouter` front) landed
2027-01-01; slices 2–4 are open. The in-session router (`Router`) and the
cross-session routes of `session_message` and the peer adapter (`SessionRouter`)
are behind the front as its internals, as is the unused `Transport`/`InProcess`
layer (see [messaging.md](../messaging.md), "Send Paths and Their Checks"); the
owner decided 2026-12-21 to unify them behind one `MessageRouter` with
attachments on every route (slices below). Direction recorded 2026-12-20. How
[agent-seam](agent-seam.md)'s slice 1 relates to this plan's slice 1 is stated
once in [agent-seam](agent-seam.md#prerequisites): the host submit function
still calls `registry.submit_and_reserve`, and moving it onto
`MessageRouter::send` is part of slice 2 below. Slice 2 delivers the local-IPC
and network inbound paths through the router and slice 4 deletes
`Transport`/`InProcess`, both in this plan; hub commands are seam commands, not
a router transport.

**Direction (owner, 2026-12-20):** the messaging seam is agnostic to its
transport in fact, not only in type. Main ↔ sub-agent and sibling messages use
the in-memory transport; main ↔ main uses local IPC on one machine and the
network transport across machines. A sender names a destination; one router
picks the transport (a `Destination`, as decided below, not the old `Address`).
This is the pattern the agent seam ([agent-seam](agent-seam.md)) reuses.

## Current-tree findings (verified 2026-12-21)

- In-session sends go through `Router` (`crates/hrdr-agent/src/router.rs`):
  `deliver(to: AgentId, ..)` for peer messages and `deliver_prompt(key, ..)` for
  a prompt to an agent (`AgentRegistry::send_prompt` maps its outcomes to a
  `PromptDelivery`). Cross-session sends from `session_message` (main agent and
  MCP peer adapter) go through `SessionRouter::send` over a `SessionAddress`,
  which picks local IPC or the network transport. The checks on every path are
  listed in [messaging.md](../messaging.md), "Send Paths and Their Checks".
- The `Transport` trait's three impls (`InProcess`,
  `impl Transport for Messaging`, `NetworkTransport`) are on no send path, and
  were on none before this plan's slices either: only tests call them (and
  `NetworkTransport::register_route`, which only its impl reads). The routers
  call the transports' own send methods, because a cross-session send needs what
  `Address` cannot carry (the `cwd` discovery matches, the peer name, the
  outbox, attachments).
- Local IPC's `impl Transport` sends only `envelope.body.sent`, and in-session
  peer messages carry no attachments, which is why same-session sub-agent
  messages are text-only (slice 3 below). `SessionRouter` itself carries
  attachments on both cross-session routes.
- Still choosing their own transport: `session_rename`'s cross-session request
  (`crates/hrdr-tui/src/app/session_name.rs`) and `hrdr __peer send`
  (`apps/hrdr/src/peer_cli.rs`).

## Design

**Decided (owner, 2026-12-21):** one unified router replaces `Router`,
`SessionRouter` and the never-used `Transport` / `InProcess` / `Address` layer,
which is deleted with its tests. Recorded in
[messaging.md](../messaging.md#decided-one-message-router).

```rust
enum Destination {
    Agent(AgentId),
    Session { session_id: String, cwd: String },
    Peer { peer: String, session_id: Option<String> },
}

struct Message { from: Origin, steer: Steer }

impl MessageRouter {
    fn send(&self, to: Destination, msg: Message) -> Result<Receipt, Refused>;
}

enum Receipt { Delivered(Admitted), Pending(DeliveryTicket) }
```

`Message` carries the sender's `Origin` and a `Steer` (sent text, display text
and attachments), in-session and cross-session alike. The in-session receipt is
meant to carry admission (`Started`/`Queued`) for [agent-seam](agent-seam.md)'s
`SessionCommand::Submit`; slice 1 answers the mailbox's `SendStatus` instead,
because the front does not cover the input queue yet. As built, `Message` also
carries `frames: Vec<OutgoingAttachment>` — the cross-session routes' prepared
chunked attachment frames, which are not `Steer` attachments yet — and
`Destination::Peer`'s `session_id: Option<String>` has no `None` route (its
ticket refuses it). [messaging.md](../messaging.md#decided-one-message-router)
records the built shape.

- **`send` is synchronous and non-blocking.** An in-session delivery is done
  before it returns (`Receipt::Delivered(Admitted)`); a cross-session one
  returns `Receipt::Pending(DeliveryTicket)`, which the caller awaits for the
  outcome (`Receipt::pending`, over the local-IPC, peer and outbox routes).
- **Policy is checked once, in `send`:** byte limit, empty-body refusal, trust
  tier and `Origin` framing, sibling-access gating, view-only and retired
  refusal, attachment support for the recipient's model, and the idle wake. The
  per-path copies of these checks in the registry go.
- **Inbound goes through it too.** Local-IPC inbound (`admit_envelope`), network
  inbound, TUI input, hub prompts and sub-agent messages all call
  `send(Destination::Agent(..), ..)`, ending in that agent's `InputQueue`
  ([input-queue](input-queue.md)). [agent-seam](agent-seam.md)'s
  `SessionCommand::Submit` is this same call; no frontend calls
  `InputQueue::submit` directly.
- **Cross-session resolution lives inside the router:** the `cwd` discovery
  match, the peer name and the durable outbox.
- **The model's tools map onto it:** `agent_message` → `Destination::Agent`,
  `session_message` → `Destination::Session`, `peer_message` →
  `Destination::Peer`. The tool split is the
  [backlog's tool-rename item](../backlog/tool-renames-and-messaging-split.md).
- **Attachments travel on every route.** Cross-session they keep the existing
  chunked attachment frames; in session they ride on the `Message`, checked
  against the sender's read sandbox and the recipient model's media support
  once, at the router.
- The `Mailbox` merge rule and steering delivery (`drain_steering` in
  `Agent::run`) are unchanged.

## Slice order

1. **Types and `MessageRouter` as a front.** — **done** (2027-01-01).
   `Destination`, `Message`, `Receipt`, `DeliveryTicket` and
   `MessageRouter::send` over today's two internals (`Router`, `SessionRouter`);
   every caller moved onto `send` (`relay_subagent_to_main`, `relay_sibling_dm`,
   `send_prompt`, `session_message` and the MCP peer adapter). No behaviour
   change. As built: `Message` carries `from: Origin`, `steer: Steer` and
   `frames: Vec<OutgoingAttachment>`, because a cross-session route still takes
   prepared chunked frames while an in-session one takes the `Steer`'s
   attachments; a route refuses the other kind
   (`Refused::MismatchedAttachments`) until slice 3 makes them one. The
   in-session `Receipt::Delivered` carries the mailbox's `SendStatus`, not
   `Admitted`/`SubmitOutcome`: the admission outcome belongs to the input queue,
   which this front does not cover. `send_prompt` maps its registry key to the
   `AgentId` it names and declines a row no agent id names (a view-only restored
   run). `Destination::Peer` without a `session_id` has no route and its ticket
   refuses it.

2. **Local-IPC and network inbound through the router.** `admit_envelope` (local
   IPC) and the network inbound path call
   `MessageRouter::send(Destination::Agent(..), ..)` instead of a transport's
   own send method, and the agent seam's host submit function
   (`SessionHost::submit`, `registry.submit_and_reserve`) moves onto
   `send(Destination::Agent(Main), ..)`, which then reserves the turn the way
   `InputQueue` does. **Done in part** (2027-01-02): the transport inbound paths
   are through the router — `admit_envelope` and `admit_chunk` (local IPC) and
   the network listener's `Message` and `AttachmentChunk` arms all hand the
   verified message and the wire recipient to `router::deliver_received`, which
   is `send(Destination::Agent(recipient), Message::received(..))` over the
   mailbox the transport delivers onto (`MessageRouter::inbox`, a front that
   holds a mailbox and no registry because a transport runtime has none, and
   that owns the recipient's refusal), and `Message` carries a received peer
   message's wire `content_type` and `peer_attachments` so nothing the wire
   named is dropped on the way. **Still open:** the in-session admission half —
   the host submit (`SessionHost::submit`, `registry.submit_and_reserve`), TUI
   input and hub prompts still enter the mailbox through the input queue rather
   than through `send(Destination::Agent(..), ..)`. That needs the in-session
   receipt to carry admission and the turn reservation `InputQueue` does, which
   is a design change of its own, so it is the rest of this slice rather than
   part of the committed one. Done means: a cross-session message and a peer
   message reach the agent only through `MessageRouter::send`, the host submit
   goes through it too, neither path calls a transport directly, and the
   existing inbound tests stay green.
3. **Attachments on in-session messages.** A sub-agent's `session_message` (and
   later `agent_message`) accepts `attachments`; `relay_subagent_to_main` and
   `relay_sibling_dm` carry them; the recipient model's media check and the
   sender's read-sandbox check run at the router. Exercised by
   [agent-seam](agent-seam.md)'s `Submit` and hub attachments.
4. **Delete the old layer.** `Transport`, `InProcess`, `Address`,
   `impl Transport for Messaging`, `impl Transport for NetworkTransport` and
   `NetworkTransport::register_route` / `unregister_route` go with their tests;
   `Router` and `SessionRouter` become private internals of `MessageRouter`.
   **Not started** (2027-01-01): `Transport`, `InProcess`, `Address` and their
   tests are still in the tree (`crates/hrdr-agent/src/seam.rs`, the messaging
   transports), though slice 1 already put `Router` and `SessionRouter` behind
   `MessageRouter`. Done means: they are gone and the workspace builds.

## Open decisions

- Whether `session_rename`'s cross-session request and `hrdr __peer send` move
  onto `MessageRouter` (rename needs a content type and lookup by `session_id`
  or `cwd` alone; the CLI starts its own transport per send). Hub commands are
  decided: they are seam commands to the host, then `Submit` reaches
  `MessageRouter` (owner, 2026-12-26); the hub is not a router transport.
