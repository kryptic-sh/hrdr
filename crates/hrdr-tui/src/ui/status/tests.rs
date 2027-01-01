use super::*;

#[cfg(test)]
mod status_layout_tests {
    use super::{
        status_truncate_line,
        status_wrap_lines,
    };
    use crate::theme::Theme;
    use ratatui::text::Span;

    /// `dir` (priority 0), the background count (priority 3), `ttft` (6).
    fn sections() -> Vec<super::StatusSection> {
        vec![
            (0, vec![Span::raw("dir")]),
            (3, vec![Span::raw(" bg 1 ")]),
            (6, vec![Span::raw("ttft 1.00s")]),
        ]
    }

    /// The click rect comes from the laid-out spans: a section truncation dropped
    /// has no placement at all, and a kept one names the column its spans start at
    /// (after the separator).
    #[test]
    fn truncation_reports_only_kept_sections_positions() {
        let t = Theme::default();
        let (_, placed) = status_truncate_line(&sections(), 6, &t);
        assert!(
            !placed.iter().any(|spot| spot.section == 1),
            "a dropped count publishes no rect"
        );

        let (_, placed) = status_truncate_line(&sections(), 14, &t);
        let spot = placed
            .iter()
            .find(|spot| spot.section == 1)
            .expect("the count fits next to `dir`");
        assert_eq!((spot.row, spot.col, spot.width), (0, 3 + 3, 6));
        assert!(
            !placed.iter().any(|spot| spot.section == 2),
            "ttft is the first section dropped"
        );
    }

    /// Wrap puts the count on whatever row it lands on, and says so — a rect that
    /// assumed the first row would point at a different section.
    #[test]
    fn wrap_reports_the_row_a_section_landed_on() {
        let t = Theme::default();
        let (lines, placed) = status_wrap_lines(&sections(), 5, &t);
        assert_eq!(lines.len(), 3, "one section per row at width 5");
        let spot = placed
            .iter()
            .find(|spot| spot.section == 1)
            .expect("the count is placed");
        assert_eq!((spot.row, spot.col, spot.width), (1, 0, 6));
    }
}

/// The status block's chrome: the padded style wears `STATUSLINE_PAD_ROWS`
/// blank rows above and below its content, the snug one wears none of them and
/// keeps the block's left/right padding. A wrapped row wraps identically in
/// both.
#[test]
fn the_status_block_pads_rows_only_in_the_padded_style() {
    let row_text =
        |line: &Line<'_>| -> String { line.spans.iter().map(|s| s.content.as_ref()).collect() };
    let pad = " ".repeat(BLOCK_PAD_X);
    let per_side = usize::from(STATUSLINE_PAD_ROWS);
    let body = vec![
        Line::from(Span::raw("dir │ bg 1")),
        Line::from(Span::raw("ttft 1.00s")),
    ];

    let snug = status_block(body.clone(), 24, 0);
    assert_eq!(snug.len(), 2, "snug: the two body rows and nothing else");
    let snug_rows: Vec<String> = snug.iter().map(row_text).collect();
    assert_eq!(snug_rows[0].trim(), "dir │ bg 1");
    assert_eq!(snug_rows[1].trim(), "ttft 1.00s");
    for row in &snug_rows {
        assert!(row.starts_with(&pad), "the block's left padding: {row:?}");
        assert_eq!(
            row.chars().count(),
            24,
            "filled to the block width: {row:?}"
        );
    }

    let padded = status_block(body, 24, STATUSLINE_PAD_ROWS);
    assert_eq!(
        padded.len(),
        snug.len() + per_side * 2,
        "padded: the body rows plus a blank row above and below them"
    );
    let padded_rows: Vec<String> = padded.iter().map(row_text).collect();
    for row in &padded_rows[..per_side] {
        assert_eq!(row.trim(), "", "top padding row is blank: {row:?}");
    }
    for row in &padded_rows[padded_rows.len() - per_side..] {
        assert_eq!(row.trim(), "", "bottom padding row is blank: {row:?}");
    }
    assert_eq!(
        &padded_rows[per_side..per_side + snug.len()],
        snug_rows.as_slice(),
        "the content rows are the snug ones"
    );

    // A line wider than the bar wraps into the same rows in both styles: snug
    // drops the padding rows, never a wrapped row.
    let long = vec![Line::from(Span::raw("aaa bbb ccc ddd"))]; // content width 8 at 12
    let snug = status_block(long.clone(), 12, 0);
    let padded = status_block(long, 12, STATUSLINE_PAD_ROWS);
    assert_eq!(snug.len(), 2, "the wrapped rows alone: {snug:?}");
    assert_eq!(
        padded.len(),
        snug.len() + per_side * 2,
        "padded adds exactly the padding rows"
    );
    for (i, line) in snug.iter().enumerate() {
        assert_eq!(
            row_text(&padded[per_side + i]),
            row_text(line),
            "wrapped row {i} is the same in both styles"
        );
    }
}

/// The context gauge's unfilled part sits on `faint`, the terminal's dark
/// grey at 16 colours, so its text is white there and the theme's own at
/// depths that paint the theme's colours.
#[test]
fn the_unfilled_gauge_reads_white_on_the_terminals_dark_grey() {
    let style = |depth| {
        let t = Theme::load(Some("tokyonight"), depth);
        (
            status_role_style(hrdr_app::StatusRole::CtxRest, &t).fg,
            t.assistant,
        )
    };
    assert_eq!(style(hrdr_app::ColorDepth::Ansi16).0, Some(Color::White));
    let (fg, text) = style(hrdr_app::ColorDepth::TrueColor);
    assert_eq!(fg, Some(text));
}
