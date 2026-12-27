use super::*;

#[cfg(test)]
mod popup_title_tests {
    use super::popup_title_and_body;

    /// A popup that opens with a heading line shows it in the title row and
    /// scrolls the rest; a single-line data popup (`/cost`) keeps its whole line
    /// in the body under a generic title, so the data is not cut to one row.
    #[test]
    fn a_heading_line_becomes_the_title_but_a_single_line_stays_in_the_body() {
        assert_eq!(
            popup_title_and_body("Commands\n/help — show this list"),
            ("Commands", "/help — show this list")
        );
        assert_eq!(
            popup_title_and_body("session tokens: ↑1 input · ↓2 output"),
            ("output", "session tokens: ↑1 input · ↓2 output")
        );
    }
}

#[cfg(test)]
mod truncate_columns_tests {
    use super::truncate_columns;

    /// A zero-column budget fits nothing, not even the ellipsis: the cut
    /// returns an empty string rather than a one-column `…` that overruns the
    /// row it was meant to protect.
    #[test]
    fn a_zero_column_budget_returns_an_empty_string() {
        assert_eq!(truncate_columns("hello", 0), "");
        assert_eq!(truncate_columns("", 0), "");
        assert_eq!(truncate_columns("❤️", 0), "");
    }
}
