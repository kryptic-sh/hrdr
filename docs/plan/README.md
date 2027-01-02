# Plans

The list of phases. One line per phase: a link to its file and its status. Each
phase file says what is intended, in what order, and what is still open; the
[backlog](../backlog/README.md) holds what was raised and not done.

Priority order (owner, 2026-12-20): bug fixes first, then refactors, then
features. The backlog's Next list is the work queue. Both this list and the
backlog's list are ordered by importance, most important first (top to bottom);
the build order below gives dependencies.

## Open plans

- [Sign in with ChatGPT through OpenAI's route for open-source apps](chatgpt-sign-in.md)
  — **in progress** — replaces the login that borrows the Codex CLI's client id
  and ChatGPT's private endpoint, and moves TLS to `rustls-graviola`; built on
  one branch and landed whole
- [Shared transcript core (Rust native + WebAssembly)](transcript-core.md) —
  **in progress** — design, measurements and decisions are in
  [transcript-core.md](../transcript-core.md); Slice 1 and 2a-1 shipped
  `hrdr-transcript` (entry model/reducer/queries, wasm32 check in CI); 2a-2, 2b,
  2c, 2d and 2e are done; Display Slices A and B and Slice 3 (TUI consumes the
  unified activity view model) are done; Slice 4 S4-A (the
  `hrdr-transcript-wasm` bridge crate and deterministic checked-in WASM artifact
  pipeline) and S4-B (CSP/MIME serving, service-worker precache, the PWA adapter
  loader, the shared highlighter and browser tests) are done (2027-01-01); the
  `SessionStore` layout seam of Slice 2 landed 2027-01-01. Remaining: the rest
  of Slice 2 (the hub on `SessionStore`, `PersistedSubagentRun` paths relative
  to the session directory), Display Slice C and Slice 6; Slice 7 (the golden
  parity fixtures) landed 2027-01-02; its owner calls are decided
- [One session seam](agent-seam.md) — **in progress** — slices 1–2 (2026-12-29)
  and 4.1 (2026-12-30) are done, and slice 3 is `hrdr mcp`, shipped 2026-12-29
  ([mcp-server.md](../mcp-server.md)). Remaining: slices 4.2–4.4 (TUI on the
  seam), then 5.1–5.3 (hub on the seam) with [hub-tui-parity](hub-tui-parity.md)
  on it, and [hrdr-acp](hrdr-acp.md) beside them. 4.4 also needs
  [input-queue](input-queue.md) slice 1 and
  [transcript-core](transcript-core.md) Display Slice C (`/export`); 5.2 needs
  [transcript-core](transcript-core.md) Slice 2 (storage seam)
- [Full hub ↔ TUI parity](hub-tui-parity.md) — **in progress** — Svelte 5 PWA
  migration (Vite/npm, embedded built assets, strict CSP, versioned service
  worker, Vitest + Playwright E2E and build-freshness CI gate) shipped
  2026-12-20; Markdown rendering and streaming performance and 6a-1 (minimal
  view-only child wire) shipped 2026-12-20. Slices 3–5 are superseded, 6a-2 is
  deleted, 12 is re-scoped onto [agent-seam](agent-seam.md) slices 4.4, 5.1 and
  5.3, and 16 is resolved. Remaining: 7 (its write path landed 2027-01-02, with
  retention and pruning still open) and 8–11, 9b, 13–15 and 17 — the durable hub
  store's retention and pruning, history API and fetch-on-demand, opening a
  hub-stored session in the TUI, PWA offline/rendering parity, reasoning stats,
  authorization policy, composer parity, attachment uploads (Slice 15 split into
  15a upload API and host delivery, 15b PWA composer, 15c transcript
  rendering/history/lifecycle; among other prerequisites it needs agent-seam
  5.1–5.3, Slice 8's history API, [transcript-core](transcript-core.md) Slice
  5's attachment-reference record field, Slice 13's authorization policy and
  [messaging-router](messaging-router.md) slice 3 — the dependencies are in the
  plan); the owner decisions are in the plan
- [Session metadata and lifetime stats](session-stats.md) — **planned** — track
  the session's `rebirth_count` in its metadata file, audit and add lifetime
  counters (turns, prompts/steers, compactions, tool/model calls, subagents,
  resumes, model switches) with reset rules, and surface them in `/usage` and
  the status-line payload; starts after [transcript-core](transcript-core.md)
  Slice 2's session-file work
- [Sub-agent report context after main compaction](subagent-compaction-context.md)
  — **planned** — when the main agent has compacted since a sub-agent first
  started, the result handed back includes all prompts given to that run plus
  its end summary so main knows the instructions; depends on session-stats'
  compaction timestamps
- [Messaging through one transport router](messaging-router.md) — **in
  progress** — slice 1 landed 2027-01-01: `Destination`, `Message`, `Receipt`,
  `DeliveryTicket` and `MessageRouter::send` front `Router` and `SessionRouter`,
  with every caller moved onto it. Still open: slice 2 moves local-IPC and
  network inbound, and agent-seam's host submit function, onto `send`; slice 3
  carries attachments in session; slice 4 deletes
  `Transport`/`InProcess`/`Address`
- [One typed input queue for messages and commands](input-queue.md) — **in
  progress** — slice 2 (turn reservation in the host) landed with
  [agent-seam](agent-seam.md) slice 1; slice 1 (command classification, the
  `AgentRef`-named queued commands, line-split drafts and the queued `!command`)
  landed 2027-01-01, leaving the other queued commands' variants, cancel restore
  and peer order in the [backlog item](../backlog/input-queue.md); it is a
  prerequisite for [agent-seam](agent-seam.md) slice 4.4
- [hrdr acp](hrdr-acp.md) — **in progress** — slices 1–3 (shared v1 wire, the
  minimal server on the seam, then tools, plans, usage and guardrail
  permissions) shipped 2026-12-30 and 2027-01-01; slices 4 and 5 (persisted
  sessions and load/list/close/resume; capability-gated child sessions, notices
  and elicitation) landed 2027-01-02; slice 6 (optional later capabilities, an
  owner call) remains. Its prerequisites all landed: [agent-seam](agent-seam.md)
  slice 2, the shared MCP protocol module from `hrdr mcp`, and
  [transcript-core](transcript-core.md) display Slice B
- Nurture: babysitting tool and layered skills — **done** — retired 2027-01-01;
  shipped record below, and the lasting facts and decisions in
  [nurture.md](../nurture.md)
- [Memory redesign: plain files, native edits, harness-held metadata](memory-redesign.md)
  — **in progress** (owner, 2027-01-02) — Slice 1 (frontmatter schema and the
  derived index) landed 2027-01-02; Slices 2–5 are open. Files stay plain
  Markdown; the memory roots become writable by the ordinary `read`/`write`/
  `edit` tools, the harness holds the frontmatter and regenerates the index, and
  write-time guards (type, duplicates, index cap, scope, secrets) replace the
  whole-body `memory_edit` rewrite
- [Prompt on demand: move procedural guidance into built-in skills](prompt-on-demand.md)
  — **planned, ready to start** — the built-in skill extraction mechanism it
  waits for landed 2027-01-01 (`cdfaae8`); slices 1–5 are not started. Move long
  delegation, git/commit, style/testing/debugging and verification/shell detail
  from the always-on templates into built-in skills loaded on demand, keeping
  safety invariants resident and measuring local prefill/TTFT before and after
- [Terminal migration from crossterm to ttyr](ttyr-migration.md) — **planned**
  (in the backlog's Next list) — nothing started. The ratatui backend, event
  reader, terminal modes, title and cursor, Windows VT input and PTY tests move
  onto `ttyr 0.3`, then crossterm leaves the workspace; the cursor-flicker
  re-check rides on it. Its key-type slice conflicts with
  [agent-seam](agent-seam.md) slices 4.2–4.4 in `crates/hrdr-tui/src/app/`
- [Shared organisation rules for existing code](org-rules.md) — **in progress**
  — slice 1 docs layout conversion shipped 2026-12-25 (backlog per-item files,
  plan/README.md rename, shipped/retired plan cleanup); slices 2–9 (clippy lint
  tables, one module file style, naming violations, `#[allow]` reasons, stale
  plan/slice citations) remain after the jail work. Figures re-checked
  2027-01-01 in the plan
- [Image and document input](images.md) — **planned** — pasted file paths become
  `@path` mentions and attach on send; `read` returns PNG/JPEG/GIF/WebP/PDF
  results as provider-parseable attachments with modality/size/session handling

## Parked for owner discussion

- [`/buddy` companion](buddy.md) — **parked** — local terminal companion with
  three built-in buddy defaults plus user/agent-created buddy files in the
  config dir (on-demand agent tools take personality + ASCII art), picker and
  commands, static/animated ASCII sprite beside the input with click-to-pet and
  hover, and local event-driven quips. The owner's go/no-go is in the backlog
  ([buddy-companion](../backlog/buddy-companion.md))
- Text-to-speech — parked for owner discussion 2026-12-20; design and licensing
  research in [speech.md](../speech.md); owner decision in the backlog
- Speech-to-text — parked for owner discussion 2026-12-20; shared speech seam,
  capture/VAD, transcription pipeline and hub/PWA transport in
  [speech.md](../speech.md); owner decision in the backlog

## Shipped and retired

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
- Message seam trust and coordination — shipped 2026-12-20 — trust tiers and
  verified peer framing (`PeerKind`, `Origin::Orchestrator`,
  `wrap_verified_peer`), role-aware `session_list`/`session_message` with
  sub-agent→main delivery and idle wake, the old steer tool removed, and
  capability-gated coordination guidance
- Remote-control hub ready for real deployment — retired 2026-12-25 — shipped
  identity/auth/deployment work and decisions in [hub.md](../hub.md); `hrdr run`
  stays ephemeral and unregistered ([hub-tui-parity](hub-tui-parity.md)
  Slice 16)
- One session id space and the todo tools — shipped 2026-12-21 — one persisted
  `SessionIds` counter for every id the model or user refers to, seeded on
  resume; one id parser (`parse_id` / `id_arg`); `todo_list` / `todo_create` /
  `todo_update` replacing the replace-only `todo`, with `waits_on` taking any
  id; todos and goals carried through compaction
- `/usage` for subscriptions and ACP agents — shipped 2026-12-21 — one
  pools/meters usage model for every provider (`QuotaPool` / `QuotaMeter`),
  ChatGPT OAuth windows from the `x-codex-*` headers and `codex.rate_limits`,
  OpenCode Go's 429 limit, ACP `quota/status` and reported cost charged by the
  provider's `billing` key, a `remote usage:` row on every card, and the
  read-only `agent_usage` tool on the report the `/usage` page renders
- Split large files into modules — shipped 2026-12-23 — the move-only slices
  along each large file's existing seams
- `hrdr mcp` (MCP server) — shipped 2026-12-29 — nine session tools over the
  [agent-seam](agent-seam.md) seam on stdio, classic handshake, 20–30 s bounded
  calls, detached session owner, trust/policy/cost/two-writer safety, shared MCP
  protocol module including `hrdr __peer mcp`, and the coder/reviewer first-use
  proof; details in [mcp-server.md](../mcp-server.md)
- Rebirth: restart the running session in place — shipped 2027-01-01 — the
  main-agent-only `rebirth` tool, the TUI graceful exit with the one-shot
  continuation marker and explicit resume by id, and the Unix in-place relaunch
  in `apps/hrdr/src/relaunch.rs` (called from `main.rs`; Windows refused, its
  refusal test runs on Windows CI while the Unix-only e2e paths cover Unix
  only); decisions in [tui.md](../tui.md#rebirth)
- Nurture: GitHub watches and the layered skill — shipped 2027-01-01 — the
  shared repeating-watch seam (`RepeatSpec`, the per-run outcome), the `nurture`
  module with one-shot poll, armed native watcher and repo/org targets, and
  built-in skill extraction with the `nurture` playbook; the end-to-end
  scripted-`gh` program test closed the last slice; facts, event table,
  rate-limit rules and decisions in [nurture.md](../nurture.md)

## Build order

The order — the seam, then `hrdr mcp`, then `hrdr acp` — is the owner's of
2026-12-26. The authoritative build order and prerequisites are in
[agent-seam](agent-seam.md#prerequisites) and
[agent-seam](agent-seam.md#slices-in-build-order); the short list here is the
work queue's order. Each step names the earlier steps it needs; anything else
can run in parallel.

1. Prerequisites for the seam: [input-queue](input-queue.md) slice 1 (needed by
   agent-seam 4.4) and [transcript-core](transcript-core.md) Display Slice C
   (`/export`, needed by agent-seam 4.4).
   [messaging-router](messaging-router.md) slice 1 (`MessageRouter::send`) has
   landed (2027-01-01), but agent-seam's host submit function has not moved onto
   it: that is in messaging-router slice 2, before or after agent-seam 4.4.
2. [agent-seam](agent-seam.md) slices 4.2–4.4 (TUI on the seam): 4.2 and 4.3
   need nothing from step 1; 4.4 needs step 1's input-queue slice 1 and Display
   Slice C.
3. [transcript-core](transcript-core.md) Slice 2 (the rest of the storage seam —
   the `SessionStore` layout seam landed 2027-01-01; the hub adoption and
   relative sub-agent paths remain) and Slice 5, needed by agent-seam 5.2; can
   run beside steps 1–2.
4. [agent-seam](agent-seam.md) slices 5.1–5.3 (hub on the seam), with
   [hub-tui-parity](hub-tui-parity.md) on it: 5.1 needs slice 4.4; 5.2 needs 5.1
   and step 3; 5.3 needs 4.4 and 5.1. 5.2 implements the hub store
   ([transcript-core](transcript-core.md) Slice 5 owns the format,
   [hub-tui-parity](hub-tui-parity.md) Slice 7 keeps hub-only state, retention
   numbers and permissions).
5. [messaging-router](messaging-router.md) slices 2–4 follow its slice 1; slice
   3 (attachments on in-session messages) feeds
   [hub-tui-parity](hub-tui-parity.md) Slice 15 (attachments from the PWA). Its
   order: 15a (upload API, staging store, host delivery) needs step 4's
   agent-seam 5.1–5.3, Slice 13's authorization policy and messaging-router
   slice 3; 15b (PWA composer) and then 15c (transcript rendering, history and
   lifecycle, which also needs step 3's [transcript-core](transcript-core.md)
   Slice 5 attachment-reference record field — 2d landed without it — and Slice
   8's history API) follow 15a.
6. [hrdr-acp](hrdr-acp.md) slice 6 (optional later capabilities, owner call):
   slices 3–5 landed 2026-12-30 to 2027-01-02, and all its prerequisites landed
   ([agent-seam](agent-seam.md) slice 2, the shared MCP protocol module from
   `hrdr mcp`, [transcript-core](transcript-core.md) display Slice B), so it can
   run beside steps 2 and 4.
7. [transcript-core](transcript-core.md)'s remaining slice 6;
   [hub-tui-parity](hub-tui-parity.md)'s remaining slices 7–11, 9b, 13–15 and 17
   ride agent-seam 5.x, step 3 and step 5.
8. [Prompt on demand](prompt-on-demand.md): its prerequisite (built-in skill
   extraction, `cdfaae8`) landed 2027-01-01; slices 1–4 can land independently
   and slice 5 records the final measurement and guard. Independent of the seam.
9. [Terminal migration from crossterm to ttyr](ttyr-migration.md): starts after
   agent-seam slices 4.2–4.4, whose TUI files its key-type slice rewrites.
10. [Shared organisation rules](org-rules.md): slices 2–9 once the jail work
    lands; independent of the others.
11. [Image and document input](images.md) — planned;
    [`/buddy` companion](buddy.md) — parked on the owner's decision.
12. Rebirth — shipped 2027-01-01; details in [tui.md](../tui.md#rebirth).
13. [Session metadata and lifetime stats](session-stats.md): starts after
    [transcript-core](transcript-core.md) Slice 2's session-file work; slice 1
    is the requested `rebirth_count` plus `/usage` display, then lifetime
    counters (including main/sub-agent compaction timestamps) and surfaces.
14. [Sub-agent report context after main compaction](subagent-compaction-context.md):
    after session-stats Slice 2's compaction tracking; includes all prompts plus
    the end summary in a sub-agent's result when main compacted since it
    started.
