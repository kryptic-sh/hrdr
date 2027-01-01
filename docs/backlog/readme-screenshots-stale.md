# The README screenshots predate the recent TUI changes

2027-01-01

`README.md` embeds two captures, both dated 2026-12-26: `docs/images/tui.png`
("hrdr's terminal UI explaining a failing test") and
`docs/images/sub-agents.png` ("A to-do list and two sub-agents working in
parallel"). Since then the TUI has landed the snug status line by default
(`statusline_padded`), the sandbox-mode status badge, the agent list's type
labels and hover row, and this batch adds the sticky user-message excerpt and
agent-list grouping (plus whatever else lands from the scrollable-panel
discussion).

**Open:** recapture both screenshots so they show the current TUI (snug status
line, sandbox badge, agent list with type labels and grouping), and keep their
alt text and captions true. The new rule in `AGENTS.md` ("README screenshots")
makes this part of every look-changing change; this item is the catch-up for
what already landed.

**What it would take:** a real terminal capture of the current binary in the two
states the README describes, written over `docs/images/tui.png` and
`docs/images/sub-agents.png` (same paths, so no README edit is needed unless the
alt text changes).

**Evidence:** `docs/images/tui.png` (118,985 bytes) and
`docs/images/sub-agents.png` (102,680 bytes), both mtime 2026-12-26; the image
links at `README.md:15` and `README.md:75`.
