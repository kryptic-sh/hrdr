# Custom hub renderers for every tool call (including todo diff styling)

Raised 2026-01-01 by the owner.

**Open:** tool calls in the hub PWA render through one generic tool card
(`tool-display.js`, `TranscriptRow.svelte`, `TranscriptItem.svelte`). The owner
wants custom HTML/CSS rendering for every tool-call segment so each tool reads
clearly and looks good on web/mobile, matching what the TUI shows for each tool
rather than dumping arguments/output as text.

- Add a dedicated Svelte renderer/CSS treatment per tool family (shell, read,
  write/edit/replace with diff styling, ls/tree/find/grep, git, web/search,
  sub-agent/task, ask, plan/todo tools, and any other built-in tools) with
  sensible fallbacks for unknown/MCP tools.
- **Todo updates must render as a visual list diff:** removed items struck
  through, existing items as normal text, newly added items in green (and
  completed/status changes clearly marked), like a compact diff of the todo list
  on each `todo_create`/`todo_update` call.
- Keep the TUI's information per tool (args, streaming output, result, ok/error,
  diff colors, expand/collapse rules) while adapting layout and touch targets
  for web/mobile; preserve error tails, bounded heights and escape/sanitization
  of all tool content.
- Prefer structured tool metadata from the shared transcript model
  ([thinking-tool-grouping](thinking-tool-grouping.md)) where available instead
  of re-parsing prose in the PWA; keep pure presentation helpers testable.
- Tests: per-tool unit/component rendering tests (including todo diff
  removed/added/new states, long output truncation/expansion, errors, unknown
  tools) and Playwright coverage for the interactive expand/collapse and mobile
  layout. Rebuild `dist/` and keep `npm run check:build` fresh.

**Evidence:** `crates/hrdr-agent/web/hub/src/lib/tool-display.js`,
`TranscriptRow.svelte`, `TranscriptItem.svelte`, `app.css`,
`crates/hrdr-tui/src/ui/tool_render.rs`, `crates/hrdr-tui/src/ui/tool_group.rs`,
`crates/hrdr-tools/src/tools/todo.rs`.
