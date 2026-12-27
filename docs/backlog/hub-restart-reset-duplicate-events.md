# Hub restart or Reset duplicates historical events

Raised 2026-12-20 (live defect).

**Open:** a hub restart starts a new `stream_epoch` and triggers `Reset` plus
full replay; the PWA clears its cursor and renders the replay, so events already
shown before the restart can appear again — a question that was already answered
and an error card come again too. There is no transcript-boundary or
deduplication policy for resets.

**What it takes:** decide and implement a reset-boundary/dedupe policy (for
example clear the rendered transcript, or dedupe by `EntryKey { agent, seq }`
from canonical stamped records); planned with
[hub-tui-parity](../plan/hub-tui-parity.md) Slices 7–10 and
[agent-seam](../plan/agent-seam.md) slices 5.1 (protocol bump) and 5.2 (durable
store).

**Evidence:** `plan_stream_catch_up` (`crates/hrdr-agent/src/hub/server/sse.rs`)
sends `Reset` + full replay on an epoch change; PWA `applyStreamControl` reset
(`crates/hrdr-agent/web/hub/src/lib/stream-core.js`) sets `lastSeq=0` and adds a
notice without clearing/deduping the transcript.
