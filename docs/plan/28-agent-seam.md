# 28 — A transport-agnostic agent seam

Status: **planned** — in the [backlog's Next list](../backlog/README.md); the
largest of the seam refactors, sized after the seam review. Direction recorded
2026-12-20. `AgentHandle` exists in `crates/hrdr-agent/src/agent_handle.rs` as
the shared agent mutex plus pending-work/generation handover used by the TUI; it
is not yet a command-in/event-out interface or transport. No transport seam is
implemented.

**Direction (owner, 2026-12-20):** everything a frontend does with an agent —
commands in (prompts, slash commands, cancel, model switch, `ask` answers,
approvals) and events out (the `AgentEvent` stream, state, usage) — goes through
one agent interface carried by a transport. A local session uses an in-memory
transport; the hub uses the hub protocol (TCP over the network with Noise IK and
Ed25519 auth). The TUI and the hub PWA are two clients of the same interface:
the agent does not know which is attached, and neither client reimplements agent
logic. The hub is only a network stack (plan 24). This makes later transports
cheap — a local socket for detach/reattach, SSH, WebSocket, ACP as a server, a
record/replay test transport — each one more adapter.

## Current-tree findings (verified 2026-12-20)

- **The TUI drives the agent through `AgentHandle` and `TurnMsg`:** it holds the
  session agent as `hrdr_agent::AgentHandle` (`App::agent`), receives work
  results as `TurnMsg`, and runs commands through `CommandHost` (`hrdr-app`;
  impls in `crates/hrdr-tui/src/app/commands/host.rs` and
  `crates/hrdr-app/src/commands/host.rs`). `AgentHandle` currently owns the
  mutex, pending resume/generation state and a few lock-free readers; it has no
  command enum or event stream.
- **The hub reaches the agent only through the TUI:**
  `App::forward_agent_event_to_hub` maps a subset of `AgentEvent` kinds and
  drops `Steered`, `PeerDelivered`, `PeerRelayed`, `TodoUpdated` and `TurnDone`;
  only the main pane forwards, so sub-agent events never reach the hub; hub
  prompts and commands are routed through the TUI's slash handling. Each hub
  parity gap so far has needed per-event forwarding work in the TUI.
- **Agent logic in frontends:** queued commands and their ordering against
  messages ([plan 27](27-input-queue.md)) and parts of startup (auto-resume,
  probes, hooks) live in the TUI `App`.
- The messaging seam's `Transport` trait, `InProcess` and the two transport
  impls (`seam.rs` / `messaging/`) have no production caller: plan 26 routes
  messages through `Router` (by `AgentId`) and `SessionRouter` (by
  `SessionAddress`) instead, calling the transports' own send methods. Decided
  (owner, 2026-12-21): they are deleted, and both routers become one
  `MessageRouter` ([plan 26](26-messaging-router.md),
  [messaging.md](../messaging.md#decided-one-message-router)); this plan does
  not reuse them.

## Design

- **`AgentHandle`** (name provisional) in `hrdr-agent`: a command enum in and an
  event stream out, plus snapshots (state, usage, todos, goals, sub-agent list)
  for a client that attaches late. Commands are the [plan 27](27-input-queue.md)
  queue items; the prompt command is `MessageRouter::send` to
  `Destination::Agent`, the same call every other inbound message makes
  ([plan 26](26-messaging-router.md)); events are `AgentEvent` (with the plan 24
  canonical transcript records), covering sub-agents through the same handle.
- **Transports:** in-memory (a channel pair) for the local TUI; the hub protocol
  for remote clients, carrying the same command and event types (versioned on
  the wire, nothing hub-specific in the types).
- **Session host:** a component in `hrdr-agent` that owns the session's agents,
  input queue, storage backend and startup sequence (auto-resume decision before
  any fresh session, probe or hook), and serves `AgentHandle`s over any
  transport.
- **Clients:** the TUI renders and sends commands; the hub routes network
  clients to session hosts. TUI-only commands (theme, verbose, panels) stay in
  the TUI.

## Slice order (provisional, to be sized with the seam review)

1. **Define `AgentHandle` and the in-memory transport**, wrapping today's agent
   with no behaviour change; one TUI path (prompt submission) moves onto it.
2. **Event stream through the handle:** the TUI consumes events from the handle
   rather than locking the agent; sub-agent events included.
3. **Session host owns startup:** auto-resume decision, probes and hooks move
   out of the TUI. Requirement (owner, 2026-12-21): the session host builds no
   session agent or main-pane state until the auto-resume decision says there is
   nothing to resume, and builds the resumed session's agent from that session
   when there is. Today `App::new_with_options` builds the launch-config agent
   and main pane first and a resume is adopted into that agent, so a resumed
   session starts life as the launch identity and has to be switched off it —
   the shape behind startup work that ran against the launch identity of a
   session that was about to be resumed.
4. **Commands through the handle**, following plan 27's command classification;
   `CommandHost` shrinks to TUI-only commands.
5. **The hub serves `AgentHandle` over the hub protocol**: hub clients attach to
   the session host directly, `forward_agent_event_to_hub` and the TUI's routing
   of hub commands go; plan 21's remaining forwarding slices (6a-2 and the
   event-kind gaps) are re-planned on this rather than built as TUI forwarding.

Seam review (2026-12-20) confirmed the TUI paths to move: `CommandHost::agent()`
returning `Arc<Mutex<Agent>>`; parallel input calls (`send_prompt`,
`send_goal_note`, `start_compaction`, `queue_compaction`); `TurnMsg` carrying
both agent events and hub commands; session saving in the TUI
(`persist_mid_turn` on `History`, `autosave`); and the hub's route through the
TUI (`TuiHost { from_hub, hub_error }`, `CommandHost::is_hub_origin` early
returns in `dispatch.rs`, `route_submitted_input(.., from_hub)`,
`remote_control_cmd_origin`, `handle_hub_command`,
`forward_agent_event_to_hub`). Its proposed order matches the slices above, with
session saving moving to an agent-side session owner (so headless runs save too)
and `CommandHost` split into agent commands (through the handle) and UI
operations (popup, input, theme, editor).

## Open decisions

- Where a session host runs when no TUI is attached (inside the hub process, a
  headless `hrdr` daemon, or only while a TUI runs) — ties to the
  [headless hub client decision](../backlog/headless-hub-client-decision.md).
- Whether `ask`/approval prompts route to every attached client or the one that
  sent the command.
