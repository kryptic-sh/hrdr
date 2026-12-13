# 11 — Releasing sub-agents

Status: **planned** (requested 2026-12-13). Nothing implemented.

## What is wanted

Since a finished sub-agent is retained for its window
(`retention_subagent_purge_after`, seven days by default), a session accumulates
live sub-agents — each holding its context and its `Agent` — long after its
report was delivered. Two changes:

1. **A tool the main agent can use to release finished sub-agents.** Releasing
   ends retention for that run now: its entry, its row and its live agent go,
   instead of waiting out the window.
2. **The report itself asks for the decision.** When a sub-agent's report is
   delivered, it says to keep the agent only if follow-up work is still needed
   and to release it otherwise.

## Where it sits today

- `Retention { finished_at, cancelled, linger, armed_window }` and
  `retention_subagent_purge_after` decide how long a settled run answers
  `task_steer` (`AgentRegistry::send_prompt` accepts an idle agent only while
  its `linger` is set; `await_steer` is the wait behind it).
- The report is assembled in `Agent::drain_background` and ends with
  `BACKGROUND_ARRIVAL_REMINDER`; `report_is_owed` and the `BackgroundTask` row
  decide whether it has been delivered, and the row also drives `/background`
  and the sub-agent panel.
- `task_cancel` (`TaskCancelTool`) is the closest existing tool: it stops a run
  and leaves a cancelled row that is never retained.

So everything a release needs already exists as typed state; what is missing is
a path that drops a finished run on demand, and a sentence in the report that
makes the model consider it.

## The tool

`task_release { id, all?: bool }` — released, not cancelled:

- **Only a settled run can be released.** A running one is refused with a line
  naming `task_cancel`; releasing it would drop work in flight.
- **A run whose report is still owed is refused**, with "its report has not been
  delivered yet" — otherwise the release would throw away the answer the parent
  is waiting for, which is the one thing retention exists to protect.
- **What it drops:** the `AgentEntry` (its `Agent`, mailbox and transcript
  handle), the `BackgroundTask` row, and the retention bookkeeping. The
  transcript file on disk stays: releasing is about live state, not history.
- **The pane:** a released run's pane falls back to its durable transcript (the
  restored-row path), or closes if the user is not viewing it. This is the one
  place the change is visible to a person, so it needs its own test.
- **Idempotent:** releasing an id that is already gone says so rather than
  failing, and `all` releases every releasable run, reporting the count.
- **Result text** names what went and what remains, so the model can tell a
  release from a refusal.

Naming follows the tool family (`task`, `task_steer`, `task_cancel`).

## The report note

Appended where `BACKGROUND_ARRIVAL_REMINDER` is appended, in the same voice, and
delivered only with a **sub-agent's** report (`BackgroundKind::Task`), not with
a command's or a cron's:

> `[Keep this sub-agent only while you still need it: it answers `task_steer`until its retention window ends. Release it with`task_release` when the follow-up work is done — a retained agent keeps its context alive.]`

The note is part of the report body, so it reaches the model exactly when the
report does, including a mid-turn drain.

## Open questions

1. **A shorter default window vs. the tool.** The tool plus the note only help
   when the model acts on them. The alternative is a much shorter
   `retention_subagent_purge_after` (hours, not days) so an unused agent expires
   on its own. Both is likely right: the tool for the common case, a shorter
   window as the backstop — but the window's cost is losing the context a
   follow-up would have reused, so the number needs the owner's call.
2. **Release on delivery, opt-in.** A config flag that releases a sub-agent
   automatically once its report is delivered would make retention the exception
   rather than the rule. Worth having only if the model proves unreliable about
   calling the tool.
3. **The grant for a released run.** With plan 10's cross-harness nodes and plan
   01's peer access, a released sub-agent's address must stop resolving for
   peers too — check that releasing drops it from whatever `sessions` shows.
4. **Cost accounting.** Does releasing a run remove its usage from the session
   total? It must not: the spend happened. Only the live context goes.

## Slices

1. `AgentRegistry::release(key)` with the two refusals, the drop, and unit tests
   for a settled run, a running one and an owed report.
2. `task_release` tool (single id, then `all`), its schema entry beside
   `task_steer`/`task_cancel`, and its result text.
3. The report note, with a test that a command's report does not carry it.
4. The pane fallback and the `/background` row, with a UI test.
5. Changelog under `[Unreleased]`; backlog entry deleted as it lands.

## Tests

- Releasing a settled run drops its entry and row, and `task_steer` on that id
  afterwards reports it as gone.
- A running run and one with an owed report are refused, and nothing is dropped.
- `all` releases only what is releasable and counts correctly.
- A command's or cron's report carries no retention note; a sub-agent's does.
