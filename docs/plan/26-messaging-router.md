# 26 — Messaging through one transport router

Status: **planned** — tier 2 in the [backlog priority order](../backlog.md);
slice list to be confirmed against the seam review. Direction recorded
2026-12-20.

**Direction (owner, 2026-12-20):** the messaging seam is agnostic to its
transport in fact, not only in type. Main ↔ sub-agent and sibling messages use
the in-memory transport; main ↔ main uses local IPC on one machine and the
network transport across machines. A sender names an `Address`; one router picks
the transport. This is the pattern the agent seam ([plan 28](28-agent-seam.md))
reuses.

## Current-tree findings (verified 2026-12-20)

- `Transport` (`crates/hrdr-agent/src/seam.rs`) has three impls: `InProcess`
  (`seam.rs`), local IPC (`impl Transport for Messaging`,
  `crates/hrdr-agent/src/messaging/mod.rs`) and `NetworkTransport`
  (`messaging/network.rs`).
- `InProcess` is used only in tests (`messaging/tests.rs`). Production
  in-session routes bypass `Transport`: `AgentRegistry::enqueue` and
  `AgentRegistry::relay_subagent_to_main` (`registry.rs`) push onto the target
  `Mailbox` directly, each with its own checks (empty body, byte limit,
  registration, view-only refusal, wake).
- Local IPC refuses any non-main recipient and sends only `envelope.body.sent`:
  attachments are dropped. That is why same-session sub-agent messages are
  text-only (backlog: "Same-session sub-agent messages are text-only").
- No component chooses a transport from the address; each caller (the
  `session_message` tool, the registry relay, the hub, the peer adapter) decides
  its own path.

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
  by the router with one error, decided in slice 1.
- The `Mailbox` merge rule and steering delivery (`drain_steering` in
  `Agent::run`) are unchanged.

## Slice order

1. **Audit and router skeleton.** List every send path with its checks; add
   `Router` with `InProcess` registration and route the in-session paths
   (`enqueue`, `relay_subagent_to_main`, sibling DMs) through it with the same
   checks and wake. Tests: every existing messaging test passes unchanged; a
   check removed from a path is enforced by the router.
2. **Local IPC and network through the router.** `session_message` and the peer
   adapter name an address only. Tests: one address resolves to the right
   transport in each case.
3. **Attachments on every route** (or the uniform refusal), closing the
   text-only sub-agent limitation.

## Open decisions

- Attachments over local IPC: carry them (a frame or a content-addressed store
  reference) or refuse uniformly.
- Whether the hub's command path becomes a router transport here or waits for
  [plan 28](28-agent-seam.md).
