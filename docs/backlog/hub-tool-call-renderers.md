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

## Renderer concepts (proposal, 2026-01-01)

Shared card anatomy for every tool: status mark/spinner, tool icon + name,
one-line target headline, compact meta chips (duration, `+N/-M`, exit code,
match count), and an expand/collapse chevron with `aria-expanded`; full-width
44px header on touch, keyboard toggle, copy buttons, bounded height with "show
more", and sanitized/escaped content. Cards sit inside the TUI-style activity
summary sections.

- **shell:** terminal card with `$ command` line (description as subtitle), exit
  badge, streaming live tail with "jump to latest", red-tinted error lines,
  collapsed long output with line count, copy command/output.
- **read:** file chip with path + `L120–168` range chips; expanded
  syntax-highlighted, line-numbered content with requested range emphasized;
  copy path.
- **write:** path + create/overwrite badge + language; syntax-highlighted code
  body and line count; failures show error text; copy.
- **edit / replace:** diff card with path, `+N −M` summary, green additions, red
  removals, muted context, accent hunk headers and a separate amber/red `[lsp]`
  diagnostics panel; replace adds pattern/replacement and glob/scope pills.
  Render in full and break sections like the TUI.
- **grep / find:** search card with pattern and path/glob scope chips, result
  count, grouped-by-file matches with line numbers and matched text highlighted;
  copy results; expand/collapse per file.
- **ls / tree:** directory card with path and entry count; compact icon list for
  `ls`, collapsible indented tree with folder counts for `tree`, depth/row caps
  with "show more".
- **git:** subcommand chip (`git status --short`); parse status into
  staged/unstaged/untracked groups, diff output reuses the diff card, log output
  as commit rows; generic output code block fallback.
- **todo_list / todo_create / todo_update:** visual list diff — removed or
  cancelled items struck through and dimmed (red `−` marker), unchanged items
  normal, newly added items green with `+`/NEW badge, status transitions shown
  with status icons/arrows (`pending → in_progress`, ✓ completed); `#id` chips
  and stable sort; derive changes from args + result (or previous snapshot),
  with `todo_create` showing all new items green.
- **goal tools:** target icon; `goal_set` shows the goal text bold with a set
  badge; `goal_show` shows pending/paused pill + full goal; pause/resume/clear
  show the state transition and reason; compact one-liner expandable to text.
- **task / sub-agent:** agent card with persona icon, prompt excerpt, running
  status, elapsed/token chips, and an open-child-transcript link; expandable
  task text and result summary.
- **web fetch:** link-preview card with domain/title/URL, content type and size
  chips, expandable extracted text; status badge on HTTP errors; external link
  opens with `rel="noopener noreferrer"` and a safe URL check.
- **web search:** query pill + numbered result cards with title, domain,
  snippet, external safe links, result count.
- **memory tools:** memory name/type/scope chips; view shows Markdown body,
  write/edit shows preview/diff, delete shows the removed name, search shows
  query + ranked matches.
- **ask:** distinct interactive question card with full-width option buttons and
  pending/answered state (already partly present) — keep it visually primary
  over passive tool cards.
- **unknown / MCP / skill / other tools:** generic structured card with icon,
  pretty key/value argument rows (bounded, expandable), output block with error
  styling and copy; never dump raw giant JSON.
- **Fallback rules:** prefer structured data from the shared transcript view
  model once available; keep pure parsers per renderer in testable JS modules
  and Svelte components rendering-only; cover every renderer with tests and
  Playwright mobile interaction.
