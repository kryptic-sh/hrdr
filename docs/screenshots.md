# Screenshots

hrdr's two UIs: the terminal UI and the hub PWA.

## Terminal UI

![hrdr's terminal UI explaining a failing test](images/tui.png)

A demo session with a scripted model: the terminal UI explaining a failing test,
with the command that reproduces it open in its tool card.

![A to-do list and two sub-agents working in parallel](images/sub-agents.png)

Two sub-agents run in parallel while the main session tracks its to-do list.

Run `hrdr` (see the [quickstart](../README.md#quickstart)) to open the terminal
UI live. Both captures come from the current binary: the ignored `screenshots`
tests in `crates/hrdr-tui` drive the real app against a scripted mock model at a
fixed 120-column terminal and write the screen's rows with the theme's own
colours, and `scripts/render-tui-screenshot.mjs` paints them into PNGs.

## Hub PWA

![the hrdr hub web app: session list, live transcript and composer](images/hub.png)

Browser remote control with `hrdr hub`: the session list on the left, the active
session's live transcript in the middle — the user prompt, the shared core's two
activity summary lines, one ("Thought for 0s") over its opened Reasoning card
and one ("Ran 1 command") over its opened shell tool card with its command and
output, the assistant Markdown between them — and the composer below, with the
session's usage strip under it.

Run `hrdr hub` to serve the PWA yourself: see [hub.md](hub.md) for the hub and
[remote-control.md](remote-control.md) for deploying it. The hub capture is
regenerated from the built PWA in `crates/hrdr-agent/web/hub` by
[screenshot.mjs](../crates/hrdr-agent/web/hub/scripts/screenshot.mjs), which
needs `npm ci` and `npx playwright install chromium` there.

## Refreshing all three

Run `scripts/screenshots.sh` from anywhere in the checkout: it checks first for
cargo, node, npm, the hub's `node_modules` and Playwright's Chromium, and stops
with a message naming the one that is missing. It then rebuilds the hub PWA's
checked-in `dist/` when `npm run check:build` says it is stale (commit the
rebuilt dist with the images), runs the hub capture, and re-captures and renders
both terminal scenes.

The terminal captures are not byte-stable: the scenes carry elapsed times
(`13s`, `0.0s`) and spinner frames that follow the wall clock, so a recapture
with no look change can still differ from the committed image in those
characters. The hub capture is the repeatable one — its stream and layout are
fixed, so it re-renders identically.
