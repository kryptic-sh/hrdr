# The todo, sub-agent and background panels show every row and fill the screen

2027-01-02, owner request (high priority, this batch). Settles the earlier open
question in the owner's UX discussion: the todo, agent (sub-agent) and
background-command panels should scroll, instead of growing to every row or
click-to-reveal folds.

**Open:** the TUI's live panels list every entry: `todo_lines`
(`crates/hrdr-tui/src/ui/panels.rs:131`), `subagent_lines` (`:321`) and
`background_lines` (`:397`) return all rows, and `live_panel_chunks` draws them
all. A long todo list, many sub-agents or many background commands take a large
share of the screen and push the transcript out of view.

**What it would take:** give each panel a bounded height — a small maximum of
visible rows — and per-panel scroll state, so the screen share is fixed however
long the list is: an indicator of what is hidden (`… 7 more`, or `3/12` in the
panel header), wheel scrolling over the panel scrolls it (the TUI already reads
`MouseEventKind::ScrollUp`/`ScrollDown`, see
`crates/hrdr-tui/src/app/mouse.rs`), and row click hits keep mapping to the
visible rows. When the reader has not scrolled a panel, it should follow the
active/current row (the focused sub-agent, the in-progress todo, the newest
running command). Both the comfy and compact layouts, plus the panel
header/spacing rules in `panels.rs` (`panel`, `live_panel_chunks`). Tests for
the capped height, the scroll, the follow behaviour and the hidden-count
indicator. Update `docs/tui.md` and `docs/images/tui.png` if the look changes
(README screenshots rule).

**Evidence:** `crates/hrdr-tui/src/ui/panels.rs:131`, `:321`, `:397`, `:867`;
`crates/hrdr-tui/src/app/mouse.rs:190-229`.
