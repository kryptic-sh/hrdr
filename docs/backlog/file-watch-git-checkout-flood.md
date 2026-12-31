# File-watcher notices flood on git checkout and bulk working-dir changes

_2026-12-31_

While a turn is active the TUI watches the workspace for changes and emits a
transcript notice (and, within the per-turn diff budget, a unified diff) per
changed path. A `git checkout`, branch switch, rebase, or similar operation can
rewrite hundreds of tracked files at once, producing a huge wall of per-file
notices/diffs in the transcript. The recursive watcher also descends into
`.worktrees/` and nested worktree/repository directories, reporting changes from
worktrees that belong to other agents/sessions.

## What is open

- Exclude worktree and nested-repository trees from the watcher: skip
  `.worktrees/` (and nested working trees, e.g. a child directory with a `.git`
  entry) so parallel-agent worktrees never flood the main session's pane.
- Decide the changed-file presentation model: bulk operations should collapse
  into one summary rather than one entry per path; ordinary small edits should
  keep the existing per-file notice/diff behavior.
- Options:
  - **Burst/summary threshold:** coalesce a debounce flush or a single tool
    call; when a tool call changes more than a small number of paths (or a large
    diff) emit one summary notice naming the source and file count and omit or
    collapse per-file diffs; keep per-file detail for ordinary edits. Consider
    waiting for tool end to know the full change set, and/or a config setting
    (`file_watch = off|summary|detailed`).
  - **Git-aware suppression:** detect `.git` index/HEAD operations or bulk `git`
    commands and suppress/downgrade their path notifications. More brittle than
    a count-based summary for arbitrary formatters/scripts.
  - **Interest-scoped watching:** only watch files the agent read/edited or the
    user configured; loses visibility of external edits unless asked for.
- Add tests for a bulk change (summary only, bounded transcript) and ordinary
  small edits (existing notice/diff behavior), plus config/docs if a mode is
  added.

## Evidence

`crates/hrdr-app/src/file_watch.rs` (`FileWatchTracker`, `WATCH_DIFF_*` budgets,
`notice`/diff construction); `crates/hrdr-tui/src/app/file_watch.rs`
(`emit_watched_file_changes` pushes one `Entry::system` + optional `Entry::diff`
per change); `crates/hrdr-tui/src/app/turn_events.rs` (`record_paths`).
