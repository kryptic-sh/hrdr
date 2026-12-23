# Hub session-list push stream and an offline-transition signal for open streams

Raised 2026-12-20.

**Open:** two hub signalling gaps:

- The PWA polls `/api/sessions` every 4 seconds (`POLL_MS = 4000`); there is no
  hub push stream for the session list, so additions, metadata changes and
  online/offline transitions can lag by up to the poll interval (live run state
  is pushed only over per-session SSE streams). Add a hub push stream for
  session-list changes/transitions and consume it in the PWA, with polling as
  fallback; plan 21 Slices 8/11.
- An already-open SSE stream stays open with no offline-transition signal
  because the hub marks the record offline without broadcasting a transition to
  subscribers (`mark_connection_offline` flips `record.connected` and logs only;
  `StatusUpdate` is emitted by TUI `sync_hub_registration` on some local
  transitions, not as a hub-side offline notice). Broadcast an online/offline
  transition to subscribers so non-PWA SSE clients observe it; document offline
  API behaviour in `docs/hub.md#api-and-stream-behaviour-offline`; plan 21
  Slice 8.

**What it takes:** the session-list/state push stream, an explicit
online/offline SSE transition, PWA handling and tests; docs update.

**Evidence:** `crates/hrdr-agent/src/hub/server/`,
`crates/hrdr-agent/web/hub/src`, `docs/hub.md`.
