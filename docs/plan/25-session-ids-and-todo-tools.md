# 25 — One session id space and the todo tools

Status: **planned** — tier 1 in the [backlog priority order](../backlog.md),
after the context-window fix and the release. Decisions recorded 2026-12-20.

Two owner decisions in one phase, because the second depends on the first:

1. **Every id the model or the user refers to comes from one session-scoped
   counter**, so an id argument names exactly one thing — a todo, goal, cron,
   background command, detached tool call, cron delivery or agent — and never
   collides with another kind, including across a resume.
2. **The replace-only `todo` tool is replaced by `todo_list`, `todo_create` and
   `todo_update`**, so no call can wipe unfinished work. Pre-1.0: the old tool
   and its replace semantics go, with no compatibility path.

## Current-tree findings (verified 2026-12-20)

- **Six counters.** `BG_SEQ` (`BackgroundTask::next_id`,
  `crates/hrdr-tools/src/lib.rs`) numbers background shells, sub-agent `task#N`,
  detached tool calls and cron deliveries; process-global, restarts at 1 each
  launch. `LIVE_SEQ` (`crates/hrdr-agent/src/registry.rs`) keys every agent for
  panes and frontends, separate from `task#N`; process-global. `SUBAGENT_SEQ`
  (`crates/hrdr-agent/src/delegation.rs`) numbers the `NNN-slug` sub-agent
  transcript files; process-global. Todos (`assign_ids`,
  `crates/hrdr-tools/src/tools/todo.rs`), goals and crons (`next_id`, `goal.rs`
  / `cron.rs`) mint highest-in-list plus one, and are persisted.
- **Collision already seen.** In `session-36` an `agent_cancel {"id":35}` that
  cancelled a background shell in a new process stamped `finished_at` on a
  persisted sub-agent run #35 from the previous process
  (`AgentRegistry::finish_subagent_run` falls back to an adopted record). See
  the backlog entry "Sub-agent run records get a wrong or missing
  `finished_at`".
- **Id arguments are parsed per tool.** `agent_release`, `agent_cancel` and
  `agent_peer_access` read `args.get("id").and_then(|v| v.as_u64())`
  (`delegation.rs`) and refuse `"26"`; the todo tool's `parse_link` accepts
  `"3"` and `"#3"`.
- **The todo list is lost through the model, not the store.** `TodoTool` is
  replace-only with no read form, and neither `continuation_framing` nor
  `Agent::compact` (`compaction.rs`) carries the live `todos()` or
  `active_goals()` into the post-compaction context; in `session-36` a replacing
  call right after a compaction dropped every open item.
- **Stale links refuse whole calls.** `invalid_watch_links` rejects a todo call
  over one `waits_on` pointing at a finished task (4 of 9 rejected calls in
  `session-36`); 5 more used a list position as `waits_on_todo`.

Out of scope: identities nothing outside the code refers to — transcript
`EntryId` (deliberately not persisted), render-cache ids, temp and spool
sequences, nonces.

## Design

- **`SessionIds`** — one counter owned by the session (`hrdr-agent`), persisted
  in session state, seeded on resume above the highest persisted id of every
  kind (todos, goals, crons, persisted sub-agent runs, background records).
  Sub-agents mint from their session's counter, not their own. A process-global
  fallback exists only where no session does (tests, headless one-shots), and is
  documented as such.
- **One id parser** for every id argument: `N`, `"N"`, `"#N"`, `"task#N"`; its
  error echoes the value and type received and lists live ids.
- **Todo tools:**
  - `todo_list` — no arguments; returns the list (`#id`, status, content,
    `waits_on`). Read-only.
  - `todo_create` — `items: [{content, status?, waits_on?}]`, always a list;
    appends; returns the new ids and the full list; cannot touch existing items.
  - `todo_update` — `updates: [{id, status?, content?, evidence?, waits_on?}]`,
    always a list; changes only the items it names; applied whole or not at all;
    refuses an unknown id, `completed` without `evidence`, more than one
    `in_progress` in the resulting list, and a waiting loop between todos.
  - No delete and no replace: an item leaves by `cancelled` or `completed`.
  - `waits_on` takes any id; `waits_on_todo` goes. A link to a task that has
    already finished is dropped with a note, not a refusal.
- **Compaction carries the lists:** the continuation message lists the current
  todos and goals, so the model never rebuilds them from a summary.
- **Nudges:** the turn-end todo nudge is reworded around `todo_update`; the goal
  nudge is suppressed while a background task is running or while an active todo
  waits on one (backlog: "The turn-end goal nudge ignores running background
  shell tasks").
- `TodoUpdated` events and the TUI/hub todo views keep receiving the whole list.

## Slice order

1. **`SessionIds` for background tasks and agents.** Replace `BG_SEQ`,
   `LIVE_SEQ` and `SUBAGENT_SEQ` with the session counter (an agent's `task#N`,
   pane key and transcript number become one id); persist and seed on resume;
   fix the `finished_at` stamping (stamp on release, only `Task` kinds, never an
   adopted record). Tests: resume mints above every persisted id; a cancelled
   shell never stamps a sub-agent record.
2. **Todos, goals and crons on `SessionIds`**, plus the shared id parser on
   every id argument. Tests: no two kinds share an id; `"26"` and `"#26"` work
   everywhere.
3. **`todo_list` / `todo_create` / `todo_update`** replacing `todo`; prompt
   templates and tool descriptions updated; nudge text reworded. Tests: an
   update leaves unnamed items unchanged; whole-or-nothing; stale link dropped
   with a note.
4. **Compaction carries todos and goals; goal nudge waits for background
   tasks.** Tests: compacting with open todos puts them in the continuation
   message; no goal nudge while a background task runs.

## Open decisions

- Whether goals and crons keep their own tools as they are (only their ids move)
  — proposed yes.
- Whether the hub child-session wire (plan 21 Slice 6a-1) keys children by the
  `LIVE_SEQ` key or `task#N`; whichever it is moves to the session id in
  slice 1.
