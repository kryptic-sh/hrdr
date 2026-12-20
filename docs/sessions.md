# Sessions

How sessions are persisted, locked, accounted for and named.

## What a session persists

The transcript is uneven, not toast-only. Typed `AgentEvent::Notice` records
persist: a client warning and sandbox degradation each emit one
(`crates/hrdr-agent/src/turn_loop.rs:621-625`, `:633`), `apply_event` folds it
into `Entry::system` (`crates/hrdr-agent/src/transcript.rs:702-706`),
`AgentRegistry::record` writes every transcript-bearing event, `Notice`
included, to the agent's jsonl (`crates/hrdr-agent/src/registry.rs:421-487`),
and `Session::load_path` replays that jsonl through the same reducer
(`crates/hrdr-agent/src/session.rs:1393-1410`) — so a replay renders it as
`System`: `AgentEvent::Notice` carries only its text
(`crates/hrdr-agent/src/events.rs:73-74`), so neither a severity nor a source
survives into the replay. Tool failures persist as
`EntryKind::Tool { ok: false }` (`crates/hrdr-agent/src/transcript.rs:91-98`).
Frontend-originated errors do not: the turn error is a frontend
`push_entry(Entry::system("[error] …"))` (`crates/hrdr-tui/src/app.rs:3600`,
into the local transcript through `push_entry` at `:2770-2774`), save failures
are toasts (`crates/hrdr-tui/src/app/session.rs:27-34`). There is no error store
and no panel.

Pre-existing turn errors are unrecoverable: `SessionState.transcript` is not
serialized (`#[serde(default, skip_serializing)]`) and the turn error is pushed
frontend-only, never recorded as an event. `EntryKind::Notice` is UI and message
chrome — the startup notices (`App::new_with_options`), the attachment note
(`App::note_attachments`), `/clear`'s reloaded notice (`clear_all_with`) and the
refused-default notice (`recover_refused_default`), and the resume-repair
notices (`Session::restored`) — never persisted.

## Persistence format

- Session and transcript persistence carry no removed fields and neither uses
  `deny_unknown_fields`, so an old file still loads. Relevant every time a
  record type loses a variant — as `Record::EscalationDecided` just did.

## Locks

**From the 2026-08-04 correctness pass:** PID-reuse vs stale session/store locks
— closed 2026-10-15 for every lock hrdr now writes: each records its owner's
`ProcessLease`, and `is_stale_lock` reaps a lock whose pid now belongs to a
different process. What is left: a lock written by an older hrdr (no lease), or
one whose owner cannot be probed (`ProcessLiveness::Unknown`), still falls back
to the pid alone.

- **Making `remove_lock_file_if_owned` atomic — declined 2026-10-16.** It reads
  the lock's pid, then deletes by path, so a reap and reclaim between the two
  would delete the new holder's lock. Three reasons not to change it alone.
  There is no portable atomic compare-and-delete for a plain file: renaming the
  lock aside first only moves the window, since restoring a lock taken by
  mistake can clobber or briefly unlock the next holder. The precondition is a
  contender judging a LIVE holder stale (`is_stale_lock`), which needs an
  unprobeable lease and `process_alive` reporting a running pid dead. And the
  reaper's own path (`is_stale_lock`, then delete) carries the same
  read-then-delete window, already accepted as hardening. Closing either for
  real means an OS advisory lock (`flock` / `LockFileEx`) under the lock file —
  a redesign of the store-lock scheme, worth doing only with a reproduced
  failure.

## Accounting

**Cache counters start at zero on a resume.** `AgentUsage`'s three new fields
are `#[serde(default)]`, so a resumed session's rate describes only the calls
made since the resume — while `tokens_in`/`tokens_out`/`cost_usd` carry forward.
Deliberate rather than overlooked: reconstructing them would need per-call cache
history, which nothing stores. Worth revisiting only if the split reads as a bug
in practice.

## Naming

- **The initial session name is not model-generated.** It is the working
  directory's basename by default, or the first user turn under
  `session_naming = "msg"`; `rename_session` is the only model-controlled naming
  path. Generating the initial name with a separate model request was considered
  and is not built; if it is wanted, it can reuse the same tool after the first
  turn.
