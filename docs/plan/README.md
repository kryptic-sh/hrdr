# Plans

The list of phases. One line per phase: a link to its file and its status. Each
phase file says what is intended, in what order, and what is still open; the
[backlog](../backlog/README.md) holds what was raised and not done.

Priority order (owner, 2026-12-20): bug fixes first, then refactors, then
features. The backlog's Next list is the work queue.

- 01 — One messaging seam — shipped 2026-12-14 — `Address`, `AgentId`, `Origin`,
  `Envelope`, `Mailbox`, `Transport` and `InProcess` in
  `crates/hrdr-agent/src/seam.rs`, `SteeringQueue` removed, `drain_background`
  and inbound `local_ipc` delivering onto `Mailbox`, and cross-transport seam
  tests
- 03 — Peer messaging across machines — shipped 2026-12-16 — Ed25519
  install/session/child trust chain and `SignedEnvelope` with receiver-side
  verification and `RequestDedupe`, TCP + Noise IK `NetworkListener` /
  `NetworkTransport` with deterministic X25519 keys and loopback tokens,
  `[[peers]]` config / `pair_peer_in_config` / two-source discovery, and durable
  owner-only `Outbox` with 10 s delivery wait, retry loop, and 30-day TTL (SSH
  exec NAT fallback and chunked binary attachments deferred to the backlog)
- 04 — Background shell panel — shipped 2026-12-18 — session-wide status count
  and live panel (main + sub-agents), finished-command retention
  (`retention_command_purge_after`), `F3` / keyboard-selectable `/background`
  list, and live-refreshing `/background <id>` detail popup; decisions in
  [tui.md](../tui.md#background-command-panel)
- 05 — Custom status line, usage and hudr — shipped 2026-12-12 — the custom
  command, and hudr's in-process bar as the default status row with `native` as
  the opt-out; decisions in [tui.md](../tui.md#status-line)
- 06 — Sub-agent lifecycle — shipped 2026-12-14 — persisted
  `PersistedSubagentRun` pointers and view-only history fallback (Slice 1), live
  sub-agent retention window steering (`retention_subagent_purge_after`, Slice
  2), fail-closed live rebuild of restored runs with fresh `task#N` ids and
  transcript append (`rebuild_restored_agent` / `Agent::restore_subagent_run`,
  Slice 3), and headless `hrdr run` sub-agent transcript persistence (Slice 4)
- 07 — ASCII mode for the whole TUI — shipped 2026-12-12 — the `glyph_mode` /
  `color` knobs and their detection, the buffer glyph pass and colour-depth
  mapping, the `icons`/hudr integration, and the trust prompt's own pass; a
  display flag's typo reaches the TUI's startup notice
- 08 — File log and errors panel — shipped 2026-12-12 — the process's `tracing`
  warnings and errors go to a rotated state-dir file and an in-memory ring
  instead of over the alt screen, and `/errors` lists them
- 09 — `ask`: a user-facing question with options — shipped 2026-12-14 —
  main-agent-only `AskTool` (`ask_user` / `max_ask_options` config and env vars,
  no deadline, opted out of the untrusted-content envelope, headless fallback)
  and full-page TUI `AskModal` with `"Chat about this"`, hover, and `Esc`/`[X]`
  cancel
- 10 — Messaging across harnesses — shipped 2026-12-16 — `Harness` (`hrdr`,
  `claude`, `codex`, `agy`) bound into `SessionDescriptor` v2,
  `SessionCertificate`, `SignedEnvelope`, and `PeerIdentity.harness`, with
  `DeliveryShape` (`wake`, `prompt_boundary`) derived via
  `Harness::delivery_shape()` and surfaced as `"delivery"` in `sessions`,
  `hrdr __peer` (`list`, `send`, `mcp`, `drain`), stdio MCP adapter (`sessions`,
  `message_session`, `drain_inbox`), Codex `codex queue` inbound wake forwarder,
  and owner-only prompt-boundary inbox spool
- 11 — Releasing sub-agents — shipped 2026-12-14 — `AgentRegistry::release`, the
  `task_release` tool (`{ id?, all? }`), the sub-agent retention reminder on
  `BackgroundKind::Task` deliveries, and view-only restored-row pane fallback
  when a viewed sub-agent is released
- 12 — Remote control hub (`/remote-control`) — shipped 2026-12-17 — outbound
  Noise IK + Ed25519-signed `HubClient` protocol with pinned `InstallKey`
  verification, `/remote-control [on|off|status]` + `--remote-control` + `[hub]`
  config, central `hrdr hub` (`HubServer`) with multi-machine session registry,
  bounded replay buffers, HTTP/1.1 + SSE API with bearer and `--tailscale-auth`
  modes, and embedded zero-CDN Web / Mobile PWA (`/`, `/manifest.webmanifest`)
- 13 — ACP providers & models in `hrdr` — shipped 2026-12-16 — ACP v1 stdio
  JSON-RPC 2.0 client (`AcpClient`), built-in presets (`agy`, `opencode-acp`,
  `gemini-acp`, `claude-acp`, `codex-acp`, `command-code-acp`) and custom
  `kind = "acp"` providers, `--model` / `/model` probing and switching,
  `Agent::run` turn execution with `AgentEvent` streaming, `AskQueue` permission
  forwarding (auto-approved under `--yolo`), mid-turn `session/cancel`, and the
  `command-code` direct API preset
- 14 — Unified `/usage` panel & per-agent provider usage — shipped 2026-12-17 —
  provider-agnostic `ProviderUsageSnapshot` and local weekly/monthly usage
  ledger (`usage-ledger.jsonl`), DeepSeek/OpenRouter/OAuth/ACP usage fetchers
  (`collect_connected_provider_usage`), per-focused-agent status bar quota,
  balance, and tier switching, and the promoted `/usage` TUI page (keeping
  `/cost` as an alias) with non-blocking refresh (`r`) and Unicode/ASCII
  progress bars
- 15 — Native-feeling ACP integration — shipped 2026-12-17 — persistent ACP
  session resume (`PersistedAcpSession`, `session/resume` / `session/load` with
  `session/new` fallback), in-process loopback HTTP MCP bridge (`AcpMcpBridge`
  exposing peer messaging and `AgentRegistry` sub-agents, `[[mcp]]` forwarding,
  and Antigravity `systemPrompt.append`), and TUI parity (`Plan` → TODO panel,
  `/mode` + `session/set_mode`, `/acp` + `available_commands_update` slash
  command forwarding, and unified tool diffs + `locations`)
- 16 — Instant TUI startup & tail-first session resume — shipped 2026-12-17 —
  deferred `connect_mcp`, `arm_file_watcher`, and
  `discover_commands`/`discover_skills` off the pre-first-frame path via
  `TurnMsg` background tasks, async `auto_resume_latest` with race-safe
  generation cancellation and preserved explicit `--model`, and tail-first
  reverse JSONL transcript reading (`read_transcript_tail` /
  `read_transcript_prefix`, `open_latest_session_for_cwd_tail_first`) with
  viewport-preserving `TurnMsg::TranscriptBackfill`
- [17 — `/buddy` companion](17-buddy.md) — planned — local terminal companion
  with three built-in buddy defaults plus user/agent-created buddy files in the
  config dir (on-demand agent tools take personality + ASCII art), picker and
  commands, static/animated ASCII sprite beside the input with click-to-pet and
  hover, and local event-driven quips
- [18 — Image and document input](18-images.md) — planned — pasted file paths
  become `@path` mentions and attach on send; `read` returns
  PNG/JPEG/GIF/WebP/PDF results as provider-parseable attachments with
  modality/size/session handling
- 19 — Message seam trust and coordination — shipped 2026-12-20 — trust tiers
  and verified peer framing (`PeerKind`, `Origin::Orchestrator`,
  `wrap_verified_peer`), role-aware `session_list`/`session_message` with
  sub-agent→main delivery and idle wake, the old steer tool removed, and
  capability-gated coordination guidance
- 20 — Remote-control hub ready for real deployment — retired 2026-12-25 —
  shipped identity/auth/deployment work and decisions in [hub.md](../hub.md);
  `hrdr run` stays ephemeral and unregistered (plan 21 Slice 16)
- [21 — Full hub ↔ TUI parity](21-hub-tui-parity.md) — in progress — Svelte 5
  PWA migration (Vite/npm, embedded built assets, strict CSP, service-worker v2,
  Vitest + Playwright E2E and build-freshness CI gate) shipped 2026-12-20;
  Markdown rendering and streaming performance, protocol v5 minimal child wire
  (canonical entry/state wire superseded by plan 28 slice 5.1), sub-agent
  transcripts (6a-2 TUI forwarding replaced by the seam), durable hub store,
  history API and on-demand backfill, PWA offline/rendering parity, remote
  slash/`!` commands through `SessionCommand`, authorization policy; the owner
  decisions are in the plan
- 22 — Text-to-speech — parked for owner discussion 2026-12-20; design and
  licensing research in [speech.md](../speech.md); owner decision in the backlog
- 23 — Speech-to-text — parked for owner discussion 2026-12-20; shared speech
  seam, capture/VAD, transcription pipeline and hub/PWA transport in
  [speech.md](../speech.md); owner decision in the backlog
- [24 — Shared transcript core (Rust native + WebAssembly)](24-transcript-core.md)
  — in progress — design, measurements and decisions are in
  [transcript-core.md](../transcript-core.md); Slice 1 and 2a-1 shipped
  `hrdr-transcript` (entry model/reducer/queries, wasm32 check in CI); next 2a-2
  moves `Record` and its fold, then stamped `Event`/`StampSource`/durable
  continuation and display Slice A (being written now), the storage seam,
  durable hub format, WASM/PWA consumption and parity guard; owner calls in the
  backlog
- 25 — One session id space and the todo tools — shipped 2026-12-21 — one
  persisted `SessionIds` counter for every id the model or user refers to,
  seeded on resume; one id parser (`parse_id` / `id_arg`); `todo_list` /
  `todo_create` / `todo_update` replacing the replace-only `todo`, with
  `waits_on` taking any id; todos and goals carried through compaction
- [26 — Messaging through one transport router](26-messaging-router.md) — in
  progress (in the backlog's Next list) — in-session sends go through `Router`
  and `session_message` cross-session sends through `SessionRouter`, with the
  policy checks applied once; left: one unified `MessageRouter` (decided
  2026-12-21) replacing both and the unused `Transport` layer, with `Steer` and
  attachments on every route and admission in the receipt; local-IPC and network
  inbound move to `MessageRouter` in slice 2, plan 28's `Submit` is the same
  call, and hub commands are seam commands
- [27 — One typed input queue for messages and commands](27-input-queue.md) — in
  progress (in the backlog's Next list) — one `hrdr-agent` queue for messages
  and model/transcript slash commands in submission order; messages go through
  `InputQueue`, commands are left; slice 1 moves classification and execution
  into `hrdr-agent` with `AgentRef`, turn reservation lands in plan 28 slice 1
- [28 — One session seam](28-agent-seam.md) — planned (in the backlog's Next
  list) — one `SessionService`/`SessionHost`/`SessionHandle` seam for
  `hrdr run`, `hrdr mcp`, `hrdr acp`, the TUI and the hub; `hrdr run` is
  ephemeral, `hrdr mcp` and `hrdr acp` save; host owns startup, save, all-agent
  canonical records and interactive `ask`; slices 1–2 (seam + run, saving),
  [plan 33](33-hrdr-mcp.md), TUI 4.1–4.4, hub 5.1–5.4 and
  [plan 34](34-hrdr-acp.md) beside the TUI and hub. Slice 1 uses one submit
  function over `InputQueue` inside the host and does not depend on plan 26
  slice 1 or the display clean-up.
- 29 — `/usage` for subscriptions and ACP agents — shipped 2026-12-21 — one
  pools/meters usage model for every provider (`QuotaPool` / `QuotaMeter`),
  ChatGPT OAuth windows from the `x-codex-*` headers and `codex.rate_limits`,
  OpenCode Go's 429 limit, ACP `quota/status` and reported cost charged by the
  provider's `billing` key, a `remote usage:` row on every card, and the
  read-only `agent_usage` tool on the report the `/usage` page renders
- [30 — Terminal migration from crossterm to ttyr](30-ttyr-migration.md) —
  planned (in the backlog's Next list) — the ratatui backend, event reader,
  terminal modes, title and cursor, Windows VT input and PTY tests move onto
  `ttyr 0.3`, then crossterm leaves the workspace; the cursor-flicker re-check
  rides on it
- 31 — Split large files into modules — shipped 2026-12-23 — the move-only
  slices along each large file's existing seams
- [32 — Shared organisation rules for existing code](32-org-rules.md) — in
  progress — slice 1 docs layout conversion shipped 2026-12-25 (backlog per-item
  files, plan/README.md rename, shipped/retired plan cleanup); slices 2–9
  (clippy lint tables, one module file style, naming violations, `#[allow]`
  reasons, stale plan/slice citations) remain after the jail work
- [33 — `hrdr mcp` (MCP server)](33-hrdr-mcp.md) — planned — nine session tools
  over the plan 28 seam on stdio, classic handshake, 20–30 s bounded calls,
  detached session owner, trust/policy/cost/two-writer safety, shared MCP
  protocol module including `hrdr __peer mcp`, coder/reviewer first-use proof;
  its open calls are decided (owner, 2026-12-26)
- [34 — `hrdr acp` (ACP server)](34-hrdr-acp.md) — planned — ACP v1 stable
  translator over the plan 28 seam, v1 methods/notifications mapped to
  `SessionCommand`/`SessionHandle`, capability-gated updates, `AskQueue`
  permissions and refusal policy, persisted sessions and child sessions

## Build order

The order — the seam, then `hrdr mcp`, then `hrdr acp` — is the owner's of
2026-12-26. The authoritative build order and prerequisites are in
[plan 28](28-agent-seam.md#prerequisites) and
[plan 28](28-agent-seam.md#slices-in-build-order); the short list here is:

1. [Plan 24](24-transcript-core.md): `Record` move (2a-2), stamped core `Event`
   (2b), `StampSource`/producers (2c) and `hrdr run --json` stamps (2e) for plan
   28 slice 1; durable record fields (2d) for slice 2; the storage seam
   (Slice 2) for the hub slices. Display Slice A is not a prerequisite for plan
   28 slice 1.
2. [Plan 28](28-agent-seam.md) slices 1–2: seam V1 with `hrdr run` (one submit
   function over `InputQueue` inside the host), then save, lock, list, resume,
   fork, close. [Plan 26](26-messaging-router.md) slice 1 (`MessageRouter` with
   `Steer` and admission) and [plan 27](27-input-queue.md) slice 1 (command
   audit in `hrdr-agent`) can land before or after plan 28 slice 1 where
   disjoint; plan 28 slice 1's submit function calls `MessageRouter::send` once
   plan 26 slice 1 has landed.
3. [Plan 33](33-hrdr-mcp.md): `hrdr mcp`, starting with the shared MCP protocol
   module before slice 2.
4. [Plan 28](28-agent-seam.md) slices 4.1–4.4 (TUI), then slices 5.1–5.4 (hub)
   with [plan 21](21-hub-tui-parity.md) on that seam. Slice 4.4 also requires
   plan 27 slice 1; slice 5.2 requires plan 24's storage seam and implements the
   hub store (plan 24 Slice 5 owns the format, plan 21 Slice 7 keeps hub-only
   state, retention and permissions).
5. [Plan 34](34-hrdr-acp.md): `hrdr acp` starts after `hrdr mcp` and can run
   beside plan 28's slices 4 and 5 once slice 2 lands.
