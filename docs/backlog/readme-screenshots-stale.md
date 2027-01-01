# The README screenshots predate the recent TUI changes

2027-01-01

`README.md` embeds one capture, dated 2026-12-26: `docs/images/tui.png` ("hrdr's
terminal UI explaining a failing test"). The second,
`docs/images/sub-agents.png` ("A to-do list and two sub-agents working in
parallel"), lives in `docs/screenshots.md` and is the same age. Since then the
TUI has landed the snug status line by default (`statusline_padded`), the
sandbox-mode status badge, the agent list's type labels and hover row, the
sticky user-message excerpt, agent-list grouping, the session name on the input
box's top padding row (right-aligned), the descriptive working row
(`waiting for <model>…`, `running "run the session tests"`), the activity
section member list (`▸ thinking — …`, `▸ shell: …`), the settled-only activity
summary line and the compact background panel rows.

**Open:** recapture both screenshots so they show the current TUI (snug status
line, sandbox badge, agent list with type labels and grouping, the session name
on the input pad row, the descriptive working row, a listed activity section),
and keep their alt text and captions true. The new rule in `AGENTS.md` ("README
screenshots") makes this part of every look-changing change; this item is the
catch-up for what already landed.

**What it would take:** a real terminal capture of the current binary in the two
states `README.md` and `docs/screenshots.md` describe, written over the same two
paths, `docs/images/tui.png` and `docs/images/sub-agents.png` (so no README or
doc edit is needed unless the alt text changes).

**Evidence:** `docs/images/tui.png` (102,680 bytes) and
`docs/images/sub-agents.png` (118,985 bytes), both mtime 2026-12-26; the image
links at `README.md:15` and `docs/screenshots.md:11`.
