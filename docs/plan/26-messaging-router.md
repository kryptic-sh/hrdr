# 26 — Messaging through one transport router

Status: **in progress** — tier 2 in the [backlog priority order](../backlog.md).
The in-session router and the cross-session routes of `session_message` and the
peer adapter have shipped as two routers (see [messaging.md](../messaging.md),
"Send Paths and Their Checks"); the owner decided 2026-12-21 to unify them
behind one `MessageRouter` with attachments on every route (slices below).
Direction recorded 2026-12-20.

**Direction (owner, 2026-12-20):** the messaging seam is agnostic to its
transport in fact, not only in type. Main ↔ sub-agent and sibling messages use
the in-memory transport; main ↔ main uses local IPC on one machine and the
network transport across machines. A sender names a destination; one router
picks the transport (a `Destination`, as decided below, not the old `Address`).
This is the pattern the agent seam ([plan 28](28-agent-seam.md)) reuses.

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

struct Message { from: Origin, body: String, attachments: Vec<Attachment> }

impl MessageRouter {
    fn send(&self, to: Destination, msg: Message) -> Result<Receipt, Refused>;
}

enum Receipt { Delivered(SendStatus), Pending(DeliveryTicket) }
```

- **One payload for every route.** `Message` carries the sender's `Origin`, the
  body and attachments, in-session and cross-session alike.
- **`send` is synchronous and non-blocking.** An in-session delivery is done
  before it returns (`Receipt::Delivered(SendStatus)`); a cross-session one
  returns `Receipt::Pending(DeliveryTicket)`, which a caller that needs the
  outcome awaits (the local-IPC, peer and outbox routes).
- **Policy is checked once, in `send`:** byte limit, empty-body refusal, trust
  tier and `Origin` framing, sibling-access gating, view-only and retired
  refusal, attachment support for the recipient's model, and the idle wake. The
  per-path copies of these checks in the registry go.
- **Inbound goes through it too.** TUI input, hub prompts, sub-agent messages,
  local-IPC inbound and network inbound all call
  `send(Destination::Agent(..), ..)`, and `Destination::Agent` always ends in
  that agent's `InputQueue` ([plan 27](27-input-queue.md)). Plan 28's
  `AgentHandle` prompt command is this same call ([plan 28](28-agent-seam.md)).
- **Cross-session resolution lives inside the router:** the `cwd` discovery
  match, the peer name and the durable outbox.
- **The model's tools map onto it:** `agent_message` → `Destination::Agent`,
  `session_message` → `Destination::Session`, `peer_message` →
  `Destination::Peer`. The tool split is the backlog's tool-rename entry
  ([backlog](../backlog.md), "Tool renames the owner decided 2026-12-21").
- **Attachments travel on every route.** Cross-session they keep the existing
  chunked attachment frames; in session they ride on the `Message`, checked
  against the sender's read sandbox and the recipient model's media support
  once, at the router.
- The `Mailbox` merge rule and steering delivery (`drain_steering` in
  `Agent::run`) are unchanged.

## Slice order

1. **Types and `MessageRouter` as a front.** `Destination`, `Message`,
   `Receipt`, `DeliveryTicket` and `MessageRouter::send` over today's two
   internals (`Router`, `SessionRouter`); every caller moves onto `send`. No
   behaviour change.
2. **Inbound through the router.** Local-IPC inbound (`admit_envelope`) and
   network inbound deliver through `send(Destination::Agent(..), ..)`, ending in
   the agent's `InputQueue`; TUI input, hub prompts and sub-agent messages
   likewise.
3. **Attachments on in-session messages.** A sub-agent's `session_message` (and
   later `agent_message`) accepts `attachments`; `relay_subagent_to_main` and
   `relay_sibling_dm` carry them; the recipient model's media check and the
   sender's read-sandbox check run at the router.
4. **Delete the old layer.** `Transport`, `InProcess`, `Address`,
   `impl Transport for Messaging`, `impl Transport for NetworkTransport` and
   `NetworkTransport::register_route` / `unregister_route` go with their tests;
   `Router` and `SessionRouter` become private internals of `MessageRouter`.

## Open decisions

- Whether the hub's command path becomes a router transport here or waits for
  [plan 28](28-agent-seam.md).
- Whether `session_rename`'s cross-session request and `hrdr __peer send` move
  onto `MessageRouter` (rename needs a content type and lookup by `session_id`
  or `cwd` alone; the CLI starts its own transport per send).
