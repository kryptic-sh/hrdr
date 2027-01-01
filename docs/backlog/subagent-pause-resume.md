# A running sub-agent cannot be paused and resumed

_2027-01-02_, seen when a coder hung in a shell waiter: `agent_cancel` stops the
run but also drops the agent — `session_message` then refuses it ("background
task #825 was cancelled and is no longer retained") — so its context is gone and
only a fresh task can pick the work up.

**Open:** hrdr has no pause for a running sub-agent. The owner asked to "pause
it, then resume it": the intent is to stop what the agent is doing right now
(its stuck shell call) and then let the same agent carry on with the context it
already built, instead of spawning a new one that starts from scratch.

**What it would take:** one of two seams:

- a pause that stops the running turn/shell and keeps the agent and its
  transcript addressable, then a message that resumes it — new tool(s) beside
  `agent_cancel`, or
- keep a cancelled agent steerable for its retention window instead of dropping
  it (today a cancel is indistinguishable from a hard stop), and make resume
  continue from the on-disk transcript when the live agent is gone.

**Evidence:** `agent_cancel` on `task#825` (2027-01-02, hrdr session), then
`session_message` → "background task #825 was cancelled and is no longer
retained — a cancelled run cannot be messaged. … spawn a fresh task". The work
itself was recovered from the worktree by a fresh task.
