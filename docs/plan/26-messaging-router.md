# 26 — Messaging through one transport router

Status: **in progress** — tier 2 in the [backlog priority order](../backlog.md).
The in-session router has shipped (see [messaging.md](../messaging.md), "Send
Paths and Their Checks"); cross-session routes and attachments are left.
Direction recorded 2026-12-20.

**Direction (owner, 2026-12-20):** the messaging seam is agnostic to its
transport in fact, not only in type. Main ↔ sub-agent and sibling messages use
the in-memory transport; main ↔ main uses local IPC on one machine and the
network transport across machines. A sender names an `Address`; one router picks
the transport. This is the pattern the agent seam ([plan 28](28-agent-seam.md))
reuses.

## Current-tree findings (verified 2026-12-21)

- `Transport` (`crates/hrdr-agent/src/seam.rs`) has three impls: `InProcess`
  (`seam.rs`), local IPC (`impl Transport for Messaging`,
  `crates/hrdr-agent/src/messaging/mod.rs`) and `NetworkTransport`
  (`messaging/network.rs`).
- In-session sends go through `Router` (`crates/hrdr-agent/src/router.rs`),
  whose routing table is the registry's entry list rather than an `InProcess`
  map; `InProcess` is still used only in tests. The router's checks and every
  send path's are listed in [messaging.md](../messaging.md), "Send Paths and
  Their Checks". `Router::deliver(to: AgentId, envelope)` is synchronous and
  takes no session: in-session delivery runs under the registry's entries lock,
  its callers (the relays) are sync, and "this session" is never matched by
  comparing session-id strings. `AgentRegistry::enqueue` (the owner's own queue)
  checks registration only and stays outside the router.
- `AgentRegistry::send_prompt` (main → own sub-agent, a sub-agent pane) is not
  routed through `Router::deliver`: its answer is a `PromptDelivery`, not a
  `SendStatus`, and it keeps its own `TooLarge` and registration policy. It
  shares only the router's `steerable` rule.
- Local IPC refuses any non-main recipient and sends only `envelope.body.sent`:
  attachments are dropped. That is why same-session sub-agent messages are
  text-only (backlog: "Same-session sub-agent messages are text-only").
- Cross-session callers (the `session_message` tool, the hub, the peer adapter)
  still choose their own path; only in-session addresses resolve through the
  router.

## Design

- **`Router`** — owns the three transports; `deliver(to: &Address, envelope)`
  picks `InProcess` for an address in this session, local IPC for another
  session on this machine, the network transport for a peer elsewhere, and
  returns one `SendStatus`.
- **Policy at the router, once:** byte limit, empty-body refusal, trust tier and
  `Origin` framing, `peer_access` gating, view-only and retired-agent refusal,
  and the idle wake. The per-path copies of these checks in the registry go.
- **Attachments** travel on every transport (the network transport already
  carries signed envelopes; local IPC gains an attachment frame) or are refused
  by the router with one error (open decision, below).
- The `Mailbox` merge rule and steering delivery (`drain_steering` in
  `Agent::run`) are unchanged.

## Slice order

1. **Local IPC and network through the router.** `session_message` and the peer
   adapter name an address only. Cross-session delivery is async, so the router
   gains an async send over a typed destination (this session's agent by
   `AgentId`, or another session by id), handing the in-session case to the
   synchronous `Router::deliver`. `AgentRegistry::send_prompt` moves onto the
   router in this slice too: its `TooLarge` refusal and its `None` for an
   unregistered key become router outcomes, and `PromptDelivery` maps from them.
   Tests: each destination resolves to the right transport; a session whose id
   is the `same-session` label is still another session; `send_prompt` keeps
   every `PromptDelivery` answer.
2. **Attachments on every route** (or the uniform refusal), closing the
   text-only sub-agent limitation.

## Open decisions

- Attachments on every route: carry them or refuse uniformly — waiting on the
  owner, with the trade-off and a recommendation, in the
  [backlog](../backlog.md) under "Behaviour decisions waiting on the owner".
- Whether the hub's command path becomes a router transport here or waits for
  [plan 28](28-agent-seam.md).
