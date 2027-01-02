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
- A large case was seen on 2027-01-02, not explained: an interactive TUI session
  (Linux, `--yolo`), open for over a day, held 6.9 GB in swap and, within hours,
  7.2 GB plus 0.5 GB resident. Its virtual size grew from 9.0 to 9.6 GiB between
  07:50 and 12:01 on three minutes of CPU time, so memory is kept while the
  process is mostly idle. Its version is unknown. Two `hrdr mcp` processes of
  0.41.0 held about 102 MB after 28 minutes and 79 MB after 82 minutes.
- That session's files: 22 MB for the main transcript (55,877 lines), and 262
  saved sub-agent runs with 203 MB of state and 238 MB of transcripts. A
  finished sub-agent keeps its live state until `agent_release`
  ([agents.md](../agents.md)), so **finished sub-agents held in memory are the
  first thing to check**. That is a lead and not a finding: the memory was never
  attributed, and it is several times what the files hold.
- If a large one appears again, save these before it ends:
  `/proc/<pid>/cmdline`, `status` and `smaps_rollup`, and
  `ps -o etime= -p <pid>`. No core dump: memory can hold secrets.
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
