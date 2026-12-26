# 21 — Full hub ↔ TUI parity

Status: **in progress** — Slice 1 (Svelte 5/Vite PWA migration, embedded build,
service worker, Vitest and Playwright E2E, CI freshness gate) and Slice 2
(sanitized GFM Markdown, per-entry cache, quiet streaming parses, windowed
transcripts, bounded retention and benchmark) shipped 2026-12-20 and are
recorded in [hub.md](../hub.md). Slice 6 is partially implemented (6a-1
view-only child wire/server/client shipped; 6a-2 TUI forwarding and 6a-3 PWA UI
remain, with durable restored child history needing Slices 7/8/9). Remaining
slices and open decisions are below; open owner calls are in
[hub-parity-open-decisions](../backlog/hub-parity-open-decisions.md).

**Re-plan on the seams first (owner, 2026-12-20).** Once the session and
transcript seams are refactored — the shared transcript core with
backend-agnostic storage ([plan 24](24-transcript-core.md)) and the
transport-agnostic agent seam ([plan 28](28-agent-seam.md)) — the hub is one
more client of the same agent interface and transcript core, so most remaining
parity here should come for free: durable history, backfill on connect, every
event kind, sub-agent transcripts and remote commands follow from the seams
rather than from per-event TUI forwarding. No new forwarding-based slice (6a-2
TUI forwarding, the event-kind gaps in Slices 3–5) starts before those plans;
when they land, re-plan this file's remaining slices on top of them and drop
what they made redundant.

The shipped hub work (recorded in [hub.md](../hub.md)) made `hrdr hub`
deployable: collision-free `hub_session_id` identities, fail-closed node
allowlists, hardened HTTP auth, a streaming PWA, protocol v3, replay/gap
handling and graceful shutdown. This plan closes the remaining gap between what
the TUI shows/does and what the hub/PWA can show/do: durable transcript storage,
backfill, complete entry rendering, Markdown, sub-agent transcripts, remote
command execution and the live defects recorded in the backlog
([hub restart or `Reset` duplicates events](../backlog/hub-restart-reset-duplicate-events.md),
[hub transcript not backfilled](../backlog/hub-durable-history.md)).

The tree at this plan’s writing (protocol v3, `HUB_PROTOCOL_VERSION = 3`,
prologue `hrdr-hub-v3`, command domain `hrdr-hub-command-v3`):

- `HubEvent` has `TextDelta`, `ReasoningDelta`, `ToolStart`, `ToolOutput`,
  `ToolEnd`, `Notice`, `StatusUpdate`, `AskPrompt`, `TurnStart`, `TurnEnd`,
  `Usage`. `HubCommand` has `Prompt`, `Steer`, `Cancel`, `AskReply`. Serde uses
  `deny_unknown_fields`, so adding variants or fields is a wire break and needs
  protocol v4.
- `HubServer` keeps a per-session memory-only replay ring (default 500 events /
  8 MiB, `DEFAULT_HUB_REPLAY_CAPACITY`, `DEFAULT_HUB_REPLAY_MAX_BYTES`), evicts
  offline records past `HUB_MAX_OFFLINE_SESSIONS`, mints a new `stream_epoch`
  when a record is created, and has no durable store or history endpoint. The
  client outbox is bounded at 256 events / 4 MiB (`HUB_REPLAY_CAPACITY`,
  `HUB_REPLAY_MAX_BYTES`).
- The TUI’s `App::forward_agent_event_to_hub` maps only `Text`, `Reasoning`,
  `ToolStart`, `ToolOutput`, `ToolEnd`, `Notice` and a reduced `Usage`; it drops
  `History`, `Steered`, `PeerDelivered`, `PeerRelayed`, `TodoUpdated` and
  `TurnDone`, and `Usage` drops `decode_ms`, `cached_prompt_tokens`,
  `cache_creation_tokens`, `reasoning_tokens`, `cost_partial` and `rate_limits`.
  Sub-agent events never reach the hub because only the main `App::apply_event`
  forwards.
- TUI `EntryKind` is `Header`, `User`, `Assistant`,
  `Reasoning { text, took_ms }`, `Tool { id, name, args, result, ok, done }`,
  `System`, `Notice`, `Stats`, `Diff`. The durable TUI transcript is the
  append-only JSONL written by `transcript_log::TranscriptLog` under
  `data_dir("hrdr")/sessions/<cwd-slug>/<session-id>.jsonl`; the displayed
  transcript is pruned to the `scrollback` setting (default 500). The durable
  JSONL only records the agent-event fold (`transcript_log::Record`:
  `AgentEvent` values plus `Start`/`Error`/`End` framing; `Record::as_event`
  folds them through `apply_event`). Frontend display chrome pushed through
  `App::push_entry` — `Header`, `Stats`, `Diff`, welcome/refusal/cancel/error
  notices and similar — is not persisted:
  `autosave_writes_the_state_and_it_loads_back_identically` pins that
  `Header`/`Stats`/`Notice` chrome does not round-trip from the JSONL.
- The hub PWA is a Svelte 5 app built with Vite and npm under
  `crates/hrdr-agent/web/hub/` (Slice 1, 2026-12-20); the checked-in built
  static shell (`dist/index.html`, hashed `dist/assets/*`, `dist/sw.js`,
  manifest and icons) is embedded at compile time by
  `crates/hrdr-agent/src/hub/server/pwa.rs` through `build.rs`/
  `include_str!`/`include_bytes!`. Messages render through `marked` 18.4.2 +
  `DOMPurify` 3.5.1 (Slice 2, 2026-12-20) with per-entry caching, debounced
  streaming parses, windowed mounting and bounded retention; it polls
  `/api/sessions`, renders `tool_start`/`tool_output`/`tool_end` as tool cards
  and reasoning at full height, and is covered by Vitest unit/component tests,
  Playwright headless Chromium E2E, and Rust HTTP route/header/CSP tests.
- TUI `EntryId` is process-local and not serialized; `transcript_log::Record`
  also carries no entry ids. Stable ids for backfill/dedupe therefore have to be
  added, not assumed.

Every slice confirms its findings on the tree before coding and lands with
tests; the coder–reviewer loop and full verification gate apply to each slice.
The open decisions at the end are marked where a slice cannot be finalized
without the owner’s call.

## Slice order

### Slice 3 — Protocol v4: transcript entries, live state and caps

Protocol v3 cannot be extended in place because of `deny_unknown_fields`. Bump
`HUB_PROTOCOL_VERSION` to 4, the Noise prologue to `hrdr-hub-v4` and the command
signing domain to `hrdr-hub-command-v4` (following the v1→v3 clean break
precedent), updating node, hub, PWA and tests in the same slice.

**Early v4 landing (2026-12-20, Slice 6a-1):** the v4 version, Noise prologue
and command signing domain bump landed early with the minimal view-only
child-session wire (`HubChildRegistration`, `ChildRegister`/`ChildRetire`,
`UserMessage`, `HubEventUpload.child_id`). Remaining Slice 3 entry-wire work
will extend v4 (or a later protocol version bump if decided).

- Add canonical transcript-entry/live-state events covering every TUI
  `EntryKind`: header (minimum: session metadata), user, assistant, reasoning
  (text, `took_ms`, reasoning-token/timing metadata), tool (`id`, `name`,
  `args`, `result`, `ok`, `done` plus streaming output), system, notice, stats
  and diff. Give each entry/turn/tool a stable identity and ordering position;
  include the entries produced by `Steered`, `PeerDelivered`, `PeerRelayed`;
  carry `TodoUpdated` as live-state/state snapshots and `TurnDone`/usage as
  live-state/boundary events (not transcript entries), matching Slice 4.
- Classify entry sources in the protocol: **agent-fold entries** (derived from
  `AgentEvent` through `transcript_log::Record` and `apply_event`: user,
  assistant, reasoning, tool, system/notice from Notice/PeerDelivered/
  PeerRelayed/Error) are durable and backfillable from the TUI JSONL; **frontend
  display chrome** (`App::push_entry`: welcome/refusal/cancel/error notices,
  watched-file notices and `Diff`, turn `Stats`, command output added in
  Slice 12) is live-forwarded but not in the TUI JSONL — `Header` is
  reconstructed from session metadata, `Stats` is reconstructed from persisted
  usage/session state where available or carried as a display-only record (the
  session JSONL carries the session's cost total as `cost` records,
  `transcript_log::Record::Cost`), and other display chrome is persisted only in
  the hub store when received live, never fabricated from the JSONL backfill.
  Note for `Reasoning { took_ms }`: live `took_ms` is a local measurement; the
  JSONL stores only its text, so restored blocks carry no recovered duration
  (the existing restored fold uses a placeholder) unless persisted metadata is
  added.
- Extend `Usage`/live state with the dropped fields: `decode_ms`,
  `cached_prompt_tokens`, `cache_creation_tokens`, `reasoning_tokens`,
  `cost_partial` (plus existing prompt/completion/cost fields) and the live
  state the PWA needs (run state, ask prompt, todo list, background/queued state
  where exposed). The live wire's usage/live-state snapshots carry the
  quota-pool snapshot ([usage.md](../usage.md)) as quota/status data, replacing
  the `rate_limits: Option<RateLimits>` field; it is explicitly excluded from
  transcript parity and not persisted as transcript entry content (a live state
  snapshot may expose the latest reported pools). Remote `/usage` (Slice 12)
  renders the shared usage report (`render_usage_page` and
  `render_provider_cards` in `crates/hrdr-agent/src/usage_report.rs`).
- Define caps and large-payload behaviour: current per-field limits
  (`HUB_EVENT_TEXT_MAX_BYTES`, `HUB_EVENT_MAX_BYTES`, `HUB_FRAME_MAX_BYTES`)
  truncate at 16 KiB/256 KiB/2 MiB, which splits tool args/results and long
  transcripts. Allow bounded chunking/continuation for tool/entry content with a
  visible truncated marker when the cap is exceeded, so live and history views
  agree and no poison event wedges reconnect. Add protocol limits/tests for
  oversized fields, chunks and malformed frames.
- Advertise/enforce required capabilities consistently (live stream, history,
  interrupt, ask, attachments if later chosen) and keep command authorization
  server-side.
- Tests: serde round-trip for every entry/event kind and usage field; bounds and
  truncation/chunking tests; v4 handshake/prologue/domain rejection tests; a
  TUI-to-hub-to-SSE test carrying every kind including a large tool result;
  durable vs display-only/reconstructed source classification tests.

**Done when** the v4 wire format round-trips all TUI-visible entries and usage
state without silent field loss, caps/chunking are deterministic, and v3
handshakes fail cleanly with the version error.

**Decided (owner, 2026-12-21; Open decision 8):** the transcript frames are the
canonical transcript records (the `.jsonl` lines), folded by the shared core
([plan 24](24-transcript-core.md)) wherever a renderer runs, with large tool
payloads split into continuation records rather than truncated per field. That
replaces this slice's canonical-entry events and per-field chunking; the slice
is re-planned on it with plan 24.

### Slice 4 — TUI transcript mirror: all sources, stable ids, coalescing

Replace the lossy `forward_agent_event_to_hub` match with a mirror of the TUI’s
transcript, keeping the two entry sources distinct rather than treating every
displayed `EntryKind` as durable:

- **Agent-event fold (durable):** records defined by `transcript_log::Record`
  (`AgentEvent` values plus `Start`/`Error`/`End` framing) folded by
  `apply_event` — `Text` (assistant), `Reasoning` (text; `took_ms` is an
  `EntryKind::Reasoning` metadata field computed by the TUI reducer, not an
  `AgentEvent` drop), `ToolStart`/`ToolOutput`/`ToolEnd`, and entries from
  `Notice`, `PeerDelivered`, `PeerRelayed`, `Steered`. Forward every
  transcript-bearing event faithfully, including the actual dropped events
  (`Steered`, `PeerDelivered`, `PeerRelayed`), reasoning `took_ms` as entry
  metadata, and the full `Usage`/live-state fields. `History` stays mid-turn
  durability metadata and is not a transcript entry; `TodoUpdated` is live state
  (Slice 3/5), not a transcript entry; `TurnDone` is a boundary signal, not an
  entry. The quota-pool snapshot (replacing `Usage.rate_limits` on the wire) is
  live-state/quota data, not transcript parity or an entry field.
- **Frontend display chrome (not in the TUI JSONL):** entries created through
  `App::push_entry` — `Header`, `Stats`, `Diff`, frontend-originated
  `System`/`Notice` (welcome/config/refusal, cancel, turn errors, compaction,
  watched-file changes) and command output from Slice 12. Forward these live at
  one choke point, tagged with their source/durability per Slice 3.
  `autosave_writes_the_state_and_it_loads_back_identically` remains the parity
  constraint: `Header`/`Stats`/`Notice` chrome is never claimed to round-trip
  from the JSONL. `Header` is reconstructed from session metadata, `Stats` from
  persisted usage/session state where available (otherwise display-only; the
  session cost total is in the JSONL's `cost` records), and other display chrome
  is hub-stored only when received live.
- **Stable identity:** assign stable ids to agent-fold entries when created and
  persist/derive them through the durable transcript log (extend record/entry
  metadata or use a deterministic session/turn/ordinal identity — never the
  process-local `EntryId` or the 500-entry display window). Frontend chrome gets
  a stable session-scoped id at `push_entry` (synthetic metadata key for
  `Header`, turn-boundary key for `Stats`, creation id for `Diff`/notices/
  command output). Backfill only replays durable agent-fold ids; display-only
  entries are idempotent if re-sent live and never fabricated from the JSONL.
- Coalesce streamed deltas (reasoning/text/tool output) before the outbox under
  a bounded flush policy while preserving final content and ordering; handle
  outbox overflow/backpressure explicitly through chunking/truncation metadata
  rather than silently dropping a start or end. Ensure reconnect drains the
  outbox and rejoins live events without gaps or duplicate application (hub-side
  producer dedupe + entry ids).
- Tests: unit mapping tests asserting every agent-fold `AgentEvent` variant is
  handled deliberately (no catch-all drop) and separately that each frontend
  `push_entry` chrome kind is forwarded live with source/durability tags;
  coalescing preserves concatenated content and final `took_ms`/tool state;
  outbox overflow produces a visible truncated/continuation marker; e2e
  TUI→hub→SSE covers agent-fold entries (user, assistant, reasoning, tool,
  system/peer, notice) and live display chrome (header, stats, diff, frontend
  notice) while confirming JSONL round-trip still excludes chrome; backfill
  tests assert durable fold restoration and no fabricated display chrome.

**Done when** every transcript-bearing agent event and every frontend
display-chrome entry has an explicit live forwarding path tagged by source and
durability with a stable id; the durable JSONL remains agent-fold only; live
streaming/reconnect loses and duplicates nothing; and backfill never claims to
restore display-only chrome.

**Decided (owner, 2026-12-21; Open decision 8):** the mirror forwards the
canonical transcript records the TUI writes, not entries; see Slice 3.

### Slice 5 — TUI live-state snapshots and registration completeness

Registration and `StatusUpdate` publishing for the core transitions is already
shipped; this slice does not re-plan or re-test it. Existing e2e coverage in
`crates/hrdr-tui/src/app/e2e/hub.rs` pins
`hub_hidden_turn_autosave_publishes_real_session_identity_and_turn_end`,
`hub_local_cancel_publishes_idle_status_and_turn_end`,
`hub_metadata_changes_publish_registration_and_status_update_without_duplicates`
(rename/model/provider/cwd),
`hub_clear_new_and_resume_publish_provisional_and_adopted_identity`,
`hub_compaction_publishes_running_then_idle_registration`,
`hub_cancelling_compaction_syncs_idle_without_unmatched_turn_end`,
`hub_quit_and_clear_settle_pending_turn_handle_without_running_flag`,
`hub_resume_to_different_cwd_syncs_new_cwd_without_stale_registration` and
`synchronous_auto_resume_connects_hub_with_resumed_session_immediately`; ask
transitions call `sync_hub_registration` from `crates/hrdr-tui/src/app/ask.rs`.
Keep that coverage green rather than duplicating tests.

- Audit state owners for live state that still has no published snapshot:
  background tasks and `!`/`:!` command state (running/finished, task
  count/ids), queued-prompt state, user-shell cancellation and any other state
  the v4 live-state payload needs beyond the shipped metadata and run-state
  fields. Currently `HubSessionRegistration` carries only session metadata/run
  state/capabilities; background/`!`/queued state is not in the protocol or
  registration yet. Emit snapshots from the state owners (using
  `sync_hub_registration`/the new live-state path) without duplicating an
  unchanged Register/StatusUpdate.
- Ensure session-specific capability accuracy: `build_hub_registration`
  currently advertises `live_stream`, `interrupt` and `ask` unconditionally;
  derive capabilities from what this session actually supports and have the hub
  enforce them per command/route (server-side checks exist for interrupt/ask
  today; extend/check coverage for every advertised capability, including
  history/live-state and command support as v4 adds them).
- This slice publishes the lifecycle/registration snapshot for whatever identity
  is current; hub-side record aliasing/merging/orphan cleanup for provisional
  `new-<pid>` → real id and other identity changes is **Slice 9’s
  responsibility**, not re-implemented here.
- Tests: add coverage only for the remaining gaps — background/`!` command and
  queued-state publication (live + reconnect snapshots), capability accuracy and
  server-side enforcement per capability/command, and any unaudited state
  transition found by the audit. Existing registration/identity/compaction/
  resume tests stay as the regression base.

**Done when** the remaining background/`!`/queued live state and accurate
capabilities are published and enforced, existing registration snapshots and
tests remain green, and the only identity-change work left is Slice 9’s
alias/merge (tracked explicitly there).

**Open decision:** identity-change alias/merge/orphan policy is Open decision 3
and is owned by Slice 9 (which depends on Slice 5’s snapshot correctness); the
new live-state field shape also depends on the Slice 3/Open decision 8 wire
shape.

### Slice 6 — Sub-agent transcripts and identity

**Status: partially implemented / not done (2026-12-20).** Owner decision 4
resolved 2026-12-20: minimal live **view-only** child sessions now, with no
prompt/cancel and with restored/finished durable child history deferred to
Slices 7/8/9. The implementation is split:

- **6a-1 (landed 2026-12-20):** protocol v4 minimal child wire
  (`HubChildRegistration`, `ChildRegister`/`ChildRetire`, `UserMessage`,
  `HubEventUpload.child_id`), hub server child records (derived `hc_<hex>` ids,
  inherited metadata, view-only capabilities, own epoch/replay/stream, child
  caps, parent cursor sharing, view-only 403 command routes, offline/takeover/
  switch/eviction propagation, optional summary fields), and hub client
  `register_child`/`retire_child`/`send_child_event` with reconnect ordering,
  session-switch clearing and shared outbox bounds. Tested in
  `crates/hrdr-agent/src/hub/{protocol,server,client}.rs`; README/changelog
  updated. The v4 bump landed under 6a-1 ahead of Slice 3's full entry wire.
- **6a-2 (pending):** TUI forwarding of sub-agent registration/events/retire to
  the hub.
- **6a-3 (pending):** PWA sub-agent transcript/child selector UI.

Full Slice 6 remains open: restored/finished durable child history and backfill
still require Slices 7/8/9.

Sub-agent events are recorded on their own registry/pane transcripts but never
forwarded to the hub today.

- Model sub-agents as child transcripts under their owning hub session (for
  example an `agent_key`/child `hub_session_id` with a parent pointer and
  display label, stable across restore via the persisted run identity and
  transcript stem). Include sub-agent entries and live state in the protocol and
  durable store.
- Forward sub-agent events from where the registry records them, not only from
  the main `App::apply_event`, including restored/finished retained runs and
  their durable transcripts; preserve parent/child ownership and retention.
- Expose sub-agent sessions/transcripts in `/api/sessions` (or a child list on
  the parent), history and SSE; PWA displays sub-agent transcripts and state
  (pane/sub-agent selector) without mixing them into the main transcript.
- Tests: delegated sub-agent events reach the hub and PWA child view; restored
  finished sub-agent history backfills; released/evicted runs follow retention;
  sibling/main transcripts do not leak into each other; authorization and
  capability checks for child routes.

**Done when** every sub-agent transcript is readable through the hub with stable
identity, parent linkage and retention, and appears in the PWA alongside the
main transcript.

**Open decisions:** remote prompt/cancel control of sub-agents is deferred (Open
decision 4 resolved 2026-12-20 as view-only); restored/finished child history
and backfill remain in Slices 7/8/9.

### Slice 7 — Durable hub store (`hrdr hub --state-dir`)

The hub must retain transcripts when the PWA was closed and across hub restarts.

- Add explicit hub state storage configured by `--state-dir` (and the
  environment/config key chosen per naming rules, e.g. `HRDR_HUB_STATE_DIR`),
  with validated paths, owner-only permissions where the platform supports them
  (state the Windows coverage gap if ACLs are not implemented), and a documented
  default location. Wire it through `HubServerConfig` and the CLI.
- Persist accepted canonical entries/revisions and session metadata per hub
  session in an append-only, line-atomic format (JSONL matches the project’s
  `transcript_log` pattern; alternatively a database if chosen below). Use
  atomic create/update and crash-safe append; tolerate torn trailing lines and
  skip/repair damaged records instead of losing the whole file. Persist stream
  identity/epoch semantics so history and cursors survive a restart without
  duplicating already-shown entries.
- Load persisted sessions on startup (lists and history available before/without
  a node reconnecting), retain bounded offline sessions beyond the current
  in-memory eviction, and enforce retention bounds (entries/bytes/age/sessions)
  with visible cleanup and metrics. Never persist secrets or raw credentials;
  keep logs/access logs free of prompt/tool content where they are today.
- Bound memory and disk: store/load lazily or page, cap per-session/per-hub
  storage, handle concurrent ingest/history reads, and do not let a failing disk
  take down live streaming (report/surface storage errors).
- Tests: hub restart preserves list/history and resumes SSE without duplicate
  replay; closed-PWA then reopen reads history; torn/corrupt line recovery;
  retention eviction and bounds; concurrent writers/readers; invalid/read-only
  state dir; CLI parse/validation and permissions.

**Done when** transcripts survive hub restart and closed UIs, storage is
durable, bounded, crash-tolerant and tested, and `hrdr hub` has a documented
state dir. **Decided (owner, 2026-12-21):** the store is the TUI's own session
tree and files per node, `<state-dir>/nodes/<node-fingerprint>/sessions/…`, with
hub-only state under `<state-dir>/hub/`, written through the shared storage seam
([plan 24](24-transcript-core.md) Slice 5), which replaces this slice's
canonical-entry log. **Open decision:** the default root and exact
bounds/retention (see Open decisions).

### Slice 8 — History/state HTTP API and durable SSE catch-up

- Add authenticated, bounded HTTP APIs over the durable store and live registry:
  session list metadata (including persisted/offline/child sessions),
  per-session state snapshot (run state, ask prompt, todo list, usage/limits as
  available), and paginated/cursor-paginated transcript history with stable
  entry ids, ordering and dedupe. Define request/response validation, caps,
  error codes and auth checks consistent with existing routes.
- Make SSE catch-up durable and idempotent: cursors/last-event IDs address the
  durable log, a hub restart no longer replays already-delivered entries as new
  ones, gap/reset controls are explicit, and clients can resume from history.
  Document/implement offline and unknown-session semantics for non-PWA clients
  (unknown session 404; offline command 409; open streams receive an explicit
  online/offline transition or documented close/retry signal) instead of relying
  only on the PWA’s local handling.
- Add session-list/state push (a hub-wide SSE stream or equivalent) so
  additions/metadata/online-offline changes no longer depend on the 4-second
  poll; keep polling as a fallback/degraded path.
- Tests: pagination/cursor boundaries, auth failures, unknown/offline sessions,
  restart catch-up with no duplicates, concurrent subscribe-during-write,
  session-list push transitions, response caps and truncation markers.

**Done when** history/state/list APIs are durable and documented, SSE resumes
without duplicates across restarts, offline/non-PWA semantics are explicit and
tested, and the PWA can read history and receive list updates without polling as
its primary mechanism.

**Open decisions:** session-list/state streams and offline streaming semantics
(the rest of Open decision 8).

### Slice 9 — TUI backfill on connect/reconnect, idempotent and ordered

Backfill restores only what the TUI durably has — the agent-fold transcript in
the append-only JSONL (`transcript_log::Record`) — with stable ids and order.
Frontend display chrome is not in that JSONL: `Header` is reconstructed from
session metadata, `Stats` from persisted usage/session state where available,
and `Diff`/frontend notices/command output cannot be recreated from TUI history
(never fabricate them). Display-only entries are retained in the hub store when
received live; a fresh hub connecting to a TUI with existing history receives
durable fold entries plus reconstructible header/stats, while pre-existing
display chrome is absent just as it is after a TUI restart.

- On connect and every reconnect, reconcile the TUI’s durable agent-fold
  transcript with the hub’s stored history using stable entry ids/sequence
  positions: backfill missing prior entries in bounded chunks, and merge without
  duplicating live events that raced the snapshot. Preserve exact ordering and
  final entry state (reasoning text, tool args/result/ok, notice/peer entries).
  Display-only entries already held by the hub store are preserved and deduped
  by their live ids; never emit them from JSONL fold.
- Handle provisional `new-<pid>` → real session id and resume/fork identity
  changes here (depends on Slice 5’s registration snapshots): apply the owner’s
  alias/merge policy so the hub does not end up with two transcripts, an orphan
  provisional record, or lost entries; define which side is fresher and what
  happens to hub-only display chrome across the merge (Open decision 3).
- Carry the session's cost into the hub's history: the JSONL's last `cost`
  record (`transcript_log::Record::Cost`, the session total in micro-dollars and
  its floor mark, `transcript_log::TranscriptCost`) is the total, so a history
  read after a hub restart shows what the session cost, `≥ $X` when it is a
  floor, and rebuilt `Stats` take their cost from it. Test: a hub restarted
  after a priced session shows that session's cost from history.
- Do not send the whole transcript as one frame; respect caps with chunked
  backfill and bounded outbox/retry. Backfill must be idempotent under repeated
  reconnects and hub restarts.
- Tests: TUI with existing durable transcript connects to an empty hub and the
  PWA sees the agent-fold entries plus reconstructed header/stats, with no
  fabricated Diff/notices; live display chrome after connect is forwarded and
  persisted by the hub store; reconnect after dropped events converges with no
  duplicates/reordering; hub restart then reconnect resumes cleanly; hub-store
  display chrome survives restart without being recreated from JSONL; live
  events during backfill merge correctly; provisional alias/merge per the chosen
  policy; large transcript chunking and cap tests; existing
  `autosave_writes_the_state_and_it_loads_back_identically` remains green.

**Done when** a newly connected or reconnected TUI restores its durable
agent-fold transcript via idempotent, ordered backfill, reconstructs only the
agreed metadata-derived chrome, converges with live events, and applies the
chosen identity alias/merge policy without orphans or duplicates.

**Open decision:** history across identity changes and provisional→real alias/
merge policy (Open decision 3) must be settled before this slice’s identity
tests are finalized; the slice depends on Slice 5’s registration snapshots and
the Slice 3 entry durability classification.

### Slice 10 — PWA history, dedupe, and offline cold read

- Load session list and transcript history from the durable API, paginate older
  history on demand, and merge with live SSE by stable entry identity/revision
  (updates replace/append in order, never duplicate).
- Bound the initially loaded/rendered transcript by a **size budget, not a turn
  count**: render only the newest entries that fit the transcript payload/render
  byte budget (define the exact metric and default in this slice; always include
  the newest entry even when it alone exceeds the budget), then lazy-load older
  entries from durable history when the user scrolls above the loaded
  transcript, preserving the scroll anchor. Cover budget boundaries, oversized
  newest entries, upward-scroll lazy loading and anchor preservation in tests.
- Persist the selected session, cursor, session list and a bounded transcript
  cache locally so a cold PWA opened offline shows what was last seen (not
  blank) and reconnects/resumes cleanly. Define cache invalidation on
  logout/token change/identity change, quota handling and eviction.
- Fix restart/`Reset` duplicate replay: resets clear or reconcile against
  durable history by entry id rather than blindly rendering a full replay over
  existing entries. Preserve offline selection/cursor and show disconnect/
  reconnecting/offline states.
- Explicit UX for offline/unknown-session/offline-command failures (no silent
  prompt loss; commands disabled or refused with clear messages for non-PWA
  clients documented in Slice 8).
- Tests: Node/fake-DOM tests for history merge, duplicate suppression on reset/
  reconnect, cold offline open from cache, cache eviction/logout,
  unknown/offline 404/409 behaviour; service worker still serves only the static
  shell and does not cache authenticated API responses.

**Done when** the PWA reads durable history, loads and renders only the newest
transcript entries within its size budget with lazy upward loading of older
history, survives offline cold open and reconnect/restart without duplicate
entries, and its offline/error behaviour is tested.

**Open decision:** PWA offline cache storage/size/clear policy (see Open
decisions).

### Slice 11 — PWA complete entry rendering, reasoning stats and list push

- Render every Slice 3 entry kind with the Slice 2 Markdown renderer: user,
  assistant, reasoning (text and metadata), tool cards (args, streaming output,
  result, ok/error, expand/collapse or full-height rules), system/peer notices,
  notice, stats, diff (diff coloring), header/session metadata, ask cards. Match
  the TUI’s information for each entry, including tool failures and command
  output.
- **Reasoning stats without text:** show provider-reported `reasoning_tokens`
  when present; for duration, either measure the actual reasoning block
  (`took_ms`/first-to-last reasoning delta) when reasoning deltas exist, or
  present `decode_ms` explicitly as **whole-round generation time** (not
  reasoning duration), or omit duration when the provider reports neither. Never
  silently invent or estimate a value; whether to hide missing stats or show an
  explicit “unavailable” label, and whether stats are per-block, per-turn or
  per-round, is Open decision 5 and must be settled before this slice finalizes.
  Show the result alongside reasoning text when present and for models that
  report reasoning without text (for example Claude).
- Consume the session-list push stream from Slice 8 (polling remains a fallback)
  so session additions, metadata changes and online/offline transitions update
  promptly.
- Tests: per-entry rendering tests for every kind; no-text reasoning stats with
  provider usage and missing-usage cases; list push updates without waiting for
  the poll interval; snapshot/marker tests updated for the Svelte build.

**Done when** the PWA renders every TUI entry kind, reasoning shows
provider-supported stats when text is absent, and session-list updates are
pushed.

**Open decision:** reasoning stats semantics (Open decision 5) must be settled
before this slice finalizes its no-text cases.

### Slice 12 — Remote slash/`!` command execution with captured output and non-interactive forms

`route_hub_prompt` already routes hub prompts through local slash/`!` handling,
but results are currently local toasts/popups or fire-and-forget background
delivery, not captured output visible remotely.

- Execute slash commands and `!`/`:!` shell commands received from the hub
  through the same command semantics, but capture their displayed output/result/
  error as transcript entries/events (and command-ack information) that reach
  the hub/PWA, without touching the local composer, history, or pending
  attachments. Stream `!` output during execution and settle with exit status/
  final output; preserve the model-delivery semantics separately and explicitly
  (do not double-deliver or silently drop output).
- Provide non-interactive forms for commands that would otherwise open a TUI
  modal/picker/editor: accept arguments where practical (for example
  `/model <provider://model|model>`, `/rename <name>`, `/new`, `/clear`,
  `/compact`, `/resume <id>`, `/sessions`, `/usage`, `/export`, `/background`,
  `/mode`, `/acp`, `/remote-control`), and for genuinely interactive-only
  commands return a clear structured refusal/usage error that is acknowledged
  and shown remotely rather than hanging in a local modal. Note `/diff` is not
  currently registered in `SLASH_COMMANDS` or `hrdr_app` dispatch, so it is not
  assumed here; watched-file diff entries are rendering work in Slice 11, and a
  future `/diff` command would need its own registration first.
- Respect the TUI’s queueing rules for commands that touch the model/transcript
  (coordinate with the open backlog item on queuing slash commands; remote
  commands must not bypass it or the local composer’s state).
- Validate and bound all inputs/outputs; return errors from the command as
  failed acks/entries with no false success; preserve the existing
  ack-after-validation-and-execution contract.
- Tests: TUI hub e2e for remote slash command output captured as entries, remote
  `!` streaming output/exit status and cancellation, non-interactive argument
  forms, interactive-only refusal, ack success/error semantics, local editor/
  history untouched, and large output truncation/streaming bounds.

**Done when** remote slash and `!` commands have parity for execution and
visible output, interactive-only commands fail clearly in non-interactive form,
and every accepted/rejected command is acknowledged accurately with tests.

### Slice 13 — Command classification, authorization policy and confirmation

- Classify every command exposed remotely: safe/read-only informational,
  mutating but non-destructive, destructive/session-changing, shell-equivalent
  (`!`/`:!`), and local-only/refused. Publish the classification in one place
  and derive API/PWA handling from it.
- Define and enforce the remote authorization model on the hub (not just the
  TUI): who may connect/read history/send prompts/cancel/run shell commands/
  change models or sessions. At minimum, keep the existing documented
  shell-equivalence of bearer/Tailscale admin control; decide whether read-only
  scopes, per-session permissions, or confirmation are needed (see Open
  decisions). Enforce capabilities and auth server-side before dispatch.
- Add confirmation semantics for destructive/session-changing/shell commands
  (for example explicit confirmation request/ack or a configured policy), with
  clear refusal when confirmation is unavailable; audit-log command kind/result
  without secrets or full prompt/tool content.
- Tests: a policy matrix covering every classified command and capability,
  auth/scoping denials, confirmation accept/deny/timeout, no false ack, audit
  log redaction, and PWA UX for disabled/confirm-required actions.

**Done when** every remote command has an explicit classification and enforced
authorization/confirmation policy, with tests and documented semantics.

**Open decision:** remote auth/permission model and confirmation UX (see Open
decisions).

### Slice 14 — PWA composer and action parity

- Bring the PWA composer/actions to behaviour parity with the TUI’s remote
  surface: multiline input, send/queue behaviour when a turn runs (the hub has
  one prompt route: a prompt to an idle session starts a turn, one to a running
  session is queued for its next round boundary; there is no steer option),
  cancel/stop feedback, ask reply controls and pending-ask state, slash-command
  discoverability/completion or help, `!command` execution feedback, and clear
  offline/unauthorized errors.
- Reflect live state accurately: queued prompts, running/idle/waiting-ask/
  offline status, compacting, model/provider/cwd/name changes, and session-list
  push updates. Keep local UI state consistent when a command is rejected or
  requires confirmation.
- Accessibility/mobile usability where the existing PWA already aims for it
  (touch targets, keyboard submission, focus/scroll preservation, safe-area
  layout).
- Tests: Node/fake-DOM tests for send/queue/cancel/ask/rejection/confirmation,
  live state transitions from pushed events, multiline/keyboard handling,
  offline/unauthorized states, and composer not duplicating/retrying a command.
  Real-browser Playwright E2E coverage uses the headless Chromium gate chosen in
  the resolved browser E2E dependency (`tests/e2e/` and the PWA steps of the
  `linux` CI job).

**Done when** the PWA composer/actions match the remote TUI surface, reflect
live state without polling lag, and have covering tests.

**Resolved:** browser E2E dependency (resolved 2026-12-20; see `docs/hub.md`) —
real-browser Playwright headless-Chromium coverage is required for this slice
via the existing PWA steps of the `linux` CI job.

### Slice 15 — Attachments/images decision and implementation

Decide whether the hub/PWA supports attachments and images end-to-end (see Open
decisions). Plan 18 (`docs/plan/18-images.md`) defines TUI attachment input; the
remote side is not designed yet. **Owner requirement (2026-12-20): when hrdr's
file-attachment support lands (plan 18 or a broader implementation), the hub/PWA
must also support image and document attachments end-to-end — not remain
text-only.**

- If supported: design an authenticated upload/add flow from the PWA, bounded by
  media type and size, stored through the existing content-addressed attachment
  store (never raw bytes in transcript JSON/SSE), metadata on the entry and
  delivery to the model with the same modality/size checks as the TUI. Render
  thumbnails/links/attachment labels in the PWA, and expose them read-only in
  history. Cover upload auth, size/type limits, storage cleanup, resume/restore,
  and transcript rendering. Do not allow the PWA to read arbitrary hub-machine
  filesystem paths.
- If deferred: explicitly scope the hub/PWA as text-only for now, show a clear
  refusal/notice when a prompt would need an attachment, document the limitation
  in `docs/remote-control.md`/`docs/hub.md`, and keep local file paths private.
  Record the decision in the backlog rather than half-implementing uploads.
- Tests follow the chosen path (upload/auth/limits/render/restore tests, or
  refusal/UX/docs tests).

**Done when** the attachment decision is recorded and either the bounded
end-to-end path or the explicit text-only scope is implemented and tested.

**Open decision:** attachments/images support and policy (Open decision 6).

### Slice 16 — Headless `hrdr run` hub client decision (former plan 20 item 8)

Decide whether non-interactive `hrdr run` sessions connect to `hrdr hub` (the
remaining open item in the
[headless hub client decision](../backlog/headless-hub-client-decision.md)).

- Evaluate options: keep TUI-only and document the scope; publish/read-only
  headless registration + live events/history; or full headless hub client with
  command handling (prompt/cancel/ask/slash/`!`) and its own non-interactive
  semantics. Account for headless having no pane UI/composer, how prompts and
  confirmations work, auth/config/install-key handling, lifecycle/exit
  reporting, and whether headless sessions can be shared across machines.
- Record the decision with rationale and trade-offs, close the headless hub
  client decision in the backlog, and if implementation is chosen split it into
  concrete slices with tests; if TUI-only is chosen update the
  docs/changelog/backlog/plan index so the scope is explicit.

**Done when** the headless decision is recorded and the former plan 20 open item
is closed either by shipped implementation or by documented, tested scope.

**Open decision:** headless `hrdr run` hub client scope (Open decision 9).

### Slice 17 — Remaining polish, docs, coverage and closeout

- Resolve remaining UX/API gaps found during slices (for example protocol
  documentation and versioning notes in `docs/hub.md`/`docs/remote-control.md`,
  hub deployment docs for `--state-dir`/TUI/remote commands, error/usage
  messages, metrics, bounded memory/disk cleanup, and any skip/deferred
  findings).
- Extend the approved Playwright headless-browser E2E gate (wired in Slice 1) to
  cover real DOM/service-worker/offline flows against a running hub; keep the
  Node/fake-DOM + Rust integration coverage and state any remaining gap honestly
  in the backlog.
- Verify the full gate on every slice, perform the final review, update the plan
  index (close this plan when done, delete shipped phase detail from
  `docs/plan/` per convention, keep only binding constraints/decisions in the
  backlog), keep `CHANGELOG.md` updated as slices land, and clean up temporary
  files/build output.
- Closeout tests: the complete TUI→hub→PWA flow with a real hub (history,
  backfill, live tool/entry rendering, Markdown, reasoning, remote slash/`!`,
  offline/reconnect, restart/no-duplicate) is exercised by the chosen test
  stack; any remaining gap is a named backlog entry, not an unstated gap.

**Done when** the plan’s parity goals are verified, open decisions are resolved
or recorded, docs/changelog/backlog/plan index are accurate, and plan 21 can be
closed.

**Open decision:** any open decision left unresolved at closeout must be
recorded in the backlog; this slice does not silently decide them.

## Open decisions

Each decision names the slice that needs it; options are recorded with the
trade-off so the owner can answer without re-deriving the research.

1. **Hub durable storage root, format and bounds (Slice 7).** Options: (a) XDG
   data dir default (for example under `data_dir("hrdr")`/hub) with
   `--state-dir`/`HRDR_HUB_STATE_DIR` override, append-only JSONL matching
   `transcript_log` (no new dependency, simple crash recovery, manual
   indexing/compaction); (b) SQLite/embedded DB (better queries/transactions,
   new dependency/toolchain and migration burden). Bounds to pick: per-session
   events/bytes/age, total hub bytes, offline-session retention, backfill/
   history page size, and whether pruning is automatic or admin-triggered.
   Trade-off: durability/disk growth vs keeping the hub dependency-light.
   **Format and layout decided (owner, 2026-12-21):** the TUI's session JSON and
   JSONL through the shared storage seam, laid out per node under
   `<state-dir>/nodes/<node-fingerprint>/sessions/…` with hub-only state under
   `<state-dir>/hub/` ([transcript-core.md](../transcript-core.md#decisions)).
   The default root and the bounds stay open.
2. **Remote auth/permission model and confirmation (Slice 13).** Current bearer
   and Tailscale identities are shell-equivalent admin control (documented;
   Tailscale cannot revoke/switch identity from the PWA). Options: keep
   admin-only + explicit confirmation for destructive/shell commands and audit
   logging; add per-session/read-only scopes and/or separate command tokens;
   move secrets out of bearer into short-lived sessions/cookies behind TLS.
   Trade-off: implementation and UX complexity vs least-privilege multi-user
   safety. Also decide whether destructive commands need interactive
   confirmation, a typed token, or only a warning.
3. **History across identity changes (Slice 9; depends on Slice 5).** Options
   for `/new`, resume, fork, rename, provisional→real id and `session_id`
   changes: move/alias the durable hub record (preserves history/cursors/
   selection) vs start a new record and link it as predecessor/fork vs merge by
   stable entry ids. Decide which side (TUI durable JSONL or hub store) is
   authoritative when they diverge, what happens to hub-only display chrome
   across a merge, and whether renamed/forked transcripts stay readable under
   old links. Slice 5 only publishes registration/lifecycle snapshots; Slice 9
   owns hub record alias/merge/orphan handling and depends on Slice 5’s
   snapshots. Trade-off: history continuity vs simple immutable identities.
4. **Sub-agent control (Slice 6) — resolved 2026-12-20.** Owner chose minimal
   live **view-only** child sessions now: child sessions/transcripts stream and
   list under their parent with view-only capabilities and no prompt/cancel (hub
   command routes return `403 Forbidden`). Sub-agent prompt/cancel control is
   deferred, as is restored/finished durable child history/backfill (Slices
   7/8/9). Sub-agents appear as child sessions in the API/PWA (grouped by
   `parent_hub_session_id`); 6a-1 wire/server/client landed 2026-12-20, with
   6a-2 TUI forwarding and 6a-3 PWA UI still pending.
5. **Reasoning stats semantics (Slice 11).** `AgentEvent::Usage.decode_ms` is
   whole-round generation time from the first streamed byte of any kind to the
   end of the stream (`crates/hrdr-agent/src/events.rs`), NOT reasoning
   duration. For models reporting reasoning without text (e.g. Claude), choose
   how to present: provider `reasoning_tokens`; measured reasoning-block
   duration (`took_ms`, or first-to-last reasoning delta) when reasoning deltas
   exist; `decode_ms` explicitly labelled as whole-round generation time; or
   nothing when the provider reports neither (hide vs explicit “unavailable”
   label; never silently estimate). Decide per-block, per-turn or per-round
   aggregation and how missing fields render. Trade-off: informative vs
   misleading when provider usage is absent or would be mislabelled as thinking
   time.
6. **Attachments and images (Slice 15).** Options: text-only hub/PWA with an
   explicit refusal; upload images and documents/PDFs from the PWA with bounded
   size/type, auth, content-addressed storage and provider modality gates; or
   support attachment references/links without upload. **Owner requirement
   (2026-12-20):** text-only is not the end state — when hrdr file-attachment
   support lands (plan 18), the hub/PWA must also support image and document
   attachments end-to-end. Decide cache/cleanup, history rendering and whether
   files can be read from the hub machine (recommended: no arbitrary filesystem
   reads). Trade-off: full parity vs attack surface and storage/auth complexity.
7. **PWA offline cache (Slice 10).** Options: IndexedDB (larger structured
   history, async, quota/eviction management) vs `localStorage` (small, simple,
   size-limited); choose max cached sessions/entries/bytes, TTL, eviction, and
   clear-on-logout/token-change/Tailscale-identity caveat. Decide whether cached
   history is encrypted or plain on the device and how multi-user/shared-device
   use is handled. Note Tailscale mode cannot switch/revoke hub identity from
   the PWA.
8. **SSE wire shape in protocol v4 (Slice 3/8).** Options: (a) canonical entry
   events/upserts (`HubEntry` with ids/revisions and per-entry deltas) shared by
   history API and SSE — one shape, PWA renders entries directly, no TUI-reducer
   duplication; (b) semantic delta events (text/tool/etc.) plus a separate
   entry/history model — smaller wire frames but the hub/PWA must keep a reducer
   in sync with the TUI; (c) hybrid: semantic live events with stable entry ids,
   canonical entry snapshots in history and on catch-up/reconnect. Also decide
   whether session-list/state updates ride a hub-wide SSE stream or separate
   lists stream, and how online/offline transitions are signalled to open
   streams. Trade-off: consistency and bandwidth vs protocol/reducer simplicity.
   **Transcript half resolved (owner, 2026-12-21): (b)**, with the shared Rust
   core ([plan 24](24-transcript-core.md), compiled to WASM through
   `wasm-bindgen` for the PWA) as the only reducer and the canonical transcript
   records (the `.jsonl` lines) as the frames on the live stream, in history,
   backfill and the offline cache; large tool payloads are split into
   continuation records, not truncated per field. This replaces the per-field
   chunking and persisted canonical entries described in Slices 3 and 7
   ([transcript-core.md](../transcript-core.md#decisions)). Still open: the
   session-list/state stream and the online/offline signalling above.
9. **Headless hub client scope (Slice 16).** Options: TUI-only (document and
   close); publish/read-only headless sessions (history/events for monitoring,
   no remote control); or full headless hub client with non-interactive prompt/
   cancel/ask/slash/`!` semantics. Trade-off: parity/visibility vs headless
   UX/security and lifecycle complexity.

## Considered and deferred

- **Moving `hrdr hub` into its own project** was floated and deferred (“we can
  do it later”). It is not a slice here; the hub stays in
  `crates/hrdr-agent`/`apps/hrdr` for this plan, and a later split would revisit
  the embedded-asset/build layout chosen in Slice 1.
- **Rewriting the hub transport beyond protocol v4** (HTTP/TLS termination,
  reverse-proxy auth redesign, alternative transports) is out of scope unless an
  open decision above requires it; Slice 13 may still add authorization/
  confirmation policy within the existing Noise/HTTP architecture.
- **Server-side Markdown rendering** is not planned: the PWA renders with an
  ecosystem parser + sanitizer; the hub stores canonical entry content, not
  rendered HTML.
