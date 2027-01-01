# One script to refresh all three screenshots

2027-01-02, owner request.

**Open:** the three doc captures each need their own manual procedure:
`docs/images/hub.png` comes from
`crates/hrdr-agent/web/hub/scripts/screenshot.mjs` (needs the hub's
`node_modules` and Playwright Chromium), while `docs/images/tui.png` and
`docs/images/sub-agents.png` are captured from the live TUI by hand in a
scripted demo session (the demo sessions README and `docs/screenshots.md`
describe). The owner wants a single script that updates all three so a look
change is refreshed with one command.

**What it would take:** a script (for example `scripts/screenshots.sh`) that
rebuilds the hub PWA if its sources moved, runs `screenshot.mjs` for
`docs/images/hub.png`, and captures the two TUI scenes (`tui.png` — the demo
session explaining a failing test; `sub-agents.png` — a to-do list and two
sub-agents working in parallel) from the current binary at a fixed terminal size
in a scripted/mock session, rendering the captured screen to PNG (the terminal
colours and layout must match the theme; check how the existing images were
produced — a headless-browser render of the captured screen with the theme's
palette, or xterm.js in the hub's Playwright Chromium, are the obvious routes).
Document the command in `docs/screenshots.md` and `AGENTS.md` (the "README
screenshots" rule already points at it once it lands). Run it at the batch
boundary when any landed slice changed a look.

**Evidence:** `docs/screenshots.md`,
`crates/hrdr-agent/web/hub/scripts/screenshot.mjs`, `docs/images/tui.png`,
`docs/images/sub-agents.png` (both 2026-12-26, stale),
`docs/backlog/readme-screenshots-stale.md`.
