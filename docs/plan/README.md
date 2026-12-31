# Plans

The list of phases. One line per phase: a link to its file and its status. Each
phase file says what is intended, in what order, and what is still open; the
[backlog](../backlog/README.md) holds what was raised and not done.

Priority order (owner, 2026-12-20): bug fixes first, then refactors, then
features. The backlog's Next list is the work queue.

- One messaging seam — shipped 2026-12-14 — `Address`, `AgentId`, `Origin`,
  `Envelope`, `Mailbox`, `Transport` and `InProcess` in
  `crates/hrdr-agent/src/seam.rs`, `SteeringQueue` removed, `drain_background`
  and inbound `local_ipc` delivering onto `Mailbox`, and cross-transport seam
  tests
- Peer messaging across machines — shipped 2026-12-16 — Ed25519
  install/session/child trust chain and `SignedEnvelope` with receiver-side
  verification and `RequestDedupe`, TCP + Noise IK `NetworkListener` /
  `NetworkTransport` with deterministic X25519 keys and loopback tokens,
  `[[peers]]` config / `pair_peer_in_config` / two-source discovery, and durable
  owner-only `Outbox` with 10 s delivery wait, retry loop, and 30-day TTL (SSH
  exec NAT fallback and chunked binary attachments deferred to the backlog)
- Background shell panel — shipped 2026-12-18 — session-wide status count and
  live panel (main + sub-agents), finished-command retention
  (`retention_command_purge_after`), `F3` / keyboard-selectable `/background`
  list, and live-refreshing `/background <id>` detail popup; decisions in
  [tui.md](../tui.md#background-command-panel)
- Custom status line, usage and hudr — shipped 2026-12-12 — the custom command,
  and hudr's in-process bar as the default status row with `native` as the
  opt-out; decisions in [tui.md](../tui.md#status-line)
- Sub-agent lifecycle — shipped 2026-12-14 — persisted `PersistedSubagentRun`
  pointers and view-only history fallback (Slice 1), live sub-agent retention
  window steering (`retention_subagent_purge_after`, Slice 2), fail-closed live
  rebuild of restored runs with fresh `task#N` ids and transcript append
  (`rebuild_restored_agent` / `Agent::restore_subagent_run`, Slice 3), and
  headless `hrdr run` sub-agent transcript persistence (Slice 4)
- ASCII mode for the whole TUI — shipped 2026-12-12 — the `glyph_mode` / `color`
  knobs and their detection, the buffer glyph pass and colour-depth mapping, the
  `icons`/hudr integration, and the trust prompt's own pass; a display flag's
  typo reaches the TUI's startup notice
- File log and errors panel — shipped 2026-12-12 — the process's `tracing`
  warnings and errors go to a rotated state-dir file and an in-memory ring
  instead of over the alt screen, and `/errors` lists them
- `ask`: a user-facing question with options — shipped 2026-12-14 —
  main-agent-only `AskTool` (`ask_user` / `max_ask_options` config and env vars,
  no deadline, opted out of the untrusted-content envelope, headless fallback)
  and full-page TUI `AskModal` with `"Chat about this"`, hover, and `Esc`/`[X]`
  cancel
- Messaging across harnesses — shipped 2026-12-16 — `Harness` (`hrdr`, `claude`,
  `codex`, `agy`) bound into `SessionDescriptor` v2, `SessionCertificate`,
  `SignedEnvelope`, and `PeerIdentity.harness`, with `DeliveryShape` (`wake`,
  `prompt_boundary`) derived via `Harness::delivery_shape()` and surfaced as
  `"delivery"` in `sessions`, `hrdr __peer` (`list`, `send`, `mcp`, `drain`),
  stdio MCP adapter (`sessions`, `message_session`, `drain_inbox`), Codex
  `codex queue` inbound wake forwarder, and owner-only prompt-boundary inbox
  spool
- Releasing sub-agents — shipped 2026-12-14 — `AgentRegistry::release`, the
  `task_release` tool (`{ id?, all? }`), the sub-agent retention reminder on
  `BackgroundKind::Task` deliveries, and view-only restored-row pane fallback
  when a viewed sub-agent is released
- Remote control hub (`/remote-control`) — shipped 2026-12-17 — outbound Noise
  IK + Ed25519-signed `HubClient` protocol with pinned `InstallKey`
  verification, `/remote-control [on|off|status]` + `--remote-control` + `[hub]`
  config, central `hrdr hub` (`HubServer`) with multi-machine session registry,
  bounded replay buffers, HTTP/1.1 + SSE API with bearer and `--tailscale-auth`
  modes, and embedded zero-CDN Web / Mobile PWA (`/`, `/manifest.webmanifest`)
- ACP providers & models in `hrdr` — shipped 2026-12-16 — ACP v1 stdio JSON-RPC
  2.0 client (`AcpClient`), built-in presets (`agy`, `opencode-acp`,
  `gemini-acp`, `claude-acp`, `codex-acp`, `command-code-acp`) and custom
  `kind = "acp"` providers, `--model` / `/model` probing and switching,
  `Agent::run` turn execution with `AgentEvent` streaming, `AskQueue` permission
  forwarding (auto-approved under `--yolo`), mid-turn `session/cancel`, and the
  `command-code` direct API preset
- Unified `/usage` panel & per-agent provider usage — shipped 2026-12-17 —
  provider-agnostic `ProviderUsageSnapshot` and local weekly/monthly usage
  ledger (`usage-ledger.jsonl`), DeepSeek/OpenRouter/OAuth/ACP usage fetchers
  (`collect_connected_provider_usage`), per-focused-agent status bar quota,
  balance, and tier switching, and the promoted `/usage` TUI page (keeping
  `/cost` as an alias) with non-blocking refresh (`r`) and Unicode/ASCII
  progress bars
- Native-feeling ACP integration — shipped 2026-12-17 — persistent ACP session
  resume (`PersistedAcpSession`, `session/resume` / `session/load` with
  `session/new` fallback), in-process loopback HTTP MCP bridge (`AcpMcpBridge`
  exposing peer messaging and `AgentRegistry` sub-agents, `[[mcp]]` forwarding,
  and Antigravity `systemPrompt.append`), and TUI parity (`Plan` → TODO panel,
  `/mode` + `session/set_mode`, `/acp` + `available_commands_update` slash
  command forwarding, and unified tool diffs + `locations`)
- Instant TUI startup & tail-first session resume — shipped 2026-12-17 —
  deferred `connect_mcp`, `arm_file_watcher`, and
  `discover_commands`/`discover_skills` off the pre-first-frame path via
  `TurnMsg` background tasks, async `auto_resume_latest` with race-safe
  generation cancellation and preserved explicit `--model`, and tail-first
  reverse JSONL transcript reading (`read_transcript_tail` /
  `read_transcript_prefix`, `open_latest_session_for_cwd_tail_first`) with
  viewport-preserving `TurnMsg::TranscriptBackfill`
- [`/buddy` companion](buddy.md) — planned — local terminal companion with three
  built-in buddy defaults plus user/agent-created buddy files in the config dir
  (on-demand agent tools take personality + ASCII art), picker and commands,
  static/animated ASCII sprite beside the input with click-to-pet and hover, and
  local event-driven quips
- [Image and document input](images.md) — planned — pasted file paths become
  `@path` mentions and attach on send; `read` returns PNG/JPEG/GIF/WebP/PDF
  results as provider-parseable attachments with modality/size/session handling
- Message seam trust and coordination — shipped 2026-12-20 — trust tiers and
  verified peer framing (`PeerKind`, `Origin::Orchestrator`,
  `wrap_verified_peer`), role-aware `session_list`/`session_message` with
  sub-agent→main delivery and idle wake, the old steer tool removed, and
  capability-gated coordination guidance
- Remote-control hub ready for real deployment — retired 2026-12-25 — shipped
  identity/auth/deployment work and decisions in [hub.md](../hub.md); `hrdr run`
  stays ephemeral and unregistered ([hub-tui-parity](hub-tui-parity.md)
  Slice 16)
- [Full hub ↔ TUI parity](hub-tui-parity.md) — in progress — Svelte 5 PWA
  migration (Vite/npm, embedded built assets, strict CSP, service-worker v2,
  Vitest + Playwright E2E and build-freshness CI gate) shipped 2026-12-20;
  Markdown rendering and streaming performance, protocol v5 minimal child wire
  (canonical entry/state wire superseded by [agent-seam](agent-seam.md) slice
  5.1), sub-agent transcripts (6a-2 TUI forwarding replaced by the seam),
  durable hub store, history API and on-demand backfill, PWA offline/rendering
  parity, remote slash/`!` commands through `SessionCommand`, authorization
  policy, opening a hub-stored session in the TUI, attachment uploads; the owner
  decisions are in the plan
- Text-to-speech — parked for owner discussion 2026-12-20; design and licensing
  research in [speech.md](../speech.md); owner decision in the backlog
- Speech-to-text — parked for owner discussion 2026-12-20; shared speech seam,
  capture/VAD, transcription pipeline and hub/PWA transport in
  [speech.md](../speech.md); owner decision in the backlog
- [Shared transcript core (Rust native + WebAssembly)](transcript-core.md) — in
  progress — design, measurements and decisions are in
  [transcript-core.md](../transcript-core.md); Slice 1 and 2a-1 shipped
  `hrdr-transcript` (entry model/reducer/queries, wasm32 check in CI); 2a-2, 2b,
  2c, 2d and 2e are done; Display Slices A and B and Slice 3 (TUI consumes the
  unified activity view model) are done; Slice 4 S4-A (the
  `hrdr-transcript-wasm` bridge crate and deterministic checked-in WASM artifact
  pipeline) is done (2027-01-01); S4-B (CSP, MIME serving, service-worker
  versioning, PWA loader and browser tests), the storage seam, durable hub
  format and parity guard remain; its owner calls are decided
- One session id space and the todo tools — shipped 2026-12-21 — one persisted
  `SessionIds` counter for every id the model or user refers to, seeded on
  resume; one id parser (`parse_id` / `id_arg`); `todo_list` / `todo_create` /
  `todo_update` replacing the replace-only `todo`, with `waits_on` taking any
  id; todos and goals carried through compaction
- [Messaging through one transport router](messaging-router.md) — in progress
  (in the backlog's Next list) — in-session sends go through `Router` and
  `session_message` cross-session sends through `SessionRouter`, with the policy
  checks applied once; left: one unified `MessageRouter` (decided 2026-12-21)
  replacing both and the unused `Transport` layer, with `Steer` and attachments
  on every route and admission in the receipt; local-IPC and network inbound
  move to `MessageRouter` in slice 2, [agent-seam](agent-seam.md)'s `Submit` is
  the same call, and hub commands are seam commands
- [One typed input queue for messages and commands](input-queue.md) — in
  progress (in the backlog's Next list) — one `hrdr-agent` queue for messages
  and model/transcript slash commands in submission order; messages go through
  `InputQueue`, commands are left; slice 1 adds classification, `QueuedCommand`
  variants with `AgentRef` and line splitting (after
  [transcript-core](transcript-core.md) slice 2b), turn reservation lands in
  [agent-seam](agent-seam.md) slice 1
- [One session seam](agent-seam.md) — in progress (slices 1–2 done) — one
  `SessionService`/`SessionHost`/`SessionHandle` seam for `hrdr run`,
  `hrdr mcp`, `hrdr acp`, the TUI and the hub; `hrdr run` is ephemeral,
  `hrdr mcp` and `hrdr acp` save; host owns startup, save, all-agent canonical
  records and interactive `ask`; slices 1–2 (seam + run, saving), `hrdr mcp`
  ([mcp-server.md](../mcp-server.md)), TUI 4.1–4.4, hub 5.1–5.3 and
  [hrdr-acp](hrdr-acp.md) beside the TUI and hub. Slice 1 uses one submit
  function over `InputQueue` inside the host and does not depend on
  [messaging-router](messaging-router.md) slice 1 or the display clean-up.
- `/usage` for subscriptions and ACP agents — shipped 2026-12-21 — one
  pools/meters usage model for every provider (`QuotaPool` / `QuotaMeter`),
  ChatGPT OAuth windows from the `x-codex-*` headers and `codex.rate_limits`,
  OpenCode Go's 429 limit, ACP `quota/status` and reported cost charged by the
  provider's `billing` key, a `remote usage:` row on every card, and the
  read-only `agent_usage` tool on the report the `/usage` page renders
- [Terminal migration from crossterm to ttyr](ttyr-migration.md) — planned (in
  the backlog's Next list) — the ratatui backend, event reader, terminal modes,
  title and cursor, Windows VT input and PTY tests move onto `ttyr 0.3`, then
  crossterm leaves the workspace; the cursor-flicker re-check rides on it
- Split large files into modules — shipped 2026-12-23 — the move-only slices
  along each large file's existing seams
- [Shared organisation rules for existing code](org-rules.md) — in progress —
  slice 1 docs layout conversion shipped 2026-12-25 (backlog per-item files,
  plan/README.md rename, shipped/retired plan cleanup); slices 2–9 (clippy lint
  tables, one module file style, naming violations, `#[allow]` reasons, stale
  plan/slice citations) remain after the jail work
- `hrdr mcp` (MCP server) — shipped 2026-12-29 — nine session tools over the
  [agent-seam](agent-seam.md) seam on stdio, classic handshake, 20–30 s bounded
  calls, detached session owner, trust/policy/cost/two-writer safety, shared MCP
  protocol module including `hrdr __peer mcp`, and the coder/reviewer first-use
  proof; details in [mcp-server.md](../mcp-server.md)
- [`hrdr acp` (ACP server)](hrdr-acp.md) — in progress — ACP v1 stable
  translator over the [agent-seam](agent-seam.md) seam, v1 methods/notifications
  mapped to `SessionCommand`/`SessionHandle`, capability-gated updates,
  `AskQueue` permissions and refusal policy, persisted sessions and child
  sessions
- [Nurture: babysitting tool and layered skills](nurture.md) — planned — native
  `nurture` GitHub watch tool suite (issues, PRs, whole repos and orgs;
  persisted cursors/ETags, self-ignoring events, `gh` auth,
  session-seam/background-watch integration) plus a built-in layered `nurture`
  skill bundle and playbooks; designed alongside agent-seam, messaging-router,
  transcript-core and hub-tui-parity, the org-rules refactors, and the shared
  watch-identity refactor
- [Prompt on demand: move procedural guidance into built-in skills](prompt-on-demand.md)
  — planned — move long delegation, git/commit, style/testing/debugging and
  verification/shell detail from the always-on templates into built-in skills
  loaded on demand, keeping safety invariants resident and measuring local
  prefill/TTFT before and after
- Rebirth: restart the running session in place — shipped 2027-01-01 — the
  main-agent-only `rebirth` tool, the TUI graceful exit with the one-shot
  continuation marker and explicit resume by id, and the Unix in-place relaunch
  in `apps/hrdr/src/relaunch.rs` (called from `main.rs`; Windows refused, its
  refusal test runs on Windows CI while the Unix-only e2e paths cover Unix
  only); decisions in [tui.md](../tui.md#rebirth)

## Build order

The order — the seam, then `hrdr mcp`, then `hrdr acp` — is the owner's of
2026-12-26. The authoritative build order and prerequisites are in
[agent-seam](agent-seam.md#prerequisites) and
[agent-seam](agent-seam.md#slices-in-build-order); the short list here is:

1. [transcript-core](transcript-core.md): `Record` move (2a-2), stamped core
   `Event` (2b), `StampSource`/producers (2c), durable record fields and
   continuation seeding (2d) and `hrdr run --json` stamps (2e) are done; the
   storage seam (Slice 2) remains for the hub slices. Display Slices A and B and
   Slice 3 (TUI consumes the unified activity view model) are done. Slice 4 S4-A
   (bridge crate and deterministic checked-in WASM artifact pipeline) is done;
   S4-B (CSP/MIME, service worker, PWA loader, browser tests) remains. Slice 3
   is not a prerequisite for [agent-seam](agent-seam.md) slice 1; display Slice
   B is one for [hrdr-acp](hrdr-acp.md) slice 2.
2. [agent-seam](agent-seam.md) slices 1–2: seam V1 with `hrdr run` (one submit
   function over `InputQueue` inside the host), then save, lock, list, resume,
   fork, close. [messaging-router](messaging-router.md) slice 1 (`MessageRouter`
   with `Steer` and admission) and [input-queue](input-queue.md) slice 1
   (command audit and queued variants, after
   [transcript-core](transcript-core.md) slice 2b for `AgentRef`) can land
   before or after [agent-seam](agent-seam.md) slice 1 where disjoint;
   [agent-seam](agent-seam.md) slice 1's submit function calls
   `MessageRouter::send` once [messaging-router](messaging-router.md) slice 1
   has landed.
3. `hrdr mcp` — shipped 2026-12-29; details in
   [mcp-server.md](../mcp-server.md).
4. [agent-seam](agent-seam.md) slices 4.1–4.4 (TUI), then slices 5.1–5.3 (hub)
   with [hub-tui-parity](hub-tui-parity.md) on that seam. Slice 4.4 also
   requires [input-queue](input-queue.md) slice 1; slice 5.2 requires
   [transcript-core](transcript-core.md)'s storage seam and implements the hub
   store ([transcript-core](transcript-core.md) Slice 5 owns the format,
   [hub-tui-parity](hub-tui-parity.md) Slice 7 keeps hub-only state, retention
   numbers and permissions).
5. [hrdr-acp](hrdr-acp.md): `hrdr acp` waits for [agent-seam](agent-seam.md)
   slice 2, the shared MCP protocol module from `hrdr mcp`
   ([mcp-server.md](../mcp-server.md)) and
   [transcript-core](transcript-core.md)'s display Slice B, and can run beside
   its slices 4 and 5; its cross-load test waits for `hrdr mcp`'s saved
   sessions.
6. [Nurture](nurture.md): slices 0–1 can start alongside the work above (slice 0
   is the shared watch-identity/outcome refactor); slice 2 waits for slice 0 and
   migrates its host-owned clear/close with [agent-seam](agent-seam.md) slice
   4.4; slice 4 waits for the built-in skill extraction prerequisite and
   slice 1.
7. [Prompt on demand](prompt-on-demand.md): starts after the built-in skill
   extraction mechanism lands; slices 1–4 can land independently, slice 5
   records the final measurement and guard.
8. Rebirth — shipped 2027-01-01; details in [tui.md](../tui.md#rebirth).
