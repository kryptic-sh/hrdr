# Long-running session memory growth

_2026-12-31_

Owner report: hrdr uses a lot of memory during long-running sessions. The
transcript growth this item first named — sub-agent pane transcripts, restored
sub-agent history and backfilled history — is now capped at the UI `scrollback`
setting; the measurement and numbers are in
[performance.md](../performance.md#pane-transcript-memory). What remains of the
item:

## Open candidates

- **Model/session messages:** `Agent.messages` and `SessionState.messages` hold
  the full `ChatMessage` history (including tool results and outputs) in memory;
  compaction targets the model context window, not heap size, and a long session
  between compactions or with large tool results can dominate RSS. Check how
  snapshots copy/duplicate message vectors and whether old tool results can be
  trimmed or shared without breaking model history/cache.
- **Process-global caches:** `created_cache`/`meta_cache` in `session/mod.rs`
  are unbounded path-keyed HashMaps (small per entry, but grow with session
  count).
- **Per-pane state:** every `Pane` carries a `SessionState` with messages and
  transcript; verify what is duplicated between `Agent`, `Pane`, `SessionState`
  snapshots and persisted state.

## What it would take

- Measure actual memory (RSS/heap sampling or profiler) over a long session and
  attribute it before changing caps; record the baseline and re-measure.
- Prune model message history safely (tool-result trimming / size-based
  retention) without breaking context/caching; bound or clear process-global
  caches on session close; check what is duplicated between the agent, pane,
  snapshot and persisted forms of the session state.
- Add regression tests for bounded transcript/state sizes and document the
  limits and any accepted tradeoffs.
