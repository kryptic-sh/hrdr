# Hub transcript: durable history, backfill on connect, bounded initial load and lazy loading

Raised 2026-12-20 (live defect).

**Open:** two related gaps in hub history:

- The hub stores each node session's record and transcript under its state
  directory ([hub.md](../hub.md#durable-store)) but serves none of it: there is
  no history route, and a session connecting sends only subsequent live events.
  So a newly connected or reopened UI, a cold PWA opened offline, or a session
  selected while offline with no preserved transcript shows no historical events
  until the hub reconnects and SSE replay arrives. Needs a bounded history route
  over the store, `SessionHandle::history` with idempotent/deduped on-demand
  fetch, and offline reads ([hub-tui-parity](../plan/hub-tui-parity.md) Slices
  8–10, [agent-seam](../plan/agent-seam.md) slice 5.2). `docs/hub.md` records
  the replay behaviour.
- The PWA's initial transcript load/render is not bounded by the current
  viewport: load newest messages first and render only the newest events needed
  to fill **two lengths of the current screen/window** (measure the rendered
  transcript against the viewport, e.g. `2 * innerHeight` or its scroll
  container; always include the newest entry even if it alone exceeds the
  budget; recalculate on resize/rotation). Then lazy-load older transcript
  events when the user scrolls up, preserving the scroll anchor, instead of
  fetching or rendering the whole history up front; merge lazy pages with live
  SSE/dedupe by stable entry identity. Define the exact initial batch and
  fetch-page metric in [hub-tui-parity](../plan/hub-tui-parity.md) Slice 10. The
  earlier “last N turns” idea is replaced by this viewport-based budget.

**What it takes:** durable history API
([hub-tui-parity](../plan/hub-tui-parity.md) Slices 7-10) plus the PWA lazy-load
and anchor-preserving scroll work, bounded by the chosen byte budget.

**Evidence:** `crates/hrdr-agent/src/hub/server/mod.rs`, `store.rs`,
`crates/hrdr-agent/web/hub/src`, `docs/hub.md`.
