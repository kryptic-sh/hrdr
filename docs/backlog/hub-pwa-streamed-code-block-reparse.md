# A streamed reply with a large code block reparses and re-highlights in full every 60ms

2027-01-01

## What is open

A streaming assistant entry reparses its whole markdown on the
`STREAM_MARKDOWN_INTERVAL_MS` timer (`MarkdownText.svelte`,
`src/lib/markdown.js`), which is right for prose but pins the page when the
reply carries a large fenced code block: each parse runs `marked`, then
DOMPurify over the highlighter's spans, and `highlight_code` — the wasm export —
builds a fresh `HighlightCache` per call, so the block is highlighted from its
first line again every time (`src/lib/highlight.js`;
[transcript-core](../transcript-core.md) records that the export is stateless
and no stateful handle exists).

Numbers and method: [performance.md](../performance.md) ("Hub PWA transcript
cost"): a 200-line fenced `rust` block costs 71.63ms to reparse in jsdom and
148ms from delta to painted in Chromium, 16.16ms of the parse being the
highlighter; streamed in 16-character chunks it paid 119 reparses at a median of
36.97ms, busy for most of every 60ms tick, the slowest (73.18ms) overrunning it.
The transcript path around it is not the cost (same section).

## What it would take

Each of these changes the streaming parse, not the transcript core:

1. **Back off the reparse interval with the parse's own cost.** Keep
   `STREAM_MARKDOWN_INTERVAL_MS` as the floor and schedule the next parse no
   sooner than some multiple of the last one's duration; local to
   `MarkdownText.svelte`, and a large streaming block repaints less often.
2. **Stop highlighting an unfinished block**, until its closing fence arrives,
   rendering it escaped-plain while it streams. Cuts the highlighter's share
   only; colour lands at close instead of mid-stream.
3. **A stateful highlighter handle across wasm calls**, highlighting a streaming
   block incrementally the way the TUI's `HighlightCache` does. The largest of
   the three and a new bridge export, and it leaves marked + DOMPurify, the
   larger part at every size.

## Waits on

The owner's decision on which to take (or none): option 1 changes when a
streaming reply repaints, option 2 what a streaming block looks like, and option
3 grows the bridge's API. The evidence points at option 1 as the cheapest bound
on the pinned main thread.
