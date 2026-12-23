# ACP tool calls carry backend shapes into the transcript

Raised 2026-12-20.

**Open:** `turn_loop` puts ACP `ToolCall.title` (free prose) into
`ToolStart.name` and uses `kind` only when `title` is empty, so everything keyed
on tool name (`tool_display`, `is_always_full_tool`, TUI group summaries)
misreads ACP calls; `SessionUpdate::Plan` replaces the whole todo list with
positional ids outside the session counter (`acp_plan_entries_to_todos`).

**What it takes:** map ACP `kind` to a canonical tool category at the ACP
boundary; `title` is the display label only, and `kind` is used only when
`title` is empty.

**Evidence:** `crates/hrdr-agent/src/turn_loop/acp.rs`,
`crates/hrdr-agent/src/acp/session.rs` (`acp_plan_entries_to_todos`),
`docs/tools.md#todo-tools`.
