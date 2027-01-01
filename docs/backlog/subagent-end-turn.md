# A running sub-agent cannot be ended and resumed

_2027-01-02_, seen when a coder hung in a shell waiter: `agent_cancel` stops the
run but also drops the agent — `session_message` then refuses it ("background
task #825 was cancelled and is no longer retained") — so its context is gone and
only a fresh task can pick the work up.

**Open:** hrdr has no way to stop what a running sub-agent is doing right now
(its stuck shell call) and then let the same agent carry on with the context it
already built, instead of starting a new one from scratch.

**What it would take — owner's idea (2027-01-02): an end-turn action.** A
settled sub-agent is already kept addressable for its retention window and
`session_message` continues it in the context it built, so ending the current
turn — stopping the in-flight tool/shell and settling the run as though the
model had finished its turn — puts the agent in that state, ready to be
messaged: no separate resume mechanism is needed. What an ended turn reports (a
short account of what it did and what is left, or settling silently and waiting
for the next message) is the design choice. Alternatives recorded: a true pause
that keeps the live agent addressable, or keeping a cancelled agent steerable
for its retention window and resuming from the on-disk transcript.

**Evidence:** `agent_cancel` on `task#825` (2027-01-02, hrdr session), then
`session_message` → "background task #825 was cancelled and is no longer
retained — a cancelled run cannot be messaged. … spawn a fresh task". The work
itself was recovered from the worktree by a fresh task.
