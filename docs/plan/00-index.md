# Plans

The list of phases. One line per phase: a link to its file and its status. Each
phase file says what is intended, in what order, and what is still open; the
[backlog](../backlog.md) holds what was raised and not done.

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
- [04 — Background shell panel](04-background-panel.md) — shipped 2026-12-18 —
  session-wide status count and live panel (main + sub-agents), finished-command
  retention (`retention_command_purge_after`), `F3` / keyboard-selectable
  `/background` list, and live-refreshing `/background <id>` detail popup
- [05 — Custom status line, usage and hudr](05-statusline-usage.md) — shipped
  2026-12-12 — the custom command, and hudr's in-process bar as the default
  status row with `native` as the opt-out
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
- [19 — Message seam trust and coordination](19-message-seam.md) — planned —
  unify model-to-model messaging (remove `agent_steer`; main↔main, main→own
  sub-agent as user instruction, sub-agent→own main and siblings with verified
  sender markers; sub-agents cannot message other sessions), give verified peer
  messages a semi-trusted "trust but verify" framing while web search/fetch
  stays fully untrusted, and prompt agents to reply proactively to peer
  coordination messages
- [20 — Remote-control hub ready for real deployment](20-hub-remote.md) —
  planned — fix cross-machine session identity/collisions, fail-closed node auth
  and HTTP/TLS hardening, dead approval API, reconnect/replay/sequence and stale
  registration state, bounded capabilities/state, deployment ergonomics, and PWA
  completion/tests
