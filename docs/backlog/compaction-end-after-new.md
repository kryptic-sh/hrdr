# The end of a compaction can show up in the next session

Raised 2026-12-27.

**Open:** a `/compact` of the main agent has finished, but its message is still
queued when the user enters `/new`, or stops and enters `/resume`. No turn has
started since, so `App::settle_compaction` takes the end for that of the main
agent's latest turn. The session that is open now shows "compacted … 10 → 3
messages" and the old session's context reading until its next answer. No turn
starts from it. Reproduced by handling the held end after the switch. The end of
the cache-expiry pass does the same, by reading: once past the check, its
context reading and its save do not even ask whether the pass was the agent's
latest turn. After a plain `Esc` the same end is right, since that history was
compacted.

**What it takes:** drop the end when its session has been left, for example with
a number that `/new` and `adopt_state_inner` raise and the end carries. A test
that holds the end back, switches, and then handles it.

**Evidence:** `settle_compaction` and the `Compacted` and `CacheExpiryCompacted`
handlers in `crates/hrdr-tui/src/app/turn_events.rs`.
