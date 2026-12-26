# 24 — Shared transcript core (Rust native + WebAssembly)

Status: **in progress** — design, measurements and decisions are in
[transcript-core.md](../transcript-core.md); open owner calls are in
[transcript-core-open-decisions](../backlog/transcript-core-open-decisions.md).
Slice 1 and 2a-1 (2026-12-21) created `hrdr-transcript` and moved the entry
model, reducer and transcript queries into it with a wasm32 check in CI; 2a-2
(next) moves `Record` and its fold. The core still reads `Timestamp::now()`
(`Entry::now`, the reducer's `ToolStart` arm and `finish_open_reasoning_at`): it
builds for wasm32 but would trap at runtime there until the injected-time step
lands. Remaining build slices are below and tracked in
[shared-transcript-core](../backlog/shared-transcript-core.md).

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
  event times are a later step than the move (log lines already carry the time,
  stamped at the log: [state](../transcript-core.md#stable-identity-and-time)).
  Add native Rust tests for every entry kind, group boundary (including thinking
  followed by repeated thinking/tool calls and closing on assistant text),
  timing aggregation, tool/file counts, streaming snapshots, truncation,
  restored state and durable JSON/JSONL round-trips/migrations.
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
