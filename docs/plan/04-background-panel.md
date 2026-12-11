# 04 — Background shell panel

Status: **slice 1 shipped** (2026-12-11); slice 2 planned. Running commands show
a status count and a live panel, with a click or `/background` opening a
snapshot of the command's output. Finished-command retention is slice 2.

## Goal

The model can spawn background shell commands (`shell` with `background: true`,
`type: normal|watch|verify`), but the TUI shows no way to see them. Add a status
count of the running ones and a panel that lists them, with a command's output
available on demand.

## What exists today (verified 2026-12-11)

- **The registry.** `BackgroundTask` (`crates/hrdr-tools/src/lib.rs`) has
  `id, kind, command_type, tool_id, label, log, done, result, delivered, cancelled, cancel_notify`
  — no timestamps. `BackgroundKind::{Task, Cron, Command}` distinguishes
  sub-agents, crons and detached commands; `BackgroundStatus` (`Running` /
  `Done` / `Cancelled`) is derived from the flags by `BackgroundTask::status`.
  The per-agent registry is `ToolContext::background_tasks`
  (`Arc<Mutex<Vec<BackgroundTask>>>`).
- **The TUI sees one registry only.** It clones the _session_ agent's registry
  once at construction (`App::background_tasks`, from `Agent::background_tasks`
  in `crates/hrdr-agent/src/agent_impl.rs`, set in
  `crates/hrdr-tui/src/app.rs`). A sub-agent is built with `Agent::new` in
  `spawn_background` (`crates/hrdr-agent/src/delegation.rs`), so its own
  `ToolContext` has a separate registry: commands run by sub-agents are
  invisible to the TUI.
- **What a spawn does.** `ShellTool::execute`
  (`crates/hrdr-tools/src/tools/shell.rs`) pushes the `BackgroundKind::Command`
  entry **before** spawning the tokio task, streams bounded output into `log`
  through `append_background_log` (a ring capped by `COMMAND_LOG_MAX_BYTES`, 64
  KiB), and sets `done` / `result` on completion. Cancellation is a
  `tokio::sync::Notify` in `cancel_notify`; `task_cancel` notifies it.
- **Panels.** `live_panel_chunks` (`crates/hrdr-tui/src/ui.rs`) stacks the
  loader, the TODO/goal panel (`todo_lines`) and the sub-agent switcher
  (`subagent_lines`, rows from `hrdr_app::pane_rows`), the latter two through
  `panel()`, whose rows are pre-truncated to the panel's inner width and carry
  `RowHit`s. The loader does not go through `panel()`. Those hits land in
  `App::row_hits` and are dispatched by `App::click_transcript`
  (`crates/hrdr-tui/src/app.rs`). `RowHit` today carries `Agent(PaneId)`,
  `ShowGoals`, `ToggleDoneTodos`, and — added by slice 1 — `Background(id)` for
  a command row and `BackgroundList` for the panel's `… N more` row.
- **Detail view.** `NoticePopup` is a snapshot (an owned `String`), not a live
  view: `RowHit::ShowGoals` routes to `hrdr_app::CommandHost::show_goals`, which
  builds the text and calls the host's `popup`. Esc / Ctrl+C close it
  (`App::popup_key` in `crates/hrdr-tui/src/app/commands.rs`).
- **Status bar.** `StatusInputs` / `status_sections` / `StatusRole`
  (`crates/hrdr-app/src/status.rs`) build the bar; before slice 1 there was no
  background indicator, and `draw_statusbar` published only the whole bar's rect
  (`App::status_rect`, for select-to-copy), with no per-item hit rects. Slice 1
  added the count's `HitRect` from `draw_statusbar` and the check in the
  `MouseEventKind::Down(Left)` arm of `App::on_mouse`, where `end_button` and
  `home_button` are handled.
- **Keys.** The app's Ctrl block handles `c,q,l,s,],g,u,d`; the plain editor
  owns Ctrl+A/E/W/U; `hjkl-vim` 0.46 owns Ctrl+B (full-page up) and more. F1–F12
  have no app or editor binding (the vim engine does not model `KeyCode::F`).
- **Lifecycle.** `Agent::drain_background`
  (`crates/hrdr-agent/src/turn_state.rs`) marks finished entries delivered and
  **prunes everything delivered or cancelled**, so a finished command disappears
  at the next request. A resume from `PersistedBackgroundTask`
  (`crates/hrdr-agent/src/session.rs`, keeping only `id`, `kind`, `label`)
  renders a "stopped and will not report back" notice in `restored()` without
  re-adding rows. Before slice 1 `App::spinner_live` did not read the registry,
  and the run loop selects on input, messages and the ticker
  (`wait_for_event_until` in `crates/hrdr-tui/src/tui.rs`), so a completion was
  neither shown nor auto-delivered until the next wake. Every wake then runs
  `App::maybe_deliver_background` (`crates/hrdr-tui/src/app.rs`), which launches
  an empty turn whenever any entry is `done && !delivered && !cancelled`, with
  no kind filter; a finished command is therefore delivered (and pruned by
  `drain_background`) as soon as the loop wakes. `spinner_live` now also reads
  the registry (slice 1): it stays live while a command runs and while any entry
  is `done && !delivered && !cancelled`. That is what provides the wake: the
  ticker keeps firing while one runs, and the first loop pass after it finishes
  reaches `maybe_deliver_background`.

`hrdr_app::subagents::panel_items` is the intended merge of blocking agents and
background rows but has **test-only callers** and no kind filter (it includes
`BackgroundKind::Task`), so it is not the seam to build on.

## Slice 1 — running commands

- A status-bar section counting running `BackgroundKind::Command` entries only
  (not sub-agents), with a clickable hit rect that opens the panel.
- A live panel listing the running commands: one row per command — the animated
  marker, `#id`, and the label `ShellTool` writes as
  `<command type>: <command preview>` — plus the last non-empty line of `log`
  once output arrives, with a click target per row. At most
  `BACKGROUND_PANEL_MAX_ROWS` rows; the rest fold into an `… N more` row that
  opens the full list.
- A click on a row, or `/background`, opens a `NoticePopup` snapshot of that
  command's `log` and `result`. `/background`'s contract: bare `/background`
  opens the panel/list — a snapshot list of every `BackgroundKind::Command`
  entry (id, label, command type, status), or an info line when there are none;
  `/background <id>` opens that command's detail popup, and an id that matches
  nothing is an info line, not a silent no-op. A row click is the other way into
  the detail popup, using the `BackgroundTask::id` the row shows. There is no
  persistent selection state in slice 1: the argument (or the click) names the
  entry, and the popup is a snapshot taken when it opens, so a running command
  (which has no `result`) shows `log` only while a finished one shows `log` and
  `result`.
- Keep `spinner_live` true while a command is **running**, and while any entry
  is `done && !delivered && !cancelled`: the ticker then stays armed until
  delivery, so a completion cannot land in the draw/select race and wait for a
  keypress before it is shown and delivered.

Files: `crates/hrdr-app/src/lib.rs` (`SLASH_COMMANDS` and `HELP_GROUPS`),
`crates/hrdr-app/src/status.rs`, `crates/hrdr-app/src/background.rs` (the
row/popup helpers), `crates/hrdr-tui/src/ui.rs`, and
`crates/hrdr-tui/src/app.rs`. No retention change.

## Slice 2 — finished commands

- Add `finished_at: Option<SystemTime>` to `BackgroundTask`, set on completion
  and on cancel.
- Stop pruning finished `BackgroundKind::Command` entries in `drain_background`;
  expire them after the decided window (~10 minutes), while a running one never
  expires.
- Decide whether an idle auto-delivery turn should still fire for a finished
  command: `App::maybe_deliver_background` has no kind filter, so with pruning
  relaxed every finished command still launches an empty model turn (cost and
  transcript noise) just to mark it delivered. Either keep that, so the model
  learns the command ended, or exempt a command the panel already shows; say
  which.
- Decide how a retained, already-`delivered` command row ages out. Retention is
  agent-side, so the expiry is a pure prune over `finished_at` that runs in
  `drain_background`, not in the panel; a cancelled entry keeps its cancel time
  and follows the same window.
- Optionally keyboard selection in the panel and a popup that refreshes live
  while open.
- Decide whether the panel shows the session-wide view or the viewed agent's
  registry — sub-agent commands are currently invisible either way and would
  need a shared registry or an explicit merge.

## Traps

- `panel_items` counts sub-agents and must not be reused as-is; its title is the
  first line of `log`, where a command row wants `label`.
- Finished rows are pruned by delivery, so retention is agent-side, not
  view-side.
- The registry the TUI holds is the main agent's only.
- Clone the rows before rendering; never render while holding the registry lock.
- The status-bar hit rect must be computed from the laid-out spans the bar
  actually renders, never from the pre-truncation sections: `draw_statusbar`'s
  `status_truncate_line` drops sections by priority and
  `status_truncate_line_split` pins the session group to the right, so the
  count's column is only known after that layout. If the count section itself is
  dropped, publish no rect (the click stays a select-to-copy drag). In
  `StatusBarMode::Wrap` the bar is several lines (`status_wrap_lines`), so the
  rect records the row and column range the count landed on, not the whole
  block; `App::status_rect` still covers the block for copying. With nothing
  counted, render no section and no rect, so a click cannot open an empty panel.
- Ctrl+B is vim page-up and F-keys are the only free space — prefer a slash
  command and the row click; F2 is optional.
- Adding `/background` to `SLASH_COMMANDS` is not enough: completions and
  `is_known_command` read that table and it supplies the `/help` descriptions,
  but `/help` prints only `HELP_GROUPS` (`crates/hrdr-app/src/lib.rs`), so the
  entry must go in **both** tables. `hrdr_app::dispatch` returns `false` for
  names it does not handle, so the TUI also needs its own match arm in
  `App::handle_slash` before the shared dispatch fall-through.

## Tests

- Push a `BackgroundKind::Command` entry with `done: false` into the app's
  registry, render, and assert the panel row and the status count.
- `click_at` (the `crates/hrdr-tui/src/app/e2e.rs` helper) the row and assert
  the popup text contains the command's `log`.
- Expiry through a pure prune function with a crafted `finished_at` — no
  sleeping.
