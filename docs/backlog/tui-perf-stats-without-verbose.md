# Show generation performance stats without verbose mode

Raised 2026-12-18.

**Open:** the full live statistics rows (`loader_line` in
`crates/hrdr-tui/src/ui/panels.rs` — tok/s, output tokens, ttft, elapsed, ctx
in/out ratio, started) still appear only when `app.verbose` is on, and verbose
also expands every tool result. The one-row working line added 2026-12-27 shows
every turn's phase and wall time without verbose, but not these figures. What it
takes: a separate positive hrdr UI config flag (naming per AGENTS.md), wired
into `App`, showing the loader/stats when that flag is on even with verbose off
(keep compaction's indicator as-is), plus a slash command to toggle and persist
it (`SLASH_COMMANDS` + `HELP_GROUPS`, TUI `handle_slash`/`CommandHost`), with
config round-trip, loader visibility and slash-toggle tests.
