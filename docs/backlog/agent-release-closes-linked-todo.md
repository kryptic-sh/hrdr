# A linked todo is not closed when the agent it waits on is released

2027-01-01

A todo can name a background task or sub-agent in `waits_on` (`todo_create` /
`todo_update`, `crates/hrdr-tools/src/tools/todo.rs`), and a resume drops the
link when the waited-on task is dead (`crates/hrdr-agent/src/session/state.rs`,
"the TODO items whose `waits_on` pointed at one of the dead tasks"). Nothing
closes the todo when that agent finishes, and `agent_release` takes no reason,
so the caller re-states the outcome by hand — or forgets.

Owner request (2027-01-01):

- When an agent waits on a todo (a todo links to the running agent) and the work
  is finished — reviewed to 0 blockers and 0 nits — the model closes the todo.
- `agent_release` carries a **reason** (done, cancelled, …), and releasing an
  agent applies the same treatment to the todo linked to it: released as done →
  the todo is completed, cancelled → the todo is cancelled, and so on.

## What it would take

- `agent_release` (and `agent_cancel`) gain a required reason, validated to a
  small set; the entry's outcome records it alongside `released`.
- On release/cancel, every open todo whose `waits_on` names that task id is
  updated to the matching status (completed needs its `evidence`; cancelled
  takes the reason), and the link is cleared as it already is for a dead task.
- A prompt line telling the model to close a todo when its linked agent's work
  is finished and reviewed, instead of leaving it to the tool.
- Tests: release-as-done completes the linked todo with evidence; release-as-
  cancelled cancels it; an unrelated todo and a todo waiting on another task are
  untouched; a resumed session with a dead-link todo behaves as now.
