# 06 — Sub-agent lifecycle: persist, resume, retain

Status: **in progress** (requested 2026-12-12 as a priority bug). Slice 1
shipped: every run's pointer (dir + stem, snapshot hint, spawn identity/scope,
finish time) is saved with the session, survives `/clear`/fork/adoption
correctly, the transcript file-id counter walks past what is already on disk,
and a resume restores each run as a **view-only row** with its history
(snapshot, or the jsonl when the run crashed before settling). Slice 2 shipped
2026-12-12: a finished run stays addressable for the configured sub-agent
retention window (`retention_subagent_purge_after`, seven days by default; `0`
never releases it) counted from the settle, so `task_steer` and a message typed
into its pane run another turn on the same agent, with its context intact.
Headless sub-agent persistence (Slice 4) shipped 2026-12-14: `hrdr run` now sets
`child_transcript_dir` from its `run-<pid>` session id (regardless of whether
`session_messaging` is enabled), so its delegated sub-agents persist `.jsonl`
transcripts and `.json` snapshots under `subagents/<session-id>/` like the TUI.
Still open: rebuilding a **restored** run into a live agent from its recorded
scope (Slice 3, fail closed), plus headless resume and final docs/backlog
closeout.

Investigation complete; the transcripts already exist on disk, nothing reads
them back, and no sub-agent survives a restart as an addressable agent.

## The bug

Sub-agent **display transcripts** are written
(`<data>/hrdr/sessions/<cwd>/subagents/<session-id>/NNN-label.jsonl`, plus a
`NNN-label.json` state snapshot written at every settle), but nothing ever reads
them back. What dies with the process is the `Agent` and its `AgentEntry` in
`AgentRegistry` (config, steering queue, event log, `key` ↔ `bg_id` mapping).
Panes are derived from registry keys each frame, so after a restart there is no
row, no transcript and no address to steer. `SessionState` records only
`PersistedBackgroundTask { id, kind, label }`, enough to print "stopped and will
not report back" and nothing else.

## Lifecycle

```
spawned ──run──▶ running ──settle──▶ completed (retained, addressable) ──window──▶ expired
   │                  │                        │
   │                  └──cancel──▶ cancelled (retained, not steerable)
   │                                           └──steer──▶ running (same agent, same context)
   └──crash (no snapshot)──▶ interrupted ──resume──▶ view-only row (live rebuild still open)
```

- **State is durable**: the pointer to the run (transcript stem, snapshot path)
  is part of the session, and the run's `Session` snapshot is re-written at
  every settle while the agent is alive.
- **Identity**: the on-disk stem is the durable id; `task#N` and the registry
  key are per-process handles, re-issued on restore.
- **Retention**: a completed run stays addressable for its configured window
  (`retention_subagent_purge_after`, resolved by
  `AgentConfig::subagent_retention_window`; `0` never releases it), counted from
  the settle rather than from when the parent reads the report: its own task
  keeps waiting on the agent's steering queue instead of exiting, and the
  registry keeps its entry and its `BackgroundTask` row until the window closes.
  Then it is pruned like a finished command — except that a row whose run is
  still addressable (a continuation waiting for a slot beyond the window) is
  kept until that run settles again, so its report has a row to land in. Pinned
  panes are never pruned.
- **Delivery is immediate**: the report is published into the background row the
  moment a stretch settles — the retention wait that follows never delays the
  parent's wake-up.
- **Scope safety**: a _restored_ run (a pointer from a previous process) is
  rebuilt only with the config it was spawned with (model, resolved endpoint,
  read-only/`allowed_tools`, sandbox, caps); if that cannot be verified, it
  stays **view-only**, never the default full tool set. Slice 2 does not
  rehydrate from disk; a live run keeps its own `Agent`.

## What exists (verified 2026-12-12)

- Main session: `SessionState` + sibling `.jsonl`, folded through the live
  reducer on load (`Session::load_path`); `restored()` settles dangling state
  and turns `active_background_tasks` into one notice.
- Sub-agent spawn: `spawn_background` mints `bg_seq()` (model-facing),
  `AgentRegistry::next_key` (frontend key) and `SUBAGENT_SEQ` (file stem); opens
  the transcript before the run task; writes `Start` synchronously; every event
  goes through `AgentRegistry::record`; `End`/`Error` from the spawn scope;
  `RunSnapshot::save` at every settle.
- A run's snapshot is a real `Session` file, so
  `Session::load_path(<snapshot>.json)` already yields messages + the
  jsonl-folded transcript — no new reader is needed.
- Retention building blocks: `BackgroundTask::finished_at`, `retention_expired`
  (shared by the finished-command window and the sub-agent window), per-kind
  prune in `drain_background`; `AgentEntry::retention` (`finished_at` + the
  `linger` marker its own task waits on), `AgentEntry::disposable(window)` /
  `AgentRegistry::prune`, `AgentRegistry::retention_window` (overridable so a
  test can reach the expiry), `send_prompt`'s retained branch and
  `await_steer`/`reopen_retained` on the registry.
- Headless (`apps/hrdr run`) sets `child_transcript_dir` from its `run-<pid>`
  session id (shared with `HeadlessMessaging`), so its sub-agents persist
  `.jsonl` transcripts and `.json` snapshots under `subagents/<session-id>/`.

## Slices

### 1. Persist the pointer and restore read-only history rows

Shipped 2026-12-12.

- Extend the persisted session with `subagent_runs: Vec<PersistedSubagentRun>`
  carrying what is already known at spawn: `bg_id`, `label`, transcript
  stem/path, snapshot path, `model`, resolved `base_url`, `cwd`, `read_only`,
  profile/`allowed_tools` name, `finished_at`.
- Populate it in `spawn_background` and in the TUI's
  `active_background_tasks_snapshot`; keep the existing
  `PersistedBackgroundTask` notice for the runs the new list cannot describe.
- On adopt (`adopt_state_inner`), load each snapshot with `Session::load_path`,
  register a registry entry (`next_key`, `bg_id`, label,
  model/provider/base_url, usage, `running: false`, `done: true`,
  `delivered: true`), and seed the pane's transcript from the loaded jsonl so
  the row opens its history. A missing/purged/compressed transcript resolves to
  an explicit "transcript gone" row, not an empty pane.
- Initialise the file-id counter from the highest existing `NNN-` stem in the
  session's sub-agent dir, so a resumed run never `create`s onto an existing
  file.
- Tests: a finished run's row survives a save/load cycle with its transcript; a
  dangling pointer renders the gone state; the counter walks past existing
  files.

### 2. Retain and steer a live run

Shipped 2026-12-12.

- `AgentEntry` carries `retention` (the settle time and, while the run waits, a
  `Notify`); `continue_or_finish` decides continue-vs-settle under the entry
  lock and stamps the settle, so the window starts from the settle.
  `disposable()` keeps a finished `BackgroundKind::Task` until the window passes
  (pinning still overrides), and `drain_background` keeps its row the same way.
- The delegated run's task lingers after publishing its report: it waits on the
  agent's steering queue (woken by `send_prompt`, bounded by the window) and
  runs an accepted prompt as another turn **on the same `Agent`** — context
  preserved, nothing rehydrated. The report goes out at the settle, never at the
  expiry.
- `task_steer` and the TUI pane accept a finished-but-retained run
  (`PromptDelivery::Steered`); expired stays `Declined` and names the window,
  cancelled says its report was discarded. `task_cancel` on a retained idle run
  aborts its wait and clears the marker; `/clear` and session end abort the task
  as before.
- Tests: a retained run takes `task_steer` and its second request carries the
  first turn's messages (mock body recorder); the prompt is refused after the
  window; the entry is kept for the window then pruned; a pane message reaches a
  retained run; the first report is delivered before the window closes.

### 3. Rebuild a restored run into a live agent

- Rebuild `Agent::new` from the persisted record's scope (`read_only`,
  `allowed_tools`, sandbox, model, resolved endpoint) plus `set_messages` from
  the snapshot, re-point the transcript writer at the current session's
  sub-agent dir (`clear_all` trap below), and accept `task_steer` on it.
- Fail closed: if the persisted scope cannot be reconstructed exactly, the run
  stays view-only and `task_steer` explains why instead of silently granting the
  default tool set.
- Tests: a mismatched scope yields view-only; `task#N` aliasing cannot reach a
  different run; a restored run steered after a restart appends to its
  transcript.

### 4. Headless parity and cleanup

- **Shipped (2026-12-14):** Set `child_transcript_dir` for `apps/hrdr run`
  (sharing `run-<pid>` with `HeadlessMessaging`, enabled even when
  `session_messaging` is off) so its sub-agents persist `.jsonl` transcripts and
  `.json` snapshots like the TUI's.
- Remaining: make resume work from the headless path too; document the lifecycle
  in the README and the `task`/`task_steer` descriptions; close the backlog
  items this replaces.

## Traps

- Three id counters restart at 0 (`bg_seq`, `LIVE_SEQ`, `SUBAGENT_SEQ`); the
  file stem is the only durable identity, and an old `task#N` can alias a new
  run if it is reused blindly — never reuse it for a different run.
- The snapshot is written at each settle; a crash **mid-turn** leaves only the
  jsonl (no message history, no thinking blocks), so a crash-resumed run is at
  best view-only until it speaks again.
- A retained run writes its transcript's `End` frame when it settles, then may
  append a steered turn's events after it — so `End` is not final while the
  process still holds the run. The sweep skips such a file:
  `AgentRegistry::retained_transcript_stems` names the transcripts still held
  (running, waiting on `retention.linger`, or settled inside the window), the
  TUI retention worker passes that set to `sweep_sessions_with_policy_keeping`,
  and `sweep_subagents_dir` skips them on both the compress and the purge side.
  Compressing or purging one would unlink the plaintext its writer still holds
  and lose the steered stretch. `has_end` alone is final only for a run this
  process no longer holds. The guard is same-process; a peer instance sweeping
  the shared tree still sees only `has_end` (backlog).
- `clear_all` resets the dir cell and detaches the main writer; a restored agent
  must be re-pointed at the new session's sub-agent dir or it appends onto
  nobody's session.
- Retention purges/compresses child transcripts by age; a pointer must resolve
  `.zst` and report a purged file explicitly.
- A restored write-capable agent must never fall back to
  `subagent_base_config`'s defaults for scope.
