# Truncate large diffs to transcript height with click-to-open full diff window

Raised 2026-12-30.

**Open:** large `edit`/`replace` diffs currently render in full inline, pushing
surrounding transcript context off-screen.

**Owner spec (2026-12-30):** cap inline diff rendering to the usable TUI
transcript viewport height by showing the top and bottom halves with a middle
truncation marker; clicking a truncated diff opens a popup/window showing the
full diff. Diffs that already fit within the usable transcript height render in
full with no click or hover action.

**What it takes:** viewport-height-bounded middle truncation for diff blocks, a
scrollable full-diff modal/window on click for truncated diffs only, and
hit/hover/render tests (coordinated with
[tui-hover-and-clickable-scrollbar](tui-hover-and-clickable-scrollbar.md)).

**Evidence:** `crates/hrdr-tui/src/ui/tool_render.rs` and
`crates/hrdr-tui/src/ui/assembly.rs`.
