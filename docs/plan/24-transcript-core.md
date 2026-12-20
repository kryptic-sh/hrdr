# 24 — Shared transcript core (Rust native + WebAssembly)

Status: **planned** — starts **after** plan 21 Slice 6a-1 is committed and
pushed; no slices implemented yet. Planning findings recorded 2026-12-20.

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

## Current-tree findings (verified before writing)

- **TUI native path.** `crates/hrdr-agent/src/transcript.rs` already defines the
  shared agent-side model (`Entry`, `EntryKind`, `apply_event`) used by the
  agent, panes, sub-agents, `transcript_log` and the TUI. TUI-only transcript
  behavior lives beside rendering in `crates/hrdr-tui/src/ui.rs`:
  `group_absorbs`, `tool_group_end`, `tool_group_head`, `tool_group_summary`,
  `tool_group_summary_block`, `thinking_summary_lines`, `human_duration` and
  `is_always_full_tool`. Non-empty `Reasoning` currently ends a tool group, and
  `edit`/`replace` are always full, so thinking blocks are not inside the
  expandable tool group today.
- **Hub PWA path.** `crates/hrdr-agent/web/hub/src/App.svelte` receives
  `HubEvent` values and separately builds `transcriptItems` in
  `renderHubEvent`/`getOrCreateToolCard`, including per-item reasoning, tool,
  assistant and notice state.
  `crates/hrdr-agent/web/hub/src/lib/TranscriptItem.svelte` renders those items
  individually (`<details class="reasoning-card">` and tool cards), with no
  activity grouping. `stream-core.js` and `presentation.js` are PWA-only helpers
  for stream retry/auth/session listing, not transcript semantics. This is the
  duplicate seam that currently allows the two UIs to drift.
- **Wire gap and timing.** `HubEvent` (protocol v5 in the current tree) has
  `ReasoningDelta { text }`, `ToolStart { id, name, args }`, `ToolOutput`,
  `ToolEnd { id, name, result, ok }`, `TextDelta` and other live events, but no
  reasoning duration/end metadata or canonical transcript-entry shape yet.
  `EntryKind::Reasoning { text, took_ms }` has live `took_ms` in Rust, while
  `transcript_log::Record` stores only reasoning text (and tool args/results)
  with no durations/timestamps. Plan 21 Slice 3/4 plans the canonical
  transcript-entry/live-state wire and persisted metadata; this plan must
  coordinate with that shape rather than introduce a second one.
- **TUI durable session files.** Regular sessions use a per-cwd session
  directory (`crates/hrdr-agent/src/session.rs`: `session_dir` /
  `session_file_path`) holding `<session-id>.json` session snapshots and the
  sibling `<session-id>.jsonl` append-only transcript written by
  `transcript_log::TranscriptLog` (`Record` lines, folded through the shared
  reducer), with sub-agent transcripts under the session's `subagents/` tree,
  owner-only permissions, torn-tail recovery, tail/prefix reading and `.zst`
  compression. Hub durable storage (plan 21 Slice 7) must converge on this same
  structure/format through the shared seam rather than inventing a hub-specific
  file layout or JSON/JSONL schema.
- **Crate dependencies.** `hrdr-agent` is a large crate with async/runtime and
  platform dependencies (`tokio`, HTTP, filesystem, etc.). A browser WASM build
  must not pull those in: the pure core needs either a separate dependency-light
  workspace crate or a strictly feature-gated module whose dependencies compile
  for `wasm32-unknown-unknown`. A new workspace member must follow the
  workspace's publishing/versioning conventions.
- **PWA build and embedding.** The PWA is Vite/Svelte 5 under
  `crates/hrdr-agent/web/hub/` with checked-in deterministic `dist/` assets
  embedded by `crates/hrdr-agent/src/hub/server.rs` through `build.rs`; CI
  checks build freshness (`scripts/check-build.mjs`) and runs Vitest and
  Playwright. The CSP currently has `script-src 'self'` (server and
  `scripts/serve-dist.mjs`); whether WASM compilation needs `'wasm-unsafe-eval'`
  in target browsers, the correct `.wasm` MIME type, service-worker
  cache/version handling and a reproducible checked-in WASM artifact must be
  verified in the design slice, not assumed.
- **Local toolchain observation (2026-12-20).** On this machine
  `wasm32-unknown-unknown` is an installed rustup target and a `wasm-bindgen`
  CLI exists at `~/.cargo/bin/wasm-bindgen`; `wasm-pack` is not installed.
  Neither `wasm-bindgen` nor another WASM binding crate is a workspace
  dependency yet, so any binding/glue choice is a new-dependency decision for
  the owner and CI must install its own target/tooling.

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

**Seam review leaks to clear (2026-12-20)** — see the backlog's "Seam review
findings": four hand-written `AgentEvent` copies (`Record`, `HubEvent`,
`event_json`, the fold) with drifted names and a hub-only event order;
provider-named replay fields in session JSON; `AgentEvent::History` used as a
save trigger; ACP tool titles as tool names; the hub's own transcript schema,
per-field truncation, injected gap notice, ring-as-history and child metadata; a
concrete path-attached `TranscriptWriter`, byte-offset backfill and turn-count
tail budgets. **A database backend is a planned possibility** (SQLite or a
database connection, owner 2026-12-20), so the storage interface is shaped for
one now, not only for files: positions are opaque cursors the backend defines (a
byte offset in JSONL, a row id in SQLite), never byte offsets in the seam's
types — today's tail-first resume and backfill pass a JSONL byte offset
(`BackfillSpec` `end_offset`, `read_transcript_prefix`), which is the first leak
to move; reads are by range and tail, not by scanning a file; session listing,
metadata (name, cost, timestamps), sub-agent run records and retention
(compression, purge) go through the backend too, since a database does them
differently; and the interface stays synchronous-or-async-neutral enough that a
network database connection fits. A test backend in memory proves the seam has
no file assumptions left. **The hub is only a network stack** (owner,
2026-12-20): authentication, connection and session routing, sync, delivery,
backpressure and reconnect. It holds no transcript semantics of its own — no
entry model, folding, grouping or history format; what it stores goes through
the same storage backend as a local session, and what it sends are the core's
canonical records. Any transcript logic now in `crates/hrdr-agent/src/hub/`
(replay-ring dedupe, history shaping, child-session transcript metadata) is an
audit finding to move into the core or the storage backend. Slice 1's audit
lists every current leak on both axes (symbol and file) and the change that
moves it behind the interface; the plan 21/24 seam review feeds it.

### Proposed seam contents (names provisional, settle in Slice 1)

- **Canonical entry model:** the shared `Entry`/`EntryKind`-equivalent types
  with stable ids, ordering, source/durability classification, streaming state,
  reasoning timing (`took_ms` and/or timing metadata), tool state and output,
  and the event/reducer operations that update entries. Keep the data model
  serializable across the WASM boundary and usable by hub history/backfill.
- **Activity grouping:** group consecutive thinking blocks and tool calls
  between actual chat outputs into one section per run. Boundaries close on
  normal assistant text (and defined user/turn/ask/system boundaries); empty
  assistant/reasoning markers are absorbed; the next thinking/tool run opens a
  new group. Decide whether `edit`/`replace` (currently always-full) join the
  group and how they render expanded. Group membership and boundaries are core
  decisions, never per-UI predicates.
- **Summary view:** aggregate thinking time across every thought in a group;
  compute tool/file counts (calls by name and/or distinct paths where args
  provide them, including read/edited counts and total tool calls) and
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
- **Timing and restoration:** persisted/forwarded timing metadata so live and
  restored TUI views and live/reloaded hub history can all compute the same
  thinking time. Coordinate the entry/timing fields with plan 21 Slice 3/4;
  never invent or estimate missing durations.

**Rendering boundary:** bespoke rendering includes terminal line layout and
wrapping, Svelte components/CSS (and future desktop/mobile hub UI shells),
Markdown parsing/sanitization/cache, diff syntax colouring, scroll
windowing/retention, keyboard/click handlers and expanded/collapsed state.
Everything that determines transcript entry structure, grouping, counts, timing
summaries or folding lives in the Rust core and is tested there.

## Slice order

### Slice 1 — Seam audit and WASM architecture decision (research/design)

- Inventory every transcript behavior currently in `hrdr-tui/src/ui.rs`,
  `hrdr-agent::transcript`, `transcript_log`, `hrdr-agent::session`,
  `App.svelte` and `TranscriptItem.svelte`, including entry folding, stable
  ids/ordering, reasoning/tool timing, grouping boundaries, summaries, streaming
  updates, restoration/backfill, child sessions, caps/truncation and
  rendering-only concerns. Mark which behaviors move into the core and which
  stay bespoke.
- Inventory the durable TUI session file contract (`session_dir` /
  `session_file_path`, session `.json` state, sibling `.jsonl` transcript,
  `subagents/` tree, record schema, append/torn-line/zstd/tail-prefix behavior,
  owner-only permissions) and specify the hub's `--state-dir` layout as the same
  tree/schema plus any hub-only metadata kept separate. Confirm the hub wire
  protocol remains only sync/network transport and never defines durable storage
  files.
- Choose the crate boundary, WASM bridge and renderer-neutral view contract with
  evidence: proposed pure workspace crate versus feature-gated `hrdr-agent`
  module; `wasm-bindgen` + JS glue versus a minimal raw WASM export/import ABI;
  JSON/serde versus a compact binary boundary; batched snapshots versus
  incremental events across the boundary. Measure compile feasibility, artifact
  size, boundary overhead and browser support, and check that the contract also
  fits future desktop/mobile hub renderers, not just Svelte. Explicitly list any
  new dependencies needing owner approval.
- Verify the browser/embedding path: `wasm32-unknown-unknown` build in CI,
  reproducible/checked-in artifact, serving `.wasm` with the correct MIME,
  embedding by `build.rs`, service-worker cache/version update, Playwright in
  headless Chromium, and the exact CSP impact (`script-src 'self'` versus
  `'wasm-unsafe-eval'` or another policy). Do not weaken CSP without checking
  what the WASM runtime actually requires.
- Settle the canonical wire/event and timing-metadata relationship with plan 21
  Slice 3/4, including live streaming vs history/reload and offline PWA cache.
- Report the concrete API/type sketch, migration sequence, trade-offs and open
  decisions before implementation begins.

**Done when** the owner has a concrete shared-core design and the remaining
architecture/dependency/CSP decisions are settled; no transcript behavior is
duplicated in a new implementation.

### Slice 2 — Extract the pure Rust transcript core and durable format seam

- Create the core crate/module with only pure dependencies and both native and
  `wasm32-unknown-unknown` compiles. Move/share `Entry`, `EntryKind`, the event
  reducer, canonical stable identity/ordering, activity grouping, summary
  computation, view projection and canonical transcript serialization out of
  UI-specific code.
- Put the durable session JSON/JSONL schema and writer/reader/fold contract
  (session directory naming/layout, record framing, atomic append, torn-line
  recovery, compression, tail/prefix reading, owner-only permissions, sub-agent
  file placement) behind one shared native-facing API used by both TUI and hub,
  while keeping browser WASM pure (no filesystem calls). Preserve TUI-format
  compatibility and provide fixtures/golden files proving both writers produce
  byte-compatible records and both readers accept the same files.
- Keep compatibility re-exports where existing callers need them; move code in
  one step and change behavior in another where practical. Add native Rust tests
  for every entry kind, group boundary (including thinking followed by repeated
  thinking/tool calls and closing on assistant text), timing aggregation,
  tool/file counts, streaming snapshots, truncation, restored state and durable
  JSON/JSONL round-trips/migrations.
- Add a `cargo check --target wasm32-unknown-unknown` gate for the pure core
  crate (and the chosen bridge crate when it exists).

**Done when** the pure core builds natively and for WASM, owns the canonical
transcript behavior/structure, and TUI and hub share one durable session
JSON/JSONL format and storage API with no UI/platform dependency in the pure
core.

### Slice 3 — TUI consumes the shared core

- Replace TUI-local grouping/summary predicates and helpers in
  `crates/hrdr-tui/src/ui.rs` with the core view model and APIs. Keep terminal
  rendering, layout/wrapping, styles, glyphs, click handling and expansion state
  in the TUI.
- Render the unified activity section: thinking blocks and tool calls between
  chat outputs in one expandable group, summary with aggregate thinking time and
  tool/file counts, expanded children in original order. Preserve existing tool
  failure/running marks, edit/replace decisions and keyboard/mouse behavior.
- Migrate/retain tests proving rendering uses the shared core; add parity cases
  for multi-thought/multi-tool sections and streaming-to-closed transitions.

**Done when** the TUI has no duplicate transcript grouping/counting logic and
its rendered transcript behavior is driven by the shared core.

### Slice 4 — WASM artifact, loader, embedding, CSP and service worker

- Compile the core (and the chosen minimal bridge) to WASM with a deterministic
  checked-in/build-integrated pipeline under `crates/hrdr-agent/web/hub/` or the
  Rust workspace as chosen in Slice 1. Wire `scripts/build.mjs`,
  `scripts/check-build.mjs`, `build.rs` embedding, `.wasm` MIME serving, CSP
  policy and service-worker cache/versioning; add the required CI toolchain
  setup.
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
  shared storage seam from Slice 2: write the same session directory tree and
  file names, session `.json` snapshots and append-only `.jsonl` transcript
  records (including child/sub-agent transcript placement, stable ids, timing
  metadata, owner-only permissions, atomic/torn-line handling, compression and
  retention) that regular TUI sessions use. Do not introduce a hub-only durable
  JSON/JSONL schema or file layout.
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
- Consume canonical transcript entries/events and timing metadata from the hub
  wire/history (coordinate plan 21 Slice 3/4; update protocol/changelog/docs in
  the same slice as needed). Ensure live streaming, reconnect, history reload
  and offline cache all reconstruct identical groups/summaries; child-session
  transcripts use the same core.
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

1. **Crate boundary:** extract a new pure workspace crate or feature-gate a
   module inside `hrdr-agent`; decide publishing/versioning and how existing
   `transcript`/`transcript_log` imports are preserved or migrated.
2. **WASM bridge and new dependencies:** `wasm-bindgen` + generated JS glue
   versus a minimal hand-written WASM ABI; serde JSON versus compact binary
   boundary; whether `wasm-pack` or another build dependency is added. Any new
   crate/npm dependency needs owner approval.
3. **Where the reducer runs in the hub/PWA path:** browser WASM folding live/
   cached events, hub server projecting the same core view model for history, or
   both with a contract test ensuring identical output. Decide streaming
   batching/snapshot strategy and offline cache representation.
4. **Durable hub storage mapping:** confirm the hub `--state-dir` contains the
   same `sessions/<cwd-slug>/<id>.json`/`.jsonl` tree and `subagents/` layout as
   TUI data, how TUI-written sessions are discovered/imported into a hub,
   identity/merge rules when the same session is seen from multiple nodes, and
   whether hub-only metadata (cursor/epoch/retention state) lives in separate
   hub files or companion fields rather than altering the TUI session schema.
   Decide concurrent TUI/hub writer locking and crash-recovery ownership.
5. **Wire coupling:** which parts land with plan 21 Slice 3/4 canonical
   entries/timing fields and protocol version, and whether WASM consumes raw
   wire events or canonical entries/view-model frames. Avoid a second wire
   shape; the wire is sync/network transport only, never durable storage.
6. **Summary wording/layout split:** core returns structured counts + canonical
   summary text versus each renderer composing text; pluralization, file-count
   semantics (calls versus distinct paths) and whether `edit`/`replace` join the
   folded activity section.
7. **WASM CSP/build policy:** exact CSP directive needed for WebAssembly in the
   hub PWA and how to keep it strict, deterministic artifact generation and
   cross-platform/CI build reproducibility, and cache invalidation in the
   service worker.
8. **Persistence and restored timing:** whether reasoning `took_ms`/tool timing
   is persisted in `transcript_log::Record` and hub history now or as part of
   plan 21 Slice 3/4; how missing/legacy timing displays without inventing a
   value.
9. **Initial core scope:** whether the first extraction covers the full
   canonical transcript entry model and activity grouping only, or also moves
   existing TUI grouping/summary behavior for all entry kinds in the same pass.

## Considered and deferred

- **A JavaScript/TypeScript transcript core shared by the PWA only** does not
  unify the Rust TUI and would leave two implementations; rejected as a solution
  to the drift problem, though PWA-only helpers for rendering/scroll remain
  acceptable.
- **Server-only projection with no WASM** is a fallback if WASM embedding/CSP
  costs outweigh the benefit; it would still unify via the Rust core but make
  offline client-side transcription harder. Evaluate in Slice 1 before
  committing to WASM.
- **A separate hub durable JSON/JSONL format or event store** is rejected: the
  hub writes the same session directory layout and JSON/JSONL files as regular
  TUI sessions through the shared seam, keeping its wire protocol for
  synchronization/network transport only.
- **Reimplementing grouping independently in both UIs with a shared golden
  fixture alone** is not the seam: tests catch obvious drift but the behavior
  still lives twice. Use it only as an additional drift guard.
