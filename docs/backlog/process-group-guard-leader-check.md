# `ProcessGroup` kills by number without checking the leader

Raised 2026-12-27.

**Open:** `ProcessGroup::kill` and its `Drop` (`crates/hrdr-tools/src/proc.rs`)
send SIGKILL to the group's number. A guard that outlives its reaped leader
could in theory name a group that the system has given out again. The list for
the shutdown (`LiveGroups`) already checks the leader's identity first. Very
unlikely, and never seen.

**What it takes:** the same check in both places, and a decision for a leader
that is gone while its children still run: today they are killed, and that must
stay so.
