# 12 — Remote control hub & ACP-hosted harnesses

Status: **planned** (recorded 2026-12-16). Builds on the shipped messaging seam
(plan 01), Ed25519 trust chain + Noise IK transport (plan 03), and cross-harness
identity (plan 10).

## Goal

Control every agent session across all of the user's machines and harnesses —
`hrdr`, Antigravity (`agy`), OpenCode, Gemini CLI, Claude Code, and Codex — from
a single web or mobile interface, with live streaming, prompt/steer injection,
turn cancellation, `ask` replies, and guardrail approvals, without maintaining a
separate plugin repo per harness.

## Core direction (decided 2026-12-16)

1. **One ACP client backend inside `hrdr`, not per-harness hub plugins.**
   Instead of writing and maintaining separate `hrdr-hub-*` plugin repositories
   for Claude Code, Codex, `agy`, and OpenCode, `hrdr` implements a first-class
   **Agent Client Protocol (ACP)** client backend (`stdio` JSON-RPC). Any
   ACP-speaking harness runs _inside_ `hrdr` as a normal `hrdr` session:
   - **Native ACP:** `agy acp`, `opencode acp`, `gemini --acp`.
   - **Official ACP adapters:** `@agentclientprotocol/claude-agent-acp` (Claude
     Code) and `@agentclientprotocol/codex-acp` (Codex).
   - Because `hrdr` hosts the session, every hosted harness automatically
     inherits `hrdr`'s TUI, headless mode, transcript persistence, `Mailbox`,
     authenticated peer messaging (with real wake and binary attachments), and
     `/remote-control` — with zero extra plugin repos and zero protocol drift.
   - Driving unmodified `agy acp` / `gemini --acp` also satisfies the
     ToS-compliant Path B noted in [backlog.md](../backlog.md) for Gemini.
2. **One central Hub (`hrdr hub`) on an always-on machine.** A lightweight hub
   process (e.g., on a Tailscale box or home server) acts as the single
   aggregation and control plane for all `hrdr` sessions across every machine.
3. **Outbound-only connections from `hrdr` sessions to the Hub.** When
   `/remote-control` (or `--remote-control`) is enabled on a session, `hrdr`
   maintains a persistent outbound connection **to** the configured hub. Laptops
   behind NAT, sleeping/waking, or switching networks never need inbound ports
   open.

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

### 1. ACP client backend in `hrdr` (`crates/hrdr-agent`)

- Spawns a configured ACP command (`agy acp`, `opencode acp`, `gemini --acp`,
  `claude-agent-acp`, `codex-acp`, or any custom ACP binary) over `stdio`.
- Translates `hrdr`'s `Mailbox` (`Envelope::user`, `Envelope::peer`), cancel,
  and approval/question replies into ACP requests, and maps ACP session updates
  (text deltas, tool calls, diffs, permission prompts, turn completion) onto
  `hrdr`'s `AgentEvent` stream and transcript log.
- Runs inside the same `hrdr` session lifecycle as native LLM providers, so TUI,
  headless `hrdr run`, peer messaging, and `/remote-control` work identically.

### 2. Hub node protocol (`hrdr` ↔ `hrdr hub`)

- **Transport:** persistent outbound Noise IK (TCP) or WSS connection from each
  `hrdr` session to the hub, mutually authenticated with pinned Ed25519
  `InstallKey`s (reusing `[[peers]]` trust store conventions; changed
  fingerprint refuses by default).
- **Session registration & heartbeat:** `session_id`, `session_name`, `machine`,
  `cwd`, `harness` (`hrdr`, `agy`, `claude`, `codex`, `opencode`, `gemini`),
  `model`, `run_state` (`idle`, `running`, `waiting_approval`, `waiting_ask`),
  and advertised capabilities (`live_stream`, `interrupt`, `ask`, `approvals`).
- **Session → Hub stream:** normalized `EventEnvelope` stream (text deltas, tool
  calls/results, status/usage updates, `ask` prompts, guardrail approval
  requests, peer notices, turn start/end) plus bounded replay buffer on
  reconnect.
- **Hub → Session commands:** signed user actions (`prompt`, `steer`, `cancel`,
  `ask_reply`, `approval_reply`) with `request_id` dedupe.

### 3. Central Hub (`hrdr hub`) + Web / Mobile PWA

- **Registry:** tracks all connected machines and live sessions in memory (with
  recent event ring buffers per session so a newly opened mobile/web tab sees
  recent context immediately).
- **HTTP + WebSocket/SSE API:**
  - `GET /api/sessions` — list all machines and live sessions with harness, cwd,
    model, and run state.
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

1. **ACP client backend in `hrdr`.** Implement stdio ACP client (`initialize`,
   session create/resume, prompt, cancel, streaming updates, permission
   callbacks) behind `hrdr-agent`, selectable via config/CLI (e.g.
   `--backend acp:<name>` / `[[acp]]` config presets for `agy`, `opencode`,
   `gemini`, `claude`, `codex`). Verify with a fake ACP stdio server in tests.
2. **Hub wire protocol & `/remote-control` client in `hrdr`.** Outbound
   persistent connection from `hrdr` to the configured hub (pinned `InstallKey`
   auth), `/remote-control` slash command + `--remote-control` flag, live
   `AgentEvent` forwarding, and authenticated `Origin::User` command execution
   (`prompt`, `steer`, `cancel`, `ask_reply`, `approval_reply`).
3. **`hrdr hub` server & HTTP/WebSocket API.** Multi-machine session registry,
   bounded per-session event replay buffers, REST + WebSocket/SSE API, and
   client auth (Tailscale identity header mode + bearer/device-token mode).
4. **Embedded Web / Mobile PWA.** Lightweight responsive frontend served by
   `hrdr hub` for viewing all sessions across machines/harnesses, streaming live
   turns, sending prompts, answering `ask` / approvals, and cancelling runs.

## Open questions

1. **End-to-end encryption through an untrusted hub:** when running `hrdr hub`
   on the user's own Tailscale box, TLS (`tailscale serve`) + Noise IK to the
   hub is sufficient and lets the hub index/replay transcripts. Decide whether
   an optional E2EE mode (browser/phone ↔ `hrdr` session) is ever needed for
   publicly hosted relays.
2. **Offline / sleeping sessions:** decide whether `hrdr hub` shows recently
   disconnected sessions as `offline` with their last snapshot (and optional
   queued prompt on reconnect) or only live connected sessions.
3. **Multi-session local fan-out vs per-session hub links:** each `hrdr` session
   can maintain its own lightweight outbound link to the hub (simplest, zero
   local leader dependency), or multiplex through the local machine's
   opportunistic leader. Per-session outbound links are recommended for
   simplicity and fault isolation.
