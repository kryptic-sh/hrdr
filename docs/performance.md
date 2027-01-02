# Performance

Measurements, optimizations already in place, and optimizations weighed and
declined, so nobody re-hunts them.

## The performance slot

Owner (2027-01-01): one work slot is dedicated to keeping hrdr snappy under
heavy load, always on besides the bugs/UX slot. Its work source: the open items
in this doc (the per-frame costs below; attach reads on the UI thread and the
Windows memory cache were measured and declined on 2027-01-02, see below), the
performance backlog items, and measurements taken under load — several parallel
worktree builds and test runs, big transcripts (5000+ entries), the hub with
several connected sessions. When nothing is queued it measures first and files
the bottleneck it finds (numbers from a command just run, the method noted
here), then slices the fix. **Measure before changing anything, and clear the
cost it names**; record declined ideas below with the reason, as the sections
here do. The first candidate, running the TUI/render off the main thread, was
measured on 2027-01-01 and declined — see Frame cost under load below. The
second, the hub under load and its memory growth, was measured on 2027-01-01 and
is in Hub cost under load below; it named a memory-ceiling decision that is on
the backlog. The third, the hub PWA's own transcript path on the client once it
folds and renders through the shared core, was measured the same day and is in
Hub PWA transcript cost below: it named one quadratic sweep in the page's item
layer, which is fixed, and one remaining cost in the streamed markdown reparse,
which the slot took next and fixed, measured below. The fourth, the hub serving
several connected node sessions and several PWA pages at once, was measured the
same day and is in Hub under several sessions below: per-event cost stayed flat
from 1 to 32 sessions, pages cost linearly in what they subscribe to and nothing
was quadratic, so no fix was sliced and no backlog item was filed; the next
candidate is the node-side per-event upload path, named at the end of that
section. The fifth, that node-side upload path, was measured the same day and is
in Node upload path below: it named one double serialization, which is fixed,
and one zeroed Noise buffer per frame, which the next slot fixed and measured
there. The sixth, the per-frame full-transcript layout walk, was measured on
2027-01-02 and is in Frame layout walk below: it named three per-frame wastes —
a copy of every assembled block, a fingerprint hashed for every block to key the
block cache, and the activity summary rebuilt every frame instead of cached —
all three fixed, which halved the walk's per-block cost. The seventh, the
submit-time `@mention` attach reads on the UI thread, was measured on 2027-01-02
and is in Attach reads on the UI thread below: text, directory and `:command`
expansion is 9µs–0.9ms, and the only stall over 1ms — a 20 MB media attachment
at 12–17ms — is `Attachment::new`'s SHA-256 and pdf payload walk rather than the
read, so the async move and the read-path copies were declined. The remaining
open items were measured the same day and declined too: the Windows memory
cache, whose loss on a coarse-mtime root is 0.27ms a turn (297.55µs cold against
30.32µs cached over 40 files), and the grep backlog item's whole-file read, at
most ~1.1ms of a 5.2–5.6ms 20 MB scan. The eighth, long-running session memory
growth (`docs/backlog/session-memory-growth.md`), was measured on 2027-01-02 and
is in Pane transcript memory below: it named unbounded sub-agent pane and
backfilled transcripts, both now capped, and left the model-message, cache and
per-pane-state candidates on the backlog.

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
  (`materialize_transcript` → `flush` per assembled block: a block-cache hit and
  an `Rc` clone per cached block; a `BodySource::Dynamic` block takes the
  `lazy_height`/`render()` path instead, `ui/assembly.rs`). In this measurement
  it was 77–93 % of the frame at 5000–20000 entries idle and 67–87 % under load,
  and linear in entries — about 0.07–0.09µs per entry idle and 0.11–0.18µs per
  entry under load. Its per-block cost is about half that now, and the walk's
  current numbers are in Frame layout walk below. `prune_scrollback` runs only
  on a push (`App::push_entry`, `send.rs`), so a session in use sits at the
  `scrollback` cap (default 500 entries): 34µs of a 143µs frame idle, 88µs of
  476µs under load. A resumed longer session is not pruned until its next push,
  so the 4800-entry session above keeps its size and pays about what the 5000
  row does — 0.54ms a frame idle, 0.81ms under load.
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

## Frame layout walk

The performance slot's sixth candidate, named by Known per-frame costs below:
the active pane's own per-frame layout walk — `materialize_transcript`
(`ui/assembly.rs`: `cached_assembly` → `materialize_transcript` → `flush` for
every assembled block) plus the chunk passes in `ui/mod.rs`'s `draw_chunks` (the
`cum` running total, the logo scan and the tool hit map). Measured on 2027-01-02
in `--release` on Linux x86_64 with a throwaway probe (deleted), each run under
the `gatr perf` lock with no other job running (gatr drained the jobs ahead of
each run; the disk reported idle, 0.00–0.50 ms a request, at the start of every
run). The probe drove the real `App` and `ui::draw` in a `--release` test binary
against a synthetic transcript — a repeating four-entry turn of a user prompt,
an assistant markdown reply, a settled reasoning block and a finished shell
call, three assembled blocks per four entries — at 100×40, 300 warm frames each.
"walk" is `cached_assembly` + `materialize_transcript` at the width
`draw_chunks` uses, "frame" the whole `ui::draw` into a `TestBackend`, "cold"
one walk after `clear_transcript_cache`, and "per entry" the walk divided by
transcript entries.

Before the fix (this tree plus the probe):

| entries | frame   | walk    | per entry | cold    |
| ------- | ------- | ------- | --------- | ------- |
| 500     | 143.6µs | 26.6µs  | 53ns      | 873.5µs |
| 5000    | 427.5µs | 300.0µs | 59ns      | 7.00ms  |
| 20000   | 1.429ms | 1.252ms | 62ns      | 31.36ms |

After the fix below, in the same probe:

| entries | frame   | walk    | per entry | cold    |
| ------- | ------- | ------- | --------- | ------- |
| 500     | 125.3µs | 11.0µs  | 21ns      | 790.2µs |
| 5000    | 271.9µs | 138.2µs | 27ns      | 7.08ms  |
| 20000   | 852.0µs | 688.7µs | 34ns      | 31.99ms |

The walk is now 9 % of the frame at the 500-entry scrollback cap, 51 % at 5000
entries and 81 % at 20000, against 19 %, 70 % and 88 % before; the one-off cold
rebuild is unchanged (7.08ms at 5000 entries against 7.00ms, 31.99ms at 20000
against 31.36ms), as it should be — nothing here caches the layout across
frames.

Per-block cost, 5000 entries, three transcript shapes (a chat-only transcript is
every block cached; section-heavy folds an activity section behind its summary
in every turn, so half the blocks are summaries):

| shape         | blocks | per block before | per block after |
| ------------- | ------ | ---------------- | --------------- |
| mixed         | 3750   | 78ns             | 37ns            |
| chat-only     | 5000   | 60ns             | 35ns            |
| section-heavy | 3334   | 81ns             | 34ns            |

Timed in the probe alongside the walk (5000 entries, mixed transcript): the
chrome fingerprint 11ns per block; a copy of the assembled `PendingBlock` 13ns
per block (49.8µs over the 3750 blocks); a block-cache hit 8ns per block, but
only 2500 of the 3750 blocks ever entered that cache; and the `cum` pass over
the chunks 2.2µs in all. The same probe after the fix: the chrome key 4ns, every
one of the 3750 blocks in the block cache, a cache hit 15ns per block, the `cum`
pass 2.1µs.

- **Fixed: every assembled block was copied on every frame.**
  `materialize_transcript` cloned the `PendingBlock` out of the cached assembly
  before calling `flush`, which took it by value — so a cached block the frame
  only reads was copied anyway (13ns a block, measured). `flush` now borrows the
  block and clones one only where the build has to outlive the call (the boxed
  on-demand builder of an animated block: the header, an open thought).
  `materialize_transcript` also reserved its chunk and message vectors to the
  assembled block count instead of growing them from empty every frame. Walk at
  5000 entries 300.0µs → 251.8µs, frame 427.5µs → 383.3µs.
- **Fixed: the chrome was hashed into a fingerprint for every block every
  frame.** `chrome_hash` ran a `DefaultHasher` over the kind, role, pad, style
  and lent rows of every block (11ns a block, measured) to produce a `u64` that
  was only ever compared, never used as a map key (the block cache is keyed by
  `(cache_id, slot)`). It is now a `ChromeKey` compared field by field, with the
  lent rows' fingerprint taken only when a block has lent rows — the stats line
  closing a turn, one block a turn. Walk at 5000 entries 251.8µs → 230.2µs,
  frame 383.3µs → 360.1µs.
- **Fixed: a section's activity summary was the one dynamic block, rebuilt every
  frame.** `activity_summary_block` gave it a `BodySource::Dynamic`, so every
  frame the walk checked it against the transcript, hashed its block key for the
  lazy-height map and boxed a fresh lazy builder (42ns a block above the cached
  cost, from the two shapes' measured per-block figures above), and every frame
  its rows were on screen it re-packed them. It was made dynamic when the
  summary line reported live thinking time; since 7edb945 the summary carries
  settled work only (`ActivitySummary`), so nothing on the line moves between
  frames — and the summary, the member sequence and the width are all in the
  body key already, so a member settling or a resize re-renders it. The
  summary's body and its block rows are now cached like every other block's
  (`cached_body` and the block cache, `ui/tool_group.rs`), each in a cache slot
  of its own: the section head's index is also the head member's — its body slot
  and its block slot — so `summary_body_slot` and `summary_block_slot`
  (`ui/assembly.rs`) keep the summary's body and rows apart from a head member's
  own block, which is emitted at that index in a listed section with the head
  member's body open, under `/verbose`, and for a thought `/thinking` holds open
  beside a tool member. `DynamicBody::Activity` is gone. Walk at 5000 entries
  230.2µs → 138.2µs, frame 360.1µs → 271.9µs.

Red proofs (each seen failing before its fix):
`an_unchanged_frame_clones_no_assembled_block` counts `PendingBlock` clones in a
`#[cfg(test)]` thread-local (the form `ASSEMBLY_ENTRY_VISITS` and
`tool_lines_renders` use) and read 20 for the 20 blocks of an unchanged 20-entry
frame with the copy back, 0 after;
`an_unchanged_frame_reuses_the_section_summary_rows` asserts the summary's body
sits in the body cache under `summary_body_slot` and its `block_cache_ptr` is
`Some` under `summary_block_slot` and unchanged across an idle frame, and read
"the summary's block is laid out once, into the block cache" against a summary
routed off the block cache;
`a_section_summary_and_its_head_member_keep_their_own_cache_slots` puts a listed
section's head member body open, `/verbose` and `/thinking` on the head index
and asserts both blocks' pointers are `Some`, distinct and unchanged across an
idle frame, and read "the summary's rows are cached under their own slot" with
the summary's rows left on the plain slot.

**Verdict: three per-frame wastes fixed, which halved the walk's per-block cost;
the remainder is the floor of an uncached layout.** What is left per block is
the block-cache hit itself (15ns measured), the `Chunk` push and the `cum`/hit
map passes, and the same `O(entries)` walk the doc above declined to cache — the
layout cache stays declined on the same reasoning (Frame cost under load), and
this measured walk is the number to beat: 11.0µs at 500 entries, 138.2µs at
5000, 688.7µs at 20000. Not measured here: a loaded machine, per-frame cost
while streaming, and the `hrdr hub` node path (untouched).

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
broadcast channel (`record_event` also calls `bound_hub_event` itself —
`hub/server/state.rs` — beside the node-side call in `enqueue_upload_event`,
`hub/client.rs`). Default-config catch-up after the stream:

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
- **The one real cost left was the tool's own reply rendering: a streamed
  markdown reparse re-highlighted the whole code block from scratch.** The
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
  arrives. The performance slot then took that cost, fixed below.

  Those figures predate this measurement and come from a probe whose 200-line
  block was not recorded — 119 reparses at the stated 16-character chunking is
  at most 1,904 bytes streamed, against the 3,558 bytes of the block below — so
  the two runs are not comparable row for row, and the table is the current
  measurement. Its 71.63ms 200-line render and 16.16ms `highlight_code` read as
  cold, like this probe's 82.44ms closing render, where the table's 24.82ms and
  8.56ms are warm.

  **Fixed 2027-01-02: an unfinished fence renders plain until it closes.**
  `renderMarkdown(text, { streaming: true })` — the call `MarkdownText.svelte`'s
  streaming parse now makes (`src/lib/markdown.js`) — renders a `code` token
  whose closing fence has not arrived as escaped plain text, so the growing
  block no longer runs the highlighter and its spans on every tick. The token is
  an unclosed fence when it is not indented code and the text after its opening
  fence line is not closed by a matching closer — same fence character, at least
  as long (`isUnclosedFence`). Colour lands when the closing fence arrives, or
  on a non-streaming render (a final reply whose last fence never closed still
  colours), and a closed block ahead of the open one keeps its colour. Measured
  with a throwaway Node probe (deleted) in the hub package: jsdom document as
  globals, the checked-in wasm highlighter installed through
  `setCodeHighlighter` behind a call counter, a 200-line fenced `rust` block
  (3,547 bytes of body, 3,558 fenced, 40 repeats of a five-line function)
  streamed in 16-character chunks with a timed
  `renderMarkdown(accumulated, { streaming: true })` per chunk; the same text
  without the option, the closed block followed by a sentence of prose repeated
  12 times, and 200 lines of `- item` prose streamed the same way; the closed
  block rendered once and `highlightBlock` on its body alone, medians of 5; each
  run under `gatr perf`. Before, streaming the block paid 223 reparses for
  2,935.40ms of parse time (median 12.92ms, max 37.69ms), the highlighter called
  on all 223. After, the same 223 reparses cost 216.03ms (median 0.52ms),
  1,697.62ms for the closed block plus prose, and the prose control over its 831
  reparses 2,024.88ms against 2,358.42ms before (the control moves about 14%
  between runs, which is the probe's own noise). A second after run agreed:
  221.60ms, median 0.53ms.

  | streamed 200-line block, 16-char chunks | before              | after               |
  | --------------------------------------- | ------------------- | ------------------- |
  | fenced block, total of 223 reparses     | 2,935.40ms          | 216.03ms            |
  | fenced block, median / max reparse      | 12.92 / 37.69       | 0.52 / 82.75        |
  | highlighter calls over the stream       | 223                 | 1                   |
  | closed block + prose, total of 284      | 4,438.34ms          | 1,697.62ms          |
  | closed block + prose, highlighter calls | 284                 | 62                  |
  | prose stream (control), 831 reparses    | 2,358.42ms / 2.44ms | 2,024.88ms / 2.32ms |
  | closed block rendered once (warm)       | 27.88ms             | 24.82ms             |
  | `highlightBlock` on its body alone      | 8.11ms              | 8.56ms              |

  The one after-fix maximum is the closing chunk: a diagnostic run of the same
  stream showed every sample at 4.72ms or under except the 223rd and last chunk
  (the one that completes the closing fence) at 82.44ms — the 200-line block
  highlighted once, cold in a fresh Node process; the same render warm is the
  24.82ms in the table. What is left: once a large block has closed, streaming
  prose after it in the same entry still reparses and re-highlights that closed
  block on every tick — the 62 calls are the closing chunk plus the 61 chunks
  after it, each a reparse the size of the closed block's own 24.82ms (8.56ms of
  it `highlight_code`). A per-block cache of the highlighted spans would take
  only the highlighter's share; the larger part is marked and DOMPurify walking
  those spans, which would need a block's sanitized markup kept across reparses.

**Verdict: the page-side transcript path was the problem, and the fix above
clears it — the quadratic sweep and the streamed block's per-tick re-highlight
are gone, and nothing else in the transcript path is a problem at any measured
size.** Before it, a 500-entry reconnect took 16.3s to paint in Chromium and
every streamed delta cost 10ms; at 5,000 entries 50,000 events cost 56.9s in
Node at 1.14ms per event and 1.38ms per live delta. After it, a 20,000-entry
session paints a full 200,001-event replay in 12.56s and streams at a median of
11.80 / 31.56 / 89.32µs per live delta, with the retention cap bounding the DOM
and the mirrors' memory at about 0.4 kB per transcript entry at 20,000. The
remaining cost in the PWA's rendering was the full markdown-and-highlight
reparse of a streamed reply with a large code block; an unfinished fence now
renders plain until it closes, which took a streamed 200-line block from
2,935.40ms over 223 ticks (median 12.92ms) to 216.03ms (median 0.52ms) with one
highlight at close. One cost is left, bounded by the block rather than growing
with the reply: a closed large block is reparsed on every tick while prose
streams after it, at that block's own render (24.82ms per tick at 200 lines,
recorded above). Not measured here: the browser's paint and layout cost of
scrolling or resizing, a real tab's memory (the heap figures are Node's after a
forced GC), touch and wheel input latency, hardware slower than this machine,
and any loaded run (the machine was idle under `gatr perf`). The 20,000-entry
replay through the item layer before the fix and a 5,000-entry Chromium replay
before it were not run — tens of minutes each at the measured per-event cost —
and their per-event costs were measured instead.

## Hub under several sessions

The performance slot's fourth candidate, after the single-session Hub cost under
load section and the PWA's own transcript path above: the hub serving several
connected node sessions and several PWA pages at once. Measured on 2027-01-01 in
`--release` on Linux x86_64 (32 cores, AMD Ryzen 9 9950X3D) with throwaway
probes (deleted), each run under the `gatr perf` lock with no other job running
(the disk reported busy at the start of one in-process set): a `#[test]` driving
`HubServerState::record_event`, `list_sessions` and `plan_stream_catch_up` on
`test_hub_state()` with 1–32 sessions, one thread per session (a barrier to
start together) to force contention, and threads polling `list_sessions` in a
tight loop as a worst case; a real `HubServer` with ten real `HubClient` nodes
over loopback and 0–20 raw SSE page readers; a fresh process per run for the RSS
figures; and a Node script re-running the checked-in wasm's 500-event ring
replay. The stream is Hub cost under load's: a repeating two-entry cycle of a
tool call (`ToolStart`, two `ToolOutput` chunks, `ToolEnd`) and an assistant
reply of 16 text deltas, 10 events per entry, texts a few bytes long. Every row
is the median of three runs. The ring ends at 515 entries per session on that
stream, as in Hub cost under load; the byte totals there and here differ only
because each probe's event strings and session ids are its own.

Re-running Hub cost under load's numbers on this tree:

| entries | events  | `record_event` | µs/event | replay ring at end    |
| ------- | ------- | -------------- | -------- | --------------------- |
| 500     | 5,000   | 2.42ms         | 0.48µs   | 515 entries, 118,930B |
| 5000    | 50,000  | 21.62ms        | 0.43µs   | 515 entries, 119,820B |
| 20000   | 200,000 | 83.24ms        | 0.42µs   | 515 entries, 120,335B |

They all hold: 0.48 / 0.43 / 0.42µs per event against the recorded 0.49 / 0.40 /
0.40µs, the ring still tops out at 515 entries, and the 500-event 16KB-text ring
replayed through the checked-in wasm is 161.23ms (159.96–162.35ms; 319.91–
324.70µs per event) against the recorded 163.72ms, with an identical view of
8,192,136 bytes and `view()` at 2.42–2.56ms (3.20ms recorded). `record_event`
does call `bound_hub_event` on this tree (`hub/server/state.rs`), which the
earlier section's note said it did not.

- **Per-event cost is flat in the session count; only the one session map lock
  serializes under saturation.** Round-robin over the sessions on one thread and
  one thread per session, 5,000 events each:

  | sessions | events  | one thread | one thread per session  | rings at end               |
  | -------- | ------- | ---------- | ----------------------- | -------------------------- |
  | 1        | 5,000   | 0.50µs     | 0.50µs (2.01M events/s) | 515 entries, 116,870B      |
  | 5        | 25,000  | 0.52µs     | 0.76µs (1.32M events/s) | 2,575 entries, 584,350B    |
  | 10       | 50,000  | 0.52µs     | 0.76µs (1.31M events/s) | 5,150 entries, 1,168,700B  |
  | 20       | 100,000 | 0.52µs     | 0.75µs (1.33M events/s) | 10,300 entries, 2,342,550B |
  | 32       | 160,000 | 0.52µs     | —                       | 16,480 entries, 3,751,170B |

  The 20- and 32-session byte totals exceed 116,870B a session because the
  session ids that are one character longer (`sess-10` and up) add a byte to
  every ring entry's envelope: 10 sessions × 515 entries = +5,150B at 20
  sessions and 22 × 515 = +11,330B at 32. Every event and every poll takes the
  one `sessions` mutex (`HubServerState::sessions`): one thread alone moves
  2.01M events/s, and two or more threads settle at 1.3M events/s aggregate
  (0.75–0.76µs an event), so the lock serializes and costs about a third of the
  throughput once saturated. Real load is nowhere near it: a streaming session
  uploads tens of events a second, so ten sessions at 50 events a second is
  500/s — 0.04% of that ceiling, and 0.26ms a second of hub CPU at 0.52µs an
  event.

- **A page poll is µs, and pages poll every 4s.** `list_sessions` plus its JSON
  serialization: 0.29µs / 450B at 1 session, 1.58µs / 2,246B at 5, 3.42µs /
  4,491B at 10, 7.82µs / 8,991B at 20, 26.65µs / 28,791B at 64 and 113.39µs /
  115,347B at 256 (this probe's are 12% and 24% above the earlier section's
  23.8µs at 64 and 91.6µs at 256, on bodies 320B and 1,280B larger; the
  difference was not attributed). Over loopback HTTP at ten sessions one
  `GET /api/sessions` is 40.0–45.4µs with a 4,541B body. The PWA polls the list
  every `POLL_MS` (4000ms, `App.svelte`), so five pages make 1.25 polls a second
  — some 56µs/s of hub time — plus an immediate list refresh on a
  `status_update` (`refreshSessions()`), which is the only stream event that
  fetches the list itself; turn boundaries only invalidate an in-flight refresh.
  `status_update` is not periodic: the TUI sends it from `sync_hub_registration`
  (`hrdr-tui/src/app/hub.rs`) only when its session snapshot changes. Worst-case
  contention, ten sessions streaming with one thread each: 4 threads polling
  `list_sessions` as fast as they can (204–218k polls/s) slowed events from
  0.75µs to 1.3µs, and 16 pollers (450–496k polls/s) to 3.4µs.

- **Fan-out is per subscribed page and linear in it.** Broadcast send on the
  session's channel: 0.0155µs with no receiver and 0.0265–0.0266µs with 1, 4 or
  16 undrained receivers (Hub cost under load's 0.015 / 0.027 hold). End to end,
  with ten real nodes over loopback sending 200 events each (2,000 events) and
  pages reading their selected session's stream:

  | pages | placement                           | hub accepted all events | µs/event (median) |
  | ----- | ----------------------------------- | ----------------------- | ----------------- |
  | 0     | —                                   | 3.91–4.48ms             | 1.95–2.24 (2.10)  |
  | 5     | one on each of five of the sessions | 4.53–5.08ms             | 2.26–2.54 (2.39)  |
  | 5     | all five on one session             | 4.65–5.06ms             | 2.33–2.53 (2.45)  |
  | 20    | two on each session                 | 5.61–5.81ms             | 2.81–2.90 (2.82)  |

  Five pages on one session cost about the same as five spread over five
  sessions, because a page only receives its own selected session's events. Per
  event frame sent to a page the median rows come to 0.58µs (5 pages on 5
  sessions: +0.29µs an event over 2,000 events, 1,000 frames), 0.70µs (5 on one
  session: +0.35µs an event, 1,000 frames) and 0.36µs (20 pages, two a session:
  +0.72µs an event over 4,000 frames). That is `write_sse_event` formatting plus
  a socket write per page per event (formatting alone is 0.14–0.19µs a frame, as
  measured above); the probe did not time the socket write on its own. Nothing
  here is quadratic in sessions × pages: the extra cost is the frames the pages
  are sent, linear in the pages a session has. The enqueue loop of the 2,000
  events is 0.82–1.22ms of each row.

- **A page's reconnect replays the ring in about 0.1ms.** Catch-up for a page
  connecting to a session with a full ring (515 entries, 150,345 frame bytes in
  this probe's stream): `plan_stream_catch_up` 2.0–4.5µs and formatting every
  frame 0.08–0.17ms. Twenty pages opening on ten sessions at once is some 3ms in
  all.

- **Memory per connected session and per page.** In-process, ten sessions with a
  full ring (5,150 entries, 1,168,700 bytes of ring JSON) took RSS from about
  10MB to about 19MB — 8.8–9.2MB, about 0.9MB a session against about 117kB of
  ring JSON each, the rest allocator retention from per-event serialization
  churn. Through loopback in a fresh process, where the hub, ten nodes and the
  page readers share it: the ten node connections added 16.0–16.8MB (about 1.6MB
  a connection, the node's own outbox and Noise buffers included), twenty idle
  SSE page connections added 0.70–0.83MB (about 35–41kB a page, the probe's own
  reader buffer included), and 2,000 events over the ten sessions added
  2.5–3.2MB. Rings stayed bounded at 515 entries a session in every run; the
  aggregate ceiling is the memory decision already on the backlog as
  hub-replay-memory-ceiling.

- **No mechanism behind it.** Checked against the code before and after
  measuring: no per-event clone of a transcript (`push_event` serializes the
  envelope once into a `StoredHubEvent` and shares it by `Arc` with the ring and
  every subscriber); no per-page full re-send (live pages get one frame per new
  event, and the whole ring only on connect or a broadcast `Lagged`, bounded by
  the ring); no unbounded map keyed by session (the session map is capped by
  `DEFAULT_HUB_MAX_CONNECTED_SESSIONS` and `HUB_MAX_OFFLINE_SESSIONS`, children
  by `HUB_MAX_CHILDREN_PER_SESSION`, `producer_cursors` by
  `HUB_PRODUCER_EPOCH_MAX`, `pending_acks` by `HUB_MAX_PENDING_ACKS`, the
  broadcast channel by `HUB_BROADCAST_CAPACITY`); and no lock held across an
  await (the `sessions` guard is taken in synchronous blocks and dropped before
  the SSE catch-up's and the node loop's awaits). The one shared point is the
  `sessions` mutex, and its measured ceiling is orders of magnitude above any
  load these sessions produce.

**Verdict: no bottleneck at any measured session or page count, and no fix was
sliced.** Per-event hub cost is flat from 1 to 32 sessions (0.50–0.52µs an
event), the loopback path with ten nodes and twenty pages is 2.81–2.90µs an
event, a page's reconnect costs about 0.1ms, a page poll 3.4µs at ten sessions,
and memory is bounded per session and linear in connections. The earlier hub
numbers hold. Not measured here: the RSS of a separate `hrdr hub` process (the
in-process server was measured, and the loopback process holds the nodes too); a
real browser's pages (the pages were raw SSE readers in the probe process, and
the page's own render cost is Hub PWA transcript cost above); network latency
and loss; a loaded machine; 16KB events or child sessions across several
sessions and pages; `Lagged` catch-up from a genuinely slow page; and the
node-side upload path, which is the gap between the hub's 0.50–0.52µs an event
and the loopback's 1.95–2.90µs. That path is the next candidate:
`enqueue_upload_event` (`hub/client.rs`) serializes the whole upload to bytes
only to count them for the outbox cap, `outbox_snapshot` deep-clones each
pending upload (event strings included) for the flush batch, and `flush_outbox`
serializes it again as `HubFrame::Event`. No stage of it was timed here, and its
size is unsettled: Hub cost under load's single-node baseline (11µs a small
event, 32µs a 16KB one) and this section's ten-node 1.95–2.24µs a small event
are about five times apart and were not reconciled — the earlier probe drove one
node with its own 200 events, this one ten nodes uploading at once with few-byte
texts, and its timing window includes the sequential enqueue loop (0.82–1.22ms
of each row).

## Node upload path

The performance slot's next candidate, named by Hub under several sessions
above: the node-side path between the hub's `record_event` and the loopback
round trip. Measured on 2027-01-01 in `--release` on Linux x86_64 (32 cores, AMD
Ryzen 9 9950X3D) with a throwaway probe (deleted), each run under the
`gatr perf` lock with no other job running: a `#[test]` under
`hub/client/tests/` timing the stages of `enqueue_upload_event`,
`outbox_snapshot` and `flush_outbox` on a bare `SharedClientState`,
`write_bytes` and `read_hub_frame` over a real loopback Noise stream, and a
whole node → hub run with a real `HubServer` + `HubClient` over loopback. Events
are `TextDelta` with 48-byte and `HUB_EVENT_TEXT_MAX_BYTES` text; each stage is
the median of five samples of 400 events and each loopback row the median of
three runs of 200 events.

Timed before the fix below:

| stage                                          | 48B   | 16KB  |
| ---------------------------------------------- | ----- | ----- |
| `bound_hub_event`                              | 0.021 | 0.103 |
| `validate_hub_event_upload`                    | 0.022 | 0.022 |
| counting `serde_json::to_vec` (enqueue)        | 0.126 | 3.186 |
| `enqueue_upload_event` whole (incl. the above) | 0.327 | 3.477 |
| `outbox_snapshot`, per 8-event batch           | 0.27  | 1.52  |
| `HubFrame::Event` serialization at flush       | 0.128 | 3.178 |
| `write_bytes` (206B / 16,542B frame)           | 1.92  | 12.76 |
| `read_hub_frame` (hub side, median)            | 2.18  | 13.43 |
| zeroed `vec![0u8; NOISE_MESSAGE_MAX_BYTES]`    | 0.283 | 0.278 |

All figures are µs per event. The rows above the last two were taken before the
fix below; `read_hub_frame` and the allocation are not changed by it.
`write_bytes` is encryption, the copies and the two socket writes of one frame,
so it scales with the payload; `read_hub_frame` is the hub's decrypt plus the
JSON parse, and it is the larger half. A whole node → hub loopback run of 200
events was 0.96ms (4.80µs an event, 0.37µs of it the enqueue) for 48B and 5.18ms
(25.91µs an event, 3.83µs the enqueue) for 16KB; 8 events took 71.0µs and
323.3µs, which puts the fixed cost of a session's first flush at about 34µs and
121µs once the per-event cost is taken out. The loopback wall is therefore the
Noise AEAD both ways plus the hub's parse or the socket writes, and the node's
own CPU is 2.41µs of the 4.80 for a small event and 19.6µs of the 25.9 for a
16KB one: `enqueue_upload_event`, the snapshot clone's share of a batch, the
flush's `HubFrame::Event` serialization and `write_bytes` — 0.327, 0.034, 0.128
and 1.92 at 48B, 3.477, 0.19, 3.178 and 12.76 at 16KB.

- **Fixed: each queued upload was serialized twice.** `enqueue_upload_event`
  encoded the whole upload to bytes only to count them for the outbox cap and
  threw the buffer away, and `flush_outbox` encoded the same upload again as its
  `HubFrame::Event`. `PendingHubEvent` now keeps the encoded frame bytes with
  the event's `seq` and `session_id`, so the enqueue encodes once, the outbox
  byte total counts the frame bytes it will send, and the flush writes them with
  `write_bytes` and encodes nothing. The flush's serialization
  (`HubFrame::Event` in the table) is gone, so the node's own CPU per event is
  2.31–2.33µs at 48B (enqueue plus `write_bytes`, the frame clone too small to
  separate) against 2.41µs, and 16.7–17.4µs at 16KB (those runs' enqueue,
  12.48–12.83µs `write_bytes`, and the snapshot and clone together, which the
  drain below gives at 0.26–0.37µs) against 19.6µs. The enqueue now owns the
  frame's serialization: 0.38µs (48B) and 3.91–4.30µs (16KB) in the two
  after-fix runs, against 0.327µs and 3.477µs before. Those after-fix runs are
  separate runs, not interleaved with the before one, and the frame is 15 bytes
  longer than the upload it replaced, so the 0.04–0.05µs and 0.43–0.82µs by
  which they read higher is not attributed to the change. Draining a retained
  backlog on the outbox side alone — the snapshot plus the encoding the flush
  used to do, with no `write_bytes` — is 0.26–0.37µs an event against
  3.60–3.93µs before; a real drain also writes each frame, 12.76µs of
  `write_bytes` for a 16KB one. The loopback wall did not move measurably (48B
  4.39 and 5.62µs an event in two runs, 16KB 24.51 and 28.84µs), because the
  AEAD dominates it and the run-to-run spread is larger than the saving. The red
  proof is `outbox_bytes_are_the_length_of_the_frame_that_is_sent`
  (`hub/client/tests/outbox.rs`): an upload of `"counted once"` counted 161B
  while its frame is 176B.
- **The outbox is flat in backlog, not quadratic.** `outbox_snapshot` is
  0.26–0.32µs (48B) and 1.43–1.67µs (16KB) per 8-event batch whether the outbox
  holds 8 or `HUB_REPLAY_CAPACITY` entries, and the same from the head or the
  tail of the queue, because it stops at the batch limit — no per-event cost
  grows with the backlog. Draining a whole backlog in batches of
  `HUB_CLIENT_FLUSH_BATCH_MAX_EVENTS` cost 4.01 / 3.93 / 3.60µs an event at 64 /
  128 / 256 retained 16KB events (before the fix) — flat, not growing with the
  backlog, and the batch's own serialization is that cost. The outbox caps the
  backlog anyway: `HUB_REPLAY_CAPACITY` entries, and with 16KB events
  `HUB_REPLAY_MAX_BYTES` bites first — 256 enqueued 16KB events left 253
  retained (seq 4..256) in 4,181,735 bytes, and at the table's 16,542B a 254th
  would need that much again, 4,198,277, over `HUB_REPLAY_MAX_BYTES`.
- **The clone of a pending upload is negligible.** 0.02µs (48B) and 0.07–0.11µs
  (16KB) per event, so nothing was changed for it.

`record_event` (Hub cost under load's 0.40–0.49µs an event) was not re-measured
here. One node on loopback is 4.80µs an event against Hub under several
sessions' 1.95–2.90µs: that row is the wall for ten nodes sending 200 events
each divided by all 2,000 events, so those nodes run in parallel and each still
pays about what one node pays. Hub cost under load's own 200-event row (2.21ms,
11.06µs an event for 64B events, 0 subscribers) does not reproduce: 0.96ms and
4.80µs here. A 20µs sleep in the probe's completion poll rounds up to tokio's
1ms timer tick, and this probe measured 9.78µs an event with such a poll against
4.80µs with a `yield_now` loop, which is where a ~1ms difference like that comes
from; the earlier probe was not re-run to confirm it.

**Verdict: no bottleneck, and the one waste the measurement named is fixed.** A
streaming session uploads tens of events a second, so 4.80µs an event for a
small one is 0.24ms a second at 50 a second, and the node's own CPU is half of
that. The worst per-event cost measured here is a 16KB text delta at 25.9µs,
12.8µs of it encrypting and 13.4µs decrypting at the hub. Not measured here: a
separate `hrdr hub` process (the loopback probe ran the server in-process), a
loaded machine, real network latency, child-session uploads, and a disconnected
node older than the outbox cap.

- **Fixed: a zeroed 64KiB buffer per frame.** One `NoiseBuffer` in
  `messaging/network/noise.rs` is now held for a stream's lifetime: each of
  `HubNoiseWriter`, `HubNoiseReader` and the peer `NoiseStream` owns one, so
  `write_bytes`, `read_bytes`, `write_frame` and `read_frame` encrypt and
  decrypt into a reused buffer instead of `vec![0u8; NOISE_MESSAGE_MAX_BYTES]`
  per frame. Every read slices the buffer to the length snow returned, so
  nothing is cleared between frames; the handshakes still allocate their one
  buffer per connection and `read_raw_frame_inner` still allocates a buffer per
  frame, sized to the encrypted message rather than the maximum. Measured the
  next day in `--release` on Linux x86_64 (32 cores, AMD Ryzen 9 9950X3D) with a
  throwaway `#[test]` under `gatr perf` (deleted), on a loopback hub Noise
  stream pair with `TCP_NODELAY` as production sets it: 400 frames per sample, 7
  interleaved samples of the new code and of copies of the old
  per-frame-allocating bodies, median, no JSON in the frame. At a 206B payload a
  round trip (`write_bytes` plus `read_bytes`) is 5.04–5.07µs new against
  5.65–5.67µs old, 0.60–0.61µs less; at 16,542B it is 23.3–23.6µs new against
  24.3–25.4µs old (1.0–1.8µs less, a wider spread on the ~24µs row). One zeroed
  `vec![0u8; NOISE_MESSAGE_MAX_BYTES]` measured 0.286–0.290µs in the same runs,
  against the 0.283µs recorded in the table above before the fix; the table's
  rows are from that separate run and were not interleaved with these. `gatr`
  drained the other jobs before each run, and its first A/B run warned that the
  working directory's disk was busy (250ms a request at the start) though the
  repeat did not (3.6ms). The red proof is
  `hub_frames_allocate_no_max_size_noise_buffer` and
  `peer_frames_allocate_no_max_size_noise_buffer`, which count allocations of at
  least `NOISE_MESSAGE_MAX_BYTES` on the test's thread: 128 across 64 warm
  frames before the fix, 0 after.
- **Declined: batching several events into one frame.** Unchanged from Hub cost
  under load and the hub sections: it rewrites the live stream's framing to save
  the per-frame fixed costs measured above.
- **Declined: a cheaper byte count than serializing at enqueue.** Estimating the
  JSON length would leave the outbox's byte cap counting an estimate rather than
  what is retained; with the fix nothing is serialized twice, so there is
  nothing left to avoid.

## Known per-frame costs

**Recorded items confirmed still present:** the per-frame full-transcript layout
walk (`ui/assembly.rs` `materialize_transcript` + `ui/mod.rs` `draw_chunks`'s
`cum` running total and tool hit map — O(entries) per frame, cached bodies
making per-entry work cheap), re-measured on 2027-01-02 with the numbers in
Frame layout walk above: 37ns a block against 78ns at 5000 entries, and 138.2µs
against 300.0µs for the walk itself, its per-frame wastes now cleared; and the
per-frame pane sync, which stays free — quantified under Frame cost under load —
with autosave turn-end, off-thread behind a coalescer.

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

- **Declined 2027-01-02 — moving the submit-time `@mention` expansion off the UI
  thread, or shaving the attach read's copies (measured).** The expansion is
  9µs–0.9ms for text, directory and `:command` submits; only a large media
  attachment reaches over 1ms (12.24ms for a 20 MB image, 16.76ms for a 20 MB
  pdf), and ~12ms of that is `Attachment::new`'s SHA-256 digest and pdf payload
  walk, which it computes eagerly at construction (`hrdr-llm/src/media.rs`)
  though the digest only names the session's blob and the cost is only read by
  `estimated_tokens`. A single reserved buffer (1.87ms against 457.68µs) and no
  `Vec`→`Arc` copy would each shave a millisecond or two of the 20 MB case,
  nothing observable at ordinary attachment sizes. Method and numbers: Attach
  reads on the UI thread above.

- **Declined 2027-01-02 — streaming the single-line grep walk over under-cap
  files (measured).** The backlog item `grep-reads-under-cap-files-whole` asked
  for a streaming walk if large-but-under-cap files matter. Measured in
  `--release` on Linux x86_64 with a throwaway example probe (deleted) calling
  `GrepTool` through `ToolContext` under the `gatr perf` lock on an idle disk,
  over 20 MB files of 80-byte lines, each row its own probe: `GrepTool` on one
  file with an absent pattern is 5.16–5.59ms and on three files 15.47ms; the
  regex per line 3.84ms and `lines().count()` 1.51ms over the same text (the two
  together fit the 5.16–5.59ms); `fs::read` 455.85µs; and
  `read + UTF-8 validate + lines().count()` 2.60ms, which overlaps that line
  scan and so puts what a streaming walk could drop — the whole-file buffer and
  the up-front validation pass — at no more than ~1.1ms (2.60 − 1.51). A
  streaming walk still reads every byte, still validates UTF-8 line by line and
  still regex-scans every line, so that ~1.1ms is its whole saving while adding
  an up-front binary check and a ring buffer for context windows. The walk
  already runs in `spawn_blocking` off the UI thread, on one file at a time,
  never above `MAX_READ_BYTES`. The backlog item can be closed.

- **Declined 2027-01-02 — changing the memory cache's mtime-only key to survive
  a coarse-mtime root (measured).** On the fine-mtime Linux host the cache saves
  0.27ms a turn's recall over 40 memory files (297.55µs cold against 30.32µs
  cached); the only key that survives a coarse clock is a content hash, which
  reads every file on every call, and a size-plus-mtime key would still miss the
  same-tick edit the guard exists for. Method and numbers: Memory cache on
  Windows above.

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
  path for that. Method and numbers: Hub cost under load above. Hub under
  several sessions above measures the same from the page side: twenty pages over
  ten sessions (two a session) add 0.36µs per event frame a page is sent by the
  medians, 0.29–0.48µs by the run range, with events at 2.81–2.90µs against
  1.95–2.24µs with no page.

- **Declined 2027-01-01 — a per-session lock for the hub's session map, or
  caching the PWA's `/api/sessions` poll (measured).** The one
  `Mutex<HashMap<String, HubSessionRecord>>` serializes every event and every
  poll: one thread moves 2.01M events/s, two or more settle at 1.3M events/s
  aggregate, and a poll is 3.42µs at ten sessions (45µs over HTTP) once every
  `POLL_MS` per page. Ten sessions streaming at 50 events a second is 500/s, of
  which the lock costs nothing measurable, so a finer lock or a cached list
  would trade locking and invalidation risk for a saving no load reaches;
  revisit if the hub carries hundreds of sustained events a second per session.
  Method and numbers: Hub under several sessions above.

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

**Measured 2027-01-02 and declined.** The `@mention` expansion runs
synchronously on the UI thread at submit (`prepare_main_steer` in
`hrdr-tui/src/app/send.rs` → `hrdr_app::prepare_outgoing_via` →
`prepare_outgoing_tracked` → `expand_mentions_tracked` in
`hrdr-app/src/util.rs`), and its reads are `read_attach_file`, `read_attach_dir`
and `read_attach_media` in `hrdr-tools/src/attach.rs`; a `:command` submit also
runs `discover_commands` (re-exported from `hrdr_agent` in
`hrdr-app/src/commands/prompt_commands.rs`), called from
`prepare_outgoing_tracked` (`hrdr-app/src/util.rs`). Measured in `--release` on
Linux x86_64 (32 cores, AMD Ryzen 9 9950X3D) with a throwaway example probe
(deleted) calling `prepare_outgoing_tracked` over a fixture tree under
`~/.cache`, under the `gatr perf` lock with the working directory's disk idle
(`gatr` reported no requests at the start and end of the run); each row is the
median of 20–2,000 iterations:

| submit input                                 | median   |
| -------------------------------------------- | -------- |
| bare input, no mentions                      | 0.09µs   |
| `@small.txt` (10 lines)                      | 9.58µs   |
| `@cap.txt` (100 KB, `MAX_ATTACH_BYTES`)      | 51.30µs  |
| `@big10.txt` (10 MB, cut at the 100 KB cap)  | 52.63µs  |
| `@dir5k/` (5,000 entries)                    | 879.37µs |
| `@shot.png` (1 MB image)                     | 430.69µs |
| `@huge.png` (20 MB image)                    | 12.24ms  |
| `@huge.pdf` (20 MB pdf)                      | 16.76ms  |
| `:build` (command discovery, project `Load`) | 782.18µs |

Text and directory attaches are imperceptible; a large media file is the only
stall a person could see, and the read is not where it goes. A second probe on
the 20 MB fixtures measured `fs::read` at 284.64µs; the current two-buffer read
(`tail` Vec then `extend_from_slice` in `read_attach_media`) at 1.87ms against
457.68µs for the same read into one reserved buffer; a `Vec` clone plus the
`Arc<[u8]>` conversion at 2.24ms together; `sha256_hex` over the payload at
7.56ms; and `Attachment::new` at 12.05ms for the pdf and 7.55ms for the png —
the pdf's extra ~4.5ms is its payload walk for the token estimate.

- **Declined: moving the expansion off the UI thread.** At ordinary sizes the
  stall is sub-millisecond (`MAX_ATTACH_BYTES` caps a text attach at 51.30µs; a
  1 MB image is 430.69µs; a 5,000-entry directory is 879.37µs; a `:command`'s
  discovery is 782.18µs), and the 12–17ms of a 20 MB image or pdf is
  `Attachment::new`'s SHA-256 digest and payload walk, which it computes eagerly
  at construction though the digest only names the session's blob and the cost
  is only read by `estimated_tokens`. Converting `on_key` → `submit_input` →
  `send_main`/`send_to_subagent` to async would move at most the measured read
  (284.64µs `fs::read`, 1.87ms through the current two-buffer read) and turn a
  rare one-frame hitch into a reply that takes seconds to arrive.
- **Declined: the read-path copies.** A single reserved buffer (1.87ms against
  457.68µs on 20 MB) and no `Vec`→`Arc` copy (2.24ms together with the clone)
  would each shave a millisecond or two of that 16.8ms, with a fraction of it at
  a few megabytes and nothing observable outside a benchmark to test it by.
- **Revisit if** a felt-lag report names attaching a large pdf. Then the digest
  could be deferred to `attachment_store::attachment_refs` at the session's
  off-thread autosave, and the pdf payload walk would have to be memoized per
  attachment on its first `estimated_tokens` call rather than moved there as-is:
  `estimate_tokens_in_messages` walks the whole history in many places per turn
  (`budget.rs`, `agent_impl/model.rs`, `compaction.rs`, `compaction/cut.rs`,
  `compaction/continuation.rs`), which is why `media.rs` settles `Cost` at
  construction.

## Memory cache on Windows

- **The memory cache can be off entirely on a Windows dev box.**
  `mtime_granularity_is_fine` (`hrdr-tools/src/memory.rs`) probes three rapid
  writes, and a root whose mtimes do not separate them is never cached, so
  `load_memories` re-reads every file on each call. Observed 2026-10-16: in a
  `tempfile` directory on this Windows 11 machine, two loads did not share the
  cached memory until the test forced the verdict
  (`a_cache_hit_shares_the_cached_memory`). Correct by design (a stale hit is
  worse than a re-read); it only means the cache's win is platform-dependent.
- **Measured 2027-01-02 on the fine-mtime Linux host and declined to change the
  key.** A throwaway example probe (deleted) called `hrdr_tools::memory::recall`
  under the `gatr perf` lock over eight roots of 40 memory files each: the
  first, cold load of a root — what a root whose probe declines the cache pays
  on every call, plus the once-per-process probe on that root — measured
  297.55µs (median of 8), and the cached reloads 30.32µs (median of 160, mtime
  hits). The cache-off state therefore costs 0.27ms a turn's recall; the only
  key that survives a coarse clock is a content hash, which reads every file on
  every call, so the cheap stat stays and a coarse-mtime root reloads.

## Pane transcript memory

The performance slot's eighth candidate: the long-running session memory growth
item (`docs/backlog/session-memory-growth.md`). Measured on 2027-01-02 in
`--release` on Linux x86_64 (32 cores, AMD Ryzen 9 9950X3D) with throwaway
probes (deleted), each probe run three times under the `gatr perf` lock: the
before run waited for other sessions' jobs to drain and reported the working
directory's disk busy at the start; the after runs reported no disk requests. An
`hrdr-agent` example probe drove the real `PaneSet::sync` and `Pane` API —
100,000 `Steered` events recorded on a live sub-agent entry and synced into its
pane, a restored run registered with 50,000 entries and synced, and 50,000 older
entries prepended into a sub-agent pane; a `hrdr-tui` probe delivered
`TurnMsg::TranscriptBackfill` with the same 50,000 older entries to the real
`App` holding the same 16-entry tail, with the default 500-entry cap
(`spawn_transcript_backfill`'s path exactly). The synthetic entries are
identical in both prepend probes: each older entry is `"older {i:06} "` (13
bytes) plus 80 `"z"` bytes, 93 content bytes each, and each tail entry is
`"tail {i:06}"`, 11 bytes. The replay entries are 93 bytes and the restored
entries 96 bytes. Each row reports the transcript's entries, the sum of its
entry content bytes, the `/proc/self/status` VmRSS delta around the call, and
the call's time; rows are the three-run range.

Before:

| operation                                    | entries | content bytes | RSS delta       | time          |
| -------------------------------------------- | ------- | ------------- | --------------- | ------------- |
| sub-agent replay, 100,000 events             | 100,000 | 9,300,000     | 49,960–50,004kB | 15.21–15.99ms |
| restored run, 50,000 entries (pane copy)     | 50,000  | 4,800,000     | 2,340–2,344kB   | 1.27–2.34ms   |
| backfill prepend, 50,000 older (TUI handler) | 50,016  | 4,650,176     | +8kB            | not timed     |

After:

| operation                                    | entries | content bytes | RSS delta         | time          |
| -------------------------------------------- | ------- | ------------- | ----------------- | ------------- |
| sub-agent replay, 100,000 events             | 500     | 46,500        | 11,320–11,328kB   | 13.50–13.69ms |
| restored run, 50,000 entries (pane copy)     | 500     | 48,000        | 0kB               | 0.017–0.020ms |
| backfill prepend, 50,000 older (TUI handler) | 500     | 45,188        | −12,568–−12,616kB | not timed     |

- **Fixed: sub-agent pane transcripts grew without a cap.**
  `Pane::append_transcript`, `apply`, `replace_transcript`, `prepend_transcript`
  and `PaneSet::sync`'s replay now evict through
  `hrdr_agent::scrollback_eviction` — the same window rule
  `App::prune_scrollback` uses (keep the leading `Header`/`Notice` intro and the
  newest non-intro entries after it, so at most `scrollback` entries remain; an
  intro longer than the cap is kept whole and every non-intro entry is evicted)
  — so the cap is the existing UI `scrollback` setting, defaulting to
  `hrdr_agent::DEFAULT_SCROLLBACK` (500) and handed to
  `PaneSet::set_scrollback`. `App::scrollback` delegates to the pane set, so
  there is one knob. The main pane still caps itself in `App::prune_scrollback`
  because the frontend owns its intro block, the expansion state keyed to the
  evicted entries and the render cache; a sub-agent pane has no intro, so `Pane`
  enforces its own cap and reports a sub-agent pane's eviction to the frontend
  (`PaneSet::take_transcript_evictions`), which clears the active pane's
  index-keyed view state (the pending click-scroll pin, hit targets, the
  activity cursor) because those indices shift; the main pane's prune clears
  that state itself in the same step and leaves no deferred report.
  `open_entries`/`tool_groups` are `EntryId`-keyed and need no re-anchoring.
  During a long replay the pane trims once it is past twice the cap, so it never
  holds the whole backlog, and a drained transcript releases its storage when
  its capacity is well past the entries it keeps: the TUI backfill row above
  went from +8kB RSS to −12,568–−12,616kB (its drained storage released), and
  the isolated sub-agent prepend probe below measured VmRSS 13,144–13,148kB
  lower. The restored row's probe registered its history directly, so its
  registry copy stayed 50,000 there; the TUI caps the saved transcript before
  registering it (red proof below) and its own backfill probe shows the storage
  released.
- **Fixed: backfill prepended without re-applying the cap.**
  `TurnMsg::TranscriptBackfill` now calls `App::prune_scrollback()` after
  `prepend_transcript`, and shifts `pending_scroll_entry` by the prepended
  entries that survived the cap. The e2e test that backfills twelve turns into a
  default 500-entry session still keeps every turn, and the TUI probe's
  50,000-entry backfill now keeps the newest 500 and releases the rest.
- **Fixed: a restored run's saved history was installed whole.** `PaneSet::sync`
  clones only the kept window out of `RestoredRun::history`, and the TUI caps
  the saved transcript before registering it (`restore_subagent_rows`, and the
  released-pane fallback in `sync_panes`), so the registry's restored copy is
  bounded as well as the pane.
- **A sub-agent pane's own prepend is capped too.** Probed in isolation after
  the fix: 50,000 older entries into a sub-agent pane left 500 entries / 45,188
  bytes — the 16-entry tail (176 bytes) plus the 484 newest older entries (484 ×
  93 = 45,012 bytes), the same synthetic entries and cap as the TUI backfill row
  — with VmRSS 13,144–13,148kB lower, in 0.464–0.506ms against 0.484–0.524ms
  before.
- **The replay's residual RSS is allocator retention, not live entries.** The
  live transcript is 500 entries after the replay, but a single-batch replay of
  100,000 recorded events still touches the allocator for every entry it folds
  and drops (11.3MB resident after, against 50.0MB when the whole transcript was
  kept). A pane synced as the events arrive never builds that backlog.

Red proofs (each seen failing with the cap temporarily disabled, then green):
`a_sub_agent_pane_transcript_stays_bounded_through_sync_replay` read 200 entries
against 50; `a_sub_agent_pane_caps_many_appends_and_a_lowered_cap` read 100
against 10; `a_restored_rows_history_is_capped_to_the_newest_entries` read 120
against 20;
`prepending_older_history_to_a_sub_agent_pane_keeps_the_newest_entries` kept all
34 entries; `backfilling_older_history_keeps_the_transcript_bounded_and_newest`
kept the whole backfill instead of the newest 10; and
`restored_sub_agent_history_is_capped_at_the_scrollback_setting` read registry
history `Some(60)` against `Some(10)`. Separately, with the storage release
disabled both capacity checks fail (`backfilling_older_history_...` read
capacity 104 against the 64 bound), and with the eviction report disabled
`a_pane_reports_its_transcript_eviction_once` and
`sub_agent_pane_eviction_clears_index_keyed_pins` fail.

**Verdict: the two unbounded transcript surfaces the item named are capped by
the existing `scrollback` setting, and the measurement was the growth itself
(50,000–100,000 entries held in memory). Not measured here: a real long-running
session's RSS over time, any profiler, the hub/PWA (their replay ring is bounded
separately, Hub cost under load above), and a resumed main pane's own
`replace_transcript`, which still keeps the resumed transcript until its next
push (the accepted behaviour recorded in Frame cost under load above).** Still
open from the item, and untouched here: model/session messages
(`Agent.messages`, `SessionState.messages`), the process-global
`created_cache`/`meta_cache` maps, and per-pane state duplication — see
`docs/backlog/session-memory-growth.md`.

## Sub-agent memory

An interactive session with 262 sub-agent runs reached about 7.7GB, resident
plus swap.

**Method.** A synthetic load, not a real session: a throwaway test (never on
`main`) built in `--release` on a GitHub `ubuntu-latest` runner (glibc), one
process per variant. A mock model drives 200 delegated runs one after another,
each 35 tool rounds alternating `read` and `shell`, about 0.7MB of history per
run, then a 4KB report. `VmRSS` is read from `/proc/self/status` and the bytes
in use from `mallinfo2`, with all 200 finished runs still held.

Before the fixes, in MiB:

| variant             | what it adds                         | RSS  | in use |
| ------------------- | ------------------------------------ | ---- | ------ |
| `clients`           | one LLM client per agent, no run     | 29   | 16     |
| `guardrails`        | the built-in rules per agent, no run | 130  | 116    |
| `guardrails-used`   | the same, each rule set used once    | 216  | 203    |
| `agents`            | whole agents, no run                 | 191  | 168    |
| `empty`             | 200 runs of no tool round            | 205  | 178    |
| `history-compacted` | 35 rounds, entry logs drained        | 421  | 373    |
| `history-panes`     | 35 rounds, drained by TUI panes      | 572  | 520    |
| `history-sandboxed` | the same under the write sandbox     | 644  | 598    |
| `history-kept`      | 35 rounds, entry logs never drained  | 4210 | 4183   |
| `history-tapped`    | drained by panes, host's log kept    | 4415 | 4448   |

- **A log that keeps `History` events is the cost in size.** Each one held the
  history of its round, and the next round copied the history to extend it:
  20.9MiB per run in `history-kept`.
- **A session host's event log kept them all**, which is the TUI's shape
  (`history-tapped`): 708,600 events, 7,000 of them `History` holding 3,125MB.
  After releasing every run, 3934MiB stayed in use, and 5.3MiB once the host's
  log was dropped.
- **`MALLOC_ARENA_MAX=2` changes nothing.**
- **Freed memory is not returned to the system.** After releasing every run, RSS
  stayed at 4207, 417 and 566MiB for `history-kept`, `history-compacted` and
  `history-panes`, all of it free and kept by the allocator; `malloc_trim(0)`
  brought those to 59, 54 and 57MiB.
- **The built-in guardrails cost about 0.58MiB per agent, 1MiB once used.**

**Fixed: `History` carried the history.** The event now carries only the message
count, a delegated agent sends none, and a frontend that saves mid-turn takes
the history from a one-place slot
([sessions.md](sessions.md#what-a-session-persists)).

**Fixed: a session host's event log grew without a bound.** It kept every event
of every agent for the life of the session. It now keeps the newest
([mcp-server.md](mcp-server.md#limits)).

**Fixed: the agents' own event logs grew without a bound outside the TUI.** Only
a pane replaying them compacted them, so `hrdr run`, `hrdr mcp` and ACP kept
every delta. A host without panes now keeps none.

**After those fixes**, with messages also shrunk as they enter the history
(`ChatMessage::shrink_to_fit`), measured the same way, in MiB:

| variant             | RSS before | RSS after | in use before | in use after |
| ------------------- | ---------- | --------- | ------------- | ------------ |
| `empty`             | 205        | 205       | 178           | 178          |
| `history-compacted` | 421        | 436       | 373           | 383          |
| `history-panes`     | 572        | 587       | 520           | 530          |
| `history-tapped`    | 4415       | 615       | 4448          | 549          |

- The host's log stayed at 30,126 events with no `History` from the 25th run on.
  After releasing every run, `history-tapped` had 24.4MiB in use (3934 before).
- `MALLOC_ARENA_MAX=2` again changed nothing that matters.
- **Not copying a history means giving back its spare capacity ourselves.**
  Without the shrink the two variants without the host's log got 0.75MiB per run
  worse: a tool result's footer doubles a string just large enough, and the
  per-round copy that `History` forced had been undoing that.

**What was left.** Each finished run still held cost about 1.8MiB more than a
run of no tool round (`history-panes`, 530MiB in use against 178). Finished
agents are now unloaded ([agents.md](agents.md#unloading-a-finished-run)); what
that saves is not measured yet. Freed memory goes back to the system only on
`malloc_trim`: with every run released, RSS stayed at 628MiB until the trim and
was 124MiB after it. hrdr now trims, off the UI's thread, after agents are
dropped.
