# The hub client's outbox evicts tool events behind streamed deltas

Raised 2026-12-21.

**Open:** `HubClient` keeps the last `HUB_REPLAY_CAPACITY` uploads to resend
after a reconnect, counted per event; the TUI sends a delta per token, so a hub
link that drops during a long reply loses the events before its tail, tool calls
among them (the hub reports "N event(s) did not reach the hub"). The hub's
replay ring folds delta runs (`HubSessionRecord::push_event` in
`hub/server/store.rs`); the outbox cannot fold the same way without the hub
accepting one upload for a range of producer `seq`s.

**What it takes:** carry canonical stamped records through the hub outbox and
range-upload protocol in the [plan 28](../plan/28-agent-seam.md) slice 5.1
protocol bump (with the durable store in slice 5.2), or fold delta runs in the
outbox; decide with the durable store's protocol work.
