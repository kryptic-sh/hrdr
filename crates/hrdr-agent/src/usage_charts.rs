//! Text charts for the `/usage` page: a bar drawn with block glyphs, or with
//! ASCII hashes and dots in the ASCII glyph mode. The page is text wherever it
//! is read — the transcript, the `agent_usage` answer and an export — so a
//! graph is text too, drawn beside the figure it charts rather than in place of
//! it, and sized from the columns the finished row leaves it so it never wraps
//! mid-bar.

/// Cells a bar spends at its widest: the width the page's quota-meter rows have
/// always used, so a session row's bar reads alike.
pub const BAR_MAX_COLS: usize = 10;

/// The fewest cells a bar is drawn with. Below this a bar tells a reader less
/// than the figure beside it, so [`bar`] draws none and the row keeps the
/// number alone.
pub const BAR_MIN_COLS: usize = 3;

/// The columns a bar spends besides its cells: the space that sets it off from
/// the figure before it, and its `[` and `]` ends.
const BAR_EXTRA_COLS: usize = 3;

/// How many cells a bar may fill in a row of `width` columns whose finished
/// text already spends `used` of them: what is left, less [`BAR_EXTRA_COLS`],
/// capped at [`BAR_MAX_COLS`]. `None` when that leaves under [`BAR_MIN_COLS`],
/// which is how a narrow row drops its bar. `used` counts characters, which is
/// the width of the rows a bar lands on: the session's rows are fixed
/// single-column text, and a meter row's label is provider text already padded
/// by characters (a wide glyph there puts that row a column or two past
/// `width`, the bar along with it).
pub fn bar_cols(width: usize, used: usize) -> Option<usize> {
    let room = width
        .saturating_sub(used)
        .saturating_sub(BAR_EXTRA_COLS)
        .min(BAR_MAX_COLS);
    (room >= BAR_MIN_COLS).then_some(room)
}

/// A `cols`-cell bar for `share`, the fraction of its whole: `1.0` fills it and
/// anything above is clamped to full. Every glyph is one display column wide,
/// so the bar is exactly `cols + 2` columns. A share above zero keeps at least
/// one cell filled, so a small non-zero figure never reads as nothing, while a
/// zero, negative or non-finite share fills none. `None` under
/// [`BAR_MIN_COLS`] cells.
pub fn bar(share: f64, cols: usize, ascii: bool) -> Option<String> {
    if cols < BAR_MIN_COLS {
        return None;
    }
    let share = if share.is_finite() {
        share.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let one_cell = usize::from(share > 0.0);
    let filled = ((share * cols as f64).round() as usize)
        .max(one_cell)
        .min(cols);
    let (fill, empty) = if ascii { ('#', '.') } else { ('█', '░') };
    let mut out = String::with_capacity(cols * 3 + 2);
    out.push('[');
    out.extend(std::iter::repeat_n(fill, filled));
    out.extend(std::iter::repeat_n(empty, cols - filled));
    out.push(']');
    Some(out)
}

/// Append `share`'s bar to a row being built and then `tail`, the rest of the
/// row. The bar is sized from the finished row, so `tail`'s columns count
/// whether or not a bar is drawn: a row with room for one in `width` columns
/// gets the cells that are left over, and a row without keeps its text alone.
/// The finished row ends inside `width` whenever a bar is drawn.
pub fn push_bar(line: &mut String, share: f64, ascii: bool, width: usize, tail: &str) {
    let used = line.chars().count().saturating_add(tail.chars().count());
    if let Some(drawn) = bar_cols(width, used).and_then(|cols| bar(share, cols, ascii)) {
        line.push(' ');
        line.push_str(&drawn);
    }
    line.push_str(tail);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bar_of_no_share_is_all_empty() {
        assert_eq!(bar(0.0, 10, false).as_deref(), Some("[░░░░░░░░░░]"));
        assert_eq!(bar(0.0, 10, true).as_deref(), Some("[..........]"));
    }

    #[test]
    fn a_bar_fills_its_share_in_whole_cells() {
        assert_eq!(bar(0.5, 10, false).as_deref(), Some("[█████░░░░░]"));
        assert_eq!(bar(0.3, 10, true).as_deref(), Some("[###.......]"));
        assert_eq!(bar(0.05, 10, true).as_deref(), Some("[#.........]"));
    }

    /// A share at or over the whole is a full bar: the figure beside it is what
    /// says by how much, so the bar clamps rather than growing or drawing
    /// nothing. A share that is no number at all fills none, as a zero one does.
    #[test]
    fn a_bar_clamps_an_overfull_share_and_empties_a_non_number() {
        assert_eq!(bar(1.0, 10, false).as_deref(), Some("[██████████]"));
        assert_eq!(bar(1.4, 10, true).as_deref(), Some("[##########]"));
        assert_eq!(bar(f64::INFINITY, 4, true).as_deref(), Some("[....]"));
        assert_eq!(bar(f64::NAN, 4, true).as_deref(), Some("[....]"));
        assert_eq!(bar(-0.5, 4, false).as_deref(), Some("[░░░░]"));
    }

    /// A share too small to fill a cell shows one cell: a figure that is not
    /// zero must not read as nothing.
    #[test]
    fn a_share_under_one_cell_keeps_a_cell() {
        assert_eq!(bar(0.001, 10, true).as_deref(), Some("[#.........]"));
        assert_eq!(bar(1e-9, 3, true).as_deref(), Some("[#..]"));
    }

    /// Every bar is exactly its cells plus its two ends, in the glyphs a
    /// terminal draws one column wide each.
    #[test]
    fn a_bar_is_only_single_column_glyphs() {
        for cols in BAR_MIN_COLS..=BAR_MAX_COLS {
            for ascii in [false, true] {
                let drawn = bar(0.5, cols, ascii).expect("a bar at or over the minimum");
                assert_eq!(drawn.chars().count(), cols + 2, "{drawn}");
                assert!(
                    drawn
                        .chars()
                        .all(|c| matches!(c, '[' | ']' | '█' | '░' | '#' | '.')),
                    "{drawn}"
                );
            }
        }
    }

    #[test]
    fn no_bar_is_drawn_under_the_minimum_cells() {
        assert_eq!(bar(0.5, 0, false), None);
        assert_eq!(bar(0.5, BAR_MIN_COLS - 1, true), None);
        assert!(bar(0.5, BAR_MIN_COLS, true).is_some());
    }

    /// A row's bar takes the room the row has left, up to the page's widest
    /// bar, and is dropped when that is under the minimum.
    #[test]
    fn a_rows_bar_shrinks_to_the_room_left() {
        assert_eq!(bar_cols(76, 20), Some(BAR_MAX_COLS));
        assert_eq!(bar_cols(30, 20), Some(7));
        assert_eq!(bar_cols(26, 20), Some(BAR_MIN_COLS));
        assert_eq!(bar_cols(25, 20), None);
        assert_eq!(bar_cols(0, 0), None);
        assert_eq!(bar_cols(76, usize::MAX), None);
    }

    /// The row keeps its text whether or not the bar fits, and ends inside its
    /// width when one is drawn.
    #[test]
    fn pushing_a_bar_keeps_the_row_within_its_columns() {
        let mut short = String::from("context: 4 / 10 (40%)");
        push_bar(&mut short, 0.4, true, 76, "");
        assert_eq!(short, "context: 4 / 10 (40%) [####......]");
        assert_eq!(
            short.chars().count(),
            "context: 4 / 10 (40%)".len() + 1 + 12
        );

        // A row with no room left keeps its figures and draws nothing.
        let mut full = "a".repeat(73);
        let before = full.clone();
        push_bar(&mut full, 0.4, true, 76, "");
        assert_eq!(full, before);

        // A row with a little room left gets a bar that ends at the width.
        let mut tight = "a".repeat(68);
        push_bar(&mut tight, 0.4, true, 76, "");
        assert_eq!(tight, format!("{} [##...]", "a".repeat(68)));
        assert_eq!(tight.chars().count(), 76);
    }

    /// The bar is sized from the finished row: text the row carries after the
    /// bar counts against the width, so the row drops the bar rather than
    /// running past the width and wrapping mid-bar.
    #[test]
    fn a_rows_tail_counts_against_its_bars_room() {
        let tail = " read (8.0k), 1.0k written";

        // Too narrow to hold both runs of text and a bar between them.
        let mut row = String::from("prompt cache: 80%");
        push_bar(&mut row, 0.8, true, 46, tail);
        assert_eq!(row, format!("prompt cache: 80%{tail}"));
        assert_eq!(row.chars().count(), 43);

        // With room for the smallest bar, it takes three cells at the width.
        let mut row = String::from("prompt cache: 80%");
        push_bar(&mut row, 0.8, true, 49, tail);
        assert_eq!(row, format!("prompt cache: 80% [##.]{tail}"));
        assert_eq!(row.chars().count(), 49);
    }
}
