# 12 — Remote control hub (`/remote-control`)

Status: **planned** (recorded 2026-12-16). Builds on the shipped messaging seam
(plan 01), Ed25519 trust chain + Noise IK transport (plan 03), and cross-harness
identity (plan 10). Works with every `hrdr` session — including ACP-backed
sessions once [13 — ACP providers](13-acp-providers.md) lands — with zero
per-harness plugin repos.

## Goal

View and remote-control every live `hrdr` session across all of the user's
machines from a single web or mobile interface, with live streaming,
prompt/steer injection, turn cancellation, `ask` replies, and guardrail
approvals.

## Core direction (decided 2026-12-16)

1. **One central Hub (`hrdr hub`) on an always-on machine.** A lightweight hub
   process (e.g., on a Tailscale box or home server) aggregates all connected
   `hrdr` sessions and serves the HTTP/WebSocket API and web/mobile PWA.
2. **Outbound-only connections from `hrdr` sessions to the Hub.** When
   `/remote-control` (or `--remote-control`) is enabled on a session, `hrdr`
   maintains a persistent outbound connection **to** the configured hub. Laptops
   behind NAT, sleeping/waking, or switching networks never need inbound ports
   open.
3. **One protocol (`hrdr` ↔ `hrdr hub`), no external plugin repos.** External
   harnesses (`agy`, OpenCode, Gemini CLI, Claude Code, Codex) are hosted inside
   `hrdr` via [13 — ACP providers](13-acp-providers.md) rather than maintaining
   separate per-harness hub plugins.

## Trust boundary: peer messaging vs `/remote-control`

Peer messaging and `/remote-control` share the same Ed25519 `InstallKey`
identity and transport primitives, but have strictly different provenance:

- **Peer messaging (`Origin::Peer`):** agent-to-agent, untrusted peer input,
  framed in untrusted-content tags, never allowed to approve guardrails or
  answer `ask`.
- **Remote control (`Origin::User`):** the human user driving their own sessions
  from a web or mobile client. Opt-in per session (`/remote-control` toggle or
  explicit config). The hub authenticates the human client (e.g.,
  `tailscale serve` identity headers on a private tailnet, or a signed device
  token / passkey when exposed over HTTPS), and each `hrdr` node verifies the
  hub's pinned `InstallKey` before accepting any `Origin::User` control command.

## Architecture

### 1. Hub node protocol (`hrdr` ↔ `hrdr hub`)

- **Transport:** persistent outbound Noise IK (TCP) or WSS connection from each
  `hrdr` session to the hub, mutually authenticated with pinned Ed25519
  `InstallKey`s (reusing `[[peers]]` trust store conventions; changed
  fingerprint refuses by default).
- **Session registration & heartbeat:** `session_id`, `session_name`, `machine`,
  `cwd`, `provider`/`model`, `run_state` (`idle`, `running`, `waiting_approval`,
  `waiting_ask`), and advertised capabilities (`live_stream`, `interrupt`,
  `ask`, `approvals`).
- **Session → Hub stream:** normalized `EventEnvelope` stream (text deltas, tool
  calls/results, status/usage updates, `ask` prompts, guardrail approval
  requests, peer notices, turn start/end) plus bounded replay buffer on
  reconnect.
- **Hub → Session commands:** signed user actions (`prompt`, `steer`, `cancel`,
  `ask_reply`, `approval_reply`) with `request_id` dedupe.

### 2. Central Hub (`hrdr hub`) + Web / Mobile PWA

- **Registry:** tracks all connected machines and live sessions in memory (with
  recent event ring buffers per session so a newly opened mobile/web tab sees
  recent context immediately).
- **HTTP + WebSocket/SSE API:**
  - `GET /api/sessions` — list all machines and live sessions with cwd,
    provider/model, and run state.
  - `GET /api/sessions/:id/stream` (WebSocket / SSE) — live event stream +
    recent transcript catch-up.
  - `POST /api/sessions/:id/prompt` — submit a user prompt or steer.
  - `POST /api/sessions/:id/cancel` — interrupt an active turn.
  - `POST /api/sessions/:id/ask/:request_id` — answer a pending `ask` prompt.
  - `POST /api/sessions/:id/approval/:request_id` — approve/deny a pending
    guardrail/permission prompt.
- **Web / Mobile UI:** single-page PWA served directly by `hrdr hub` so any
  desktop browser or phone on the user's Tailnet (via `tailscale serve`) gets
  HTTPS + mobile-friendly session control with zero app-store packaging.

## Phased plan

1. **Hub wire protocol & `/remote-control` client in `hrdr`.** Outbound
   persistent connection from `hrdr` to the configured hub (pinned `InstallKey`
   auth), `/remote-control` slash command + `--remote-control` flag, live
   `AgentEvent` forwarding, and authenticated `Origin::User` command execution
   (`prompt`, `steer`, `cancel`, `ask_reply`, `approval_reply`).
2. **`hrdr hub` server & HTTP/WebSocket API.** Multi-machine session registry,
   bounded per-session event replay buffers, REST + WebSocket/SSE API, and
   client auth (Tailscale identity header mode + bearer/device-token mode).
3. **Embedded Web / Mobile PWA.** Lightweight responsive frontend served by
   `hrdr hub` for viewing all sessions across machines, streaming live turns,
   sending prompts, answering `ask` / approvals, and cancelling runs.

## Open questions

1. **End-to-end encryption through an untrusted hub:** when running `hrdr hub`
   on the user's own Tailscale box, TLS (`tailscale serve`) + Noise IK to the
   hub is sufficient and lets the hub index/replay transcripts. Decide whether
   an optional E2EE mode (browser/phone ↔ `hrdr` session) is ever needed for
   publicly hosted relays.
2. **Offline / sleeping sessions:** decide whether `hrdr hub` shows recently
   disconnected sessions as `offline` with their last snapshot (and optional
   queued prompt on reconnect) or only live connected sessions.
3. **Per-session hub links vs local leader multiplexing:** each `hrdr` session
   can maintain its own lightweight outbound link to the hub (simplest, zero
   local leader dependency), or multiplex through the local machine's
   opportunistic leader. Per-session outbound links are recommended for
   simplicity and fault isolation.
