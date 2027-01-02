# hrdr's memory use: land the leak fix and unload finished sub-agents

2027-01-02

Owner request: investigate how much memory hrdr uses, find what actually
dominates, and optimize it. High priority for the next batch; may tie into the
refactors and reworks already queued (see below), so look for the shared cause
before slicing a fix.

## What is open

- **The leak is found and fixed in #74**, reviewed clean: the session host's log
  kept a copy of a sub-agent's history for every tool round. 200 finished runs
  of 35 rounds took 4415 MiB before and 615 MiB after; the numbers and method
  are in `docs/performance.md` on that branch. CI run 53287165969 (`9535c16`):
  Linux passed, Windows and macOS are owed. The owner's yes to merge it once
  green is given.
- **Finished sub-agents leave memory at once** (owner, 2027-01-02: load them
  from disk when needed; the 7-day rule is for disk only). #75 `agent-unload`
  saves and reloads a run exactly and is reviewed clean, without a CI verdict.
  #77 `agent-unload-now` unloads; its 5 blockers, 8 nits and one compile error
  are in a comment there. `agent-unload-parked` holds an unfinished start on
  them. Both wait for the owner's yes to merge.
- After those: what panes and registry entries still hold for each finished run
  (event log, pane transcript, an open transcript file, a config clone), gaps in
  the disk sweep, and compiling the built-in guardrails once.
- To measure, put the code under test below the probe on `hrdr-memory-use`, a
  temporary branch whose workflow runs on each push. It never lands; delete it
  when this item closes.
- Other shapes are not measured: the hub with many sessions and its replay
  rings, `hrdr mcp` (two processes of 0.41.0 held about 102 MB and 79 MB),
  several open sessions.
- If a large one appears again, save these before it ends:
  `/proc/<pid>/cmdline`, `status` and `smaps_rollup`, and
  `ps -o etime= -p <pid>`. No core dump: memory can hold secrets.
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
