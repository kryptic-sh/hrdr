# The hub client's outbox evicts tool events behind streamed deltas

Raised 2026-12-21.

**Open:** `HubClient` keeps the last `HUB_REPLAY_CAPACITY` uploads to resend
after a reconnect, counted per event; the TUI sends a delta per token, so a hub
link that drops during a long reply loses the events before its tail, tool calls
among them (the hub reports "N event(s) did not reach the hub"). The hub's
replay ring folds delta runs (`HubSessionRecord::push_event` in
`hub/server/store.rs`); the outbox cannot fold the same way without the hub
accepting one upload for a range of producer `seq`s.

**What it takes:** decide whether the range-upload protocol change goes with the
durable store's protocol work.
