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

    // An odd viewport gives the spare row to the bottom half.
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
}

/// The marker names the count it hides and how to open the rest.
#[test]
fn the_marker_names_the_hidden_count_and_the_click() {
    assert_eq!(
        marker_text(80),
        "⋮ 80 lines hidden — click to open the full diff"
    );
    assert!(
        marker_text(1).contains("1 line hidden "),
        "one line is singular: {}",
        marker_text(1)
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
    let key: BlockKey = ((0, 80, false, false, false), 7);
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
