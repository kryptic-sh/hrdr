# Show generation performance stats without verbose mode

Raised 2026-12-18.

**Open:** live generation stats (tok/s, output tokens, ttft, elapsed, ctx in/out
ratio, started — `loader_line` in `crates/hrdr-tui/src/ui/panels.rs`) appear
only when `app.verbose` is on, but verbose also expands every tool result. Add a
separate positive hrdr UI config flag (naming per AGENTS.md), wire it into
`App`, and show the loader/stats when that flag is on even with verbose off
(keep compaction's indicator as-is). Add a slash command to toggle and persist
the setting (`SLASH_COMMANDS` + `HELP_GROUPS`, TUI
`handle_slash`/`CommandHost`), with config round-trip, loader visibility and
slash-toggle tests.

**What it takes:** config/UI and command changes with tests; not implemented.
