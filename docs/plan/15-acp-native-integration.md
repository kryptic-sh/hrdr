# 15 — Native-feeling ACP integration

Status: **planned** (recorded 2026-12-16). Builds on shipped Plan 13 (ACP v1
stdio client, `/model` discovery, turn execution, and `AskQueue` permissions)
and coordinates with [14 — Unified `/usage` panel](14-usage-panel.md).

## Goal

Make ACP-backed sessions (`agy acp`, `claude-agent-acp`, `codex-acp`,
`opencode acp`, `gemini --acp`, `command-code-acp`) feel as close to a native
`hrdr` session as ACP allows — sharing `hrdr`'s peer messaging, sub-agent
delegation, MCP servers, session resume, TODO panel, mode switching, and rich
tool rendering without violating ACP's agent-owned system prompt boundary.

## Scope & ACP boundary

ACP is an agent-to-client protocol: the ACP binary owns its own system prompt,
built-in file/shell tools, and safety rails (which is why providers that
prohibit third-party consumer OAuth allow ACP). Rather than trying to replace
the ACP agent's system prompt, `hrdr` integrates through ACP's standard host
extension points:

1. **In-process `hrdr` MCP bridge (`session/new.mcpServers`):**
   - Expose `hrdr`'s live session tools to the ACP agent over MCP (HTTP or stdio
     matching `agentCapabilities.mcpCapabilities`):
     - **Peer messaging:** `sessions` and `message_session` (reusing the
       session's active `Messaging` / `Outbox` runtime).
     - **Sub-agent delegation:** `task_spawn`, `task_status`, `task_steer`,
       `task_cancel`, `task_peer_access`, and `task_release` backed by the
       running session's `AgentRegistry` — letting an ACP main agent spawn and
       manage native `hrdr` sub-agents (including cross-provider sub-agents on
       DeepSeek, Codex, Claude API, or another ACP model) right inside `hrdr`'s
       sub-agent pane.
   - Forward `hrdr`'s user-configured `[[mcp]]` servers into
     `session/new.mcpServers` so MCP tools work identically across direct API
     and ACP sessions.
   - When the ACP server advertises `_meta.antigravity.systemPrompt.append` (or
     an equivalent append hook), append a short note describing the attached
     `hrdr` MCP tools.
2. **Persistent ACP session resume (`session/load` / `session/resume`):**
   - Store the ACP server's `sessionId` (and ACP provider key) in
     `SessionState`.
   - When `hrdr` resumes a saved session (`auto_resume` or `/resume`) and the
     ACP server advertises `loadSession` or `sessionCapabilities.resume`, call
     `session/load` / `session/resume` to continue the server-side conversation
     instead of starting a blank ACP session; fall back cleanly to `session/new`
     if the server reports the session no longer exists.
3. **TUI event & control parity:**
   - **TODO panel:** map `SessionUpdate::Plan` entries directly into `hrdr`'s
     native `Todos` panel.
   - **Mode switching:** map ACP modes (`default`, `accept-edits`, `auto`,
     `plan`) via `session/set_mode` to `hrdr`'s mode toggle.
   - **Slash commands:** capture `available_commands_update` (e.g. `agy`'s
     `/usage`, `/compact`, `/plan`) and allow forwarding ACP-native slash
     commands cleanly.
   - **Tool rendering:** render `tool_call_update` diffs and file paths in
     `hrdr`'s native tool cards.
4. **Tier & usage parity (with Plan 14):**
   - Surface ACP plan tier (`_meta.antigravity.tier`), live `used / size`
     context window, and per-turn token counters in `hrdr`'s per-focused-agent
     status bar and `/usage` page.

## Phased plan

1. **ACP session resume (`session/load` / `session/resume`).** Persist ACP
   `sessionId` in `SessionState`, implement `session/load` + `session/resume` in
   `AcpClient`, and test resume + expired-session fallback against the fake ACP
   server.
2. **In-process `hrdr` MCP bridge & `[[mcp]]` forwarding.** Pass `hrdr`'s peer
   messaging tools, `AgentRegistry` sub-agent tools, and user `[[mcp]]` servers
   via `session/new.mcpServers`, plus optional `systemPrompt.append` hint.
3. **TUI parity (`Plan` → TODOs, `session/set_mode`, ACP slash commands, tool
   diffs).** Wire remaining ACP session updates and controls into `hrdr-tui`.
