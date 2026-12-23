# 24 — Shared transcript core (Rust native + WebAssembly)

Status: **in progress** — Slice 1 (seam audit and WASM architecture) done
2026-12-21: the inventory, measurements and the decisions they settle are in
[transcript-core.md](../transcript-core.md) and the durable file contract in
[sessions.md](../sessions.md#on-disk-layout). The six owner calls were answered
2026-12-21 ([transcript-core.md](../transcript-core.md#decisions)). Slice 2 is
cut into sub-slices: 2a-1 (done) created the `hrdr-transcript` crate and moved
the entry model, the reducer and the transcript queries into it, with a wasm32
check in CI; 2a-2 (next) moves `Record` and its fold. The core still reads
`Timestamp::now()` (`Entry::now`, the reducer's `ToolStart` arm and
`finish_open_reasoning_at`): it builds for wasm32 but would trap at runtime
there until the injected-time step lands.

The transcript is currently implemented twice: the TUI uses the Rust
`hrdr_agent::transcript` model, while the hub PWA receives wire events and
rebuilds its own transcript items, grouping and summary behavior in Svelte/JS.
This plan unifies **transcript behavior and structure** in one pure-Rust core
used by both, leaving **only rendering and UI interaction bespoke** to each
frontend.

**Direction (owner, 2026-12-20):** pure Rust core. The TUI consumes it as a
native crate/module; the hub PWA consumes the same Rust code compiled to
WebAssembly. The same seam must also serve future desktop and mobile hub
renderers, so each new renderer consumes the shared core rather than
reimplementing transcript behavior. The core owns entry folding, canonical
structure, grouping (pending activity sections of thinking blocks and tool
calls, boundaries, completed/streaming state), summary computation (aggregate
thinking time and tool/file counts), stable identities/ordering, and
serializable view data. Every renderer owns only its bespoke presentation:
layout, styling, Markdown sanitization/cache, diff colour, click/keyboard
handling, scroll windowing and expanded/collapsed **view state**.

**Durable storage boundary (owner, 2026-12-20):** the hub must use the same
shared seam for writing and reading durable transcripts as the TUI, producing
the same session directory/file structure and the same JSON session state and
JSONL transcript records as regular TUI sessions. The hub protocol is only for
synchronization and network transport (live events, commands, history pages),
not a second durable transcript format. Durable session files written by either
the TUI or the hub must be interchangeable and readable by both.

## Current-tree findings

Moved to [transcript-core.md](../transcript-core.md) (behaviour inventory,
WebAssembly, CSP and artifact measurements) and
[sessions.md](../sessions.md#on-disk-layout) (durable file contract), with every
claim re-read on the tree 2026-12-21.

## Shared transcript core architecture

The core is one source of truth for transcript **state and behavior**, with two
compilation consumers:

1. **TUI (native).** Depends on the pure Rust core directly. It passes folded
   entries/events into core grouping and summary APIs and renders the resulting
   view model with terminal-specific layout, wrapping, styles, glyphs, click
   regions and expansion state.
2. **Hub PWA and future hub renderers (WebAssembly).** Load the same core
   compiled to `wasm32-unknown-unknown`. Canonical transcript events/entries go
   into the core reducer; the core returns a serializable view model (ordered
   entries, activity groups, summary fields, streaming/closed flags, stable
   ids). Svelte renders that model and keeps only DOM/UI state. The PWA must not
   reimplement entry folding, group boundaries, counting or thinking-time
   aggregation in JavaScript. Future desktop and mobile hub renderers consume
   the same WASM core/view-model contract, with only their rendering and
   interaction shells differing; the seam must not be coupled to Svelte or the
   browser DOM.

The hub server can use the same crate for canonical history/backfill validation
and server-side projections where useful, but the core itself must remain a pure
data/state library with no I/O, async runtime, terminal or DOM dependencies.

**Backend-agnostic (owner, 2026-12-20).** The core must not know which backend
it runs over, on either axis:

- **Storage and transport.** Local sessions use a JSON + JSONL backend today
  (JSON session state, JSONL transcript, zstd compression when idle), and the
  hub writes the same files through the same backend; a different store later
  would be another backend, with no change to the core. That backend, the hub's
  durable store and ring, SSE/hub protocol delivery and an in-browser WASM cache
  are all backends behind one small interface (append records, read a range,
  read the tail); no file path, compression detail, ring or wire type appears in
  the core's types.
- **Model backend.** Native API providers (OpenAI-compatible, Responses,
  Anthropic, Gemini) and ACP agents feed the core through one canonical event
  shape; provider- or ACP-specific data (thinking signatures, reasoning items,
  ACP plans and tool-call shapes) is normalised at the provider boundary, and
  any opaque replay payload the provider needs travels as an opaque field the
  core carries but never interprets.

**Seam review leaks to clear (2026-12-20)** — see the backlog items on
[canonical events](../backlog/canonical-agent-events.md),
[provider-shaped replay fields](../backlog/provider-replay-fields.md),
[ACP tool calls](../backlog/acp-tool-call-canonical-kind.md),
[hub transcript logic](../backlog/hub-transcript-logic-out-of-hub.md) and
[storage leaks](../backlog/storage-leaks-db-backend.md): four hand-written
`AgentEvent` copies (`Record`, `HubEvent`, `event_json`, the fold) with drifted
names and a hub-only event order; provider-named replay fields in session JSON;
`AgentEvent::History` used as a save trigger; ACP tool titles as tool names; the
hub's own transcript schema, per-field truncation, injected gap notice,
ring-as-history and child metadata; a concrete path-attached `TranscriptWriter`,
byte-offset backfill and turn-count tail budgets. **A database backend is a
planned possibility** (SQLite or a database connection, owner 2026-12-20), so
the storage interface is shaped for one now, not only for files: positions are
opaque cursors the backend defines (a byte offset in JSONL, a row id in SQLite),
never byte offsets in the seam's types — today's tail-first resume and backfill
pass a JSONL byte offset (`BackfillSpec` `end_offset`,
`read_transcript_prefix`), which is the first leak to move; reads are by range
and tail, not by scanning a file; session listing, metadata (name, cost,
timestamps), sub-agent run records and retention (compression, purge) go through
the backend too, since a database does them differently; and the interface stays
synchronous-or-async-neutral enough that a network database connection fits. A
test backend in memory proves the seam has no file assumptions left. **The hub
is only a network stack** (owner, 2026-12-20): authentication, connection and
session routing, sync, delivery, backpressure and reconnect. It holds no
transcript semantics of its own — no entry model, folding, grouping or history
format; what it stores goes through the same storage backend as a local session,
and what it sends are the core's canonical records. Any transcript logic now in
`crates/hrdr-agent/src/hub/` (replay-ring dedupe, history shaping, child-session
transcript metadata) is an audit finding to move into the core or the storage
backend; the leaks found are listed in
[transcript-core.md](../transcript-core.md#behaviour-inventory).

### Proposed seam contents

The API sketch is in [transcript-core.md](../transcript-core.md#proposed-api).

- **Canonical entry model:** the shared `Entry`/`EntryKind`-equivalent types
  with stable ids, ordering, source/durability classification, streaming state,
  reasoning timing (`took_ms` and/or timing metadata), tool state and output,
  and the event/reducer operations that update entries. Keep the data model
  serializable across the WASM boundary and usable by hub history/backfill.
- **Activity grouping:** group consecutive thinking blocks and tool calls
  between actual chat outputs into one section per run. Boundaries close on
  normal assistant text (and defined user/turn/ask/system boundaries); empty
  assistant/reasoning markers are absorbed; the next thinking/tool run opens a
  new group. `edit`/`replace` keep breaking the group and render in full
  (decided). Group membership and boundaries are core decisions, never per-UI
  predicates.
- **Summary view:** aggregate thinking time across every thought in a group;
  compute tool/file counts (distinct paths for the built-in file tools, calls
  for everything else, MCP tools and `shell` included; decided) and
  running/failed/completed status. The core returns structured summary data plus
  canonical text if the UIs need identical wording; glyphs, colours, wrapping
  and placement stay renderer-specific.
- **View projection:** a serializable `TranscriptView`/group/entry projection
  that both renderers consume, with stable group/entry keys so expansion state
  and scroll anchoring survive streaming updates. Expansion state itself stays
  in each UI.
- **Durable transcript format and storage:** one canonical schema and storage
  contract for session JSON state and JSONL transcript records, including record
  folding, stable ids, timing metadata, framing/migration fields, session
  directory layout and naming, sub-agent transcript placement, owner-only
  permissions, atomic/append semantics, torn-line recovery, tail/prefix reads
  and compression. The pure format/model code is shared by TUI and hub (and can
  support WASM view projection); filesystem operations live in a native storage
  module used by TUI and hub server, not in the browser WASM build. The hub
  writes the same files under its configured state root and can read/import
  sessions written by the TUI (and vice versa).
- **Timing and restoration:** every record persists a per-agent sequence and a
  unix-millisecond time (decided), so live and restored TUI views and
  live/reloaded hub history all compute the same thinking time from event times
  and key entries by (agent, opening sequence). A file written before the change
  shows no thinking time: never invent or estimate missing durations.

**Rendering boundary:** bespoke rendering includes terminal line layout and
wrapping, Svelte components/CSS (and future desktop/mobile hub UI shells),
Markdown parsing/sanitization/cache, diff syntax colouring, scroll
windowing/retention, keyboard/click handlers and expanded/collapsed state.
Everything that determines transcript entry structure, grouping, counts, timing
summaries or folding lives in the Rust core and is tested there.

## Slice order

### Slice 2 — Extract the pure Rust transcript core and durable format seam

- Create the core as a new workspace crate (`hrdr-transcript`, name provisional)
  with only pure dependencies, published at the workspace version, building
  natively and for `wasm32-unknown-unknown`; `hrdr-agent` and `hrdr-app`
  re-export what they export today. Move/share `Entry`, `EntryKind`, the event
  reducer, canonical stable identity/ordering, activity grouping, summary
  computation, view projection and canonical transcript serialization out of
  UI-specific code.
- Put the durable session JSON/JSONL schema and writer/reader/fold contract
  (session directory naming/layout, record framing, atomic append, torn-line
  recovery, compression, tail/prefix reading, owner-only permissions, sub-agent
  file placement) behind one shared native-facing API used by both TUI and hub,
  while keeping browser WASM pure (no filesystem calls). Preserve TUI-format
  compatibility and provide fixtures/golden files proving both writers produce
  byte-compatible records and both readers accept the same files. The storage
  API takes a root (`sessions_dir()` takes none today), and
  `PersistedSubagentRun`'s `transcript_dir` and `cwd` are stored relative to the
  session directory (a format change, no migration).
- Keep compatibility re-exports where existing callers need them; move code in
  one step and change behavior in another: stamping each canonical event with
  its per-agent sequence and unix-millisecond time where it is produced,
  persisting both on every record line (the first event's when deltas coalesce),
  keying entries by (agent, opening sequence) and computing thinking time from
  event times are a later step than the move. Add native Rust tests for every
  entry kind, group boundary (including thinking followed by repeated
  thinking/tool calls and closing on assistant text), timing aggregation,
  tool/file counts, streaming snapshots, truncation, restored state and durable
  JSON/JSONL round-trips/migrations.
- Add a `cargo check --target wasm32-unknown-unknown` gate for the pure core
  crate (and the `wasm-bindgen` bridge crate when it exists).

**Done when** the pure core builds natively and for WASM, owns the canonical
transcript behavior/structure, and TUI and hub share one durable session
JSON/JSONL format and storage API with no UI/platform dependency in the pure
core.

### Slice 3 — TUI consumes the shared core

- Replace TUI-local grouping/summary predicates and helpers in
  `crates/hrdr-tui/src/ui/tool_group.rs` with the core view model and APIs. Keep
  terminal rendering, layout/wrapping, styles, glyphs, click handling and
  expansion state in the TUI.
- Render the unified activity section: thinking blocks and tool calls between
  chat outputs in one expandable group, summary with aggregate thinking time and
  tool/file counts, expanded children in original order. Preserve existing tool
  failure/running marks, edit/replace decisions and keyboard/mouse behavior.
- Migrate/retain tests proving rendering uses the shared core; add parity cases
  for multi-thought/multi-tool sections and streaming-to-closed transitions.

**Done when** the TUI has no duplicate transcript grouping/counting logic and
its rendered transcript behavior is driven by the shared core.

### Slice 4 — WASM artifact, loader, embedding, CSP and service worker

- Compile the core and its `wasm-bindgen` bridge crate to WASM with a
  deterministic checked-in/build-integrated pipeline under
  `crates/hrdr-agent/web/hub/` or the Rust workspace: a pinned rustc, path
  remapping and the `wasm-bindgen-cli` pinned to the crate's exact version in CI
  ([reproducible artifact](../transcript-core.md#reproducible-artifact)), and
  `'wasm-unsafe-eval'` added to the PWA's `script-src`. Wire
  `scripts/build.mjs`, `scripts/check-build.mjs`, `build.rs` embedding, `.wasm`
  MIME serving, CSP policy and service-worker cache/versioning; add the required
  CI toolchain setup.
- Load the WASM module in the PWA behind a small adapter with explicit error
  handling (failed load/compile must surface clearly, not silently fall back to
  a second JS implementation). Add native and browser/WASM boundary tests and a
  bounded-size/latency check; confirm no network or non-`self` dependency is
  introduced.
- Tests: artifact freshness/reproducibility, CSP/MIME/service-worker serving,
  Playwright loads WASM and renders a fixture, offline/reload behavior, and
  explicit failure behavior when the module cannot load.

**Done when** the same Rust core runs in the PWA via WASM with a verified,
reproducible embedded artifact and explicit failure semantics.

### Slice 5 — Hub durable transcripts use the shared TUI session format

- Implement hub durable storage (`--state-dir`, plan 21 Slice 7) through the
  shared storage seam from Slice 2, laid out per node as
  `<state-dir>/nodes/<node-fingerprint>/sessions/…` with hub-only state under
  `<state-dir>/hub/`
  ([hub state directory](../transcript-core.md#hub-state-directory)): write the
  same session directory tree and file names, session `.json` snapshots and
  append-only `.jsonl` transcript records (including child/sub-agent transcript
  placement, stable ids, timing metadata, owner-only permissions,
  atomic/torn-line handling, compression and retention) that regular TUI
  sessions use. Do not introduce a hub-only durable JSON/JSONL schema or file
  layout.
- Keep the hub protocol strictly synchronization/network transport for live
  events, commands and history pages; it reads/writes durable state through the
  shared core/storage API. Proactively read existing TUI-written session files
  where configured and write files that a TUI/app can read back without loss,
  preserving a clear root/config mapping for the hub's state directory and any
  hub-only metadata kept outside session files.
- Remove/replace any parallel hub event-log persistence proposed in plan 21
  Slice 7 with this seam, updating plan 21 and tests accordingly. Cover hub
  restart/reload, PWA history, TUI/hub interchange (same session opened by
  either side), identity collisions/merges, torn-tail recovery, compression/
  retention, concurrent read/write and permission failures.

**Done when** hub durable sessions and TUI sessions share the same seam, file
structure, JSON state and JSONL transcript records, and files written by one can
be read/restored by the other; the hub wire remains only sync/network transport.

### Slice 6 — PWA consumes the shared core view model

- Replace PWA-side transcript folding/grouping/state construction in
  `App.svelte` (`renderHubEvent`, `transcriptItems`, tool/reasoning item
  creation) with the shared core view model; Svelte components become
  rendering-only for entries and activity groups. Keep Markdown, scroll
  windowing, retention, expansion state, auth/offline UI and other PWA-specific
  behavior bespoke.
- Consume the canonical transcript records (the `.jsonl` lines, with their
  sequence and time) from the hub wire, history pages, backfill and the offline
  cache, folded by the core; large tool payloads arrive as continuation records,
  not truncated per field (coordinate plan 21 Slice 3/4; update
  protocol/changelog/docs in the same slice as needed). Ensure live streaming,
  reconnect, history reload and offline cache all reconstruct identical
  groups/summaries; child-session transcripts use the same core.
- Remove the duplicate JS grouping/counting/folding code and tests that only
  pinned the duplicate; replace with core-contract tests plus PWA rendering/
  integration tests for every entry kind and the unified activity section.

**Done when** the PWA renders from the shared Rust core view model, has no
duplicated transcript behavior, and matches TUI group/summary results across
live, reconnect, reload and child-session cases.

### Slice 7 — Cross-UI parity enforcement and drift guard

- Add a shared golden fixture suite (canonical event fixtures → core view model
  → expected group boundaries, stable ids, timing summaries and tool/file
  counts) consumed by native Rust tests and exposed through WASM to Vitest/
  Playwright (and reusable by future desktop/mobile hub renderers), including
  the exact unified thinking+tool section behavior and edge cases (multiple
  thoughts, repeated tools, running/failed tools, edit/replace, empty markers,
  assistant text boundaries, restored transcripts, missing timing).
- Make CI enforce the core tests, WASM build/freshness, PWA verify and parity
  fixtures together; document the one-source-of-truth boundary in code/docs so
  future features (new entry kinds, stats, diff, ask cards, child transcripts)
  add model/behavior to the core and only rendering to each UI.
- Remove temporary compatibility shims and update changelog/plan status.

**Done when** CI fails on any divergence between native TUI and WASM/PWA
transcript structure or summaries, and the shared seam is documented and tested
as the only place transcript behavior is implemented.

## Open decisions

Settled and recorded in [transcript-core.md](../transcript-core.md#decisions):
no clock in the core, JSON at the boundary, incremental patches live and
snapshots for cold loads, path style as data, and the owner's calls of
2026-12-21 (a new published pure crate; `wasm-bindgen` as the WASM bridge;
canonical records on the hub wire, folded by the core, with continuation records
for large payloads; the per-node `--state-dir` layout with hub-only state under
`<state-dir>/hub/` and relative sub-agent run paths; a persisted sequence and
time on every record; `edit`/`replace` breaking activity sections, distinct
paths counted for the built-in file tools). Also settled, as build order: Slice
2 moves the whole model (entries, reducer, records, grouping and summary rules)
in one move-only step and changes behaviour (injected time, stable keys,
sections) in later steps, so the move can be reviewed as a move. Open:

1. **How the hub finds and reads TUI-written sessions:** whether a hub imports a
   node's existing session files (a bulk upload on connect, backfill on demand,
   or only what streams after the connection), and whether a TUI can open a
   session the hub stored (a download, or a shared root on one machine).
2. **Writers and crash recovery:** the hub as the only writer under its state
   directory, using the same lock helpers, and who settles a session whose node
   vanished mid-turn (the hub writing the restart settle the TUI writes today,
   or leaving it open until the node returns).
3. **Cross-node identity** of a session the hub sees from several nodes stays
   with plan 21's history-across-identity-changes decision; a node partition
   only keeps two nodes' files apart.
4. **Wire version:** which plan 21 protocol version carries the canonical
   records.

## Considered and deferred

- **A JavaScript/TypeScript transcript core shared by the PWA only** does not
  unify the Rust TUI and would leave two implementations; rejected as a solution
  to the drift problem, though PWA-only helpers for rendering/scroll remain
  acceptable.
- **Server-only projection with no WASM** was declined (owner, 2026-12-21, in
  favour of `wasm-bindgen`): it needs no CSP change but gives the hub a
  projection of its own and leaves an offline PWA unable to fold what it cached.
- **A separate hub durable JSON/JSONL format or event store** is rejected: the
  hub writes the same session directory layout and JSON/JSONL files as regular
  TUI sessions through the shared seam, keeping its wire protocol for
  synchronization/network transport only.
- **Reimplementing grouping independently in both UIs with a shared golden
  fixture alone** is not the seam: tests catch obvious drift but the behavior
  still lives twice. Use it only as an additional drift guard.
