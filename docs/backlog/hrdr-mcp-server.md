# `hrdr mcp`: hrdr as an MCP server

Raised 2026-12-26 by the owner.

**Open:** implement [plan 33](../plan/33-hrdr-mcp.md): nine session tools on
stdio over [plan 28](../plan/28-agent-seam.md)'s `SessionService` /
`SessionHandle`, so any MCP harness (Claude Code, Codex, opencode, Antigravity,
hrdr itself) can start, send to, wait on, resume and cancel saved hrdr sessions,
including a coder sent back with review findings.

**Decided (owner, 2026-12-26):**

- Built into hrdr as `hrdr mcp`, not a separate bridge or plugin.
- `hrdr mcp` and [`hrdr acp`](hrdr-as-acp-agent.md) are thin translators over
  one seam; [plan 28](../plan/28-agent-seam.md) owns that seam, not a second
  one. Order: the seam, then `hrdr mcp`, then `hrdr acp`.
- Callers may choose any model configured in hrdr and can only narrow policy;
  `hrdr mcp` sessions are saved (`Persistence::Save`); `ask` fails closed.
- Classic MCP initialize handshake now (`2025-06-18` fallback); `2026-07-28`
  stateless mode is later.
- A run keeps going after its MCP client closes, until it is told to stop; a
  second write-capable session in one folder is refused; an optional total cost
  cap over all sessions exists beside the one per session.

Three of plan 28's four owner calls (2026-12-26) concern `hrdr mcp` and are now
decided — see [plan 28](../plan/28-agent-seam.md)'s decided list; the fourth is
cron removal.

**What it takes:** the five slices in [plan 33](../plan/33-hrdr-mcp.md),
starting with the shared MCP protocol module (including `hrdr __peer mcp`), then
the stdio server and tools, detached owner IPC, safety rules and the
coder/reviewer restart proof.

**Evidence:** `crates/hrdr-agent/src/acp/mcp_bridge.rs` already serves some of
hrdr's tools over loopback HTTP MCP to the ACP agents that hrdr drives;
`apps/hrdr/src/cli.rs` has no `mcp` subcommand.
