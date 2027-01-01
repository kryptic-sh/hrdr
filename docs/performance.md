# Performance

Measurements, optimizations already in place, and optimizations weighed and
declined, so nobody re-hunts them.

## The performance slot

Owner (2027-01-01): one work slot is dedicated to keeping hrdr snappy under
heavy load, always on besides the bugs/UX slot. Its work source: the open items
in this doc (the per-frame costs below, attach reads on the UI thread, the
Windows memory cache), the performance backlog items, and measurements taken
under load — several parallel worktree builds and test runs, big transcripts
(5000+ entries), the hub with several connected sessions. When nothing is queued
it measures first and files the bottleneck it finds (numbers from a command just
run, the method noted here), then slices the fix. **Measure before changing
anything, and clear the cost it names**; record declined ideas below with the
reason, as the sections here do. The first candidate, running the TUI/render off
the main thread, was measured on 2027-01-01 and declined — see Frame cost under
load below.

## Frame cost

Prompted by "lag as the context gets bigger". Measured with a throwaway probe
driving the real `Harness` in `--release`, against a synthetic transcript and
against a real 4800-entry session (14.7MB jsonl, folded through
`Session::load_path`). The probe was deleted; the numbers below are from those
runs.

- **An unchanged frame still materializes every assembled block — declined
  2026-10-15, measured.** Since this was first measured, transcript assembly is
  cached per pane and rebuilt only from the first dirty entry
  (`cached_assembly`, `suffix_restart`), and a running tool's static rows are
  cached with only its spinner swapped (`ChunkRows::AnimatedChrome`). What is
  left is `materialize_transcript` calling `flush` on every assembled block each
  frame. Re-measured in `--release` on Windows with a throwaway probe (deleted)
  over alternating user/assistant entries at width 100: 500 entries 30 µs, 2000
  entries 124 µs, 4800 entries 329 µs per unchanged frame — a third of the
  2026-08-13 figure. Per-entry cost, idle and under load, is in Frame cost under
  load below. Caching the materialized prefix would touch the scroll and
  hit-testing maths keyed off `cum` for a fraction of a millisecond; revisit
  only with a much larger transcript or a felt-lag report.

**Measured and cleared — do not re-investigate without new evidence.** Each of
these was a plausible theory that the numbers killed:

- **Render cost per frame.** Real 4800-entry session: 0.94ms warm, and 1.0ms
  mean while streaming a reply token by token. Keystroke handling 178ns. Not the
  lag.
- **`Arc::make_mut` on the agent history deep-copying the context per push.**
  `Agent::history_strong_count` was added temporarily to observe it: the
  refcount is 1 before and after a turn, so `make_mut` mutates in place, and a
  deep clone of a 3.9MB history is 181µs anyway.
- **Session autosave.** Per turn, off the UI thread; 1.5ms at a 3.9MB history.
- **Memory.** RSS 56MB with the real 4800-entry session loaded and rendered —
  the per-entry render caches are not a leak at realistic sizes.
- **Whole-turn overhead**, mock endpoint, so hrdr's own CPU only: 1.8ms at 321KB
  of history, 14.9ms at 3.9MB.

**Coverage gap:** everything above is hrdr's own CPU against a local mock
endpoint. Time-to-first-token, streaming throughput over ssh, and terminal write
cost were NOT measured, and a big context makes the provider's own prefill
slower regardless of anything hrdr does. If the lag is still felt after this
fix, that is where to look next — start by asking which lag it is (typing,
scrolling, or waiting for the reply).

## Frame cost under load

Prompted by the owner's idea of running the TUI/render off the main thread, or
one worker per transcript. Measured first, as the performance slot requires: a
throwaway probe (deleted) drove the real `App` and `ui::draw` in a `--release`
test binary against a synthetic alternating transcript (prose turns, reasoning
blocks, tool calls) at 100×40 on Linux x86_64 (32 cores), under the `gatr perf`
lock so no other job ran, and then with one `yes > /dev/null` per core that the
probe spawned for the load window and killed by pid afterwards. Per frame, 300
frames each; `ui::draw` is everything inside ratatui's render callback,
`diff+write` the rest of `Terminal::draw` into a `TestBackend`.

| entries | frame  | `ui::draw` | diff+write | materialise walk | cold rebuild | streaming frame |
| ------- | ------ | ---------- | ---------- | ---------------- | ------------ | --------------- |
| 500     | 143µs  | 117µs      | 26µs       | 34µs             | 1.74ms       | 165µs           |
| 5000    | 540µs  | 515µs      | 26µs       | 417µs            | 16.0ms       | 623µs           |
| 20000   | 1.92ms | 1.89ms     | 25µs       | 1.79ms           | 81.5ms       | 2.29ms          |

Under load (every core held at 100 %), the same three sizes: frame 476µs / 807µs
/ 2.52ms, the walk 88µs / 537µs / 2.19ms of it, cold rebuild 3.8ms / 21.9ms /
106.9ms.

A frame that streamed one token costs 165µs / 623µs / 2.29ms — 15–19 % over the
idle frame, 22µs / 83µs / 0.37ms more, the streaming block re-rendered as the
streaming markdown entry below describes.

- **Per-pane fold and sync are free.** `App::sync_panes` (`PaneSet::sync`) 0.1µs
  per frame for the main pane alone and 2.5µs with eight sub-agent panes
  registered (3.1µs under load); folding one streamed delta into a pane
  (`Pane::apply`) 0.1–0.3µs, 0.5µs for one delta into each of eight panes.
  `cached_assembly` on a warm frame 0.0µs — a cache hit returns an `Rc`.
- **The terminal write is nothing on an unchanged frame.** `Buffer::diff` found
  0 changed cells for an unchanged frame and 4 for a frame that streamed one
  token: ratatui sends the diff only. The 25µs above is a `TestBackend` copy —
  the real tty write is still the coverage gap noted above.
- **The one real cost is the active pane's own materialise walk**
  (`transcript_chunks` → `materialize_transcript` → `flush` per assembled block:
  a `chrome_hash`, a `BLOCK_CACHE` hit and an `Rc` clone per cached block; a
  `BodySource::Dynamic` block takes the `lazy_height`/`render()` path instead,
  `ui/assembly.rs`). It is 77–93 % of the frame at 5000–20000 entries idle and
  67–87 % under load, and linear in entries — about 0.07–0.09µs per entry idle
  and 0.11–0.18µs per entry under load. `prune_scrollback` runs only on a push
  (`App::push_entry`, `send.rs`), so a session in use sits at the `scrollback`
  cap (default 500 entries): 34µs of a 143µs frame idle, 88µs of 476µs under
  load. A resumed longer session is not pruned until its next push, so the
  4800-entry session above keeps its size and pays about what the 5000 row does
  — 0.54ms a frame idle, 0.81ms under load.
- **A cold rebuild is a one-off, not a per-frame cost.** Clearing the render
  caches (`invalidate_transcript_view` / `clear_transcript_cache` — resume,
  `/clear`, prune, config reload, theme follow, theme preview or apply (every
  `/theme` picker key and its mouse wheel, `/theme <spec>`), a pane switch, a
  backfill prepend, an activity list toggle) costs 1.7ms / 16ms / 82ms idle at
  500 / 5000 / 20000 entries and 106.9ms at 20000 under load. No editing or
  scrolling keystroke clears them; a `/theme` preview keystroke pays that
  rebuild on every press.

**Verdict: a render thread or per-transcript workers would not pay for
themselves, and no layout caching is worth its risk.** A thread split moves the
things that cost nothing (0.1–2.5µs of sync, 0.1–0.3µs of fold) and leaves the
walk, which is the active pane's own draw and would still be done on whichever
thread draws, while touching hit testing and scroll anchoring (`hit_target` and
the `cum`-keyed maths). The frame is 0.14ms at the `scrollback` cap (0.48ms with
the machine saturated) and 0.54ms at ten times it (0.81ms saturated — what a
resumed session keeps paying until its next push), and frames are paced by
`SPINNER_FRAME_MS` for animation and message bursts — nothing there can be felt.
Same answer as the 2026-10-15 decline of the materialised prefix: revisit on a
felt-lag report or a transcript far past `scrollback`, and beat the walk's
number in the table above.

## Known per-frame costs

**Recorded items confirmed still present:** the per-frame full-transcript layout
walk (`ui/assembly.rs` `transcript_chunks` + `ui/mod.rs` `draw_chunks`'s `cum`
running total and tool hit map — O(entries) per frame, cached bodies make
per-entry work cheap), re-measured on 2027-01-01 with the numbers in Frame cost
under load above; and the per-frame pane sync, which stays free — quantified
under Frame cost under load — with autosave turn-end, off-thread behind a
coalescer.

## Already optimized

**Already optimized (traced and cleared — do not re-hunt):** session save path
(created-cache, compact JSON, transcript in a sibling jsonl, off-thread);
session listing per `/resume` keystroke (mtime-keyed `meta_cache`); compaction
(single elision build, estimator, ladder pre-sizing, `compaction_tail_start`
bounded by `DEFAULT_TAIL_TURNS = 2`); streaming transcript fold (per-chunk hash
fold, coalesced jsonl writes); per-turn tool-token estimate hoisted out of the
round loop; memory recall mtime-cache; memoized cost rates; probed-once context
window; editor wrap-layout memo per frame; file index lowercased once at build;
SSE decode (`Cow::Borrowed` for valid UTF-8); catalog `cached_read` (mtime +
`Arc`); shell ingest (memoized secret check, bounded to tool calls); sandbox
`is_under_any` (linear over a handful of roots, per tool call).

Finding 2 (`HighlightCache` deep-copying the block per call) was declined here
as "only saves the inner-`Vec` allocations", but that held for the proposed
`Arc` return, not for lending: since 2026-10-14 `highlight_each` lends the
cached lines, so a streaming frame copies each span string once (into its
`Span`) instead of twice.

## Checked, not findings

**Checked, not findings:** prompt build runs once per session and on
`/clear`/compaction — no per-turn rebuild; transcript jsonl is coalesced (512 B
/ 500 ms) with no fsync storm; `Arc::make_mut` free during a turn (no long-lived
second holder); compaction linear and rare; oauth round check is a small
auth-store read per round only for ChatGPT; completion popup memoized per
content+generation; input pane layout shared between sizing and render. The
per-frame `sync_panes` lock traffic and per-frame delegation-string clones are
bounded.

**Checked, not problems (hrdr-llm):** full-history re-serialization per request
is inherent (each backend needs the whole history; OpenAI fast path already
skips the `Value` tree when no grafts apply; wire log off by default); per-event
JSON parse is the wire itself; accumulator `String` growth is amortized
geometric; tool-slot `resize_with` amortized and capped; `resolved_model` lock
never held across `.await`; pdf/image parse runs once at attach then cached as
`Cost`; `pdf_page_count`'s `windows().position()` is not O(n²) (cursor only
moves forward); catalog `cached_read` cold read happens once per mtime. Not
settled without profiling: how much of per-token CPU the JSON parse dominates;
true per-request catalog-scan µs; per-attachment base64 wall time. The
deliberate per-request base64 re-encoding (`Attachment::base64` in
`hrdr-llm/src/media.rs`) stays until a real image/PDF benchmark measures it
(decided 2026-12-23); caching or borrowing a cached encoding on serialize is
weighed then.

- SSE-drain refactor is cost-parity with the old loops: per-chunk `drain()`
  Vec + per-event JSON parse are the wire itself; `trim()` and `from_utf8_lossy`
  borrow on valid UTF-8. Verified all three loops (the `chat_stream` loops in
  `client/stream.rs`, `anthropic.rs` and `codex.rs`).

- **The 08-30 "not settled" event-retention question resolves as bounded.**
  `PaneSet::sync` (`hrdr-agent/src/pane.rs`) drains AND compacts every live
  agent's event deque per tick (`AgentRegistry::events_since` → replay →
  `AgentRegistry::compact`, in `registry/record.rs`), and a finished, delivered,
  unpinned sub-agent's pane + deque are reaped by `AgentRegistry::prune`
  (`registry/retention.rs`) — a pane nobody renders does not retain deltas.
  Per-tick sync cost is O(agents + events-since-tick).

- goal tool, paste cap (`take(MAX_PASTE_CHARS)` once per paste, 256 KiB bound,
  `MAX_PASTE_CHARS` and `App::on_paste` in `app/input.rs`), `x-opencode-session`
  (one header String per request), gate/sandbox/whitespace dedup
  (sub-millisecond, per-invocation-size inputs): all bounded, per-invocation
  only.

## Declined and disproved optimizations

- **Declined 2027-01-01 — running the TUI/render off the main thread, or one
  worker per transcript (measured).** A thread split would move what costs
  nothing and leave what costs everything: `App::sync_panes` 0.1µs a frame
  (2.5µs with eight sub-agent panes) and a delta fold (`Pane::apply`) 0.1–0.3µs,
  against a frame of 0.14ms at the `scrollback` cap and 0.54ms at 5000 entries.
  The active pane's own materialise walk is what the frame spends that on —
  77–93 % of it at 5000–20000 entries idle and 67–87 % under load — and a render
  thread would still do it; caching it would touch hit testing and scroll
  anchoring for a saving of a tenth of a millisecond at the cap, half a
  millisecond at 5000 entries. Method and numbers: Frame cost under load above.

- **Heap allocations per streamed token.** **[dropped — infeasible: the event
  must survive to the frontend's `on_event` (`AgentRegistry::start_turn`), so
  `record` cannot give ownership to `from_event`; a borrowed-`Record` variant is
  a larger refactor for one small clone per chunk]** The stream side no longer
  copies: `drain_stream` (`turn_loop/request.rs`) calls `Accumulator::absorb`
  and moves the reasoning and text deltas into the events. What remains per
  chunk: `record` clones the event into the log (`AgentRegistry::record` in
  `registry/record.rs`), `transcript_log::from_event` clones every string field
  again (`transcript_log.rs`), and the pane drain clones once more
  (`Events::since` in `registry/events.rs`). Fix: `transcript_log::from_event`
  takes the event by value (the `on_event` closure in
  `AgentRegistry::start_turn` owns it and drops it immediately), moving the
  strings.

- **No-usage fallback re-estimates the whole history every round.** **[dropped —
  risk > value: a running token counter must track ~11 message-mutation sites
  including in-place edits (`turn_loop/history.rs`'s
  `ensure_assistant_has_content`); a missed one silently corrupts the budget cap
  for a ~µs-per-round win]** `Agent::account_usage` (`budget.rs`): when the
  endpoint reports no usage, `estimate_tokens_in_messages(&self.messages)` is
  O(N) per round. Fix: keep a running prompt-token estimate, add only messages
  appended since the last call. Same as the archived review's #5. The same item
  came back from the 2026-08-06 pass as `budget`'s O(H) estimate: cheap per
  pass, hoistable into a running total but needing care across
  compaction/resume, and not worth it unless the no-usage case (self-hosted
  servers) is common. Re-confirmed 2026-12-23: accept the decline; no running
  token counter.

- **Dropped: compaction "overlapping suffixes".** The run claimed
  `compaction_tail_start` re-sums a growing slice per candidate turn — the
  archived first review's #7 made the same claim. It does not reproduce: the
  loop walks candidates newest→oldest with `tail_start` set to each `start`, so
  every `estimate_tokens_in_messages(&msgs[start..tail_start])` covers one
  disjoint turn; total work is O(tail), which the budget check needs.
  `mega_turn_tail_start` estimates single messages — fine. The archived #7's
  "per-stage history clone in the ladder sizing" does not reproduce either
  (checked 2026-10-18): `first_viable_compact_stage` builds the elided history
  once, memoized in its `elided` argument, and `estimate_tail_window` sizes each
  tail stage over a slice of it.

- **Streaming markdown re-rendered in full per frame — declined 2026-10-15,
  measured.** The body key is the `content_hash`, which changes per delta, so a
  streaming reply re-runs `markdown_lines` once per frame (paced by
  `tui::defer_message_frame`). Measured in `--release` on Windows against
  prose + list + fenced-code markdown at width 100: 1.7 KB 63 µs, 6.6 KB 242 µs,
  26.6 KB 0.97 ms, 106 KB 4.3 ms per render — about 37 µs per KB, under the
  frame interval even for a reply far longer than usual. Rendering append-only
  would have to split markdown at block boundaries that are not independent
  (loose lists span blank lines, fences hold them, link definitions resolve
  backwards), so the risk is a reply that renders differently while streaming
  than once finished. Revisit only with a felt-lag report on a long reply.

- **Declined 2026-10-14 — editor wrap layout recomputed over the whole buffer on
  every keystroke** (`hrdr-editor` `compute_wrapped_layout`). Measured: one
  layout of a buffer at the 256K-character paste cap (`MAX_PASTE_CHARS`) took
  4.0 ms in a release build on the dev machine, and keystrokes arriving together
  are folded into one frame. A few milliseconds per frame in the worst case does
  not justify line-scoped invalidation and the correctness risk it brings;
  revisit if the cap grows.

- **Declined 2026-10-14 — per-file `canonicalize_nearest` in the grep/replace
  walkers.** The recorded fix (raw-path `secret_file_reason` first) saves
  nothing: the common file is not a secret, so it is still canonicalized. The
  one real saving — canonicalize the root once and join each entry's relative
  path — is only sound if no directory component can be a link, and on Windows a
  junction directory inside the tree can be walked into; a shortcut there could
  let a junction into `~/.ssh` past the deny-list. A few syscalls per file are
  not worth weakening a secret-file check.

- **Declined 2026-10-14 — paged reads re-scan the file from byte 0 on every
  page** (`read.rs` `WindowScanner`). The pass also counts the file's total
  lines for the page header, so resuming the window still needs a full count
  unless line totals are cached per file with change detection — staleness risk
  traded for a millisecond-scale scan of a file already capped at
  `MAX_READ_BYTES`.

- **Declined 2026-10-14 — per-chunk event clones on the streamed-delta path**
  (`registry/record.rs` `record`). Each event is copied into `to_write` and
  again into the event log, because `to_write` also feeds the transcript write
  that runs after the registry lock is released. Every way to drop a copy costs
  more than it saves: writing the transcript from the log entry holds the log's
  lock across file I/O; building the `Record`s under the registry lock lengthens
  a lock every UI frame takes; storing `Arc<AgentEvent>` in the log changes its
  type for every pane that reads it. One small allocation per token does not
  justify any of those.

- **Declined 2026-10-14 — catalog cross-provider re-scan every request**
  (`hrdr-llm/src/catalog.rs`, `input_modalities_cached` / `max_output_cached`
  with `provider=None`). Each scan is one map lookup per provider (207
  measured), tens of µs, once per request rather than per token, beside a
  network round trip. A memo keyed by catalog mtime, provider and model would
  add invalidation logic for a saving nobody would see. Revisit with a profile
  showing it.

- **Declined 2026-10-14 — per-event `data.contains("\"error\"")` pre-scan**
  (`hrdr-llm/src/client/stream.rs`). A substring scan before the O(len) parse is
  far cheaper than the parse itself and documented in place as deliberate;
  removing it means giving the shared `ChatChunk` an `error` field for a gain
  nobody has measured. Revisit only with a profile showing it.

- **`replace`'s literal path counts matches before replacing** (performance
  review 2026-08-30, finding #12, carried by the 2026-09-04 pass; declined
  2026-10-14): the count is what bounds the output size before the replacement
  allocates.

## Attach reads on the UI thread

**Attach reads still run on the UI thread.** The `@file` reads are bounded (~100
KB per file) and one-shot at submit, while the change would convert the whole
input path (`on_key` → `submit_input` → `send_main`/`send_to_subagent`) to async
— a disproportionate ripple for a stall that is imperceptible next to the
per-round save that the threading work removed. If the submit-time stall ever
shows up, the reads in `crates/hrdr-app/src/util.rs`
(`read_attach_file`/`read_attach_dir`/`discover_commands`) are the site.

## Memory cache on Windows

- **The memory cache can be off entirely on a Windows dev box.**
  `mtime_granularity_is_fine` (`hrdr-tools/src/memory.rs`) probes three rapid
  writes, and a root whose mtimes do not separate them is never cached, so
  `load_memories` re-reads every file on each call. Observed 2026-10-16: in a
  `tempfile` directory on this Windows 11 machine, two loads did not share the
  cached memory until the test forced the verdict
  (`a_cache_hit_shares_the_cached_memory`). Correct by design (a stale hit is
  worse than a re-read); it only means the cache's win is platform-dependent.
