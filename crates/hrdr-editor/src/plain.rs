//! `PlainEngine` — a simple, claude-style text input discipline.
//!
//! Always in "insert": typing inserts, `Enter` sends (handled by the host via
//! [`EditorEngine::wants_submit`]). Newlines come from `Shift+Enter` or a
//! trailing backslash before `Enter` (`\` + `Enter`). Readline-style cursor
//! keys: `Ctrl+A`/`Ctrl+E` line start/end, `Ctrl+W` delete word, `Ctrl+U` kill
//! to line start. Heavy edits go through `$EDITOR` (the host's `Ctrl+G`).
//!
//! This is a second [`EditorEngine`] discipline alongside [`crate::VimEngine`],
//! proving the FSM-agnostic seam: the TUI swaps engines without changing.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::Line;
use ratatui::widgets::Paragraph;

use crate::EditorEngine;
use crate::TAB_WIDTH_CELLS;

/// A plain UTF-8 text buffer with a char-index cursor.
#[derive(Default)]
pub struct PlainEngine {
    chars: Vec<char>,
    /// Cursor position as an index into `chars`, in `0..=chars.len()`.
    cursor: usize,
    /// Memoized wrap layout for the current content, keyed by width. The frame
    /// sizes the pane with [`EditorEngine::desired_rows`] and then renders it
    /// with the same width, so the two wrap computations would otherwise run
    /// per frame on identical input. Invalidated on every content mutation;
    /// cursor-only moves leave it valid.
    layout_cache: Option<(usize, crate::WrappedLayout)>,
}

impl PlainEngine {
    pub fn new() -> Self {
        Self::default()
    }

    /// The wrap layout for the current content at `width`, computing it once
    /// per (content, width) pair instead of once per caller.
    fn layout(&mut self, width: usize) -> &crate::WrappedLayout {
        if !matches!(&self.layout_cache, Some((w, _)) if *w == width) {
            self.layout_cache =
                Some((width, crate::compute_wrapped_layout(&self.content(), width)));
        }
        &self.layout_cache.as_ref().expect("just filled").1
    }

    /// Any content mutation invalidates the memoized layout.
    fn invalidate_layout(&mut self) {
        self.layout_cache = None;
    }

    fn insert(&mut self, c: char) {
        self.chars.insert(self.cursor, c);
        self.cursor += 1;
        self.invalidate_layout();
    }

    fn backspace(&mut self) {
        if self.cursor > 0 {
            self.cursor -= 1;
            self.chars.remove(self.cursor);
            self.invalidate_layout();
        }
    }

    fn delete(&mut self) {
        if self.cursor < self.chars.len() {
            self.chars.remove(self.cursor);
            self.invalidate_layout();
        }
    }

    fn left(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }

    fn right(&mut self) {
        if self.cursor < self.chars.len() {
            self.cursor += 1;
        }
    }

    fn line_start(&self) -> usize {
        let mut i = self.cursor;
        while i > 0 && self.chars[i - 1] != '\n' {
            i -= 1;
        }
        i
    }

    fn line_end(&self) -> usize {
        let mut i = self.cursor;
        while i < self.chars.len() && self.chars[i] != '\n' {
            i += 1;
        }
        i
    }

    fn home(&mut self) {
        self.cursor = self.line_start();
    }

    fn end(&mut self) {
        self.cursor = self.line_end();
    }

    fn up(&mut self) {
        let ls = self.line_start();
        if ls == 0 {
            self.cursor = 0;
            return;
        }
        let col = self.cursor - ls;
        let prev_end = ls - 1; // the '\n' terminating the previous line
        let mut prev_start = prev_end;
        while prev_start > 0 && self.chars[prev_start - 1] != '\n' {
            prev_start -= 1;
        }
        let prev_len = prev_end - prev_start;
        self.cursor = prev_start + col.min(prev_len);
    }

    fn down(&mut self) {
        let le = self.line_end();
        if le == self.chars.len() {
            self.cursor = self.chars.len();
            return;
        }
        let col = self.cursor - self.line_start();
        let next_start = le + 1;
        let mut next_end = next_start;
        while next_end < self.chars.len() && self.chars[next_end] != '\n' {
            next_end += 1;
        }
        let next_len = next_end - next_start;
        self.cursor = next_start + col.min(next_len);
    }

    fn delete_word(&mut self) {
        let mut start = self.cursor;
        while start > 0 && self.chars[start - 1].is_whitespace() {
            start -= 1;
        }
        while start > 0 && !self.chars[start - 1].is_whitespace() {
            start -= 1;
        }
        self.chars.drain(start..self.cursor);
        self.cursor = start;
        self.invalidate_layout();
    }

    fn kill_to_line_start(&mut self) {
        let start = self.line_start();
        self.chars.drain(start..self.cursor);
        self.cursor = start;
        self.invalidate_layout();
    }

    /// True when the char immediately before the cursor is a backslash — the
    /// "`\` + Enter = newline" escape.
    fn pending_backslash(&self) -> bool {
        self.cursor > 0 && self.chars[self.cursor - 1] == '\\'
    }
}

impl EditorEngine for PlainEngine {
    fn feed_key(&mut self, key: crate::EditorKey) {
        use crate::EditorKeyCode as K;
        match key.key {
            K::Char(c) if key.ctrl => match c {
                'a' => self.home(),
                'e' => self.end(),
                'w' => self.delete_word(),
                'u' => self.kill_to_line_start(),
                _ => {}
            },
            K::Char(c) => self.insert(c),
            K::Enter => {
                // Reached only when this Enter is NOT a submit (Shift+Enter, or
                // `\`+Enter). Strip the escape backslash if present.
                if self.pending_backslash() {
                    self.backspace();
                }
                self.insert('\n');
            }
            K::Backspace => self.backspace(),
            K::Delete => self.delete(),
            K::Left => self.left(),
            K::Right => self.right(),
            K::Up => self.up(),
            K::Down => self.down(),
            K::Home => self.home(),
            K::End => self.end(),
            _ => {}
        }
    }

    fn content(&self) -> String {
        self.chars.iter().collect()
    }

    fn set_content(&mut self, text: &str) {
        self.chars = text.chars().collect();
        self.cursor = self.chars.len();
        self.invalidate_layout();
    }

    fn mode_label(&self) -> &'static str {
        "TEXT"
    }

    fn chars_after_cursor(&self) -> usize {
        self.chars.len() - self.cursor
    }

    fn is_insert(&self) -> bool {
        true
    }

    fn wants_submit(&self, key: &crate::EditorKey) -> bool {
        // Enter sends — UNLESS it's a newline gesture: Shift+Enter (only on
        // terminals that report it), Alt+Enter (reported by far more
        // terminals), or a trailing backslash (`\`+Enter, works everywhere).
        // Ctrl+Enter is not a submit either: the host takes it as its own
        // "send the queued messages now" chord, once, at the app level.
        key.key == crate::EditorKeyCode::Enter
            && !key.ctrl
            && !key.shift
            && !key.alt
            && !self.pending_backslash()
    }

    fn keybind_hint(&self) -> &'static str {
        "Enter=send · Ctrl+Enter=send queued now · Alt/Shift+Enter or \\+Enter=newline · \
         Ctrl+G=$EDITOR · Ctrl+C×2=quit"
    }

    fn desired_rows(&mut self, width: u16, max: u16) -> u16 {
        self.layout(width.max(1) as usize)
            .row_count()
            .clamp(1, max as usize) as u16
    }

    fn paste(&mut self, text: &str) {
        // One splice instead of a per-char `Vec::insert`: a pasted block is
        // O(n) memmoves total rather than O(n²).
        let chars: Vec<char> = text.chars().filter(|&c| c != '\r').collect();
        let n = chars.len();
        self.chars.splice(self.cursor..self.cursor, chars);
        self.cursor += n;
        self.invalidate_layout();
    }
}

impl crate::TuiRender for PlainEngine {
    fn render(&mut self, frame: &mut Frame, area: Rect) {
        let width = area.width.max(1) as usize;
        let cursor = self.cursor; // copy out before the layout borrow
        let layout = self.layout(width);

        // Vertically scroll so the cursor row stays visible when the content
        // is taller than the (capped) box.
        let (crow, ccol) = layout.cursor_pos(cursor);
        let height = area.height.max(1) as usize;
        let top = crow.saturating_sub(height - 1);
        let visible: Vec<Line> = layout
            .lines
            .iter()
            .skip(top)
            .take(height)
            .map(|vl| Line::from(painted_row(&vl.chars)))
            .collect();
        frame.render_widget(Paragraph::new(visible), area);

        // The layout never reports a column outside its row: a cursor past a
        // full row's last cell is at column 0 of the row below.
        let sx = ccol as u16;
        let sy = (crow - top) as u16;
        frame.set_cursor_position((area.x + sx, area.y + sy));
    }
}

/// The text one visual row paints: a `\t` becomes the blank cells the wrap
/// model counts for it, so the terminal's own tab stops never move the row
/// away from the cells [`crate::char_width`] wrapped it into.
fn painted_row(chars: &[char]) -> String {
    let mut out = String::with_capacity(chars.len());
    for &c in chars {
        if c == '\t' {
            out.extend(std::iter::repeat_n(' ', usize::from(TAB_WIDTH_CELLS)));
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        EditorKey,
        EditorKeyCode,
    };

    fn key(code: EditorKeyCode) -> EditorKey {
        EditorKey {
            key: code,
            ctrl: false,
            alt: false,
            shift: false,
        }
    }
    fn k(c: char) -> EditorKey {
        key(EditorKeyCode::Char(c))
    }
    fn ctrl(c: char) -> EditorKey {
        EditorKey { ctrl: true, ..k(c) }
    }
    /// Enter with the given (shift, alt) modifier pair.
    fn enter(shift: bool, alt: bool) -> EditorKey {
        EditorKey {
            shift,
            alt,
            ..key(EditorKeyCode::Enter)
        }
    }
    fn type_str(e: &mut PlainEngine, s: &str) {
        for c in s.chars() {
            e.feed_key(k(c));
        }
    }

    #[test]
    fn types_and_submits_on_plain_enter() {
        let mut e = PlainEngine::new();
        type_str(&mut e, "hello");
        assert_eq!(e.content(), "hello");
        assert!(e.wants_submit(&enter(false, false)));
    }

    #[test]
    fn shift_or_alt_enter_inserts_newline_and_does_not_submit() {
        for (shift, alt) in [(true, false), (false, true)] {
            let mut e = PlainEngine::new();
            type_str(&mut e, "a");
            let ne = enter(shift, alt);
            assert!(
                !e.wants_submit(&ne),
                "shift={shift} alt={alt} should not submit"
            );
            e.feed_key(ne);
            type_str(&mut e, "b");
            assert_eq!(e.content(), "a\nb", "shift={shift} alt={alt}");
        }
    }

    /// Ctrl+Enter belongs to the host: it is its "send the queued messages now"
    /// chord, so the engine must not submit on it — and since the host takes the
    /// key before the engine sees it, the engine's own Enter handling (a
    /// newline) is only the fallback for a caller that feeds it directly.
    #[test]
    fn ctrl_enter_does_not_submit() {
        let mut e = PlainEngine::new();
        type_str(&mut e, "a");
        let ctrl_enter = EditorKey {
            ctrl: true,
            ..enter(false, false)
        };
        assert!(!e.wants_submit(&ctrl_enter));
        e.feed_key(ctrl_enter);
        assert_eq!(e.content(), "a\n");
    }

    #[test]
    fn backslash_enter_is_newline_and_strips_the_backslash() {
        let mut e = PlainEngine::new();
        type_str(&mut e, "a\\");
        let ret = enter(false, false);
        assert!(!e.wants_submit(&ret)); // trailing backslash → newline, not submit
        e.feed_key(ret);
        type_str(&mut e, "b");
        assert_eq!(e.content(), "a\nb");
    }

    #[test]
    fn ctrl_a_and_ctrl_e_jump_to_line_bounds() {
        let mut e = PlainEngine::new();
        type_str(&mut e, "hello");
        e.feed_key(ctrl('a'));
        type_str(&mut e, "X");
        assert_eq!(e.content(), "Xhello");
        e.feed_key(ctrl('e'));
        type_str(&mut e, "Y");
        assert_eq!(e.content(), "XhelloY");
    }

    #[test]
    fn ctrl_w_deletes_the_previous_word() {
        let mut e = PlainEngine::new();
        type_str(&mut e, "foo bar");
        e.feed_key(ctrl('w'));
        assert_eq!(e.content(), "foo ");
    }

    /// A paste inserts at the cursor in one batch and drops `\r` (Windows line
    /// endings) while keeping `\n` — the same contract the per-char path had.
    #[test]
    fn paste_inserts_at_the_cursor_and_drops_carriage_returns() {
        let mut e = PlainEngine::new();
        type_str(&mut e, "ab");
        e.left();
        e.paste("XY");
        assert_eq!(e.content(), "aXYb");
        e.paste("\r\n");
        assert_eq!(e.content(), "aXY\nb");
    }

    /// Wide (CJK) glyphs are 2 display columns each: wrapping and cursor
    /// placement must follow columns, not chars, or the box overflows and the
    /// terminal cursor lands on the wrong cell.
    ///
    /// Regression: both `desired_rows` and `render` counted `chars().count()`,
    /// so 6 double-width glyphs (12 columns) were treated as fitting a
    /// 10-column line with room to spare.
    #[test]
    fn the_layout_memo_spans_the_frame_and_invalidates_on_edit() {
        let mut e = PlainEngine::new();
        type_str(&mut e, "hello world again");

        // The sizing pass computes the layout and memoizes it…
        assert_eq!(e.desired_rows(7, 10), 3);
        assert!(
            e.layout_cache.is_some(),
            "the sizing pass memoizes its layout"
        );
        // …a cursor move changes nothing in the buffer, so the memo stands…
        e.left();
        assert!(
            e.layout_cache.is_some(),
            "a cursor move must not invalidate the memo"
        );
        // …and a different width recomputes (the memo is keyed by width).
        e.desired_rows(9, 10);
        assert!(
            matches!(&e.layout_cache, Some((w, _)) if *w == 9),
            "a new width recomputes and re-memoizes"
        );

        // Any content edit invalidates, so the next sizing pass recomputes
        // against the new buffer.
        e.insert('!');
        assert!(
            e.layout_cache.is_none(),
            "an edit invalidates the memoized layout"
        );
        assert_eq!(e.desired_rows(9, 10), 3);
        assert!(e.layout_cache.is_some(), "recomputed for the new content");
    }

    /// A cursor at the end of a row that fills the box exactly is drawn at
    /// column 0 of the row below — the cell the next character would take —
    /// never over the full row's last character.
    #[test]
    fn the_cursor_after_a_full_row_is_drawn_on_the_row_below() {
        use crate::TuiRender;
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        use ratatui::layout::{
            Position,
            Rect,
        };

        // At the end of the text: ten chars fill width 10 exactly.
        let mut e = PlainEngine::new();
        type_str(&mut e, "abcdefghij");
        assert_eq!(e.desired_rows(10, 5), 2, "the row the cursor stands on");

        let area = Rect::new(0, 0, 10, 2);
        let mut term = Terminal::new(TestBackend::new(10, 2)).unwrap();
        term.draw(|f| e.render(f, area)).unwrap();
        assert_eq!(
            term.get_cursor_position().unwrap(),
            Position::new(0, 1),
            "the cursor is at column 0 of the row below the full one"
        );
        let row0: String = (0..10)
            .map(|x| term.backend().buffer()[(x, 0)].symbol().to_string())
            .collect();
        assert_eq!(row0, "abcdefghij", "and the whole text is still drawn");

        // Mid-text: the space that crosses the edge of a full row.
        let mut e = PlainEngine::new();
        type_str(&mut e, "abcdefghij klm");
        for _ in 0..4 {
            e.feed_key(key(EditorKeyCode::Left));
        }
        assert_eq!(e.chars_after_cursor(), 4, "the cursor sits on the space");
        let mut term = Terminal::new(TestBackend::new(10, 2)).unwrap();
        term.draw(|f| e.render(f, area)).unwrap();
        assert_eq!(
            term.get_cursor_position().unwrap(),
            Position::new(0, 1),
            "a cursor at the wrap boundary is on the wrapped row too"
        );
    }

    /// A text that stops short of the box's width keeps its cursor on its own
    /// row, with no row below it.
    #[test]
    fn a_text_short_of_the_box_keeps_its_cursor_on_its_own_row() {
        use crate::TuiRender;
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        use ratatui::layout::{
            Position,
            Rect,
        };

        let mut e = PlainEngine::new();
        type_str(&mut e, "abcdefghi");
        assert_eq!(e.desired_rows(10, 5), 1);
        let mut term = Terminal::new(TestBackend::new(10, 1)).unwrap();
        term.draw(|f| e.render(f, Rect::new(0, 0, 10, 1))).unwrap();
        assert_eq!(
            term.get_cursor_position().unwrap(),
            Position::new(9, 0),
            "nine chars leave the cursor on the row, one cell past them"
        );
    }

    /// A wide glyph ending exactly at the right edge ends its row like a narrow
    /// one: the cursor after it is at column 0 of the row below.
    #[test]
    fn a_wide_glyph_filling_the_row_leaves_the_cursor_on_the_row_below() {
        use crate::TuiRender;
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        use ratatui::layout::{
            Position,
            Rect,
        };

        let mut e = PlainEngine::new();
        type_str(&mut e, "国国国国国");
        assert_eq!(e.desired_rows(10, 5), 2, "five glyphs fill the first row");
        let mut term = Terminal::new(TestBackend::new(10, 2)).unwrap();
        term.draw(|f| e.render(f, Rect::new(0, 0, 10, 2))).unwrap();
        assert_eq!(
            term.get_cursor_position().unwrap(),
            Position::new(0, 1),
            "the cursor after the full row is on the row below"
        );
    }

    /// When the box is capped shorter than the text, the row the cursor stands
    /// on scrolls into view like any other row.
    #[test]
    fn the_cursor_row_scrolls_into_a_capped_box() {
        use crate::TuiRender;
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        use ratatui::layout::{
            Position,
            Rect,
        };

        let mut e = PlainEngine::new();
        // Twenty chars fill two rows of ten; the cursor's row is the third.
        type_str(&mut e, "abcdefghijklmnopqrst");
        assert_eq!(e.desired_rows(10, 5), 3);
        assert_eq!(
            e.desired_rows(10, 2),
            2,
            "a box shorter than the content is capped at what it is given"
        );

        let mut term = Terminal::new(TestBackend::new(10, 2)).unwrap();
        term.draw(|f| e.render(f, Rect::new(0, 0, 10, 2))).unwrap();
        let row0: String = (0..10)
            .map(|x| term.backend().buffer()[(x, 0)].symbol().to_string())
            .collect();
        assert_eq!(row0, "klmnopqrst", "the box scrolled to the cursor's row");
        assert_eq!(
            term.get_cursor_position().unwrap(),
            Position::new(0, 1),
            "and the cursor sits on the row below it"
        );
    }

    /// A `\t` is one cell in the plain engine's wrap model too: the layout,
    /// the painted row (a tab paints those blank cells, never a raw `\t` the
    /// terminal would expand to its own stops) and the cursor all measure it
    /// the same, so a tab at the right edge moves the text past the edge like
    /// any other single cell.
    #[test]
    fn a_tab_is_one_cell_in_the_layout_paint_and_cursor() {
        use crate::TuiRender;
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        use ratatui::layout::{
            Position,
            Rect,
        };

        for (text, rows, cursor, painted0, painted1, tab_col, tab_row) in [
            // A tab mid-line: "ab\tcd" is five cells.
            ("ab\tcd", 1, Position::new(5, 0), "ab cd", "", 2u16, 0u16),
            // A tab at the start: "\tabc" is four cells.
            ("\tabc", 1, Position::new(4, 0), " abc", "", 0, 0),
            // A wide glyph beside the tab: three of them and the tab are seven
            // cells, so the cursor behind them stands one blank cell in. A wide
            // glyph's second cell carries a blank symbol, hence the gaps.
            ("国国国\t", 1, Position::new(7, 0), "国 国 国", "", 6, 0),
            // Nine chars and a tab fill the tenth cell exactly, so the cursor
            // behind them takes the row below.
            ("123456789\t", 2, Position::new(0, 1), "123456789", "", 9, 0),
            // The tab's cell pushes the next word past the edge: nine chars
            // and the tab fill row 0, and the `X` wraps to row 1.
            (
                "123456789\tX",
                2,
                Position::new(1, 1),
                "123456789",
                "X",
                9,
                0,
            ),
            // The word wraps first, so the tab paints its blank cell on row 1:
            // ten chars fill row 0, `ab` opens row 1 and `cd` follows the tab.
            (
                "1234567890 ab\tcd",
                2,
                Position::new(5, 1),
                "1234567890",
                "ab cd",
                2,
                1,
            ),
        ] {
            let mut e = PlainEngine::new();
            e.set_content(text);
            assert_eq!(e.desired_rows(10, 5), rows, "{text:?}");
            let mut term = Terminal::new(TestBackend::new(10, rows)).unwrap();
            term.draw(|f| e.render(f, Rect::new(0, 0, 10, rows)))
                .unwrap();
            assert_eq!(
                term.get_cursor_position().unwrap(),
                cursor,
                "{text:?} cursor"
            );
            let row = |y: u16| -> String {
                (0..10)
                    .map(|x| term.backend().buffer()[(x, y)].symbol().to_string())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            };
            assert_eq!(row(0), painted0, "{text:?} painted row 0");
            if rows > 1 {
                assert_eq!(row(1), painted1, "{text:?} painted row 1");
            }
            let tab_cell = term.backend().buffer()[(tab_col, tab_row)]
                .symbol()
                .to_string();
            assert_eq!(
                tab_cell, " ",
                "{text:?}: the tab paints one blank cell at ({tab_col}, {tab_row})"
            );
        }
    }

    #[test]
    fn wide_glyphs_wrap_by_display_width_and_place_the_cursor_on_the_right_cell() {
        use crate::TuiRender;
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        use ratatui::layout::{
            Position,
            Rect,
        };

        let mut e = PlainEngine::new();
        // Six wide glyphs = 12 display columns. At width 10, 5 fit the first
        // row (10 columns exactly) and the 6th wraps — not "6 chars fit in
        // 10", which the old char-counting wrap would have concluded.
        type_str(&mut e, "国国国国国国");
        assert_eq!(
            e.desired_rows(10, 5),
            2,
            "5 glyphs (10 cols) fit the first row; the 6th wraps to a second"
        );

        let area = Rect::new(0, 0, 10, 5);
        let mut term = Terminal::new(TestBackend::new(10, 5)).unwrap();
        term.draw(|f| e.render(f, area)).unwrap();

        // Cursor sits right after the 6th glyph: row 1 (the wrapped row),
        // column 2 (past the one wide glyph that landed there). Counting
        // chars instead of columns would place it at row 0, column 6 —
        // inside the first row, and on the wrong cell entirely.
        assert_eq!(
            term.get_cursor_position().unwrap(),
            Position::new(2, 1),
            "cursor should land on the wrapped row, 2 columns in"
        );
    }
}
