# The turn-end TODO nudge fires while background commands are still running

2027-01-01

Reported by the user (through the infr session, 2027-01-01) on hrdr `f1b3f4a+`.

The TODO backstop nudge in `crates/hrdr-agent/src/turn_loop.rs` ("Your turn was
about to end, but these TODO items are not finished … Either continue now and
complete them, or reconcile them item by item with `todo_update`") is gated only
by `!nudged_this_turn && !self.has_running_subagent()`. The goal backstop just
below it is gated by `!self.has_running_background_work()` as well — a long gate
in a background `shell` is a reason to end the turn and wait, so the nudge stays
quiet.

So with background `shell` commands running (a build/test gate, a CI watch) and
open TODO items that are blocked on them, every turn end nudges the model to
"reconcile" items it can only wait on. Items that `waits_on` the running task
are filtered out of the nudge's list by `hrdr_tools::todo_is_blocked`, but any
open item not linked to it still fires the nudge, and a link to a watch
(`BackgroundKind::WatchRun`) is not counted as waitable by
`task_can_be_waited_on` (it accepts only non-repeating `Command`/`Task`).

User's words: "TODO and other nudges should respect background commands."

Owner's rule (through infr, 2027-01-01): this is NOT "no nudges while background
work runs". **Only specific nudges may still fire with background commands
running — the time-based one that asks the agent to check what is going on**, so
a stuck command cannot leave the model idle forever. That is the idle-wait nudge
in `crates/hrdr-agent/src/idle_nudge.rs`, which already fires only while the
agent is idle, background work is still running, and an unfinished TODO or
active goal remains — **keep it alive regardless of background commands**. The
turn-end TODO/task-list nudge is not one of them and must stay quiet while
background commands run (or while open items wait on one).

## What it would take

- Gate the turn-end TODO nudge on `!self.has_running_background_work()` the way
  the goal nudge is. Do not gate the idle-wait nudge (`idle_nudge.rs`) on it,
  and check the other turn-end nudge paths for the same gap.
- Decide whether an item whose `waits_on` names a running watch counts as
  waiting (`task_can_be_waited_on` excludes repeating tasks today, while
  `turn_loop.rs`'s comment says a watch delivery wakes the agent to it); make
  the two agree.
- Tests: with a running background command and an open (or link-less) TODO item,
  the turn-end nudge does not fire; once nothing is running, it does; an item
  linked to a running command is waiting, not nudged; the idle-wait nudge still
  fires while background work runs.
