# A screenshots doc showcasing the TUI and the hub

2027-01-01

Owner request (2027-01-01): the README should keep the TUI as its screenshot and
link to a screenshots doc, and that doc should showcase both of hrdr's UIs — the
TUI and the hub PWA.

## What it would take

- New `docs/screenshots.md` (indexed in `docs/README.md`): the TUI captures
  `docs/images/tui.png` and `docs/images/sub-agents.png` with their captions,
  the hub PWA capture `docs/images/hub.png`, and a line on running the hub
  yourself (`hrdr hub …`, `docs/hub.md`).
- Capture the hub shot headlessly from the built PWA so it can be redone: the
  e2e harness already serves `dist/`
  (`crates/hrdr-agent/web/hub/scripts/serve-dist.mjs`, `playwright.config.js`)
  and mocks the hub API (`tests/e2e/hub-pwa.spec.js`); a small script beside
  those scripts (committed, so the rule's "update on UX changes" can regenerate
  it) drives Chromium and writes `docs/images/hub.png`.
- `README.md`: keep the one TUI screenshot near the top, add a link to
  `docs/screenshots.md` beside it, and move the second in-body capture
  (`sub-agents.png`, now at `README.md:75`) into the doc.
- The TUI recapture is still open in
  [readme-screenshots-stale.md](readme-screenshots-stale.md); this item only
  adds the doc, the hub shot and the link.

## Evidence

`README.md:15` and `README.md:75` hold the two image links; `docs/images/` holds
`tui.png` and `sub-agents.png`; the hub PWA's e2e setup is
`crates/hrdr-agent/web/hub/playwright.config.js`, `tests/e2e/hub-pwa.spec.js`
and `scripts/serve-dist.mjs`.
