# Plans

The list of phases. One line per phase: a link to its file and its status. Each
phase file says what is intended, in what order, and what is still open; the
[backlog](../backlog.md) holds what was raised and not done.

- 01 — One messaging seam — shipped 2026-12-14 — `Address`, `AgentId`, `Origin`,
  `Envelope`, `Mailbox`, `Transport` and `InProcess` in
  `crates/hrdr-agent/src/seam.rs`, `SteeringQueue` removed, `drain_background`
  and inbound `local_ipc` delivering onto `Mailbox`, and cross-transport seam
  tests
- [03 — Peer messaging across machines](03-remote-messaging.md) — discussion; 01
  shipped
- [04 — Background shell panel](04-background-panel.md) — in progress — slices 1
  and 2 shipped; presentation (keyboard selection, live popup, view scope) open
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
- [10 — Messaging across harnesses](10-cross-harness-messaging.md) — planned
  (2026-12-13) — blocked on 01 and 03; an adapter per harness over the same
  authenticated envelope, so hrdr, Claude Code, Codex and antigravity sessions
  can address each other
- 11 — Releasing sub-agents — shipped 2026-12-14 — `AgentRegistry::release`, the
  `task_release` tool (`{ id?, all? }`), the sub-agent retention reminder on
  `BackgroundKind::Task` deliveries, and view-only restored-row pane fallback
  when a viewed sub-agent is released
