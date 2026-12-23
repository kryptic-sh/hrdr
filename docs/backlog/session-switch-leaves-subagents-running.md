# Switching sessions leaves background sub-agents running

Raised 2026-12-21.

**Open:** `App::apply_session` refuses `/resume` only while the main agent runs
or compacts, and `App::adopt_state_inner` aborts no background task. A sub-agent
from the session left keeps running: its spend goes into the adopted session's
shared counter (`AgentRegistry` `cost_total`, which `seed_session_spend` has
just set to the adopted total), and its report and pane outlive the switch. A
model switch superseded by a resume during its compaction also leaves that
summarization's charge on the adopted counter. Covers runs started in this
process; restored runs are already dropped (`prune_stale_restored_runs`). Read
from code, not observed.

**What it takes:** a decision, then the matching lifecycle change (session
switch, background task ownership, transcript/counting).

**Evidence:** `App::apply_session`, `App::adopt_state_inner`,
`AgentRegistry::seed_session_spend` (`crates/hrdr-agent/src/registry/spend.rs`),
`set_subagent_runs`.

**Options:**

- abort background sub-agents on a session switch;
- refuse the switch while any run is active;
- carry them with their own session (own counter and transcript).

**Recommendation (not an answer):** carry them with their own session — a run's
report and pane already outlive the switch, and the shared counter is what mixes
its spend into the adopted session.
