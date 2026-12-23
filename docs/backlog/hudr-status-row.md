# hudr status row: compatibility shapes, wrap layout, config refresh, and a panicking runner

Raised 2026-12-12.

**Open:** four hudr status-line leftovers:

- The status-line payload carries hudr's compatibility shapes (`cost`, `vim`,
  `subagents`, `quota`) alongside the canonical flat `cost_usd` / `vim_mode` /
  `subagents_*` / `cache_*`, and hrdr can drop the nested compatibility shapes
  once hudr reads the flat keys. Blocked on hudr (separate project). What it
  takes: hudr reads flat keys first; then remove the nested shapes in
  `crates/hrdr-app/src/statusline.rs` and update
  `docs/tui.md#status-line-payload`.
- A hudr `wrap` layout is not used by hrdr yet: the status row is one line, so
  only the first line of a wrapped hudr render is painted; the docs tell the
  user to leave `layout.mode` at `truncate`. Supporting wrap means sizing the
  row from hudr's render the way the native wrap mode does, and moving the
  `statusbar` mode decision behind the renderer; row sizing plus docs/tests.
- Editing hudr's own config file does not refresh the row on its own: the render
  cache is keyed by the payload, the width and hrdr's `[hudr]` table, and reset
  on hrdr's config reload; a change to `~/.config/hudr/config.toml` alone shows
  up only when the payload moves or `/reload` runs. Fix: watch hudr's file mtime
  alongside hrdr's, or include it in the cache key (`HudrKey`); test.
- A panicking status-line runner does not mark the terminal lost: the `caught()`
  guard turns a panic into an error, but the process-global panic hook has
  already left the alt screen and dropped raw mode; unlike a panicking turn
  nothing sets `terminal_lost`, so the TUI would keep drawing. Nothing in `run`
  can panic today, so this is a completeness note rather than a live bug. What
  it takes: set `terminal_lost` in `caught` like a panicking turn does.

**Evidence:** `crates/hrdr-app/src/statusline.rs`,
`crates/hrdr-tui/src/hudr_status.rs`, `docs/tui.md#status-line-payload`.
