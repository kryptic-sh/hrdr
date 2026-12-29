# Terminal UI

How the TUI behaves by design, how it hosts vim, and diagnoses of
terminal-specific issues.

## Vim mode hosting

The hjkl engine itself is capable — `dw`, counts, `ciw`/`ci"`, `.`, undo/redo,
visual delete, named registers, `/` search, macros, marks and `R` all worked in
the probe; `:` is a no-op by design (ex commands are the host's).

- **The box holds the text and nothing else.** hjkl's own `content()` ends with
  a newline that is in no row, as a file does. `VimEngine::content` takes it
  off, so that text taken out and put back is the same in both editors: the
  stash, a pane's draft, a restored message, and history, which compares the box
  with its entry to tell an edited one. A newline the user typed at the end
  stays.
- **Text that is put in leaves the cursor at its end**, as in the plain editor;
  hjkl would leave it at the old column. It also ends Visual mode and a
  half-typed chord, which would act on the new text.
- **The completion popup belongs to Insert mode.** It takes `Tab`, `Enter`, `Up`
  and `Down`, which in the other modes are vim's, the history's or "send". In
  Insert mode `Enter` accepts a row while something is left to complete, and is
  a newline otherwise, also after a finished command such as `:q`. An `@`
  mention takes one `Enter` also when it is complete, as in the plain editor.
- **It is open only with the cursor in what it completes**, in both editors: the
  last word, or the whole argument with the spaces in it, from behind its first
  character on. So a typo can be mended there and the word completed, while
  `Enter` before it, as in an upper line, is about that place.

## Transcript and frontend chrome

- **The transcript belongs to the conversation; frontend chrome is toast or
  popup, never an entry.** A slash command's status line toasts and its data
  output opens a dismissible popup, so nothing a command prints can split a
  streaming thinking block.
- **The session-opening banner is always shown, not verbose-gated** (owner,
  2026-12-21). The `App::new` welcome and `/reload`'s header repush
  (`reload_cmd` in `app/commands.rs`) render whatever `/verbose` says; they are
  the other exception to the rule above.
- **A prompt is drawn literally** (owner, 2026-12-27): the user's own text —
  markdown markers, `<T>`, asterisks, blank lines and indentation — never the
  markdown pipeline, and a queued message the same way; only tabs and control
  characters are rewritten (`expand_tabs`). The model's reply and slash-command
  output stay markdown.
- **A failed turn's notice draws as an error.** A system or notice entry
  starting with `ERROR_NOTICE_MARKER` (`[error] `, `hrdr-transcript`) gets the
  theme's error colour and the error bar; every producer puts it on — the
  session's turn, a sub-agent's worker, a replayed error record and a failed
  `/compact`. Its drawing shortens the text only when a trailing provider JSON
  body carries a message (`error_display_text`, `hrdr-app`); `/verbose` draws
  the whole text without the marker. The turn's `Done` pushes no second copy —
  the turn driver's notice (`AgentRegistry::start_turn`) is the one entry.
- **Jail is said out loud** (owner, 2026-12-27): when the effective sandbox mode
  is [`jail`](sandbox.md#what-jail-does), the session header carries
  `sandbox  jail (read-only, no shell)` beside the other detail rows, `/status`
  prints a `sandbox: <mode>` line in every mode, and the hudr status bar adds
  hudr's own sandbox segment — unless your config places the segments itself or
  picks another preset (the native bar already had its badge).

## Behaviour by design

- **Input-path unification UX.** Since "every user message is a queued `Steer`",
  a submitted message renders when its `Steered` event is pumped (a beat after
  submit) rather than synchronously, matching sub-agent behaviour. Intended and
  imperceptible with a fast pump; if it ever reads as laggy, pump the opener
  synchronously.

- **tok/s excludes tool time.** The generating marker divides streamed tokens by
  _model working time_: `infer_elapsed()` pauses while `tools_running > 0`, and
  the statistics rows hide while a tool call runs — the one-row working line
  takes their place then, because the turn is still going even though the model
  is idle. By design: the rate reports model speed, not wall-clock throughput.
  Tracking wall-clock throughput separately is a feature, not a fix.

- **A running turn always shows one working row** (owner, 2026-12-27), without
  `/verbose`: a row below the last message, above the todo and agent panels; it
  scrolls away with them. It reads
  `spinner waiting for <model> · 6s · Esc Esc to stop` until the first token,
  `spinner writing · …` while text or thinking streams,
  `spinner running tools · …` while its calls run. The time is wall time since
  the turn began (the turn clock's `started`), in whole seconds through
  `human_duration`, and the spinner rides the same clock so it keeps turning
  while the model's own working clock is frozen on a tool call. The `Esc Esc`
  hint appears only on the main pane — the chord cancels the main agent's turn
  (or a `!command`), never a sub-agent's, so offering it there would be a lie.
  One row at every width: the hint drops first, then the model's name, and the
  row truncates rather than wraps, so the layout does not move between phases.
  With `/verbose` the statistics rows stay as they are while the model works;
  the short row covers the tool phase there too, and compaction's row is
  unchanged. The redraw ticker runs while the row shows and stops when the turn
  does.

- `agent_names` is "best-effort under lock" (`hrdr-app` `helpers.rs`): empty
  while a turn holds the agent, so `@name` completion offers no sub-agents
  mid-turn; the completion memo is invalidated on `TurnMsg::Done`, so the empty
  answer no longer sticks. `agent_cwd`
  (`crates/hrdr-app/src/commands/helpers.rs`) now reads `agent.cwd()` without
  taking the agent lock (`AgentHandle::cwd` uses its own small `Mutex<PathBuf>`)
  rather than falling back to the process cwd; the TUI uses `App::tools_cwd`,
  which falls back to the app's own `dir_cwd` — fixed 2026-10-16.

- **A failed turn that waits is named above the input**, with the time of the
  next try or with what starts it again
  ([providers.md](providers.md#starting-a-failed-turn-again)). It gives way to a
  confirmation and to the scroll buttons. `Esc` twice lets go of the turn, on
  the timer or not, under the rule for running work: the editor is idle first,
  so leaving vim's Insert mode does not count, and a draft stays. `Ctrl+C` on an
  empty input does so too. `next_event_wake` hands the time out only while the
  turn could start, because a passed time wakes the loop at once, over and over.

- **A watched file change in overlapping agents goes to the call that started
  last** (accepted 2026-12-23). `FileWatchTracker::attribution_for` cannot
  observe which running call wrote a file, so it credits the latest-started
  candidate (still running, or ended within the debounce window). A long
  main-agent `shell` whose writes land while a sub-agent's shorter call runs is
  therefore shown in the sub-agent's pane. Telling them apart needs per-process
  write attribution the file watcher does not provide; the guess stays.

- **Plain editor: a draft ending in `\` does not submit on Enter** (kept
  2026-12-23). `pending_backslash` in `hrdr-editor/src/plain.rs` is true when
  the char immediately before the cursor is a backslash, so `\`+Enter inserts a
  newline and strips the backslash (Alt/Shift+Enter also insert newlines);
  deliberate escape design, noted for users who type Windows paths or LaTeX.

## Mid-stream retry partials

`drain_stream` forwards `AgentEvent::Text` to the frontend as it arrives, so a
stream that fails after emitting some output and is then retried — by
`RetryBudget` on a transient error, by `recover_context_overflow` on a
drain-time `context_length_exceeded`, or by `drop_unsupported_param` —
re-streams the model's reply from the start, and the frontend has no signal to
discard the first partial. It is not doubled into one block: every retry path
emits a `Notice` first (the drain retry's "stream interrupted — retrying", the
overflow's compaction notices, the dropped parameter's queued notice), and
`transcript::apply_event` starts the restreamed text as a new assistant entry
after it. So the user sees the partial, the notice, then the whole reply; the
history the model sees holds only the reply. Pinned for the drain retry by
`mock_server::retries::a_mid_stream_retry_keeps_the_partial_and_the_reply_apart`
(mutation-checked 2026-10-19: without the notice the two run together as "Half
an ansThe whole answer"), and for the overflow by
`a_mid_stream_overflow_keeps_the_partial_and_the_reply_apart` (2026-10-20:
without its two notices the same run-together). The dropped parameter's path is
by reading — a parameter is refused at connect, before any text. Hiding the
partial outright needs a "discard what I streamed for this round" event, which
is a protocol change across every `AgentEvent` consumer and the transcript log,
not a local one — not worth it while the partial is labelled. Re-confirmed
2026-12-23: keep the labelled cut-off partial.

## Terminal titles on Windows

- **Terminal titles — Windows report unresolved.** Title shipped
  (`hrdr-tui::app::title`), and the pty test asserts the OSC title through
  ConPTY on Windows (`apps/hrdr/tests/tui_pty.rs`). The reported "tab stays
  PowerShell" never reproduced; the missing datum is which terminal and profile.
  Keep until it recurs.

## Todo panel cut-off report

- **Todo panel cut off 1 row at the bottom when following — probed on the resume
  path 2026-08-07, still not reproduced, and the gap is now covered.** The
  untried variable is driven for real: two e2e probes resume a saved session
  through `resume_locked_path` (the jsonl rebuild + follow-state re-pin) and
  render at every height 11–30, with and without a finished sub-agent, asserting
  the panels' last body rows stay above the transcript area's last row. Both
  pass; injecting the reported geometry (the transcript area ending a row early)
  makes them fail in exactly the reported shape, so they are discriminating
  rather than vacuous. If the report resurfaces, the candidates remain
  `draw_chunks`' `scroll`/`inner_scroll` off-by-one at the bottom, or the
  live-panel chunk heights vs the transcript area.

## Cursor flicker

The user sees transcript-to-input cursor flicker in Alacritty and Windows 11
Terminal. Cause: `cursor_backend::draw_frame` hid the cursor before every frame
and re-showed it after, while the TUI draws on every key/message and every 120
ms spinner tick (`SPINNER_FRAME_MS`) — up to ~8 hide/show toggles a second; each
show restarts the terminal blink phase, and the hide-to-show gap spans the diff
write. Ratatui's show-before-`set_cursor_position` order was already neutralized
by the backend's deferred show, so it was not the cause. Two fixes were
prototyped and reverted: a 250 ms reveal debounce hides the caret for the whole
duration of an animated turn (a blocker), and a no-toggle model with
synchronized-output frames fixes it on crossterm but is deferred with the
migration.

**Decided 2026-12-11:** the cursor-flicker fix waits for this migration; ttyr's
backend and cursor handling may remove the issue outright, so re-check then
before writing any crossterm-specific fix; visual confirmation in Alacritty and
Windows Terminal is still outstanding. Diagnosis:
[tui.md](tui.md#cursor-flicker).

## Terminal backend (ttyr)

Decided for the move from crossterm to `ttyr`
([ttyr-migration](plan/ttyr-migration.md)), owner, 2026-12-21:

- **Windows consoles without VT processing are dropped.** Such consoles are
  Windows before 10 1511, or a console with VT processing switched off by
  policy. The TUI fails to start there with raw mode's error; the headless
  `hrdr run` chrome, which runs outside raw mode, turns VT processing on for
  stderr itself (`SetConsoleMode` through `windows-sys`, adding its
  `Win32_System_Console` feature) and prints uncoloured when that is refused.
  crossterm leaves the workspace entirely. Accepted cost: colour and the TUI on
  consoles nobody has reported using, against keeping a second terminal library
  and its colour gate for one fallback.
- **win32-input-mode is on under Windows Terminal** (`Mode::Win32Input`,
  `CSI ? 9001 h`), so Ctrl+Enter, Ctrl+I and Ctrl+M can be told from Enter, Tab
  and Enter again while bracketed paste keeps working. Accepted cost: key
  releases and lone-modifier events are filtered before `App::on_key`, and a
  paste's line breaks, which ConPTY then sends as bare `\r`, are normalised,
  with a PTY test for it.
- **Synchronized output (mode 2026) is written unconditionally** around each
  frame, with no startup query: terminals ignore a private mode they do not
  know, as DEC modes are specified to, and a query would cost a round trip
  before the first frame, where nothing waits on the terminal today.

## Idle logo

- **Idle logo verification gaps:** Visual behavior in Windows Terminal/Alacritty
  was not reproduced. Wide/combining glyph clipping remains unmeasured. The
  header-visibility pass's cost was measured 2026-10-20 with a throwaway probe
  (deleted) in `--release` on Windows, 120×40, header on screen: 118.7–120.1 µs
  per frame with the pass, 114.7–118.8 µs with it disabled — inside run-to-run
  noise. Overlay coverage intentionally does not affect animation eligibility;
  only transcript viewport visibility does.

## Clipboard

- **`hjkl-clipboard` Windows backend — reviewed 2026-10-18 (0.42.2).** Read in
  full, plus one live read-only probe (another process holding the clipboard
  open); no write was run, since it would wipe the owner's clipboard. Sound:
  `CloseClipboard` on every path, `GlobalFree` only when `SetClipboardData`
  fails, FFI types and constants right for x86_64 and aarch64 (by reading).
  Fixed in hrdr the same day: vim `"+p` kept Windows `\r` (`clipboard_text` in
  `hrdr-editor/src/host.rs`). **Upstream** (kryptic-sh/hjkl): fixed there
  2026-10-20 in `99b0d328` — `OpenClipboard` retried, lossy `CF_UNICODETEXT`,
  `dib_to_png` honouring `biCompression`/masks with all-zero alpha read as
  opaque and no `i32::MIN` overflow, `cf_hdrop::parse` tolerating a trailing odd
  byte, and a 256 MiB read cap — on top of `b2e2e257` (allocate before
  `EmptyClipboard`, 2026-10-18). Each was shown red by reverting it; the ignored
  real-clipboard round trip was not run (it would replace the owner's
  clipboard). **hrdr now carries both:** the stack moved to 0.46.0 on
  2026-12-03, so `b2e2e257` and `99b0d328` are in. Left upstream, by decision or
  nature: `set_text` stops at an interior NUL (`CF_UNICODETEXT` is
  NUL-terminated, so the format cannot carry one); line endings are not
  converted (hjkl's own backlog holds that decision; hrdr strips `\r` in
  `clipboard_text`); `get_png`/`get_bytes` copy the whole `GlobalSize` block,
  whose slack past the written bytes the PNG and CF_HTML parsers ignore; 16-bit
  and palette DIBs are still refused.

Clipboard calls stayed on the UI thread (2026-10-18; the open question is the
[backlog item](backlog/clipboard-prefers-image-over-text.md)) for two reasons:
hjkl's `Host::read_clipboard` is synchronous, so the `"+p` read cannot move at
all; and a write worker alone opens an ordering trap — `"+y` then `"+p` would
read the OS clipboard before the worker wrote it and paste the old contents,
unless the read first waits for the worker to drain. (`Clipboard` is
`Send + Sync`, and hjkl-clipboard's `MockBackend` records writes.) And
`clipboard_paste` prefers `Png`, which `WindowsBackend::available` reports
whenever `CF_DIBV5` is listed — Office puts a bitmap beside its text, so Ctrl+]
on copied cells likely attaches a picture of them (unverified: no Office here).
Not verified: delayed-render stall lengths, real PrintScreen/Snipping Tool
output, aarch64.

## Background command panel

- **Session-wide, live, and browseable.** The status bar counts running
  `BackgroundKind::Command` entries across the main agent and sub-agents, and
  the live panel lists them (id, label, and the last non-empty log line) from
  cloned snapshots (`running_count_across` / `running_rows` in
  `hrdr-app/src/background.rs`); the registry lock is never held while
  rendering. `/background` or `F3` opens the keyboard/click-selectable command
  list (finished commands included, `[owner]` marking a sub-agent's),
  `/background <id>` or a row click opens a live-refreshing detail popup, and
  the `… N more` row opens the full list. The popup/list kinds and key handling
  live in `PopupKind::BackgroundList` / `BackgroundDetail` and `App::popup_key`.
- **Retention is agent-side.** A finished `BackgroundKind::Command` row stays
  for the configured `retention_command_purge_after` window (`retention_expired`
  in `hrdr-agent/src/turn_state.rs`; the registry prune and `drain_background`
  own its expiry) so `/background` can still show its output. The view never
  ages a row out itself.
- **Layout traps.** The status-bar hit rect is computed from the spans actually
  laid out by `draw_statusbar` (truncation and wrap can drop or move the
  section, and a dropped section publishes no rect). `F2` is reserved for
  `/errors` (backlog), `Ctrl+B` is vim page-up (so `/background` uses `F3`), and
  `panel_items` (`hrdr_app::subagents`) is a public helper currently called only
  from tests and includes sub-agent rows, so the command panel does not build on
  it.

## `!command` output

A `!command` is a detached background command whose row carries the command line
(`BackgroundTask::user_command`), so `drain_background` leaves it alone and it
wakes no one. The TUI delivers it once the session is idle, or as the next turn
launches, whichever comes first (`deliver_user_shell_results`): a shell tool
block, shown open, and a history note the next request carries. The block is
recorded as `ToolStart`/`ToolEnd` events on the main agent, not pushed into the
pane: the session's transcript file is the fold of those events, and an entry
pushed to the pane alone is gone after a resume. They are logged with
`AgentRegistry::record_outside_turn`, which leaves the turn clock alone.

Leaving the conversation (`/resume`, `/new`) or jailing the session stops or
drops its commands and names them. Quitting gives up a resume still pending and
delivers first.

A running `!command` is nothing the model waits on: it arms no idle nudge, holds
back no turn-end nudge, peer message or retry of a failed turn, and a todo
cannot wait on it. An ACP backend keeps its own history, so the next ACP prompt
carries the note (`MessageOrigin::Note`) ahead of the message. A request that
carries a note marks it `User`, and a failed ACP prompt takes the mark back. A
turn that brings no message sends a new ACP session everything after the last
message that is not the user's. One that goes on or is resumed gets only the
last message, if it is the user's, and any unsent notes: after a note, the note
alone.

## Status line

- **Renderer selection.** `statusbar_renderer` defaults to `hudr` (the bundled
  in-process renderer) and accepts `native` as the opt-out to the built-in
  section bar; `statusline_command` outranks both. `statusline_command` spawns
  its command with the JSON payload on stdin (`sh -c` on Unix, `cmd /C` on
  Windows), parses ANSI SGR output into spans, enforces a 2 s timeout that kills
  the command's process tree, and refreshes on turn/usage/sub-agent/cwd/session
  changes, resize, and `statusline_interval_secs` (default 1; `0` = events
  only). A failing command keeps its last successful line with a muted
  `status line failed` marker, or paints the reason when it never produced one.
  While a custom command renders the line there are no hit rects (the clickable
  `bg N` count belongs to the native bar); select-to-copy still works through
  `status_rect`.
- **hudr remains the status-row default.** hrdr depends on `hudr` with
  `default-features = false`, builds a typed `HudInput` for the in-process path,
  and keeps hrdr's own `[hudr]` table as raw TOML layered over hudr's config by
  `hudr::config::Config::apply_value` (hrdr does not duplicate hudr's schema).
  The frame's glyph and colour decisions are applied to the loaded config last
  (`Config::limit_to_ascii`, the frame's colour depth), so the table reaches
  hudr exactly as written, and the render cache is keyed on the payload, the
  width, that table, those decisions and the jail state. hudr's config files are
  watched beside hrdr's own, and an event for one drops the cache for the next
  frame, which loads them again. A hudr row is one row — of a multi-line hudr
  layout only its first line is painted — and publishes no click targets; hudr's
  `wrap` layout is not used yet.
- **Payload shapes.** The flat keys in the payload are canonical; the nested
  `cost`, `vim`, `subagents` and `quota` shapes are hudr-compatibility keys
  emitted only when their figure is known (`subagents` always, empty at zero).
  Provider quota/rate-limit fields (`quota`, Anthropic rate-limit headers,
  Codex/ChatGPT windows, ACP quota) come from what the provider reports; see
  [usage.md](usage.md) for the per-provider sources and decisions.
- **Traps.** Never spawn the custom command on the UI thread or render while
  holding the registry locks; ANSI escapes must be parsed width-aware with
  `unicode-width`; a command that prints nothing or exits non-zero must not
  blank the bar, and Windows quoting/paths must never assume `sh`.
