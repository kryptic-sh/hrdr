//! `hrdr-editor` — the FSM-agnostic editing seam.
//!
//! The rest of hrdr talks only to the [`EditorEngine`] trait — never to vim
//! types. The concrete [`VimEngine`] wraps the hjkl engine and drives it
//! through `hjkl_vim::dispatch_input`. When hjkl's pluggable-FSM work (epic
//! #265) lands a vscode/helix discipline, add a sibling `EditorEngine` impl
//! and the TUI swaps it in with zero churn — it reads `mode_label()` /
//! `is_insert()` (projected from hjkl's FSM-agnostic `CoarseMode`), not
//! `VimMode`.

// Every test in this crate — including one written tomorrow by someone who read none
// of this — runs with `$HOME` and the XDG roots pointed at a throwaway directory. The
// `extern crate` is what links `hrdr-test-support`'s life-before-main ctor into this
// test binary; rustc drops a dependency nothing references, and a dropped ctor is a
// test writing the developer's real sessions. Do not remove it.
#[cfg(test)]
extern crate hrdr_test_support;

mod host;
mod plain;

use hjkl_buffer_tui::{
    BufferView,
    Gutter,
};
use hjkl_clipboard::Clipboard;
use hjkl_engine::{
    CoarseMode,
    Editor,
    Host,
    Options,
};
// `buffer_selection`/`vim_mode`/`visual_anchor` moved from inherent `Editor`
// methods into this extension trait (hjkl 0.33.6); bring it into scope to call
// them.
use hjkl_vim::VimEditorExt;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{
    Color,
    Style,
};
use unicode_width::UnicodeWidthChar;

use host::HrdrHost;
pub use plain::PlainEngine;

/// The seam's renderer-agnostic key DTO — hjkl's own toolkit-neutral
/// `Input { key, ctrl, alt, shift }`, re-exported so consumers never touch
/// hjkl types directly.
pub use hjkl_engine::{
    Input as EditorKey,
    Key as EditorKeyCode,
};

/// Convert a crossterm key event to the seam's [`EditorKey`] (the terminal
/// frontend's adapter). `None` for key-release events, which must not reach
/// the engines (terminals reporting them would double keystrokes).
pub fn key_from_crossterm(key: &crossterm::event::KeyEvent) -> Option<EditorKey> {
    if key.kind == crossterm::event::KeyEventKind::Release {
        return None;
    }
    Some(hjkl_engine_tui::ttyr_to_input(&to_ttyr_event(key)))
}

/// Adapt crossterm's key event to the ttyr event the engine's TUI adapter takes.
/// Both model the same terminal keys, so the mapping is one-to-one for every key
/// the editor binds; media and bare modifier keys have no engine binding and map
/// to [`ttyr::event::KeyCode::Null`], which the adapter discards.
fn to_ttyr_event(key: &crossterm::event::KeyEvent) -> ttyr::event::KeyEvent {
    use crossterm::event as ct;
    use ttyr::event as tt;
    let code = match key.code {
        ct::KeyCode::Backspace => tt::KeyCode::Backspace,
        ct::KeyCode::Enter => tt::KeyCode::Enter,
        ct::KeyCode::Left => tt::KeyCode::Left,
        ct::KeyCode::Right => tt::KeyCode::Right,
        ct::KeyCode::Up => tt::KeyCode::Up,
        ct::KeyCode::Down => tt::KeyCode::Down,
        ct::KeyCode::Home => tt::KeyCode::Home,
        ct::KeyCode::End => tt::KeyCode::End,
        ct::KeyCode::PageUp => tt::KeyCode::PageUp,
        ct::KeyCode::PageDown => tt::KeyCode::PageDown,
        ct::KeyCode::Tab => tt::KeyCode::Tab,
        ct::KeyCode::BackTab => tt::KeyCode::BackTab,
        ct::KeyCode::Delete => tt::KeyCode::Delete,
        ct::KeyCode::Insert => tt::KeyCode::Insert,
        ct::KeyCode::F(n) => tt::KeyCode::F(n),
        ct::KeyCode::Char(c) => tt::KeyCode::Char(c),
        ct::KeyCode::Null => tt::KeyCode::Null,
        ct::KeyCode::Esc => tt::KeyCode::Esc,
        ct::KeyCode::CapsLock => tt::KeyCode::CapsLock,
        ct::KeyCode::ScrollLock => tt::KeyCode::ScrollLock,
        ct::KeyCode::NumLock => tt::KeyCode::NumLock,
        ct::KeyCode::PrintScreen => tt::KeyCode::PrintScreen,
        ct::KeyCode::Pause => tt::KeyCode::Pause,
        ct::KeyCode::Menu => tt::KeyCode::Menu,
        ct::KeyCode::KeypadBegin => tt::KeyCode::KeypadBegin,
        ct::KeyCode::Media(_) | ct::KeyCode::Modifier(_) => tt::KeyCode::Null,
    };
    let mut modifiers = tt::KeyModifiers::NONE;
    for (from, to) in [
        (ct::KeyModifiers::SHIFT, tt::KeyModifiers::SHIFT),
        (ct::KeyModifiers::CONTROL, tt::KeyModifiers::CONTROL),
        (ct::KeyModifiers::ALT, tt::KeyModifiers::ALT),
        (ct::KeyModifiers::SUPER, tt::KeyModifiers::SUPER),
        (ct::KeyModifiers::HYPER, tt::KeyModifiers::HYPER),
        (ct::KeyModifiers::META, tt::KeyModifiers::META),
    ] {
        if key.modifiers.contains(from) {
            modifiers |= to;
        }
    }
    let kind = match key.kind {
        ct::KeyEventKind::Press => tt::KeyEventKind::Press,
        ct::KeyEventKind::Repeat => tt::KeyEventKind::Repeat,
        ct::KeyEventKind::Release => tt::KeyEventKind::Release,
    };
    tt::KeyEvent::new(code, modifiers).with_kind(kind)
}

/// A pluggable editing discipline — the renderer-agnostic core of the seam.
///
/// Implementors hide their concrete editor/FSM entirely, and nothing here
/// names a UI toolkit: keys arrive as [`EditorKey`]s (each frontend converts
/// its native events) and painting lives behind the separate [`TuiRender`]
/// half (or another render adapter).
pub trait EditorEngine {
    /// Feed a key into the engine.
    fn feed_key(&mut self, key: EditorKey);
    /// Current buffer text, exactly: put back with [`Self::set_content`], it is the
    /// same text, and a final newline is one the user typed.
    fn content(&self) -> String;
    /// Replace the buffer text, starting a fresh undo history. The cursor goes to
    /// the end, where typing continues.
    fn set_content(&mut self, text: &str);
    /// Replace the buffer text as one undoable edit, so undo brings back what
    /// was there — for text the user swaps in (history recall, a stash pop).
    /// The cursor goes to the end, as in [`Self::set_content`]. An engine without
    /// undo just replaces it.
    fn replace_content(&mut self, text: &str) {
        self.set_content(text);
    }
    /// Something the last key ran into that the user should hear about — a
    /// failed clipboard write. Taken once: a second call returns `None`.
    fn take_notice(&mut self) -> Option<&'static str> {
        None
    }
    /// FSM-agnostic uppercase mode label for status chrome (e.g. "NORMAL").
    fn mode_label(&self) -> &'static str;
    /// How many characters of the text are behind the cursor, newlines counted: 0
    /// at the end.
    fn chars_after_cursor(&self) -> usize;
    /// Whether the engine is in a text-insertion mode (cursor-shape hint).
    fn is_insert(&self) -> bool;
    /// Whether the engine holds nothing half-entered — no mode to leave, no
    /// pending operator, count or search — so a key the frontend would take
    /// for itself (Esc to cancel a turn) is not one the engine is waiting on.
    /// An engine without such state is always idle.
    fn is_idle(&self) -> bool {
        true
    }
    /// Whether `key`, in the engine's current state, should submit the buffer
    /// as a message rather than be fed to the editor. (e.g. vim: Enter in
    /// Normal mode; plain: Enter without Shift / trailing backslash.)
    fn wants_submit(&self, key: &EditorKey) -> bool;
    /// One-line key hint for the status bar, specific to this discipline.
    fn keybind_hint(&self) -> &'static str;
    /// Desired number of text rows for the input box given the inner `width`,
    /// clamped to `1..=max`. Lets the host auto-grow the input with content.
    /// Default counts logical lines (suits no-wrap engines like vim).
    /// `&mut` because a wrapping engine memoizes its layout across the sizing
    /// and rendering passes of a frame.
    fn desired_rows(&mut self, _width: u16, max: u16) -> u16 {
        let lines = self.content().split('\n').count().max(1);
        lines.clamp(1, max as usize) as u16
    }
    /// Insert pasted (bracketed-paste) text at the cursor. Default feeds each
    /// character as a key event (works for any insert-mode engine); engines may
    /// override for a faster/correct direct insertion.
    fn paste(&mut self, text: &str) {
        paste_as_keys(self, text);
    }
}

/// Feed pasted text to an insert-mode engine one character at a time: newline
/// and tab become their key codes, carriage returns are skipped. The body of
/// the [`EditorEngine::paste`] default, shared with the insert-mode arm of
/// [`VimEngine`]'s override so the two stay in lockstep (both produce the same
/// key sequence).
fn paste_as_keys<E: EditorEngine + ?Sized>(engine: &mut E, text: &str) {
    for c in text.chars() {
        if c == '\r' {
            continue;
        }
        let key = match c {
            '\n' => EditorKeyCode::Enter,
            '\t' => EditorKeyCode::Tab,
            other => EditorKeyCode::Char(other),
        };
        engine.feed_key(EditorKey {
            key,
            ctrl: false,
            alt: false,
            shift: false,
        });
    }
}

/// The terminal renderer half of the seam (ratatui). Kept out of
/// [`EditorEngine`] so the core stays renderer-agnostic — another frontend can
/// host the same engines behind its own render adapter.
pub trait TuiRender {
    /// Draw the editable pane into `area` and place the cursor.
    fn render(&mut self, frame: &mut Frame, area: Rect);
}

/// What the TUI hosts: both halves of the seam.
pub trait TuiEditorEngine: EditorEngine + TuiRender {}
impl<T: EditorEngine + TuiRender> TuiEditorEngine for T {}

/// Display width of one char, terminal-cell accounting: a zero-width
/// combining mark contributes 0 (it rides on the previous cell), most glyphs
/// 1, and wide glyphs (CJK, many emoji) 2. Shared by the wrapping layout and
/// [`plain::PlainEngine`]'s renderer so wrap math and cursor placement agree
/// with what the terminal actually draws — counting chars instead of columns
/// overflows the input box on wide glyphs and misplaces the cursor.
///
/// A `\t` counts as [`TAB_WIDTH_CELLS`], the same cell the vim engine's wrap
/// model and renderer give it.
pub(crate) fn char_width(c: char) -> usize {
    if c == '\t' {
        return usize::from(TAB_WIDTH_CELLS);
    }
    c.width().unwrap_or(0)
}

/// The cells the input wrap model gives a `\t` — one, the answer the input's
/// paint and cursor math share.
///
/// hjkl fixes a tab at one cell without reading this constant: its
/// `wrap_segments` measures every char as `c.width().unwrap_or(1).max(1)`.
/// The vim engine publishes this as the viewport's `tab_width`, so
/// `BufferView`'s tab expansion and the cursor math's `char_col_to_visual_col`
/// both work from that one number and a tab paints, wraps and moves the cursor
/// as exactly this many cells. [`char_width`] gives the plain engine's layout
/// the same width, and [`plain::PlainEngine`]'s renderer paints the blank cells
/// it counts. The value is pinned to hjkl's by
/// `vim_tests::a_tab_is_one_cell_in_the_wrap_model`: changing it means
/// re-deriving that check against the wrap model.
pub(crate) const TAB_WIDTH_CELLS: u16 = 1;

/// The single-cell glyph that replaces a control character on its way to the
/// terminal.
///
/// One cell, deliberately: the editor's wrap layout and cursor `positions`
/// are computed over the *original* buffer chars, so a replacement that
/// rendered as several cells (an escaped `\x1b` spelling) would drift every
/// cursor and wrap measurement after it. A width-1 glyph keeps every
/// measurement exact while still making the hidden control visible.
const CONTROL_REPLACEMENT: char = '·';

/// Replace terminal control characters (C0: `0x00`–`0x1F`, `0x7F`) with a
/// single visible cell, so hostile text — a file's contents read through a
/// tool, a `!command`'s output, a pasted blob, a directory name on the trust
/// screen — cannot inject ESC sequences into the user's terminal (hide the
/// cursor, clear the screen, spoof a prompt).
///
/// The two layout controls are kept: `\t` (the TUI expands it before
/// rendering, and the editor measures it) and `\n` (the line structure).
/// Everything else a terminal would act on — ESC first among them — becomes
/// `·`. The underlying data is untouched; only the painted form is sanitized.
///
/// Returns `raw` unchanged (a fresh `String`) when there is nothing to
/// replace, so the hot per-frame render path pays nothing when the text is
/// clean.
pub fn sanitize_for_terminal(raw: &str) -> String {
    // Fast path on CHARS, not bytes: C1 controls (U+0080–U+009F) are two-byte
    // in UTF-8, so a byte scan misses them and would return them unchanged.
    if !raw
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\t' | '\n'))
    {
        return raw.to_string();
    }
    let mut out = String::with_capacity(raw.len());
    for c in raw.chars() {
        match c {
            '\t' | '\n' => out.push(c),
            c if c.is_control() => out.push(CONTROL_REPLACEMENT),
            c => out.push(c),
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Word-wrapping layout — shared by the sizing and rendering halves of
// [`plain::PlainEngine`] so both count and visual lines agree.
// ---------------------------------------------------------------------------

/// A single visual (wrapped) line: the chars rendered on one terminal row.
#[derive(Debug)]
pub(crate) struct VisualLine {
    pub(crate) chars: Vec<char>,
    pub(crate) width: usize,
}

/// The result of word-wrapping text at a given display width.
///
/// Provides the visual lines for rendering and a mapping from source char
/// index to (row, col) for cursor placement.
#[derive(Debug)]
pub(crate) struct WrappedLayout {
    pub(crate) lines: Vec<VisualLine>,
    /// `positions[i]` = (visual_row, visual_col) where char index `i` sits.
    /// `positions[text.chars().count()]` = position after the last char. Both
    /// are cells of rows in `lines`: a position past the last cell of a full
    /// row is at column 0 of the row below, never on the full row's last cell.
    positions: Vec<(usize, usize)>,
}

impl WrappedLayout {
    /// Total visual rows — at least 1 for an empty buffer, and one more for a
    /// cursor standing past the last cell of a full last row.
    pub(crate) fn row_count(&self) -> usize {
        self.lines.len().max(1)
    }

    /// Visual position `(row, col)` for the cursor at `cursor` (a char index
    /// in `0..=text.chars().count()`).
    pub(crate) fn cursor_pos(&self, cursor: usize) -> (usize, usize) {
        self.positions.get(cursor).copied().unwrap_or((0, 0))
    }
}

/// Start a new, empty visual line and return its index.
fn push_empty_line(lines: &mut Vec<VisualLine>) -> usize {
    lines.push(VisualLine {
        chars: vec![],
        width: 0,
    });
    lines.len() - 1
}

/// Append the whole `run` (starting at source index `run_start`) to visual
/// line `line`, recording each char's position.
fn place_run(
    lines: &mut [VisualLine],
    positions: &mut [(usize, usize)],
    line: usize,
    run: &[char],
    run_start: usize,
) {
    let mut col = lines[line].width;
    for (j, &c) in run.iter().enumerate() {
        positions[run_start + j] = (line, col);
        lines[line].chars.push(c);
        col += char_width(c);
    }
    lines[line].width = col;
}

/// Word-wrap `text` at `width` display columns.
///
/// Wrapping rules (in order):
///
/// 1. **Word wrap** — when a word (contiguous non-whitespace) does not fit
///    on the current visual line but would fit on an empty line, start a new
///    line and place it there. Whitespace remains at the end of the previous
///    line when it fits; whitespace that crosses the edge is omitted visually
///    but remains unchanged in the editable buffer.
///
/// 2. **Hard wrap** — words longer than `width` are split character-by-
///    character across multiple lines, as in the original hard-wrap.
///
/// 3. **Explicit newlines** (`\n`) always force a line break.
///
/// 4. **Unicode width** — wide glyphs (CJK, emoji, width 2) and zero-width
///    combining marks are accounted for identically to `char_width`.
///
/// 5. **The cursor row** — a position past the last cell of a row that fills
///    `width` is at column 0 of the row below (the row the layout adds when
///    the text ends there), so the box can grow for it and scroll it in.
pub(crate) fn compute_wrapped_layout(text: &str, width: usize) -> WrappedLayout {
    let w = width.max(1);
    let src: Vec<char> = text.chars().collect();
    let n = src.len();

    let mut lines: Vec<VisualLine> = vec![VisualLine {
        chars: vec![],
        width: 0,
    }];
    let mut positions = vec![(0usize, 0usize); n + 1];

    let mut i = 0; // byte-iteration equivalent via src index
    while i < n {
        if src[i] == '\n' {
            // Record position for this newline char.
            positions[i] = (lines.len() - 1, lines[lines.len() - 1].width);
            push_empty_line(&mut lines);
            i += 1;
            continue;
        }

        // Collect a homogeneous run: word (non-whitespace) or whitespace.
        let run_start = i;
        let is_word = !src[i].is_whitespace();
        while i < n && src[i] != '\n' && is_word == !src[i].is_whitespace() {
            i += 1;
        }
        let run: Vec<char> = src[run_start..i].to_vec();
        let run_width: usize = run.iter().map(|&c| char_width(c)).sum();

        if is_word {
            let cur = lines.len() - 1;
            if lines[cur].width + run_width <= w {
                // Fits on the current line.
                place_run(&mut lines, &mut positions, cur, &run, run_start);
            } else if run_width <= w {
                // Fits on an empty line — wrap the whole word there.
                let fresh = push_empty_line(&mut lines);
                place_run(&mut lines, &mut positions, fresh, &run, run_start);
            } else {
                // Word is wider than a whole row — hard-break it.
                let mut cur = lines.len() - 1;
                let mut col = lines[cur].width;
                for (j, &c) in run.iter().enumerate() {
                    let cw = char_width(c);
                    if cw > 0 && col + cw > w {
                        cur = push_empty_line(&mut lines);
                        col = 0;
                    }
                    positions[run_start + j] = (cur, col);
                    lines[cur].chars.push(c);
                    if cw > 0 {
                        col += cw;
                    }
                }
                lines[cur].width = col;
            }
        } else {
            // Keep whitespace that fits. A run crossing the edge is a soft-wrap
            // boundary: omit it visually while retaining it in the buffer.
            let cur = lines.len() - 1;
            if lines[cur].width + run_width <= w {
                place_run(&mut lines, &mut positions, cur, &run, run_start);
            } else {
                let end = (cur, lines[cur].width);
                for j in 0..run.len() {
                    positions[run_start + j] = end;
                }
            }
        }
    }

    // Position after the very last char. A text ending on a row it fills
    // exactly has no cell left in that row for the cursor: the layout gives it
    // one below, so the box can grow for it and scroll it into view.
    let last = lines.len() - 1;
    if lines[last].width >= w {
        positions[n] = (push_empty_line(&mut lines), 0);
    } else {
        positions[n] = (last, lines[last].width);
    }

    // A position on the last column of a full row is at column 0 of the row
    // below, not in the row: what the wrap dropped there (the whitespace that
    // crossed the edge, an explicit newline ending a full row) sits past the
    // row's last cell. A zero-width mark is the exception — it rides on the
    // cell before it rather than taking one of its own.
    for (i, pos) in positions.iter_mut().enumerate().take(n) {
        if pos.1 < w {
            continue;
        }
        if src[i] != '\n' && char_width(src[i]) == 0 {
            pos.1 = w - 1;
        } else {
            *pos = (pos.0 + 1, 0);
        }
    }

    WrappedLayout { lines, positions }
}

/// The cursor's column inside the wrapped segment it sits in — through the
/// same tab-stop and wide-glyph accounting `BufferView` paints with — in
/// display cells.
fn cursor_segment_cell(
    line: &str,
    segments: &[(usize, usize)],
    col: usize,
    tab_width: usize,
) -> usize {
    let (start, _) = segments[hjkl_buffer::wrap::segment_for_col(segments, col)];
    let visual = |c| hjkl_buffer::char_col_to_visual_col(line, c, tab_width);
    visual(col) - visual(start)
}

/// The default discipline: hjkl's vim FSM.
pub struct VimEngine {
    editor: Editor<hjkl_buffer::View, HrdrHost>,
}

impl VimEngine {
    /// The engine on the machine's real clipboard.
    pub fn new() -> Self {
        Self::with_clipboard(Clipboard::new().ok())
    }

    /// The engine on `clipboard` rather than the machine's one — a test hands
    /// in its own empty mock so a run never touches the real clipboard.
    pub fn with_clipboard(clipboard: Option<Clipboard>) -> Self {
        // `vim_editor`, not `Editor::new`: the latter installs no discipline,
        // and the first key dispatched to it panics.
        let editor = hjkl_vim::vim_editor(
            hjkl_buffer::View::new(),
            HrdrHost::with_clipboard(clipboard),
            Options {
                shiftwidth: 4,
                ..Default::default()
            },
        );
        Self { editor }
    }
}

impl VimEngine {
    /// Publish the box's width to the host viewport, whole and less the
    /// line-number gutter, and return the gutter's width. Sizing and rendering
    /// both need it: how many rows a wrapped line takes depends on it.
    fn publish_width(&mut self, width: u16) -> u16 {
        let digits = self.editor.row_count().max(1).to_string().len() as u16;
        let gutter_width = digits + 1;
        let v = self.editor.host_mut().viewport_mut();
        v.width = width;
        v.text_width = width.saturating_sub(gutter_width);
        gutter_width
    }

    /// The cursor's column inside its wrapped segment, in display cells
    /// through the same tab-stop and wide-glyph accounting `BufferView` paints
    /// with, and whether that column lies past the row's cells. Such a cell —
    /// an Insert-mode cursor just after a row that fills the text width — has
    /// no place in the row, so the cursor is drawn at column 0 of the row
    /// below, as the plain engine's layout gives it one there. `None` while the
    /// cursor is not on a wrapped row (wrap off, or no text width yet).
    fn cursor_cell(&self, viewport: &hjkl_engine::types::Viewport) -> Option<(usize, bool)> {
        if matches!(viewport.wrap, hjkl_buffer::Wrap::None) || viewport.text_width == 0 {
            return None;
        }
        let row_cells = usize::from(viewport.text_width);
        let (row, col) = self.editor.cursor();
        let line = self.editor.line(row).unwrap_or_default();
        let segments = hjkl_buffer::wrap_segments(&line, viewport.text_width, viewport.wrap);
        let dx = cursor_segment_cell(&line, &segments, col, viewport.effective_tab_width());
        // Column `row_cells` is the first cell past the row's last, so it is
        // the row below that holds the cursor.
        Some((dx, dx >= row_cells))
    }

    /// Leave Visual mode or drop a half-typed chord, before the text it was begun
    /// in is replaced: the next key would act on the new text. Twice, for a chord
    /// inside Visual mode.
    fn leave_half_entered(&mut self) {
        for _ in 0..2 {
            if !self.is_insert() && !self.is_idle() {
                self.feed_key(EditorKey {
                    key: EditorKeyCode::Esc,
                    ctrl: false,
                    alt: false,
                    shift: false,
                });
            }
        }
    }

    /// Put the cursor at the end of the text: behind the last character in Insert
    /// mode, on it in the others. hjkl leaves it where it was in the text before.
    fn cursor_to_end(&mut self) {
        let row = self.editor.row_count().saturating_sub(1);
        let chars = self.editor.line(row).map_or(0, |line| line.chars().count());
        let col = if self.is_insert() {
            chars
        } else {
            chars.saturating_sub(1)
        };
        self.editor.jump_cursor(row, col);
    }
}

impl Default for VimEngine {
    fn default() -> Self {
        Self::new()
    }
}

/// Project hjkl's FSM-agnostic [`CoarseMode`] to a status label. Any future
/// discipline supplies its own projection through the same seam.
fn coarse_label(mode: CoarseMode) -> &'static str {
    match mode {
        CoarseMode::Normal => "NORMAL",
        CoarseMode::Insert => "INSERT",
        CoarseMode::Select => "SELECT",
        CoarseMode::SelectLine => "S-LINE",
        CoarseMode::SelectBlock => "S-BLOCK",
    }
}

impl EditorEngine for VimEngine {
    fn feed_key(&mut self, key: EditorKey) {
        // Release filtering happens in the frontend's key conversion
        // ([`key_from_crossterm`]) — engines only ever see presses.
        hjkl_vim::dispatch_input(&mut self.editor, key);
        self.editor.host_mut().flush_clipboard();
    }

    fn content(&self) -> String {
        // hjkl ends the text as a file ends, with a newline that is in no row.
        let mut text = self.editor.content();
        debug_assert!(text.ends_with('\n'));
        if text.ends_with('\n') {
            text.pop();
        }
        text
    }

    fn set_content(&mut self, text: &str) {
        self.leave_half_entered();
        self.editor.set_content(text);
        self.cursor_to_end();
    }

    fn replace_content(&mut self, text: &str) {
        self.leave_half_entered();
        // The same text would be an undo step that does nothing.
        if self.content() != text {
            self.editor.set_content_undoable(text);
        }
        self.cursor_to_end();
    }

    fn take_notice(&mut self) -> Option<&'static str> {
        self.editor.host_mut().take_clipboard_notice()
    }

    fn mode_label(&self) -> &'static str {
        coarse_label(self.editor.coarse_mode())
    }

    fn chars_after_cursor(&self) -> usize {
        let (row, col) = self.editor.cursor();
        let chars = |row| self.editor.line(row).map_or(0, |line| line.chars().count());
        let below: usize = (row + 1..self.editor.row_count())
            .map(|row| chars(row) + 1)
            .sum();
        chars(row).saturating_sub(col) + below
    }

    fn is_insert(&self) -> bool {
        matches!(self.editor.coarse_mode(), CoarseMode::Insert)
    }

    /// Normal mode with no chord in flight. `coarse_mode` alone reads Normal
    /// while a `/pattern`, an operator (`d`) or a count is still being typed —
    /// which is exactly when Enter and Esc belong to vim. A register prefix
    /// (`"a`) is not counted: hjkl keeps it across Esc until the next operator
    /// consumes it, so counting it would leave Enter dead after a cancelled one.
    fn is_idle(&self) -> bool {
        let chord_in_flight = self
            .editor
            .discipline()
            .as_any()
            .downcast_ref::<hjkl_vim::vim::VimState>()
            .is_some_and(|vim| vim.pending != Default::default() || vim.count != 0);
        matches!(self.editor.coarse_mode(), CoarseMode::Normal)
            && self.editor.search_prompt_state().is_none()
            && !chord_in_flight
    }

    fn wants_submit(&self, key: &EditorKey) -> bool {
        // Vim convention: Enter in Normal mode sends; in Insert it's a newline,
        // and mid-chord it finishes the chord (`/pattern<CR>`).
        key.key == EditorKeyCode::Enter && !key.ctrl && !key.alt && !key.shift && self.is_idle()
    }

    fn paste(&mut self, text: &str) {
        // The trait default feeds chars as key events, which outside Insert
        // mode would *execute* the pasted text as vim commands (`d`, `x`, `:`…).
        // Insert directly into the buffer instead; in Insert mode the default
        // is fine (and keeps the cursor trailing the paste).
        if self.is_insert() {
            paste_as_keys(self, text);
        } else {
            self.editor.insert_str(&text.replace('\r', ""));
        }
    }

    fn keybind_hint(&self) -> &'static str {
        "Esc=normal · Enter(normal)=send · Ctrl+Enter=send queued now · Ctrl+G=$EDITOR · \
         Ctrl+C×2=quit"
    }

    /// The screen rows the buffer wraps to at `width`, counted by the engine, plus
    /// the row an open search prompt draws below them, so `/`
    /// does not hide the text.
    fn desired_rows(&mut self, width: u16, max: u16) -> u16 {
        self.publish_width(width);
        let last = self.editor.row_count().saturating_sub(1);
        let viewport = *self.editor.host().viewport();
        let rows = self.editor.buffer().screen_rows_between(&viewport, 0, last);
        // A cursor past the last cell of a full row is drawn on the row below;
        // when it stands on the last line, no buffer row is there for it, so
        // the box asks for one.
        let (cur_row, _) = self.editor.cursor();
        let virtual_row = usize::from(
            cur_row >= last && self.cursor_cell(&viewport).is_some_and(|(_, past)| past),
        );
        let lines =
            rows.max(1) + usize::from(self.editor.search_prompt_state().is_some()) + virtual_row;
        lines.clamp(1, max as usize) as u16
    }
}

impl TuiRender for VimEngine {
    fn render(&mut self, frame: &mut Frame, area: Rect) {
        let gutter_width = self.publish_width(area.width);
        // The cursor's wrapped-segment cell, worked out before the mutable
        // render borrow; a column past the row's last cell is drawn at column
        // 0 of the row below (see `cursor_cell`).
        let segment_cell = self.cursor_cell(self.editor.host().viewport());
        let editor = &mut self.editor;

        // An open `/` or `?` prompt takes the bottom row, as vim's command line
        // does — or the only row, when the box has one.
        let prompt = editor
            .search_prompt_state()
            .map(|p| (if p.forward { '/' } else { '?' }, p.text.clone(), p.cursor));
        let (area, prompt_row) = match prompt {
            Some(_) if area.height > 1 => (
                Rect {
                    height: area.height - 1,
                    ..area
                },
                Some(Rect {
                    y: area.y + area.height - 1,
                    height: 1,
                    ..area
                }),
            ),
            Some(_) => (Rect { height: 0, ..area }, Some(area)),
            None => (area, None),
        };

        // Publish the height too (renderer half of the host-owned-viewport
        // contract; the width went in above).
        editor.set_viewport_height(area.height);
        editor.host_mut().viewport_mut().height = area.height;

        // The cursor's cell, worked out before the immutable render borrows:
        // the screen row from the engine (wrap-aware) and the column within
        // its wrapped segment, on the row below when it lies past the row's
        // last cell.
        let viewport = *editor.host().viewport();
        let cursor_cell = editor
            .buffer()
            .cursor_screen_row(&viewport)
            .zip(segment_cell)
            .map(|(dy, (dx, past))| if past { (0, dy + 1) } else { (dx, dy) });

        // No syntax integration: spans are empty, so the resolver is never
        // exercised — return a default style.
        let resolver = |_id: u32| Style::default();
        // Matches light up while the prompt is open (vim's incsearch), not
        // after: with no `:noh` to clear it, a highlight that outlived the
        // search would sit on every later draft.
        let search_pattern = prompt_row.and(editor.search_state().pattern.as_ref());
        let selection = editor.buffer_selection();
        let gutter = Gutter {
            width: gutter_width,
            ..Default::default()
        };

        let view = BufferView {
            buffer: editor.buffer(),
            viewport: editor.host().viewport(),
            selection,
            resolver: &resolver,
            cursor_line_bg: Style::default(),
            cursor_line_row: None,
            fold_line_bg: Style::default(),
            folds_override: None,
            cursor_column_bg: Style::default(),
            cursor_column: None,
            selection_bg: Style::default().bg(Color::Blue),
            cursor_style: Style::default(),
            gutter: Some(gutter),
            search_bg: Style::default().bg(Color::Yellow).fg(Color::Black),
            search_ranges: None,
            signs: &[],
            conceals: &[],
            spans: editor.buffer_spans(),
            search_pattern,
            background: Style::default(),
            non_text_style: Style::default(),
            show_eob: true,
            diag_overlays: &[],
            colorcolumn_cols: &[],
            colorcolumn_style: Style::default(),
            listchars: None,
            indent_guides_enabled: false,
            indent_guide_char: '│',
            indent_guide_shiftwidth: 4,
            indent_guide_fg: Color::DarkGray,
            indent_guide_active_fg: Color::Gray,
            indent_guide_active_col: None,
            eol_hints: &[],
            blame_plan: None,
            diff_filler: None,
        };
        // hjkl scrolls by whole buffer lines, so a single line wrapped taller
        // than the box can leave the cursor's row below it. Then draw the
        // lines into a taller scratch buffer and show the window that ends on
        // the cursor's row.
        let skip = cursor_cell.map_or(0, |(_, dy)| {
            dy.saturating_sub(usize::from(area.height).saturating_sub(1))
        });
        if skip == 0 {
            frame.render_widget(view, area);
        } else {
            let tall = Rect {
                x: 0,
                y: 0,
                width: area.width,
                height: area.height + skip as u16,
            };
            let mut scratch = ratatui::buffer::Buffer::empty(tall);
            ratatui::widgets::Widget::render(view, tall, &mut scratch);
            let out = frame.buffer_mut();
            for y in 0..area.height {
                for x in 0..area.width {
                    out[(area.x + x, area.y + y)] = scratch[(x, y + skip as u16)].clone();
                }
            }
        }

        if let (Some((sigil, text, cursor)), Some(row)) = (prompt, prompt_row) {
            let before: usize = text.chars().take(cursor).map(char_width).sum();
            frame.render_widget(
                ratatui::widgets::Paragraph::new(format!("{sigil}{text}")),
                row,
            );
            let x = row.x + 1 + before as u16;
            if x < row.x + row.width {
                frame.set_cursor_position((x, row.y));
            }
            return;
        }

        // Place the terminal cursor (viewport- and gutter-aware).
        if let Some((dx, dy)) = cursor_cell {
            let sx = area.x + gutter_width + dx as u16;
            let sy = area.y + (dy - skip) as u16;
            if sx < area.x + area.width && sy < area.y + area.height {
                frame.set_cursor_position((sx, sy));
            }
        }
    }
}

#[cfg(test)]
mod wrap_tests {
    use super::*;

    /// Row count for `text` at `width` — the tests' entry point into the wrap
    /// algorithm, now that the production callers go through the engine's
    /// layout memo.
    fn rows(text: &str, width: u16) -> usize {
        compute_wrapped_layout(text, width.max(1) as usize).row_count()
    }

    // ------------------------------------------------------------------
    // Basic wrapping (applies to both hard-wrap and word-wrap)
    // ------------------------------------------------------------------

    /// Plain ASCII: ten chars fill a row exactly, eleven wrap to a second. A
    /// text that fills its last row exactly also gets the row the cursor stands
    /// on below it.
    #[test]
    fn ascii_wraps_at_the_column_boundary() {
        let layout = compute_wrapped_layout("01234567890", 10);
        assert_eq!(layout.row_count(), 2, "the eleventh char wraps");
        assert_eq!(
            layout.lines[0].chars.iter().collect::<String>(),
            "0123456789"
        );
        assert_eq!(layout.lines[1].chars.iter().collect::<String>(), "0");
        assert_eq!(rows("012345678", 10), 1, "nine chars and the cursor fit");
        assert_eq!(
            rows("0123456789", 10),
            2,
            "the cursor's row follows a full one"
        );
    }

    /// Wide glyphs (CJK, width 2) count as 2 columns each.
    #[test]
    fn wide_glyphs_count_as_two_columns() {
        let line: String = std::iter::repeat_n('国', 6).collect();
        assert_eq!(rows(&line, 10), 2);
    }

    /// A wide glyph that would straddle the boundary wraps whole.
    #[test]
    fn a_wide_glyph_does_not_split_across_the_boundary() {
        let line = format!("{}{}", "a".repeat(9), '国');
        assert_eq!(rows(&line, 10), 2);
    }

    /// Zero-width combining marks ride on the previous cell.
    #[test]
    fn zero_width_combining_marks_are_free() {
        // Eighteen chars in nine columns: no mark takes a cell of its own.
        let line: String = std::iter::repeat_n("e\u{0301}", 9).collect();
        assert_eq!(rows(&line, 10), 1);
        // Twenty chars in ten columns fit width 11, and fill width 10 exactly —
        // which ends the row, so the cursor takes the row below.
        let line: String = std::iter::repeat_n("e\u{0301}", 10).collect();
        assert_eq!(rows(&line, 11), 1);
        assert_eq!(rows(&line, 10), 2);
    }

    // ------------------------------------------------------------------
    // Word-wrap specific behavior
    // ------------------------------------------------------------------

    /// Ordinary word wrapping: avoid splitting a word that can move whole.
    #[test]
    fn word_wrap_does_not_split_words() {
        // "hello world" at width 7: "hello" (5) + ws (1) = 6 fits,
        // "world" (5) would make 11 > 7.  Word-wrap puts "world" on row 2.
        assert_eq!(rows("hello world", 7), 2);

        // At width 11 everything fits on one row. At exactly 11 the text fills
        // the row, so the cursor after it takes the row below.
        assert_eq!(rows("hello world", 12), 1);
        assert_eq!(rows("hello world", 11), 2);
    }

    /// A word longer than width is still hard-wrapped.
    #[test]
    fn overlong_word_is_hard_wrapped() {
        // "superlongword" at width 6: each chunk of 6 chars wraps.
        assert_eq!(rows("superlongword", 6), 3); // superl ongwor d
    }

    /// Word-wrap + explicit newlines interact correctly.
    #[test]
    fn explicit_newlines_force_breaks() {
        // Two short logical lines each fit their own row.
        assert_eq!(rows("ab\ncd", 10), 2);
        // Long first line wraps, second fits.
        assert_eq!(rows("hello world\nab", 7), 3);
    }

    /// Unicode width with word-wrap: wide chars in words.
    #[test]
    fn word_wrap_wide_glyph() {
        // "hello 世界 world" at width 11:
        // "hello " = 6 fits, "世界" (4 cols) + " world" (6) = overflow.
        // "世" alone is 2 cols; "世界" is 4 cols, fits on empty line.
        assert_eq!(rows("hello 世界 world", 11), 2);
    }

    /// Cursor position mapping at various char indices.
    #[test]
    fn cursor_positions_after_wrapping() {
        let layout = compute_wrapped_layout("hello world", 7);
        // Index 0 ('h') → row 0, col 0
        assert_eq!(layout.cursor_pos(0), (0, 0));
        // Index 5 (space) → row 0, col 5  (end of "hello")
        assert_eq!(layout.cursor_pos(5), (0, 5));
        // Index 6 ('w') → row 1, col 0  (start of wrapped "world")
        assert_eq!(layout.cursor_pos(6), (1, 0));
        // Index 11 (EOF) → row 1, col 5 (end of "world")
        assert_eq!(layout.cursor_pos(11), (1, 5));
    }

    /// Cursor at a soft-wrap boundary (the whitespace that triggers the wrap).
    #[test]
    fn cursor_at_wrap_boundary() {
        // "foo bar" at width 5: "foo" fits, space doesn't, word-wraps.
        let layout = compute_wrapped_layout("foo bar", 5);
        // 'foo' on row 0 (cols 0-2), space at (0,3), 'bar' on row 1 (cols 0-2)
        assert_eq!(layout.cursor_pos(3), (0, 3)); // space
        assert_eq!(layout.cursor_pos(4), (1, 0)); // 'b'
        assert_eq!(layout.cursor_pos(0), (0, 0)); // 'f'
        assert_eq!(layout.cursor_pos(7), (1, 3)); // EOF
    }

    /// A tab pushed past a full row is dropped as crossing-edge whitespace, so
    /// the cursor on it and the EOF cursor after it both land on the next row's
    /// first column rather than on the dropped tab's cell.
    #[test]
    fn cursor_after_a_tab_pushed_past_a_full_row() {
        let layout = compute_wrapped_layout("1234567890\t", 10);
        assert_eq!(layout.cursor_pos(10), (1, 0), "the tab crosses the edge");
        assert_eq!(layout.cursor_pos(11), (1, 0), "EOF after it");
    }

    /// The cursor at the end of a row that fills the width sits at column 0 of
    /// the row below — over nothing, not over the full row's last cell. Mid-text
    /// at a soft-wrap boundary and at the end of the text alike.
    #[test]
    fn a_full_row_puts_the_cursor_on_the_row_below() {
        // Ten chars fill width 10 exactly; the cursor after them is on row 1.
        let layout = compute_wrapped_layout("abcdefghij", 10);
        assert_eq!(layout.cursor_pos(9), (0, 9), "the last char is in the row");
        assert_eq!(
            layout.cursor_pos(10),
            (1, 0),
            "the cursor after it is on the row below"
        );
        assert_eq!(layout.row_count(), 2, "and the layout owns that row");

        // Mid-text: the space that crosses the edge of a full row is the soft
        // wrap boundary, and the cursor on it is on the row below too.
        let layout = compute_wrapped_layout("abcdefghij klm", 10);
        assert_eq!(
            layout.cursor_pos(10),
            (1, 0),
            "the dropped space is the wrap boundary"
        );
        assert_eq!(layout.cursor_pos(11), (1, 0), "as is the word after it");

        // A newline ending a full row leaves the cursor on the row below (the
        // one the newline starts), not on the full row's last cell.
        let layout = compute_wrapped_layout("abcdefghij\nx", 10);
        assert_eq!(layout.cursor_pos(10), (1, 0), "the newline ends row 0");
        assert_eq!(layout.cursor_pos(11), (1, 0), "'x' opens row 1");
    }

    /// A text that stops short of filling its last row ends there: no row is
    /// added below it.
    #[test]
    fn a_text_short_of_a_full_row_takes_no_row_of_its_own() {
        for (text, width) in [("012345678", 10), ("国国国国", 10), ("hello", 10)] {
            let layout = compute_wrapped_layout(text, width);
            assert_eq!(layout.row_count(), 1, "{text:?} at {width}");
            let (row, col) = layout.cursor_pos(text.chars().count());
            assert_eq!(row, 0, "{text:?} at {width}");
            assert!(col < width, "{text:?} at {width}: col {col}");
        }
    }

    /// Every position the layout reports is a cell of a row it owns: the
    /// renderer indexes rows and cells with what this hands it, and a zero-width
    /// mark riding on a full row's last cell stays on that cell.
    #[test]
    fn every_cursor_position_is_a_cell_of_a_row_the_layout_owns() {
        let combining: String = std::iter::repeat_n("e\u{0301}", 10).collect();
        for (text, width) in [
            ("", 10),
            ("0123456789", 10),
            ("abcdefghij klm", 10),
            ("abcdefghij\nx", 10),
            ("hello   world  ", 5),
            ("superlongword", 6),
            ("国国国国国国", 10),
            (&combining, 10),
            ("abcdefghij\u{0301}k", 10),
            ("a\n\nb", 1),
        ] {
            let layout = compute_wrapped_layout(text, width);
            for i in 0..=text.chars().count() {
                let (row, col) = layout.cursor_pos(i);
                assert!(
                    row < layout.row_count() && col < width,
                    "{text:?} at {width}, index {i}: ({row}, {col}) is outside \
                     {} rows of {width} cells",
                    layout.row_count()
                );
            }
        }
    }

    /// desired_rows computed by PlainEngine matches the rendered layout.
    #[test]
    fn desired_rows_matches_rendered_rows() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        use ratatui::layout::Rect;

        let mut e = PlainEngine::new();
        e.set_content("hello world again");

        let desired = e.desired_rows(7, 10);
        let layout = compute_wrapped_layout(&e.content(), 7);
        assert_eq!(
            desired as usize,
            layout.row_count(),
            "desired_rows must match layout row_count"
        );

        // Render to a terminal and verify the cursor lands where the layout
        // predicts.  After set_content, the cursor sits at the buffer end.
        let area = Rect::new(0, 0, 7, 10);
        let mut term = Terminal::new(TestBackend::new(7, 10)).unwrap();
        term.draw(|f| e.render(f, area)).unwrap();
        let content_len = e.content().chars().count();
        let (rv, cv) = layout.cursor_pos(content_len);
        assert_eq!(
            term.get_cursor_position().unwrap(),
            ratatui::layout::Position::new(cv as u16, rv as u16),
            "terminal cursor must match layout cursor_pos at EOF"
        );
    }

    /// Word-wrap drops whitespace at break boundaries but never modifies the
    /// original buffer content.
    #[test]
    fn content_is_unchanged_by_wrapping() {
        let text = "hello   world  ";
        // At width 6 neither row of text fills the width, so the cursor takes
        // no row of its own below them.
        let layout = compute_wrapped_layout(text, 6);
        // Two visual rows: "hello" and "world"; the spaces between are dropped
        // from display but the source string is never touched.
        assert_eq!(layout.row_count(), 2);
        assert_eq!(text, "hello   world  ", "source text is untouched");
        assert_eq!(layout.lines[0].chars.iter().collect::<String>(), "hello");
        assert_eq!(layout.lines[1].chars.iter().collect::<String>(), "world");
    }

    /// Empty text produces 1 row.
    #[test]
    fn empty_text() {
        assert_eq!(rows("", 10), 1);
        let layout = compute_wrapped_layout("", 10);
        assert_eq!(layout.row_count(), 1);
        assert_eq!(layout.cursor_pos(0), (0, 0));
    }

    /// Text that is only newlines.
    #[test]
    fn only_newlines() {
        assert_eq!(rows("\n", 10), 2);
        assert_eq!(rows("\n\n", 10), 3);
    }

    // ── sanitize_for_terminal ──────────────────────────────────────────────

    /// Control characters (ESC above all) are replaced with a single visible
    /// cell, so a hostile file/tool/`!command` output can never reach the
    /// terminal as a live escape sequence. Layout controls survive; clean text
    /// is returned as a fresh String unchanged.
    #[test]
    fn control_chars_are_replaced_with_a_single_cell() {
        // ESC + a screen-clearing CSI sequence: the whole attack. Only the ESC
        // bytes are controls; the `[2J`/`[H` bodies are printable and stay as
        // readable (inert) text.
        assert_eq!(
            sanitize_for_terminal("\x1b[2J\x1b[H"),
            "·[2J·[H",
            "every ESC becomes one visible cell, the rest stays readable"
        );
        // Bell, tab (kept — the TUI expands it), newline (kept), DEL.
        assert_eq!(sanitize_for_terminal("a\x07b"), "a·b");
        assert_eq!(sanitize_for_terminal("a\tb"), "a\tb");
        assert_eq!(sanitize_for_terminal("a\nb"), "a\nb");
        assert_eq!(sanitize_for_terminal("a\x7fb"), "a·b");
        // C1 controls too (0x80–0x9F as UTF-8), not just C0.
        assert_eq!(sanitize_for_terminal("a\u{0085}b"), "a·b");
        // Clean text passes through byte-for-byte.
        assert_eq!(sanitize_for_terminal("plain text"), "plain text");
        // Every replacement is exactly one cell wide, so the editor's cursor
        // and wrap math (computed over the original chars) stay exact.
        for c in sanitize_for_terminal("\x1b\x07\x00").chars() {
            assert_eq!(char_width(c), 1, "{c:?} must render as one cell");
        }
    }
}

#[cfg(test)]
mod vim_tests {
    use super::*;

    fn key(code: EditorKeyCode) -> EditorKey {
        EditorKey {
            key: code,
            ctrl: false,
            alt: false,
            shift: false,
        }
    }
    fn type_keys(e: &mut VimEngine, keys: &str) {
        for c in keys.chars() {
            e.feed_key(key(EditorKeyCode::Char(c)));
        }
    }

    /// A mock clipboard and the handle that sees its writes — taken before the
    /// backend is boxed, so a test can assert what reached it.
    fn mock_clipboard() -> (Clipboard, hjkl_clipboard::backend::mock::MockHandle) {
        let mock = hjkl_clipboard::backend::mock::MockBackend::new(
            hjkl_clipboard::BackendKind::Mock,
            hjkl_clipboard::Capabilities::all(),
        );
        let handle = mock.handle();
        (Clipboard::with_backend(Box::new(mock)), handle)
    }

    /// A test engine on its own empty mock clipboard — never the machine's
    /// real one, which every test reaching `VimEngine::new()` would open.
    fn test_engine() -> VimEngine {
        VimEngine::with_clipboard(Some(mock_clipboard().0))
    }

    /// `with_clipboard` wires the engine to the clipboard it is given: a yank
    /// lands in that mock's `set_calls`, and no other engine sees it.
    #[test]
    fn with_clipboard_uses_the_clipboard_it_is_given() {
        let (clipboard, handle) = mock_clipboard();
        let mut e = VimEngine::with_clipboard(Some(clipboard));
        let (other_clipboard, other_handle) = mock_clipboard();
        let mut other = VimEngine::with_clipboard(Some(other_clipboard));

        // The second engine works too, but never yanks: its clipboard stays empty.
        type_keys(&mut other, "ibaz");
        type_keys(&mut e, "ifoo bar");
        e.feed_key(key(EditorKeyCode::Esc));
        type_keys(&mut e, "0yiw");

        let calls = handle.set_calls();
        assert_eq!(calls.len(), 1, "one yank, one write");
        assert_eq!(calls[0].bytes, b"foo");
        assert!(
            other_handle.set_calls().is_empty(),
            "the yank reached only the clipboard the engine was given"
        );
    }

    /// Keys reach hjkl's vim FSM: insert, leave insert, then an operator. An
    /// engine built without the vim discipline panics on the first key, while
    /// still reporting NORMAL — which is all a mode-label check can see.
    #[test]
    fn keys_drive_the_vim_fsm() {
        let mut e = test_engine();
        type_keys(&mut e, "ihi");
        assert!(e.is_insert());
        e.feed_key(key(EditorKeyCode::Esc));
        assert_eq!(e.mode_label(), "NORMAL");
        assert_eq!(e.content().trim_end_matches('\n'), "hi");
        type_keys(&mut e, "0x");
        assert_eq!(e.content().trim_end_matches('\n'), "i");
    }

    /// Enter and Esc belong to vim while a chord is half-typed: a search
    /// prompt, a pending operator, a count. Only plain Normal is idle, and only
    /// there does Enter submit.
    #[test]
    fn a_half_typed_chord_is_not_idle() {
        let enter = key(EditorKeyCode::Enter);
        let mut e = test_engine();
        type_keys(&mut e, "ifoo bar");
        assert!(!e.is_idle(), "Insert is not idle");
        e.feed_key(key(EditorKeyCode::Esc));
        assert!(e.is_idle() && e.wants_submit(&enter));

        type_keys(&mut e, "0/ba");
        assert!(!e.is_idle() && !e.wants_submit(&enter), "a search prompt");
        e.feed_key(enter);
        assert!(e.is_idle(), "Enter finished the search");
        assert_eq!(e.content().trim_end_matches('\n'), "foo bar");

        for chord in ["d", "3"] {
            type_keys(&mut e, chord);
            assert!(!e.is_idle() && !e.wants_submit(&enter), "after {chord:?}");
            e.feed_key(key(EditorKeyCode::Esc));
            assert!(e.is_idle(), "Esc dropped {chord:?}");
        }

        type_keys(&mut e, "v");
        assert!(!e.is_idle(), "Visual is not idle");
    }

    /// An open search prompt draws on its own row below the text, with the
    /// match highlighted and the cursor after the typed pattern; Enter closes
    /// it and the text has the box to itself again.
    #[test]
    fn a_search_prompt_draws_below_the_text() {
        use ratatui::{
            Terminal,
            backend::TestBackend,
        };
        let mut e = test_engine();
        type_keys(&mut e, "ifoo bar");
        e.feed_key(key(EditorKeyCode::Esc));
        type_keys(&mut e, "0/ba");
        assert_eq!(e.desired_rows(20, 5), 2, "a row for the prompt");

        let mut terminal = Terminal::new(TestBackend::new(20, 2)).unwrap();
        terminal.draw(|f| e.render(f, f.area())).unwrap();
        let buffer = terminal.backend().buffer().clone();
        let row = |y: u16| -> String {
            (0..20)
                .map(|x| buffer[(x, y)].symbol().to_string())
                .collect()
        };
        assert!(row(0).contains("foo bar"), "{:?}", row(0));
        assert_eq!(row(1).trim_end(), "/ba");
        let b = row(0).find('b').unwrap() as u16;
        assert_eq!(buffer[(b, 0)].bg, Color::Yellow, "the match is lit");
        assert_eq!(terminal.get_cursor_position().unwrap(), (3, 1).into());

        e.feed_key(key(EditorKeyCode::Enter));
        assert_eq!(e.desired_rows(20, 5), 1);
        terminal.draw(|f| e.render(f, f.area())).unwrap();
        let buffer = terminal.backend().buffer().clone();
        assert_ne!(
            buffer[(b, 0)].bg,
            Color::Yellow,
            "no highlight after the search"
        );
    }

    /// A line wider than the box wraps onto more rows instead of scrolling
    /// sideways, the box asks for them, and the cursor lands on its cell in the
    /// wrapped row — counted in display cells, so after a wide glyph too.
    #[test]
    fn a_long_line_wraps_and_the_cursor_follows() {
        use ratatui::{
            Terminal,
            backend::TestBackend,
        };
        let mut e = test_engine();
        // Gutter "1 " leaves 8 text cells at width 10.
        type_keys(&mut e, "ione two three 国x");
        e.feed_key(key(EditorKeyCode::Esc));
        assert_eq!(e.desired_rows(10, 9), 3, "one line, three wrapped rows");

        let mut terminal = Terminal::new(TestBackend::new(10, 3)).unwrap();
        terminal.draw(|f| e.render(f, f.area())).unwrap();
        let buffer = terminal.backend().buffer().clone();
        let row = |y: u16| -> String {
            (0..10)
                .map(|x| buffer[(x, y)].symbol().to_string())
                .collect()
        };
        assert!(row(0).contains("one two"), "{:?}", row(0));
        assert!(row(1).contains("three"), "{:?}", row(1));
        // Esc left the cursor on the `x`: past the two-cell gutter and the
        // two-cell `国` that opens the third row.
        // A wide glyph's second cell holds a blank symbol, hence the strip.
        assert!(row(2).replace(' ', "").starts_with("国x"), "{:?}", row(2));
        assert_eq!(terminal.get_cursor_position().unwrap(), (2 + 2, 2).into());
    }

    /// In Insert mode the cursor stands behind the last character. A line that
    /// fills the text width exactly leaves no cell for it on its last row, so
    /// the cursor is drawn on the row below — the shape the plain engine lays
    /// out — and the box asks for that row.
    #[test]
    fn a_line_filling_the_text_width_puts_the_cursor_on_the_row_below() {
        use ratatui::{
            Terminal,
            backend::TestBackend,
            layout::Position,
        };

        // Gutter "1 " leaves 8 text cells at width 10.
        for (typed, rows, cursor) in [
            ("12345678", 2, Position::new(2, 1)),
            ("1234567890123456", 3, Position::new(2, 2)),
        ] {
            let mut e = test_engine();
            type_keys(&mut e, &format!("i{typed}"));
            assert!(e.is_insert());
            assert_eq!(e.desired_rows(10, 9), rows, "{typed}");
            let mut terminal = Terminal::new(TestBackend::new(10, rows)).unwrap();
            terminal.draw(|f| e.render(f, f.area())).unwrap();
            assert!(
                terminal.backend().cursor_visible(),
                "{typed}: the cursor must be shown"
            );
            assert_eq!(
                terminal.get_cursor_position().unwrap(),
                cursor,
                "{typed}: the cursor stands below the full row"
            );
        }
    }

    /// A line that stops short of the text width keeps the cursor on its own
    /// row, one cell past the last character.
    #[test]
    fn a_line_short_of_the_text_width_keeps_the_cursor_on_its_row() {
        use ratatui::{
            Terminal,
            backend::TestBackend,
            layout::Position,
        };

        // Gutter "1 " leaves 8 text cells at width 10.
        for (typed, rows, cursor) in [
            ("1234567", 1, Position::new(9, 0)),
            ("123456789012345", 2, Position::new(9, 1)),
        ] {
            let mut e = test_engine();
            type_keys(&mut e, &format!("i{typed}"));
            assert!(e.is_insert());
            assert_eq!(e.desired_rows(10, 9), rows, "{typed}");
            let mut terminal = Terminal::new(TestBackend::new(10, rows)).unwrap();
            terminal.draw(|f| e.render(f, f.area())).unwrap();
            assert!(
                terminal.backend().cursor_visible(),
                "{typed}: the cursor must be shown"
            );
            assert_eq!(
                terminal.get_cursor_position().unwrap(),
                cursor,
                "{typed} must keep its cursor on the row"
            );
        }
    }

    /// Normal mode keeps its cursor on the character it sits on: a full line
    /// pins it to the row's last cell, not the row below.
    #[test]
    fn the_normal_mode_cursor_stays_on_a_full_line() {
        use ratatui::{
            Terminal,
            backend::TestBackend,
            layout::Position,
        };

        // Gutter "1 " leaves 8 text cells at width 10.
        for (typed, rows, cursor) in [
            ("12345678", 1, Position::new(9, 0)),
            ("1234567890123456", 2, Position::new(9, 1)),
        ] {
            let mut e = test_engine();
            type_keys(&mut e, &format!("i{typed}"));
            e.feed_key(key(EditorKeyCode::Esc));
            assert!(!e.is_insert());
            assert_eq!(e.desired_rows(10, 9), rows, "{typed}");
            let mut terminal = Terminal::new(TestBackend::new(10, rows)).unwrap();
            terminal.draw(|f| e.render(f, f.area())).unwrap();
            assert_eq!(
                terminal.get_cursor_position().unwrap(),
                cursor,
                "{typed}: normal mode stays on the last character"
            );
        }
    }

    /// `desired_rows` counts the virtual row the cursor takes below a full
    /// last line; below a full line that has another line after it, the next
    /// line's row is already there.
    #[test]
    fn the_box_grows_only_for_a_cursor_row_below_the_last_line() {
        use ratatui::{
            Terminal,
            backend::TestBackend,
        };

        // Gutter "2 " leaves 8 text cells at width 10.
        let mut e = test_engine();
        type_keys(&mut e, "i12345678");
        e.feed_key(key(EditorKeyCode::Enter));
        type_keys(&mut e, "ab");
        e.feed_key(key(EditorKeyCode::Esc));
        type_keys(&mut e, "ggA");
        assert!(e.is_insert());
        assert_eq!(e.desired_rows(10, 9), 2, "the next line owns the row below");
        let mut terminal = Terminal::new(TestBackend::new(10, 2)).unwrap();
        terminal.draw(|f| e.render(f, f.area())).unwrap();
        assert_eq!(
            terminal.get_cursor_position().unwrap(),
            (2, 1).into(),
            "the cursor stands at the start of the next line's row"
        );
        let buffer = terminal.backend().buffer().clone();
        assert_eq!(
            buffer[(2, 1)].symbol(),
            "a",
            "the next line stays on its row"
        );

        // The same line with nothing below it: the box grows for the cursor's row.
        let mut e = test_engine();
        type_keys(&mut e, "i12345678");
        assert_eq!(
            e.desired_rows(10, 9),
            2,
            "one row of text, one for the cursor"
        );
        let mut terminal = Terminal::new(TestBackend::new(10, 2)).unwrap();
        terminal.draw(|f| e.render(f, f.area())).unwrap();
        assert_eq!(terminal.get_cursor_position().unwrap(), (2, 1).into());
        let buffer = terminal.backend().buffer().clone();
        let row0: String = (0..10)
            .map(|x| buffer[(x, 0)].symbol().to_string())
            .collect();
        assert!(row0.contains("12345678"), "{row0:?}");
    }

    /// A draft that wraps to more rows than the box shows scrolls so the
    /// cursor's wrapped row stays in view, and the cursor sits on its glyph.
    #[test]
    fn a_draft_taller_than_the_box_keeps_the_cursor_in_view() {
        use ratatui::{
            Terminal,
            backend::TestBackend,
        };
        let mut e = test_engine();
        type_keys(&mut e, "iaaaa bbbb cccc dddd eeee ffff x");
        e.feed_key(key(EditorKeyCode::Esc));
        assert!(e.desired_rows(10, 99) > 3, "taller than the box below");

        let mut terminal = Terminal::new(TestBackend::new(10, 3)).unwrap();
        terminal.draw(|f| e.render(f, f.area())).unwrap();
        let at = terminal.get_cursor_position().unwrap();
        let buffer = terminal.backend().buffer().clone();
        assert!(at.y < 3, "{at:?}");
        assert_eq!(buffer[(at.x, at.y)].symbol(), "x", "{at:?}");
    }

    /// The cursor after a tab sits on the glyph the tab precedes: the cell
    /// count the cursor math uses matches how the line is drawn. Typing Tab
    /// inserts spaces (expandtab), so the tab arrives the way a real one does
    /// — as text put in the box (a paste, a recall, `$EDITOR`).
    #[test]
    fn the_cursor_after_a_tab_lands_on_its_glyph() {
        use ratatui::{
            Terminal,
            backend::TestBackend,
        };
        let mut e = test_engine();
        e.set_content("\tx");
        type_keys(&mut e, "$");
        assert!(e.content().contains('\t'), "{:?}", e.content());
        let mut terminal = Terminal::new(TestBackend::new(20, 2)).unwrap();
        terminal.draw(|f| e.render(f, f.area())).unwrap();
        let at = terminal.get_cursor_position().unwrap();
        let symbol = terminal.backend().buffer()[(at.x, at.y)]
            .symbol()
            .to_string();
        assert_eq!(symbol, "x", "{at:?}");
    }

    /// A `\t` is one cell in the wrap model, the painted row and the cursor
    /// math alike: a tab-bearing line (reachable through paste, recall or
    /// `$EDITOR`) wraps at the right edge like any other single cell, and the
    /// cursor stands on its own row instead of being pushed to the row below
    /// once an expanded tab reaches the text width. Typing Tab inserts spaces
    /// (expandtab), so the tab arrives the way a real one does — as text put
    /// in the box.
    #[test]
    fn a_tab_is_one_cell_in_the_wrap_model() {
        use ratatui::{
            Terminal,
            backend::TestBackend,
            layout::Position,
        };

        // Gutter "1 " leaves 8 text cells at width 10.
        for (text, insert, after, rows, cursor, glyph) in [
            // A tab mid-line: "ab\tcd" is five cells, so normal mode sits on
            // the `d` at column 4.
            ("ab\tcd", false, "", 1, Position::new(2 + 4, 0), "d"),
            // A tab at the start: "\tabc" is four cells, on `c` at column 3.
            ("\tabc", false, "", 1, Position::new(2 + 3, 0), "c"),
            // The normal-mode cursor on a tab's own cell: `h` from the end of
            // "a\tb\tc" lands on the second tab, one blank cell at column 3.
            ("a\tb\tc", false, "h", 1, Position::new(2 + 3, 0), " "),
            // A wide glyph beside the tab: three of them and the tab are seven
            // cells, so Insert behind them stays on row 0, one blank cell in.
            ("国国国\t", true, "", 1, Position::new(2 + 7, 0), " "),
            // Eight cells end exactly at the right edge: the normal-mode
            // cursor stays on the last glyph, on its own row.
            ("123456\t7", false, "", 1, Position::new(2 + 7, 0), "7"),
            // The same line in Insert mode: the cursor behind it has no cell
            // left on the row, so it takes the row below and the box grows
            // (the row the end-of-buffer marker `~` opens).
            ("123456\t7", true, "", 2, Position::new(2, 1), "~"),
            // A tab the wrap pushes onto the next row: eight cells fill row 0,
            // the tab opens row 1, and Insert stands right after it.
            ("12345678\t", true, "", 2, Position::new(2 + 1, 1), " "),
        ] {
            let mut e = test_engine();
            if insert {
                type_keys(&mut e, "i");
            }
            e.set_content(text);
            type_keys(&mut e, after);
            assert_eq!(e.is_insert(), insert, "{text:?}");
            assert_eq!(e.desired_rows(10, 9), rows, "{text:?} insert={insert}");
            let mut terminal = Terminal::new(TestBackend::new(10, rows)).unwrap();
            terminal.draw(|f| e.render(f, f.area())).unwrap();
            assert_eq!(
                terminal.get_cursor_position().unwrap(),
                cursor,
                "{text:?} insert={insert}"
            );
            let under = terminal.backend().buffer()[(cursor.x, cursor.y)]
                .symbol()
                .to_string();
            assert_eq!(under, glyph, "{text:?} insert={insert} at {cursor:?}");
        }
    }

    /// hjkl's own `content()` adds a newline that is in no row. Were it passed on,
    /// the text would grow by a line each time it is taken out and put back.
    #[test]
    fn content_is_the_text_that_was_put_in() {
        let mut e = test_engine();
        assert_eq!(e.content(), "", "an untouched buffer");
        for text in ["", "one", "two\nlines", "ends in a newline\n", "\n\n"] {
            e.set_content(text);
            assert_eq!(e.content(), text);
            e.replace_content(text);
            assert_eq!(e.content(), text);
        }
        e.set_content("");
        type_keys(&mut e, "ia");
        e.feed_key(key(EditorKeyCode::Enter));
        assert_eq!(e.content(), "a\n", "a typed newline stays");
    }

    /// Typing goes on after text that was put in, in Insert mode and after `a`.
    #[test]
    fn the_cursor_is_at_the_end_of_text_that_was_put_in() {
        for put in [VimEngine::set_content, VimEngine::replace_content] {
            let mut e = test_engine();
            type_keys(&mut e, "i/th");
            put(&mut e, "über\n/theme ");
            type_keys(&mut e, "x");
            assert_eq!(e.content(), "über\n/theme x", "in Insert mode");

            e.feed_key(key(EditorKeyCode::Esc));
            put(&mut e, "one\ntwo");
            type_keys(&mut e, "x");
            assert_eq!(e.content(), "one\ntw", "on the last character");
            type_keys(&mut e, "a!");
            assert_eq!(e.content(), "one\ntw!");
        }
    }

    /// A selection or an operator begun in the old text does not reach the new one.
    #[test]
    fn a_half_typed_chord_ends_when_the_text_is_replaced() {
        for put in [VimEngine::set_content, VimEngine::replace_content] {
            for (begun, next) in [("v", "d"), ("V", "d"), ("vi", "w"), ("d", "b"), ("3", "x")] {
                let mut e = test_engine();
                type_keys(&mut e, "iabc");
                e.feed_key(key(EditorKeyCode::Esc));
                type_keys(&mut e, "0");
                type_keys(&mut e, begun);
                assert!(!e.is_idle(), "{begun}");
                put(&mut e, "hello world");
                assert!(e.is_idle(), "after {begun}");
                type_keys(&mut e, next);
                let left = if next == "x" {
                    "hello worl"
                } else {
                    "hello world"
                };
                assert_eq!(e.content(), left, "{begun}, then {next}");
            }
        }
    }

    #[test]
    fn the_characters_behind_the_cursor_are_counted_across_lines() {
        let mut e = test_engine();
        assert_eq!(e.chars_after_cursor(), 0, "nothing typed");
        type_keys(&mut e, "ione");
        e.feed_key(key(EditorKeyCode::Enter));
        assert_eq!(e.chars_after_cursor(), 0, "on the new line");
        type_keys(&mut e, "é!");
        assert_eq!(e.chars_after_cursor(), 0);
        e.feed_key(key(EditorKeyCode::Left));
        e.feed_key(key(EditorKeyCode::Left));
        assert_eq!(e.chars_after_cursor(), 2, "characters, not bytes");
        e.feed_key(key(EditorKeyCode::Esc));
        type_keys(&mut e, "ggA");
        assert_eq!(e.chars_after_cursor(), 3, "the newline and line 2");
        e.feed_key(key(EditorKeyCode::Esc));
        type_keys(&mut e, "I");
        assert_eq!(e.chars_after_cursor(), e.content().chars().count());
    }

    /// A box that has grown for the text, and one that cannot, both show the cursor.
    #[test]
    fn text_that_was_put_in_is_drawn_up_to_its_end() {
        use ratatui::{
            Terminal,
            backend::TestBackend,
        };

        for rows in [3, 6] {
            let mut e = test_engine();
            let mut terminal = Terminal::new(TestBackend::new(20, 1)).unwrap();
            terminal.draw(|f| e.render(f, f.area())).unwrap();
            type_keys(&mut e, "i");
            e.set_content("a\nb\nc\nd\ne\nlast");
            assert_eq!(e.desired_rows(20, rows), rows);

            let mut terminal = Terminal::new(TestBackend::new(20, rows)).unwrap();
            terminal.draw(|f| e.render(f, f.area())).unwrap();
            let buffer = terminal.backend().buffer().clone();
            let row = |y| -> String {
                (0..20)
                    .map(|x| buffer[(x, y)].symbol().to_string())
                    .collect()
            };
            assert!(row(rows - 1).contains("last"), "{:?}", row(rows - 1));
            let at = terminal.get_cursor_position().unwrap();
            assert_eq!(at, (6, rows - 1).into(), "behind the last character");
        }
    }

    /// Text swapped in with `replace_content` is one undo step: `u` brings the
    /// draft back. `set_content` starts afresh, so there is nothing to undo.
    #[test]
    fn replaced_content_undoes_to_the_previous_draft() {
        let mut e = test_engine();
        type_keys(&mut e, "idraft");
        e.feed_key(key(EditorKeyCode::Esc));
        e.replace_content("recalled");
        type_keys(&mut e, "u");
        assert_eq!(e.content().trim_end_matches('\n'), "draft");

        e.replace_content("draft");
        e.replace_content("again");
        e.replace_content("again");
        type_keys(&mut e, "u");
        assert_eq!(e.content(), "draft", "the same text adds no step");

        e.set_content("fresh");
        type_keys(&mut e, "u");
        assert_eq!(e.content().trim_end_matches('\n'), "fresh");
    }
}

#[cfg(test)]
mod key_adapter_tests {
    use super::*;
    use crossterm::event::{
        KeyCode,
        KeyEvent,
        KeyEventKind,
        KeyModifiers,
    };

    /// The crossterm→ttyr adapter keeps every key the editor binds, folds
    /// Shift into the character meant, and drops releases.
    #[test]
    fn crossterm_events_map_to_the_engine_input() {
        let plain =
            key_from_crossterm(&KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE)).unwrap();
        assert_eq!(plain.key, EditorKeyCode::Char('a'));
        assert!(!plain.ctrl && !plain.alt && !plain.shift);

        let ctrl_w =
            key_from_crossterm(&KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL)).unwrap();
        assert_eq!(ctrl_w.key, EditorKeyCode::Char('w'));
        assert!(ctrl_w.ctrl);

        let shift_a =
            key_from_crossterm(&KeyEvent::new(KeyCode::Char('a'), KeyModifiers::SHIFT)).unwrap();
        assert_eq!(
            shift_a.key,
            EditorKeyCode::Char('A'),
            "Shift+a must arrive as the character meant"
        );

        for (code, expected) in [
            (KeyCode::Esc, EditorKeyCode::Esc),
            (KeyCode::Enter, EditorKeyCode::Enter),
            (KeyCode::Left, EditorKeyCode::Left),
            (KeyCode::Backspace, EditorKeyCode::Backspace),
            (KeyCode::Tab, EditorKeyCode::Tab),
        ] {
            let got = key_from_crossterm(&KeyEvent::new(code, KeyModifiers::NONE)).unwrap();
            assert_eq!(got.key, expected, "{code:?} must keep its identity");
        }

        let mut release = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE);
        release.kind = KeyEventKind::Release;
        assert!(
            key_from_crossterm(&release).is_none(),
            "releases must not reach the engine"
        );
    }
}
