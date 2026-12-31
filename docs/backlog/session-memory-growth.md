# Long-running session memory growth

_2026-12-31_

Owner report: hrdr uses a lot of memory during long-running sessions. This item
records the first pass over in-memory structures and the candidates for reducing
it.

## Already bounded

- The main TUI display transcript is capped by `scrollback` (default 500
  entries): `App::prune_scrollback` evicts oldest non-intro entries on
  `push_entry`/send, drops their `open_entries`/tool-group state (main pane) and
  clears the transcript render cache (`crates/hrdr-tui/src/app/transcript.rs`,
  `crates/hrdr-app/src/config.rs`).
- The agent's `EventLog` compacts consumed events once readers have seen them
  (`Events::compact`), and in-flight tool output tails are capped
  (`OPEN_TOOL_OUTPUT_TAIL_MAX_BYTES`).
- Finished background tasks and retained sub-agents have retention windows and
  registry pruning; render caches are slot caches keyed by transcript index and
  cleared on prune.

## Not bounded / candidates

- **Sub-agent pane transcripts:** `Pane.state.transcript` is appended/replayed
  without a scrollback cap (`crates/hrdr-agent/src/pane.rs`); `prune_scrollback`
  only touches the main pane. Retained sub-agent panes (and restored history via
  `replace_transcript(restored.history)`) can grow unbounded.
- **Transcript backfill:** resuming far enough to backfill older `.jsonl`
  history calls `prepend_transcript` without re-applying the scrollback cap, so
  a full-history scroll can hold the entire durable transcript in memory.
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
- Add/apply a scrollback cap to sub-agent panes and after backfill; prune model
  message history safely (tool-result trimming / size-based retention) without
  breaking context/caching; bound or clear process-global caches on session
  close.
- Add regression tests for bounded transcript/state sizes and document the
  limits and any accepted tradeoffs.
