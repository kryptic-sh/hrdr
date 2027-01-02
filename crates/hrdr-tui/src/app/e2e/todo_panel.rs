//! The todo panel: rows, paging, fold targets and its place above the input.

use super::*;

/// The screen row the transcript area's LAST row — where the scrollbar's `↓`
/// end symbol renders (the rightmost column). The transcript area is the
/// full-width top chunk, so the `↓` sits in the terminal's last column.
fn scrollbar_end_row(screen: &str) -> Option<u16> {
    let rows: Vec<&str> = screen.lines().collect();
    rows.iter()
        .enumerate()
        .rev()
        .find(|(_, l)| l.ends_with('↓'))
        .map(|(i, _)| i as u16)
}

/// The todo panel wears the input pane's chrome — no border, the prompt's
/// background, two columns of padding either side and a blank row above and
/// below — differing only in the color of its left rule, which is green.
#[tokio::test]
async fn the_todo_panel_matches_the_input_pane_but_for_a_green_rule() {
    let mut h = Harness::new(vec![]).await;
    *h.app.todos.lock().unwrap() = vec![
        hrdr_agent::Todo {
            content: "ship it".to_string(),
            id: 0,
            status: "in_progress".to_string(),
            evidence: None,
            waits_on: None,
        },
        hrdr_agent::Todo {
            content: "wait here".to_string(),
            id: 0,
            status: "pending".to_string(),
            evidence: None,
            waits_on: None,
        },
        hrdr_agent::Todo {
            content: "landed".to_string(),
            id: 0,
            status: "completed".to_string(),
            evidence: None,
            waits_on: None,
        },
        hrdr_agent::Todo {
            content: "skip it".to_string(),
            id: 0,
            status: "cancelled".to_string(),
            evidence: None,
            waits_on: None,
        },
    ];

    let mut term = Terminal::new(TestBackend::new(50, 24)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let buf = term.backend().buffer();
    let screen = buffer_to_string(buf);
    let row = |y: u16| -> String {
        (0..50)
            .filter_map(|x| {
                buf.cell(Position::new(x, y))
                    .map(|c| c.symbol().to_string())
            })
            .collect()
    };
    let cell = |x: u16, y: u16| buf.cell(Position::new(x, y)).unwrap().clone();

    let text_y = (0..24)
        .find(|&y| row(y).contains("ship it"))
        .expect("the todo renders");

    // No border glyphs, and no title, anywhere on the panel. (The last column
    // is the transcript's scrollbar, which is not the panel's chrome.)
    for y in text_y - 1..=text_y + 1 {
        let r: String = row(y).chars().take(49).collect();
        for ch in ['┌', '┐', '└', '┘', '│', '─'] {
            assert!(!r.contains(ch), "border glyph {ch:?} on row {y}:\n{screen}");
        }
    }
    assert!(!screen.contains("todos"), "no title:\n{screen}");

    // The prompt's background across the block's width, on the padding rows too.
    // The last column is the transcript's scrollbar gutter — the panel is a
    // block in the scrollback now, so it stops where every other block does.
    for x in [0, 2, 48] {
        for y in [text_y - 1, text_y, text_y + 1] {
            assert_eq!(cell(x, y).bg, h.app.theme.user_bg, "({x},{y}):\n{screen}");
        }
    }
    // One blank row above and below the panel content. (Dropping the last
    // column drops the transcript's scrollbar, which paints over every row.)
    let panel_row = |y: u16| -> String { row(y).chars().take(49).collect() };
    let last_text_y = text_y + 2;
    assert_eq!(
        without_bar(&panel_row(text_y - 1)),
        "",
        "top padding:\n{screen}"
    );
    assert_eq!(
        without_bar(&panel_row(last_text_y + 1)),
        "",
        "bottom padding:\n{screen}"
    );

    // The rule, then the rest of the left padding, then the content. The
    // status mark leads — the in_progress marker is a braille spinner frame —
    // before the item's stable `#N` reference.
    let first_row = row(text_y);
    assert!(
        first_row.starts_with(crate::ui::BORDER_BAR) && first_row.contains(" #0 ship it"),
        "{screen}"
    );
    assert!(
        screen.contains("  #0 wait here"),
        "pending marker: {screen}"
    );
    // The two finished tasks are folded away behind one row.
    assert!(
        !screen.contains("landed"),
        "completed tasks are hidden: {screen}"
    );
    assert!(!screen.contains("skip it"), "cancelled ones too: {screen}");
    assert!(
        screen.contains("▸ 2 finished — click to show"),
        "the panel offers them: {screen}"
    );
    // Green, where the input pane's is the prompt's mauve.
    for y in text_y - 1..=text_y + 1 {
        assert_eq!(cell(0, y).symbol(), crate::ui::BORDER_BAR, "{screen}");
        assert_eq!(cell(0, y).fg, h.app.theme.success, "green rule:\n{screen}");
    }
    assert_ne!(
        h.app.theme.success, h.app.theme.prompt_border,
        "the two rules are told apart by color"
    );
}

/// An `in_progress` todo wears a turning spinner only while the panel's own
/// agent has a turn running; an idle list wears the still `▸` — a spinner over
/// nothing claims work nobody is doing.
#[tokio::test]
async fn the_in_progress_mark_turns_only_while_a_turn_runs() {
    let mut h = Harness::new(vec![]).await;
    *h.app.todos.lock().unwrap() = vec![hrdr_agent::Todo {
        content: "ship it".to_string(),
        id: 0,
        status: "in_progress".to_string(),
        evidence: None,
        waits_on: None,
    }];

    // The status mark leading the in_progress row.
    let mark = |h: &mut Harness| -> char {
        let screen = h.render();
        let row = screen
            .lines()
            .find(|l| l.contains(" #0 ship it"))
            .unwrap_or_else(|| panic!("the todo renders:\n{screen}"));
        let at = row
            .find(" #0 ship it")
            .expect("the reference follows the mark");
        row[..at]
            .chars()
            .next_back()
            .expect("something marks the row")
    };

    // Idle: still, whatever the animation clock does.
    assert_eq!(mark(&mut h), '▸');
    h.app.header_anchor = std::time::Instant::now() - std::time::Duration::from_millis(5_000);
    assert_eq!(mark(&mut h), '▸', "an idle mark does not turn");

    // A turn runs: the mark becomes a spinner frame and advances with the
    // clock (the anchor moves back exactly four frames, so the frame must
    // differ).
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    let first = mark(&mut h);
    assert_ne!(first, '▸', "a running turn turns the mark");
    h.app.header_anchor = std::time::Instant::now() - std::time::Duration::from_millis(5_480);
    let second = mark(&mut h);
    assert_ne!(second, first, "the spinner advances between frames");

    // The turn ends: still again.
    h.app.registry.end_turn(hrdr_agent::MAIN_KEY);
    assert_eq!(mark(&mut h), '▸', "the mark settles when the turn does");
}

/// Every live panel carries a blank row above itself, so it never butts up
/// Finished tasks are folded away behind the panel's last row, and clicking
/// that row unfolds them — the panel is about what is left, but what was done is
/// still in the list until it ages out.
#[tokio::test]
async fn clicking_the_finished_row_unfolds_the_done_todos() {
    let mut h = Harness::new(vec![]).await;
    *h.app.todos.lock().unwrap() = vec![
        hrdr_agent::Todo {
            content: "ship it".to_string(),
            id: 0,
            status: "in_progress".to_string(),
            evidence: None,
            waits_on: None,
        },
        hrdr_agent::Todo {
            content: "landed".to_string(),
            id: 0,
            status: "completed".to_string(),
            evidence: None,
            waits_on: None,
        },
    ];

    let mut term = Terminal::new(TestBackend::new(50, 24)).unwrap();
    let draw = |h: &mut Harness, term: &mut Terminal<TestBackend>| -> String {
        term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
        buffer_to_string(term.backend().buffer())
    };

    let screen = draw(&mut h, &mut term);
    assert!(!screen.contains("landed"), "folded away:\n{screen}");
    let toggle_y = (0..24)
        .find(|&y| {
            screen
                .lines()
                .nth(y as usize)
                .is_some_and(|l| l.contains("1 finished"))
        })
        .expect("the panel offers the finished task");

    // The row is a click target that rides in the transcript, like a tool block.
    click_at(&mut h.app, 4, toggle_y);
    assert!(h.app.show_done_todos, "the click unfolded them");
    let screen = draw(&mut h, &mut term);
    assert!(
        screen.contains("✓ #") && screen.contains("landed"),
        "now shown:\n{screen}"
    );
    assert!(
        screen.contains("▾ 1 finished — click to hide"),
        "and the row folds them back:\n{screen}"
    );

    click_at(&mut h.app, 4, toggle_y);
    let screen = draw(&mut h, &mut term);
    assert!(!h.app.show_done_todos, "clicking again folds them");
    assert!(!screen.contains("landed"), "hidden again:\n{screen}");
}

/// Active tasks past the panel's cap fold behind a `more` row instead of being
/// silently dropped: the first five are shown, the rest are one click away, and
/// the finished count keeps its own row. The panel draws one page of them at a
/// time and names the whole list in its header, so the fold rows are a wheel
/// notch down rather than pushing the panel taller.
#[tokio::test]
async fn the_todo_panel_pages_active_tasks_behind_a_more_row() {
    let mut h = Harness::new(vec![]).await;
    let mut todos: Vec<hrdr_agent::Todo> = (1..=7)
        .map(|id| hrdr_agent::Todo {
            content: format!("task {id}"),
            id,
            status: "pending".to_string(),
            evidence: None,
            waits_on: None,
        })
        .collect();
    todos.push(hrdr_agent::Todo {
        content: "landed".to_string(),
        id: 8,
        status: "completed".to_string(),
        evidence: None,
        waits_on: None,
    });
    todos.push(hrdr_agent::Todo {
        content: "dropped".to_string(),
        id: 9,
        status: "cancelled".to_string(),
        evidence: None,
        waits_on: None,
    });
    *h.app.todos.lock().unwrap() = todos;

    let mut term = Terminal::new(TestBackend::new(50, 30)).unwrap();
    let draw = |h: &mut Harness, term: &mut Terminal<TestBackend>| -> String {
        term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
        buffer_to_string(term.backend().buffer())
    };
    let row_of = |screen: &str, needle: &str| -> u16 {
        (0..30)
            .find(|&y| {
                screen
                    .lines()
                    .nth(y as usize)
                    .is_some_and(|l| l.contains(needle))
            })
            .unwrap_or_else(|| panic!("{needle} missing:\n{screen}"))
    };

    let screen = draw(&mut h, &mut term);
    assert!(
        screen.contains("todo 1–4 of 7"),
        "the header names the page and the whole list:\n{screen}"
    );
    for id in 1..=4 {
        assert!(
            screen.contains(&format!("task {id}")),
            "task {id} is on the first page:\n{screen}"
        );
    }
    assert!(!screen.contains("task 5"), "the rest is folded:\n{screen}");
    assert!(
        !screen.contains("landed"),
        "finished tasks stay folded:\n{screen}"
    );

    // The fold rows close the list, so they are the page below the first one.
    let wheel_to_end = |h: &mut Harness| -> u16 {
        let rect = h
            .app
            .panel_hits
            .iter()
            .find(|(_, id)| *id == crate::ui::PanelId::Todo)
            .map(|(rect, _)| *rect)
            .expect("the todo panel publishes its rect");
        for _ in 0..20 {
            wheel_at(&mut h.app, false, rect.x + 2, rect.y);
        }
        rect.y
    };
    wheel_to_end(&mut h);
    let screen = draw(&mut h, &mut term);
    assert!(
        screen.contains("todo 4–7 of 7"),
        "the panel scrolled to its last page:\n{screen}"
    );
    assert!(
        screen.contains("task 5"),
        "the fifth task is one page down:\n{screen}"
    );
    let more_y = row_of(&screen, "▸ 2 more — click to show");
    let fold_y = row_of(&screen, "▸ 2 finished — click to show");
    assert!(
        more_y < fold_y,
        "the more row sits with the active tasks:\n{screen}"
    );

    click_at(&mut h.app, 4, more_y);
    assert!(h.app.show_all_todos, "the click revealed the rest");
    wheel_to_end(&mut h);
    let screen = draw(&mut h, &mut term);
    assert!(
        screen.contains("task 6") && screen.contains("task 7"),
        "every active row is in the list:\n{screen}"
    );
    assert!(
        screen.contains("▾ show less — click to hide"),
        "and the row folds them back:\n{screen}"
    );

    let hide_y = row_of(&screen, "show less");
    click_at(&mut h.app, 4, hide_y);
    assert!(!h.app.show_all_todos, "clicking again folds them back");
    wheel_to_end(&mut h);
    let screen = draw(&mut h, &mut term);
    assert!(
        !screen.contains("task 6") && !screen.contains("task 7"),
        "every revealed row is hidden again:\n{screen}"
    );
    assert!(
        screen.contains("▸ 2 more — click to show"),
        "the more count is back:\n{screen}"
    );
}

/// The panel's page size is a config item, not a constant: with the cap set to
/// 2, five active tasks show two rows and a `3 more` row. The shipped default of
/// 5 would have shown all five, so this only passes on the configured value.
#[tokio::test]
async fn a_configured_todo_panel_cap_pages_the_active_rows() {
    let mut h = Harness::build_with_ui(
        vec![],
        50,
        hrdr_tools::SandboxMode::None,
        false,
        |_| {},
        |ui| ui.todo_panel_max_items = 2,
    )
    .await;
    *h.app.todos.lock().unwrap() = (1..=5)
        .map(|id| hrdr_agent::Todo {
            content: format!("task {id}"),
            id,
            status: "pending".to_string(),
            evidence: None,
            waits_on: None,
        })
        .collect();

    assert_eq!(h.app.todo_panel_max_items, 2, "the configured cap landed");
    let screen = h.render();
    for id in 1..=2 {
        assert!(
            screen.contains(&format!("task {id}")),
            "task {id} is on the page:\n{screen}"
        );
    }
    for id in 3..=5 {
        assert!(
            !screen.contains(&format!("task {id}")),
            "task {id} is folded behind the more row:\n{screen}"
        );
    }
    assert!(
        screen.contains("▸ 3 more — click to show"),
        "the rest is counted against the configured cap:\n{screen}"
    );
}

/// A goal row, a paged `more` row and the finished fold row each publish their
/// hit on the row they are drawn on: the coordinates are what a click toggles.
/// In the compact style the panel wears no top pad row and no separator above
/// it, so the hits have to follow the rows down — the same assertion, in both
/// styles, is what catches an off-by-one pad assumption.
#[tokio::test]
async fn panel_rows_publish_hits_on_the_rows_they_render() {
    for (style, layout) in [("comfy", None), ("compact", Some("compact"))] {
        let mut h = Harness::build_with_ui(
            vec![],
            50,
            hrdr_tools::SandboxMode::None,
            false,
            |_| {},
            |ui| {
                ui.todo_panel_max_items = 2;
                ui.layout = layout.map(str::to_string);
            },
        )
        .await;
        *h.app.goal.lock().unwrap() =
            Some(hrdr_agent::Goal::new("keep releases green".to_string()));
        let mut todos: Vec<hrdr_agent::Todo> = (1..=3)
            .map(|id| hrdr_agent::Todo {
                content: format!("task {id}"),
                id,
                status: "pending".to_string(),
                evidence: None,
                waits_on: None,
            })
            .collect();
        todos.push(hrdr_agent::Todo {
            content: "landed".to_string(),
            id: 4,
            status: "completed".to_string(),
            evidence: None,
            waits_on: None,
        });
        *h.app.todos.lock().unwrap() = todos;

        let screen = h.render();
        let line_at = |y: u16| -> &str {
            screen
                .lines()
                .nth(y as usize)
                .unwrap_or_else(|| panic!("{style}: row {y} is off screen:\n{screen}"))
        };
        let y_for = |hit: crate::ui::RowHit| -> u16 {
            h.app
                .row_hits
                .iter()
                .find(|(_, published)| *published == hit)
                .map(|(rect, _)| rect.y)
                .unwrap_or_else(|| panic!("{style}: {hit:?} published no hit:\n{screen}"))
        };

        let goal_y = y_for(crate::ui::RowHit::ShowGoal);
        let more_y = y_for(crate::ui::RowHit::ToggleAllTodos);
        let done_y = y_for(crate::ui::RowHit::ToggleDoneTodos);
        assert!(
            line_at(goal_y).contains("○ /goal active"),
            "{style}: ShowGoal lands on the goal row: {:?}",
            line_at(goal_y)
        );
        assert!(
            line_at(more_y).contains("▸ 1 more — click to show"),
            "{style}: ToggleAllTodos lands on the more row: {:?}",
            line_at(more_y)
        );
        assert!(
            line_at(done_y).contains("▸ 1 finished — click to show"),
            "{style}: ToggleDoneTodos lands on the finished fold row: {:?}",
            line_at(done_y)
        );
        assert!(
            goal_y < more_y && more_y < done_y,
            "{style}: the rows keep their panel order: goal {goal_y}, more {more_y}, finished {done_y}"
        );
        assert_eq!(
            h.app.row_hits.len(),
            3,
            "{style}: only the panel's own rows are clickable here"
        );
    }
}

/// Unfolding the finished row puts every finished task in the list — completed
/// first, then cancelled — so the row's count and the rows under it always
/// agree. The panel draws one page of them at a time and names the whole list in
/// its header, so every row is reachable and no page is taller than the cap.
#[tokio::test]
async fn unfolding_finished_tasks_shows_all_of_them_in_order() {
    let mut h = Harness::new(vec![]).await;
    let mut todos: Vec<hrdr_agent::Todo> = (1..=6)
        .map(|id| hrdr_agent::Todo {
            content: format!("done {id}"),
            id,
            status: "completed".to_string(),
            evidence: None,
            waits_on: None,
        })
        .collect();
    for (id, content) in [(7, "dropped 1"), (8, "dropped 2")] {
        todos.push(hrdr_agent::Todo {
            content: content.to_string(),
            id,
            status: "cancelled".to_string(),
            evidence: None,
            waits_on: None,
        });
    }
    *h.app.todos.lock().unwrap() = todos;

    let mut term = Terminal::new(TestBackend::new(50, 30)).unwrap();
    let draw = |h: &mut Harness, term: &mut Terminal<TestBackend>| -> String {
        term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
        buffer_to_string(term.backend().buffer())
    };
    let row_of = |screen: &str, needle: &str| -> u16 {
        (0..30)
            .find(|&y| {
                screen
                    .lines()
                    .nth(y as usize)
                    .is_some_and(|l| l.contains(needle))
            })
            .unwrap_or_else(|| panic!("{needle} missing:\n{screen}"))
    };

    let screen = draw(&mut h, &mut term);
    assert!(
        screen.contains("▸ 8 finished — click to show"),
        "the whole count is offered:\n{screen}"
    );
    assert!(!screen.contains("done 1"), "folded away:\n{screen}");

    let fold_y = row_of(&screen, "8 finished");
    click_at(&mut h.app, 4, fold_y);
    assert!(h.app.show_done_todos, "the fold row toggled");

    // The unfolded list is eight finished rows and the fold row back out: nine
    // rows, drawn as a page at a time.
    let rect = h
        .app
        .panel_hits
        .iter()
        .find(|(_, id)| *id == crate::ui::PanelId::Todo)
        .map(|(rect, _)| *rect)
        .expect("the todo panel publishes its rect");
    for _ in 0..20 {
        wheel_at(&mut h.app, true, rect.x + 2, rect.y);
    }
    let screen = draw(&mut h, &mut term);
    assert!(
        screen.contains("todo 1–4 of 9"),
        "the header counts the finished rows too:\n{screen}"
    );
    for id in 1..=4 {
        assert!(
            screen.contains(&format!("done {id}")),
            "completed task {id} is on the first page:\n{screen}"
        );
    }
    assert!(!screen.contains("done 5"), "{screen}");

    for _ in 0..20 {
        wheel_at(&mut h.app, false, rect.x + 2, rect.y);
    }
    let screen = draw(&mut h, &mut term);
    assert!(
        screen.contains("todo 6–9 of 9"),
        "the last page holds the tail of the list:\n{screen}"
    );
    assert!(
        screen.contains("done 6") && screen.contains("dropped 1"),
        "the finished rows run to the end:\n{screen}"
    );
    assert!(
        row_of(&screen, "done 6") < row_of(&screen, "dropped 1"),
        "completed rows come before cancelled ones:\n{screen}"
    );
    assert!(
        screen.contains("▾ 8 finished — click to hide"),
        "the fold row closes the list:\n{screen}"
    );
}

/// The panel's order is in_progress, pending, completed, cancelled — a
/// cancelled item that arrived before a completed one still renders after it.
#[tokio::test]
async fn the_todo_panel_orders_completed_before_cancelled() {
    let mut h = Harness::new(vec![]).await;
    *h.app.todos.lock().unwrap() = vec![
        hrdr_agent::Todo {
            content: "dropped".to_string(),
            id: 1,
            status: "cancelled".to_string(),
            evidence: None,
            waits_on: None,
        },
        hrdr_agent::Todo {
            content: "landed".to_string(),
            id: 2,
            status: "completed".to_string(),
            evidence: None,
            waits_on: None,
        },
        hrdr_agent::Todo {
            content: "wait here".to_string(),
            id: 3,
            status: "pending".to_string(),
            evidence: None,
            waits_on: None,
        },
        hrdr_agent::Todo {
            content: "ship it".to_string(),
            id: 4,
            status: "in_progress".to_string(),
            evidence: None,
            waits_on: None,
        },
    ];
    h.app.show_done_todos = true;

    let mut term = Terminal::new(TestBackend::new(50, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    let row_of = |needle: &str| -> u16 {
        (0..30)
            .find(|&y| {
                screen
                    .lines()
                    .nth(y as usize)
                    .is_some_and(|l| l.contains(needle))
            })
            .unwrap_or_else(|| panic!("{needle} missing:\n{screen}"))
    };
    let ship = row_of("ship it");
    let wait = row_of("wait here");
    let landed = row_of("landed");
    let dropped = row_of("dropped");
    assert!(
        ship < wait && wait < landed && landed < dropped,
        "in_progress < pending < completed < cancelled:\n{screen}"
    );
}

/// The goal row and the finished-fold row are separate click targets, and the
/// fold row stays on its own index while the panel grows above it — the
/// interaction the compact goal row could have broken.
#[tokio::test]
async fn the_goal_row_and_the_finished_row_are_separate_click_targets() {
    let mut h = Harness::new(vec![]).await;
    *h.app.goal.lock().unwrap() = Some(hrdr_agent::Goal::new("keep releases green".to_string()));
    *h.app.todos.lock().unwrap() = vec![
        hrdr_agent::Todo {
            content: "ship it".to_string(),
            id: 0,
            status: "in_progress".to_string(),
            evidence: None,
            waits_on: None,
        },
        hrdr_agent::Todo {
            content: "landed".to_string(),
            id: 0,
            status: "completed".to_string(),
            evidence: None,
            waits_on: None,
        },
    ];

    let mut term = Terminal::new(TestBackend::new(60, 30)).unwrap();
    let draw = |h: &mut Harness, term: &mut Terminal<TestBackend>| -> String {
        term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
        buffer_to_string(term.backend().buffer())
    };
    let row_of = |screen: &str, needle: &str| -> u16 {
        (0..30)
            .find(|&y| {
                screen
                    .lines()
                    .nth(y as usize)
                    .is_some_and(|l| l.contains(needle))
            })
            .unwrap_or_else(|| panic!("{needle} missing:\n{screen}"))
    };

    let screen = draw(&mut h, &mut term);
    let goal_y = row_of(&screen, "○ /goal active");
    let fold_y = row_of(&screen, "1 finished");
    assert!(goal_y < fold_y, "the goal row leads:\n{screen}");

    click_at(&mut h.app, 4, goal_y);
    let popup = h.app.popup.as_ref().expect("the goal popup is open");
    assert!(popup.text.contains("keep releases green"), "{}", popup.text);
    h.app.popup = None;

    // The fold row, one line lower in the same panel, still unfolds.
    click_at(&mut h.app, 4, fold_y);
    assert!(h.app.show_done_todos, "the fold row toggled");
    let screen = draw(&mut h, &mut term);
    assert!(
        screen.contains("landed"),
        "the done task is shown:\n{screen}"
    );

    // With the done task shown the fold row moves down one body index; it must
    // still close what it opened.
    let fold_y = row_of(&screen, "finished — click to hide");
    click_at(&mut h.app, 4, fold_y);
    assert!(
        !h.app.show_done_todos,
        "the fold row still toggles when grown"
    );
    let screen = draw(&mut h, &mut term);
    assert!(!screen.contains("landed"), "{screen}");

    // And the goal row still opens the popup with the panel grown.
    let goal_y = row_of(&screen, "○ /goal active");
    click_at(&mut h.app, 4, goal_y);
    let popup = h.app.popup.as_ref().expect("the goal popup still opens");
    assert!(popup.text.contains("keep releases green"), "{}", popup.text);
}

/// Panel rows are truncated, not wrapped: at a narrow width a wrapped row would
/// push every click target below it one line off.
#[tokio::test]
async fn a_narrow_panel_truncates_rows_so_the_fold_row_still_clicks() {
    let mut h = Harness::new(vec![]).await;
    *h.app.goal.lock().unwrap() = Some(hrdr_agent::Goal::new("first".to_string()));
    *h.app.todos.lock().unwrap() = vec![
        hrdr_agent::Todo {
            // Twelve chars, twenty-four display columns: truncating by chars
            // would leave it too wide, it would wrap, and the fold hit below
            // would land on the wrong line.
            content: "这是一段很长的中文文本哈".to_string(),
            id: 0,
            status: "in_progress".to_string(),
            evidence: None,
            waits_on: None,
        },
        hrdr_agent::Todo {
            content: "landed".to_string(),
            id: 0,
            status: "completed".to_string(),
            evidence: None,
            waits_on: None,
        },
    ];

    let mut term = Terminal::new(TestBackend::new(18, 24)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());

    let goal_y = (0..24)
        .find(|&y| {
            screen
                .lines()
                .nth(y as usize)
                .is_some_and(|l| l.contains("/goal act"))
        })
        .unwrap_or_else(|| panic!("goal row missing:\n{screen}"));
    assert!(
        !screen.contains("×3"),
        "the count is truncated with the row, not wrapped onto a second line:\n{screen}"
    );
    let fold_y = (0..24)
        .find(|&y| {
            screen
                .lines()
                .nth(y as usize)
                .is_some_and(|l| l.contains("1 finished"))
        })
        .unwrap_or_else(|| panic!("fold row missing:\n{screen}"));
    assert!(fold_y > goal_y, "{screen}");

    click_at(&mut h.app, 2, fold_y);
    assert!(
        h.app.show_done_todos,
        "the fold row's hit is on the row it is drawn on:\n{screen}"
    );
}

/// Every live panel carries a blank row above itself, so it never butts up
/// against the block before it (the scrollback's last block no longer trails
/// one) — and that row costs nothing when the panel isn't rendered.
#[tokio::test]
async fn each_panel_owns_a_blank_row_above_it() {
    let mut h = Harness::new(vec![]).await;
    // Overflow the transcript so its last block runs up to whatever is below.
    for i in 0..40 {
        h.app.push_entry(Entry::system(format!("filler {i}")));
    }

    let mut term = Terminal::new(TestBackend::new(50, 24)).unwrap();
    let draw = |h: &mut Harness, term: &mut Terminal<TestBackend>| -> Vec<String> {
        term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
        let buf = term.backend().buffer();
        (0..24)
            .map(|y| {
                // Without the last column: the transcript's scrollbar paints
                // there, and it is not part of any block.
                (0..49)
                    .filter_map(|x| {
                        buf.cell(Position::new(x, y))
                            .map(|c| c.symbol().to_string())
                    })
                    .collect()
            })
            .collect()
    };
    let tinted_at = |h: &Harness, term: &Terminal<TestBackend>, y: u16| -> bool {
        term.backend()
            .buffer()
            .cell(Position::new(2, y))
            .unwrap()
            .bg
            == h.app.theme.user_bg
    };

    // No panel: the transcript's filler runs right down to the input's own gap.
    let rows = draw(&mut h, &mut term);
    assert!(
        rows.iter().all(|r| !r.contains("ship it")),
        "no todo panel yet"
    );

    // With todos, the panel's first row is preceded by a blank, untinted row.
    *h.app.todos.lock().unwrap() = vec![hrdr_agent::Todo {
        content: "ship it".to_string(),
        id: 0,
        status: "in_progress".to_string(),
        evidence: None,
        waits_on: None,
    }];
    let rows = draw(&mut h, &mut term);
    let text_y = rows
        .iter()
        .position(|r| r.contains("ship it"))
        .expect("the todo renders") as u16;
    // text_y − 1 is the panel's tinted top pad; the row above it is the spacer.
    let spacer_y = text_y - 2;
    assert!(
        tinted_at(&h, &term, text_y - 1),
        "the panel's top pad:\n{}",
        rows.join("\n")
    );
    assert_eq!(
        rows[spacer_y as usize].trim(),
        "",
        "blank spacer above the panel:\n{}",
        rows.join("\n")
    );
    assert!(
        !tinted_at(&h, &term, spacer_y),
        "the spacer is not the panel's own padding:\n{}",
        rows.join("\n")
    );
    // The spacer is the layout's, not the panel's: dropping it would put the
    // panel's tinted pad directly under the transcript's last row.
    assert!(
        rows[spacer_y as usize - 1].contains("filler") || !tinted_at(&h, &term, spacer_y - 1),
        "the transcript, or its block's own bottom pad, sits above the spacer:\n{}",
        rows.join("\n")
    );
}

/// The TODO panel shows the current agent's list — not a global one. Each
/// agent keeps its own TODO list in its live entry; switching panes switches
/// which TODOs are rendered below the sub-agent panel. The existing tests
/// exercise the main agent; this one verifies the sub-agent's own list
/// appears when its pane is active.
#[tokio::test]
async fn the_todo_panel_shows_the_active_agents_list() {
    let mut h = Harness::new(vec![]).await;

    // Give the main agent a TODO.
    *h.app.todos.lock().unwrap() = vec![hrdr_agent::Todo {
        content: "main task".to_string(),
        id: 0,
        status: "in_progress".to_string(),
        evidence: None,
        waits_on: None,
    }];

    // Register a sub-agent with its own TODO.
    let sub_key = 1u64;
    let sub_todos = std::sync::Arc::new(std::sync::Mutex::new(vec![hrdr_agent::Todo {
        content: "sub task".to_string(),
        id: 0,
        status: "pending".to_string(),
        evidence: None,
        waits_on: None,
    }]));
    let sub_agent = hrdr_agent::Agent::new(hrdr_agent::AgentConfig::default()).unwrap();
    h.app.registry.register(hrdr_agent::AgentEntry {
        key: sub_key,
        bg_id: None,
        tool_id: Some("call-1".to_string()),
        label: "explorer".to_string(),
        profile: None,
        model: "haiku".to_string(),
        provider: None,
        base_url: String::new(),
        effort: None,
        auto_compact: true,
        compaction_reserved: 0,
        auto_compact_at: None,
        sandbox: hrdr_tools::SandboxMode::None,
        todos: sub_todos.clone(),
        goal: Default::default(),
        background_tasks: Default::default(),
        usage: hrdr_agent::AgentUsage::default(),
        events: hrdr_agent::event_log(),
        stamp: std::sync::Arc::new(hrdr_agent::StampSource::new()),
        reasoning_open: false,
        pending_notices: Vec::new(),
        turn: hrdr_agent::TurnStats::default(),
        agent: hrdr_agent::AgentState::Loaded(hrdr_agent::AgentHandle::new(sub_agent)),
        mailbox: hrdr_agent::Mailbox::new(),
        running: false,
        compacting: false,
        done: false,
        delivered: false,
        pinned: false,
        transcript: None,
        transcript_dir: None,
        transcript_stem: None,
        restored: None,
        retention: Default::default(),
        peer_access: false,
        residency: None,
    });
    h.app.sync_panes();

    // On the main agent: only the main agent's TODO shows.
    let mut term = Terminal::new(TestBackend::new(60, 24)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        screen.contains("main task"),
        "main agent's todos:\n{screen}"
    );
    assert!(
        !screen.contains("sub task"),
        "sub-agent's todos not on main:\n{screen}"
    );

    // Switch to the sub-agent: now only its TODO shows.
    h.app.focus_pane(hrdr_app::PaneId(sub_key));
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        !screen.contains("main task"),
        "main's todos hidden on sub:\n{screen}"
    );
    assert!(screen.contains("sub task"), "sub-agent's todos:\n{screen}");
}

/// The TODO list stays up while sub-agents run. It used to be suppressed to
/// save the rows the layout charged for it; the panels ride in the scrollback
/// now, so there are no rows to save — and hiding the plan exactly while the
/// work is being done is the wrong half of the trade.
#[tokio::test]
async fn the_todo_panel_stays_up_while_a_sub_agent_runs() {
    let mut h = Harness::new(vec![]).await;

    // Give the main agent a TODO.
    *h.app.todos.lock().unwrap() = vec![hrdr_agent::Todo {
        content: "main task".to_string(),
        id: 0,
        status: "in_progress".to_string(),
        evidence: None,
        waits_on: None,
    }];

    // Register a running sub-agent with its own TODO.
    let sub_key = 1u64;
    let sub_todos = std::sync::Arc::new(std::sync::Mutex::new(vec![hrdr_agent::Todo {
        content: "sub task".to_string(),
        id: 0,
        status: "in_progress".to_string(),
        evidence: None,
        waits_on: None,
    }]));
    let sub_agent = hrdr_agent::Agent::new(hrdr_agent::AgentConfig::default()).unwrap();
    h.app.registry.register(hrdr_agent::AgentEntry {
        key: sub_key,
        bg_id: None,
        tool_id: Some("call-1".to_string()),
        label: "explorer".to_string(),
        profile: None,
        model: "haiku".to_string(),
        provider: None,
        base_url: String::new(),
        effort: None,
        auto_compact: true,
        compaction_reserved: 0,
        auto_compact_at: None,
        sandbox: hrdr_tools::SandboxMode::None,
        todos: sub_todos.clone(),
        goal: Default::default(),
        background_tasks: Default::default(),
        usage: hrdr_agent::AgentUsage::default(),
        events: hrdr_agent::event_log(),
        stamp: std::sync::Arc::new(hrdr_agent::StampSource::new()),
        reasoning_open: false,
        pending_notices: Vec::new(),
        turn: hrdr_agent::TurnStats::default(),
        agent: hrdr_agent::AgentState::Loaded(hrdr_agent::AgentHandle::new(sub_agent)),
        mailbox: hrdr_agent::Mailbox::new(),
        running: true,
        compacting: false,
        done: false,
        delivered: false,
        pinned: false,
        transcript: None,
        transcript_dir: None,
        transcript_stem: None,
        restored: None,
        retention: Default::default(),
        peer_access: false,
        residency: None,
    });
    h.app.sync_panes();

    // Both lists are up: the plan on the active agent, and the agents working it.
    let mut term = Terminal::new(TestBackend::new(60, 24)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        screen.contains("main task"),
        "the active agent's todos stay while a sub-agent runs:\n{screen}"
    );
    assert!(
        screen.contains("explorer"),
        "and so does the list:\n{screen}"
    );

    // And they are still there once the sub-agent is done.
    h.app.registry.update(sub_key, |s| {
        s.running = false;
        s.done = true;
    });
    h.app.sync_panes();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(screen.contains("main task"), "still listed:\n{screen}");
}

/// The todo panel sits off the block above it with exactly one blank row
/// between — the block's own bottom pad — and no extra separator of its own,
/// so the list spaces exactly like a transcript entry. Regression: the panel
/// used to emit a separator of its own, leaving two stacked blanks above the
/// todo list.
#[tokio::test]
async fn the_todo_panel_sits_one_blank_row_off_the_block_above() {
    const WIDTH: u16 = 60;
    let mut h = Harness::new(vec![]).await;
    *h.app.todos.lock().unwrap() = vec![hrdr_agent::Todo {
        content: "SHIP IT NOW".to_string(),
        id: 7,
        status: "in_progress".to_string(),
        evidence: None,
        waits_on: None,
    }];
    h.app.push_entry(Entry::assistant("hello there"));

    let mut term = Terminal::new(TestBackend::new(WIDTH, 24)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let buf = term.backend().buffer();
    // The content band only — the scrollbar column is not block content.
    let rect = h.app.transcript_rect;
    let row_text = |y: u16| -> String {
        (rect.x..rect.x + rect.w)
            .filter_map(|x| {
                buf.cell(ratatui::layout::Position::new(x, y))
                    .map(|c| c.symbol().to_string())
            })
            .collect()
    };
    let content_y = (0..24)
        .find(|&y| row_text(y).contains("hello there"))
        .expect("the block content renders");
    let todo_y = (0..24)
        .find(|&y| row_text(y).contains("SHIP IT NOW"))
        .expect("the todo renders");
    // Between the block's content and the todo's content there is exactly ONE
    // entirely-blank row — the block's own bottom pad — then the todo's ┃ pad
    // row. The panel no longer emits a separator of its own (two stacked
    // blanks above the todo list was the reported extra line).
    let blanks: Vec<u16> = (content_y + 1..todo_y)
        .filter(|&y| row_text(y).trim().is_empty())
        .collect();
    assert_eq!(
        blanks,
        vec![content_y + 1, content_y + 2],
        "exactly two blank rows in the band — the block's bottom pad and the \
         todo's own top pad, no separator of its own: rows {content_y}..{todo_y}"
    );
    let full_row = |y: u16| -> String {
        (0..WIDTH)
            .filter_map(|x| {
                buf.cell(ratatui::layout::Position::new(x, y))
                    .map(|c| c.symbol().to_string())
            })
            .collect()
    };
    assert!(
        full_row(todo_y - 1).starts_with(crate::ui::BORDER_BAR),
        "the row above the todo content is its ┃ pad: {:?}",
        full_row(todo_y - 1)
    );
}

// ---------------------------------------------------------------------------
// Resume-path layout probes (the "todo panel cut off 1 row" report, revisited)
// ---------------------------------------------------------------------------
//
// The reported bug: with the transcript fully scrolled down (following,
// `offset 0`) the todo panel's last row sat one line below the visible area —
// the scrollbar's `↓` landed on the `▸ N finished` toggle row while the
// panel's bottom pad stayed cut off, as if the transcript area ended a row
// early. Fresh-session probes at every height (11–30) never reproduced it; the
// one variable they never drove was the RESUME path — the report came from a
// resumed session, and resume rebuilds the transcript from the session's
// sibling jsonl (`Session::load_path` → `read_transcript`) and re-pins the
// follow state (`apply_session` → `scroll_offset = 0`).
//
// Each probe below runs that path for real: session A autosaves a turn that
// leaves a todo list, session B — a second, fresh app — resumes session A
// through `resume_locked_path` (the shared `/resume` body), and renders at
// every terminal height with `offset 0`. The layout is correct when the last
// panel's LAST BODY ROW sits strictly above the transcript area's last row
// (the scrollbar's `↓`) — i.e. the panel's bottom pad renders beneath it,
// inside the visible area.

/// Resume + following + a todo panel: at every terminal height the panel's
/// last body row (the `▸ N finished` toggle) must not land on the transcript
/// area's last row.
#[tokio::test]
async fn resumed_session_todo_panel_is_not_cut_off_when_following() {
    let _data_home = isolated_data_home();

    // Session A: one turn that leaves an in-progress todo AND a finished one —
    // the finished item is what makes the `▸ 1 finished` toggle row render.
    let mut a = Harness::new(vec![
        MockReply::ToolCall {
            name: "todo_create".to_string(),
            args: r#"{"items":[{"content":"write more tests","status":"in_progress"},{"content":"finish review","status":"completed","evidence":"ran the suite"}]}"#
                .to_string(),
        },
        MockReply::Text("Planned.".to_string()),
    ])
    .await;
    a.submit("make a plan").await;
    a.save_drain().await; // the session must be on disk before it can be resumed
    let id = a
        .app
        .state()
        .id
        .clone()
        .expect("the turn's autosave assigned a session id");
    let cwd = a.app.current_cwd();
    let path = hrdr_app::session_file_path(&cwd, &id);
    // Release session A's open-lock so the second instance can take it.
    a.app.active_lock = None;

    // Session B: a fresh app resumes A's session through the real resume path.
    let mut b = Harness::new(vec![]).await;
    b.app.resume_locked_path(id.clone(), &path);
    assert_eq!(
        b.app.state().id.as_deref(),
        Some(id.as_str()),
        "the resumed session is active"
    );
    assert_eq!(b.app.scroll_offset, 0, "resume follows the newest output");
    // The resumed transcript is the jsonl REBUILD: the tool call survived, and
    // the never-persisted chrome (the header banner) did not come back.
    let kinds: Vec<&EntryKind> = b.app.transcript().iter().map(|e| &e.kind).collect();
    assert!(
        kinds
            .iter()
            .any(|k| matches!(k, EntryKind::Tool { name, .. } if name == "todo_create")),
        "the todo call survived the resume rebuild: {kinds:?}"
    );
    assert!(
        !kinds.iter().any(|k| matches!(k, EntryKind::Header)),
        "chrome (the header) is never persisted: {kinds:?}"
    );
    // The resumed session's todos came back with it (the panel reads the
    // shared list).
    assert_eq!(
        b.app.todos.lock().unwrap().len(),
        2,
        "the resumed session's todos were adopted"
    );

    // The probe: following at every height, the toggle row must sit ABOVE the
    // transcript area's last row — the row the scrollbar's `↓` occupies. On the
    // reported bug the `↓` landed ON the toggle row, i.e. the panel's bottom
    // pad was cut off below the visible area.
    for height in 11..=30u16 {
        let screen = b.render_h(height);
        let toggle_y = line_index_of(&screen, "▸ 1 finished")
            .unwrap_or_else(|| panic!("toggle row missing at height {height}:\n{screen}"));
        let down_y = scrollbar_end_row(&screen)
            .unwrap_or_else(|| panic!("scrollbar ↓ missing at height {height}:\n{screen}"));
        assert!(
            toggle_y < down_y,
            "height {height}: the todo panel's toggle row ({toggle_y}) sits on the \
             transcript area's last row ({down_y}) — the panel's bottom pad is cut off:\n{screen}"
        );
    }
}

/// The same resume probe with a finished sub-agent present, matching the
/// original probes' coverage: the agent switcher panel renders BELOW the todo
/// panel, so its last body row (the finished sub-agent's `✓` row) is the one
/// that must not land on the transcript area's last row.
#[tokio::test]
async fn resumed_session_panels_are_not_cut_off_with_a_finished_subagent() {
    let _data_home = isolated_data_home();

    // Session A: as above — a turn that leaves a todo list, autosaved.
    let mut a = Harness::new(vec![
        MockReply::ToolCall {
            name: "todo_create".to_string(),
            args: r#"{"items":[{"content":"write more tests","status":"in_progress"},{"content":"finish review","status":"completed","evidence":"ran the suite"}]}"#
                .to_string(),
        },
        MockReply::Text("Planned.".to_string()),
    ])
    .await;
    a.submit("make a plan").await;
    a.save_drain().await;
    let id = a
        .app
        .state()
        .id
        .clone()
        .expect("the turn's autosave assigned a session id");
    let cwd = a.app.current_cwd();
    let path = hrdr_app::session_file_path(&cwd, &id);
    a.app.active_lock = None;

    // Session B resumes A's session, then gains a FINISHED sub-agent — the
    // switcher panel below the todo panel renders its row.
    let mut b = Harness::new(vec![]).await;
    b.app.resume_locked_path(id.clone(), &path);
    let sub_agent = hrdr_agent::Agent::new(hrdr_agent::AgentConfig::default()).unwrap();
    b.app.registry.register(hrdr_agent::AgentEntry {
        key: 1,
        bg_id: None,
        tool_id: Some("call-1".to_string()),
        label: "done-sub".to_string(),
        profile: None,
        model: "haiku".to_string(),
        provider: None,
        base_url: String::new(),
        effort: None,
        auto_compact: true,
        compaction_reserved: 0,
        auto_compact_at: None,
        sandbox: hrdr_tools::SandboxMode::None,
        todos: Default::default(),
        goal: Default::default(),
        background_tasks: Default::default(),
        usage: hrdr_agent::AgentUsage::default(),
        events: hrdr_agent::event_log(),
        stamp: std::sync::Arc::new(hrdr_agent::StampSource::new()),
        reasoning_open: false,
        pending_notices: Vec::new(),
        turn: hrdr_agent::TurnStats::default(),
        agent: hrdr_agent::AgentState::Loaded(hrdr_agent::AgentHandle::new(sub_agent)),
        mailbox: hrdr_agent::Mailbox::new(),
        running: false,
        compacting: false,
        done: true,
        delivered: false,
        pinned: false,
        transcript: None,
        transcript_dir: None,
        transcript_stem: None,
        restored: None,
        retention: Default::default(),
        peer_access: false,
        residency: None,
    });

    // The finished sub-agent's `✓` row is the switcher panel's last body row;
    // it must stay above the transcript area's last row at every height.
    for height in 11..=30u16 {
        let screen = b.render_h(height);
        let sub_y = line_index_of(&screen, "✓ subagent · done-sub").unwrap_or_else(|| {
            panic!("finished sub-agent row missing at height {height}:\n{screen}")
        });
        let down_y = scrollbar_end_row(&screen)
            .unwrap_or_else(|| panic!("scrollbar ↓ missing at height {height}:\n{screen}"));
        assert!(
            sub_y < down_y,
            "height {height}: the finished sub-agent row ({sub_y}) sits on the \
             transcript area's last row ({down_y}) — the switcher's bottom pad is cut off:\n{screen}"
        );
    }
}
