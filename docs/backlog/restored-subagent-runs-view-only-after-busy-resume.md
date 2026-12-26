# A resume while the agent lock is busy leaves restored sub-agent runs view-only

Raised 2026-12-23.

**Open:** `restore_subagent_rows` (`crates/hrdr-tui/src/app/session.rs`)
rebuilds each saved run only under `self.agent.try_lock()`; a lock held by an
MCP connect or a model switch answers `None` and the row is registered with
`main agent is busy during restore`, though its saved scope could rebuild once
the lock frees. Read from the code, not observed.

**What it takes:** host-owned session/subagent lifecycle
(`SessionService::resume`/`attach`, host-installed `AskQueue`, sole save writer)
in [agent-seam](../plan/agent-seam.md) slices 1–2 and 4.1–4.3; re-check whether
the busy-lock restore gap survives and close this item if it does not. If it
does, retry `restore_subagent_rows` once the agent lock frees (or queue the
rebuild on `AgentHandle`).
