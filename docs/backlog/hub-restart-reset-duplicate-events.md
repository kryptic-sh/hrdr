# Hub restart or Reset duplicates historical events

Raised 2026-12-20 (live defect).

**Open:** a hub restart starts a new `stream_epoch` and triggers `Reset` plus
full replay; the PWA clears its cursor and renders the replay, so events already
shown before the restart can appear again. There is no transcript-boundary or
deduplication policy for resets.

**What it takes:** decide and implement a reset-boundary/dedupe policy (for
example clear the rendered transcript, or dedupe by stable entry id); planned
with plan 21 Slices 7-10.

**Evidence:** `plan_stream_catch_up` (`crates/hrdr-agent/src/hub/server/sse.rs`)
sends `Reset` + full replay on an epoch change; PWA `applyStreamControl` reset
(`crates/hrdr-agent/web/hub/src/lib/stream-core.js`) sets `lastSeq=0` and adds a
notice without clearing/deduping the transcript.
