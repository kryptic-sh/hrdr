# Transcript core

The shared transcript core: which transcript behaviour lives where today, what
moves into one pure-Rust core used natively by the TUI and as WebAssembly by the
hub PWA (and later desktop and mobile hub renderers), and the measurements and
decisions behind its shape. The durable file contract it has to keep is in
[sessions.md](sessions.md#on-disk-layout).

The behaviour inventory and the measurements dated 2026-12-21 were read on the
tree or measured on scratch copies of the code, not on a product build. The
Slice 4 S4-A measurements dated 2027-01-01 were taken on the product build and
the checked-in artifact.

## Direction and boundaries

**Direction (owner, 2026-12-20):** one pure-Rust core owns transcript entry
folding, canonical structure, grouping (pending activity sections of thinking
blocks and tool calls, boundaries, completed/streaming state), summary
computation (aggregate thinking time, tool/file counts), stable
identities/ordering and serializable view data. The TUI consumes it natively and
the hub PWA through WebAssembly; future desktop/mobile renderers consume the
same seam. Every renderer keeps only bespoke presentation: layout, styling,
Markdown sanitization/cache, diff colour, click/keyboard handling, scroll
windowing and expanded/collapsed view state.

**Durable storage boundary (owner, 2026-12-20):** the hub uses the same shared
seam and session directory structure, JSON session state and JSONL transcript
records as regular TUI sessions; the hub wire protocol is sync/network transport
only, not a second durable format. Files written by either TUI or hub are
interchangeable and readable by both.

**Backend-agnostic.** The core knows no storage/transport backend (local JSON +
JSONL today, a different store or the hub wire/SSE/WASM cache later) and no
model backend: native providers and ACP agents feed one canonical event shape,
with provider-specific replay data carried as opaque fields the core never
interprets. The hub is only a network stack (auth, connection/session routing,
sync, delivery, backpressure, reconnect); transcript semantics and durable
storage go through the shared core/backend. A database backend is a planned
possibility, so positions are opaque cursors defined by the backend, never byte
offsets in the seam's types; reads are by range/tail, and session listing,
metadata, sub-agent run records and retention go through the backend too.

**Rendering boundary:** terminal layout/wrapping, Svelte components/CSS and
future desktop/mobile shells, Markdown parsing/sanitization/cache, diff colour,
scroll windowing/retention, input handlers and expansion state stay bespoke;
everything determining entry structure, grouping, counts, timing summaries or
folding lives in the Rust core and is tested there. Code-block syntax
highlighting moved into the core (2027-01-01): it is a transcript concern one
grammar set answers for both frontends, so `hrdr-transcript`'s `highlight`
feature colours the spans and each renderer only paints them.

**One-source-of-truth boundary (2027-01-02, Slice 7).** A new entry kind, a
stat, a diff view, an ask card or a child transcript is added to
`hrdr-transcript` first — the entry shape, the reducer rule, grouping, counts,
timing, the serialized view and their tests — and only then rendered in each
frontend: the TUI's blocks, the PWA's Svelte components and a future desktop or
mobile shell all paint what the core reports. A renderer never derives section
boundaries, tool/file counts, thinking time or an entry's stable identity for
itself: a renderer doing that arithmetic is the drift the
[golden parity fixtures](#golden-parity-fixtures) exist to catch, and the fix
belongs in the core. What stays with each renderer is listed under each
frontend's **Bespoke** entry in the [behaviour inventory](#behaviour-inventory).

**Considered and deferred:** a JavaScript/TypeScript transcript core shared only
by the PWA does not unify the Rust TUI and leaves two implementations (rejected
as a solution to drift; PWA-only rendering/scroll helpers remain acceptable); a
server-only projection with no WASM was declined (owner, 2026-12-21) in favour
of `wasm-bindgen`, because it gives the hub its own projection and leaves an
offline PWA unable to fold its cache; a separate hub durable JSON/JSONL format
or event store is rejected in favour of the shared session layout; and
reimplementing grouping independently in both UIs with only a shared golden
fixture would still leave the behaviour twice (the fixture is only an additional
drift guard).

## Behaviour inventory

"Core" means pure data and rules: no I/O, no clock, no terminal, no DOM.
"Storage" means the native storage backend (the JSONL files today). "Bespoke"
stays with each renderer. "Hub-only" is network-stack state.

### `crates/hrdr-agent/src/transcript.rs`

- **Core:** `Entry` and `EntryKind` (every variant, and the
  `{"kind","data","time"}` serde shape); `apply_event` and `TranscriptMutation`
  (text and reasoning coalescing onto the open tail entry — text not into a
  block `close_open_text` has closed, which is how a retry keeps a restreamed
  reply a block of its own — empty deltas opening nothing, any non-reasoning
  event closing an open thought, `ToolOutput`/`ToolEnd` landing on the newest
  open call with that id through `open_tool`, unknown ids ignored, `Notice` as
  `System`, `PeerDelivered` as a received peer entry, `PeerRelayed` as a sent
  peer entry, `Steered` as `User`, `Usage`/`Quota`/`History`/`TurnDone`/
  `TodoUpdated` folding to nothing); `finish_open_reasoning(_at)` (thinking
  time); `close_open_text` and `apply_retry_boundary` (see below);
  `settle_restored_entries`, `settle_restored_entries_with_reason`,
  `settle_interrupted_entries` and `settle_open_entries`; the queries
  `message_text`, `find_hits` and `transcript_to_text`; tool classification
  `tool_display`, `ToolDisplay`, `ToolBody`, `extract_shell_command`,
  `arg_details`, `detail_value` and `read_args_summary`.
- **A reply block can be closed (2027-01-01):** `Entry::closed` is a
  process-local, never-persisted flag (like `id`), and `close_open_text` closes
  the assistant block at the transcript's tail so the next text delta opens one
  of its own. Nothing renders differently; the flag only decides where the next
  delta lands. The retry boundary is the one live case, and it ends both blocks
  a broken stream can leave open — `apply_retry_boundary` closes the reply block
  at the tail _and_ settles the thought still streaming at the retry's own time,
  so the next attempt's reply and thinking are blocks of their own instead of
  gluing onto the partial reply and onto a thought that would measure the whole
  retry wait. One function, called by both folds: `AgentEvent::Retry` folds to
  no row and calls it live, and `Record::Retry` is a line that folds to no row
  and calls it in `fold_lines` — its own `at_ms` is the instant the retry
  happened, since a boundary takes no line stamp — which is what makes the
  boundary (reply and thought alike) survive the resume and the hub PWA's fold
  (both go through `fold_lines`).
- **Changes on the way in:** the reducer built in `hrdr-transcript` no longer
  reads the wall clock — `apply_event` stamps from the event's own `seq` and
  `at_ms`, and `finish_open_reasoning_at` measures thinking time from the
  thought's `first_at_ms` to the next event's `at_ms`. What still reads it here:
  `Entry::now`, the thin `hrdr_agent::apply_event` wrapper, which stamps the
  current time and a scan-derived sequence until the per-agent stamp source
  replaces it, and `hrdr_agent::finish_open_reasoning`; `tool_display` formats
  paths through `hrdr_tools::display_path`, which picks separators by
  `cfg!(windows)`, the platform of the process doing the rendering, where it has
  to be the platform of the machine the agent ran on.
- **Replaced:** `EntryId` (a process-global `AtomicU64`, never persisted) by a
  stable key; see [identity](#stable-identity-and-time).
- **Bespoke:** `content_hash`, `kind_hash`, `refresh_hash` and
  `fold_content_hash`, which are the TUI's render-cache keys (a `DefaultHasher`
  over content, process-local).
- **Dead:** `TRANSCRIPT_TOOL_BODY_MAX` has no user in the tree.

### `crates/hrdr-transcript/src/`

- **Moved:** `Record`, `EndStatus`, `TranscriptCost`, `Record::as_transcript`,
  `Record::timestamp`, `merge`/`delta_len`, `fold_lines`, `Line`, `error_notice`
  (`record.rs`), `PeerIdentity` (`peer.rs`), and `Harness`/`DeliveryShape`
  (`harness.rs`).
- **Built (2026-12-29):** the stamped core types `Event { seq, at_ms, body }`,
  `EventBody`, `AgentRef` (`Main`, or `Sub(SubagentId)`),
  `EntryKey { agent, seq }` and `SubagentId` (`event.rs`); the clock-free
  `apply_event` and its stored-line path (`transcript.rs`), which fill `seq`,
  `first_at_ms` and the wire `time` from the event's stamps; and
  `finish_open_reasoning_at`, which measures a thought's `took_ms` from its
  `first_at_ms` to the next event's `at_ms`. A legacy line — without a stamp or
  with log-arrival `at_ms` alone — carries no canonical stamp and folds with
  `took_ms` `None`.
- **Built (2026-12-30):** the unified activity view model (`activity.rs`) — the
  `ActivitySection`, `ActivitySummary` and `ActivityToolCount` view types plus
  `activity_role`, `activity_section_at`, `activity_section_head`,
  `activity_sections`, `human_duration`, `is_activity_member` and
  `is_always_full_tool`. It owns the boundaries between thinking/tool activity
  sections and chat outputs, the absorbed empty entries, aggregate thinking
  time, distinct-path counts for the built-in file tools versus call counts for
  other tools, the settled/failed state and the formatted summary segments; the
  types are serializable for the WASM edge.
- **Built (2027-01-01):** the summary reports only what has settled
  (`ActivitySummary`): the settled thoughts' aggregate time
  (`has_settled_thoughts`), the settled calls' counts (`tools`) and `all_ok`,
  with `sections`/`text` in the past tense and `mark` returning `ActivityMark`
  (`NothingSettled`, `Ok`, `Failed`). A member still in flight contributes
  nothing and the summary takes no wall-clock input, so neither renderer
  animates or ticks the summary line; in the TUI, live state lives on each
  member's own row, on the turn status row and on the summary line's live tail,
  which the renderer derives rather than the summary.
- **Built (2027-01-02):** every built-in tool has an English count.
  `tool_action` maps each built-in tool's name to a past-tense verb and a
  countable noun (with `has_for` for the "searching for" family), so
  `ActivityToolCount::text()` reads `Ran 2 commands`, `Updated 1 memory`,
  `Delegated 1 sub-agent` instead of falling back to `{name} {count}`; an
  unmapped tool (an MCP tool) still reads `{name} {count}`. Each summary segment
  is capitalised as its own statement (`capitalize_first` in `label.rs`).
  `ActivitySummary` stays deterministic — it counts settled members only and
  takes no clock — so the in-flight tail of an updating section is renderer
  state: the TUI's `section_live_phrase` (`ui/working_line.rs`) reads the same
  `tool_action` progressive verb and noun plus `hrdr_app::tool_display`.
  `summary_text` crosses the WASM bridge with the capitalised wording, and the
  golden parity fixtures pin it.
- **Built (2027-01-01):** `ActivitySectionState` — the three-state expansion
  model (`Collapsed`, `Listed`, `MemberOpen`) with its transitions (`of`,
  `is_listed`, `has_open_member`, `summary_toggled`, `member_toggled`), which
  the TUI drives in `crates/hrdr-tui/src/app/activity_list.rs` and the hub PWA
  can read for its own member list. The section's view state (which section is
  listed, which member bodies are open) stays with each renderer.
- **Built (2027-01-01):** the shared code-block highlighter (`highlight.rs`,
  behind the crate's `highlight` feature, on by default nowhere): syntect's
  bundled syntax set and two themes selected by `HighlightTheme` (`Dark` is
  `base16-ocean.dark`, the TUI's; `Light` is `base16-ocean.light`).
  `highlight_code(lang, content, theme)` returns rows of
  `HighlightSpan { fg: HighlightColor, text }` — the core's own style type, so
  no syntect type crosses the seam — and `has_grammar(lang, content)` says
  whether a grammar claimed the block (the info string, else the first line,
  else plain text). `HighlightCache` keeps the incremental streaming path the
  TUI paints from. The TUI's `hrdr-app` re-exports these under its old path; the
  hub PWA gets the same spans through the WASM export.
- **Built (2027-01-02, Slice 6 part 2 — continuation records):** a large tool
  payload is split instead of truncated. `Record::ToolStartContinuation` /
  `Record::ToolEndContinuation` carry the rest of a `ToolStart.args` or
  `ToolEnd.result` whose head record holds the first piece;
  `split_tool_payload(record, max_payload_bytes)` cuts a tool record into its
  head plus pieces of at most `max_payload_bytes` on UTF-8 character boundaries,
  and `rejoin_continuations` folds each piece back onto its head, yielding a
  continuation that has no head to extend (torn head, wrong `id`) as an error
  the caller counts as skipped. `fold_lines` folds through it, so a split
  payload folds to the transcript the one unsplit record folds to, and a
  headless continuation costs only that piece. The durable writer
  (`TranscriptLog`) splits at `TOOL_PAYLOAD_LINE_MAX_BYTES` (32 KiB), the head
  line taking the canonical stamp and a continuation none, and `read_records`
  rejoins so a record list holds one logical record per event; a single unsplit
  record written before continuations folds unchanged. The hub wire is not
  changed: `HubEvent` and `bound_hub_event`'s per-field truncation remain until
  the canonical-record protocol bump (`agent-seam` slice 5.1).
- **Built (2027-01-02, Slice 7):** the golden parity fixture suite — the fixture
  file and `parity_tests.rs` that folds it natively, pinning the view model
  (entries, stable ids, thought timings, section boundaries, summary counts and
  the summary line) for the same cases the hub PWA folds through the WASM module
  and in Chromium; see [golden parity fixtures](#golden-parity-fixtures).
- **Built (2027-01-01, Slice 4 S4-B part 1):** the incremental seams — the
  reducer's `EntryOp` (`Push`, `AppendText`, `AppendResult`, `SettleThought`,
  `Replace`) and `TranscriptMutation.ops`, the entry operations in the order the
  reducer applied them, beside `earliest_dirty`; `TranscriptMutation`'s
  constructors `changed` and `settle_open_reasoning`, the latter folding a
  row-less event's settle and reporting its `SettleThought` op
  (`transcript.rs`); and `activity_sections_delta` with its
  `ActivitySectionDelta { from, sections }`, the cached section tail a change
  invalidated (`activity.rs`).

### `crates/hrdr-transcript-wasm/src/`

- **Built (2027-01-01, Slice 4 S4-A; patch made incremental at S4-B part 1):**
  the `wasm-bindgen` bridge over `hrdr-transcript`, compiled as both `cdylib`
  and `rlib` and pinned to `wasm-bindgen =0.2.131`. `TranscriptState` holds the
  entries and the activity sections cached for them, and calls the core
  (`apply_event`, `activity_sections`, `activity_sections_delta`, `fold_lines`);
  it carries no transcript logic of its own. The JS-facing `Transcript` class
  exports `new` (create), `apply(event_json)` (one stamped `Event` in,
  incremental patch JSON out), `fold(jsonl, fallback_time_ms)` (canonical JSONL
  in, full view JSON out: entries, sections, `skipped`, `cost`), `view()` (the
  full view, the snapshot a cold load calls), and wasm-bindgen's generated
  `free()`.
  - **The `apply` patch (S4-B part 1, 2027-01-01):** `earliest_dirty` (the
    earliest entry index the event changed, or `null`), `entry_ops` in
    application order — `push {index, entry}`, `append_text {index, delta}`,
    `append_result {index, delta}`, `settle_thought {index, took_ms}`,
    `replace {index, entry}` — and `sections_from` plus `sections`, the activity
    sections replacing the consumer's cached list from `sections_from` on. A
    streamed text, reasoning or tool-output chunk therefore crosses as its delta
    alone, and only the sections from the first section that may have changed
    are serialized. The core reports both seams: `TranscriptMutation.ops`
    (`EntryOp`) and
    `activity_sections_delta(&transcript, previous, earliest_dirty)`.
  - **Each section carries its summary line (2027-01-01, Slice 6 part 1):** a
    section crosses as the core's `ActivitySection` plus `summary_text`,
    `ActivitySection::text()` — the settled thinking time and the tool/file
    phrases the core renders, so a renderer paints the line instead of
    re-deriving it from the summary counts. The summary counts only what has
    settled, so `summary_text` is empty until a member finishes and never reads
    the wall clock; live state (the spinner, a running member's own row and the
    running-turn turn status row) is the renderer's. That grew the artifact to
    1,817,034 bytes wasm with the JS glue unchanged at 14,456 bytes (no export
    changed). The hub stamps each event's envelope `ts` in unix seconds
    (`unix_now_secs()` in `crates/hrdr-agent/src/hub/client.rs`), so a hub-timed
    thought's `took_ms` is a whole number of seconds and a sub-second thought
    renders `Thought for 0s`; the hub's replay delta-run fold (`fold_delta_run`
    in `crates/hrdr-agent/src/hub/server/store.rs`) stamps a merged run with the
    last event's envelope, so a reload can settle a thought to a different
    duration than the live stream showed.
  - The host injects the fallback unix-millisecond time for legacy unstamped
    lines; the bridge never reads a clock. Invalid event JSON and a
    `fallback_time_ms` that is not a safe integer or not a representable
    timestamp are not silently swallowed: they return/throw an error naming the
    bad input. Malformed JSONL lines are counted in the view's `skipped`
    instead, and a parsed `at_ms` outside jiff's timestamp range is not refused
    — the entry keeps the raw `first_at_ms` and its `time` falls back to the
    injected time (the fallback time in `fold`, the Unix epoch in `apply`).
    Native unit tests exercise the JSON boundary, including each error path
    reachable from the bridge's input (`ViewJson` and `State` cannot be
    triggered: the reducer only reports indices the state holds, and the view
    and patch types are plain data); the hub's `tests/transcript-wasm.test.js`
    loads the built module under Node and checks that the invalid inputs throw
    `Error` objects.
- **Built (2027-01-01):** the bridge also exports the free function
  `highlight_code(lang, code, theme)` over the core's shared highlighter: rows
  of styled spans as JSON
  (`{"lines":[[{"fg":"#rrggbb","text":"…"}]],"plain":false}`, with `plain` true
  when no grammar claimed the block) and a JS `Error` for a theme other than
  `"dark"`/`"light"`. It holds no highlighting logic of its own. The hub's
  `tests/highlight.test.js` loads the built module in its jsdom test (the
  renderer needs a DOM for `DOMPurify`) and drives the Markdown renderer with
  it.

### `crates/hrdr-agent/src/transcript_log.rs`

- **Storage:** `TranscriptLog` (exclusive `create`, resuming `append`, the
  `COALESCE_BYTES`/`COALESCE_AGE` buffer, `append_line`'s whole-line-or-rollback
  write, the `torn` flag, flush on `Drop`), `append_all`, `ends_mid_line`
  (shared, in `trust.rs`), the `.zst` paths and `decompress_zst_to_path`,
  `inspect_transcript_retention`, `text_lines`, `read_transcript_tail`,
  `visit_lines_rev`, `last_cost_before`, `read_transcript_prefix`,
  `read_transcript(_with_cost)`.
- **Leaks to move behind the storage interface:** the byte offset in
  `TailTranscriptLoad.prefix_end_offset` and `BackfillSpec`, and the tail budget
  counted in turns (`DEFAULT_TAIL_RESUME_TURNS`) where the hub needs a size
  budget.

### Elsewhere in `hrdr-agent`

- **Core:** the aside ordering in `log_event_on_entry` and
  `close_reasoning_stream` (`registry/record.rs`): a `Notice` or `PeerRelayed`
  that lands mid-thought is held and written before the event that closes the
  thought, so the thought is not split. Only the registry log and the `.jsonl`
  see that order today; the hub forwarding gets the raw order. The delegation
  rule in `apply_replayed` (`pane.rs`): a `task` call's streamed output is not
  shown in the parent and its result reads `↳ delegated to <label>`.
- **Storage:** `session/` (`state.rs` snapshot schema and `persisted_messages`,
  `lock.rs` locks, `mod.rs` `load_path_tail_first`, `fork`, `list_sessions`,
  `retention.rs` retention and the sub-agent sweep) and `attachment_store.rs`.
  The schema types hold `hrdr-llm` messages, so they cannot join a browser
  build; the browser never needs them.
- **Bespoke (TUI view window):** `Pane::prune_transcript`, `prepend_transcript`,
  `replace_transcript`.

### `crates/hrdr-tui`

- **Core (consumed from `hrdr-transcript`, 2026-12-30):** the unified activity
  sections and their summary rules now live in `activity.rs`; the TUI has no
  duplicate grouping/counting logic and renders the shared section (summary
  block, expanded thoughts/tool calls in original order, absorbed empty
  assistant turns counted for message jumps). `human_duration` moved to the
  core.
- **Bespoke:** `thinking_summary_lines` (the core's mark glyph, the colours and
  the wrapping; the summary counts only settled work, so it holds no live
  elapsed time), `activity_summary_block` and `summary_lines` (the mark, the
  muted segments with `theme.faint` dots, and the live tail of an updating
  section from `section_live_phrase` in `working_line.rs`, which the core's
  settled-only `ActivitySummary` does not carry), the member rows and gap rows
  (`activity_member_row_block`, `activity_list_separator_block`) and
  `tool_call_block` (chunk descriptors and dynamic summary materialization),
  `entry_block_kind`, `lighten_block_bg`, the assembly walk and incremental
  suffix restart (with distinct summary/member-row/gap/body chunk targets for
  clicks and scroll pins), the expansion state (`activity_list.rs`: the
  section/member transitions and the keyboard cursor; `App::tool_groups`/
  `open_entries` hold the state; `/verbose`, `/thinking`),
  `App::prune_scrollback` (which keeps the leading `Header`/`Notice` intro,
  through the shared `hrdr_agent::scrollback_eviction` window rule), and every
  `App::push_entry` chrome entry.
- **Replaced:** `App::forward_agent_event_to_hub` (`app/hub.rs`), which drops
  `PeerDelivered`, `PeerRelayed`, `TodoUpdated`, `TurnDone` and most `Usage`
  fields.

### Hub PWA (`crates/hrdr-agent/web/hub/src`)

- **Core (consumed since 2027-01-01, Slice 6 part 1):** every hub stream event
  that carries a transcript record is folded by the loaded core — `apply` per
  live event, whose patch (entry pushes, text and result appends, a thought's
  settle, a tool call's end, the changed section tail) builds the page's items.
  `src/lib/transcript-core-view.js` holds the one translation from the hub's
  `HubEvent` to the core's stamped `Event` (and to the durable record line a
  `fold` takes) and applies the core's patch to the page's cached entries and
  sections. The page's own folding is gone: `renderHubEvent`'s open-tail role
  (`activeAssistantId`/`activeReasoningId`), `getOrCreateToolCard` and
  `toolItemByKey`, and the drift they carried — a card opened for output or an
  end of an id it never saw, streamed output kept beside the final result, no
  thought timing, a thought split by a notice mid-thought. The core's rules hold
  instead, and the core's unified activity sections are rendered by
  `ActivitySection.svelte` from the core's `summary_text` and member list.
- **Render items re-homed from the core's view:** `src/lib/transcript-items.js`
  is the one place an entry's item and section home is decided, and it decides
  again from the core's view after every patch rather than once at the push. A
  core entry's role is not fixed when it is pushed — `activity_role`
  (`crates/hrdr-transcript/src/activity.rs`) judges an assistant or reasoning
  entry by its trimmed text — so an entry that arrives whitespace-only is
  absorbed (drawn nowhere) and later becomes a section member or a breaker with
  its own row. The page mirrors that emptiness rule (`entryVisible`), creates a
  section item when the core first reports a member, and moves a row under the
  section item when the core lists it there.
- **A second event schema, not a second reducer (until Slice 6 part 2):** the
  wire still carries `HubEvent` (the projection), so the PWA maps it onto core
  records; each record's stamp is the hub envelope's `seq` (stream sequence) and
  `ts` (unix seconds, converted to the core's milliseconds). `fold` for a
  history page or offline cache is wired as `CoreTranscript.foldHubEvents` and
  tested, with no caller yet since the hub has neither.
- **Bespoke:** `TranscriptItem.svelte`, `ActivitySection.svelte`,
  `TranscriptRow.svelte`, Markdown (`markdown.js`, `MarkdownText.svelte`),
  windowing and retention (`window.js`, `trimTranscript`, `MAX_RETAINED_ITEMS`),
  scroll anchoring, the `transcript-notice` item, turn dividers, the usage
  status strip, status and ask cards, the sent-prompt echo claim and command
  note, the error-card memory, and whether an activity section is listed (its
  members' own bodies are the browser's `<details>` state).
- **Transport, not transcript:** `stream-core.js` (`applyStreamEnvelope` epoch
  and sequence dedupe, handing the whole envelope to the renderer,
  `applyStreamControl`, retry, auth), `presentation.js`. A `Reset` control is a
  transcript boundary rather than a second dedupe rule: `src/App.svelte` drops
  the core's state and the page's items and folds the hub's replay in again
  ([hub](hub.md#stream-replay)).
- **The parity drift guard (2027-01-02, Slice 7):**
  `tests/transcript-parity.test.js` (Vitest over the checked-in WASM module) and
  `tests/e2e/transcript-parity.spec.js` (Chromium, the module `dist/` serves)
  fold the shared golden fixtures from `hrdr-transcript` through
  `tests/golden-parity.js` and compare the same expected views the core's own
  test pins.

### Hub server and client (`crates/hrdr-agent/src/hub`)

- **Uses core rules under another name:** the replay ring's delta-run folding
  (`continues_delta`, `fold_delta_run`, `HubSessionRecord::push_event`) is the
  same "consecutive deltas fold to their concatenation" rule as `merge`.
- **Leaks to remove:** `HubEvent` as a second transcript schema;
  `bound_hub_event`'s per-field truncation, so hub history differs from the
  transcript; `HubServerState::record_event` injecting a `HubEvent::Notice` for
  missing events beside the `Gap` control frame; the ring standing in for
  history.
- **Hub-only:** stream epochs and cursors, producer cursors, child records
  (`derive_child_hub_session_id`, `child_label`, `children`), connection and
  registration state.

The hub keeps no durable store today: nothing in `crates/hrdr-agent/src/hub`
writes a file, and `hrdr hub` has no `--state-dir`.

## Golden parity fixtures

The drift guard for the boundary above (built 2027-01-02, Slice 7): one fixture
file, `crates/hrdr-transcript/src/golden_parity.json`, holds the canonical input
and the view the core must build from it, and every frontend's test folds the
same cases and compares the whole view.

Each case is either a live event log (`events`: canonical stamped `Event`s
folded one at a time through `apply_event`) or a restored log (`records`:
durable `Record` lines folded through `fold_lines` with `fallback_time_ms`),
never both, and carries the `expected` view: the entries with their
`seq`/`first_at_ms` identity and thought timings, the activity sections (`head`,
`end`, `members`, `absorbed_assistants`, `has_tools`, the `summary` counts and
`all_ok`) and the `summary_text` line the bridge carries. A restored case also
pins the fold's `skipped` count and `cost`. The cases cover the unified
thinking+tool section's edges: a thought and a file read in one section,
repeated reads against counted shell calls (distinct paths versus calls), a
failed call, a still-running call, `edit`/`replace` breaking a section, an empty
delta and an absorbed empty assistant turn, assistant text splitting two
sections, two thoughts' durations summed, a streaming tail thought that has not
settled, and two restored logs (unstamped, with no thought timing; stamped, with
a cost line and an unparsable line counted as skipped).

Who folds them:

- `crates/hrdr-transcript/src/parity_tests.rs`
  (`cargo test -p hrdr-transcript parity_tests`) — the native core, which the
  TUI renders from.
- `crates/hrdr-agent/web/hub/tests/transcript-parity.test.js`
  (`npm run test:parity`, and part of `npm test`) — the checked-in WASM module
  under Node.
- `crates/hrdr-agent/web/hub/tests/e2e/transcript-parity.spec.js` (part of
  `npm run test:e2e`) — the same module as `dist/` serves it, compiled and
  folded in headless Chromium.

The hub's tests share `tests/golden-parity.js` (`readGoldenCases`, `foldCase`),
and the browser spec runs that same `foldCase` inside the page, so the fold it
compares cannot drift from the Node one. CI enforces them with the rest of the
seam: `rust-checks` runs the workspace tests (the core's included), the wasm32
check keeps `hrdr-transcript` and the bridge browser-buildable,
`node scripts/check-wasm.mjs` fails on a stale or non-reproducible artifact,
`npm run check:build` on a stale `dist`, and the `linux` job's
`Transcript parity fixtures (native core and WASM)` step runs the native and
Node halves together; the browser half rides the E2E step.

**Adding a case:** append it to `golden_parity.json` with its `events` or
`records`, and its `expected` view taken from the core — the native test prints
the view it built when the expectation is missing or differs, so a case never
gets an expectation guessed by hand — then add its name to `GUARDED_CASES` in
`parity_tests.rs`. Nothing in the hub needs changing: both hub tests iterate
whatever the file holds.

## Measurements

A scratch crate held verbatim copies of `transcript.rs`, `Record` with its
`merge`/`fold_lines`, and the TUI grouping functions, with a stand-in
`AgentEvent` that keeps the transcript-bearing variants. Toolchain: rustc
1.100.1, `wasm32-unknown-unknown`, wasm-bindgen CLI 0.2.126 (the pinned CLI is
0.2.131 now), Node 24.8.0. The built-artifact sizes and fold timings in the S4-A
paragraph below were measured on the product build instead.

### Compiling for the browser

- **`hrdr-agent` does not build for `wasm32-unknown-unknown`.**
  `cargo check -p hrdr-agent --target wasm32-unknown-unknown --keep-going` fails
  in `mio` (tokio's `net`, via the workspace's `tokio` `full`) and in
  `getrandom` (needs its `wasm_js` feature, via `rand`); everything above them
  never gets checked. Feature-gating the transcript out of `hrdr-agent` would
  mean making `tokio`, `reqwest`, `rand`, `snow` and the rest optional across
  the crate.
- **The candidate core does.** The copies above build for the target with only
  `serde`, `serde_json` and `jiff`, unchanged except for the two redirected
  paths.

### The clock is an input

The verbatim reducer compiles for the browser and traps when it runs: folding
any record ends in `RuntimeError: unreachable`, because jiff's
`Timestamp::now()` panics on `wasm32-unknown-unknown` unless its `js` feature is
on (jiff 1.1.1 `src/now.rs`). Turning `js` on pulls `wasm-bindgen` and `js-sys`
and grew the module from 133,634 to 287,906 bytes (`opt-level = "s"`). Passing
the time in from the host instead costs nothing and makes the reducer
deterministic. **Decided:** the core never reads a clock; every event carries
its time, and only a renderer reads the wall clock (to tick a live member's own
elapsed time).

### Size

Release builds with `lto = true`, `codegen-units = 1`, `panic = "abort"`,
`strip = true`; bytes, then `gzip -9`. jiff with or without default features
made no material difference (raw ABI, `z`: 135,258 vs 134,923).

| Variant                                        | `opt-level` 3     | `s`              | `z`              |
| ---------------------------------------------- | ----------------- | ---------------- | ---------------- |
| Raw ABI, JSON boundary, clock injected         | 195,037 / 63,186  | 145,615 / 47,589 | 134,923 / 47,697 |
| Raw ABI, binary boundary (no JSON at the edge) | 35,535 / 12,996   | 29,787 / 12,196  | 29,997 / 12,405  |
| wasm-bindgen, JSON strings, jiff `js` clock    | 417,301 / 117,424 | 287,906 / 92,648 | 272,160 / 90,850 |
| wasm-bindgen, JSON strings, clock injected     | —                 | 133,634 / 45,589 | —                |

wasm-bindgen's generated JS glue was 7,873 bytes (2,292 gzipped) with the jiff
clock and 6,850 (1,991) without; it contains no `eval` or `new Function`. The
raw ABI needs a hand-written loader of a few dozen lines. With the clock
injected, wasm-bindgen itself adds nothing measurable to the module; the JSON
boundary costs roughly 100 KB, and it is the format the records are already in.
`wasm-opt` was not available, so none of these figures is post-`wasm-opt`.

### Boundary cost

Node 24.8.0, under the gatr perf lock (load average 6.5 before the drain).
Fixtures of synthetic turns (a user turn, two reasoning lines, four tool calls
with output, a reply):

| Records | JSONL bytes | Snapshot, raw ABI | Snapshot, wasm-bindgen | View JSON bytes | Incremental, raw ABI     | Patch bytes |
| ------- | ----------- | ----------------- | ---------------------- | --------------- | ------------------------ | ----------- |
| 160     | 70,139      | 0.32 ms           | 0.41 ms                | 53,591          | 5.7 µs/record (0.91 ms)  | 98,308      |
| 1,600   | 702,749     | 2.24 ms           | 2.50 ms                | 536,523         | 3.6 µs/record (5.80 ms)  | 986,180     |
| 8,000   | 3,520,349   | 8.51 ms           | 11.22 ms               | 2,686,437       | 2.5 µs/record (20.21 ms) | 4,945,093   |

"Snapshot" folds the whole log and returns the whole view; "incremental" folds
one record into held state and returns the entries from the earliest changed
index. Both are fast enough for live streaming. The incremental patches outweigh
the snapshot because a delta re-sends the whole entry it grew, which is
quadratic over a long streamed reply; the incremental boundary should send
append operations for text, reasoning and tool output, not whole entries.

### Reproducible artifact

Two builds in two directories on one machine gave byte-identical `.wasm` and
wasm-bindgen output. The raw-ABI module still embeds 12 absolute paths (panic
locations): the user's Cargo registry, the rustup toolchain source and
`/rustc/<commit>/`. A different `$HOME` or CI runner would therefore produce
different bytes. `--remap-path-prefix` removed the home paths; the
`/rustc/<commit>` paths remain, so the bytes also depend on the exact rustc. CI
installs a floating stable toolchain (`kryptic-sh/actions/rust-setup`, or
`rust-checks`, which uses its steps), and the PWA checks run in the `linux` job,
which installs Rust too. A checked-in artifact with a freshness check therefore
needs a pinned rustc for the WASM build and path remapping for `$CARGO_HOME` and
the toolchain sysroot; the `linux` job already has Rust for the check.

**Built (2027-01-01, Slice 4 S4-A):** the bridge artifact is checked in at
`crates/hrdr-agent/web/hub/wasm/transcript_core_bg.wasm` and
`transcript_core.js`. `scripts/build-wasm.mjs` builds it with pinned rustc
1.100.1 (`wasm32-unknown-unknown`), wasm-bindgen-cli 0.2.131 (the crate's exact
version, cross-checked against `Cargo.lock`), the release profile `lto = true`,
`codegen-units = 1`, `panic = "abort"`, `opt-level = "s"` and `strip = true`,
and remaps `$CARGO_HOME`, the toolchain sysroot and the workspace root.
`scripts/check-wasm.mjs` rebuilds into a temp directory and fails on any
missing, extra or byte-differing file, and enforces size budgets of 2 MiB for
the `.wasm` and 16 KiB for the JS glue. The artifact's source of truth stays in
`wasm/`; S4-B part 2 (2027-01-01) builds it into `dist/assets/` and the PWA
([embedding and offline](#embedding-and-offline)). `linux` CI installs the
pinned toolchain and CLI and runs `node scripts/check-wasm.mjs`. Built size at
S4-A: 254,317 bytes wasm (83,887 bytes gzip -9) and 12,517 bytes JS glue (3,061
bytes gzip -9). The S4-B part 1 rebuild (incremental `apply` patch) measures
1,813,897 bytes wasm against the 1,809,858 bytes of the artifact at the parent
commit, with the JS glue unchanged at 14,456 bytes — within the 2 MiB / 16 KiB
budgets, and `check:wasm` reports it fresh and reproducible. The retry-boundary
rebuild (2027-01-01: `Record::Retry` and the closed reply and thought blocks in
the reducer) measures 1,823,742 bytes wasm with the glue unchanged at 14,456
bytes — both inside the budgets, and `check:wasm` reports it fresh. The module
embeds no machine-specific paths: the Cargo registry is remapped to
`/cargo-home`, the workspace is relative, and the precompiled `std` contributes
`/cargo/registry/…` (dlmalloc) and `/rustc/<commit>/…` paths fixed by the pinned
rustc. Node 24.8.0 fold sanity on a synthetic log (two reasoning chunks, a tool
call with two output chunks, and a reply in two text chunks per turn; median of
five folds): 160 records / 13,369 JSONL bytes in 0.40 ms (view 14,564 bytes),
1,600 / 136,049 in 3.64 ms (view 146,775 bytes), 8,000 / 686,449 in 9.18 ms
(view 739,041 bytes).

**The shared code highlighter's cost (2027-01-01):** syntect compiles for
`wasm32-unknown-unknown` with its `fancy-regex` engine, and its bundled syntax
set is a compressed grammar dump the module carries. Adding `highlight` to
`hrdr-transcript` took the artifact from 254,317 to 1,812,602 bytes wasm
(814,565 bytes gzip -9) and the JS glue from 12,517 to 14,456 bytes (3,417 bytes
gzip -9), which is why the `.wasm` budget in `scripts/build-wasm.mjs` is 2 MiB.
Dropping syntect's unused `plist-load`/`yaml-load`/`html` features saved 3 KB —
the engine and the grammar dump are the size, not the loaders. The grammar set
is syntect's default, so an info string it does not claim — `ts`, `tsx`, `toml`,
`csharp`, `shell`, `console`, `text` — renders plain (`cs`, `sh` and `bash` are
claimed and do highlight). The export is stateless: every `highlight_code` call
builds a fresh `HighlightCache`, so a streaming hub block is highlighted from
its first line again on each reparse, and the TUI's incremental cache is not
shared across wasm calls. A stateful handle for that is not built.

### Browser: CSP and MIME

Headless Chromium 161.0.8219.4 (Playwright 1.66.1), serving a module under the
hub's own `HUB_PWA_CSP` and then with `'wasm-unsafe-eval'` added to
`script-src`:

- Under the current policy, `WebAssembly.instantiate`, `WebAssembly.compile` and
  `instantiateStreaming` all fail with
  `CompileError: … violates the following Content Security policy directive because 'unsafe-eval' is not an allowed source of script … "script-src 'self'"`.
  **Any WASM in the PWA needs a CSP change.**
- With `script-src 'self' 'wasm-unsafe-eval'` all three succeed.
  `'wasm-unsafe-eval'` allows WebAssembly compilation only, not JavaScript
  `eval` (MDN, `Content-Security-Policy: script-src`, "Unsafe WebAssembly
  execution"). Browser support from MDN browser-compat-data: Chrome and Edge 97,
  Firefox 102, Safari 16, mobile versions the same.
- `instantiateStreaming` refuses a response that is not `application/wasm`
  (`TypeError: … Incorrect response MIME type. Expected 'application/wasm'.`,
  matching MDN's `WebAssembly.instantiateStreaming()` "Exceptions").
  `pwa_asset_content_type` in `crates/hrdr-agent/build.rs` mapped unknown
  extensions to `application/octet-stream`, and `scripts/serve-dist.mjs` had no
  `.wasm` entry either.

**Built (2027-01-01, Slice 4 S4-B part 2):** `HUB_PWA_CSP` and the dev server's
CSP now carry `script-src 'self' 'wasm-unsafe-eval'` (plain `'unsafe-eval'`
stays absent, pinned by the hub server test), and both `build.rs` and
`scripts/serve-dist.mjs` map `.wasm` to `application/wasm`.

### Embedding and offline

**Built (2027-01-01, Slice 4 S4-B part 2):** `src/lib/transcript-core.js`
imports `wasm/transcript_core.js?url&no-inline` and
`wasm/transcript_core_bg.wasm?url&no-inline`, so Vite emits both verbatim into
`dist/assets/` under content-hashed names (`transcript_core-<hash>.js` and
`transcript_core_bg-<hash>.wasm`). `scripts/build.mjs` fails the build when
either asset is missing, `scripts/check-build.mjs` compares the pair like every
other dist file, `build.rs` embeds every `/assets/*` file (so the hub serves the
hashed wasm as `application/wasm` under the immutable cache policy), and the
service worker's `SHELL_PATHS` precaches them in `hrdr-hub-shell-v3`, bumped
from v2 for the new shell contents. The loader dynamically imports the hashed
glue URL, fetches the hashed wasm URL and hands the `Response` to the module's
initializer so `instantiateStreaming` still compiles it; the hashed names keep
the immutable `/assets/*` cache safe across artifact rebuilds, and the service
worker answers both from its precache offline, so a reload offline still boots
the core.

A load failure is explicit: `loadTranscriptCore` rejects with a
`TranscriptCoreLoadError` naming the stage (`module`, `fetch` or `compile`),
`main.js` records it in `src/lib/transcript-core-status.svelte.js` and logs it
with `console.error`, App renders it as the `#transcript-core-error` alert
banner, and the app root carries `data-transcript-core="loading|ready|failed"`.
The module's `highlight_code` export is installed with `setCodeHighlighter` only
after a successful instantiation — a block rendered before that is recoloured
when it installs — and there is no JavaScript stand-in for the core. As of Slice
6 part 1 there is no JavaScript stand-in for its transcript folding either: a
core that cannot load leaves the banner as the whole answer and no transcript
renders, and a transcript event that arrives before the core is ready waits.
`tests/e2e/transcript-core.spec.js` covers the browser side: the core loads and
colours a fixture transcript's code block (distinct `hl-*` spans and painted
colours, an `application/wasm` response, no CSP violation); an offline reload
serves both hashed assets from the service-worker cache and still instantiates
the core; a bounded run of thinking and one tool call render as the core's
activity section (its summary line, its members, folding it away and back) and a
reload replays the same rows; and a 404 on either the wasm module or the glue
script shows the `#transcript-core-error` banner, logs the failure and folds no
transcript at all (only the page's own turn divider is on screen).

## Decisions

Settled by the evidence above:

- **No clock in the core** ([above](#the-clock-is-an-input)).
- **The boundary carries JSON.** The durable records are JSON lines already; a
  binary edge format would be a second serialization of the same records to keep
  in step, for a smaller module (about 30 KB against 135 KB) and no speed the
  measurements show is needed.
- **Incremental across the boundary, snapshots for cold loads.** Live events go
  in one at a time and come back as patches (append operations for streamed
  text); a history page or an offline cache is folded in one call. Slice 4 S4-B
  part 1 (2027-01-01) made the bridge's `apply` patch incremental: the core's
  `TranscriptMutation` reports each entry change as an `EntryOp` (push, text or
  result append, thought settle, replace), so a streamed chunk crosses as its
  delta alone, and `activity_sections_delta` returns only the sections from the
  first one that may have changed on instead of recomputing and serializing all
  of them. S4-A's patch re-sent the dirty entry tail and serialized every
  section on each event (O(state) per event, quadratic over a live stream).
- **Path style is data.** `tool_display` takes the agent machine's path style as
  an argument instead of reading `cfg!(windows)`.

Owner, 2026-12-21:

- **The core is a new workspace crate** (`hrdr-transcript`, name provisional)
  with only pure dependencies, published at the workspace version like the other
  crates; `hrdr-agent` and `hrdr-app` re-export what they export today. Accepted
  cost: one more crate to publish and a public API to keep, against a feature
  matrix across `hrdr-agent` (making `tokio`, `reqwest`, `rand`, `snow` and the
  rest optional) for a feature-gated module.
- **The PWA runs the core as WebAssembly through `wasm-bindgen`**, not a
  hand-written raw ABI and not a hub-side projection. With the clock injected it
  measured the same size and speed as the raw ABI ([size](#size),
  [boundary cost](#boundary-cost)), and it needs no hand-written `unsafe` at the
  pointer/length boundary, which is the repo's rule: prefer the safe
  formulation. Accepted cost: direct dependencies on `wasm-bindgen` and through
  it `cfg-if`, `rustversion`, `wasm-bindgen-macro`,
  `wasm-bindgen-macro-support`, `wasm-bindgen-shared`, `bumpalo` and
  `unicode-ident` (all already in `Cargo.lock` for other crates' wasm targets),
  and the `wasm-bindgen-cli` pinned to the crate's exact version in CI. The PWA
  needs `'wasm-unsafe-eval'` in its `script-src` and `application/wasm` serving
  ([browser](#browser-csp-and-mime)).
- **The hub's wire carries the canonical transcript records** (the lines the
  `.jsonl` holds) on the live stream, in history pages, in backfill and in the
  PWA's offline cache, and the core folds them wherever a renderer runs, so the
  hub keeps no projection or second reducer and never stores or sends pre-folded
  entries. Large tool payloads are split into continuation records, not
  truncated per field. This is the "semantic deltas plus a reducer" option of
  the hub's SSE wire-shape decision, with the core as the only reducer. Accepted
  cost: every client runs the core and folds history before showing it. It
  arrives in **one breaking protocol version** (owner, 2026-12-26), which
  replaces the `HubEvent` projection with the records, each with its event's
  sequence and time; those two fields are not added to the projection first.
- **The hub fetches a node's saved sessions on demand** (owner, 2026-12-26): no
  bulk upload when a node connects. Accepted cost: history the hub does not hold
  yet needs the node to be reachable.
- **A node the hub lost contact with is shown as disconnected** (owner,
  2026-12-26), a status of its own. The hub writes no end for a turn that was
  open at that moment; the node settles it when it is back, as a TUI does after
  a restart.
- **The hub's `--state-dir` is partitioned by node**, with hub-only state kept
  apart ([hub state directory](#hub-state-directory)), and **sub-agent run
  locations are stored relative to the session directory**:
  `PersistedSubagentRun`'s `transcript_dir` and `cwd` stop being absolute paths
  on the writing machine. A format change with no migration before 1.0. Accepted
  cost: a root parameter through `session/`, so files stay byte-compatible
  between the TUI and the hub.
- **Every transcript record persists a per-agent sequence and a unix-millisecond
  time** ([stable identity and time](#stable-identity-and-time)). This reverses
  the earlier rule that `took_ms` is display-only. Built: the core
  `Event`/`AgentRef`/`EntryKey`/`SubagentId` types and the clock-free reducer
  with stamp-based thinking time are in `hrdr-transcript`; canonical events are
  stamped at the source in `hrdr-agent`; durable event lines carry their
  canonical `(seq, at_ms)` (first delta's when coalesced) while framing lines
  carry neither; reopening, forking and restoring seed `StampSource` above the
  log's highest persisted sequence. Not built: the time in the hub and the
  panes. Legacy and pre-seq files fold with no stamp or thinking time (no
  migration before 1.0).
- **Activity sections:** `edit` and `replace` keep breaking a section and render
  in full, since their diffs are the point of those calls; the summary counts
  distinct paths for the built-in file tools and calls for everything else (MCP
  tools, `shell`), and only counts calls that have settled. Accepted cost: a
  path extractor per built-in file tool.

## Stable identity and time

**Built so far (2026-12-29):** `hrdr-transcript` holds the stamped core event
and identity types — `Event { seq, at_ms, body }`, `AgentRef`, `EntryKey` and
`SubagentId` — and a clock-free reducer: `apply_event` fills an entry's `seq`,
`first_at_ms` and wire `time` from the event's own stamps, and
`finish_open_reasoning_at` measures a thought's `took_ms` from its opening
`first_at_ms` to the next event's `at_ms`. `hrdr-agent` stamps canonical events
with a per-agent `StampSource` and carries `StampedEvent` (`AgentEvent` plus an
optional stamp, none for bookkeeping) through turns and every out-of-band
producer (`record_live_notice`, `record_parked_tool_end`,
`open_tool_ends`/`end_open_tools`, `Router::deliver`'s `PeerRelayed`,
`record_outside_turn` and `record`); coalescing keeps the first stamp and held
asides keep their production stamps. Durable event lines carry the canonical
`(seq, at_ms)` via `Line::stamped` (the first delta's stamp for a coalesced
line); framing lines (`Start`/`Error`/`End`/`Cost`) carry neither via
`Line::framing`, keeping their own `ts`, and `TranscriptLog` never invents a
stamp. `fold_lines` stamps a line only when both `seq` and `at_ms` are present
(epoch `0` and negative times included), so a legacy or pre-seq line with no
stamp or with `at_ms` alone folds unstamped with `took_ms` `None`. Reopening a
log scans its lines for the highest persisted sequence (`max_line_seq`,
`TranscriptLog::highest_seq`); attaching, restoring a sub-agent and a forked
session's reopened log seed `StampSource` above it (`StampSource::seed_above`),
and `Session::fork` copies the stamped transcript, so continued events never
reuse a persisted key. `hrdr run --json` emits `seq` and `at_ms` on every
canonical event line (`prompt`/`steer`, peer events included) and neither on
`usage`, `history`, `todo`, startup/wait `notice`, `done` or `error`. **Not
built:** the time in the hub and the panes, and wiring `EntryKey` into panes to
replace `EntryId`.

Decided for the extraction (owner, 2026-12-21): every canonical event gets a
per-agent sequence number and a unix-millisecond time where it is produced,
before it reaches the log, the hub or a pane; each record line keeps the
sequence and time of its first event when deltas coalesce. An entry's key is
(agent, sequence of the event that opened it), so live, reloaded, backfilled and
cached views agree on keys without byte offsets; thinking time is the next
event's time minus the thought's first, computed the same way live and restored.
Byte offsets stay inside the JSONL backend as its cursor. Persisting the time
reverses the earlier rule that `took_ms` is display-only
([architecture.md](architecture.md#the-transcript-model)); a file written before
the change has neither, and its thoughts show no thinking time.

## Proposed API

```rust
// crate hrdr-transcript: serde + serde_json only; builds natively and for wasm32.
pub struct Event { pub seq: u64, pub at_ms: i64, pub body: EventBody }
pub enum EventBody { Reasoning(String), Text(String), ToolStart { .. }, ToolOutput { .. },
    ToolEnd { .. }, Notice(String), PeerDelivered { .. }, PeerRelayed { .. }, Steered(String) }
pub enum Record { Start { .. }, Event(Event), Error { .. }, End { .. }, Cost(TranscriptCost) }

pub struct Transcript { /* entries, open-tail state, held asides */ }
impl Transcript {
    pub fn apply(&mut self, ev: &Event) -> Patch;        // live
    pub fn fold(records: impl Iterator<Item = Record>) -> Self; // cold load
    pub fn view(&self, opts: &ViewOptions) -> View;     // groups + summaries
}
pub struct ViewOptions { pub path_style: PathStyle }
pub struct View { pub items: Vec<ViewItem> }            // Entry | Group { key, members, summary }
pub struct GroupSummary { pub thought_ms: Option<u64>, pub calls: Vec<(String, usize)>,
    pub files_read: usize, pub files_edited: usize, pub running: bool, pub all_ok: bool,
    pub text: String }

pub trait TranscriptStore {                              // native backends only
    type Cursor;
    fn append(&mut self, rec: &Record) -> io::Result<()>;
    fn read_range(&self, from: Option<Self::Cursor>, budget_bytes: usize)
        -> io::Result<(Vec<Record>, Option<Self::Cursor>)>;
    fn read_tail(&self, budget_bytes: usize) -> io::Result<(Vec<Record>, Option<Self::Cursor>)>;
}
```

Per the [decisions](#decisions): `Event { seq, at_ms }` and
`GroupSummary.thought_ms` come from the persisted sequence and time;
`files_read` and `files_edited` count distinct paths, and `calls` counts calls
for every other tool; `Transcript::apply` is fed from hub frames that carry the
canonical records. `TranscriptStore` as sketched is synchronous only and covers
one log; it still lacks session listing, session metadata (name, cost,
timestamps), sub-agent run records and retention (compression, purge), all of
which a database backend would do differently.

The WASM bridge is a thin `wasm-bindgen` crate over `Transcript`: create,
`apply` (JSON event in, JSON patch out), `fold` (JSONL in, JSON view out),
`view`, free. A future desktop or mobile shell either links the crate natively
or loads the same module; nothing in the contract names Svelte or the DOM. The
bridge's `Transcript` class now exists in `crates/hrdr-transcript-wasm` (state
holder and JSON edge only); the core's `Transcript` view facade over the same
state is still proposed.

## Hub state directory

Decided (owner, 2026-12-21) and built as a format contract (2027-01-02,
[transcript-core](plan/transcript-core.md) Slice 5): `--state-dir` holds the
same tree as a local data dir, partitioned by node, plus hub-only state kept
apart:

```text
<state-dir>/nodes/<node-fingerprint>/sessions/<cwd-slug>/<id>.json
                                                         <id>.jsonl
                                                         subagents/<id>/<NNN-label>.jsonl
<state-dir>/hub/…   # epochs, cursors, child records, retention bookkeeping
```

The partition directory is `node_partition(fingerprint)` in
`crates/hrdr-agent/src/session/store.rs`: the fingerprint the hub pins
(`sha256:<64 hex>`) with its colon replaced by `-` (`sha256-<hex>`), because a
colon is not legal in a file name on Windows. It is canonicalised and validated
by the hub's own `parse_node_allow_entry`, so a value that is not a node key
names no partition rather than folding into another node's tree — exactly the
collision the partition exists to prevent.
`SessionStore::for_node(state_dir, fingerprint)` is the store rooted at
`<state-dir>/nodes/<node-partition>/sessions` (its cwds slugged in the node's
platform style through `with_windows_slugs`), and `hub_state_dir(state_dir)` is
`<state-dir>/hub`. The hub's store, `--state-dir`/`HRDR_HUB_STATE_DIR` and the
history routes are [agent-seam](plan/agent-seam.md) slice 5.2's.

The node partition is needed because the same cwd on two machines produces the
same `cwd_slug`, and session ids are unique only per machine. Two parts of the
schema did not survive the move between machines, and both have changed under
[transcript-core](plan/transcript-core.md) Slice 2: `SessionStore` takes a root,
and `PersistedSubagentRun`'s `transcript_dir` and `cwd` are relative
(`SessionRelativePath`) — to the owning session's directory and its stored
`SessionState.cwd` — rather than absolute paths on the writing machine; the
run's settled snapshot is the `<transcript_stem>.json` sibling in
`transcript_dir`. The hub is the only writer under its state directory, so the
TUI and the hub never append to the same file.

## Attachments on a message record

A user-message record — `Record::Steered`, and a prompt's `Record::Start` —
carries an optional `attachments` list of
[`hrdr_transcript::AttachmentRef`](../crates/hrdr-transcript/src/attachment.rs):
`{ filename, media_type, len, sha256 }`, the same four fields the session file
stores and the shape the hub wire will carry
([hub-tui-parity](plan/hub-tui-parity.md) Slices 15a–15c), and never bytes or a
path — the blobs live beside the session in `blobs/`. An empty list writes no
key, so a plain message is the line every earlier build wrote, and a file
without the field reads as no attachments. The fold puts a message record's
references on the `Entry` its record opened, so a restored transcript says which
attachments a message had; the entry's serialized shape adds the key only when
the list is non-empty.
