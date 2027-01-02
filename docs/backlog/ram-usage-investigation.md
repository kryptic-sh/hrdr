# Investigate hrdr's RAM usage and optimize what dominates

2027-01-02

Owner request: investigate how much memory hrdr uses, find what actually
dominates, and optimize it. High priority for the next batch; may tie into the
refactors and reworks already queued (see below), so look for the shared cause
before slicing a fix.

## What is open

- There is one datapoint — RSS 56MB for the TUI with the real 4800-entry session
  loaded and rendered ([performance.md](../performance.md), Frame cost) — and
  nothing for the other shapes: several open sessions, a long-running session
  with big tool results, the hub server with many connected sessions and replay
  rings, `hrdr run`, `hrdr mcp`, `hrdr acp`, and sub-agent panes.
- No attribution: which allocator users (messages, transcript, pane state,
  render caches, caches keyed by path, replay rings, PWA) hold the RSS and
  whether it grows with time, session count or compaction.
- Two narrower items already name pieces: `session-memory-growth.md` (model
  messages, process-global `created_cache`/`meta_cache`, duplicated per-pane
  state; the transcript caps landed) and `hub-replay-memory-ceiling.md` (the
  replay rings have no aggregate budget).

## What it would take

- Measure first, under the shapes above: sample RSS (and a heap profiler where
  it runs here) on a release binary against a real big session, several
  sessions, and the hub under load; record the baseline and the method in
  `docs/performance.md` as the performance slot does.
- Attribute the top consumers, then optimize them — a shared cause (unbounded
  history kept in more than one place, per-pane copies, caches never cleared)
  likely fixes several of the pieces above at once.
- Re-measure and record the numbers; add bounded-size regression tests where the
  fix is a cap.
- Check the refactors and reworks on the plans and backlog (shared transcript
  core, hub on `SessionStore`, session stats, prompt on demand) for anything
  that changes what is kept in memory, so the fix does not fight them.
