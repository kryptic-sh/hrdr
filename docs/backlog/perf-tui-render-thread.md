# Perf: consider running the TUI/render off the main thread from the transcript core

2027-01-01

Owner idea (2027-01-01) for the dedicated performance slot: "the TUI being run
on a different thread from the main transcript core would help" — keeping hrdr
snappy under heavy load (several parallel worktree builds/tests, big
transcripts, hub load).

Where the cost is today (`docs/performance.md`): an unchanged frame still walks
the whole transcript for layout (`transcript_chunks` + `draw_chunks`'s `cum`
running total and tool hit map — O(entries) per frame), plus the per-frame
cache/save pipeline; the render/input loop and the transcript state live in the
same app object (`crates/hrdr-tui/src/app.rs`, `ui/mod.rs`). The core
(`hrdr-transcript`) already separates folding from drawing, so the split exists
in the model but not in the thread.

## Variant: one worker per transcript (owner, 2027-01-01)

"Maybe we run 1 thread handling each transcript?" — each pane already owns its
own transcript state and revision (`Pane` in `crates/hrdr-agent/src/pane.rs`,
`PaneSet::sync`), and the core's fold is pure CPU, so every transcript (main +
each sub-agent) could be an actor on its own thread/task: it folds its own
events and computes its layout snapshot, and the UI loop only draws the active
pane's latest snapshot and routes input/hit tests. That keeps a slow or busy
transcript (a 10k-entry main session, a streaming sub-agent) from stalling the
frame for the others.

Questions the measurement must answer before building it: how much of a frame
under load is per-pane fold/sync/layout rather than the active pane's draw
(`PaneSet::sync` + `transcript_chunks`), and whether the cost is one hot pane (a
render thread is enough) or many panes updating at once (per-transcript workers
pay off). Design notes if it is built: threads park on a channel (cheap when
idle), the UI keeps the last-good snapshot per pane and checks
`transcript_revision` before swapping one in, hit-test rects come from the same
snapshot that was drawn, and no per-frame clone of a transcript crosses a thread
boundary.

## What it would take

- **Measure first, as the perf slot requires** how a frame's time is spent under
  load (release build, a large real session, parallel builds running): time in
  `draw` (assembly, layout walk, terminal write) vs the event loop vs the fold,
  with numbers from a command recorded here. Decide from the numbers whether a
  separate render/transcript thread is the fix or whether caching the
  materialised layout (the declined item above) or chunked layout is enough.
- If the numbers say a thread: decide the split — the UI/input loop on its own
  thread handing frames/snapshots to a renderer, or the transcript core
  fold/layout on a worker thread with the UI reading snapshots — and the
  channel/state-sharing design (no blocking lock across await, no per-frame deep
  clone of the transcript).
- Keep hit-testing (`tool_hits`, `HitRect`) and scroll anchoring exact against
  the rendered frame; PTY e2e tests and the frame-cost measurements above guard
  the result.
- Record the outcome (fixed at N ms, or declined with the measured cost) in
  `docs/performance.md`.
