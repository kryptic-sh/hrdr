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
  saved sub-agent runs with 203 MB of state (median 0.7 MB) and 238 MB of
  transcripts.
- **Confirmed by reading:** `AgentRegistry::prune` keeps a finished, delivered
  sub-agent with its whole `Agent` (messages, tools, client) for
  `DEFAULT_RETENTION_SUBAGENT_PURGE_AFTER`, 7 days, unless `agent_release` drops
  it. So none of that session's sub-agents could age out within its one day.
- **Not explained yet:** 7.7 GB over 262 runs is about 29 MB each, far more than
  0.7 MB of saved state. Candidates to measure: what an idle `Agent` holds
  besides its messages, copies made by snapshots and saves, and memory that the
  allocator keeps (the binary uses the system allocator and never trims it). The
  event logs are not one in the TUI, where `PaneSet::sync` compacts them.
- A quick reproduction to try: resume a copy of a session with many unreleased
  runs under a private data directory and compare memory before and after
  releasing them. It needs no model call.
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
