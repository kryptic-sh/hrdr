# Hub transcript: durable history, backfill on connect, bounded initial load and lazy loading

Raised 2026-12-20 (live defect).

**Open:** two related gaps in hub history:

- A session connecting to `hrdr hub` sends only subsequent live events; the hub
  keeps a memory-only replay ring and drops records on restart, and has no
  history route or `--state-dir`. So a newly connected or reopened UI, a cold
  PWA opened offline, or a session selected while offline with no preserved
  transcript shows no historical events until the hub reconnects and SSE replay
  arrives. Needs hub-side durable storage in the TUI's session format through
  [transcript-core](../plan/transcript-core.md) Slice 5's shared storage seam
  (`<state-dir>/nodes/<node-fingerprint>/sessions/…`), a history endpoint,
  `SessionHandle::history`, idempotent/deduped on-demand fetch and offline
  reads; [hub-tui-parity](../plan/hub-tui-parity.md) Slices 7–10 and
  [agent-seam](../plan/agent-seam.md) slices 5.1 and 5.2 and
  [hub-tui-parity](../plan/hub-tui-parity.md) Slice 10. `docs/hub.md` records
  the replay behaviour.
- The PWA's initial transcript load/render is not bounded by size: load and
  render only the newest transcript entries within a transcript size budget
  (define the exact payload/render byte budget in
  [hub-tui-parity](../plan/hub-tui-parity.md) Slice 10; always include the
  newest entry even if it exceeds the budget), and lazy-load older entries from
  durable history when the user scrolls above the loaded transcript while
  preserving the scroll anchor. The earlier “last N turns” idea is replaced by a
  size budget.

**What it takes:** durable history API
([hub-tui-parity](../plan/hub-tui-parity.md) Slices 7-10) plus the PWA lazy-load
and anchor-preserving scroll work, bounded by the chosen byte budget.

**Evidence:** `crates/hrdr-agent/src/hub/server/mod.rs`, `store.rs`,
`crates/hrdr-agent/web/hub/src`, `docs/hub.md`.
