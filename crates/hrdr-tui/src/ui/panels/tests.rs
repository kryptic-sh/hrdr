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
        agent_panel_rows,
        agent_row_line,
        agent_sort_key,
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

    /// The grouped order of a long list is the same one a short list gets: main
    /// pinned first, then one block per agent type, every row keeping its own id.
    /// The panel's window slides over this list rather than reordering it, so a
    /// drawn row always names the agent on that row.
    #[test]
    fn the_grouped_order_keeps_every_agents_row_and_id_aligned() {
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
            "the grouped order, every agent once and each with its own id"
        );
    }
}

#[cfg(test)]
mod panel_window_tests {
    use super::{
        LIVE_PANEL_MAX_ROWS,
        PanelBody,
        PanelId,
        PanelWindow,
        panel_window,
        window_body,
    };
    use crate::app::App;
    use crate::theme::Theme;
    use ratatui::text::{
        Line,
        Span,
    };

    /// A panel body of `total` plain rows, each carrying the hit that names its
    /// index, so a test can read back which rows were drawn and what a click on
    /// each of them does.
    fn body(id: PanelId, total: usize, follow: usize) -> PanelBody {
        PanelBody {
            id,
            lines: (0..total)
                .map(|row| Line::from(Span::raw(format!("row {row}"))))
                .collect(),
            hits: (0..total).map(|row| (row, hit_for(row))).collect(),
            follow,
        }
    }

    /// The click target a body row carries in these tests: its own index,
    /// spelled as the background id a click would open.
    fn hit_for(row: usize) -> crate::ui::RowHit {
        crate::ui::RowHit::Background(row as u64, None)
    }

    /// The text of a line, for the header assertions.
    fn text(line: &Line<'static>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    /// The rows a window draws, by their own text, header excluded.
    fn drawn_rows(
        id: PanelId,
        total: usize,
        follow: usize,
        offset: Option<usize>,
    ) -> (Vec<String>, Vec<(usize, crate::ui::RowHit)>) {
        let window = panel_window(total, follow, offset, LIVE_PANEL_MAX_ROWS);
        let body = body(id, total, follow);
        let (lines, hits) = window_body(body, window, 60, &Theme::default());
        assert!(
            lines.len() <= LIVE_PANEL_MAX_ROWS,
            "the window never draws more than the cap: {lines:?}"
        );
        let skip = usize::from(window.capped);
        let rows = lines[skip..].iter().map(text).collect();
        (rows, hits)
    }

    /// A list that fits the panel is the panel it always was: every row, in
    /// order, and no header row taking one of them.
    #[test]
    fn a_list_that_fits_draws_every_row_with_no_header() {
        let window = panel_window(LIVE_PANEL_MAX_ROWS, 0, None, LIVE_PANEL_MAX_ROWS);
        assert!(!window.capped, "nothing is hidden");
        assert_eq!((window.start, window.visible), (0, LIVE_PANEL_MAX_ROWS));

        let (rows, hits) = drawn_rows(PanelId::Agents, LIVE_PANEL_MAX_ROWS, 0, None);
        assert_eq!(rows.len(), LIVE_PANEL_MAX_ROWS, "{rows:?}");
        assert_eq!(rows[0], "row 0");
        assert_eq!(
            hits,
            (0..LIVE_PANEL_MAX_ROWS)
                .map(|row| (row, hit_for(row)))
                .collect::<Vec<_>>(),
            "no header shifts the hits"
        );
        // A body shorter than the cap has no row budget spent on it either.
        let (rows, _) = drawn_rows(PanelId::Todo, 2, 0, None);
        assert_eq!(rows, vec!["row 0".to_string(), "row 1".to_string()]);
    }

    /// A list longer than the panel spends one of its rows on the header and
    /// draws the rest of the budget: the panel's height is the same however long
    /// the list is, and the header names the rows of the total it is showing.
    #[test]
    fn a_long_list_caps_its_height_and_its_header_names_the_hidden_rows() {
        let window = panel_window(12, 0, None, LIVE_PANEL_MAX_ROWS);
        assert!(window.capped, "twelve rows do not fit five");
        assert_eq!(window.visible, LIVE_PANEL_MAX_ROWS - 1);

        let body = body(PanelId::Agents, 12, 0);
        let (lines, _) = window_body(body, window, 60, &Theme::default());
        assert_eq!(lines.len(), LIVE_PANEL_MAX_ROWS, "{lines:?}");
        assert_eq!(
            text(&lines[0]),
            format!("agents 1–{} of 12", LIVE_PANEL_MAX_ROWS - 1),
            "the header names the window and the whole list"
        );
        assert_eq!(text(&lines[1]), "row 0", "the rows follow the header");

        // The header is muted, like the panel's other secondary text.
        let style = lines[0].spans[0].style;
        assert_eq!(style.fg, Some(Theme::default().muted));
        assert_eq!(style.bg, Some(Theme::default().user_bg));
    }

    /// While the reader has not scrolled a panel it follows the active row: the
    /// window moves so the agent on screen, the in-progress todo or the newest
    /// command is in view, and it sits at the bottom of the window when it can.
    #[test]
    fn following_keeps_the_active_row_in_the_window() {
        let window = panel_window(12, 7, None, LIVE_PANEL_MAX_ROWS);
        assert!(window.capped);
        assert_eq!(window.start, 4, "rows 5–8 of 12, the active row last");
        let (rows, hits) = drawn_rows(PanelId::Agents, 12, 7, None);
        assert_eq!(
            rows,
            vec!["row 4", "row 5", "row 6", "row 7"],
            "the window holds the active row"
        );
        assert_eq!(
            hits,
            vec![
                (1, hit_for(4)),
                (2, hit_for(5)),
                (3, hit_for(6)),
                (4, hit_for(7)),
            ],
            "a click on a drawn row names that row, header included"
        );

        // An active row near the ends clamps the window inside the body instead
        // of running off it.
        assert_eq!(panel_window(12, 0, None, LIVE_PANEL_MAX_ROWS).start, 0);
        assert_eq!(panel_window(12, 1, None, LIVE_PANEL_MAX_ROWS).start, 0);
        assert_eq!(panel_window(12, 11, None, LIVE_PANEL_MAX_ROWS).start, 8);
    }

    /// A scrolled panel draws the rows the reader scrolled to, whatever the
    /// active row is, and clamps at both ends of the list.
    #[test]
    fn scrolling_draws_the_rows_the_reader_scrolled_to() {
        // Following would put the window on the active row (row 10); a scroll
        // offset replaces that, not blends with it.
        let (rows, hits) = drawn_rows(PanelId::Todo, 12, 10, Some(2));
        assert_eq!(rows, vec!["row 2", "row 3", "row 4", "row 5"]);
        assert_eq!(
            hits.first(),
            Some(&(1, hit_for(2))),
            "the first drawn row is the second of the body, under the header"
        );

        let window = panel_window(12, 10, Some(11), LIVE_PANEL_MAX_ROWS);
        assert_eq!(
            window.start, 8,
            "an offset past the end clamps to the last page"
        );
        assert_eq!(panel_window(12, 10, Some(0), LIVE_PANEL_MAX_ROWS).start, 0);
        let base = PanelWindow {
            start: 0,
            visible: 0,
            capped: true,
        };
        assert_eq!(
            panel_window(12, 10, Some(0), LIVE_PANEL_MAX_ROWS),
            PanelWindow {
                start: 0,
                visible: LIVE_PANEL_MAX_ROWS - 1,
                ..base
            }
        );
    }

    /// Scrolling a panel one row at a time moves its window one row, and the
    /// rows it draws are a rolling window: the hits keep naming the drawn rows
    /// however far it has moved.
    #[test]
    fn every_scroll_step_draws_the_next_window_of_rows() {
        for start in 0..=8 {
            let (rows, hits) = drawn_rows(PanelId::Background, 12, 0, Some(start));
            assert_eq!(
                rows,
                (start..start + LIVE_PANEL_MAX_ROWS - 1)
                    .map(|row| format!("row {row}"))
                    .collect::<Vec<_>>(),
                "window at {start}"
            );
            assert_eq!(
                hits,
                (0..LIVE_PANEL_MAX_ROWS - 1)
                    .map(|i| (i + 1, hit_for(start + i)))
                    .collect::<Vec<_>>(),
                "hits at {start}"
            );
        }
    }

    /// Each panel's header leads with its own name, so a capped panel says which
    /// list the hidden rows belong to.
    #[test]
    fn each_panel_names_itself_in_its_header() {
        for (id, title) in [
            (PanelId::Todo, "todo"),
            (PanelId::Agents, "agents"),
            (PanelId::Background, "background"),
        ] {
            let window = panel_window(9, 0, None, LIVE_PANEL_MAX_ROWS);
            let (lines, _) = window_body(body(id, 9, 0), window, 60, &Theme::default());
            assert!(
                text(&lines[0]).starts_with(&format!("{title} 1–")),
                "{title}: {:?}",
                text(&lines[0])
            );
        }
    }

    /// A row of the body that the window hides publishes no hit: a click on a
    /// drawn row must never fire the action of a row that is not on screen.
    #[test]
    fn hidden_rows_publish_no_hits() {
        let window = panel_window(12, 0, Some(4), LIVE_PANEL_MAX_ROWS);
        let (lines, hits) =
            window_body(body(PanelId::Agents, 12, 0), window, 60, &Theme::default());
        assert_eq!(lines.len(), 5);
        assert!(
            hits.iter()
                .all(|(row, hit)| *row < lines.len() && *hit == hit_for(row - 1 + 4)),
            "every hit names a drawn row and its own action: {hits:?}"
        );
        assert_eq!(hits.len(), LIVE_PANEL_MAX_ROWS - 1);
        // The first four rows have scrolled out; none of them is clickable now.
        assert!(
            hits.iter()
                .all(|(_, hit)| matches!(hit, crate::ui::RowHit::Background(id, _) if *id >= 4)),
            "{hits:?}"
        );
    }

    /// The todo panel's follow row is the task being worked on: with a goal row
    /// above it, the panel names the in-progress row, not the top of the list.
    #[test]
    fn the_todo_panel_follows_the_task_in_progress() {
        let tmp = tempfile::tempdir().expect("temporary cwd");
        let mut app = App::new(
            hrdr_agent::AgentConfig {
                base_url: "http://127.0.0.1:1/v1".to_string(),
                model: "local://test-model".parse().expect("test model"),
                cwd: tmp.path().to_path_buf(),
                sandbox: hrdr_tools::SandboxMode::None,
                ..Default::default()
            },
            hrdr_app::UiConfig {
                auto_resume: false,
                ..Default::default()
            },
            "logo",
        )
        .expect("test app");
        *app.goal.lock().expect("goal lock") = Some(hrdr_agent::Goal::new("ship it".to_string()));
        *app.todos.lock().expect("todo lock") = vec![
            hrdr_agent::Todo {
                content: "waiting".to_string(),
                id: 1,
                status: "pending".to_string(),
                evidence: None,
                waits_on: None,
            },
            hrdr_agent::Todo {
                content: "being worked on".to_string(),
                id: 2,
                status: "in_progress".to_string(),
                evidence: None,
                waits_on: None,
            },
        ];

        app.sync_panes();
        let body = super::super::todo_lines(&app, 60).expect("a todo panel");
        assert_eq!(body.id, PanelId::Todo);
        assert_eq!(
            body.follow, 1,
            "the goal row is above the task being worked on"
        );
        assert!(
            text(&body.lines[body.follow]).contains("being worked on"),
            "the followed row is the in-progress task: {:?}",
            text(&body.lines[body.follow])
        );
    }
}

#[cfg(test)]
mod working_line_tests {
    use super::*;

    /// How long the turn's pinned wall clock has run: just past a whole second,
    /// so the row reads `6s` (`human_duration` rounds up) and the spinner's
    /// step still has most of its time left before it advances.
    const PINNED_MS: u64 = 5_010;

    /// A test app with a turn open on the main pane and its wall clock pinned.
    fn app_in_turn() -> (tempfile::TempDir, App) {
        let tmp = tempfile::tempdir().expect("temporary cwd");
        let mut app = App::new(
            hrdr_agent::AgentConfig {
                base_url: "http://127.0.0.1:1/v1".to_string(),
                model: "local://test-model".parse().expect("test model"),
                cwd: tmp.path().to_path_buf(),
                sandbox: hrdr_tools::SandboxMode::None,
                ..Default::default()
            },
            hrdr_app::UiConfig {
                auto_resume: false,
                ..Default::default()
            },
            "logo",
        )
        .expect("test app");
        app.transcript_mut().clear();
        app.registry.begin_turn(hrdr_agent::MAIN_KEY);
        pin_clock(&app);
        app.sync_panes();
        (tmp, app)
    }

    /// Pin the turn's start so the row's wall time is fixed at `6s`.
    fn pin_clock(app: &App) {
        app.registry.update(hrdr_agent::MAIN_KEY, |entry| {
            entry.turn.started =
                Some(std::time::Instant::now() - std::time::Duration::from_millis(PINNED_MS));
        });
    }

    /// Record one of the main agent's events and bring the pane up to date, the
    /// way the turn loop does, with the clock re-pinned first so the row the
    /// test reads off is the one the pin describes.
    fn record(app: &mut App, ev: hrdr_agent::AgentEvent) {
        app.registry.record(hrdr_agent::MAIN_KEY, ev);
        pin_clock(app);
        app.sync_panes();
    }

    /// The working row for the main pane at `width`.
    fn row(app: &App, width: u16) -> String {
        working_line(app, app.panes.active_pane(), width)
    }

    /// What the row says after its spinner frame, asserting the frame is one:
    /// the frame rides the wall clock, so the text after it is what a test
    /// pins.
    fn after_frame(row: &str) -> &str {
        let mut chars = row.chars();
        assert_eq!(chars.next(), Some(' '), "the row leads with a space");
        let frame = chars.next().expect("a spinner frame follows it");
        assert!(
            ('\u{2800}'..='\u{28FF}').contains(&frame),
            "a braille spinner frame, got {frame:?} in {row:?}"
        );
        chars
            .as_str()
            .strip_prefix(' ')
            .expect("a space follows the frame")
    }

    /// Every `(width, text after the frame)` a row renders at that width: the
    /// row is one line at each, so the layout never moves between them.
    fn assert_ladder(app: &App, ladder: &[(u16, &str)]) {
        for (width, tail) in ladder {
            let line = row(app, *width);
            assert!(
                !line.contains('\n'),
                "the row stays one line at {width}: {line:?}"
            );
            assert_eq!(after_frame(&line), *tail, "the row at {width} columns");
        }
    }

    /// Waiting for the round's first token: the row names the model, and gives
    /// up the Esc hint first, then the model's name, then the word itself.
    #[test]
    fn the_waiting_row_names_the_model_then_shortens_to_the_phase() {
        let (_tmp, app) = app_in_turn();
        assert_ladder(
            &app,
            &[
                (120, "waiting for test-model… · 6s · Esc Esc to stop"),
                (49, "waiting for test-model… · 6s · Esc Esc to stop"),
                (48, "waiting for test-model… · 6s"),
                (31, "waiting for test-model… · 6s"),
                (30, "waiting… · 6s"),
                (16, "waiting… · 6s"),
                (15, "waiting… · …"),
            ],
        );
    }

    /// A turn waiting on the model or writing text has no member in flight: the
    /// summary line stays closed while the turn status row names the phase.
    #[test]
    fn the_turn_status_row_names_the_phase_while_the_summary_stays_closed() {
        let (_tmp, mut app) = app_in_turn();
        app.transcript_mut().push(Entry::now(EntryKind::Tool {
            id: "a".into(),
            name: "shell".into(),
            args: r#"{"command":"ls"}"#.into(),
            result: String::new(),
            ok: true,
            done: true,
        }));
        let transcript = app.transcript().to_vec();
        let section = hrdr_transcript::activity_section_at(&transcript, 0).expect("one section");
        assert_eq!(
            crate::ui::working_line::section_live_phrase(&transcript, &section, true),
            None,
            "a settled section with the turn waiting has no live tail"
        );
        assert_eq!(section.text(), "Ran 1 command");
        assert_eq!(
            after_frame(&row(&app, 120)),
            "waiting for test-model… · 6s · Esc Esc to stop",
            "the turn status row carries the phase while the summary stays closed"
        );
    }

    /// A retry the agent is sitting through is what the row says: it counts the
    /// wait down from what the agent announced, shows what is left rather than
    /// the delay it began with, and goes back to the turn's own phase once the
    /// attempt's reply lands.
    #[test]
    fn a_retrying_row_counts_the_wait_down_and_clears_when_the_attempt_lands() {
        let (_tmp, mut app) = app_in_turn();
        record(
            &mut app,
            hrdr_agent::AgentEvent::Retry(hrdr_agent::RetryNotice {
                cause: "rate limited (HTTP 429)".to_string(),
                delay: std::time::Duration::from_secs(31),
                attempt: 2,
                max_attempts: 10,
            }),
        );
        assert_eq!(
            after_frame(&row(&app, 120)),
            "rate limited (HTTP 429) — retrying in 31s (attempt 2/10) · 6s · Esc Esc to stop",
            "the whole announced wait, before any of it has run"
        );

        // Nineteen seconds into the wait: the row shows the 12s left, not the
        // 31s the retry was announced with.
        let wait = app
            .panes
            .main_mut()
            .retry
            .as_mut()
            .expect("the announced wait is the pane's");
        wait.started -= std::time::Duration::from_secs(19);
        assert_ladder(
            &app,
            &[
                (
                    120,
                    "rate limited (HTTP 429) — retrying in 12s (attempt 2/10) · 6s · Esc Esc to stop",
                ),
                (
                    82,
                    "rate limited (HTTP 429) — retrying in 12s (attempt 2/10) · 6s · Esc Esc to stop",
                ),
                (
                    81,
                    "rate limited (HTTP 429) — retrying in 12s (attempt 2/10) · 6s",
                ),
                (
                    64,
                    "rate limited (HTTP 429) — retrying in 12s (attempt 2/10) · 6s",
                ),
                (63, "retrying in 12s (attempt 2/10) · 6s"),
                (39, "retrying in 12s (attempt 2/10) · 6s"),
            ],
        );

        // A wait that has run out leaves the row to the attempt it announced.
        app.panes
            .main_mut()
            .retry
            .as_mut()
            .expect("the announced wait is the pane's")
            .started -= std::time::Duration::from_secs(31);
        assert_eq!(
            after_frame(&row(&app, 120)),
            "waiting for test-model… · 6s · Esc Esc to stop",
            "the retry is over, so the row is the turn's again"
        );

        // And the attempt's own reply ends the wait for good.
        record(&mut app, hrdr_agent::AgentEvent::Text("the answer".into()));
        assert!(
            app.panes.main().retry.is_none(),
            "the reply cleared the wait"
        );
        assert_eq!(
            after_frame(&row(&app, 120)),
            "writing… · 6s · Esc Esc to stop"
        );
    }

    /// A streamed round reads `writing…`, and `thinking…` while its thought is
    /// still open — the transcript's open thought block is what tells the two
    /// apart, since reasoning and reply text arrive as the same kind of delta.
    #[test]
    fn a_streamed_round_writes_and_an_open_thought_thinks() {
        let (_tmp, mut app) = app_in_turn();
        record(&mut app, hrdr_agent::AgentEvent::Text("ok".into()));
        assert_ladder(
            &app,
            &[
                (120, "writing… · 6s · Esc Esc to stop"),
                (34, "writing… · 6s · Esc Esc to stop"),
                (33, "writing… · 6s"),
                (16, "writing… · 6s"),
            ],
        );

        record(
            &mut app,
            hrdr_agent::AgentEvent::Reasoning("let me look".into()),
        );
        assert_ladder(
            &app,
            &[
                (120, "thinking… · 6s · Esc Esc to stop"),
                (35, "thinking… · 6s · Esc Esc to stop"),
                (34, "thinking… · 6s"),
            ],
        );

        // The reply text closes the thought: writing again.
        record(&mut app, hrdr_agent::AgentEvent::Text("done".into()));
        assert_eq!(
            after_frame(&row(&app, 120)),
            "writing… · 6s · Esc Esc to stop"
        );
    }

    /// A running `shell` call is named by its own `description` — what the
    /// command does, not the command — and the row shortens description → kind
    /// → bare phase as the width runs out.
    #[test]
    fn a_running_shell_call_is_named_by_its_description() {
        let (_tmp, mut app) = app_in_turn();
        record(
            &mut app,
            hrdr_agent::AgentEvent::ToolStart {
                id: "t1".into(),
                name: "shell".into(),
                args: serde_json::json!({
                    "command": "cargo test -p hrdr-tui",
                    "description": "run the session tests",
                })
                .to_string(),
            },
        );
        assert_ladder(
            &app,
            &[
                (
                    120,
                    "running \"run the session tests\" · 6s · Esc Esc to stop",
                ),
                (
                    57,
                    "running \"run the session tests\" · 6s · Esc Esc to stop",
                ),
                (56, "running \"run the session tests\" · 6s"),
                (39, "running \"run the session tests\" · 6s"),
                (38, "running a command · 6s"),
                (25, "running a command · 6s"),
                (24, "running a tool · 6s"),
                (22, "running a tool · 6s"),
                (21, "running a tool · …"),
            ],
        );

        // A shell call with no description falls back to the kind of work, and
        // the tool's own name once the count is all the words there is room
        // for.
        let (_tmp, mut app) = app_in_turn();
        record(
            &mut app,
            hrdr_agent::AgentEvent::ToolStart {
                id: "t1".into(),
                name: "shell".into(),
                args: serde_json::json!({ "command": "cargo test" }).to_string(),
            },
        );
        assert_ladder(
            &app,
            &[
                (120, "running a command · 6s · Esc Esc to stop"),
                (43, "running a command · 6s · Esc Esc to stop"),
                (42, "running a command · 6s"),
                (25, "running a command · 6s"),
                (24, "running a tool · 6s"),
                (22, "running a tool · 6s"),
            ],
        );
        record(
            &mut app,
            hrdr_agent::AgentEvent::ToolStart {
                id: "t2".into(),
                name: "shell".into(),
                args: serde_json::json!({ "command": "cargo build" }).to_string(),
            },
        );
        assert_ladder(
            &app,
            &[
                (120, "running 2 tools: shell · 6s · Esc Esc to stop"),
                (48, "running 2 tools: shell · 6s · Esc Esc to stop"),
                (47, "running 2 tools: shell · 6s"),
                (30, "running 2 tools: shell · 6s"),
                (29, "running 2 tools · 6s"),
                (23, "running 2 tools · 6s"),
                (22, "running tools · 6s"),
                (21, "running tools · 6s"),
            ],
        );
    }

    /// A tool with no description argument is named by the tool line's own
    /// summary, behind the verb the collapsed activity summary gives it.
    #[test]
    fn a_tool_without_a_description_is_named_by_its_tool_line_summary() {
        let (_tmp, mut app) = app_in_turn();
        record(
            &mut app,
            hrdr_agent::AgentEvent::ToolStart {
                id: "e1".into(),
                name: "edit".into(),
                args: serde_json::json!({ "path": "src/lib.rs" }).to_string(),
            },
        );
        assert_ladder(
            &app,
            &[
                (120, "editing src/lib.rs · 6s · Esc Esc to stop"),
                (44, "editing src/lib.rs · 6s · Esc Esc to stop"),
                (43, "editing src/lib.rs · 6s"),
                (26, "editing src/lib.rs · 6s"),
                (25, "editing a file · 6s"),
                (22, "editing a file · 6s"),
                (21, "running a tool · …"),
            ],
        );

        // The same for a `read`: its path is the summary the tool block wears.
        let (_tmp, mut app) = app_in_turn();
        record(
            &mut app,
            hrdr_agent::AgentEvent::ToolStart {
                id: "r1".into(),
                name: "read".into(),
                args: serde_json::json!({ "path": "src/main.rs" }).to_string(),
            },
        );
        assert_eq!(
            after_frame(&row(&app, 120)),
            "reading src/main.rs · 6s · Esc Esc to stop"
        );
    }

    /// A tool outside the verb table is named by its own name — with its
    /// summary when the tool line has one (`git status --short`), without when
    /// it has none (`task`).
    #[test]
    fn a_tool_outside_the_verb_table_is_named_by_its_own_name() {
        let (_tmp, mut app) = app_in_turn();
        record(
            &mut app,
            hrdr_agent::AgentEvent::ToolStart {
                id: "g1".into(),
                name: "git".into(),
                args: serde_json::json!({ "args": ["status", "--short"] }).to_string(),
            },
        );
        assert_ladder(
            &app,
            &[
                (120, "running git status --short · 6s · Esc Esc to stop"),
                (52, "running git status --short · 6s · Esc Esc to stop"),
                (51, "running git status --short · 6s"),
                (34, "running git status --short · 6s"),
                (33, "running a tool · 6s"),
                (22, "running a tool · 6s"),
            ],
        );

        let (_tmp, mut app) = app_in_turn();
        record(
            &mut app,
            hrdr_agent::AgentEvent::ToolStart {
                id: "k1".into(),
                name: "task".into(),
                args: serde_json::json!({ "agent": "coder", "prompt": "do it" }).to_string(),
            },
        );
        assert_ladder(
            &app,
            &[
                (120, "running task · 6s · Esc Esc to stop"),
                (38, "running task · 6s · Esc Esc to stop"),
                (37, "running task · 6s"),
                (20, "running task · 6s"),
            ],
        );
    }

    /// Several calls in flight name the newest and say how many are running:
    /// the description gives way to the count, then to the bare phase.
    #[test]
    fn several_running_tools_name_the_newest_and_count_them() {
        let (_tmp, mut app) = app_in_turn();
        record(
            &mut app,
            hrdr_agent::AgentEvent::ToolStart {
                id: "r1".into(),
                name: "read".into(),
                args: serde_json::json!({ "path": "src/main.rs" }).to_string(),
            },
        );
        record(
            &mut app,
            hrdr_agent::AgentEvent::ToolStart {
                id: "s1".into(),
                name: "shell".into(),
                args: serde_json::json!({
                    "command": "cargo test",
                    "description": "run the session tests",
                })
                .to_string(),
            },
        );
        assert_ladder(
            &app,
            &[
                (
                    120,
                    "running 2 tools: \"run the session tests\" · 6s · Esc Esc to stop",
                ),
                (
                    66,
                    "running 2 tools: \"run the session tests\" · 6s · Esc Esc to stop",
                ),
                (65, "running 2 tools: \"run the session tests\" · 6s"),
                (48, "running 2 tools: \"run the session tests\" · 6s"),
                (47, "running 2 tools · 6s"),
                (23, "running 2 tools · 6s"),
                (22, "running tools · 6s"),
                (21, "running tools · 6s"),
                (20, "running tools · …"),
            ],
        );

        // The newest call is whatever started last, not the first of the two.
        record(
            &mut app,
            hrdr_agent::AgentEvent::ToolStart {
                id: "g1".into(),
                name: "grep".into(),
                args:
                    serde_json::json!({ "pattern": "working_line", "path": "crates/hrdr-tui/src" })
                        .to_string(),
            },
        );
        // And a call that returns leaves the rest counted on their own.
        record(
            &mut app,
            hrdr_agent::AgentEvent::ToolEnd {
                id: "g1".into(),
                name: "grep".into(),
                result: String::new(),
                ok: true,
            },
        );
        assert_eq!(
            after_frame(&row(&app, 120)),
            "running 2 tools: \"run the session tests\" · 6s · Esc Esc to stop"
        );
    }

    /// A model-supplied `description` is display text, not terminal bytes or
    /// unbounded width: the sanitizer keeps it to one clean line and every
    /// ladder rung is measured in display columns, so an escape sequence never
    /// reaches the row and a wide (CJK) description never overruns it.
    #[test]
    fn a_model_supplied_description_stays_one_clean_row() {
        use unicode_width::UnicodeWidthStr;

        let (_tmp, mut app) = app_in_turn();
        record(
            &mut app,
            hrdr_agent::AgentEvent::ToolStart {
                id: "s1".into(),
                name: "shell".into(),
                args: serde_json::json!({
                    "command": "cargo test",
                    "description": "run\u{1b}[2J tests\nsecond",
                })
                .to_string(),
            },
        );
        for width in [40u16, 120] {
            let line = row(&app, width);
            assert!(
                !line.contains('\u{1b}'),
                "no escape reaches the row at {width}: {line:?}"
            );
            assert!(
                !line.contains('\n'),
                "the row stays one line at {width}: {line:?}"
            );
            assert!(
                UnicodeWidthStr::width(line.as_str()) <= width as usize,
                "the row fits {width} columns: {line:?}"
            );
        }
        assert_eq!(
            after_frame(&row(&app, 120)),
            "running \"run[2J tests\" · 6s · Esc Esc to stop",
            "the sanitizer keeps the first line and drops the escape"
        );

        // `tool_display` sanitizes a shell call's description itself; a grep
        // pattern it hands back raw, so this is what proves the sanitizer call
        // in `tool_words`.
        let (_tmp, mut app) = app_in_turn();
        record(
            &mut app,
            hrdr_agent::AgentEvent::ToolStart {
                id: "g1".into(),
                name: "grep".into(),
                args: serde_json::json!({
                    "pattern": "run\u{1b}[2J tests\nsecond",
                })
                .to_string(),
            },
        );
        for width in [40u16, 120] {
            let line = row(&app, width);
            assert!(
                !line.contains('\u{1b}'),
                "no escape reaches the row at {width}: {line:?}"
            );
            assert!(
                !line.contains('\n'),
                "the row stays one line at {width}: {line:?}"
            );
            assert!(
                UnicodeWidthStr::width(line.as_str()) <= width as usize,
                "the row fits {width} columns: {line:?}"
            );
        }
        assert_eq!(
            after_frame(&row(&app, 120)),
            "searching for run[2J tests · 6s · Esc Esc to stop",
            "the pattern's escape is dropped and its newline cut"
        );

        // Sixty wide characters are 120 cells but only 60 chars: at 100 columns
        // the phrase row must lose to the kind row rather than be chosen on a
        // char count and overrun the row.
        let (_tmp, mut app) = app_in_turn();
        record(
            &mut app,
            hrdr_agent::AgentEvent::ToolStart {
                id: "s2".into(),
                name: "shell".into(),
                args: serde_json::json!({
                    "command": "cargo test",
                    "description": "测".repeat(60),
                })
                .to_string(),
            },
        );
        for width in [40u16, 100, 120] {
            let line = row(&app, width);
            assert!(
                !line.contains('\n'),
                "the row stays one line at {width}: {line:?}"
            );
            assert!(
                UnicodeWidthStr::width(line.as_str()) <= width as usize,
                "the row fits {width} columns: {line:?}"
            );
        }
        assert_eq!(
            after_frame(&row(&app, 100)),
            "running a command · 6s",
            "measured in display columns the wide phrase does not fit"
        );
    }

    /// A grep is named by its pattern and where it looked, in the activity
    /// summary's own words: `searching for <pattern> in <path>`.
    #[test]
    fn a_grep_is_named_by_its_pattern() {
        let (_tmp, mut app) = app_in_turn();
        record(
            &mut app,
            hrdr_agent::AgentEvent::ToolStart {
                id: "g1".into(),
                name: "grep".into(),
                args: serde_json::json!({
                    "pattern": "working_line",
                    "path": "crates/hrdr-tui/src",
                })
                .to_string(),
            },
        );
        assert_ladder(
            &app,
            &[
                (
                    120,
                    "searching for working_line in crates/hrdr-tui/src · 6s · Esc Esc to stop",
                ),
                (
                    79,
                    "searching for working_line in crates/hrdr-tui/src · 6s · Esc Esc to stop",
                ),
                (
                    75,
                    "searching for working_line in crates/hrdr-tui/src · 6s · Esc Esc to stop",
                ),
                (74, "searching for working_line in crates/hrdr-tui/src · 6s"),
                (57, "searching for working_line in crates/hrdr-tui/src · 6s"),
                (56, "searching for a pattern · 6s"),
                (31, "searching for a pattern · 6s"),
                (30, "running a tool · 6s"),
                (22, "running a tool · 6s"),
            ],
        );
    }
}

#[cfg(test)]
mod background_rows_tests {
    use super::{
        background_preview,
        background_row_line,
    };
    use crate::app::App;
    use crate::theme::Theme;
    use crate::ui::{
        SPINNER,
        render_block,
    };
    use hrdr_app::BackgroundRow;
    use ratatui::text::{
        Line,
        Span,
    };

    /// The row's content width at a terminal 64 columns wide (the panel's own
    /// horizontal padding is 4).
    const INNER: usize = 60;

    /// The label column's width at [`INNER`]: two fifths of the 53 columns left
    /// after a 7-column leading column.
    const LABEL_COLUMNS: usize = 21;

    /// A fixed spinner frame, so a frame drawn a tick later cannot flip the
    /// row being asserted.
    const FRAME: &str = SPINNER[0];

    fn row(id: u64, owner: Option<&str>, label: &str, last_line: Option<&str>) -> BackgroundRow {
        BackgroundRow {
            id,
            owner: owner.map(str::to_string),
            label: label.to_string(),
            last_line: last_line.map(str::to_string),
        }
    }

    fn line_width(line: &Line<'static>) -> usize {
        line.spans.iter().map(Span::width).sum()
    }

    /// The width of everything before `index`, i.e. the column that span starts
    /// in.
    fn starts_at(line: &Line<'static>, index: usize) -> usize {
        line.spans[..index].iter().map(Span::width).sum()
    }

    fn render(row: &BackgroundRow, theme: &Theme) -> Line<'static> {
        background_row_line(row, FRAME, 4, INNER, theme, theme.user_bg)
    }

    /// At a fixed width the label and the preview each get their own column: the
    /// label is cut to its share of the row, padded to it, and the log's last
    /// line is cut to whatever is left instead of running on with the label.
    #[test]
    fn a_long_command_and_log_line_are_cut_to_their_own_columns() {
        let theme = Theme::default();
        let row = row(
            267,
            None,
            "watch: python3 /home/me/.cache/hrdr-issue-watch/watch_issue.py --repo x",
            Some(
                "{\"id\": \"8268341239\", \"author\": \"roehnan\", \"url\": \"https://example.test/a/very/long\"}",
            ),
        );
        let line = render(&row, &theme);
        assert!(
            line_width(&line) <= INNER,
            "{line:?} is {} columns, wider than {INNER}",
            line_width(&line)
        );
        let [lead, label, separator, preview] = line.spans.as_slice() else {
            panic!("expected lead, label, separator and preview: {line:?}");
        };
        assert_eq!(lead.content, format!("{FRAME} #267 "));
        // 53 columns left after the lead: the label takes two fifths and the
        // preview the rest after the 3-column separator.
        assert_eq!(
            label.width(),
            LABEL_COLUMNS,
            "the label fills its column: {label:?}"
        );
        assert!(
            label.content.starts_with("watch: watch_issue"),
            "the label is the compact form: {label:?}"
        );
        assert!(
            label.content.ends_with('…'),
            "the label is cut in its own column: {label:?}"
        );
        assert_eq!(separator.content, " — ");
        assert_eq!(
            preview.width(),
            29,
            "the preview fills its column: {preview:?}"
        );
        assert!(
            preview.content.starts_with("{\"id\": \"8268341239\""),
            "the preview is the log's last line: {preview:?}"
        );
        assert!(
            preview.content.ends_with('…'),
            "the preview is cut in its own column: {preview:?}"
        );
    }

    /// The leading column, the label and the preview each wear their own
    /// colour: the `#id` column and the log's last line are muted, and the label
    /// is the row's attention colour. A short label is padded to its column so
    /// every row's preview starts in one column.
    #[test]
    fn the_preview_and_the_leading_column_are_muted_and_every_preview_starts_in_one_column() {
        let theme = Theme::default();
        let short = row(
            267,
            None,
            "watch: listen",
            Some("{\"event\": \"pr_head_changed\"}"),
        );
        let long = row(
            302,
            None,
            "watch: python3 /home/me/.cache/hrdr-pr-watch/watch_prs.py",
            Some("{\"event\": \"pr_head_changed\"}"),
        );
        let short_line = render(&short, &theme);
        let long_line = render(&long, &theme);
        for line in [&short_line, &long_line] {
            assert_eq!(
                line.spans[0].style.fg,
                Some(theme.muted),
                "the leading column is muted: {line:?}"
            );
            assert_eq!(
                line.spans[1].style.fg,
                Some(theme.warn),
                "the label is the row's attention colour: {line:?}"
            );
            assert_eq!(
                line.spans[2].style.fg,
                Some(theme.muted),
                "the separator is muted: {line:?}"
            );
            assert_eq!(
                line.spans[3].style.fg,
                Some(theme.muted),
                "the preview is muted, not the label's colour: {line:?}"
            );
            for span in &line.spans {
                assert_eq!(span.style.bg, Some(theme.user_bg), "{span:?}");
            }
        }
        assert_eq!(
            short_line.spans[1].content,
            format!("{:<LABEL_COLUMNS$}", "watch: listen"),
            "a short label is padded to its column: {:?}",
            short_line.spans[1]
        );
        assert_eq!(
            starts_at(&short_line, 3),
            starts_at(&long_line, 3),
            "the previews of two rows start in one column"
        );
    }

    /// The log's last line is the command's own raw output: tabs and runs of
    /// spaces collapse to single spaces, a control character is neutralized,
    /// and the home directory reads `~` — in the preview and in the label.
    #[test]
    fn the_preview_collapses_whitespace_and_the_home_path_reads_as_a_tilde() {
        let home = hrdr_tools::program_start_dir().expect("the test sandbox sets a home");
        // The product replaces the home prefix and leaves the remainder as
        // written, so the separator after `~` is the platform's own.
        let tilde = |relative: &str| {
            std::path::Path::new("~")
                .join(relative)
                .display()
                .to_string()
        };
        assert_eq!(
            background_preview(&format!("a\t\tb   c \"{}\"", home.join("x.py").display())),
            format!("a b c \"{}\"", tilde("x.py"))
        );
        assert_eq!(
            background_preview("warn\x1b[31mred"),
            "warn·[31mred",
            "a live escape is neutralized, never passed to the terminal"
        );

        let theme = Theme::default();
        let row = row(
            267,
            None,
            &format!(
                "watch: python3 {}",
                home.join(".cache/hrdr-issue-watch/watch_issue.py")
                    .display()
            ),
            Some(&format!(
                "{{\"path\": \"{}\"}}",
                home.join("x.py").display()
            )),
        );
        let line = render(&row, &theme);
        let text: String = line
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert!(
            text.contains("watch: watch_issue.py"),
            "the label names the script, not the path: {text}"
        );
        assert!(
            text.contains(&format!("{{\"path\": \"{}\"}}", tilde("x.py"))),
            "the preview shortens the home directory to ~: {text}"
        );
        assert!(
            !text.contains(&home.display().to_string()),
            "the home path is nowhere in the row: {text}"
        );
    }

    /// With no output yet there is nothing to preview, so the label takes the
    /// whole row — no separator, no padding, no second column.
    #[test]
    fn a_row_without_output_gives_the_label_the_whole_row() {
        let theme = Theme::default();
        let row = row(41, None, "shell: cargo test --workspace", None);
        let line = render(&row, &theme);
        assert_eq!(line.spans.len(), 2, "{line:?}");
        assert_eq!(line.spans[1].content, "shell: cargo test --workspace");
        assert_eq!(line.spans[1].style.fg, Some(theme.warn));
    }

    /// A sub-agent's command carries its owner in the leading column, and the
    /// label still lands in its own column after it.
    #[test]
    fn a_subagent_row_keeps_its_owner_in_the_leading_column() {
        let theme = Theme::default();
        let row = row(
            77,
            Some("task#3 (reviewer)"),
            "verify: cargo test -p hrdr-app",
            Some("running 12 tests"),
        );
        let line = render(&row, &theme);
        assert_eq!(
            line.spans[0].content,
            format!("{FRAME}  #77 [task#3 (reviewer)] ")
        );
        assert_eq!(line.spans[0].style.fg, Some(theme.muted));
        assert!(
            line_width(&line) <= INNER,
            "the row is cut, not wrapped: {} columns",
            line_width(&line)
        );
        assert!(
            line.spans[1].content.ends_with('…'),
            "{:?}",
            line.spans[1].content
        );
    }

    /// Too narrow for a preview column, the label keeps what fits of the row;
    /// too narrow even for the label, the leading column alone is the row — and
    /// the row never wraps, which would shift every hit below it.
    #[test]
    fn a_narrow_row_keeps_what_fits_and_never_wraps() {
        let theme = Theme::default();
        let row = row(
            267,
            None,
            "watch: python3 /home/me/.cache/hrdr-issue-watch/watch_issue.py",
            Some("{\"id\": \"8268341239\"}"),
        );
        let narrow = background_row_line(&row, FRAME, 4, 12, &theme, theme.user_bg);
        assert_eq!(narrow.spans.len(), 2, "{narrow:?}");
        assert_eq!(line_width(&narrow), 12, "{narrow:?}");
        assert!(narrow.spans[1].content.ends_with('…'), "{narrow:?}");

        let lead_only = background_row_line(&row, FRAME, 4, 5, &theme, theme.user_bg);
        assert_eq!(lead_only.spans.len(), 1, "{lead_only:?}");
        assert_eq!(line_width(&lead_only), 5, "{lead_only:?}");
    }

    /// The row renders through the panel's own block chrome as exactly one body
    /// row: nothing wraps the second half of the label onto a row of its own.
    #[test]
    fn the_row_takes_one_body_row_through_the_panel_chrome() {
        let theme = Theme::default();
        let row = row(
            267,
            None,
            "watch: python3 /home/me/.cache/hrdr-issue-watch/watch_issue.py --repo x",
            Some("{\"id\": \"8268341239\", \"author\": \"roehnan\"}"),
        );
        let body = render(&row, &theme);
        let block = render_block(
            vec![body],
            INNER + 4,
            theme.user_bg,
            Some(theme.warn),
            crate::app::LayoutStyle::Comfy,
        );
        // The comfy chrome: one pad row above, the body row, one pad row below.
        assert_eq!(block.len(), 3, "{block:?}");
    }

    /// The panel sizes its `#id` column to the widest id on screen, so the
    /// labels and the previews of its rows line up under one another.
    #[test]
    fn the_panel_aligns_every_label_under_the_widest_id_on_screen() {
        let tmp = tempfile::tempdir().expect("temporary cwd");
        let app = App::new(
            hrdr_agent::AgentConfig {
                base_url: "http://127.0.0.1:1/v1".to_string(),
                model: "local://test-model".parse().expect("test model"),
                cwd: tmp.path().to_path_buf(),
                sandbox: hrdr_tools::SandboxMode::None,
                ..Default::default()
            },
            hrdr_app::UiConfig {
                auto_resume: false,
                ..Default::default()
            },
            "logo",
        )
        .expect("test app");
        app.background_tasks
            .lock()
            .expect("background registry")
            .extend([
                hrdr_tools::BackgroundTask {
                    id: 7,
                    kind: hrdr_tools::BackgroundKind::Command,
                    label: "shell: make".to_string(),
                    log: "building\n".to_string(),
                    ..Default::default()
                },
                hrdr_tools::BackgroundTask {
                    id: 267,
                    kind: hrdr_tools::BackgroundKind::Command,
                    label: "watch: python3 /opt/w/watch_issue.py".to_string(),
                    log: "waiting\n".to_string(),
                    ..Default::default()
                },
            ]);

        let body = super::super::background_lines(&app, 60).expect("two rows");
        let (lines, hits) = (body.lines, body.hits);
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert_eq!(hits.len(), 2, "every row is a click target: {hits:?}");
        assert!(
            lines[0].spans[0].content.ends_with("  #7 "),
            "the short id pads to the widest: {:?}",
            lines[0].spans[0].content
        );
        assert!(
            lines[1].spans[0].content.ends_with(" #267 "),
            "{:?}",
            lines[1].spans[0].content
        );
        assert_eq!(
            starts_at(&lines[0], 1),
            starts_at(&lines[1], 1),
            "the labels line up"
        );
        assert_eq!(
            starts_at(&lines[0], 3),
            starts_at(&lines[1], 3),
            "the previews line up"
        );
    }

    /// The label is the model's own command text and the owner a sub-agent's
    /// name: a raw escape in either reaches the row as the control replacement,
    /// never as a live escape the terminal would obey.
    #[test]
    fn an_escape_in_the_label_or_the_owner_is_neutralized() {
        let theme = Theme::default();
        let row = row(
            41,
            Some("task#1 (ev\x1b[31mil)"),
            "shell: printf \"\x1b[2J\"",
            None,
        );
        let line = render(&row, &theme);
        let text: String = line
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert!(
            !text.contains('\x1b'),
            "no live escape survives in the row: {text:?}"
        );
        assert!(
            text.contains("task#1 (ev·[31mil)"),
            "the owner's escape is neutralized: {text}"
        );
        assert!(
            text.contains("shell: printf \"·[2J\""),
            "the label's escape is neutralized: {text}"
        );
    }
}
