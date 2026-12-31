# Hub transcript scrolling jitters on fast mobile swipes

Raised 2027-01-01 by the owner.

**Open:** scrolling up through a long transcript on the hub PWA sometimes
jitters/shifts on mobile, especially with a fast swipe to scroll a long way. The
owner first noticed janky scrolling when new transcript events arrive, but is
not sure of the exact trigger; the reliable report is intermittent jitter while
scrolling up with fast mobile swipes.

**Likely areas to investigate (confirm the mechanism before changing):** scroll
correction and measured-height batch flushing while scrolled up
(`crates/hrdr-agent/web/hub/src/lib/scroll-correction.js`,
`flushMeasuredBatch`/`handleItemMeasured` in `App.svelte`), touch/pointer
gesture tracking and when deferred corrections are applied
(`handleTranscriptTouch*`, `handleTranscriptPointer*`, `applyGestureCorrection`,
the pointer safety timer), inertial/momentum scrolling after `touchend` being
treated as programmatic, and the virtual window's estimated heights and overscan
(`window.js` `WINDOW_ESTIMATE_HEIGHT`/`WINDOW_OVERSCAN`, `computeWindow`) as
rows mount/unmount during a long fast swipe. Also check retention trimming
(`trimTranscript`, `anchoredScrollTop`) and correction interactions with new SSE
events arriving mid-scroll.

**What it takes:** reproduce with mobile-sized viewport and touch/wheel
emulation or targeted unit tests around the correction scheduler; fix the
scroll-position feedback so a fast swipe/momentum scroll is never yanked by
measured-row or event-driven corrections; add regression tests for fast upward
swipes, new events arriving while scrolled up, anchor preservation and
no-oscillation.

**Evidence:** `crates/hrdr-agent/web/hub/src/App.svelte`,
`crates/hrdr-agent/web/hub/src/lib/scroll-correction.js`,
`crates/hrdr-agent/web/hub/src/lib/window.js`,
`crates/hrdr-agent/web/hub/tests/`.
