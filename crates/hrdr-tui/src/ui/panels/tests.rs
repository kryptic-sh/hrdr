use super::*;

#[cfg(test)]
mod todo_panel_tests {
    use super::{
        goal_row,
        todo_row,
    };

    /// The panel row leads with the status mark — the spinner sits before the
    /// `#N` reference, which is the same shape the todo tools' render shows,
    /// so what the user sees and what the input box can point at (`todo#N`)
    /// agree.
    #[test]
    fn a_todo_row_leads_with_the_status_mark_then_the_stable_id() {
        let t = hrdr_tools::TodoItem {
            content: "fix it".to_string(),
            id: 7,
            status: "in_progress".to_string(),
            evidence: None,
            waits_on: None,
        };
        assert_eq!(todo_row(&t, "⠋"), "⠋ #7 fix it");
        // An id-less (legacy) item renders as `#0` — unassigned, but the shape
        // is unchanged.
        let t = hrdr_tools::TodoItem {
            content: "legacy".to_string(),
            id: 0,
            status: "completed".to_string(),
            evidence: None,
            waits_on: None,
        };
        assert_eq!(todo_row(&t, "✓"), "✓ #0 legacy");
    }

    #[test]
    fn an_active_goal_is_one_compact_row() {
        let goal = hrdr_tools::Goal::new("ship it".to_string());
        assert_eq!(goal_row(&goal), "○ /goal active");
    }

    #[test]
    fn a_paused_goal_says_paused() {
        let mut goal = hrdr_tools::Goal::new("ship it".to_string());
        goal.pause();
        assert_eq!(goal_row(&goal), "○ /goal paused");
    }

    /// A switcher row is a click target too: a wide sub-agent label must be cut
    /// by columns, not chars, or it wraps and shifts every row below it.
    #[test]
    fn an_agent_row_title_is_cut_to_columns() {
        use unicode_width::UnicodeWidthStr;
        let title = super::agent_row_title("⠹", "日本語のとても長いサブエージェント名", 12);
        assert!(
            UnicodeWidthStr::width(title.as_str()) <= 12,
            "{title:?} is {} columns",
            UnicodeWidthStr::width(title.as_str())
        );
        assert!(title.ends_with('…'), "{title:?}");
    }

    /// The cut is by display width, and a VS16 sequence counts as the two
    /// columns it renders as — measuring chars would let the row wrap.
    #[test]
    fn truncation_counts_display_columns_not_chars() {
        use unicode_width::UnicodeWidthStr;
        assert_eq!(super::truncate_columns("abc", 3), "abc");
        assert_eq!(super::truncate_columns("abcd", 3), "ab…");
        assert_eq!(super::truncate_columns("❤️❤️❤️", 3), "❤️…");
        for s in ["❤️❤️❤️", "日本語の文章です", "line\nbreak"] {
            let cut = super::truncate_columns(s, 7);
            assert!(
                UnicodeWidthStr::width(cut.as_str()) <= 7,
                "{cut:?} from {s:?} is {} columns",
                UnicodeWidthStr::width(cut.as_str())
            );
        }
    }
}

#[cfg(test)]
mod subagent_tests {
    use super::{
        agent_row_line,
        agent_sort_key,
        subagent_scroll,
        todo_sort_key,
    };
    use crate::theme::{
        Theme,
        hover_bg,
    };
    use crate::ui::{
        BLOCK_PAD_X,
        inner_width,
        render_block,
    };
    use hrdr_app::{
        ColorDepth,
        PaneId,
        PaneRow,
        PaneStatus,
    };
    use ratatui::style::{
        Color,
        Modifier,
        Style,
    };
    use ratatui::text::Line;

    /// The light fixture: white page, near-black text, pale user surface.
    const LIGHT_THEME: &str = r##"
[palette]
bg = "#ffffff"
fg = "#202124"
comment = "#9aa0a6"
bg_user = "#f1f3f4"
bg_command = "#e8eaed"
bg_stats = "#f8f9fa"

[ui]
background = "$bg"
foreground = "$fg"
gutter = "$comment"
"##;

    /// A light theme loaded from a scratch TOML; the tempdir stays alive with
    /// the theme.
    fn light_theme(depth: ColorDepth) -> (Theme, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("light.toml");
        std::fs::write(&path, LIGHT_THEME).unwrap();
        let theme = Theme::load(Some(path.to_str().expect("utf-8 temp path")), depth);
        (theme, dir)
    }

    /// One switcher row rendered through the panel's own block chrome, so the
    /// padding columns and left bar are the ones the panel paints.
    fn rendered_row(
        theme: &Theme,
        depth: ColorDepth,
        item: &PaneRow,
        width: usize,
    ) -> Line<'static> {
        let inner = inner_width(width) as usize;
        let row = agent_row_line(item, "⠹", inner, theme, depth);
        let rows = render_block(vec![row], width, theme.user_bg, Some(theme.accent));
        rows[1].clone()
    }

    /// Every column of a rendered row with the style it is painted in.
    fn row_cells(line: &Line<'static>) -> Vec<(char, Style)> {
        line.spans
            .iter()
            .flat_map(|span| {
                let style = span.style;
                span.content.chars().map(move |ch| (ch, style))
            })
            .collect()
    }

    fn pane_row(active: bool, status: PaneStatus) -> PaneRow {
        PaneRow {
            id: PaneId::MAIN,
            title: "sub".to_string(),
            status,
            active,
        }
    }

    /// The agent on screen wears the pointer's hover surface across the whole
    /// panel row — the left bar, the padding columns and every inner column —
    /// so the selection is a full-width background, not reverse video over the
    /// label. An unselected row keeps the panel background, and the label keeps
    /// its semantic foreground without reverse video.
    #[test]
    fn the_selected_agent_row_wears_the_hover_background_across_the_panel() {
        let theme = Theme::default();
        let depth = ColorDepth::TrueColor;
        let width = 24;
        let selected = rendered_row(&theme, depth, &pane_row(true, PaneStatus::Running), width);
        let unselected = rendered_row(&theme, depth, &pane_row(false, PaneStatus::Running), width);

        let selected_bg = hover_bg(theme.user_bg, theme.background, depth);
        assert_ne!(
            selected_bg, theme.user_bg,
            "the selection has to differ from the panel surface"
        );
        let cells = row_cells(&selected);
        assert_eq!(cells.len(), width, "the row fills the panel width");
        for (col, cell) in cells.iter().enumerate() {
            assert_eq!(cell.1.bg, Some(selected_bg), "selected row column {col}");
        }
        // The width edges: the left bar (0) and left pad (1), the first and
        // last columns of the content area (BLOCK_PAD_X and
        // width - BLOCK_PAD_X - 1), and the two right padding columns.
        for col in [
            0,
            1,
            BLOCK_PAD_X,
            width - BLOCK_PAD_X - 1,
            width - BLOCK_PAD_X,
            width - 1,
        ] {
            assert_eq!(
                cells[col].1.bg,
                Some(selected_bg),
                "selected row edge column {col}"
            );
        }
        let label = cells[BLOCK_PAD_X].1;
        assert_eq!(label.fg, Some(theme.accent), "the label keeps its colour");
        assert!(label.add_modifier.contains(Modifier::BOLD));
        assert!(
            !label.add_modifier.contains(Modifier::REVERSED),
            "the background is the signal, not reverse video: {label:?}"
        );

        let cells = row_cells(&unselected);
        assert_eq!(cells.len(), width);
        for (col, cell) in cells.iter().enumerate() {
            assert_eq!(
                cell.1.bg,
                Some(theme.user_bg),
                "unselected row column {col}"
            );
        }
        assert_eq!(cells[BLOCK_PAD_X].1.fg, Some(theme.accent));
        assert!(
            !cells[BLOCK_PAD_X]
                .1
                .add_modifier
                .contains(Modifier::REVERSED),
            "an unselected row is never reversed"
        );
    }

    /// A selected agent keeps its semantic foreground in both the dark and the
    /// light theme — `success` for a finished agent, `accent` for a running one
    /// — while the whole row wears the hover surface.
    #[test]
    fn the_selected_agent_row_keeps_its_status_colour_in_the_dark_and_light_themes() {
        let depth = ColorDepth::TrueColor;
        let (light, _guard) = light_theme(depth);
        let width = 24;
        for (name, theme, status) in [
            ("dark", Theme::default(), PaneStatus::Done),
            ("light", light, PaneStatus::Running),
        ] {
            let selected = rendered_row(&theme, depth, &pane_row(true, status), width);
            let selected_bg = hover_bg(theme.user_bg, theme.background, depth);
            assert_ne!(selected_bg, theme.user_bg, "{name}: the selection shows");
            let cells = row_cells(&selected);
            for (col, cell) in cells.iter().enumerate() {
                assert_eq!(
                    cell.1.bg,
                    Some(selected_bg),
                    "{name}: selected row column {col}"
                );
            }
            let style = cells[BLOCK_PAD_X].1;
            let expected = match status {
                PaneStatus::Done => theme.success,
                _ => theme.accent,
            };
            assert_eq!(style.fg, Some(expected), "{name}: label foreground");
        }
    }

    /// With no colour to show (`--color never` / `NO_COLOR`) every foreground
    /// and background is reset on the way out, so the selected agent row falls
    /// back to reverse video — the one marker a monochrome frame still paints —
    /// and an unselected row is never reversed.
    #[test]
    fn the_selected_agent_row_is_reversed_when_colour_is_reset() {
        let theme = Theme::default();
        let depth = ColorDepth::None;
        let width = 24;
        let selected = rendered_row(&theme, depth, &pane_row(true, PaneStatus::Running), width);
        let unselected = rendered_row(&theme, depth, &pane_row(false, PaneStatus::Running), width);

        let cells = row_cells(&selected);
        assert_eq!(cells.len(), width);
        let label = cells[BLOCK_PAD_X].1;
        assert!(
            label.add_modifier.contains(Modifier::REVERSED),
            "the selected row falls back to reverse video: {label:?}"
        );
        assert!(label.add_modifier.contains(Modifier::BOLD));

        let cells = row_cells(&unselected);
        for (col, cell) in cells.iter().enumerate() {
            assert!(
                !cell.1.add_modifier.contains(Modifier::REVERSED),
                "unselected row column {col} is not reversed"
            );
        }
    }

    /// The theme's hover surface reads against the panel background, and the
    /// pointer's hover shifts it once more so the selection stays visible under
    /// the pointer, in the dark and light themes at every depth that paints
    /// colour — 16 colours included, where the shift has to change the palette
    /// entry to show. This exercises `theme.rs`'s hover functions, not the
    /// panel wiring.
    #[test]
    fn the_hover_shift_shows_over_the_selected_surface_in_both_themes() {
        let (light, _guard) = light_theme(ColorDepth::TrueColor);
        for (name, theme) in [("dark", Theme::default()), ("light", light)] {
            for depth in [
                ColorDepth::TrueColor,
                ColorDepth::Ansi256,
                ColorDepth::Ansi16,
            ] {
                let selected = hover_bg(theme.user_bg, theme.background, depth);
                let hovered = hover_bg(selected, theme.background, depth);
                assert_ne!(
                    capr::map_color(selected, depth),
                    capr::map_color(theme.user_bg, depth),
                    "{name} at {depth:?}: the selected row shows against the panel"
                );
                assert_ne!(
                    capr::map_color(hovered, depth),
                    capr::map_color(selected, depth),
                    "{name} at {depth:?}: hovering the selected row shifts it again"
                );
            }
            // At `ColorDepth::None` no colour survives the sanitize pass, so
            // the selection is carried by the reverse-video fallback instead
            // (see `the_selected_agent_row_is_reversed_when_colour_is_reset`).
            let selected = hover_bg(theme.user_bg, theme.background, ColorDepth::None);
            assert_eq!(
                capr::map_color(selected, ColorDepth::None),
                Color::Reset,
                "{name}: no colour survives at ColorDepth::None"
            );
        }
    }

    /// The TODO panel groups by status: in-progress on top, pending next, then
    /// completed, then cancelled — and stable within each group. A cancelled
    /// item listed before a completed one still sorts after it; an unknown
    /// status sorts with the pending ones.
    #[test]
    fn todos_sort_in_progress_then_pending_then_completed_then_cancelled() {
        let mut rows = [
            ("cancelled c", "cancelled"),
            ("done a", "completed"),
            ("pending a", "pending"),
            ("active", "in_progress"),
            ("mystery", "weird"),
            ("done b", "completed"),
            ("pending b", "pending"),
        ];
        rows.sort_by_key(|(_, status)| todo_sort_key(status));
        let order: Vec<&str> = rows.iter().map(|(c, _)| *c).collect();
        assert_eq!(
            order,
            vec![
                "active",
                "pending a",
                "mystery",
                "pending b",
                "done a",
                "done b",
                "cancelled c",
            ]
        );
    }

    /// The agent panel groups: main on top, running/idle in the middle, finished
    /// (Done) at the bottom — stable within each group.
    #[test]
    fn agents_sort_main_then_running_then_done() {
        let row = |id: PaneId, status: PaneStatus| PaneRow {
            id,
            title: String::new(),
            status,
            active: false,
        };
        let mut rows = [
            row(PaneId(1), PaneStatus::Done),
            row(PaneId(2), PaneStatus::Running),
            row(PaneId::MAIN, PaneStatus::Idle),
            row(PaneId(3), PaneStatus::Idle),
            row(PaneId(4), PaneStatus::Done),
        ];
        rows.sort_by_key(agent_sort_key);
        let order: Vec<PaneId> = rows.iter().map(|r| r.id).collect();
        assert_eq!(
            order,
            vec![
                PaneId::MAIN,
                PaneId(2), // running
                PaneId(3), // idle (not finished) stays with the middle group
                PaneId(1), // done
                PaneId(4),
            ]
        );
    }

    /// Rows past the panel's height scroll off the top, newest at the bottom.
    #[test]
    fn scroll_pins_the_newest_agent_to_the_bottom() {
        assert_eq!(subagent_scroll(2, 4), 0, "content fits");
        assert_eq!(subagent_scroll(0, 4), 0, "empty");
        assert_eq!(subagent_scroll(6, 4), 2, "two oldest scrolled off");
    }
}
