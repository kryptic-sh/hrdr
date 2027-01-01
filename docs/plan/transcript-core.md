# Shared transcript core (Rust native + WebAssembly)

Status: **in progress** — design, measurements and decisions are in
[transcript-core.md](../transcript-core.md). Opening a hub-stored session in the
TUI is [hub-tui-parity](hub-tui-parity.md) Slice 9b. Slice 1 and 2a-1
(2026-12-21) created `hrdr-transcript` and moved the entry model, reducer and
transcript queries into it with a wasm32 check in CI; 2a-2 (2026-12-29) moved
`Record` and its fold; 2b (2026-12-29) added the stamped core `Event` and
clock-free reducer; 2c (per-agent `StampSource` and producers), 2d (durable
record fields, log coalescing and continuation seeding) and 2e
(`hrdr run --json` stamps) are done (2026-12-29). Display Slice A (one wrapper
definition with one cleaner) and Display Slice B (`Entry::display()` and the
TUI, search and export consumers) are done (2026-12-30); Slice 3 — the shared
unified activity view model in `hrdr-transcript` and the TUI consuming it — is
done (2026-12-30). Slice 4 S4-A (2027-01-01) added the
`crates/hrdr-transcript-wasm` `wasm-bindgen` bridge crate and the deterministic
checked-in WASM artifact pipeline; S4-B (CSP, MIME serving, service-worker
versioning, PWA adapter loader, highlighter installation and browser tests) is
done (2027-01-01). Slice 6 part 1 (2027-01-01) made the PWA fold and render its
transcript through the shared core, including the core's unified activity
sections; part 2's continuation records for large tool payloads landed
2027-01-02 in the core record layer and the durable writer, while the rest of
part 2 — the wire's canonical records and the history/backfill/offline-cache
`fold` callers — is still open. Slice 2's `SessionStore` layout seam landed
2027-01-01 (`49dc30b`, threaded through session I/O, hosts and frontends in
`a62d1a8` and `0c54ab4`); the hub does not use it yet and `PersistedSubagentRun`
paths are not yet relative to their session directory. Also remaining: Display
Slice C (`/export` and person-facing `hrdr run` text), Slice 2's rest, and
Slices 5–7. Remaining slices and their order are below; neither display Slice A,
display Slice B nor Slice 3 is a prerequisite for [agent-seam](agent-seam.md)
slice 1. [agent-seam](agent-seam.md)'s slice 1 depends on 2a-2, slices 2b, 2c
and 2e; its slice 2 depends on 2d; its hub slices need the storage seam (Slice 2
below).

## Slice order

### Slice 2a-2 — Move `Record` and its fold (refactor, then move)

- A refactor commit first: `Record::as_transcript() -> Option<TranscriptEvent>`
  replaces `as_event` and `fold_lines` uses it; `from_event` and
  `TranscriptCost::apply_to`, which name `hrdr-agent` types, become free
  functions that stay there, as do `PeerIdentity::header`/`presentation`.
- Move `Record`, `EndStatus`, `TranscriptCost`, `PeerIdentity`, `Harness` and
  `DeliveryShape` (from `hrdr-tools`), `Record::as_transcript`/`timestamp`,
  `Line`, `merge`, `delta_len`, `fold_lines` and the read/fold helpers into
  `hrdr-transcript` (`event.rs`, `transcript.rs`, a moved record/fold module);
  add `serde_json` to `hrdr-transcript`. Re-export the moved types from their
  old crates. Keep `TranscriptLog` and byte I/O in `hrdr-agent`.
- **Done:** no field, format or behaviour changes: existing golden/fold tests
  and fixtures pass unchanged; native and wasm32 builds pass.
- **Needed by:** [agent-seam](agent-seam.md) slice 1 and the stamped slices
  below.

### Slice 2b — Stamped core `Event`

- In `hrdr-transcript`: `Event { seq: u64, at_ms: i64, body }` — the one stamped
  canonical event [agent-seam](agent-seam.md) carries unchanged; live events
  always carry `seq` and `at_ms`, while legacy unstamped lines parse without a
  stamp (no placeholder) — plus `AgentRef { Main, Sub(SubagentId) }` and
  `EntryKey { agent, seq }`. `SubagentId(String)` is the run's transcript stem
  (`NNN-<slug>`, `child_transcript_id`), minted at spawn from the session's
  counter even with no transcript directory, so unique within a session.
  `AgentEntry::transcript_stem` maps a registry key to it; a restore keeps it
  under its new `task#N`; a fork carries no runs, so no ids. Add `seq` and
  `first_at_ms` to `Entry` and set `Entry.time` from the stamp when present.
- Remove `Timestamp::now()` from the event reducer and
  `finish_open_reasoning_at`; compute thinking time from the next canonical
  event's `at_ms`: `took_ms = (next.at_ms - thought.first_at_ms).max(0)`. Legacy
  unstamped events get no duration (no placeholder). Coalescers keep the first
  stamp.
- **Done:** live and restored folds give the same `took_ms`; zero or backward
  wall-clock is clamped; opening entries receive keys from their opening
  sequence; no clock read in the reducer.
- **Needed by:** [agent-seam](agent-seam.md) slices 1–2, display Slice B,
  `hrdr mcp` ([mcp-server.md](../mcp-server.md)) and [hrdr-acp](hrdr-acp.md).

### Slice 2c — Per-agent `StampSource` and producers

- New `crates/hrdr-agent/src/stamp.rs` with `StampSource` and `StampedEvent` (an
  `AgentEvent` with an optional stamp: none for usage, history, quota, todo and
  turn-done events), which `Agent::run`'s callback takes; `Agent::run` wraps its
  callback once for main and sub-agents alike (`seq` advances only for canonical
  transcript events). `AgentEntry` holds the same `Arc<StampSource>` so
  out-of-band records (`record_live_notice`, `record_parked_tool_end`,
  `open_tool_ends`/`end_open_tools`, `Router::deliver`'s `PeerRelayed`,
  switch/idle/compaction direct records) share the counter. Keep
  `recorded_at: Instant` for file watching separate from the wall-clock stamp.
- **Done:** main, delegated worker and headless turns produce increasing
  sequences; out-of-band events share the agent's counter; coalescing retains
  the first stamp; held asides keep their production time; no canonical event
  reaches a log, pane or frontend callback unstamped.
- **Needed by:** [agent-seam](agent-seam.md) slices 1–2.

### Slice 2d — Durable record fields, log coalescing and continuation

- Remove the log-invented `Line::at_ms`; serialize the canonical event stamp on
  event lines (first stamp for coalesced lines) and keep framing records
  (`Start`/`Error`/`End`/`Cost`) readable. `TranscriptLog` does not stamp
  canonical events.
- Scan all readable lines for the highest sequence when opening, attaching,
  resuming, forking or restoring, and seed `StampSource` before new events.
  Compaction keeps the same agent and log; `Session::fork` copies the jsonl and
  seeds above its highest sequence; a restored sub-agent keeps its durable
  identity and transcript; legacy unstamped lines stay parseable with no timing;
  torn or missing lines leave gaps without breaking the fold.
- **Done:** resume, fork and restored sub-agent all continue without key
  collisions; old files and torn tails survive; tests fail before the change
  because the writer ignores stamped events.
- **Needed by:** [agent-seam](agent-seam.md) slice 2 (save and resume); not
  [agent-seam](agent-seam.md) slice 1.

### Display Slice A — one wrapper definition with one cleaner

- New pure `crates/hrdr-transcript/src/wrapper.rs` owns the grammar constants,
  writers, shared source sanitizer,
  `strip_for_display(text: &str) -> Cow<'_, str>` and streaming
  `DisplayFilter { push(chunk), finish() }`. It has no `hrdr-tools` dependency
  and generates no nonces. `hrdr-tools/src/lib.rs`
  `wrap_untrusted`/`wrap_verified_peer` become thin nonce-generating wrappers
  calling the shared builders; `hrdr-agent/src/compaction/continuation.rs` uses
  the shared `<session_lists>` constants. No production wrapper literals outside
  `wrapper.rs`.
- A wrapper is removed only when the exact opening line, matching close at line
  boundary, exact note string with the same nonce, and no occurrence of the
  nonce in the body all match; failure is visible. Only the framing lines are
  removed, never the body; nested and multiple wrappers are handled
  independently.
- **Done:** writer→cleaner round-trips for hostile bodies, all split points of
  `DisplayFilter` equal whole-string stripping, no production wrapper literals
  elsewhere, existing writer output byte-identical. It changes no user-visible
  output.
- **Needed by:** display Slice B/C and ACP; not [agent-seam](agent-seam.md)
  slice 1.

### Slice 2e — `hrdr run --json` stamps

- `event_json` in `apps/hrdr/src/headless.rs` carries `seq` and `at_ms` on every
  canonical event line, including `prompt`/`steer` and peer events; `TurnDone`
  keeps the existing done emitter without inventing a canonical sequence.
  `event_json` keeps its own documented schema (the one remaining separate event
  shape), and slice 1 of [agent-seam](agent-seam.md) makes the module a
  rendering layer over `SessionEvent`/`Record` rather than an independent
  `AgentEvent` match. **Done:** every canonical line has an increasing `seq` and
  an `at_ms`; usage, history, todo and done lines have none. **Needed by:**
  [agent-seam](agent-seam.md) slice 1.

### Display Slices B/C

- **Display Slice B:** `Entry::display()` / `DisplayEntry` returns cleaned text
  for every variant; TUI `ui/assembly.rs` cached-body closures,
  `DynamicBody::Reasoning`, `find_hits` and `transcript_to_text` use the
  projection. Stored `.json`, `.jsonl` and model messages remain raw; Slice E
  seals raw text behind the core after [transcript-core](transcript-core.md)'s
  view model lands. **Done:** each listed consumer shows no wrapper framing and
  stored files are byte-identical. **Needed by:**
  [transcript-core](transcript-core.md) Slices 3 and 6 and
  [hrdr-acp](hrdr-acp.md) slice 2; not [agent-seam](agent-seam.md) slice 1.
- **Display Slice C:** `/export` (`conversation_to_markdown`/
  `conversation_to_json`) and person-facing `hrdr run` strings clean through
  `strip_for_display` before truncation; `hrdr run --json` stays raw for machine
  consumers, documented explicitly. **Done:** tests show `/export` and
  `hrdr run` text cleaned and `--json` raw. **Needed by:**
  [agent-seam](agent-seam.md) slice 4.4 (`/export`) and `hrdr run`'s
  person-facing output; not [agent-seam](agent-seam.md) slice 1.

### Slice 2 — Durable format and storage seam

**In progress (2027-01-01):** `crates/hrdr-agent/src/session/store.rs`'s
`SessionStore` owns the session path shapes under one sessions root and is
threaded through session I/O, the session hosts and the frontends (`49dc30b`,
`a62d1a8`, `0c54ab4`). Golden session fixtures pin the current durable shape and
the shape written before runs stored session-relative paths
(`crates/hrdr-agent/src/session/golden/`, 2027-01-02). Still open: the hub on
`SessionStore`, and any remaining byte-compatibility fixtures the Done below
names.

The core crate exists (Slice 1 and 2a-1); what is left of this slice is the
storage seam:

- Put the durable session JSON/JSONL schema and writer/reader/fold contract
  (session directory naming/layout, record framing, atomic append, torn-line
  recovery, compression, tail/prefix reading, owner-only permissions, sub-agent
  file placement) behind one shared native-facing API used by both TUI and hub,
  while keeping browser WASM pure (no filesystem calls). Preserve TUI-format
  compatibility and provide fixtures/golden files proving both writers produce
  byte-compatible records and both readers accept the same files. The storage
  API takes a root (`sessions_dir()` takes none today), and
  `PersistedSubagentRun`'s `transcript_dir` and `cwd` are stored relative to the
  session directory (a format change, migrated at the read).
- Files: `crates/hrdr-agent/src/session/*`, `transcript_log.rs`,
  `attachment_store.rs` and `paths.rs`, with round-trip, torn-line and migration
  tests beside them.

**Done when** TUI and hub read and write one durable session layout through one
API that takes a root, `PersistedSubagentRun` paths are relative to their
session directory, and the golden files prove byte-compatible records. **Needed
by:** [agent-seam](agent-seam.md) slices 5.2 (hub store and history) and
[hub-tui-parity](hub-tui-parity.md) Slice 7; not [agent-seam](agent-seam.md)
slice 2.

### Slice 3 — TUI consumes the shared core

- Done 2026-12-30. The pure `crates/hrdr-transcript/src/activity.rs` owns the
  unified activity sections (thinking blocks and groupable tool calls between
  chat outputs), aggregate thinking time, distinct-path file counts versus tool
  call counts, running/failed state and the serializable view data; the TUI
  renders it, keeps layout, styles, navigation, click/pin identities and
  expansion state, fixes incremental assembly after expanded sections and aligns
  described-shell clicks with the one-expansion-level section model.
- The original scope was: replace TUI-local grouping/summary predicates and
  helpers in `crates/hrdr-tui/src/ui/tool_group.rs` with the core view model and
  APIs; render the unified activity section with thinking blocks and tool calls
  in one expandable group; migrate/retain tests proving rendering uses the
  shared core and add parity cases for multi-thought/multi-tool sections and
  streaming-to-closed transitions. The TUI has no duplicate transcript
  grouping/counting logic.

### Slice 4 — WASM artifact, loader, embedding, CSP and service worker

- **S4-A (done 2027-01-01):** the `hrdr-transcript-wasm` workspace crate (thin
  `wasm-bindgen` JSON-string bridge over `hrdr-transcript`'s state and view
  model, native boundary tests, and a hub Vitest error-contract test against the
  checked-in module) and the deterministic checked-in artifact pipeline under
  `web/hub/wasm/`: `scripts/build-wasm.mjs` / `scripts/check-wasm.mjs`
  (`build:wasm` / `check:wasm` npm scripts), pinned rustc 1.100.1 and
  wasm-bindgen-cli 0.2.131, path remapping, size budgets, and the `linux` CI
  step. Details and measurements are in
  [transcript-core.md](../transcript-core.md).
- **S4-B:** make the bridge's live `apply` patch incremental — **done 2027-01-01
  (part 1):** `apply` now returns `entry_ops` (append operations for streamed
  text, reasoning and tool output, a settle and a replace) plus `sections_from`
  with only the activity sections from the first one that may have changed on,
  backed by the core seams `TranscriptMutation.ops` (`EntryOp`) and
  `activity_sections_delta`, with incrementality tests in both crates and the
  rebuilt checked-in artifact; `earliest_dirty` stays. Part 2 (done 2027-01-01)
  landed the PWA side: `'wasm-unsafe-eval'` in the hub and dev servers'
  `script-src` and `application/wasm` MIME serving (`build.rs`,
  `scripts/serve-dist.mjs`); Vite emitting the checked-in artifact as
  content-hashed `dist/assets/transcript_core-<hash>.js` +
  `transcript_core_bg-<hash>.wasm` with a `scripts/build.mjs` guard, `build.rs`
  embedding and the `hrdr-hub-shell-v3` service-worker precache; the
  `src/lib/transcript-core.js` adapter with explicit `module`/`fetch`/`compile`
  failure semantics (the `#transcript-core-error` banner and `console.error`, no
  JS fallback for the core); and `setCodeHighlighter` installing the wasm
  `highlight_code` at boot, with already-rendered blocks recoloured on install.
  Browser tests cover the load, a fixture transcript's coloured code spans,
  offline reload and the explicit failure. Nothing remains in S4-B.

**Done when** the same Rust core runs in the PWA via WASM with a verified,
reproducible embedded artifact and explicit failure semantics.

### Slice 5 — Hub durable transcripts use the shared TUI session format

**Format owner.** This slice owns the node-partitioned durable format contract
and its tests. [agent-seam](agent-seam.md) slice 5.2 implements the store
against it, and [hub-tui-parity](hub-tui-parity.md) Slice 7 keeps only hub-only
state, retention numbers and permissions.

**In progress (2027-01-02):** the format contract landed in
`crates/hrdr-agent/src/session/store.rs` — `SessionStore::for_node`,
`node_sessions_root`, `node_partition` (a fingerprint's `sha256:` becomes the
portable `sha256-` component) and `hub_state_dir` — with interchange, collision,
torn-tail and compression tests beside it; and the attachment-reference field is
on `Record::Steered`, `Record::Start` and `Entry`
(`hrdr_transcript::AttachmentRef`, re-exported as `hrdr_agent::AttachmentRef`),
with JSON round trip, fold and old-record tests. Still open: nothing writes the
references yet — a TUI prompt still records its attachments only in the session
snapshot, so filling `attachments` from a prompt belongs with the slices that
carry them ([hub-tui-parity](hub-tui-parity.md) Slices 15a–15c), and a hub
history entry reads the field once 5.2 stores the tree.

- The layout is per node, `<state-dir>/nodes/<node-fingerprint>/sessions/…`,
  with hub-only state under `<state-dir>/hub/`
  ([hub state directory](../transcript-core.md#hub-state-directory)): the same
  session directory tree and file names, session `.json` snapshots and
  append-only `.jsonl` transcript records as regular TUI sessions use, including
  sub-agent transcript placement, stable ids, timing metadata and compression.
  No hub-only durable JSON/JSONL schema or file layout; the hub wire stays
  synchronization and network transport only.
- **Attachments on a user-message record.** The message record
  (`Record::Steered`, and a prompt's `Start`) carries an optional list of
  attachment references — filename, media type, length and SHA-256, the same
  four fields `hrdr_agent::AttachmentRef` stores — and never bytes or a path;
  the blobs live beside the session in `blobs/`. This slice owns that field,
  added on top of 2d's landed durable record fields (2d did not add it);
  [hub-tui-parity](hub-tui-parity.md) Slices 15a–15c carry the references over
  the hub wire and render them read-only in history.
- Tests, through the storage seam from Slice 2: TUI/hub interchange (the same
  session opened by either side), identity collisions, torn-tail recovery and
  compression; and the attachment-reference field — its JSON round trip, its
  fold into the entry model, and an old record without it folding unchanged.

**Done when** the contract's tests show that files written by one side are read
and restored by the other.

### Slice 6 — PWA consumes the shared core view model

- **Part 1 (done 2027-01-01): the PWA folds and renders through the core.**
  Every hub stream event that carries a transcript record is folded by the
  loaded core (`apply` per live event) and the core's incremental patch builds
  the page's items; `src/lib/transcript-core-view.js` is the one translation
  from the wire's events to the core's stamped `Event` (and to the durable
  record line `fold` takes) and applies the patch to the cached entries and
  sections. `src/lib/transcript-items.js` is the one place an entry's item and
  section home is decided, and it decides again from the core's view after every
  patch: a reply or thought whose first chunk is whitespace is absorbed by the
  core (`activity_role`) and drawn once its text arrives. The PWA's own folding
  is gone — the open-tail role (`activeAssistantId`/`activeReasoningId`),
  `getOrCreateToolCard`, `toolItemByKey` and the drift they carried — and the
  core's unified activity sections are rendered by `ActivitySection.svelte` from
  the core's `summary_text` and member list, which the bridge now carries. Child
  sessions fold through the same core (the same path). Explicit failure
  semantics stay: a core that cannot load renders no transcript and the
  `#transcript-core-error` banner is the whole answer; an event that beats the
  core waits, in a bounded queue (`MAX_PENDING_CORE_EVENTS`). Tests:
  `tests/transcript-core-view.test.js` (the mapping, live patches equal a fold
  of the same events, the section helpers, a refused out-of-range
  `sections_from`), `tests/app-activity-sections.test.js` (grouping, the summary
  line, folding a section, one section per run, a whitespace-first reply and
  thought, live and replayed rendering with the core's own fold of the same
  records, a child session), `tests/pending-core-events.test.js` (the waiting
  queue's cap) and `tests/e2e/transcript-core.spec.js` (a live stream renders
  the core's section, a reload replays the same rows); the tests that only
  pinned the deleted JS folding were removed or rewritten against the core's
  rule.
- **Part 2 (open): the wire carries the canonical records.** The live stream,
  history pages, backfill and the offline cache still carry `HubEvent` (the
  projection), so the PWA maps each event to a record; the hub keeps no durable
  store, no history endpoint and no offline cache, so `fold` has no caller yet
  and the per-field truncation of a large tool payload (`ToolEnd.result`) still
  loses a long shell output when the call ends. What is left: moving the wire to
  the canonical `.jsonl` records with their own sequence and time (the one
  breaking bump is [agent-seam](agent-seam.md) slice 5.1), wiring the history
  page, backfill and offline cache through `fold`, and dropping the mapping in
  `transcript-core-view.js`.
- **Part 2 — continuation records for large tool payloads (done 2027-01-02).** A
  tool payload larger than one line carries is split instead of truncated per
  field: `Record::ToolStartContinuation` / `Record::ToolEndContinuation`,
  `split_tool_payload`, `rejoin_continuations`, `fold_lines` rejoining them, the
  durable writer's `TOOL_PAYLOAD_LINE_MAX_BYTES` split and `read_records`
  rejoining; the details are in [transcript-core.md](../transcript-core.md). The
  hub wire is unchanged until the bump above, so the PWA still sees the
  truncated `ToolEnd.result`.
- **Also open (carried into Slice 7 below):** the live member-row state in the
  PWA's activity list (a listed streaming member's own spinner and elapsed time;
  the section summary itself stays settled). The golden fixture suite the note
  also named landed with Slice 7.

**Done when** the PWA renders from the shared Rust core view model, has no
duplicated transcript behavior, and matches TUI group/summary results across
live, reconnect, reload and child-session cases.

### Slice 7 — Cross-UI parity enforcement and drift guard

- **Fixture suite (done 2027-01-02):** the shared golden fixtures
  (`crates/hrdr-transcript/src/golden_parity.json`) hold canonical event logs
  and durable record logs beside the view the core builds from them (entries
  with their stable ids and thought timings, section boundaries, summary counts,
  `summary_text`, and a restored fold's `skipped`/`cost`). They are folded
  natively by `parity_tests.rs`, through the checked-in WASM module by the hub's
  `tests/transcript-parity.test.js` (Vitest, `npm run test:parity`) and in
  headless Chromium against the served `dist` module by
  `tests/e2e/transcript-parity.spec.js`; the two hub tests share `foldCase` in
  `tests/golden-parity.js`. The cases cover the unified thinking+tool section's
  edges: thoughts and reads in one section, repeated reads (distinct paths)
  against counted shell calls, a failed and a still-running call,
  `edit`/`replace` breaking a section, an empty delta and an absorbed empty
  assistant turn, assistant text splitting two sections, two thoughts' durations
  summed, a streaming tail thought, and two restored logs (unstamped with no
  timing, stamped with a cost and a skipped line).
- **CI and the boundary (done 2027-01-02):** the `linux` job's
  `Transcript parity fixtures (native core and WASM)` step runs the native and
  Node halves together, beside the existing core tests (`rust-checks`), wasm32
  check, `node scripts/check-wasm.mjs` freshness, `npm run check:build`,
  `npm test` and `npm run test:e2e` (which carries the Chromium half). The
  one-source-of-truth boundary and the fixtures are documented in
  [transcript-core.md](../transcript-core.md#golden-parity-fixtures).
- **Compatibility shims (none to remove):** the PWA's own JS folding and its
  open-tail helpers went in Slice 6 part 1, and the `HubEvent` mapping in
  `transcript-core-view.js` is not a shim — it stays until the canonical-record
  protocol bump ([agent-seam](agent-seam.md) slice 5.1).
- **Still open (carried from Slice 6's note):** the live member-row state in the
  PWA's activity list — a listed streaming member's own spinner and elapsed
  time, with the section summary itself staying settled. The core already
  reports the member's live state without ticking the summary (a tool call with
  `done: false`, a thought with `took_ms: None`); the rows and their clock are
  rendering work in `ActivitySection.svelte`/`TranscriptItem.svelte`.

**Done when** CI fails on any divergence between native TUI and WASM/PWA
transcript structure or summaries, and the shared seam is documented and tested
as the only place transcript behavior is implemented.
