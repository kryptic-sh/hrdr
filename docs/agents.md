# Agents

Sub-agent behaviour that looks like a bug and is deliberate, such as a steer and
a cancel in one tool batch, and what a parent is told about a sub-agent it
cannot see.

## What bounds a run

There is no default limit on how many sub-agents run at once, read-only or
write-capable. A run is bounded by `max_steps`, by `max_cost` when set (shared
across the whole session's agents), by sub-agents being unable to delegate
further, and by the one-writer-per-working-tree guard: a second write-capable
sub-agent in the same tree is refused whatever the caps say. A user can still
cap concurrency with `max_readonly_subagents` and `max_write_subagents` (both
unset by default, meaning unlimited), in `config.toml`, through
`HRDR_MAX_READONLY_SUBAGENTS` / `HRDR_MAX_WRITE_SUBAGENTS`, or on the command
line.

Separately, the **provider's** admission gate bounds what reaches the model:
sub-agents spawned in one tick to a provider with a limit take rising stagger
slots (0–2 s apart) so their first requests are not simultaneous, and every
request to a provider queues through its shared cool-down and pacing — see
[providers.md](providers.md#rate-limit-admission). A local provider with no
limit gets no stagger and no throttling.

## What the parent sees of a running sub-agent

The user watches each sub-agent in its own pane; the parent agent has no pane
and no `task_output`/`task_list` tool. It learns what a sub-agent is doing in
two places. The reply to a steer is formatted in
`crates/hrdr-agent/src/delegation/steer.rs`; the activity it reports and the id
list are built in `delegation/activity.rs`.

- **The reply to a steer.** `session_message` to `task#<id>` answers
  `Queued instruction for background task #N.`, followed by what `tool_activity`
  reports when there is anything: the tool call in flight, then each background
  command the sub-agent is running, each with how long it has run (written by
  `format_duration`) and its last output line. A run with neither gets the bare
  acknowledgement.
- **The id list an error appends.** `running_tasks_hint` lists the running and
  still-steerable ids whenever `session_message`, `agent_cancel`,
  `agent_release` or `agent_peer_access` is given an id that will not work; each
  row carries the same activity. A settled, still-steerable run shows its
  background commands too: it can settle with one still running, and that
  command is what the parent needs to see.

**The reply to a steer is an activity snapshot, not an answer.** The instruction
is queued to the running sub-agent as a normal user-like prompt
(`AgentRegistry::send_prompt` / `Router::deliver_prompt_to`); the tool reply the
parent gets says only what the task is doing now. The sub-agent answers at its
next model turn or in its final report unless the parent asks for a mid-run
answer — tell it to reply through the message seam (`session_message` with
`target`: `main`) and then continue its task. Nothing forces an immediate
answer, so even when asked, it responds when it reaches the message in its turn.

**The call in flight** comes from the open-calls index the agent's event log
already keeps (`Events::open_tools`): each `OpenTool` holds the call's name, the
instant its `ToolStart` was recorded and a tail of its streamed output bounded
by `OPEN_TOOL_OUTPUT_TAIL_MAX_BYTES`. A `ToolEnd`, a detach (a parked call) or a
new turn removes it, so a finished call is never reported as running. When a
round runs several calls at once, the newest is named and the others are
counted. It is read only while the run is in flight.

**Background work** comes from the sub-agent's own background rows
(`AgentEntry::background_tasks`), read by `background_activity`: every
`BackgroundKind::Command` (a `shell` call with `background: true`) and
`BackgroundKind::Tool` (a call an interrupt parked) that is neither done nor
cancelled, shown with its id, its label, its age from
`BackgroundTask::started_at` and the last line of its log. A parked call has no
log — its output is not kept once it leaves the turn — so it shows no last line.
The rows are snapshotted outside `AgentRegistry::with`, because the lock order
is `background_tasks` before the registry. This is what covers a command that
waits on a lock: the prompt sends such a command to the background, where it is
no longer a call in flight.

**The last line** is the last non-blank line of the output's tail, cleaned by
`hrdr_tools::ansi::clean` (escapes, carriage-return redraws), with other control
characters turned into spaces, cut to `LAST_OUTPUT_LINE_MAX_CHARS`, and shown
escaped in double quotes (Rust's `{:?}`), so a quote or backslash it contains
reads as `\"` or `\\`. A background row's label is quoted the same way. All of
it is output the sub-agent's own transcript and background rows already hold in
full, so the parent is shown nothing they do not.

A running sub-agent with no call in flight and nothing in the background (the
model is generating) gets no activity text.

Considered and not chosen: a read-only `agent_status` tool. The two existing
answers already reach the parent exactly when it asks about a sub-agent, and a
tool would put another schema entry in front of the model every turn for a
question it rarely needs to ask.

## A sub-agent's background commands

A sub-agent that ends on its own leaves the background commands it started
running; `/clear`, `/new` and a clean exit still reach them. Taking the
sub-agent away stops them at once: `agent_cancel`, `agent_release`, and a resume
that drops a restored sub-agent.

## Releasing a sub-agent

`agent_release` ends a finished sub-agent's live state on demand: it drops the
live `Agent`, mailbox, background row and retention bookkeeping, leaving its
transcript in `(transcript_dir, transcript_stem)` on disk untouched, and marks
the persisted `PersistedSubagentRun` `released: true` (written only when true,
read as `false` when absent). A resume skips released runs, so they never come
back into the restored sub-agent list or panel, while unreleased finished runs
restore as before. The record and transcript stay in the session's history.

## What a run saves

A run writes its state beside its transcript each time it settles. A resume
rebuilds the sub-agent from it with its history and settings, under the parent's
sandbox, tools and credentials, and with a system prompt built for them; see
[sessions.md](sessions.md#on-disk-layout).

## Unloading a finished run

A run's agent is dropped from memory as soon as it is idle and saved, whether it
finished, failed, panicked or was cancelled. Its entry stays: key, transcript,
usage and counters. Lists, cost, status tools and panes read those, and load
nothing.

What needs the agent itself loads it from the state file: a prompt or steer,
`/model`, `/effort`, `/compact` and the other commands typed on its pane
(`AgentRegistry::load`). Callers at once get one agent. A load that fails keeps
the entry and the file, says why, and is tried again at the next need.

It stays loaded, with the reason logged, while:

- its own background commands run or their results are undelivered;
- its ACP server can neither resume nor load a session;
- its state cannot be saved, or lost an attachment's stored bytes;
- something else still holds its handle;
- it has no state file (no transcript directory), for good.

The reasons that can end are checked again, up to thirty seconds apart.

What a loaded-again agent does not have: which files it had read (the edit tools
ask for a read again), and its finished background commands' rows.

After drops, `malloc_trim` runs once on a thread of its own (glibc only).

A pane still holds its transcript and the registry entry its event log:
releasing those is not done.

## Steer-then-cancel in one tool batch

- **Steer-then-cancel in one tool batch can lose a prompt it reported
  delivered.** `AgentRegistry::send_prompt` answers `Delivered` as soon as it
  sees the linger marker, having pushed the prompt onto that run's steering
  queue; `TaskCancelTool` aborts the worker (dropping its future, queue entry
  and all) and clears `linger`, and nothing else drains that queue. So a
  `session_message` follow-up and an `agent_cancel #N` issued in the same tool
  batch can report the prompt delivered while nothing ever runs it. Deliberately
  cancel-wins and unfixed: a cancel means "stop", and the lost prompt belongs to
  a run the caller just killed. Recorded so the ordering is not rediscovered as
  a bug.
