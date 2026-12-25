# Transcript core owner decisions

Raised 2026-12-21 (plan 24); owner answers still open. Design, measurements and
decided calls are in [transcript-core.md](../transcript-core.md).

**Open:** three calls for the shared transcript core and durable hub storage:

1. **How the hub finds and reads TUI-written sessions:** import a node's
   existing session files (a bulk upload on connect), backfill on demand, or
   only what streams after the connection; and whether a TUI can open a session
   the hub stored (download, or a shared root on one machine).
2. **Writers and crash recovery:** the hub as the only writer under its state
   directory using the same lock helpers, and who settles a session whose node
   vanished mid-turn (the hub writing the restart settle the TUI writes today,
   or leaving it open until the node returns).
3. **Wire version:** which hub protocol version carries the canonical transcript
   records; cross-node session identity stays with the separate
   [hub parity open decision](hub-parity-open-decisions.md) item 3.

**What it takes:** owner answers, then align the plan 24 slices with plan 21's
durable store and wire work.

**Options:** for (1), bulk import gives complete history but costs
upload/storage and needs conflict rules, on-demand backfill stays lazy but needs
node reachability, stream-only is simplest and loses pre-connect history; for
(2), hub-side settle makes records consistent without the node but needs crash
semantics, leaving sessions open is safer but leaves turns running forever.
