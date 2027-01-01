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
load below. The second, the hub under load and its memory growth, was measured
on 2027-01-01 and is in Hub cost under load below; it named a memory-ceiling
decision that is on the backlog. The third, the hub PWA's own transcript path on
the client once it folds and renders through the shared core, was measured the
same day and is in Hub PWA transcript cost below: it named one quadratic sweep
in the page's item layer, which is fixed, and one remaining cost in the streamed
markdown reparse, which is on the backlog.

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

## Hub cost under load

The performance slot's second candidate, after the frame-cost measurement above:
the hub server, the PWA's shared transcript core, and hub memory as events and
sessions accumulate. Measured on 2027-01-01 with throwaway probes (deleted) in
`--release` on Linux x86_64 (32 cores), each under the `gatr perf` lock with no
other job running (the machine was not otherwise loaded; the SSE run waited for
a running job to drain before it measured): a `#[test]` driving
`HubServerState::record_event` on `test_hub_state()` and a real `HubServer` +
node over loopback with 0–16 SSE subscribers, a `hrdr-transcript` test
attributing the core's per-event cost, and a Node script loading the checked-in
`wasm/transcript_core.js` + `transcript_core_bg.wasm` via `initSync` and calling
`Transcript.apply`, `view` and `fold`. Catch-up plan and frame times are medians
of three or five runs; the rest are single release runs. The synthetic stream is
one repeating two-entry cycle: a tool call (`ToolStart`, two `ToolOutput`
chunks, `ToolEnd`) and an assistant reply of 16 text deltas — 20 hub events per
two entries, 10 per entry, each text a few bytes long; the wasm log uses
reasoning+text and tool+text groups producing 3.5 events per entry.

The probe called `HubServerState::record_event` directly with already-bounded
events: it validates the upload (`validate_hub_event_upload`), then
`HubSessionRecord::push_event` serializes the envelope once and sends it to the
broadcast channel. `bound_hub_event` is not on that path — it runs node-side in
`enqueue_upload_event` (`hub/client.rs`). Default-config catch-up after the
stream:

| entries | events  | `record_event` | µs/event | replay ring at end    | catch-up plan | catch-up frames |
| ------- | ------- | -------------- | -------- | --------------------- | ------------- | --------------- |
| 500     | 5,000   | 2.46ms         | 0.49µs   | 515 entries, 100,060B | 1.9µs         | 0.07ms          |
| 5000    | 50,000  | 20.04ms        | 0.40µs   | 515 entries, 101,465B | 2.0µs         | 0.07ms          |
| 20000   | 200,000 | 80.43ms        | 0.40µs   | 515 entries, 102,495B | 1.9µs         | 0.07ms          |

Per event kind, pushing 10,000 events of one kind alone into a fresh session and
timing the last 5,000: text delta 0.43µs, reasoning delta 0.41µs, tool output
0.47µs, tool start 0.40µs, tool end 0.39µs — flat across kinds. Fold work (the
`#[cfg(test)]` `DeltaRuns` counters, bytes folded per byte pushed) was 2.10 /
1.00 / 0.91 across the rows while per-event cost stays flat. Catch-up frames are
formatting the frames a subscriber is sent, as `write_sse_event`
(`hub/server/sse.rs`) does.

- **The default replay ring bounds what a newly connected PWA gets.** A trailing
  run of consecutive deltas takes one slot until it folds, so the 500-slot ring
  tops out at 515 entries on this stream (the final 16-delta reply):
  `plan_stream_catch_up` (`hub/server/sse.rs`) took 1.9–2.0µs over them, and
  formatting one subscriber's frames 0.07ms. With the ring raised to retain the
  whole stream (a hypothetical config, since `DEFAULT_HUB_REPLAY_CAPACITY` and
  `DEFAULT_HUB_REPLAY_MAX_BYTES` cap it by default), catch-up is linear in
  retained events:

  | entries | retained events | retained bytes | plan    | frames (one subscriber) |
  | ------- | --------------- | -------------- | ------- | ----------------------- |
  | 500     | 5,000           | 813,346        | 18.0µs  | 0.60ms                  |
  | 5000    | 50,000          | 8,243,348      | 182.6µs | 7.84ms                  |
  | 20000   | 200,000         | 33,253,350     | 771.3µs | 38.86ms                 |

- **Broadcast and SSE fan-out are negligible.** The broadcast send in
  `HubSessionRecord::push_event` cost 0.015µs per event with no receiver and
  0.027µs with 1, 4 or 16 undrained ones, in a probe run that re-timed the table
  above (0.41–0.47µs per event there): one `Arc` of a stored event sent
  1,000,000 times on the session's own channel, the `Arc` clone included, with
  `push_event` itself at 0.249µs per event with no receiver and 0.250–0.252µs
  with receivers — indistinguishable at that resolution. No receiver is the
  cheapest case, not the slowest: tokio's `Sender::send` takes the tail lock and
  returns `Err` at once, which `push_event` discards. Formatting one
  `write_sse_event` frame cost 0.14µs for a 32B event (253B frame), 0.15µs for
  1KB (1,245B) and 0.19µs for 16KB (16,605B). End-to-end node → hub → SSE over
  loopback (200 events, 4 worker threads; includes the node's Noise upload,
  which dominates the baseline):

  | event text | subscribers | total (200 events) | µs/event |
  | ---------- | ----------- | ------------------ | -------- |
  | 64B        | 0           | 2.21ms             | 11.06µs  |
  | 64B        | 1           | 2.47ms             | 12.33µs  |
  | 64B        | 4           | 2.55ms             | 12.74µs  |
  | 64B        | 16          | 4.48ms             | 22.41µs  |
  | 16KB       | 0           | 6.39ms             | 31.97µs  |
  | 16KB       | 1           | 6.89ms             | 34.44µs  |
  | 16KB       | 4           | 6.67ms             | 33.34µs  |
  | 16KB       | 16          | 8.48ms             | 42.40µs  |

  An extra subscriber adds about 0.7µs per event at both sizes.

- **`GET /api/sessions` stays cheap.** `HubServerState::list_sessions` plus its
  JSON serialization: 0.4µs / 455B at 1 session, 23.8µs / 29,111B at 64, 45.3µs
  / 58,259B at 128, 91.6µs / 116,627B at 256.

- **Hub memory is bounded per session and flat over a long stream.** In-process
  RSS read from `/proc/self/status`: growing one session from 25,000 to 200,000
  events left RSS at 14,732 kB (4.3 MB above start) with the ring at 515 entries
  and 101,465–102,495 bytes. Filling one session with 600 max-size
  (`HUB_EVENT_TEXT_MAX_BYTES`) text events held 500 entries / 8,268,000 bytes —
  the entry cap, under `DEFAULT_HUB_REPLAY_MAX_BYTES` — with a 21.6 MB RSS
  delta. The other server structures are capped too: `producer_cursors` by
  `HUB_PRODUCER_EPOCH_MAX`, `children` by `HUB_MAX_CHILDREN_PER_SESSION`,
  `pending_acks` by `HUB_MAX_PENDING_ACKS`, the broadcast channel by
  `HUB_BROADCAST_CAPACITY`, and the session map by
  `DEFAULT_HUB_MAX_CONNECTED_SESSIONS` plus `HUB_MAX_OFFLINE_SESSIONS`. Both
  session caps count only parent-less records, so up to
  `HUB_MAX_CHILDREN_PER_SESSION` child records per parent sit beside them, each
  with its own ring under `HUB_CHILD_REPLAY_CAPACITY` /
  `HUB_CHILD_REPLAY_MAX_BYTES` and counting against neither cap. The aggregate
  ceiling is the product of those caps with no global memory budget: 200
  connected sessions at ~100 kB of replay each (the synthetic stream's full
  ring) held 19,955,350 bytes with a 79.5 MB RSS delta; after all 200 went
  offline, `HUB_MAX_OFFLINE_SESSIONS` remained holding 12,773,690 bytes and RSS
  stayed 79.6 MB above start, likely because the allocator kept the freed
  memory. The decision on whether to cap offline rings or add a global budget is
  [hub-replay-memory-ceiling](backlog/hub-replay-memory-ceiling.md).

- **The wasm core's patch path is fast; its live cost is linear in cached
  sections.** Driving the checked-in wasm (`TranscriptState::apply` / `view` /
  `fold` in `hrdr-transcript-wasm/src/lib.rs`):

  | entries | events | replay via `apply`      | `view()`             | live text delta | live tool call | reload via `fold` |
  | ------- | ------ | ----------------------- | -------------------- | --------------- | -------------- | ----------------- |
  | 500     | 1,750  | 8.62ms (4.93µs/apply)   | 0.47ms / 128,637B    | 3.584µs         | 11.193µs       | 3.21ms            |
  | 5000    | 17,500 | 53.66ms (3.07µs/apply)  | 3.16ms / 1,299,655B  | 3.389µs         | 10.666µs       | 19.67ms           |
  | 20000   | 70,000 | 281.75ms (4.02µs/apply) | 11.43ms / 5,229,655B | 6.165µs         | 13.630µs       | 69.30ms           |

  The hub's default ring filled to its entry cap with 16KB text events (500
  events, view 8,192,136 bytes) replayed through `apply` in 163.72ms (327.43µs
  per event), with `view()` taking 3.20ms; event size, not transcript length,
  drives that row. Attributed in `hrdr-transcript`: `activity_sections_delta`
  alone is 0.21 / 0.89 / 3.73µs at 500 / 5000 / 20000 entries (250 / 2500 /
  10000 cached sections), `apply_event` 0.02–0.03µs, and the rest is the JSON
  bridge. Today the PWA trims its transcript at `MAX_RETAINED_ITEMS`
  (`web/hub/src/lib/window.js`) and the core's patch path is not yet on the PWA
  live path ([transcript-core](plan/transcript-core.md) Slice 6 pending); these
  are what that path would pay.

**Verdict: not a problem at any measured size or subscriber count, and no hub
optimization is warranted.** At the default config the hub spends 0.40–0.49µs
per event, and an end-to-end event costs 11–42µs including the node's own
upload; a reconnecting PWA gets at most the replay ring's retained events (515
entries, ~100 kB on the synthetic stream; just under the byte cap with max-size
events), planned in ~2µs and formatted in 0.07ms at default config. Sixteen SSE
subscribers add ~10–11µs per event, and a session-list poll at the session cap
is 92µs. The one real limit is aggregate memory: bounded by the product of the
per-session and session caps, with no global budget, so an offline session keeps
its ring until eviction — recorded as a backlog decision. The wasm core's 3–14µs
per live event (and its linear section-tail scan) is negligible under the PWA's
retention cap, so the one-line binary search weighed there is declined below.
Not measured here: the separate `hrdr hub` process RSS (the in-process server
was measured instead), the PWA's browser render cost per event, child rings at
full cap, and any under-load run (the machine was idle under `gatr perf`). No
profiler was run: these are release-mode timings from the probes, with
`gatr perf` used as the measurement lock.

## Hub PWA transcript cost

The performance slot's third candidate: the hub PWA's transcript path on the
client now that it folds and renders through the shared core (Slice 6 part 1,
`3b407c9` — `src/lib/transcript-items.js`, `src/lib/transcript-core-view.js`,
`App.svelte`, the checked-in `wasm/transcript_core_bg.wasm`). Measured on
2027-01-01 on Linux x86_64 (32 cores), each run under the `gatr perf` lock with
no other job running, by two throwaway probes (deleted): a Node probe driving
the checked-in wasm through `CoreTranscript.applyHubEvent` into the real
`createTranscriptItems` over a page harness that mirrors App.svelte's item
bookkeeping (`addItem`/`trimTranscript` at `MAX_RETAINED_ITEMS`, the linear
`findItem` id scan) plus the app's two `$derived` window recomputations per
patch, with no Svelte proxy and no DOM; and a headless Chromium (Playwright
1.66.1) probe serving the built `dist/` and a mock hub, pushing the same stream
into the real page and timing in-page from the SSE response to the last item
painted. The stream is the one Hub cost under load above uses: a repeating
two-entry cycle of a tool call (`ToolStart`, two `ToolOutput` chunks, `ToolEnd`)
and an assistant reply of 16 text deltas, 10 events per entry. Replay rows are
single runs; live rows are medians over 100 text deltas appended to the tail
assistant entry after the replay. The Chromium probe ends its replay with one
extra marker `text_delta` whose painted appearance stops the clock, so a
20,000-entry replay there is 200,001 events.

Before the fix (the tree at `0450b99` plus the probes), the page's item layer
took almost all of the replay, mostly in one function:

| entries | events  | replay (Node) | per event  | wasm `apply` | page items  | live delta | `findItem` calls / item scans per event |
| ------- | ------- | ------------- | ---------- | ------------ | ----------- | ---------- | --------------------------------------- |
| 500     | 5,000   | 562.27ms      | 112.45µs   | 31.13ms      | 514.46ms    | 315.11µs   | 134.03 / 22,318.97                      |
| 5000    | 50,000  | 56,939.25ms   | 1,138.78µs | 345.60ms     | 56,024.75ms | 1,375.83µs | 454.56 / 217,582.74                     |
| 20000   | 200,000 | —             | —          | —            | —           | 1,394.97µs | —                                       |

The 20,000 row's live cost was measured on a core-only prime (the core fed
`apply` alone, its view seeding `coreView`, the retained item window built from
the tail sections and rows); a full 200,000-event replay through the item layer
was not run before the fix, as at the measured per-event cost it takes tens of
minutes. In Chromium at 500 entries — the size the hub's default replay ring
sends a reconnecting page — the stream took 16,269.8ms to paint (3.25ms per
event), 100 text deltas cost 10.55ms each, 100 `tool_output` chunks 10.06ms each
and one delta 71.3ms to its painted markdown.

- **The cost was `syncSectionItems` re-reading every cached section's item on
  every patch.** `sectionItem(section.head)` resolves an item id through the
  page's `findItem`, a linear scan of `transcriptItems` from its end, so the
  sweep cost `cached sections × retained items` per patch and the retention cap
  did not bound it: measured alone it was 260.23µs at 500 entries and 1,218.48µs
  at 5,000 (the probe's `syncSweepUs`), against wasm `apply` at 4.57µs (500) and
  6.90µs (5,000) per live delta. Svelte's `$state` proxy over `transcriptItems`
  multiplies every read in that scan, which is why the same 110µs-per-event path
  is 3.25ms per event in the browser. The core replaces its cached section list
  only from the patch's `sections_from` on (`activity_sections_delta`: every
  section ending before `earliest_dirty` is untouched), so the fix is
  `syncSectionItems(from)` walking `coreView.sections.slice(from)` alone. A
  patch now resolves 4.5 items and scans 6.9 of them instead of 134 / 22,319 at
  500 entries and 455 / 217,583 at 5,000, and `tests/transcript-items.test.js`
  asserts the count is the same at 4 and at 40 cached sections.

After the fix, on this tree:

| entries | events  | replay (Node)         | per event          | wasm `apply` | page items | live delta | retained state heap |
| ------- | ------- | --------------------- | ------------------ | ------------ | ---------- | ---------- | ------------------- |
| 500     | 5,000   | 55.14ms               | 11.03µs            | 30.26ms      | 8.66ms     | 11.80µs    | 649.59 kB           |
| 5000    | 50,000  | 1,122.97ms            | 22.46µs            | 297.78ms     | 301.59ms   | 31.56µs    | 2,516.01 kB         |
| 20000   | 200,000 | 12,556.8ms (Chromium) | 62.78µs (Chromium) | —            | —          | 89.32µs    | 7,686.34 kB         |

The Node 20,000 row is the core-only prime, as above; its replay figure is
headless Chromium on the rebuilt `dist/`, from stream response to last item
painted. Chromium's own replay rows: 500 entries 159.4ms to painted (0.03ms per
event), 5,000 entries 1,844.6ms (0.04ms), 20,000 entries 12,556.8ms (0.06ms). A
live delta at 500 / 5,000 / 20,000 entries: 100 text deltas 0.62 / 0.63 / 0.69ms
each (that burst includes the one 60ms `STREAM_MARKDOWN_INTERVAL_MS` debounced
markdown parse, so the deltas' own cost is 0.02 / 0.03 / 0.09ms), 100
`tool_output` chunks 0.01 / 0.02 / 0.05ms each, and one delta to its painted
markdown 60.8 / 60.8 / 60.9ms — the debounce alone, the parse no longer
measurable beside it.

- **What is left per event is flat and small.** Per live delta, the means of the
  three buckets the probe timed over the 100 deltas (which sum to 11.89 / 31.81
  / 99.65µs, above the median totals in the table because the distribution is
  skewed right):

  | entries | live delta (median) | wasm `apply` | page items | derived window maps |
  | ------- | ------------------- | ------------ | ---------- | ------------------- |
  | 500     | 11.80µs             | 4.57µs       | 1.82µs     | 5.50µs              |
  | 5000    | 31.56µs             | 6.90µs       | 12.68µs    | 12.23µs             |
  | 20000   | 89.32µs             | 13.60µs      | 61.03µs    | 25.02µs             |

  The `sectionMemberOf` scan of all cached sections, measured on its own, is
  0.57 / 5.33 / 26.71µs at 250 / 2,500 / 10,000 sections. The 20,000 row comes
  from the core-only prime, so that row's buckets and these scan figures are
  separate measurements and do not subtract into one another. Over a replay the
  same buckets average 6.05 / 5.96µs of wasm `apply` and 1.73 / 6.03µs of page
  items per event at 500 / 5,000 entries (the replay mixes cheaper tool events
  in with the text deltas). A 20,000-entry session therefore replays 200,001
  events to a painted transcript in 12.56s and streams at a median of 11.80 /
  31.56 / 89.32µs per live delta.

- **Retention bounds the DOM and the items, not the transcript mirror.**
  `transcriptItems` holds `MAX_RETAINED_ITEMS` items with `entryItems` /
  `sectionItems` pruned with them (1000 items, 500 section items and 500 members
  at both 5,000 and 20,000 entries), while `coreView.entries` /
  `coreView.sections` follow the whole transcript (500 / 250, 5,000 / 2,500,
  20,000 / 10,000) — the page's live JS heap with the replay done and a forced
  GC was 649.59 kB / 2,516.01 kB / 7,686.34 kB, which is 1.30 / 0.50 / 0.38 kB
  per entry: a fixed baseline plus a per-entry term, about 0.4 kB per entry at
  20,000, beside the wasm module's own state. Nothing is retained past the
  transcript and the core's patch indices name the mirror's indices, so trimming
  it is not available.
- **The one real cost left is the tool's own reply rendering: a streamed
  markdown reparse re-highlights the whole code block from scratch.** The
  streaming entry reparses on its timer and `highlight_code` (the wasm export)
  builds a fresh `HighlightCache` per call with no stateful handle (see
  [transcript-core](transcript-core.md)). In jsdom with the shared highlighter
  installed, `renderMarkdown` of a fenced `rust` block costs 7.14ms at 10 lines,
  20.96ms at 50, 71.63ms at 200 and 182.05ms at 500, against 0.94 / 2.60 / 7.92
  / 22.49ms for the same line count of prose; `highlight_code` alone is 0.86 /
  4.13 / 16.16 / 39.84ms, so most of the block's cost is marked and DOMPurify
  walking the highlighter's spans. In Chromium one delta carrying a 200-line
  fenced block takes 148ms from write to painted, against 110ms for 200 lines of
  prose and 60.8ms for a delta with no markdown work. A 200-line block streamed
  in 16-character chunks paid 119 reparses for 4,317.37ms of parse time (median
  36.97ms, max 73.18ms) in jsdom — the main thread is pinned while such a block
  arrives. That is
  [hub-pwa-streamed-code-block-reparse](backlog/hub-pwa-streamed-code-block-reparse.md).

**Verdict: the page-side transcript path was the problem, and the fix above
clears it — nothing in the transcript path is a problem at any measured size.**
Before it, a 500-entry reconnect took 16.3s to paint in Chromium and every
streamed delta cost 10ms; at 5,000 entries 50,000 events cost 56.9s in Node at
1.14ms per event and 1.38ms per live delta. After it, a 20,000-entry session
paints a full 200,001-event replay in 12.56s and streams at a median of 11.80 /
31.56 / 89.32µs per live delta, with the retention cap bounding the DOM and the
mirrors' memory at about 0.4 kB per transcript entry at 20,000. The remaining
cost in the PWA's rendering is the full markdown-and-highlight reparse of a
streamed reply with a large code block, which is a decision on the backlog. Not
measured here: the browser's paint and layout cost of scrolling or resizing, a
real tab's memory (the heap figures are Node's after a forced GC), touch and
wheel input latency, hardware slower than this machine, and any loaded run (the
machine was idle under `gatr perf`). The 20,000-entry replay through the item
layer before the fix and a 5,000-entry Chromium replay before it were not run —
tens of minutes each at the measured per-event cost — and their per-event costs
were measured instead.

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

- **Declined 2027-01-01 — indexing the page's item ids (`findItem`) instead of
  scanning `transcriptItems` (measured).** The linear id scan is what made the
  page's `syncSectionItems` sweep quadratic; with the sweep bounded to the
  core's replaced section tail, a patch resolves 4.5 item ids and scans 6.9
  items (134 / 22,319 at 500 entries and 455 / 217,583 at 5,000 before), 1.82µs
  of the 11.89µs live delta at 500 entries. A map from item id to item would
  need maintenance at every removal site — `trimTranscript`, `dropItem`,
  `detachItem`, a member leaving its section — where a stale entry would hand
  back a dropped item; revisit only if `MAX_RETAINED_ITEMS` or the cached
  section count grows by an order of magnitude. Method and numbers: Hub PWA
  transcript cost above.

- **Declined 2027-01-01 — indexing the entry-to-section lookup
  (`sectionMemberOf`) (measured).** It scans the cached sections linearly: 0.57
  / 5.33 / 26.71µs at 250 / 2,500 / 10,000 cached sections, so a live text delta
  in a 20,000-entry session costs 89.32µs in all, of which 26.71µs is that scan.
  A ranged index would have to stay in step with the section tail the core
  replaces on every patch, for a per-delta cost already under 0.1ms at 20,000
  entries; revisit with transcripts an order of magnitude larger or a measured
  stutter. Method and numbers: Hub PWA transcript cost above.

- **Declined 2027-01-01 — running the TUI/render off the main thread, or one
  worker per transcript (measured).** A thread split would move what costs
  nothing and leave what costs everything: `App::sync_panes` 0.1µs a frame
  (2.5µs with eight sub-agent panes) and a delta fold (`Pane::apply`) 0.1–0.3µs,
  against a frame of 0.14ms at the `scrollback` cap and 0.54ms at 5000 entries.
  The active pane's own materialise walk is what the frame spends that on —
  77–93 % of it at 5000–20000 entries idle and 67–87 % under load — and a render
  thread would still do it; caching it would touch hit testing and scroll
  anchoring for a saving of 34µs at the cap (88µs under load) and 0.42ms at 5000
  entries. Method and numbers: Frame cost under load above.

- **Declined 2027-01-01 — sharing the SSE frame or batching subscriber writes
  (measured).** `write_sse_event` (`hub/server/sse.rs`) formats a fresh frame
  per subscriber per event; measured at 0.14–0.19µs a frame (a 16KB event
  included) and about 0.7µs per extra subscriber per event end to end, with the
  node's own upload dominating the baseline (11µs a small event, 32µs a 16KB
  one). A shared buffer or batching is not worth touching the stream's write
  path for that. Method and numbers: Hub cost under load above.

- **Declined 2027-01-01 — binary-searching the cached section tail in
  `activity_sections_delta` (measured).** The linear `position` over `previous`
  (`hrdr-transcript/src/activity.rs`) costs 0.21 / 0.89 / 3.73µs per live event
  at 500 / 5000 / 20000 entries, with `apply_event` itself at 0.02–0.03µs; the
  PWA trims its transcript at `MAX_RETAINED_ITEMS` and budgets 3–6µs per applied
  text event including the wasm JSON bridge, so the scan is negligible there.
  Revisit if hub durable history or a raised retention cap puts far larger
  transcripts through live patches. Method and numbers: Hub cost under load
  above.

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
