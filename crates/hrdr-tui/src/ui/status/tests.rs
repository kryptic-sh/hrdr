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
