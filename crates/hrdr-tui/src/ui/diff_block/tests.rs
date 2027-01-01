use super::*;

/// A diff block taller than the viewport keeps both halves around one marker
/// row and never exceeds the viewport's height: every row the block has is
/// either shown or counted as hidden.
#[test]
fn a_tall_diff_keeps_its_top_and_bottom_halves_around_one_marker_row() {
    let split = split_diff_rows(100, 21).expect("100 rows do not fit in 21");
    assert_eq!(split.top, 10);
    assert_eq!(split.bottom, 10);
    assert_eq!(split.hidden, 80);
    assert_eq!(
        split.top + 1 + split.bottom,
        21,
        "the capped block is exactly the viewport tall"
    );
    assert_eq!(
        split.top + split.bottom + split.hidden,
        100,
        "every row is shown or counted hidden"
    );

    // An even viewport leaves an odd number of half rows, so the spare row
    // goes to the bottom half.
    let split = split_diff_rows(100, 20).expect("does not fit");
    assert_eq!((split.top, split.bottom), (9, 10));
    assert_eq!(split.hidden, 81);
    assert_eq!(split.top + 1 + split.bottom, 20);
}

/// A diff that already fits the viewport renders in full — no split, and so
/// no marker, click target or hover action.
#[test]
fn a_diff_that_fits_the_viewport_is_not_split() {
    assert_eq!(split_diff_rows(10, 21), None);
    assert_eq!(
        split_diff_rows(21, 21),
        None,
        "a diff exactly as tall as the viewport fits"
    );
    assert!(split_diff_rows(22, 21).is_some());
}

/// A viewport too short for both halves still shows one of each around the
/// marker rather than hiding the whole tail of the diff.
#[test]
fn a_degenerate_viewport_still_keeps_a_row_of_each_half() {
    let split = split_diff_rows(50, 2).expect("50 rows do not fit in 2");
    assert_eq!((split.top, split.bottom), (1, 1));
    assert_eq!(split.hidden, 48);
    assert_eq!(
        split_diff_rows(50, 0).map(|s| (s.top, s.bottom)),
        Some((1, 1))
    );
    let split = split_diff_rows(4, 2).expect("4 rows do not fit the 3-row floor");
    assert_eq!((split.top, split.bottom, split.hidden), (1, 1, 2));
}

/// The floor never invents rows: a block no taller than the capped height
/// renders in full instead of growing a marker row it cannot afford, and a
/// split never hides a single row.
#[test]
fn a_block_no_taller_than_the_three_row_floor_is_not_split() {
    for (rows, viewport) in [(1, 0), (2, 0), (2, 1), (3, 2), (3, 1), (3, 0)] {
        assert_eq!(
            split_diff_rows(rows, viewport),
            None,
            "{rows} rows fit the 3-row floor in a {viewport}-row viewport"
        );
    }
    for rows in 1..40usize {
        for viewport in 0..8usize {
            let Some(split) = split_diff_rows(rows, viewport) else {
                continue;
            };
            assert_eq!(
                split.top + 1 + split.bottom,
                viewport.max(MIN_TRUNCATED_ROWS),
                "{rows} rows in {viewport}: the capped block is the viewport-or-floor height"
            );
            assert!(
                split.hidden >= 2,
                "{rows} rows in {viewport}: a split hides at least the rows both halves drop"
            );
            assert_eq!(
                split.top + split.bottom + split.hidden,
                rows,
                "{rows} rows in {viewport}: every row is shown or counted hidden"
            );
        }
    }
}

/// The marker names the count it hides and how to open the rest. A split
/// always keeps a row of each half, so the count is at least two and the
/// wording stays plural.
#[test]
fn the_marker_names_the_hidden_count_and_the_click() {
    assert_eq!(
        marker_text(80),
        "⋮ 80 lines hidden — click to open the full diff"
    );
    assert_eq!(
        marker_text(2),
        "⋮ 2 lines hidden — click to open the full diff"
    );
}

/// The cap cache serves an unchanged block its same rows, and re-slices when
/// the viewport changes — a resize is what recomputes the truncation.
#[test]
fn the_cap_cache_recomputes_when_the_viewport_changes() {
    let full: Rows = Rc::new(
        (0..30)
            .map(|i| Line::raw(format!("row {i}")))
            .collect::<Vec<_>>(),
    );
    let key: BlockKey = (
        (0, 80, false, false, false),
        crate::ui::assembly::chrome_key(
            BlockKind::User,
            BlockRole::Other,
            &[],
            VerticalPad::FULL,
            LayoutStyle::Comfy,
        ),
    );
    let marker = |hidden: usize| Line::raw(marker_text(hidden));

    let small = cap_block_rows(1, 3, key, Rc::clone(&full), 9, marker);
    assert!(small.truncated);
    assert_eq!(small.rows.len(), 9);
    let small_rows = Rc::as_ptr(&small.rows);

    let again = cap_block_rows(1, 3, key, Rc::clone(&full), 9, |_| {
        panic!("the cached rows are reused, not re-sliced")
    });
    assert_eq!(Rc::as_ptr(&again.rows), small_rows);

    let tall = cap_block_rows(1, 3, key, Rc::clone(&full), 40, marker);
    assert!(
        !tall.truncated,
        "a viewport that fits the block truncates nothing"
    );
    assert_eq!(tall.rows.len(), 30);

    clear_cap_cache();
    assert!(
        !CAP_CACHE.with(|c| c.borrow().contains_key(&(1, 3))),
        "clearing drops the slot"
    );
}
