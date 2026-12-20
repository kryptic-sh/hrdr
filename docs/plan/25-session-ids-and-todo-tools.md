# 25 — One session id space and the todo tools

Status: **in progress** — Slice 1 (`SessionIds` for background tasks and agents)
and Slice 4 (compaction carries todos and goals) shipped; Slices 2–3 next. Tier
1 in the [backlog priority order](../backlog.md). Decisions recorded 2026-12-20.

Two owner decisions in one phase, because the second depends on the first:

1. **Every id the model or the user refers to comes from one session-scoped
   counter**, so an id argument names exactly one thing — a todo, goal, cron,
   background command, detached tool call, cron delivery or agent — and never
   collides with another kind, including across a resume.
2. **The replace-only `todo` tool is replaced by `todo_list`, `todo_create` and
   `todo_update`**, so no call can wipe unfinished work. Pre-1.0: the old tool
   and its replace semantics go, with no compatibility path.

## Current-tree findings (verified 2026-12-20)

- **Per-list minting is what is left.** Slice 1 replaced the three
  process-global counters (`BG_SEQ`, `LIVE_SEQ`, `SUBAGENT_SEQ`) with
  `SessionIds`, so background shells, sub-agent `task#N`, detached tool calls,
  cron deliveries, agent pane keys and transcript numbers share one persisted,
  resume-seeded counter. Todos (`assign_ids`,
  `crates/hrdr-tools/src/tools/todo.rs`), goals and crons (`next_id`, `goal.rs`
  / `cron.rs`) still mint highest-in-list plus one.
- **Hub child sessions.** `HubChildRegistration::child_id` is an opaque string
  the caller picks, and nothing outside `hub/` registers a child today; the TUI
  forwarding slice should key children by the session id (one number for pane
  key and `task#N`).
- **Collision already seen.** In `session-36` an `agent_cancel {"id":35}` that
  cancelled a background shell in a new process stamped `finished_at` on a
  persisted sub-agent run #35 from the previous process
  (`AgentRegistry::finish_subagent_run` then fell back to an adopted record).
  Fixed in Slice 1; what it leaves is the backlog entry "A run still lingering
  when its process exits is never stamped `finished_at`".
- **Id arguments are parsed per tool.** `agent_release`, `agent_cancel` and
  `agent_peer_access` read `args.get("id").and_then(|v| v.as_u64())`
  (`delegation.rs`) and refuse `"26"`; the todo tool's `parse_link` accepts
  `"3"` and `"#3"`.
- **The todo list is lost through the model, not the store.** `TodoTool` is
  replace-only with no read form; in `session-36` a replacing call right after a
  compaction dropped every open item. Slice 4 put the live lists into the
  continuation message (`render_carried_lists`, `compaction.rs`); one replacing
  call can still drop items until Slice 3.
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
- **Nudges:** the turn-end todo nudge is reworded around `todo_update`. The goal
  nudge already waits while any unfinished background row runs: a background
  shell command, detached tool call or sub-agent
  (`Agent::has_running_background_work`).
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
   templates and tool descriptions updated; nudge text and the compaction
   continuation's `CARRIED_TODO_UPDATE_RULE` (`compaction.rs`) reworded. Tests:
   an update leaves unnamed items unchanged; an update that leaves out `content`
   keeps the stored text; whole-or-nothing; stale link dropped with a note.
4. **Compaction carries todos and goals** — shipped. The continuation message
   ends with a `<session_lists>` section (open todos, a finished count, live
   goals), whole items within `CARRIED_LIST_MAX_ITEMS` and
   `CARRIED_LIST_MAX_CHARS`, the rest counted.

## Open decisions

- Whether goals and crons keep their own tools as they are (only their ids move)
  — proposed yes.
