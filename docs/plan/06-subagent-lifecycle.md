# 06 — Sub-agent lifecycle: persist, resume, retain

Status: **in progress** (requested 2026-12-12 as a priority bug). Slice 1
shipped: every run's pointer (dir + stem, snapshot hint, spawn identity/scope,
finish time) is saved with the session, survives `/clear`/fork/adoption
correctly, the transcript file-id counter walks past what is already on disk,
and a resume restores each run as a **view-only row** with its history
(snapshot, or the jsonl when the run crashed before settling). Retaining a
finished agent so work can be sent back (slice 2) and headless parity (slice 3)
are open.

Investigation complete; the transcripts already exist on disk, nothing reads
them back, and no sub-agent survives a restart as an addressable agent.

## The bug

Sub-agent **display transcripts** are written
(`<data>/hrdr/sessions/<cwd>/subagents/<session-id>/NNN-label.jsonl`, plus a
one-shot `NNN-label.json` state snapshot when a run settles), but nothing ever
reads them back. What dies with the process is the `Agent` and its `AgentEntry`
in `AgentRegistry` (config, steering queue, event log, `key` ↔ `bg_id` mapping).
Panes are derived from registry keys each frame, so after a restart there is no
row, no transcript and no address to steer. `SessionState` records only
`PersistedBackgroundTask { id, kind, label }`, enough to print "stopped and will
not report back" and nothing else. `task_steer` refuses a finished agent
(`PromptDelivery::Declined`), so even inside one process there is no "send more
work to the agent that has the context".

## Lifecycle

```
spawned ──run──▶ running ──settle──▶ completed (retained, addressable) ──window──▶ expired
   │                  │                        │
   │                  └──cancel──▶ cancelled (retained, not steerable)
   │                                           └──steer/resume──▶ running (same transcript)
   └──crash (no snapshot)──▶ interrupted ──resume──▶ running with the jsonl history only
```

- **State is durable**: the pointer to the run (transcript stem, snapshot path)
  is part of the session, and the run's `Session` snapshot is the state that
  rehydrates an agent.
- **Identity**: the on-disk stem is the durable id; `task#N` and the registry
  key are per-process handles, re-issued on restore.
- **Retention**: a completed run stays addressable for `SUBAGENT_RETENTION`
  (same shape as `BACKGROUND_COMMAND_RETENTION`), then is pruned like a finished
  command. Pinned panes are never pruned.
- **Scope safety**: a restored run is reconstructed with the config it was
  spawned with (model, resolved endpoint, read-only/`allowed_tools`, sandbox,
  caps). If that cannot be verified, it comes back **view-only**, never with the
  default full tool set.

## What exists (verified 2026-12-12)

- Main session: `SessionState` + sibling `.jsonl`, folded through the live
  reducer on load (`Session::load_path`); `restored()` settles dangling state
  and turns `active_background_tasks` into one notice.
- Sub-agent spawn: `spawn_background` mints `bg_seq()` (model-facing),
  `AgentRegistry::next_key` (frontend key) and `SUBAGENT_SEQ` (file stem); opens
  the transcript before the run task; writes `Start` synchronously; every event
  goes through `AgentRegistry::record`; `End`/`Error` from the spawn scope;
  `RunSnapshot::save` once when the run settles.
- A run's snapshot is a real `Session` file, so
  `Session::load_path(<snapshot>.json)` already yields messages + the
  jsonl-folded transcript — no new reader is needed.
- Retention building blocks: `BackgroundTask::finished_at`, `command_expired`,
  per-kind prune in `drain_background`; the registry's
  `AgentEntry::disposable()` / `AgentRegistry::prune`.
- Headless (`apps/hrdr run`) never sets `child_transcript_dir`, so its
  sub-agents persist nothing.

## Slices

### 1. Persist the pointer and restore read-only history rows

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

### 2. Retain and steer

- Add `finished_at` (and the pointer) to `AgentEntry`; make
  `disposable()`/`prune` keep a finished `BackgroundKind::Task` for
  `SUBAGENT_RETENTION` before pruning, mirroring commands; pinning still
  overrides.
- Accept `task_steer` for a retained finished agent: rehydrate it (`Agent::new`
  with the persisted config + `set_messages`), re-point the transcript writer,
  start a turn with the new prompt. Update the tool's docs and the TUI refusal.
- Fail closed: if the persisted scope cannot be reconstructed exactly, the run
  comes back view-only and `task_steer` explains why instead of silently
  granting the default tool set.
- Tests: a completed agent accepts new work inside the window and
  refuses/expires outside it; a mismatched scope yields view-only; `task#N`
  aliasing cannot reach a different run.

### 3. Headless parity and cleanup

- Set `child_transcript_dir` for `apps/hrdr run` so its sub-agents persist like
  the TUI's, and make resume work from the headless path too.
- Document the lifecycle in the README and the `task`/`task_steer` descriptions;
  close the backlog items this replaces.

## Traps

- Three id counters restart at 0 (`bg_seq`, `LIVE_SEQ`, `SUBAGENT_SEQ`); the
  file stem is the only durable identity, and an old `task#N` can alias a new
  run if it is reused blindly — never reuse it for a different run.
- The snapshot is written once at settle; a crash mid-run leaves only the jsonl
  (no message history, no thinking blocks), so a crash-resumed run is at best
  view-only until it speaks again.
- `clear_all` resets the dir cell and detaches the main writer; a restored agent
  must be re-pointed at the new session's sub-agent dir or it appends onto
  nobody's session.
- Retention purges/compresses child transcripts by age; a pointer must resolve
  `.zst` and report a purged file explicitly.
- A restored write-capable agent must never fall back to
  `subagent_base_config`'s defaults for scope.
