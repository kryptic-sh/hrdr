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
    /// by columns, not chars, or it wraps and shifts every row below it — and
    /// the columns go to the type first, so the name is what takes the cut.
    #[test]
    fn an_agent_row_title_is_cut_to_columns() {
        use unicode_width::UnicodeWidthStr;
        let parts =
            super::agent_row_title("⠹", "explorer", "日本語のとても長いサブエージェント名", 20);
        let title = parts.concat();
        assert_eq!(
            UnicodeWidthStr::width(title.as_str()),
            20,
            "{title:?} fills the row's columns"
        );
        assert_eq!(parts[0], "⠹ ");
        assert_eq!(parts[1], "explorer · ", "the type is never the part cut");
        assert_eq!(parts[2], "日本語…", "the name takes the ellipsis");
    }

    /// A panel too narrow for the type keeps what fits of the type alone: the
    /// name is what gets no room, never the other way round.
    #[test]
    fn a_panel_narrower_than_the_type_cuts_the_type_and_drops_the_name() {
        let parts = super::agent_row_title("⠹", "explorer", "audit the auth module", 8);
        assert_eq!(parts, ["⠹ ", "explo…", ""]);
    }

    /// The built-in main agent's type is its name: the row reads `main`, not
    /// `main · main`.
    #[test]
    fn a_type_that_is_the_name_is_shown_once() {
        assert_eq!(
            super::agent_row_title("⠹", "main", "main", 20),
            ["⠹ ", "", "main"]
        );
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
        SUBAGENT_PANEL_MAX_ROWS,
        agent_panel_rows,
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
        let rows = render_block(
            vec![row],
            width,
            theme.user_bg,
            Some(theme.accent),
            crate::app::LayoutStyle::Comfy,
        );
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
            kind: "subagent".to_string(),
            title: "sub".to_string(),
            status,
            active,
        }
    }

    /// The row's text, span by span, so a test names the exact columns a row
    /// shows and which span carries which style.
    fn row_spans(
        theme: &Theme,
        depth: ColorDepth,
        item: &PaneRow,
        inner: usize,
    ) -> Vec<(String, Style)> {
        agent_row_line(item, "⠹", inner, theme, depth)
            .spans
            .iter()
            .map(|span| (span.content.to_string(), span.style))
            .collect()
    }

    /// Every switcher row names the agent's type beside its name: the profile it
    /// runs as, `main` for the built-in main agent, and `subagent` for a `task`
    /// call that named no profile.
    #[test]
    fn an_agent_row_shows_each_agents_type_beside_its_name() {
        let theme = Theme::default();
        let depth = ColorDepth::TrueColor;
        let row = |kind: &str, title: &str| PaneRow {
            id: PaneId(1),
            kind: kind.to_string(),
            title: title.to_string(),
            status: PaneStatus::Running,
            active: false,
        };
        let text = |kind: &str, title: &str| {
            row_spans(&theme, depth, &row(kind, title), 40)
                .iter()
                .map(|(text, _)| text.as_str())
                .collect::<String>()
        };
        assert_eq!(
            text("main", "main"),
            "⠹ main",
            "the built-in main agent's type is its own name, shown once"
        );
        assert_eq!(text("reviewer", "main"), "⠹ reviewer · main");
        assert_eq!(
            text("explorer", "audit the auth module"),
            "⠹ explorer · audit the auth module"
        );
        assert_eq!(
            text("subagent", "fix the build"),
            "⠹ subagent · fix the build"
        );
    }

    /// The type is secondary text: painted in the theme's muted colour, while
    /// the marker and the name keep the row's status colour and weight.
    #[test]
    fn the_agents_type_is_painted_in_the_secondary_colour() {
        let theme = Theme::default();
        let item = PaneRow {
            id: PaneId(1),
            kind: "explorer".to_string(),
            title: "audit the auth module".to_string(),
            status: PaneStatus::Done,
            active: false,
        };
        let spans = row_spans(&theme, ColorDepth::TrueColor, &item, 40);
        let texts: Vec<&str> = spans.iter().map(|(text, _)| text.as_str()).collect();
        assert_eq!(
            texts,
            vec!["✓ ", "explorer · ", "audit the auth module"],
            "the marker, the type and the name, in that column order"
        );
        let kind = spans[1].1;
        assert_eq!(
            kind.fg,
            Some(theme.muted),
            "the type is secondary text: {kind:?}"
        );
        assert!(
            !kind.add_modifier.contains(Modifier::BOLD),
            "the type does not compete with the bold name: {kind:?}"
        );
        assert_eq!(
            spans[0].1.fg,
            Some(theme.success),
            "the marker keeps status"
        );
        let name = spans[2].1;
        assert_eq!(
            name.fg,
            Some(theme.success),
            "the name keeps its status colour: {name:?}"
        );
        assert!(name.add_modifier.contains(Modifier::BOLD));
    }

    /// The type stays readable on the selected row too: the row's surface is
    /// lifted to the hover colour, and the type still clears the readable
    /// contrast on it in both bundled themes.
    #[test]
    fn the_agents_type_stays_readable_on_the_selected_rows_hover_surface() {
        let depth = ColorDepth::TrueColor;
        let (light, _guard) = light_theme(depth);
        for (name, theme) in [("dark", Theme::default()), ("light", light)] {
            let item = PaneRow {
                id: PaneId(1),
                kind: "explorer".to_string(),
                title: "audit the auth module".to_string(),
                status: PaneStatus::Running,
                active: true,
            };
            let spans = row_spans(&theme, depth, &item, 40);
            let (Some(Color::Rgb(fr, fg, fb)), Some(Color::Rgb(br, bg_r, bb))) =
                (spans[1].1.fg, spans[1].1.bg)
            else {
                panic!("{name}: the type is painted in RGB on an RGB surface: {spans:?}");
            };
            assert_eq!(
                spans[1].1.bg, spans[0].1.bg,
                "{name}: the type rides the row's own surface"
            );
            let ratio = crate::contrast::contrast_ratio((fr, fg, fb), (br, bg_r, bb));
            assert!(
                ratio >= crate::contrast::MIN_TEXT_CONTRAST,
                "{name}: the type reads at {ratio:.2}:1 on the selected row"
            );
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
            kind: String::new(),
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

    /// An agent row for the ordering tests: the type is what grouping reads,
    /// and the id is what a click on the row switches to.
    fn agent_row(id: PaneId, kind: &str, status: PaneStatus) -> PaneRow {
        PaneRow {
            id,
            kind: kind.to_string(),
            title: String::new(),
            status,
            active: false,
        }
    }

    /// The ordered rows as `(id, type)` pairs, so a test names both which agent
    /// sits on each row and which group that row belongs to.
    fn ordered_agents(rows: Vec<PaneRow>) -> Vec<(PaneId, String)> {
        agent_panel_rows(rows)
            .into_iter()
            .map(|row| (row.id, row.kind))
            .collect()
    }

    /// The agent panel groups by type in first-appearance order: a type's block
    /// sits where its oldest agent was spawned, main pinned on top.
    #[test]
    fn agent_groups_appear_in_first_appearance_order() {
        let ordered = ordered_agents(vec![
            agent_row(PaneId::MAIN, "main", PaneStatus::Idle),
            agent_row(PaneId(1), "coder", PaneStatus::Running),
            agent_row(PaneId(2), "reviewer", PaneStatus::Running),
            agent_row(PaneId(3), "coder", PaneStatus::Running),
        ]);
        let expected: Vec<(PaneId, String)> = vec![
            (PaneId::MAIN, "main".to_string()),
            (PaneId(1), "coder".to_string()),
            (PaneId(3), "coder".to_string()),
            (PaneId(2), "reviewer".to_string()),
        ];
        assert_eq!(ordered, expected);
    }

    /// A group whose oldest agent has finished (Done) keeps its place in the
    /// list while that agent sorts to the end of its own group.
    #[test]
    fn a_finished_oldest_agent_keeps_its_group_in_place() {
        let ordered = ordered_agents(vec![
            agent_row(PaneId::MAIN, "main", PaneStatus::Idle),
            agent_row(PaneId(1), "coder", PaneStatus::Done),
            agent_row(PaneId(2), "reviewer", PaneStatus::Running),
            agent_row(PaneId(3), "coder", PaneStatus::Running),
        ]);
        let expected: Vec<(PaneId, String)> = vec![
            (PaneId::MAIN, "main".to_string()),
            (PaneId(3), "coder".to_string()),
            (PaneId(1), "coder".to_string()),
            (PaneId(2), "reviewer".to_string()),
        ];
        assert_eq!(ordered, expected);
    }

    /// A type not seen before is appended below the groups already listed, even
    /// when its first agent spawned before a later agent of an older group.
    #[test]
    fn a_new_type_appends_below_the_groups_already_listed() {
        let ordered = ordered_agents(vec![
            agent_row(PaneId::MAIN, "main", PaneStatus::Idle),
            agent_row(PaneId(1), "coder", PaneStatus::Running),
            agent_row(PaneId(2), "reviewer", PaneStatus::Running),
            agent_row(PaneId(3), "explorer", PaneStatus::Running),
            agent_row(PaneId(4), "coder", PaneStatus::Running),
        ]);
        let expected: Vec<(PaneId, String)> = vec![
            (PaneId::MAIN, "main".to_string()),
            (PaneId(1), "coder".to_string()),
            (PaneId(4), "coder".to_string()),
            (PaneId(2), "reviewer".to_string()),
            (PaneId(3), "explorer".to_string()),
        ];
        assert_eq!(ordered, expected);
    }

    /// Inside a group the rule is the panel's usual one: running and idle
    /// before Done, stable by spawn order (an idle agent is not finished).
    #[test]
    fn a_group_runs_running_and_idle_before_done_in_spawn_order() {
        let ordered = ordered_agents(vec![
            agent_row(PaneId::MAIN, "main", PaneStatus::Idle),
            agent_row(PaneId(1), "coder", PaneStatus::Done),
            agent_row(PaneId(2), "coder", PaneStatus::Running),
            agent_row(PaneId(3), "coder", PaneStatus::Idle),
            agent_row(PaneId(4), "coder", PaneStatus::Done),
            agent_row(PaneId(5), "coder", PaneStatus::Running),
        ]);
        let expected: Vec<(PaneId, String)> = vec![
            (PaneId::MAIN, "main".to_string()),
            (PaneId(2), "coder".to_string()),
            (PaneId(3), "coder".to_string()),
            (PaneId(5), "coder".to_string()),
            (PaneId(1), "coder".to_string()),
            (PaneId(4), "coder".to_string()),
        ];
        assert_eq!(ordered, expected);
    }

    /// Main is pinned first whatever type it runs as, and its own type never
    /// takes a group rank from the sub-agents: a sub-agent sharing main's
    /// profile still groups by where its own oldest agent spawned.
    #[test]
    fn main_is_pinned_first_and_its_kind_never_claims_a_group() {
        let ordered = ordered_agents(vec![
            agent_row(PaneId::MAIN, "reviewer", PaneStatus::Running),
            agent_row(PaneId(1), "coder", PaneStatus::Running),
            agent_row(PaneId(2), "reviewer", PaneStatus::Running),
            agent_row(PaneId(3), "reviewer", PaneStatus::Running),
        ]);
        let expected: Vec<(PaneId, String)> = vec![
            (PaneId::MAIN, "reviewer".to_string()),
            (PaneId(1), "coder".to_string()),
            (PaneId(2), "reviewer".to_string()),
            (PaneId(3), "reviewer".to_string()),
        ];
        assert_eq!(ordered, expected);
    }

    /// Past the panel's row budget the oldest rows of the grouped list drop off
    /// the top, and each drawn row's id still names the agent on that row — the
    /// click-target mapping is the drawn order, one for one.
    #[test]
    fn the_window_drops_the_oldest_grouped_rows_and_keeps_the_row_ids_aligned() {
        let mut rows = vec![agent_row(PaneId::MAIN, "main", PaneStatus::Idle)];
        for n in 1..=19 {
            let kind = match n % 2 {
                1 => "coder",
                _ => "reviewer",
            };
            rows.push(agent_row(PaneId(n), kind, PaneStatus::Running));
        }
        let ordered = agent_panel_rows(rows);
        let grouped: Vec<PaneId> = ordered.iter().map(|row| row.id).collect();
        assert_eq!(
            grouped,
            vec![
                PaneId::MAIN,
                PaneId(1),
                PaneId(3),
                PaneId(5),
                PaneId(7),
                PaneId(9),
                PaneId(11),
                PaneId(13),
                PaneId(15),
                PaneId(17),
                PaneId(19),
                PaneId(2),
                PaneId(4),
                PaneId(6),
                PaneId(8),
                PaneId(10),
                PaneId(12),
                PaneId(14),
                PaneId(16),
                PaneId(18),
            ],
            "the grouped order before the window"
        );

        let scroll = subagent_scroll(ordered.len(), SUBAGENT_PANEL_MAX_ROWS) as usize;
        assert_eq!(scroll, 2, "two oldest rows of the grouped list drop off");
        let drawn: Vec<PaneId> = ordered.iter().skip(scroll).map(|row| row.id).collect();
        assert_eq!(drawn.len(), SUBAGENT_PANEL_MAX_ROWS as usize);
        assert_eq!(
            drawn,
            vec![
                PaneId(3),
                PaneId(5),
                PaneId(7),
                PaneId(9),
                PaneId(11),
                PaneId(13),
                PaneId(15),
                PaneId(17),
                PaneId(19),
                PaneId(2),
                PaneId(4),
                PaneId(6),
                PaneId(8),
                PaneId(10),
                PaneId(12),
                PaneId(14),
                PaneId(16),
                PaneId(18),
            ],
            "the drawn rows: the coders keep their order and the reviewers \
             follow, with main and the first coder scrolled off the top"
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
