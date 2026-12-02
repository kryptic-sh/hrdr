# 02 — Self-update handoff: carrying outstanding work

Status: **plan** (2026-12-02). Nothing implemented.

## What the handoff does today

- `HandoffJournal` (`crates/hrdr-agent/src/handoff_journal.rs`) appends
  checksummed, flushed, synced frames beside the snapshot
  (`<sessions>/<cwd-slug>/<id>.handoff`), bound to the SHA-256 of the exact
  `<id>.json` bytes and to the process lease of the appender. A torn tail is
  truncated; capacity is bounded (64 KiB payload, 4 MiB journal, 1024 records).
- The payload (`HandoffPayload`) is
  `{version: 1, intent: idle | update_continuation, operation_id, runtime_queue, runtime_tasks, runtime_tools, runtime_turn, runtime_compaction, runtime_watch}`
  and `parse_typed` **rejects any `runtime_*` that is true**. No runtime state
  is carried.
- Commit (`App::commit_stored_admitted_update`,
  `crates/hrdr-tui/src/app/handoff.rs`) runs only after `handoff_quiescent`,
  saves the state synchronously, appends `Prepare`, appends `Commit`, launches
  the coordinator, then exits.
- Recovery claims under the open lock, re-hashes the snapshot
  (`claim_locked_handoff`), validates the payload, and continues one opener-less
  turn over history that ends in the deferred `update` tool result
  (`activate_update_continuation`). Crons are re-armed only on ordinary resume
  (`adopt_state_inner(..., restore_crons = false)` during recovery).

## The constraint that shapes every change

A failed Windows install recovers the session on the **retained old binary**
(`run_windows` → `recover`). That build only understands payload version 1 with
`deny_unknown_fields`. New runtime state must therefore **not** go into the
payload: keep v1 byte-compatible and carry state in a sibling file the old
binary can ignore.

Two more constraints found while mapping (both real today):

- `HandoffJournal` opens `<id>.handoff` with `create(true)` and follows a
  final-component symlink. The anti-symlink storage the backlog lists as a
  prerequisite is still absent.
- Windows promotion: `promote_prebuilt_candidate` (`ReplaceFileW`, write-through
  `MoveFileExW`) is `#[cfg(all(windows, test))]` only. Production is
  `cargo install --path apps/hrdr --locked --force` from a coordinator launched
  as a staged copy of the current binary. The `AGENTS.md` note was corrected to
  say this; do not claim atomic executable replacement.

## What can be carried, and from where

| State                                                | Verdict              | Resume point                                                                                                                                       |
| ---------------------------------------------------- | -------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------- |
| Queued text steers (`Steer { sent, display, peer }`) | carry                | re-enqueue on recovery; head becomes the turn's opener                                                                                             |
| Queued steers with attachments                       | needs work           | `Steer` is not serde and `Attachment` holds bytes; write to the attachment blob store first                                                        |
| Peer inbox (`PeerMessage`, serde)                    | carry as data        | re-deliver; transport identity is gone and senders already saw `Accepted` (at-least-once decision needed)                                          |
| Pending compaction (`(PaneId, Option<String>)`)      | carry                | re-arm; runs when idle                                                                                                                             |
| Cron reminders                                       | already durable      | re-arm on recovery (today `restore_crons = false`)                                                                                                 |
| Composer draft / stash text                          | carry                | restore into the composer                                                                                                                          |
| Pasted, unsent attachment bytes                      | not today            | `pending_attachments` is deliberately in memory                                                                                                    |
| Detached sub-agent                                   | **not resumable**    | the request, open tool call and `JoinHandle` die with the process; only a new sub-agent from the original brief + on-disk display transcript       |
| Watch                                                | needs fields         | the check command/interval/timeout are locals; only a truncated label is stored; restart the poller under the same id so `waits_on` still resolves |
| In-flight turn, user shell, browser login            | refuse               | as today; wait for a round boundary instead                                                                                                        |
| Pending / in-flight save                             | flush, never persist | a half-written coalescer snapshot is meaningless in another process                                                                                |

## Slice order

**Slice 1 — one queued text message survives an update.** Smallest useful carry,
and it proves the whole path.

1. Sidecar `<id>.handoff-queue` (strict serde: session id, operation id,
   `[{sent, display, peer}]`), written with `hrdr_llm::fs::write_atomic`
   **before** `Prepare`; removed by launch-failure cleanup and after a
   successful claim.
2. `handoff_quiescent`: accept a non-empty main steering queue when every entry
   is text-only and the encoding fits the bound; every other clause stays (no
   open tool, no running turn).
3. `TurnMsg::Done` ordering: while an update is pending/preparing/admitted, do
   not relaunch a pending turn; leave it queued, and relaunch on preparation
   failure.
4. `activate_update_continuation`: adopt the state, enqueue the sidecar steers
   preserving `peer`, then `launch_turn()`.
5. Validation: session id + operation id + bounds; refuse attachment-bearing
   steers. Tests: sidecar round-trip and refusal; an e2e where the commit
   carries one text message and recovery issues exactly one request whose opener
   is that text; launch failure removes the sidecar; a v1 payload still parses.

**Slice 2 — watches.** Persist
`{id, check, interval_secs, timeout_secs, remaining budget}` for
`BackgroundKind::Watch`, restart the poller on recovery under the same id, and
re-link `TodoItem::waits_on`.

_Designed 2026-12-02._ `WatchSpec { check, interval_secs, timeout_secs }`
becomes a field on `BackgroundTask` (`watch: Option<WatchSpec>`), set by
`WatchTool::execute` and dropped when the entry finishes. At commit the TUI
snapshots every `kind == Watch && !done` entry into a second sibling,
`<id>.handoff-watches` (strict serde: version, session id, operation id,
`[{id, check, interval_secs, remaining_secs, label}]`, same 32-entry / 64 KiB
bounds), written before `Prepare` and removed on every abort arm and after
adoption. The budget carried is the **remaining** one (`timeout_secs` minus the
poller's elapsed time), not the original ceiling: a long install must not
silently extend a watch. Re-arming goes through
`hrdr-tools::arm_watch(ctx, shell, id, spec, remaining_secs, label)` —
registering the entry with the carried id and spawning `poll_watch` — and
`Agent::arm_watches(specs)` supplies its own `ctx`, exactly as
`Agent::arm_crons` does; the TUI calls it after `adopt_recovery_state` has
published the main agent. Two hazards the slice must close: the shell must be
the one the agent already resolved (not a fresh `Shell::detect`), and
`BackgroundTask::next_id()` is a process-global counter starting at 1, so a
carried id can collide with a later `task`/`watch` id — add
`BackgroundTask::reserve_through(id)` and call it for every carried id before
any new spawn, or `waits_on`/`task_cancel` address the wrong entry.

**Slice 3 — peer inbox and drafts.** Persist accepted peer messages and the
composer/stash text; decide at-least-once semantics for messages the sender was
told were accepted.

**Slice 4 — sub-agents.** Capture the brief, model, cwd and background row at
spawn; on recovery, offer to re-brief rather than pretend the run continues.
Never claim a sub-agent's reasoning survives.

**Prerequisite — anti-symlink journal and sidecar opens, shipped 2026-12-02.**
`open_journal` and `read_handoff_queue` refuse a final-component symlink
(`O_NOFOLLOW` on unix, the reparse point itself on Windows) and the journal is
created owner-only; tests `a_symlinked_journal_is_refused` and
`a_symlinked_sidecar_is_refused_and_never_read_through`.

## Tests the broadening needs

- `is_handoff_quiescent` field by field (none exist today).
- A carried queue end to end (slice 1), a carried watch (slice 2), a carried
  inbox entry (slice 3).
- A failed Windows install of a build whose payload changed still recovers on
  the old binary — pin the v1 compatibility promise.
- A symlinked journal is refused.
