# Hub draws an activity-section summary expanded by default

2027-01-02, from the owner using the hub: the unified thinking-and-tool section
on the hub page is expanded by default, while the TUI keeps the same section
collapsed behind its one-line summary until clicked.

`crates/hrdr-agent/web/hub/src/lib/ActivitySection.svelte` renders the section
from the shared core's summary and member list; `TranscriptItem.svelte` /
`transcript-items.js` decide whether the members are listed. Check what the core
reports (a collapsed summary vs a listed section) and why the PWA lands in the
listed state on load and on live folds.

## What it takes

Make the section start collapsed like the TUI and expand on click; keep a
section the user has expanded open across updates; tests for the initial state
and the toggle; `docs/hub.md` wording; `dist/` rebuilt.
