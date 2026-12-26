# Ctrl+Enter cannot interrupt a focused sub-agent

Raised 2026-12-12.

**Open:** the chord flushes the main pane's queue, but on a sub-agent pane it
only submits (the message is drained by that run's own loop). A sub-agent's
"turn" is its delegated background run: aborting it discards the report of the
stretch that was running (an earlier stretch's owed report, if still owed,
survives the abort and is delivered), and there is no relaunch path for a
running one.

**What it takes:** park/flush supervision moves into `SessionHost` with
per-agent turns ([agent-seam](../plan/agent-seam.md) slice 4.3) and a `Cancel`
relaunch/flush option; the supervisor design and tests are still open.
