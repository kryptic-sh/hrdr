# Screenshots

hrdr's two UIs: the terminal UI and the hub PWA.

## Terminal UI

![hrdr's terminal UI explaining a failing test](images/tui.png)

A demo session with a scripted model: the terminal UI explaining a failing test.

![A to-do list and two sub-agents working in parallel](images/sub-agents.png)

Two sub-agents run in parallel while the main session tracks its to-do list.

Run `hrdr` (see the [quickstart](../README.md#quickstart)) to open the terminal
UI live. The two captures above are taken from the current binary in a scripted
demo session; one script that refreshes them together with the hub capture is
queued in [screenshots-update-script](backlog/screenshots-update-script.md).

## Hub PWA

![the hrdr hub web app: session list, live transcript and composer](images/hub.png)

Browser remote control with `hrdr hub`: the session list on the left, the active
session's live transcript in the middle — the user prompt, the shared core's two
activity summary lines, one ("Thought for 0s") over its opened Reasoning card
and one ("Ran 1 command") over its opened shell tool card with its command and
output, the assistant Markdown between them — and the composer below, with the
session's usage strip under it.

Run `hrdr hub` to serve the PWA yourself: see [hub.md](hub.md) for the hub and
[remote-control.md](remote-control.md) for deploying it. Regenerate the hub
capture from the built PWA in `crates/hrdr-agent/web/hub` with `npm ci`,
`npx playwright install chromium`, then `node scripts/screenshot.mjs`
([screenshot.mjs](../crates/hrdr-agent/web/hub/scripts/screenshot.mjs)).
