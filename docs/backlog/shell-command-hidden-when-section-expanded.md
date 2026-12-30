# Shell command hidden when an activity section expands

_2026-12-31_

Expanding an activity section shows a described `shell` call's header but not
the raw command that ran. Before unified activity sections, clicking the
described call toggled its command; after the unification `tool_call_block`
passes `detail_open: app.verbose`, so only `/verbose` reveals the command even
though the section itself is open.

## What is open

- Show the raw command for a described shell call when its activity section is
  expanded (collapsed summary stays compact; `/verbose` still shows everything).
- Cover it with a section-expansion test: collapsed has no command rows,
  expanded shows the command and its continuation lines.

## What it would take

Pass the section's expanded state through to `tool_lines` (or set `detail_open`
in the expanded-only `tool_call_block` path) and add the regression test in
`crates/hrdr-tui/src/ui/assembly/tests.rs` or the tool-group e2e suite.
