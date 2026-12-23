# 30 — Terminal migration from crossterm to ttyr

Status: **planned** — tier 2 in the [backlog priority order](../backlog.md); the
release waits on it with the rest of tiers 1 and 2. Nothing started.

**Direction (owner, 2026-12-11):** the TUI moves off crossterm 0.29 onto
`ttyr 0.3`, kryptic-sh's replacement for it (the version tmxr and hjkl already
depend on): the ratatui backend, the event reader, the terminal modes, the title
and cursor commands, the Windows console handling and the PTY tests, then the
crossterm dependency goes. The cursor-flicker fix waits for this migration and
is re-checked on ttyr before any crossterm-specific fix is written
([tui.md](../tui.md#cursor-flicker)). The owner confirmed (2026-12-20) that the
next release waits on it.

**Decided (owner, 2026-12-21)**, recorded in
[tui.md](../tui.md#terminal-backend-ttyr): Windows consoles without VT
processing are dropped (the TUI fails with raw mode's error, the headless chrome
turns VT on for stderr itself and prints uncoloured if refused, crossterm goes
entirely); win32-input-mode is on under Windows Terminal; synchronized output is
written unconditionally around each frame, with no startup query.

## Current-tree findings (verified 2026-12-21)

Every crossterm use, by symbol. `ratatui 0.30.2` / `ratatui-core 0.1.2` and
`ttyr 0.3.0` are what `Cargo.lock` resolves.

**Versions and pins.**

- crossterm is a workspace dependency
  (`crossterm = { version = "0.29.0", features = ["event-stream"] }`, root
  `Cargo.toml`), used by `hrdr`, `hrdr-tui` and `hrdr-editor`;
  `crossterm_winapi 0.9.1` is a Windows dev-dependency of `apps/hrdr` only.
  ratatui's default `crossterm` feature pulls crossterm in a fourth time,
  through `ratatui-crossterm 0.1.2` (`cargo tree -i crossterm`); no other
  dependency uses it.
- ttyr 0.3.0's `ratatui` feature depends on `ratatui-core 0.1.2`, the version
  the workspace already resolves, so `TtyrBackend` implements the same `Backend`
  trait ratatui 0.30.2 drives — **no version mismatch.** ratatui-core's
  `scrolling-regions` feature, which ttyr's backend does not implement, is off
  in this build (only `std`, `layout-cache`, `underline-color` are on).
- **The backlog's "tmxr/hjkl pin 0.2" is stale.** `hjkl-engine-tui` 0.46 and
  0.47 depend on `ttyr = "0.3"`, the tmxr workspace pins `ttyr = "0.3.0"`, and
  hrdr's lockfile has one ttyr (0.3.0). The 0.2 note came from ttyr's own
  backlog, written before 0.3.0 shipped. Nothing to align.

**Backend and draw** (`crates/hrdr-tui`).

- `lib.rs`: `type Tui = Terminal<CursorBackend<CrosstermBackend<Stdout>>>`,
  built in `run`.
- `cursor_backend.rs`: `CursorBackend<B: Backend>` wraps any backend and defers
  the cursor show until after the frame (`draw_frame`, `FrameScope`); it is
  backend-generic and its tests run on a recording backend.
- `trust_prompt.rs`: `AskScreen` draws on its own
  `Terminal<CrosstermBackend<Stdout>>`.
- Colour gate: `apply_color_policy` calls `crossterm::style::force_color_output`
  so `color = "always"` beats a memoised `NO_COLOR` and `ColorDepth::None`
  closes crossterm's gate; the `color_gate` test lock and
  `a_resolved_depth_opens_or_closes_crossterms_colour_gate` exist for it, and
  `app.rs` re-applies it on reload. `lib.rs`'s tests also hold
  `RestoreColorGate`, `a_launch_with_no_terminal_leaves_the_colour_gate_alone`
  and `a_failing_test_restores_the_colour_gate`, and two e2e tests
  (`a_reload_re_resolves_glyphs_colour_and_icon_set`,
  `a_reload_clears_the_terminal_before_the_next_frame`) read
  `crossterm::style::Colored::ansi_color_disabled_memoized`.
- VT on Windows: crossterm turns `ENABLE_VIRTUAL_TERMINAL_PROCESSING` on lazily,
  at the first command it writes (`ansi_support::supports_ansi`, called from
  `command.rs`), and where that fails it runs each command through the WinAPI
  instead (`execute_winapi`). In the TUI the first such command is
  `TerminalGuard::enter`'s `EnterAlternateScreen`; in the trust prompt,
  `AskScreen::enter`'s.

**Events and input.**

- `tui.rs`: `input_events()` returns crossterm's `EventStream` (or `VtInput` on
  Windows), and `wait_for_event_until` selects it against the agent channel, the
  animation ticker and the deferred frame in a `tokio::select!`; `run_loop`
  matches `Event::Key/Mouse/Paste/Resize`, and skips `MouseEventKind::Moved` for
  retention activity.
- `app.rs`: `App::on_key`, `App::on_mouse` take crossterm `KeyEvent` /
  `MouseEvent`, drop `KeyEventKind::Release`, and match `key.code` with
  `key.modifiers` (Ctrl+Enter is `Action::Flush`). The same types run through
  `app/commands.rs` (`popup_key`, `model_selector_key`, `session_selector_key`,
  `theme_selector_key`, `command_selector_key`, `login_modal_key`,
  `effort_selector_key`), `app/selector.rs`, `app/ask.rs` and `trust_prompt.rs`,
  which reads its own events (`event::poll` / `event::read`). `app.rs` also
  builds a crossterm `KeyEvent::new(KeyCode::Esc, ..)` itself and feeds it to
  `on_key`.
- Tests: `app/e2e.rs` (24k lines) builds crossterm `KeyEvent::new` and
  `MouseEvent { .. }` values throughout; so do `app/e2e/title.rs`,
  `app/e2e/ask.rs`, `app/e2e/messaging.rs` and `app/e2e/statusline.rs`.

**Terminal modes.** `lib.rs`: `TerminalGuard::enter` (raw mode, alternate
screen, bracketed paste, mouse capture, `push_keyboard_enhancement` with
`DISAMBIGUATE_ESCAPE_CODES` and its error ignored), `restore_terminal_state`
(cursor shape back, the flags popped in their own `execute!`, then mouse, alt
screen, paste), the panic hook installed in `run`, and `suspend_terminal` /
`resume_terminal` around `$EDITOR` (`open_in_editor`, `open_file_in_editor` in
`tui.rs`). `trust_prompt.rs`'s `AskScreen` does its own raw mode and alt screen.

**Title and cursor.** `tui.rs`: `sync_cursor` (`SetCursorStyle::BlinkingBar` /
`BlinkingBlock`, on change only) and `sync_title` (`SetTitle`, on change only).

**Windows console and VT input** (`crates/hrdr-tui/src/vt_input/`, Windows only,
2.1k lines). crossterm's Windows reader takes console records and never yields
`Event::Paste`, so under `OpenConsole.exe` (`modern_console_host`, found with
`NtQueryInformationProcess`) hrdr turns on `ENABLE_VIRTUAL_TERMINAL_INPUT`
(`InputMode`), reads records on its own thread (`read_console`), and parses the
bytes with crossterm 0.29's vendored unix parser (`parse.rs`; the `Parser` that
feeds it, its `MAX_SEQUENCE_BYTES` / `MAX_PASTE_BYTES` caps and the
`Utf16Decoder` are in `mod.rs`). `VtInput` yields crossterm `Event`s. The inbox
`conhost.exe` keeps crossterm's record reader, since it loses the prefixes of
fragmented sequences. `hrdr-tui`'s `windows-sys` dependency exists for this
module only.

**Headless output** (`apps/hrdr`). `chrome.rs`: `chrome_line`; `headless.rs`:
`chrome_fragment` write coloured chrome to stderr through `crossterm::execute!`
(`SetForegroundColor`, `ResetColor`), with `crossterm::style::Color` values at
each call site and in `headless_messaging.rs`; `colour_wanted` is hrdr's own
`NO_COLOR` / `TERM=dumb` / not-a-terminal check. The comments rely on
crossterm's WinAPI colour fallback for a console without VT processing.

**Editor adapter** (`crates/hrdr-editor/src/lib.rs`). `key_from_crossterm` drops
releases and converts through `to_ttyr_event` (crossterm → ttyr, field by field)
to `hjkl_engine_tui::ttyr_to_input`; called from `App::on_key` and `app/ask.rs`.
Test: `crossterm_events_map_to_the_engine_input`.

**PTY tests** (`apps/hrdr/tests`). `tui_pty.rs` drives the real binary in a pty
/ ConPTY; its only crossterm use is the Windows child `console_input_child`
(crossterm raw mode and modes, `crossterm_winapi` console modes) behind
`console_records_preserve_framed_paste` /
`console_stream_preserves_framed_paste`. `headless_tty.rs` and `trust_pty.rs`
use no crossterm API, but their comments and some assertions lean on crossterm's
colour behaviour (`no_color_turns_it_off_on_a_terminal`,
`an_explicit_always_outranks_a_set_no_color`,
`assert_ascii_frame_without_colour`).

## ttyr 0.3 mapping

Read from the installed `ttyr-0.3.0` source.

| Touchpoint                                         | ttyr 0.3                                                                                                                                                                                                                                                                                                         |
| -------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `CrosstermBackend<Stdout>`                         | `ttyr::backend::TtyrBackend<W>` (`ratatui` feature): writes the bytes `CrosstermBackend` writes for the same buffers; also `io::Write`. `get_cursor_position` returns where it last put the cursor rather than asking. **VT only:** no WinAPI fallback, and it turns nothing on itself.                          |
| `force_color_output` / the colour gate             | **None.** ttyr never reads `NO_COLOR`; whether to colour is the program's. hrdr's `glyphs::sanitize` already maps the buffer for `ColorDepth::None`, so the TUI gate becomes redundant rather than replaced.                                                                                                     |
| `EventStream` (async)                              | **No async stream** (ttyr backlog: "add it behind a feature when one does"). `reader::Reader` is blocking `poll` / `read` with a `Waker` (`Event::Wake`) and `collect_answers`; one `Reader` per process (`ResourceBusy` otherwise); it reads only inside `poll` / `read`.                                       |
| crossterm `Event`, `KeyEvent`, `MouseEvent`        | `ttyr::event::{Event, KeyEvent, MouseEvent}`. `KeyEvent.key` (not `code`), plus `state`, `shifted`, `base_layout`, `text`, `encoding`; `#[non_exhaustive]`, built with `KeyEvent::new` + `with_*`. `chord()` / `logical_char()` give the key meant from every encoding. New `Event::Wake`, `Report`, `Unknown`.  |
| raw mode, alt screen, paste, mouse, keyboard flags | `terminal::enable_raw_mode` and the guard: `terminal::enable(out, Mode::AlternateScreen / BracketedPaste / Mouse { tracking, sgr } / KeyboardFlags(..) / Win32Input)`, plus `Mode::VirtualTerminalInput` (`#[cfg(windows)]`), `restore`, `restore_on_panic`, `suspend_with` (both OSes), `resume_after_panic`.   |
| panic hook in `run`                                | `terminal::restore_on_panic()` (restores every recorded mode and raw mode, writes to the tty rather than a possibly locked stdout).                                                                                                                                                                              |
| `SetCursorStyle`, `SetTitle`                       | `ttyr::cursor::SetCursorStyle` (same variants), `ttyr::terminal::SetTitle` (`OSC 0 ; title BEL`, crossterm's bytes); `ttyr::execute!` / `queue!`.                                                                                                                                                                |
| synchronized output                                | `terminal::BeginSynchronizedUpdate` / `EndSynchronizedUpdate` (mode 2026); support query `RequestMode { mode: 2026, private: true }`, answered as `Report::Mode`.                                                                                                                                                |
| `vt_input/` (VT input, vendored parser)            | `Mode::VirtualTerminalInput` (`#[cfg(windows)]`) + `Reader::open` on `CONIN$`: VT bytes through ttyr's `Decoder` (CSI capped at 256 bytes, strings at 1024, paste at 16 MiB), console records through its own mapping otherwise. The `modern_console_host` decision has **no ttyr equivalent** and stays hrdr's. |
| `crossterm_winapi` in `console_input_child`        | No ttyr equivalent needed: the child uses ttyr's modes, and reads the console mode back with `windows-sys` (already an `apps/hrdr` dependency, needs `Win32_System_Console`).                                                                                                                                    |
| headless chrome colour (`chrome_line`)             | `ttyr::style::{SetForegroundColor, ResetColor, Print, Color}` (same names and `38;5;n` bytes). **Gap:** no WinAPI fallback and no VT-processing switch outside raw mode (`enable_raw_mode` is what sets `ENABLE_VIRTUAL_TERMINAL_PROCESSING`).                                                                   |
| `key_from_crossterm` / `to_ttyr_event`             | Deleted: `hjkl_engine_tui::ttyr_to_input` takes ttyr's `KeyEvent` directly.                                                                                                                                                                                                                                      |

## Gaps and risks

- **Async integration.** No `Stream`: hrdr runs `Reader` on a thread of its own
  and forwards events into a tokio channel (the shape `VtInput` already has),
  with the `Waker` to stop it. Because `Reader` reads only inside `poll` /
  `read`, the thread must be parked (woken, then not calling `read`) while
  `$EDITOR` owns the terminal, or it steals the editor's keys; crossterm's
  stream had the same hazard in a different shape. The trust prompt opens and
  drops its own `Reader` before the TUI opens one (one per process).
- **Key semantics change.** ttyr reports the key as sent and folds nothing: a
  key the kitty protocol encodes as `CSI u` carries the unshifted key with Shift
  (Shift+a as `a` with Shift under flag 8, "report all keys"; with only flag 1,
  which hrdr pushes, a shifted letter is likely still sent as the text `A`, not
  verified); on the Windows console Shift+1 is `Char('1')` with Shift and `!` in
  `shifted`, where crossterm gave `Char('!')`. Every `match` on `key.code` in
  hrdr has to go through `chord()` (or `logical_char` / `logical_modifiers`), or
  bindings silently stop matching on some terminals.
- **Lone modifier and lock keys** arrive as key events on Windows (ttyr 0.3:
  `KeyCode::Modifier`, `CapsLock`, …, with presses, repeats and releases).
  `App::on_key` calls `note_user_input` and disarms double-press confirmations
  on "any other key", so pressing Ctrl for the second Ctrl+C would disarm the
  first. They have to be dropped at the boundary, before `on_key`.
- **Keyboard enhancement.** crossterm refused the flag push on Windows (the
  reason `push_keyboard_enhancement` ignores errors); ttyr writes it everywhere.
  Under kitty flags the decoder needs `Reader::set_kitty_keyboard(true)`, or
  Super arrives as Meta. Windows Terminal answers no kitty query and keeps
  legacy keys, so with VT input on (needed for bracketed paste) it cannot tell
  Ctrl+Enter, Ctrl+I or Ctrl+M apart; only `Mode::Win32Input` can (ttyr's
  Windows measurements, 2026-11-13). Today's `vt_input` path has the same loss.
- **Bracketed paste on Windows.** With `Mode::Win32Input` on, ConPTY sends a
  pasted line break as Enter's records, which ttyr 0.3 reads back as `\r`; hrdr
  has PTY tests for LF and CRLF pastes, none for bare CR.
- **Mouse.** `Mode::Mouse { tracking: Any, sgr: true }` writes `?1003h ?1006h`;
  crossterm's `EnableMouseCapture` wrote `?1000h ?1002h ?1003h ?1006h` (ttyr has
  the same four as `EnableMouseCapture`, outside the guard's record).
  `a_mouse_drag_selects_the_transcript_and_copies_it` is the check.
- **Colour.** Removing crossterm removes its `NO_COLOR` handling; the TUI then
  rests on `sanitize` alone, and headless chrome on `colour_wanted` alone. The
  tests that today pass by either layer (named above) must still go red when
  hrdr's own layer is broken.
- **Non-VT Windows consoles.** ttyr writes VT only, from slice 1 on: crossterm's
  backend fell back to WinAPI attributes on a console where VT processing could
  not be turned on, `TtyrBackend` does not, and ttyr's raw mode fails there.
  Headless chrome outside raw mode gets no VT switch at all. Slice 1 still gets
  VT processing turned on through crossterm's lazy switch (the first crossterm
  `execute!`, `EnterAlternateScreen`, runs before the first frame); slice 2
  hands that job to ttyr's `enable_raw_mode`. Decided: such consoles are dropped
  ([tui.md](../tui.md#terminal-backend-ttyr)).
- **Startup latency.** A capability query (kitty flags) costs one round trip
  before the first frame; `collect_answers` bounds it. Mode 2026 is not queried
  (decided: written unconditionally). The bar is today's startup, where nothing
  that waits on the network or the terminal runs before the first frame (MCP
  connect, auto-resume and extension discovery are spawned off that path in
  `hrdr_tui::run`).
- **Cursor flicker re-check.** `TtyrBackend` flushes on every hide, show and
  cursor move, as `CrosstermBackend` does (`execute!` in both), so the backend
  swap alone is not expected to change the flicker; the no-toggle model with
  synchronized-output frames (`BeginSynchronizedUpdate` /
  `EndSynchronizedUpdate`) is the candidate
  ([tui.md](../tui.md#cursor-flicker)).
- **Process-global state in tests.** ttyr's guard records the modes on in a
  process-wide list (`terminal::enable` / `restore`), as crossterm's colour gate
  was process-wide: a test asserting the guard's bytes runs under a lock of its
  own, as the `color_gate` tests do, or plain `cargo test`'s threads race it.
- **Windows is CI-verified only.** Platform-gated code is not compiled locally;
  every Windows-touching slice is red-or-green only on CI's ConPTY runner, and
  the inbox-console path stays uncovered ([testing.md](../testing.md)).
- **Windows input between slices 3 and 4.** `VtInput` yields crossterm events
  and is the only path that gives Windows a bracketed paste
  (`bracketed_paste_stays_in_the_draft`). Slice 3 converts its output at the
  same `input_events` boundary as `EventStream`'s; slice 4 replaces both readers
  at once (below), so crossterm and ttyr event types coexist only at the slice-3
  adapters, on every OS and only until slice 4: `tui.rs`'s `input_events` (both
  readers) and the trust prompt's own `event::read`.
- **Merge risk.** Slice 3 rewrites the key types across `app.rs` and its
  handlers; [plan 27](27-input-queue.md)'s coder is editing `app.rs`'s
  submit/queue code. Slice 3 starts after that lands, or rebases onto it.

## Slice order

Each slice is one coder/reviewer loop, testable offline: the unit and e2e tests
named, plus the PTY suites (`tui_pty.rs`, `trust_pty.rs`, `headless_tty.rs`)
unchanged as the regression net, on Linux locally and on CI's Windows and macOS
runners.

1. **Backend swap.** Add `ttyr` with the `ratatui` feature to `hrdr-tui`; `Tui`
   becomes `Terminal<CursorBackend<TtyrBackend<Stdout>>>` and `AskScreen` draws
   on `TtyrBackend`; events, modes and headless output stay on crossterm, and on
   Windows crossterm's first `execute!` (`EnterAlternateScreen`) is still what
   turns VT processing on for `TtyrBackend`. This is where the WinAPI fallback
   goes, so a console without VT processing is unsupported from here on (as
   decided). Retire the TUI colour gate (`apply_color_policy`, `color_gate`, the
   reload call), since ttyr has none and `sanitize` carries `ColorDepth::None`:
   delete `a_resolved_depth_opens_or_closes_crossterms_colour_gate`,
   `a_launch_with_no_terminal_leaves_the_colour_gate_alone`,
   `a_failing_test_restores_the_colour_gate` and `RestoreColorGate`, in
   `a_reload_re_resolves_glyphs_colour_and_icon_set` and
   `a_reload_clears_the_terminal_before_the_next_frame` their colour-gate setup
   (`color_gate::lock()`, the `was_disabled` capture, the `apply_color_policy`
   calls), assertions and comments go while the glyph, icon and repaint checks
   stay, and reword `trust_pty.rs`'s comment on `apply_color_policy`.
   `Cargo.lock` and `fuzz/Cargo.lock` are regenerated (CI runs
   `cargo metadata --locked` on the fuzz workspace). Tests: a byte-for-byte
   frame comparison of `TtyrBackend` against `CrosstermBackend` for a styled
   frame (wide cells, every modifier, RGB and indexed colours), kept as pinned
   bytes once crossterm is gone; the `cursor_backend` tests over
   `TtyrBackend<Vec<u8>>`; `an_explicit_always_outranks_a_set_no_color` and
   `assert_ascii_frame_without_colour` re-read so each now fails when
   `sanitize`'s `None` arm is broken (shown red, then restored).
2. **Terminal modes, title and cursor.** `TerminalGuard`,
   `restore_terminal_state`, the panic hook, `suspend_terminal` /
   `resume_terminal` and `AskScreen` move onto `enable_raw_mode`,
   `terminal::enable(Mode::..)`, `restore`, `restore_on_panic` and
   `suspend_with`; `sync_cursor` / `sync_title` use ttyr's `SetCursorStyle` /
   `SetTitle`. ttyr's `enable_raw_mode` now turns VT processing on, the job
   crossterm's lazy switch did in slice 1. Keyboard flags go through
   `Mode::KeyboardFlags` without the "refused on Windows" workaround. Tests: a
   guard test asserting the bytes of enter and restore (alt screen, paste,
   mouse, flags pushed and popped, cursor shape back) on a `Vec<u8>`, under a
   test lock of its own because ttyr's mode record is process-global;
   `the_cursor_style_is_emitted_on_change_only`; PTY
   `ctrl_g_returns_from_the_editor_to_a_live_tui`,
   `the_terminal_title_names_the_status_and_directory`,
   `the_tui_starts_paints_and_exits_cleanly`.
3. **Key and mouse types.** `App::on_key` / `on_mouse`, every handler in
   `app/commands.rs`, `selector.rs`, `ask.rs` and the trust prompt take ttyr's
   `KeyEvent` / `MouseEvent` and match on `chord()`; lone modifier and lock keys
   are dropped before `on_key`. crossterm's readers stay the source for this
   slice: `EventStream` and, on Windows, `VtInput` are converted at
   `input_events` in `tui.rs` (the existing `to_ttyr_event` moved out of
   `hrdr-editor`), the trust prompt converts what its own `event::read` returns,
   and `app.rs`'s self-built `Esc` becomes a ttyr `KeyEvent::new`. `hrdr-editor`
   gets `key_from_ttyr` over `hjkl_engine_tui::ttyr_to_input` and drops
   `key_from_crossterm`. e2e tests move to ttyr constructors. Tests:
   `a_binding_matches_from_every_key_encoding` (legacy, kitty `CSI u` with and
   without flag 8, xterm modifyOtherKeys, Windows console for Ctrl+C,
   Ctrl+Enter, Shift+Tab, `?`),
   `a_lone_modifier_key_neither_disarms_nor_counts_as_input`,
   `a_double_ctrl_c_survives_the_ctrl_key_events_between_presses`, and
   `crossterm_events_map_to_the_engine_input` rewritten for `key_from_ttyr`.
4. **Reader.** `ttyr::reader::Reader` on a thread of its own feeding the tokio
   channel `wait_for_event_until` selects, with the `Waker` for shutdown and a
   parked state around `suspend_with`; the trust prompt reads with its own
   `Reader`, dropped before the TUI opens one. On Windows, under
   `modern_console_host`, the guard turns on `Mode::VirtualTerminalInput` so
   ttyr's `Reader` gets the terminal's bytes and bracketed paste keeps working;
   every other host reads console records. `EventStream`, `VtInput`, the
   vendored parser (`vt_input/parse.rs`, `Parser`, `Utf16Decoder`, `InputMode`,
   `read_console`), the slice-3 adapters and crossterm's `event-stream` feature
   go; `modern_console_host` stays. Both readers go in one slice because
   `VtInput` produces crossterm events and is the only Windows paste path:
   deleting one without the other leaves Windows CI red. `AGENTS.md`'s naming
   note on the vendored parser and `docs/testing.md`'s crossterm inbox-console
   line are updated here. Tests:
   `the_reader_thread_stops_when_woken_for_shutdown`,
   `a_parked_reader_reads_nothing_until_resumed` (over a pty on Unix); PTY
   `ctrl_g_returns_from_the_editor_to_a_live_tui` (no keys stolen while the
   editor runs), `resize_is_survived_and_a_quit_exits_cleanly`,
   `bracketed_paste_lf_waits_for_explicit_enter`,
   `bracketed_paste_crlf_waits_for_explicit_enter` (both through
   `bracketed_paste_stays_in_the_draft`, on Windows CI too).
5. **Windows key encodings and the PTY child.** `Mode::Win32Input` on under
   Windows Terminal; key releases and lone-modifier events are dropped before
   `on_key` (slice 3's filter), and a paste's bare `\r` line breaks are
   normalised to `\n` before the editor; trim `hrdr-tui`'s `windows-sys`
   features to what `modern_console_host` needs. `console_input_child` drives
   ttyr's modes and reads the mode back with `windows-sys`; `crossterm_winapi`
   goes. Tests: `console_records_preserve_framed_paste`,
   `console_stream_preserves_framed_paste`, a new
   `bracketed_paste_with_bare_carriage_returns_keeps_its_lines`, and Ctrl+Enter
   through ConPTY reaching `Action::Flush`.
6. **Synchronized output and the cursor-flicker re-check.** Wrap `draw_frame` in
   `BeginSynchronizedUpdate` / `EndSynchronizedUpdate`, written unconditionally
   with no startup query, and replace the per-frame hide/show toggle with the
   no-toggle model, if the re-check on ttyr still shows the flicker. Tests:
   `cursor_backend` tests asserting one begin/end pair around every frame and no
   hide/show between unchanged-cursor frames; visual confirmation in Alacritty
   and Windows Terminal is the owner's (no automated check exists). The
   diagnosis in [tui.md](../tui.md#cursor-flicker) is updated with the result.
7. **Headless chrome and dropping crossterm.** `chrome_line`, `chrome_fragment`
   and `headless_messaging.rs` use `ttyr::style`; on Windows the chrome turns VT
   processing on for stderr itself (`SetConsoleMode` through `windows-sys`, with
   `apps/hrdr`'s `Win32_System_Console` feature added) and prints uncoloured
   when that is refused; crossterm leaves every manifest, ratatui goes to
   `default-features = false` with the features the workspace uses, `Cargo.lock`
   and `fuzz/Cargo.lock` are regenerated, and both `cargo tree -i crossterm` and
   `cargo tree -i crossterm --manifest-path fuzz/Cargo.toml` print nothing.
   Tests: `headless_tty.rs` (`chrome_on_a_terminal_is_coloured`,
   `no_color_turns_it_off_on_a_terminal`,
   `term_dumb_turns_it_off_on_a_terminal`), with
   `no_color_turns_it_off_on_a_terminal` now guarded by hrdr's check alone
   (shown red with `colour_wanted` forced on).

## Open decisions

- **`termwiz` for the pty test harness** (deferred by the owner, 2026-12-21,
  until this migration lands). `visible` (`apps/hrdr/tests/common/mod.rs`)
  strips escapes rather than rendering a screen, and `termwiz` is in the tree
  only transitively. Decide after slice 7: adopt `termwiz` as an `apps/hrdr`
  dev-dependency and render the pty output into a real screen, or keep checking
  non-screen evidence test by test. When this plan closes, the question moves to
  the backlog with its leftovers.
