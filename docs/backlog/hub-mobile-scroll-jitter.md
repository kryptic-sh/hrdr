# Hub transcript scrolling jitters on fast mobile swipes

Raised 2027-01-01 by the owner.

**Open:** the page used to move the viewport against a swipe. The correction a
finger held back was applied at `touchend`, the momentum after it — reported
only as scroll events — did not count as the reader's scroll, and the held
deltas were summed across anchors that had moved, so the settled position
overshot (`docs/hub.md`, "Windowing and benchmark", has what the fix does). Two
things remain:

- **A check on a real phone.** The fix is proved in jsdom and in headless
  Chromium with the swipe driven as scroll events; neither runs a real inertial
  fling. One fast swipe up through a long transcript on a phone would confirm
  the jitter is gone.
- **Rows that measure during the swipe still shift the text.** With
  `overflow-anchor: none`, a row that mounts above the reader and measures
  taller than `WINDOW_ESTIMATE_HEIGHT` moves the visible text while it does, and
  the settled correction then returns it. That shift is the estimate's, not the
  page fighting the scroll; a better estimate or browser anchoring during a
  fling would remove it.

**Evidence:** `src/lib/scroll-correction.js` (`createHeldCorrection`),
`src/App.svelte` (`holdForTouchMomentum`, `applyHeldCorrection`),
`tests/app-render-window.test.js` and `tests/e2e/hub-pwa.spec.js`
(`crates/hrdr-agent/web/hub/`).
