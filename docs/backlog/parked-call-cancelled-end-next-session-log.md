# A parked call's cancelled end can land in the next session's log

Raised 2026-12-21 (low impact).

**Open:** `/clear` cancels parked calls (`Agent::clear` →
`abort_background_tasks`), and each collector records its cancelled `ToolEnd`
(`AgentRegistry::record_parked_tool_end`) asynchronously, after
`detach_transcript` re-pointed the log — so it lands in the new session's event
log. No writer is attached yet and no block there matches it, so it settles
nothing. A waited-out call would do the same, but `interrupt_and_flush` awaits
`park_waitouts` before anything else runs, so it is practically unreachable.
Re-check against the host's stamped `AgentEntry` and sole save writer
([transcript-core](../plan/transcript-core.md) stamped `StampSource`,
[agent-seam](../plan/agent-seam.md) slices 1–2) before carrying forward.

**What it takes:** if it ever matters, bump an epoch in `detach_transcript` and
capture it in `ParkSpec`, dropping ends from an older epoch; described in
`docs/sessions.md#what-a-session-persists`.
