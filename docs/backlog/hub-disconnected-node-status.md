# Hub: a status for disconnected nodes

Raised 2026-12-26 by the owner.

**Open:** the hub has no status for a node it lost contact with.
`mark_connection_offline` (`crates/hrdr-agent/src/hub/server/state.rs`) sets
every session of a closed connection to `HubRunState::Offline`, whatever the
reason, so a session cut off in the middle of a turn looks like one whose hrdr
was closed.

**What it takes:**

- a `disconnected` status for a node whose connection was lost, shown on its
  sessions in the API and the PWA, apart from a clean exit; check first whether
  a clean exit tells the hub at all, or needs a message of its own;
- the last known run state kept beside it, so the UI can say that a turn was
  running when contact was lost, not that it still is;
- the change pushed to open streams, together with
  [the offline signal](hub-session-list-and-offline-signal.md);
- no invented end for an open turn: see
  [the decision](../transcript-core.md#decisions).

A new `HubRunState` value changes the wire, so it lands in the
[agent-seam](../plan/agent-seam.md) slice 5.1 protocol bump (`Disconnected`),
with the UI in [hub-tui-parity](../plan/hub-tui-parity.md) Slice 14. A detached
host never invents a turn end.
