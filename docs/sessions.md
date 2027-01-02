# Sessions

How sessions are persisted, locked, accounted for and named.

## What a session persists

The transcript is uneven, not toast-only. Typed `AgentEvent::Notice` records
persist: a client warning and sandbox degradation each emit one (`Agent::run`,
after `take_client_warning` and `sandbox_notices.take()`), `apply_event` folds
it into `Entry::system` (its `AgentEvent::Notice` arm), `AgentRegistry::record`
writes every transcript-bearing event, `Notice` included, to the agent's jsonl
(`record_event_on_entry` selects the events, and `record` writes them outside
the registry lock), and `Session::load_path` replays that jsonl through the same
reducer (`load_path_inner`, through `transcript_log::read_transcript`) — so a
replay renders it as `System`: `AgentEvent::Notice` carries only its text
(`AgentEvent::Notice(String)`), the event has no field for either a severity or
a source, but the text of a failure carries `ERROR_NOTICE_MARKER`, by which the
TUI draws it as an error, live and replayed. Tool failures persist as
`EntryKind::Tool { ok: false }`. The turn error persists as the turn driver's
`[error]` notice (`AgentRegistry::start_turn`, folded into `Entry::system` like
any other notice); save failures are toasts (`App::note_save_error`, a warn
toast). There is no error store and no panel.

`SessionState.transcript` is not serialized (`#[serde(skip)]`); what a resume
shows comes from the event log's replay. A `transcript` key in a `.json` is
ignored — an older file's embedded transcript is not read. `EntryKind::Notice`
is UI and message chrome — the startup notices (`App::new_with_options`), the
attachment note (`App::note_attachments`), `/clear`'s reloaded notice
(`clear_all_with`) and the refused-default notice (`recover_refused_default`),
and the resume-repair notices (`SessionState::restored`) — never persisted.

A tool call an interrupt moved out of its turn (Ctrl+Enter parks a detachable
call and waits out one that cannot detach) is settled by a `ToolEnd` the agent
records when the call finishes (`AgentRegistry::record_parked_tool_end`), so it
persists like any other result. One case does not: when a later call reuses the
parked call's id while it is still in flight, the parked end is held in memory
(`Events::held_parked_ends`) until that later call's end is written. A held end
is never persisted, and re-pointing the log (`detach_transcript`, on `/new` and
`/resume`) drops it, so a session saved or left while it is held resumes with
the parked block settled as failed, with no result.

Two limits remain. A server that reuses call ids across turns (`call_0` every
response) can make two parked calls running concurrently share an id, and then
their results can be swapped between their blocks: **accepted and documented**
(decided 2026-12-23). The root fix (session-unique internal ids at ingest) costs
the provider seam, and a third mechanism (recording park order in `ParkSpec`) is
declined. And the cancelled end of a parked call that `/clear` cancels is
recorded by its collector after the log has been re-pointed, so it lands in the
next session's event log, where no writer is attached yet and no block matches
it: it settles nothing
([backlog item](backlog/parked-call-cancelled-end-next-session-log.md)).

**A session-scoped error/warning log was decided 2026-12-18** (not built;
[backlog item](backlog/durable-error-warning-panel.md)). The decided design is a
durable panel on `F2` + `/errors` capturing failures at the source (turn error,
`ToolEnd { ok: false }`, save failure, hook/guardrail/startup/preflight config
warnings, toast `error`/`warn`, the invalid-config reload error) rather than
scraping `[error]` strings. Identical source+message rows dedupe with a count;
newest-first; Enter/click jumps to the anchored transcript message (a record
whose anchor is gone opens its detail popup); `d` clears the unread badge but
keeps the record; filters for errors/warnings. A bounded ring persists with the
session (newest 500 records or 30 days, each detail capped at 4 KiB with a
truncated marker); `hrdr run` writes the log to stderr as NDJSON. Lifecycle
chrome (config-reload and session-saved toasts) stays out, and
`AgentEvent::Notice` records stay out until a structured event with severity and
source replaces those emissions. `ErrorLog` is already the `tracing` ring
(`hrdr-app/src/error_log.rs`), so the model needs another name. The stale
`EntryKind::Notice` doc comment (`transcript.rs`, still listing toasts as
examples) is corrected in the first slice.

**A pending save snapshots the whole state at enqueue time** (decided
2026-12-23). When a round arrives while the previous write is still in flight,
`enqueue_save_as` clones the whole `SessionState` into `pending_save`; the
snapshot is taken at enqueue time so `/rename` and `/clear` cannot interleave
with the write. Capturing it at promote time was rejected because those commands
would need another way to stay ordered with the write. `/new` leaves a pending
snapshot of the old session in the queue, with that session's lock, and it is
written before anything of the new session. The lock is held until the old
session's last save is written, also when none is pending behind it.

**Mid-turn saves are the TUI's.** The turn holds the agent's lock, so after each
committed tool round the session agent leaves its history in its `HistorySlot`
and sends `AgentEvent::History` with the message count; the TUI takes the
snapshot and appends the new messages to the round journal, or saves whole when
the history was rewritten. A crash loses at most the round in progress. The slot
holds one snapshot, shared with the agent rather than copied, and only once a
reader has armed it. The other frontends (`hrdr run`, `hrdr mcp`, ACP) save at
the end of a turn only. A delegated agent sends no `History`: no log may keep a
copy of a history per round ([performance.md](performance.md#sub-agent-memory)).

**A session host's event log is bounded** (`session_host/events.rs`), and an
ephemeral session's history is read out of it, having no file: past the limit
the oldest records are gone, and the history opens with a notice saying how
many.

## Persistence format

- Session and transcript persistence carry no removed fields and neither uses
  `deny_unknown_fields`, so an old file still loads — the one shape refused is
  the v1 split identity below. Relevant every time a record type loses a variant
  — as `Record::EscalationDecided` just did.
- A persisted field's TYPE change is a format change: an old file written in the
  previous shape must still load, by migrating that shape at the read, never by
  refusing it. Sessions are data. `PersistedSubagentRun`'s
  `transcript_dir`/`cwd` went from absolute `PathBuf` to session-relative and
  refused every existing session file at rebirth; a test that loads a file
  written in the previous shape is part of such a change. The one shape that is
  not migrated is the v1 split `model`+`provider` pair: `SessionState` derives
  `Deserialize`, `model` is one `provider://model` string, and a file naming a
  bare model id (with or without a `provider` key) is refused under the
  no-migration-before-1.0 rule.
- A removed or renamed persisted enum VARIANT is a format change the same way:
  carry the old spelling on the variant that replaced it with
  `#[serde(alias = "…")]`, plus a test that loads a file written with the old
  spelling and asserts the mapped variant (as `MessageOrigin`'s `Steering` and
  `BackgroundResult` aliases do in `crates/hrdr-llm/src/types.rs`). An alias
  cannot bridge a unit↔payload shape change — that needs a deserializer
  accepting both shapes.
- **Golden session files pin the shape.**
  `crates/hrdr-agent/src/session/golden/session.json` is a session snapshot as
  the writer produces it and `legacy-session.json` is the same session in the
  shape written before runs stored session-relative paths; the tests in
  `session/tests.rs` prove the writer writes the first byte for byte — whether
  it serializes a session or saves one through `SessionStore` — and that the
  second still loads and migrates to exactly those bytes. A deliberate format
  change regenerates `session.json`, and regenerates `legacy-session.json` too
  when the pre-relative shape it carries is what changed.
- A new `Record` VARIANT is read forward only (2027-01-01, `Record::Retry`): a
  build that predates it cannot parse the line — the unknown `t` fails the parse
  — and `fold_lines` counts it in `skipped`, as it does a torn line. It adds no
  row, so an older reader loses only the retry boundary: a reply cut off and
  re-streamed folds there as one glued block. Nothing refuses the file, and a
  new build folds the line as the boundary it is (`apply_retry_boundary`: the
  reply block closes and the thought before it settles at the line's own
  `at_ms`), so no migration is needed — the pre-1.0 rule is that an old file
  written in the current shape must load, not that a new file loads in an old
  build. The tool-payload continuation variants
  (`Record::ToolStartContinuation`, `Record::ToolEndContinuation`, 2027-01-02)
  are read forward the same way: an older build skips the piece, losing only
  that part of the payload.
- Owner direction (2027-01-01): a read should warn and load what it can instead
  of failing the whole file on one unreadable field, variant or record. The
  `.jsonl` trail already skips a bad line; the `.json` snapshot graph does not
  yet — see
  [tolerant-session-reads-with-warnings.md](backlog/tolerant-session-reads-with-warnings.md).
  Tolerance never accepts a value that resolves outside its session: warn and
  drop that instead.

## On-disk layout

The durable contract every writer of session files has to match
(`crates/hrdr-agent/src/session/`, `transcript_log.rs`, `attachment_store.rs`,
`paths.rs`, `delegation/worker.rs`, `delegation/child_transcript.rs`):

- **Root:** `SessionStore` owns the layout under one root:
  `SessionStore::new(root)` takes it, `SessionStore::default_root()` is
  `sessions_dir()` (`hjkl_xdg::data_dir("hrdr")/sessions`, falling back to the
  temp dir's `hrdr/sessions`), and `SessionStore::at_default()` is the store at
  that root. Every session read, write, list, resolve, sweep and lock has a
  root-taking form — a `SessionStore` method or an `*_in` entry point
  (`save_session_in`, `list_sessions_in`, `acquire_session_lock_in`, …) — and
  one store is threaded through `SessionService::with_store`, `SessionHost`,
  `CommandHost::sessions`, the TUI's `App` and `headless`, which pick
  `SessionStore::at_default()` once at startup. The unsuffixed free helpers keep
  the `at_default()` delegation for tests and one-off callers;
  `SessionStore::journal` is `journal_file` in the per-cwd directory. A
  path-based load (`Session::load_path`, `Session::open_path`) reads the files
  beside the path, and only the stale-folder check consults the store.
- **Per-node partition (hub):** a hub's state directory holds one node's
  sessions tree at `<state-dir>/nodes/<node-partition>/sessions`, with hub-only
  state apart under `<state-dir>/hub`
  ([transcript-core.md](transcript-core.md#hub-state-directory)).
  `SessionStore::for_node(state_dir, fingerprint)` is that store,
  `node_sessions_root` the path, `hub_state_dir` the hub-only directory, and
  `node_partition` the partition name: the pinned Noise fingerprint
  (`sha256:<64 hex>`) with its colon replaced by `-`, validated by the hub's own
  `parse_node_allow_entry` so a value that is not a node key names no partition
  at all. Everything under it is the tree above — the same directory names, file
  names, record lines and relative run paths — so a tree written by one side is
  read and restored by the other, and the same cwd and session id on two nodes
  stay two sessions. `crates/hrdr-agent/src/session/store/tests.rs` holds the
  interchange, collision, torn-tail and compression tests. The hub is its
  partition's writer: `hrdr hub` writes one `SessionState` snapshot per node
  session and appends its transcript through `TranscriptLog`, stamped with the
  hub's own stream sequence and time — continuing above the file's highest
  sequence when a restarted hub appends to it again (the CLI always resolves a
  state dir; [hub.md](hub.md#durable-store), "Stamps"). The snapshot's `hub_id`
  carries the full hub session id (`hs_<hex>`), because the file stem is
  `sanitize_name`'s of it and that caps at 48 characters.
- **Per-cwd directory:** `SessionStore::cwd_dir(cwd)` resolves
  `paths::project_dir(root, cwd)` — the cwd itself with its path separators
  (`/`, and `\` in the `windows` style) and the characters Windows rejects
  (`< > : " | ? *`) replaced by `-`; `_`, `.` and case kept on Unix, the whole
  path lowercased first in the `windows` style (`normalize_cwd`). Trailing dots
  and spaces are dropped (Windows strips them), a Windows reserved device name
  gets a `-` in its base name so it is no longer one, and a cwd with nothing
  readable left (empty, `/`, `.`, `..`, `...`) becomes `root`, so a slug is
  always one ordinary child folder name. So `/home/me/Projects/foo` →
  `-home-me-Projects-foo`. No hash suffix in the ordinary case:
  `cwd_slug_with(cwd, windows)` is that plain name (or the capped hash form for
  a long cwd) and is pure. A plain slug longer than `CWD_SLUG_MAX_BYTES` (120
  bytes, well under `NAME_MAX`) is cut on a character boundary, without a
  trailing dash, and takes `-` plus the first `CWD_SLUG_HASH_HEX_CHARS` (16) hex
  digits of the SHA-256 (`hrdr_llm::sha256_hex`) of the normalized path
  (`hashed_slug_of`) — so a long cwd cannot overflow the component limit
  (`ENAMETOOLONG`) and two long cwds sharing a prefix stay apart. Every project
  folder also carries a small `.cwd` marker file whose content is the normalized
  cwd; a plain folder whose marker names another cwd (two cwds can fold to one
  slug: `/a/b-c` and `/a/b/c`) is not taken, and the cwd uses the hash-suffixed
  name instead, whose own marker is written the same way but not checked (a
  different cwd there would be a SHA-256 prefix collision, not handled). The
  marker is written atomically on filesystems with hard links (a sibling temp
  file hard-linked into place, so a reader never sees a partial one); where the
  filesystem refuses hard links it is created exclusively in place, which leaves
  a brief partial-read window. A racing claim that loses re-resolves to its own
  name rather than overwriting the winner's marker; an empty marker an
  interrupted write left counts as unclaimed and is repaired in place. The first
  claim of a missing marker and an empty-marker repair share a short claim lock,
  so only one racer can win either and the plain folder is kept instead of
  abandoned. The marker is a dotfile with no data extension, so nothing that
  lists memory (`*.md`) or session (`*.json`) files, or retention, reads it as
  data. On Windows the whole path is lowercased before folding (owner's
  decision, 2026-12-21): NTFS and FAT compare names case-insensitively by
  default, and a shell can start in any spelling of any component. The accepted
  cost: in a case-sensitive directory on Windows (per-directory case
  sensitivity, off by default), siblings whose names differ only in case collide
  on one slug. Elsewhere the path is kept as is. Per-project memory
  (`<memory>/projects/<slug>`) resolves through the same `paths::project_dir`
  rule. A slug is computed in the style of the node it belongs to:
  `cwd_slug_with(cwd, windows)` takes that style as a parameter, and a store
  built with `SessionStore::with_windows_slugs` slugs its cwds through it, so a
  hub can lay out another node's tree from any host. SHA-256 rather than `std`'s
  `DefaultHasher`, whose algorithm is unspecified and free to change between
  Rust releases: the suffix names folders on disk, so it has to stay the same
  across toolchains.
- **Old-scheme folders are adopted:** folders from before this rule are named
  `<flattened>-<16 hex>` (lowercase, every non-alphanumeric folded to `-`, a
  `DefaultHasher` or SHA-256 suffix). Resolution adopts them: a folder whose
  hash suffix is the cwd's SHA-256 prefix is certainly its own; a lone candidate
  named from the whole path for a cwd with no plain folder yet is taken as its
  own (the old `DefaultHasher` suffix cannot be recomputed); several
  unverifiable candidates, or candidates beside an existing plain folder, are
  ambiguous and left in place (`ProjectDir::legacy`, which `memory_view` names).
  A lone folder is renamed into the plain name, several are merged recursively
  with newer content winning and the newer file never deleted, and the `cwd`
  marker is written. A merge that skips an entry it does not copy (a symlink or
  special file) leaves that source folder whole and returns it, so nothing is
  deleted unmerged. Startup runs the same adoption as a one-time sweep
  (`migrate_legacy_project_dirs` in `legacy_migration.rs`): under a non-blocking
  `.cwd-migration.lock` under the data root (stale-reaped, released on drop; the
  sweep only takes it when the data root already exists, never creating it), the
  first instance launched reads each old `sessions/<old-slug>/` folder's cwd
  from its session files — deduped on the normalized cwd, so a Windows folder
  holding two case spellings of one directory is one cwd — and moves or merges
  it, plus the `memory/projects/<old-slug>/` folder sharing its name, into the
  new folder, reporting what moved and what was left. The old name matches when
  its prefix is the whole old flatten form (as releases wrote it, with no length
  cap), or that form cut to fit beside the suffix and the suffix is the cwd's
  SHA-256 prefix, since other paths share a cut prefix. A folder the sweep can
  never finish — one it cannot attribute (a memory folder no session folder
  names a cwd for, a session folder whose files record no or contradictory cwds,
  a name that disagrees with its cwd), or a merged source left whole because it
  holds an entry the merge does not copy (a symlink or special file) — is left
  in place and recorded in `.cwd-migration.reported` under the data root, so it
  is reported once rather than on every launch; a move that failed is reported
  again on the next sweep. New-format folders carry the marker, so a later run
  finds nothing to move. The sweep runs in the launches that load config (`hrdr`
  for the TUI, `hrdr run`, and the config subcommands); `hrdr hub`,
  `hrdr __peer ...` and `hrdr acp-mcp-proxy` return before it and do not sweep.
  A session outside the folder its recorded cwd resolves to
  (`in_its_session_dir`: an old slug, or the flat layout directly under the
  root) is not listed by `list_sessions`, and neither the picker, `/resume`
  (`resolve_session`) nor auto-resume reaches it: `/resume <id>` answers
  `no session matching '<id>'`. As defence in depth, `Session::open_path` /
  `open_path_tail_first` also refuse it with an error naming its folder
  (`refuse_stale_folder`), since saving it would write to
  `SessionStore::cwd_dir(cwd)` and split it across two folders. An unparseable
  file has no cwd to check and is still listed as an error row. Not handled:
  macOS paths are kept as is although APFS is case-insensitive by default. The
  Windows lowercasing is Rust's full Unicode `to_lowercase`, not NTFS's upcase
  table, so a few characters fold differently (the Kelvin sign `K`, U+212A,
  lowercases to ASCII `k`, which NTFS keeps distinct from it), and a verbatim
  `\\?\` path is used as written rather than normalized to its plain form.
- **Session snapshot:** `<sanitize_name(id)>.json` (`session_file_path`),
  written whole by `Session::save` through `write_atomic` (owner-only sibling
  temp, fsync, rename, then a directory fsync on Unix only). Body is
  `SessionBody`: `version` (`SESSION_VERSION`), `created`, `updated` (unix
  seconds of the last agent interaction, which retention reads), `attachments`
  (omitted when empty) and the flattened `SessionState` (`name`,
  `named_by_user`, `read_only`, `jailed`, `profile`, `model`, `base_url`, `cwd`,
  `messages` through `persisted_messages`, `todos`, `goal`, `usage`,
  `turn_in_progress`, `failed_turn`, `active_background_tasks`,
  `clean_shutdown`, `continuation`, `subagent_runs`, `pending_asks`, `last_id`,
  `acp_session`). A file written before cron was removed still carries a `crons`
  list: it loads, the list is ignored, and the next save writes no `crons` key.
  A file from before `last_id` was saved no longer reserves its old cron ids;
  nothing refers to them any more. `SessionState.transcript` is never serialized
  (`skip_serializing`). Loads cap at `MAX_SESSION_FILE_BYTES`, decompressed
  bytes included, and a save of a larger file is refused, so the loadable file
  already there stays. A refused save also stops the round journal: the TUI
  appends a round only on top of a save that succeeded, so what is on disk
  stands at the last one until the session is small enough again (`/compact`).
- **A queued question outlives the process that asked it** (2027-01-02). An
  `ask` question the user has not answered is saved as `pending_asks`
  (`PersistedAsk`: `id`, `question`, and `options` omitted when empty), on
  whichever side writes the file: a host sets it from its open ask queue on
  every save (the final one before `close` settles the asks, so a question still
  open at shutdown is in the file), and the TUI sets it from the queue it
  mirrors for its attached host. The key is omitted when no question is open. A
  resume puts each one back in the host's ask queue at the id the model was told
  and announces it on the event log like a fresh `Ask`, so a client attaching
  after the resume shows the question and the user's answer still reaches the
  agent as a message naming it. The id counts toward
  `SessionState::highest_persisted_id`, which a resume seeds the id counter
  above, so no new question reuses an id the file already carries.
  `PendingAsk::persisted` is the one rule for what is saved, and both writers
  use it: a blocking ask (a guardrail approval, a provider permission) belongs
  to the tool call that asked it and is never saved, and neither is a delegated
  agent's ask — no sub-agent has the `ask` tool. A file written before the key
  existed carries no `pending_asks` and restores none.
- **`failed_turn` tells a watcher outside that a session is stuck.** From the
  hub or the status line a session whose turns fail looks idle. The TUI writes
  the field with the turn-end save whenever a turn failed, whatever the reason:
  `error`, `failed_at_ms`, `attempts` (failed turns in a row, this one included)
  and, only while a retry is armed
  ([providers.md](providers.md#starting-a-failed-turn-again)), `next_try_at_ms`.
  It goes with the next turn that succeeds, with the first save after a resume,
  in a fork and on a clean exit. A `next_try_at_ms` that has passed means that
  the process died, that it went on to another session, that the machine slept
  (the timer does not run during a suspend, so the retry comes late), or that a
  compaction, a queued `/compact`, or a choice that the user has open, such as a
  session or a model, holds the retry back.
- **`read_only` on disk never grants authority on resume** (2026-12-25). The
  snapshot's `read_only` describes what a main session had; `/resume` re-derives
  its capability from the active profile/config and effective sandbox mode
  (`AgentConfig::is_read_only`; `jail` is always read-only). A restored
  sub-agent run's recorded flag is a floor the rebuild is not trusted to widen:
  `rebuild_restored_agent` keeps the run read-only when the record or its
  recorded jail sandbox requires it, and fails closed when a write-capable
  record faces a read-only or jailed parent. The mode a restored run gets
  follows [precedence](sandbox.md#precedence). `SessionService::resume` enforces
  two narrowings of its own: a persisted `read_only: true` is sticky (a resume
  may add it, never lift it), and a persisted `profile` is re-applied only when
  it resolves and narrows the active config. Removing the profile from config or
  letting it become wider on resume can therefore still widen a session that was
  narrowed only by that profile.
- **Released sub-agent runs stay released across a resume** (2026-12-30).
  `agent_release` sets `released: true` on the persisted `PersistedSubagentRun`
  (omitted when false), and `restore_subagent_rows` in the TUI and session host
  and `Agent::restore_subagent_run` skip released records, while the record and
  its transcript remain on disk.
- **A sub-agent run records its profile** (2027-01-01).
  `PersistedSubagentRun.profile: Option<String>` is the agent profile the
  `agent` tool resolved for the run (`reviewer`, `explorer`, …), omitted when
  `None` and read as `None` when absent, so a file without profiles is unchanged
  and an older binary ignores the key. A restored row shows the same type it
  launched with; the main agent's row type is the launch's, on `Pane.profile`,
  not this record.
- **Transcript:** the sibling `<id>.jsonl` (`session_transcript_path`), one
  `transcript_log::Record` per line, tagged by `t` in snake case, plus the
  optional canonical line stamp (`seq`, `at_ms`). Written by `TranscriptLog`:
  owner-only (`owner_only_options`, directory through `create_dir_owner_only`);
  a line lands whole or is rolled back with `set_len`, and a file that already
  ends mid-line (`ends_mid_line`) gets a leading newline so the fragment stays
  one bad line; streamed deltas coalesce per kind (and per tool id for output)
  up to `COALESCE_BYTES`, flushed at boundaries, at a turn end and on `Drop`. A
  line already `COALESCE_AGE` old takes no more: the next record flushes it, so
  a delta after a silence has a line of its own. There is no timer: the last
  deltas before a silence reach the disk with the next record or flush, or on
  `Drop`. Readers split on bytes, decode lossily and skip lines that do not
  parse (`fold_lines`), so one torn line never truncates a resume. The main
  agent's log is opened with `TranscriptLog::append` (stable across resumes); a
  sub-agent's with `TranscriptLog::create` (exclusive: a taken id is
  `AlreadyExists`, also when only its `.zst` exists). `append` scans the
  existing lines (`max_line_seq`) for the highest persisted `seq`, exposed by
  `TranscriptLog::highest_seq`, so a reopened log seeds its agent's
  `StampSource` above it. A tool payload past `TOOL_PAYLOAD_LINE_MAX_BYTES` (32
  KiB) is written as its record plus continuation lines
  (`tool_start_continuation` / `tool_end_continuation`), each a bounded piece on
  a line of its own with no canonical stamp — the head line carries the record's
  — all in the one write; `fold_lines` and `read_records` rejoin them onto the
  record they continue, so the whole payload reads back, and a torn or headless
  continuation costs only that piece.
- **Event lines carry canonical `(seq, at_ms)`** (`Line::stamped`), the stamp
  the agent's `StampSource` gave the event when it was produced; a coalesced
  line carries its first delta's stamp. It is wall-clock time, so it can step
  back when the clock is set. `TranscriptLog::write_framing` writes framing
  lines (`Start`, `Error`, `End`, `Cost`) with neither `seq` nor `at_ms`; their
  own `ts` says when the agent acted. Legacy lines may carry `at_ms` alone or
  neither; `fold_lines` stamps a line only when both `seq` and `at_ms` are
  present (epoch `0` and negative pre-epoch values included), so legacy files
  fold unstamped with no thinking duration. A continued agent (resumed,
  attached, restored sub-agent, or a forked session's reopened log) seeds its
  `StampSource` above the log's highest persisted `seq`
  (`StampSource::seed_above`), so new events never reuse a persisted key;
  `Session::fork` copies the stamped transcript.
- **`Start`, `Error` and `End` also carry `ts`** (unix seconds; `0` means
  absent), the agent's own activity. The sub-agent sweep takes a run's age from
  it (`inspect_transcript_retention`); a legacy transcript written before `ts`
  existed ages by its sibling snapshot's `updated`, falling back to its own
  mtime when the snapshot is missing, unreadable or carries no usable `updated`
  (`subagent_transcript_age_ts`), so the compress/purge thresholds reach it too.
  A restored sub-agent seeds its stamp source above the log's highest `seq`.
- **Records carry no entry ids or sequence field**, and `Record::Cost` carries
  the session total. The sequence and time live on the line beside the record:
  entries opened by stamped lines carry their `seq`, `first_at_ms` and wire
  `time`, and a thought's `took_ms` comes from the next stamped event's `at_ms`;
  legacy lines without a stamp fold with neither.
- **A message record says which attachments it carried** (2027-01-02):
  `Record::Steered` and a prompt's `Record::Start` carry an optional
  `attachments` list of `hrdr_transcript::AttachmentRef` (re-exported as
  `hrdr_agent::AttachmentRef`) — `filename`, `media_type`, `len`, `sha256`, the
  four fields the snapshot's `attachments` list uses and the shape the hub wire
  will carry ([hub-tui-parity](plan/hub-tui-parity.md) Slices 15a–15c), never
  bytes and never a path; the blobs live in `blobs/`. An empty list writes no
  key, so a plain message is the line every earlier build wrote, and a record
  without the field folds exactly as before, with no references. The fold
  carries a message record's references onto the `Entry` its record opened
  (`Entry.attachments`, the same optional shape, absent when empty), so a
  restored transcript says which attachments a user turn had. Nothing writes the
  references yet: a TUI prompt records its attachments in the snapshot's
  `attachments` list, and filling the record field belongs with
  [hub-tui-parity](plan/hub-tui-parity.md) Slices 15a–15c.
- **Tail-first reads** (`read_transcript_tail`) scan backward in
  `REVERSE_READ_CHUNK_BYTES` chunks for `Record::Steered` user-turn boundaries
  (`Record::Start` remains sub-agent run framing), fold the newest
  `DEFAULT_TAIL_RESUME_TURNS` turns, and hand the skipped prefix back as a byte
  offset (`BackfillSpec { path, end_offset }`, `read_transcript_prefix`); the
  last `cost` line is found backward too, bounded by `LAST_COST_SCAN_BYTES`
  (`last_cost_before`). Tail reads work on plaintext only: a `.jsonl.zst` folds
  whole.
- **Compression:** retention zstd-compresses (level 3, atomic) an idle
  `<id>.json` and `<id>.jsonl` to `<…>.zst`; readers resolve plaintext first,
  then `.zst` (`resolve_transcript_path`), and `TranscriptLog::append`
  decompresses a `.jsonl.zst` back into place before appending. The session
  sweep re-reads a session's own snapshot before acting on it and leaves one the
  reader refuses untouched rather than ageing it from mtime — so a session's own
  snapshot an old persisted spelling breaks is never compressed or purged until
  that spelling loads again (one reason `MessageOrigin`'s removed `Steering` and
  `BackgroundResult` names carry aliases). A sub-agent's sibling snapshot gets
  no such re-read: the sweep takes only its `updated`, so an old spelling there
  does not stop the aging, and the purge removes the snapshot with its
  transcript. The sweep visits the directories directly under the root, not the
  root itself: the legacy flat layout (snapshots at the root, `subagents/`
  directly under it) is not swept.
- **Declined retention options (owner, 2027-01-01):** compressing the old
  ts-less sub-agent transcripts instead of purging them (zstd ~4x, keeps
  everything, ~547 MiB freed against ~726 MiB), and a
  `retention_purge_named_sessions = true` switch that would also delete
  user-named sessions past the purge threshold (424 MiB of named history). The
  sweep ages and purges them instead, thresholds at their defaults.
- **Sub-agents:** `<cwd-slug>/subagents/<sanitize_name(session-id)>/`
  (`SessionStore::subagent_dir`), one `<NNN-label>.jsonl` per run
  (`child_transcript_id`: a zero-padded id from the session counter plus a slug
  of the label, capped at 32 chars) and an optional settled snapshot
  `<NNN-label>.json` beside it. The parent points at each run with a
  `PersistedSubagentRun` whose locations are **session-relative**
  (`SessionRelativePath`, `/`-separated components, validated on read as well as
  on write): `transcript_dir` is relative to the owning session's directory
  (`subagents/<sanitize_name(session-id)>`) and `cwd` is relative to the
  session's stored `SessionState.cwd` (empty for the session's own tree, which
  stays a machine path itself). The containment check is a `Path::strip_prefix`
  over components, run on both sides reduced to their comparable spelling: on
  Windows a base `std::fs::canonicalize` spelled `\\?\C:\…` and a child spelled
  `C:\…` name one directory, so the verbatim prefix is dropped from both
  (`plain_verbatim_spelling` in `crates/hrdr-agent/src/session/relative.rs`,
  with `\\?\UNC\server\share` reading as `\\server\share`) and a verbatim path
  with no plain spelling, or one that is not UTF-8, is compared as written. A
  run's transcript and snapshot resolve from `transcript_dir`/`transcript_stem`
  through the session directory the file is read in, so another store root — the
  hub's per-node `--state-dir`
  ([transcript-core.md](transcript-core.md#hub-state-directory)) — reads the
  same tree; `PersistedSubagentRun::{resolve_transcript,load}` take that session
  directory. A record with an absolute path, `..`, a drive prefix or a `\` in a
  component is refused, as is a `transcript_stem` that is not one writer-minted
  `NNN-<slug>` file name. A run recorded against a folder the session later left
  with `/cwd` no longer resolves and its restore fails closed. No migration
  before 1.0.
- **A run's state file** (`<NNN-label>.json`, `RunSnapshot`) is written at each
  settle and holds the history, system prompt included, TODOs, goal, ACP
  binding, profile name, and under `run` (`RunState`) the effort, sampling
  settings, max steps, context window, persona prompt, `prompt_cache_key` and
  its cache split, gateway session id and refused request parameters. Model and
  endpoint are read from the agent, so a `/model` is in the file from the next
  settle on, not before. No credential or header is saved, and no private folder
  of a jailed run: sandbox, tools and credentials always come from the parent,
  whatever the file says. A save that fails, including a state over
  `MAX_SESSION_FILE_BYTES`, leaves any older file in place and puts a notice on
  the run and in the log. A file without `run` still rebuilds, on the record's
  model.
- **A rebuild says which process it is in** (`Reload`), through
  `Agent::rebuild_run` and `ready_run`.
  - **The same process** sends the request the run would have sent: the saved
    system prompt and cache split go back verbatim, with the saved context
    window, and a jailed run gets back the private folders its caller held in
    memory. This is how an unloaded run comes back
    ([agents.md](agents.md#unloading-a-finished-run)).
  - **A new process** (`restore_subagent_run`, which also refuses past the
    retention window and on a compressed transcript) rebuilds the system prompt
    from the saved persona and settings, since the sandbox, folders and project
    files may differ: a run resumed into a jail gets none of the project's
    instructions. The window is what the config and catalog say of the model
    now, else the saved one.
  - Both take the saved history, TODOs, goal, ACP binding, model, effort,
    temperature, sampling, refused parameters, cache key, gateway session id and
    max steps. Tool definitions, commands and skills are discovered again.
    Bookkeeping that only steers later turns starts over: the verification
    ledger, TODO ageing, the compaction memory nudge, a failed compaction and
    the cache-expiry clock.
- **Beside them**, in the same per-cwd directory: `.{id}.open.lock` open-locks
  (`acquire_open_lock`), `.{id}.lock` id reservations, and the content-addressed
  attachment store `blobs/` (`blob_dir_in`).

## Rebirth continuation and startup resume

- **The continuation marker is one-shot.** `SessionState.continuation` is a
  serde-defaulted `Option<String>` holding the `rebirth` tool's note: it is
  `None` by default so older files load and normal saves write no key; the TUI
  sets it before `save_on_graceful_exit`, and that write carries it with
  `clean_shutdown: true`. `SessionState::restored()` consumes it on adoption so
  it cannot survive into the resumed process, and the explicit rebirth resume
  persists the cleared state before the continuation turn runs, so a second
  resume cannot replay it.
- **Explicit startup target.** The relaunch (`apps/hrdr/src/relaunch.rs`, called
  from `main.rs`) sets the internal `HRDR_REBIRTH_SESSION=<id>` variable on the
  exec'd process (Unix `exec` in place; Windows and other non-Unix platforms
  refuse with a clear unsupported message — see [tui.md](tui.md#rebirth)).
  `main.rs` reads and strips it at the top of `main` before the Tokio runtime is
  built (single-threaded startup), and passes the target into `hrdr_tui::run`,
  which resumes that exact session id with `App::resume_rebirth_session`
  (`list_sessions` + `Session::open_path`, taking the open-lock). A missing,
  unreadable or busy id fails loudly and never falls back to a fresh or latest
  session. The resumed process shows a visible notice carrying its
  `current_exe()` and crate version, and submits the continuation note through
  the ordinary startup-command path with the original TUI startup command
  ignored.
- **TUI side.** Hook attachment, preconditions, the graceful exit, the
  `RunOutcome` and platform preflight are described in [tui.md](tui.md#rebirth),
  which also owns the resolve-and-exec relaunch; a failed `exec` reports the
  error and exits nonzero rather than claiming a restart.

## Headless runs

`hrdr run` is for one-off tasks: each run starts a fresh session and has no flag
to continue an earlier one (`run_headless` in `apps/hrdr/src/headless.rs`).
Decided by the owner, 2026-12-21: multi-turn session management for scripts and
other harnesses belongs to `hrdr acp` (ACP's `session/new`, `session/load` and
`session/prompt`), not to a `--resume` flag on `hrdr run`.

Each run ends with one class, as an exit status and on the `--json` stream
(`run_exit` in `apps/hrdr/src/run_exit.rs`), also shown by `hrdr run --help`
(`run_exit_help` in `apps/hrdr/src/run_exit.rs`):

| Code | Meaning                                                                                                                                                  | `--json`                   |
| ---- | -------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------- |
| 0    | success                                                                                                                                                  | `done.reason: "completed"` |
| 1    | a `user_prompt` hook blocked the prompt                                                                                                                  | `error.kind: "other"`      |
| 2    | argument parsing error, printed by clap; no JSON event                                                                                                   | —                          |
| 3    | tool-round limit reached (`--max-steps`)                                                                                                                 | `done.reason: "max_steps"` |
| 4    | cost cap reached (`max_cost`)                                                                                                                            | `error.kind: "max_cost"`   |
| 5    | provider/model error (model, request, auth) and any other failure during the run                                                                         | `error.kind: "provider"`   |
| 6    | config or usage error, including `hrdr run` refusing an untrusted working directory and a cost cap that cannot be enforced because the model is unpriced | `error.kind: "config"`     |

A run ended by SIGINT, SIGTERM or SIGHUP, or by Ctrl+C or a console close on
Windows, ends by the signal, without a closing event.

A run loses no output to the bound on its host's event log: it is the only
reader, so the log drops nothing it has not read
(`SessionHandle::keep_unread_events`). The agent is never held back, which could
deadlock against tools and asks, so while stdout stalls the log grows by what is
still to be printed.

On `--json`, the run's opening input is `{"type":"prompt","text":…}`; later
queued input stays `{"type":"steer","text":…}`. Canonical event lines (`prompt`,
`steer`, `text`, `reasoning`, `tool_start`, `tool_output`, `tool_end`, `notice`,
`peer`, `peer_relayed`) carry the producer's per-agent `seq` and `at_ms`,
strictly increasing within the turn stream, with `peer_relayed` carrying its
acceptance-time stamp when it is drained later; host startup `notice`s (MCP
status, jail notices, `session_start` hook notes) are canonical records stamped
the same way. `usage`, `history`, `todo`, prompt-preparation and heartbeat
`notice`, `done` and `error` carry neither. Every failure from the run,
including one before the turn starts (an unknown provider, a bad config file)
and a `user_prompt` hook block, emits an `error` event with its `kind` —
argument parsing errors are clap's own (code 2) and print no event — and a
step-limited turn still emits `done` with `reason: "max_steps"`. The cost-cap
message is emitted once, formatted with the status line's cost formatter
(`fmt_cost`). After a turn ends, `hrdr run` waits while active sub-agent work or
any background row still `Running` that reports by itself — of any kind, `Task`
rows included (a sub-agent waiting for a slot has no running registry entry),
except one with a repeating watch (`BackgroundTask::repeat` is `Some`, a `shell`
repeating watch or a native `nurture` watch) — remains, and gives owed reports
another turn (`drain_background` folds every owed report into that one turn)
before exiting; detached tool-call (`Tool`) rows are included in that row check
defensively even though only a TUI interrupt creates them. `--max-steps` counts
per turn, so after a step-limited turn `hrdr run` still waits for running work
and gives owed reports their turn, then exits `3`. The cost cap is checked
before each model call (`budget_preflight`) as before, so a run that crosses
`max_cost` also waits and gives owed reports their turn, and the next model call
is then refused with exit `4`. There is no limit on follow-up turns: a model
that starts new commands in a report turn is working, as with sub-agents, and
`--max-cost` bounds it (`repeat` stays refused because it reports for ever
without the model doing anything). While that wait is open it emits a `notice`
event every 30 s naming the elapsed wait and the active work (`[waiting …]` on
stderr in default mode; suppressed by `--quiet` without `--json`).

## Session ids

- **One counter names everything the model or the user refers to** (owner
  decision 2026-12-20). Todos, background `shell` commands, detached tool calls
  and every agent's `task#N` / pane key mint from one `SessionIds` counter,
  owned by the session's `AgentRegistry` and shared by its sub-agents, so an id
  argument names exactly one thing. The session file stores the counter's
  high-water mark (`last_id`), and a resume seeds it above every persisted id of
  every kind. A bare `ToolContext::new` gets a counter of its own: the fallback
  for tests and tools driven outside a session, unique within that context only.
- **Why:** three process-global counters plus per-list numbering let ids collide
  across kinds and across a resume. In one session an `agent_cancel` aimed at a
  new process's background shell stamped `finished_at` on a persisted sub-agent
  run from the previous process that carried the same number.
- **One parser for every id argument:** `N`, `"N"`, `"#N"` and `"task#N"`
  through `hrdr_tools::parse_id` / `id_arg` (see [tools.md](tools.md), "Argument
  tolerance").
- **Out of scope:** identities nothing outside the code refers to — transcript
  `EntryId` (deliberately not persisted), render-cache ids, temp and spool
  sequences, nonces.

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

**`store_lock` staleness tests backdate the timestamp**
(`SMALL_FILE_STALE_LOCK_AGE_SECS + 60`), while `child_process_holds_the_lock` is
the `#[ignore]`d real child process the cross-process tests start; they run on
every platform including the liveness probe. Decided 2026-12-23: accept the
backdated coverage; a test that waits out a real minute per run is declined.

## Accounting

**Cache counters start at zero on a resume.** `AgentUsage`'s three new fields
are `#[serde(default)]`, so a resumed session's rate describes only the calls
made since the resume — while `tokens_in`/`tokens_out`/`cost_usd` carry forward.
Deliberate rather than overlooked: reconstructing them would need per-call cache
history, which nothing stores. Worth revisiting only if the split reads as a bug
in practice.

**An agent's own cost starts at zero on a resume of an older session.**
`AgentUsage::own_cost_usd` / `own_cost_partial` (each agent's own spend, beside
the session-wide `cost_usd`) are `#[serde(default)]` too, so a session saved
before they existed resumes with every agent's own cost at zero and counts on
from there, while the session's `cost_usd` carries forward. A session saved
since carries them forward like the token counts.

**The session's cost total is in its transcript as well as its snapshot.** The
`.json` holds `usage` as of its last save; the session's own `<id>.jsonl` gets a
`cost` line (`transcript_log::Record::Cost`, holding a `TranscriptCost`: whole
`cost_micro_usd`, an integer so it survives a JSON round trip exactly, and
`cost_partial` when the total is a floor) each time a model call by any agent in
the session changes the total (`AgentRegistry::record`), plus a checkpoint line
right after every `Record::Steered` turn boundary on the session's own agent, so
a tail-first resume's newest turns hold a recent total. The line holds the
shared counter as read under the transcript writer's lock, so lines land in
counter order and the last one is the total. A resume (`Session::load_path`)
raises the snapshot's total to the last line's and sets the floor mark if either
has it (`transcript_log::apply_to`), so a process that died between saves
resumes with the spend it made since, and a torn final line — skipped on read —
cannot lower a total the snapshot already holds; a tail-first load takes the
last line in its folded tail, and when the tail has none, scans back only
`LAST_COST_SCAN_BYTES` from the prefix end (`last_cost_before`), ignoring a line
cut by that bound. Sub-agent transcripts carry no `cost` line; a run's figures
are in its own snapshot.

**A resume seeds the session's spend before attaching its transcript.**
`App::adopt_state_inner` sets the shared counter and floor mark
(`AgentRegistry::seed_session_spend`) to the adopted session's figures before
the adopted `.jsonl` attaches, so no `cost` line in the adopted transcript can
carry the left session's total or floor mark. A background sub-agent still
running from the session left does charge the adopted one, through the shared
counter: [agent-seam](plan/agent-seam.md) slice 4.3 fixes that.

**A resume hands its state to the agent even when the agent lock is busy.**
`App::adopt_state_inner` and `apply_session` do not skip on a busy lock: they
queue work on the `AgentHandle` (`crates/hrdr-agent/src/agent_handle.rs`), an
ordered queue every lock acquirer drains before using the agent: turn,
compaction, save, model switch or clear. Conversation-scoped work dies when a
resume supersedes it: the resume's `AgentHandover` (messages, ACP session
binding, session id, and the session's spent total with its partial flag),
hidden notes, a `!command`'s note and an ACP mode set. `/new` clears the
conversation and its notes and keeps the picked model; only a resume supersedes
a model switch. Process-scoped work (the working directory, temperature, effort,
config reload) stays in the user's order across both, and a handover's cwd
survives a newer resume that brings none of its own. A newer resume replaces the
pending handover; a pending `/new` clear stays ahead of a handover queued after
it. A queued `/cwd` set and its report are dropped when a newer cwd (a `/cwd` or
a resume's own) supersedes them, so no stale `cwd →` toast lands. The handover
restores the resumed spend only when that clear actually ran before it, never
over what was charged between the resume and the drain. Asynchronous work that
holds the lock across an await (a model switch waiting to confirm its identity,
compact or probe) reads the handle's switch generation, bumped by a resume only,
and gives up when it has moved — before adopting the new identity or reporting
its `Identity` and compaction report. A switch that is given up posts a refused
completion naming the identity the agent stayed on, so the chrome is put back on
what the agent is actually running; a pick the user made says it was cancelled,
a resume's own switch gives up silently. A resume onto the identity the agent
already runs on is a no-op switch only when its context window is already known;
otherwise it probes and derives one. A resume's own switch addresses the
session's main agent and its pane, not whichever pane is on screen: a focused
sub-agent keeps its own model and history, and a view-only pane does not read as
an unusable provider. A resume's switch also skips the busy refusal a user pick
gets and queues on the handle instead. A `/new` while a switch compacts keeps
the picked identity but drops the old conversation's report and usage events.
`autosave_checked` reads the agent only through a successful lock, so an exit
while the handover is still pending never writes the unhanded short history over
the resumed file. `/resume` from the picker refuses on the same condition as the
typed command (a running turn or a compaction — a switch's own compaction sets
the same flag through `CompactingGuard` in `compact()`), and the switch
generation check above still keeps a resume accepted before that flag was set
safe. This keeps a launch auto-resume, `/resume`, a fork or a hub resume correct
while an MCP server is still holding the lock at startup.

**A settled sub-agent run is stamped when it settles.**
`AgentRegistry::continue_or_finish` stamps the run's persisted
`PersistedSubagentRun::finished_at` with the settle time as the run starts its
retention wait, and `reopen_retained` clears it when a prompt reopens the run. A
process that exits during the wait leaves a record that says when the run
settled, so a resume counts the window from then; a record with no time is a run
that was still working, which a resume treats as settled at the resume.

## Naming

- **The initial session name is not model-generated.** It is the working
  directory's basename by default, or the first user turn under
  `session_naming = "msg"`; `session_rename` is the only model-controlled naming
  path. Generating the initial name with a separate model request was considered
  and is not built; if it is wanted, it can reuse the same tool after the first
  turn.
- **A fork starts auto-named** (owner, 2026-12-21). `Session::fork` names the
  copy `<name> (fork)` and clears `named_by_user`, so the fork does not inherit
  the source's pin and `session_rename` can rename it. A non-blank explicit name
  passed to `SessionService::fork` pins the fork (`named_by_user = true`).

### Session naming

A session you have not named with `/rename` (or `/new <name>`) is auto-named by
`session_naming`:

```toml
session_naming = "cwd" # default; or "msg"
```

`cwd` names it after the working directory's basename (`~/Projects/my-app` →
`my-app`), so every session in a project reads as the project in the `/resume`
picker. `msg` names it from the first user turn instead, falling back to the
directory name when that turn has no usable text. `$HRDR_SESSION_NAMING` sets it
too; an unknown value is refused (in a config file it is a startup error, as an
environment variable it is a warning that keeps the current setting).

A headless `hrdr run` peer is the exception: it stays named after its prompt for
the run's life, whatever `session_naming` says.
