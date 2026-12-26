# Shared transcript core (Rust native + WebAssembly)

Status: **in progress** — design, measurements and decisions are in
[transcript-core.md](../transcript-core.md); the one owner call still open is
the TUI download path in
[transcript-core-open-decisions](../backlog/transcript-core-open-decisions.md).
Slice 1 and 2a-1 (2026-12-21) created `hrdr-transcript` and moved the entry
model, reducer and transcript queries into it with a wasm32 check in CI; 2a-2
(next) moves `Record` and its fold. Remaining slices and their order are below;
Display Slice A (one wrapper definition with one cleaner) is being written now
and is not a prerequisite for [agent-seam](agent-seam.md) slice 1.
[agent-seam](agent-seam.md)'s slice 1 depends on 2a-2, slices 2b, 2c and 2e; its
slice 2 adds the durable record fields (2d); its hub slices need the storage
seam (Slice 2 below).

## Slice order

### Slice 2a-2 — Move `Record` and its fold (move only)

- Move `Record`, `EndStatus`, `TranscriptCost` (except `apply_to`),
  `Record::from_event`/`as_event`/`timestamp`, `Line`, `merge`, `delta_len`,
  `fold_lines` and the read/fold helpers into `hrdr-transcript` (`event.rs`,
  `transcript.rs`, a moved record/fold module); add `serde_json` to
  `hrdr-transcript`. Re-export from `hrdr-agent` so callers do not churn. Keep
  `TranscriptLog` and byte I/O in `hrdr-agent`.
- No field, format or behaviour changes: existing golden/fold tests and fixtures
  pass unchanged; native and wasm32 builds pass.
- **Needed by:** [agent-seam](agent-seam.md) slice 1, stamped slices below,
  display Slice A.

### Slice 2b — Stamped core `Event`

- In `hrdr-transcript`: `Event { seq: u64, at_ms: i64, body }` — the one stamped
  canonical event [agent-seam](agent-seam.md) carries unchanged; live events
  always carry `seq` and `at_ms`, while legacy unstamped lines parse without a
  stamp (no placeholder) — plus `AgentRef { Main, Sub(SubagentId) }` and
  `EntryKey { agent, seq }`. Add `seq` and `first_at_ms` to `Entry` and set
  `Entry.time` from the stamp when present.
- Remove `Timestamp::now()` from the event reducer and
  `finish_open_reasoning_at`; compute thinking time from the next canonical
  event's `at_ms`: `took_ms = (next.at_ms - thought.first_at_ms).max(0)`. Legacy
  unstamped events get no duration (no placeholder). Coalescers keep the first
  stamp.
- **Done:** live and restored folds give the same `took_ms`; zero or backward
  wall-clock is clamped; opening entries receive keys from their opening
  sequence; no clock read in the reducer.
- **Needed by:** [agent-seam](agent-seam.md) slices 1–2, display Slice B,
  [hrdr-mcp](hrdr-mcp.md) and [hrdr-acp](hrdr-acp.md).

### Slice 2c — Per-agent `StampSource` and producers

- New `crates/hrdr-agent/src/stamp.rs` with `StampSource` and `StampedEvent`;
  `Agent::run` wraps its callback once for main and sub-agents alike (`seq`
  advances only for canonical transcript events). `AgentEntry` holds the same
  `Arc<StampSource>` so out-of-band records (`record_live_notice`,
  `record_parked_tool_end`, `open_tool_ends`/`end_open_tools`,
  `Router::deliver`'s `PeerRelayed`, switch/idle/compaction direct records)
  share the counter. Keep `recorded_at: Instant` for file watching separate from
  the wall-clock stamp.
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
  elsewhere, existing writer output byte-identical. This slice is being written
  now; it changes no user-visible output.
- **Needed by:** display Slice B/C and ACP; not [agent-seam](agent-seam.md)
  slice 1.

### Slice 2e — `hrdr run --json` stamps

- `event_json` in `apps/hrdr/src/headless.rs` carries `seq` and `at_ms` on every
  canonical event line, including `prompt`/`steer` and peer events; `TurnDone`
  keeps the existing done emitter without inventing a canonical sequence.
  `event_json` keeps its own documented schema (the one remaining separate event
  shape), and slice 1 of [agent-seam](agent-seam.md) makes the module a
  rendering layer over `SessionEvent`/`Record` rather than an independent
  `AgentEvent` match. **Needed by:** [agent-seam](agent-seam.md) slice 1.

### Display Slices B/C

- **Display Slice B:** `Entry::display()` / `DisplayEntry` returns cleaned text
  for every variant; TUI `ui/assembly.rs` cached-body closures,
  `DynamicBody::Reasoning`, `find_hits` and `transcript_to_text` use the
  projection. Stored `.json`, `.jsonl` and model messages remain raw; Slice E
  seals raw text behind the core after [transcript-core](transcript-core.md)'s
  view model lands. **Needed by:** [transcript-core](transcript-core.md) Slices
  3 and 6 and [hrdr-acp](hrdr-acp.md) slice 2; not [agent-seam](agent-seam.md)
  slice 1.
- **Display Slice C:** `/export` (`conversation_to_markdown`/
  `conversation_to_json`) and person-facing `hrdr run` strings clean through
  `strip_for_display` before truncation; `hrdr run --json` stays raw for machine
  consumers, documented explicitly. **Needed by:** [agent-seam](agent-seam.md)
  slice 4.4 (`/export`) and `hrdr run`'s person-facing output; not
  [agent-seam](agent-seam.md) slice 1.

### Slice 2 — Durable format and storage seam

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
  session directory (a format change, no migration).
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

**Format owner.** This slice owns the node-partitioned durable format contract;
[agent-seam](agent-seam.md) slice 5.2 implements it against it, and
[hub-tui-parity](hub-tui-parity.md) Slice 7 keeps only what is its own (hub-only
state, retention, permissions) — one Done, here.

- Implement hub durable storage (`--state-dir`,
  [hub-tui-parity](hub-tui-parity.md) Slice 7) through the shared storage seam
  from Slice 2, laid out per node as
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
- Remove/replace any parallel hub event-log persistence proposed in
  [hub-tui-parity](hub-tui-parity.md) Slice 7 with this seam, updating
  [hub-tui-parity](hub-tui-parity.md) and tests accordingly. Cover hub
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
  not truncated per field (coordinate [hub-tui-parity](hub-tui-parity.md) Slice
  3/4; update protocol/changelog/docs in the same slice as needed). Ensure live
  streaming, reconnect, history reload and offline cache all reconstruct
  identical groups/summaries; child-session transcripts use the same core.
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
