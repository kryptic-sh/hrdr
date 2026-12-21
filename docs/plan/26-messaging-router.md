# 26 — Messaging through one transport router

Status: **in progress** — tier 2 in the [backlog priority order](../backlog.md).
The in-session router and the cross-session routes of `session_message` and the
peer adapter have shipped (see [messaging.md](../messaging.md), "Send Paths and
Their Checks"); attachments on every route are left. Direction recorded
2026-12-20.

**Direction (owner, 2026-12-20):** the messaging seam is agnostic to its
transport in fact, not only in type. Main ↔ sub-agent and sibling messages use
the in-memory transport; main ↔ main uses local IPC on one machine and the
network transport across machines. A sender names an `Address`; one router picks
the transport. This is the pattern the agent seam ([plan 28](28-agent-seam.md))
reuses.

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
  messages are text-only (backlog decision: "Attachments on every message
  route"). `SessionRouter` itself carries attachments on both cross-session
  routes.
- Still choosing their own transport: `session_rename`'s cross-session request
  (`crates/hrdr-tui/src/app/session_name.rs`) and `hrdr __peer send`
  (`apps/hrdr/src/peer_cli.rs`).

## Design

- **What was built differs from the direction above: two routers, not one router
  over an `Address`.** `Router` delivers in-session, synchronously, by `AgentId`
  (`deliver`) or registry key (`deliver_prompt`); `SessionRouter` sends to
  another session's main agent, asynchronously, by `SessionAddress`
  (`Local { session_id, cwd }` or `Peer { peer, session_id }`), and picks local
  IPC or the network transport from the kind of address. Reasons: the two carry
  different payloads (an in-session `Envelope` from a stamped sender, or a
  `Steer` with attachments checked against the sub-agent's model; a
  cross-session text body with `OutgoingAttachment`s, which an `Envelope` cannot
  hold), so one entry point would make every caller branch on the destination
  again to build its payload; every in-session caller is synchronous (the
  relays, the TUI pane, `send_subagent_instruction`), so an async in-session arm
  would have no caller; and a cross-session send needs what `Address` cannot
  carry (the `cwd` discovery matches, the peer name, the outbox). Not yet
  accepted by the owner (open decision, below).
- **Policy at the router, once:** byte limit, empty-body refusal, trust tier and
  `Origin` framing, `peer_access` gating, view-only and retired-agent refusal,
  and the idle wake. The per-path copies of these checks in the registry go.
- **Attachments** travel on every route or are refused by the router with one
  error (open decision, below). `SessionRouter` already carries them on both
  cross-session routes; what is left is in-session, where peer envelopes carry
  none, and `impl Transport for Messaging`, which drops them.
- The `Mailbox` merge rule and steering delivery (`drain_steering` in
  `Agent::run`) are unchanged.

## Slice order

1. **Attachments on every route** (or the uniform refusal), closing the
   text-only sub-agent limitation.

## Open decisions

- Attachments on every route: carry them or refuse uniformly — waiting on the
  owner, with the trade-off and a recommendation, in the
  [backlog](../backlog.md) under "Behaviour decisions waiting on the owner".
- Whether the hub's command path becomes a router transport here or waits for
  [plan 28](28-agent-seam.md).
- Accept the two-router shape, or unify behind one `Address` later; and what
  becomes of `Transport`, `InProcess`, `Address` and the two transport impls,
  which have no production caller — waiting on the owner in the
  [backlog](../backlog.md) under "Behaviour decisions waiting on the owner".
- Whether `session_rename`'s cross-session request and `hrdr __peer send` move
  onto `SessionRouter` (rename needs a content type and lookup by `session_id`
  or `cwd` alone; the CLI starts its own transport per send).
