# hudr status row: compatibility shapes, a row that grows, and a panicking runner

Raised 2026-12-12.

**Open:** three hudr status-line leftovers:

- The status-line payload carries hudr's compatibility shapes (`cost`, `vim`,
  `subagents`, `quota`) alongside the canonical flat `cost_usd` / `vim_mode` /
  `subagents_*` / `cache_*`, and hrdr can drop the nested compatibility shapes
  once hudr reads the flat keys. Blocked on hudr (separate project): 0.8.0 still
  reads only the nested shapes from JSON. The embedded bar takes typed input
  (`hudr_status::input`) built from the payload's flat fields and its `quota`,
  so only a custom command reads the JSON, and `quota` stays until the bar has
  another source. What it takes: hudr reads flat keys first; then remove the
  nested shapes in `crates/hrdr-app/src/statusline.rs` and update
  `docs/tui.md#status-line-payload`.
- One row stays one row: hudr's renderer can lay the bar out over several lines
  (`mode = "wrap"`, `preset = "two-line"`, `[[layout.lines]]`), and
  `crates/hrdr-tui/src/hudr_status.rs` draws only the first line `render_lines`
  returns — the rest is dropped, and the docs tell the user to leave
  `layout.mode` at `truncate`. A row that grows to hudr's line count is the next
  step: size the row from the render the way the native wrap mode does, and move
  the `statusbar` mode decision behind the renderer.
- A panicking status-line runner does not mark the terminal lost: the `caught()`
  guard turns a panic into an error, but the process-global panic hook has
  already left the alt screen and dropped raw mode; unlike a panicking turn
  nothing sets `terminal_lost`, so the TUI would keep drawing. Nothing in `run`
  can panic today, so this is a completeness note rather than a live bug. What
  it takes: set `terminal_lost` in `caught` like a panicking turn does.

**Evidence:** `crates/hrdr-app/src/statusline.rs`,
`crates/hrdr-tui/src/hudr_status.rs`, `docs/tui.md#status-line-payload`.
