//! The mouse: hit targets, hover, toasts and drag-to-copy selection.

use super::*;

/// The click rect for a tool block is derived from where it lands on screen,
/// which the group chunk build must keep accurate. A lone tool call is its own
/// group of one: collapsed, the hit rect covers the summary row that heads it;
/// after a click expands it, the same rect covers the tool's own header inside
/// the summary section.
#[tokio::test]
async fn a_lone_tool_block_hit_rect_tracks_its_header() {
    let long_output: String = (0..12).map(|i| format!("line {i}\n")).collect();
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::user("go"));
    h.app.push_entry(Entry::reasoning("thinking"));
    h.app.push_entry(Entry::assistant("")); // borrows its label from the thought
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "c1".into(),
        name: "shell".into(),
        args: r#"{"command":"ls"}"#.into(),
        result: long_output,
        ok: true,
        done: true,
    }));

    let mut term = Terminal::new(TestBackend::new(40, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();

    // Collapsed: the recorded hit rect must cover the row the summary renders on.
    let buf = term.backend().buffer();
    let summary_y = (0..30)
        .find(|&y| {
            (0..39)
                .filter_map(|x| {
                    buf.cell(Position::new(x, y))
                        .map(|c| c.symbol().to_string())
                })
                .collect::<String>()
                .contains("Ran 1 command")
        })
        .expect("tool summary rendered");
    let (rect, _) = h
        .app
        .tool_hits
        .iter()
        .copied()
        .find(|(r, _)| r.contains(2, summary_y))
        .expect("a tool hit rect on the summary");
    assert!(
        rect.contains(2, summary_y),
        "the tool hit rect misses the summary at row {summary_y}"
    );

    // Expand: the call renders below the summary as its own block, covered by
    // a tool hit rect so clicking anywhere on the call collapses the group.
    click_at(&mut h.app, 2, summary_y);
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let buf = term.backend().buffer();
    let header_y = (0..30)
        .find(|&y| {
            (0..39)
                .filter_map(|x| {
                    buf.cell(Position::new(x, y))
                        .map(|c| c.symbol().to_string())
                })
                .collect::<String>()
                .contains("✓ shell")
        })
        .expect("tool header rendered after expansion");
    let (rect, _) = h
        .app
        .tool_hits
        .iter()
        .copied()
        .find(|(r, _)| r.contains(2, header_y))
        .expect("a tool hit rect on the call's header");
    assert!(
        rect.contains(2, header_y),
        "the tool hit rect misses the tool header at row {header_y}"
    );
}

/// Copy/paste feedback goes to a toast, not the transcript: it is chrome about
/// the terminal, not part of the conversation, and it dismisses itself.
#[tokio::test]
async fn a_toast_paints_over_the_screen() {
    let mut h = Harness::new(vec![]).await;
    h.app.toasts.info("copied 2 lines");

    let mut term = Terminal::new(TestBackend::new(60, 20)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();

    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        screen.contains("copied 2 lines"),
        "the toast renders:\n{screen}"
    );
    assert!(
        !h.app
            .transcript()
            .iter()
            .any(|e| format!("{:?}", e.kind).contains("copied 2 lines")),
        "and stays out of the transcript"
    );
}

/// A selection that runs to the right-hand edge copies the TEXT and stops: no
/// scrollbar column, and no run of padding behind it.
///
/// The regression: `draw_transcript` published the selectable rect from `area`
/// while drawing the text into `area.width - 1`, so a drag could reach one column
/// further right than anything was ever painted. Every copied line ended in the
/// scrollbar's `│`, and because a box-drawing character is not whitespace, the
/// trailing-blank trim stopped at it and kept the padding in front of it too.
#[tokio::test]
async fn a_selection_to_the_edge_copies_no_scrollbar_and_no_padding() {
    const WIDTH: u16 = 40;

    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::assistant("PICKME"));

    let mut term = Terminal::new(TestBackend::new(WIDTH, 20)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();

    let rect = h.app.transcript_rect;
    assert_eq!(
        rect.x + rect.w,
        WIDTH - 1,
        "the selectable rect stops one column short of the frame — that column is \
         the scrollbar's, and nothing writes text into it"
    );

    // Find the row the reply landed on, then select that whole row edge to edge.
    let row = (rect.y..rect.y + rect.h)
        .find(|&row| {
            (rect.x..rect.x + rect.w).any(|col| {
                term.backend()
                    .buffer()
                    .cell(ratatui::layout::Position::new(col, row))
                    .is_some_and(|c| c.symbol() == "P")
            })
        })
        .expect("the reply is on screen");

    let mut buf = term.backend().buffer().clone();
    let last = rect.x + rect.w - 1;
    let text = ui::paint_selection(&mut buf, rect, ((rect.x, row), (last, row)));

    assert!(
        text.contains("PICKME"),
        "the reply's text is copied: {text:?}"
    );
    assert!(
        !text.contains('│'),
        "no scrollbar column in the copied text: {text:?}"
    );
    assert_eq!(
        text,
        text.trim_end(),
        "and nothing trailing behind it: {text:?}"
    );
}

/// A selection that runs to the left-hand edge copies the TEXT and stops: no
/// `┃` border column, and no block padding in front of it.
///
/// The regression: `transcript_rect` began at the block's left edge, where a
/// user row draws its `┃` and its padding — so a drag across a user prompt (or
/// any multi-row selection, whose continuation rows start at the rect's left)
/// copied the border character into every line. The rect now begins at the
/// first content column, the way its right edge already stops before the
/// scrollbar column.
#[tokio::test]
async fn a_selection_to_the_edge_copies_no_border_bar_and_no_padding() {
    const WIDTH: u16 = 40;

    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    // A user prompt wears the `┃` border — the surface whose bar used to land
    // in the copied text.
    h.app.push_entry(Entry::user("PICKME"));

    let mut term = Terminal::new(TestBackend::new(WIDTH, 20)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();

    let rect = h.app.transcript_rect;
    let row = (rect.y..rect.y + rect.h)
        .find(|&row| {
            (rect.x..rect.x + rect.w).any(|col| {
                term.backend()
                    .buffer()
                    .cell(ratatui::layout::Position::new(col, row))
                    .is_some_and(|c| c.symbol() == "P")
            })
        })
        .expect("the reply is on screen");

    let mut buf = term.backend().buffer().clone();
    let last = rect.x + rect.w - 1;
    let text = ui::paint_selection(&mut buf, rect, ((rect.x, row), (last, row)));

    assert!(
        text.contains("PICKME"),
        "the reply's text is copied: {text:?}"
    );
    assert!(
        !text.contains('┃'),
        "no border bar in the copied text: {text:?}"
    );
    assert_eq!(
        text,
        text.trim(),
        "and nothing leading or trailing it: {text:?}"
    );
}

/// The scrollbar column is not text, so pressing on it starts no selection.
#[tokio::test]
async fn a_press_on_the_scrollbar_column_starts_no_selection() {
    use crossterm::event::{
        MouseButton,
        MouseEvent,
        MouseEventKind,
    };
    const WIDTH: u16 = 40;

    let mut h = Harness::new(vec![]).await;
    h.app.push_entry(Entry::assistant("something to look at"));
    let mut term = Terminal::new(TestBackend::new(WIDTH, 20)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();

    let rect = h.app.transcript_rect;
    let press = |column| MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column,
        row: rect.y + 1,
        modifiers: crossterm::event::KeyModifiers::empty(),
    };

    h.app.on_mouse(press(WIDTH - 1));
    assert!(
        h.app.selection.is_none(),
        "the scrollbar column holds no text, so a press there is not a drag"
    );

    // The last TEXT column still starts one, so the rect was not simply shrunk
    // out of usefulness.
    h.app.on_mouse(press(WIDTH - 2));
    assert!(
        h.app.selection.is_some(),
        "the rightmost text column is still selectable"
    );
}

/// The block chrome at the transcript's left edge is not text, so pressing on
/// it starts no selection — the same rule as the scrollbar column on the right.
/// Only the content band (two columns in, one short of the edge) is selectable.
#[tokio::test]
async fn a_press_on_the_left_padding_column_starts_no_selection() {
    use crossterm::event::{
        MouseButton,
        MouseEvent,
        MouseEventKind,
    };
    const WIDTH: u16 = 40;

    let mut h = Harness::new(vec![]).await;
    // A user row wears the `┃` at the very left — the chrome a press must skip.
    h.app.push_entry(Entry::user("something to look at"));
    let mut term = Terminal::new(TestBackend::new(WIDTH, 20)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();

    let rect = h.app.transcript_rect;
    let press = |column| MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column,
        row: rect.y + 1,
        modifiers: crossterm::event::KeyModifiers::empty(),
    };

    h.app.on_mouse(press(0));
    assert!(
        h.app.selection.is_none(),
        "the ┃ column holds no text, so a press there is not a drag"
    );
    h.app.on_mouse(press(1));
    assert!(
        h.app.selection.is_none(),
        "the padding column holds no text either"
    );
    h.app.on_mouse(press(rect.x));
    assert!(
        h.app.selection.is_some(),
        "the content band is where a drag starts"
    );
}

/// Copying from the input box grabs the content only — no `┃` (the prompt's
/// rule is at the pane's left edge), no padding — the same content band every
/// other surface selects.
#[tokio::test]
async fn input_box_copy_contains_no_border_or_padding() {
    const WIDTH: u16 = 40;

    let mut h = Harness::new(vec![]).await;
    h.app.editor.set_content("PICKME from the box");

    let mut term = Terminal::new(TestBackend::new(WIDTH, 20)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();

    let rect = h.app.input_rect;
    let row = (rect.y..rect.y + rect.h)
        .find(|&row| {
            (rect.x..rect.x + rect.w).any(|col| {
                term.backend()
                    .buffer()
                    .cell(ratatui::layout::Position::new(col, row))
                    .is_some_and(|c| c.symbol() == "P")
            })
        })
        .expect("the input text is on screen");

    let mut buf = term.backend().buffer().clone();
    let last = rect.x + rect.w - 1;
    let text = ui::paint_selection(&mut buf, rect, ((rect.x, row), (last, row)));

    assert!(
        text.contains("PICKME from the box"),
        "the input text is copied: {text:?}"
    );
    assert!(
        !text.contains('┃'),
        "the prompt's border rule stays out of the copy: {text:?}"
    );
    assert_eq!(
        text,
        text.trim(),
        "nothing leading or trailing the text: {text:?}"
    );
}

/// A todo-panel row copies its content only — the green rule at the panel's
/// left edge stays out of the copy, like the scrollbar does on the right.
#[tokio::test]
async fn todo_panel_copy_contains_no_rule() {
    const WIDTH: u16 = 50;

    let mut h = Harness::new(vec![]).await;
    *h.app.todos.lock().unwrap() = vec![hrdr_agent::Todo {
        content: "SHIP IT NOW".to_string(),
        id: 7,
        status: "in_progress".to_string(),
        evidence: None,
        waits_on: None,
    }];

    let mut term = Terminal::new(TestBackend::new(WIDTH, 24)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();

    let rect = h.app.transcript_rect;
    let row_text = |row: u16| -> String {
        (rect.x..rect.x + rect.w)
            .filter_map(|col| {
                term.backend()
                    .buffer()
                    .cell(ratatui::layout::Position::new(col, row))
                    .map(|c| c.symbol().to_string())
            })
            .collect()
    };
    let row = (rect.y..rect.y + rect.h)
        .find(|&row| row_text(row).contains("SHIP IT NOW"))
        .expect("the todo renders on screen");

    let mut buf = term.backend().buffer().clone();
    let last = rect.x + rect.w - 1;
    let text = ui::paint_selection(&mut buf, rect, ((rect.x, row), (last, row)));

    assert!(
        text.contains("SHIP IT NOW"),
        "the todo content is copied: {text:?}"
    );
    assert!(
        !text.contains('┃'),
        "the panel's green rule stays out of the copy: {text:?}"
    );
    assert_eq!(
        text,
        text.trim(),
        "nothing leading or trailing the row: {text:?}"
    );
}

/// Dragging across the transcript selects the cells under the pointer and, when
/// the button comes up, copies what they say — the drag never reaches the tool
/// block it started on, so selecting text can't toggle a block open.
#[tokio::test]
async fn dragging_the_transcript_selects_and_copies_instead_of_clicking() {
    use crossterm::event::{
        MouseButton,
        MouseEvent,
        MouseEventKind,
    };

    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::user("go"));
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "c1".into(),
        name: "shell".into(),
        args: r#"{"command":"ls"}"#.into(),
        result: "SELECTABLE".into(),
        ok: true,
        done: true,
    }));

    let mut term = Terminal::new(TestBackend::new(40, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let (rect, _) = h.app.tool_hits.first().copied().expect("a tool hit rect");
    let mouse = |kind, column, row| MouseEvent {
        kind,
        column,
        row,
        modifiers: crossterm::event::KeyModifiers::empty(),
    };

    // Press on the tool summary row, drag two cells along it, release. (The
    // summary block's first row is its top pad; the text sits one row down.)
    let summary_row = rect.y + 1;
    h.app.on_mouse(mouse(
        MouseEventKind::Down(MouseButton::Left),
        2,
        summary_row,
    ));
    h.app.on_mouse(mouse(
        MouseEventKind::Drag(MouseButton::Left),
        12,
        summary_row,
    ));
    assert!(h.app.selection.is_some(), "the drag started a selection");
    h.app.on_mouse(mouse(
        MouseEventKind::Up(MouseButton::Left),
        12,
        summary_row,
    ));
    assert!(h.app.pending_copy, "releasing a drag queues the copy");
    assert!(
        h.app.tool_groups.is_empty(),
        "a drag is not a click: it leaves the group state untouched"
    );

    // The frame after the release harvests the cells and reports the result.
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(!h.app.pending_copy, "the copy ran on the next frame");
    assert!(
        h.app.toasts.last_body().is_some(),
        "the copy says how it went in a toast"
    );

    // Anything that redraws those cells drops the selection.
    h.press(KeyCode::Char('x'));
    assert!(h.app.selection.is_none(), "a keypress clears the selection");
}

/// Select-to-copy works over the input pane too: a drag that starts and ends
/// inside the input box copies the text it crosses, exactly like a drag over
/// the transcript.
#[tokio::test]
async fn dragging_the_input_box_selects_and_copies() {
    use crossterm::event::{
        MouseButton,
        MouseEvent,
        MouseEventKind,
    };

    let mut h = Harness::new(vec![]).await;
    h.type_str("hello");
    let mut term = Terminal::new(TestBackend::new(40, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let rect = h.app.input_rect;
    assert!(rect.h > 0, "the input pane was drawn");

    // The pane pads one row top and BLOCK_PAD_X columns left; find the `h` the
    // editor rendered — the typed word runs from there.
    let text_row = rect.y + 1;
    let start = (rect.x..rect.x + rect.w)
        .find(|&col| {
            term.backend()
                .buffer()
                .cell(ratatui::layout::Position::new(col, text_row))
                .is_some_and(|c| c.symbol() == "h")
        })
        .expect("the typed text renders in the input pane");
    let end = start + 4; // the five cells of "hello" are start..=end
    let mut buf = term.backend().buffer().clone();
    assert_eq!(
        ui::paint_selection(&mut buf, rect, ((start, text_row), (end, text_row))),
        "hello",
        "the cells under the drag hold the typed text"
    );

    let mouse = |kind, column, row| MouseEvent {
        kind,
        column,
        row,
        modifiers: crossterm::event::KeyModifiers::empty(),
    };
    h.app.on_mouse(mouse(
        MouseEventKind::Down(MouseButton::Left),
        start,
        text_row,
    ));
    h.app.on_mouse(mouse(
        MouseEventKind::Drag(MouseButton::Left),
        end,
        text_row,
    ));
    assert!(
        h.app.selection.is_some(),
        "a press in the input box starts a selection"
    );
    h.app
        .on_mouse(mouse(MouseEventKind::Up(MouseButton::Left), end, text_row));
    assert!(h.app.pending_copy, "releasing the drag queues the copy");

    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(!h.app.pending_copy, "the copy ran on the next frame");
    assert!(
        h.app.toasts.last_body().is_some(),
        "the copy says how it went in a toast"
    );
}

/// Select-to-copy works over the status bar too: dragging across its text
/// copies it, like the bottom line of any terminal.
#[tokio::test]
async fn dragging_the_status_bar_selects_and_copies() {
    use crossterm::event::{
        MouseButton,
        MouseEvent,
        MouseEventKind,
    };

    let mut h = Harness::new(vec![]).await;
    h.app.statusbar_mode = hrdr_app::StatusBarMode::Truncate;
    let mut term = Terminal::new(TestBackend::new(40, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let rect = h.app.status_rect;
    assert!(rect.h > 0, "the status bar was drawn");

    // The block's text sits inside its padding — the padded style's top blank
    // row is one of them, the snug default has none: find the first cell on the
    // bar's first row that carries text (skipping the blanket blanks).
    let text_row = (rect.y..rect.y + rect.h)
        .find(|&row| {
            (rect.x..rect.x + rect.w).any(|col| {
                term.backend()
                    .buffer()
                    .cell(ratatui::layout::Position::new(col, row))
                    .is_some_and(|c| !c.symbol().trim().is_empty() && c.symbol() != "│")
            })
        })
        .expect("the status bar has text to select");
    let start = (rect.x..rect.x + rect.w)
        .find(|&col| {
            term.backend()
                .buffer()
                .cell(ratatui::layout::Position::new(col, text_row))
                .is_some_and(|c| !c.symbol().trim().is_empty() && c.symbol() != "│")
        })
        .expect("the status bar has text to select");
    let end = start + 2;
    let mut buf = term.backend().buffer().clone();
    let expected = ui::paint_selection(&mut buf, rect, ((start, text_row), (end, text_row)));
    assert!(
        !expected.trim().is_empty(),
        "the cells under the status drag hold real text"
    );

    let mouse = |kind, column, row| MouseEvent {
        kind,
        column,
        row,
        modifiers: crossterm::event::KeyModifiers::empty(),
    };
    h.app.on_mouse(mouse(
        MouseEventKind::Down(MouseButton::Left),
        start,
        text_row,
    ));
    h.app.on_mouse(mouse(
        MouseEventKind::Drag(MouseButton::Left),
        end,
        text_row,
    ));
    assert!(
        h.app.selection.is_some(),
        "a press in the status bar starts a selection"
    );
    h.app
        .on_mouse(mouse(MouseEventKind::Up(MouseButton::Left), end, text_row));
    assert!(h.app.pending_copy, "releasing the drag queues the copy");

    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(!h.app.pending_copy, "the copy ran on the next frame");
    assert!(
        h.app.toasts.last_body().is_some(),
        "the copy says how it went in a toast"
    );
}

/// Moving the pointer over a clickable row or status-bar segment shifts every
/// cell's background, paints no underline, leaves other targets alone, and
/// restores the cells when the pointer moves off.
#[tokio::test]
async fn hovering_a_clickable_row_or_segment_shifts_its_background_and_clears_elsewhere() {
    use ratatui::style::Modifier;

    let mut h = Harness::native().await;
    push_background_command(&mut h, 41, "shell: sleep 30", "");

    let mut term = Terminal::new(TestBackend::new(90, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let baseline = term.backend().buffer().clone();

    let bg_btn = h
        .app
        .background_button
        .expect("running command publishes the bg count segment");
    let bg_row = h
        .app
        .row_hits
        .iter()
        .find_map(|(r, hit)| matches!(hit, ui::RowHit::Background(41, None)).then_some(*r))
        .expect("running command publishes a clickable panel row");

    let rect_background_changed =
        |term: &Terminal<TestBackend>, rect: crate::app::HitRect| -> bool {
            let after = term.backend().buffer();
            (rect.y..rect.y + rect.h).all(|y| {
                (rect.x..rect.x + rect.w).all(|x| {
                    let pos = Position::new(x, y);
                    match (baseline.cell(pos), after.cell(pos)) {
                        (Some(before), Some(after)) => {
                            before.bg != after.bg && !after.modifier.contains(Modifier::UNDERLINED)
                        }
                        _ => false,
                    }
                })
            })
        };
    let rect_unchanged = |term: &Terminal<TestBackend>, rect: crate::app::HitRect| -> bool {
        let after = term.backend().buffer();
        (rect.y..rect.y + rect.h).all(|y| {
            (rect.x..rect.x + rect.w).all(|x| {
                let pos = Position::new(x, y);
                match (baseline.cell(pos), after.cell(pos)) {
                    (Some(before), Some(after)) => {
                        before.bg == after.bg
                            && before.fg == after.fg
                            && before.modifier == after.modifier
                    }
                    _ => false,
                }
            })
        })
    };
    let rect_any_underlined = |term: &Terminal<TestBackend>, rect: crate::app::HitRect| -> bool {
        let buf = term.backend().buffer();
        (rect.y..rect.y + rect.h).any(|y| {
            (rect.x..rect.x + rect.w).any(|x| {
                buf.cell(Position::new(x, y))
                    .is_some_and(|c| c.modifier.contains(Modifier::UNDERLINED))
            })
        })
    };

    assert!(
        !rect_any_underlined(&term, bg_row) && !rect_any_underlined(&term, bg_btn),
        "no hover underline is painted before the terminal reports pointer motion"
    );

    assert!(h.app.on_mouse(mouse_move(bg_row.x + 1, bg_row.y)));
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(
        rect_background_changed(&term, bg_row),
        "hovering a clickable row changes every cell's background"
    );
    assert!(
        !rect_any_underlined(&term, bg_row),
        "hovering a clickable row paints no underline"
    );
    assert!(
        rect_unchanged(&term, bg_btn),
        "other clickable rects keep their background"
    );

    assert!(h.app.on_mouse(mouse_move(bg_btn.x + 1, bg_btn.y)));
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(
        rect_background_changed(&term, bg_btn),
        "hovering the status bar's bg count segment changes its background"
    );
    assert!(
        !rect_any_underlined(&term, bg_btn),
        "the status bar segment paints no underline"
    );
    assert!(
        rect_unchanged(&term, bg_row),
        "moving away from the row restores its background"
    );

    assert!(h.app.on_mouse(mouse_move(0, 0)));
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(
        rect_unchanged(&term, bg_row) && rect_unchanged(&term, bg_btn),
        "moving onto a non-clickable cell clears hover everywhere"
    );
    assert!(
        !rect_any_underlined(&term, bg_row) && !rect_any_underlined(&term, bg_btn),
        "never an underline on the cleared frame"
    );
}

/// Hover is a background shift, not a glyph or a modifier, so it survives the
/// ASCII glyph pass on a modal's `[X]` close button (such as the `?` / `/help`
/// layout) without changing the label.
#[tokio::test]
async fn hover_background_survives_ascii_sanitization_on_modal_close() {
    use ratatui::style::Modifier;

    let mut h = Harness::native().await;
    h.app.glyphs = hrdr_app::Glyphs::Ascii;
    h.type_str("/help");
    h.press(KeyCode::Enter);

    let mut term = Terminal::new(TestBackend::new(90, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let baseline = term.backend().buffer().clone();
    let close = h.app.modal_close.expect("the help modal publishes its [X]");

    assert!(h.app.on_mouse(mouse_move(close.x + 1, close.y)));
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();

    let buf = term.backend().buffer();
    let label: String = (close.x..close.x + close.w)
        .filter_map(|x| buf.cell(Position::new(x, close.y)).map(|c| c.symbol()))
        .collect();
    assert_eq!(label, "[X]", "the close rect covers the [X] button");
    for x in close.x..close.x + close.w {
        let pos = Position::new(x, close.y);
        let before = baseline.cell(pos).unwrap();
        let after = buf.cell(pos).unwrap();
        assert_ne!(
            after.bg, before.bg,
            "cell at ({x}, {}) must keep its hover background after ASCII sanitize",
            close.y
        );
        assert!(
            !after.modifier.contains(Modifier::UNDERLINED),
            "cell at ({x}, {}) must not be underlined by hover",
            close.y
        );
    }
}

/// With colours off (`ColorDepth::None`) every background is reset before it
/// reaches the terminal, so hover has nothing to shift; it must not fall back
/// to an underline or alter the label.
#[tokio::test]
async fn hover_paints_no_underline_at_monochrome_depth() {
    use ratatui::style::Modifier;

    let mut h = Harness::native().await;
    h.app.color_depth = hrdr_app::ColorDepth::None;
    h.type_str("/help");
    h.press(KeyCode::Enter);

    let mut term = Terminal::new(TestBackend::new(90, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let close = h.app.modal_close.expect("the help modal publishes its [X]");

    assert!(h.app.on_mouse(mouse_move(close.x + 1, close.y)));
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();

    let buf = term.backend().buffer();
    let label: String = (close.x..close.x + close.w)
        .filter_map(|x| buf.cell(Position::new(x, close.y)).map(|c| c.symbol()))
        .collect();
    assert_eq!(label, "[X]", "the close rect covers the [X] button");
    for x in close.x..close.x + close.w {
        let cell = buf.cell(Position::new(x, close.y)).unwrap();
        assert!(
            !cell.modifier.contains(Modifier::UNDERLINED),
            "cell at ({x}, {}) must not be underlined at monochrome depth",
            close.y
        );
    }
}

/// A block with no click or expand action is not a hover target: a verbose-mode
/// activity section is already fully expanded, a full-fit `edit`/`replace` diff
/// is not collapsible, and ordinary assistant/user blocks have no action.
/// An expandable section summary and its children stay hoverable when clicking
/// them does something.
#[tokio::test]
async fn non_actionable_blocks_are_not_hover_targets() {
    use ratatui::style::Modifier;

    let long_output: String = (0..12).map(|i| format!("line {i}\n")).collect();
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::user("PROMPT-BLOCK"));
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "e1".into(),
        name: "edit".into(),
        args: r#"{"path":"src/lib.rs","old_string":"a","new_string":"b"}"#.into(),
        result: "@@ -1 +1 @@\n-a\n+b".into(),
        ok: true,
        done: true,
    }));
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "r1".into(),
        name: "replace".into(),
        args: r#"{"pattern":"old","replace":"new"}"#.into(),
        result: "@@ -1 +1 @@\n-old\n+new".into(),
        ok: true,
        done: true,
    }));
    h.app.push_entry(Entry::reasoning("thinking"));
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "c1".into(),
        name: "shell".into(),
        args: r#"{"command":"ls"}"#.into(),
        result: long_output,
        ok: true,
        done: true,
    }));
    h.app.push_entry(Entry::assistant("PLAIN-REPLY"));

    let mut term = Terminal::new(TestBackend::new(60, 40)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let baseline = term.backend().buffer().clone();

    let rect_any_underlined = |term: &Terminal<TestBackend>, row: u16| -> bool {
        let buf = term.backend().buffer();
        (0..buf.area.width).any(|x| {
            buf.cell(Position::new(x, row))
                .is_some_and(|c| c.modifier.contains(Modifier::UNDERLINED))
        })
    };
    let row_unchanged = |term: &Terminal<TestBackend>, row: u16| -> bool {
        let after = term.backend().buffer();
        (0..after.area.width).all(|x| {
            let pos = Position::new(x, row);
            match (baseline.cell(pos), after.cell(pos)) {
                (Some(before), Some(after)) => {
                    before.bg == after.bg
                        && before.fg == after.fg
                        && before.modifier == after.modifier
                }
                _ => false,
            }
        })
    };

    // Full-fit edit/replace diffs hold no click or hover target.
    for needle in ["edit src/lib.rs", "replace"] {
        let row = screen_row_of(&term, needle).unwrap_or_else(|| panic!("{needle} rendered"));
        assert!(
            h.app.tool_hits.iter().all(|(r, _)| !r.contains(2, row)),
            "{needle} publishes no hit rect"
        );
        let _ = h.app.on_mouse(mouse_move(2, row));
        assert_eq!(
            h.app.hovered_rect(),
            None,
            "a full-fit {needle} diff must not be a hover target"
        );
        term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
        assert!(
            row_unchanged(&term, row),
            "{needle} paints no hover highlight"
        );
        assert!(!rect_any_underlined(&term, row));
    }

    // Ordinary non-clickable blocks are not hover targets either.
    for needle in ["PROMPT-BLOCK", "PLAIN-REPLY"] {
        let row = screen_row_of(&term, needle).unwrap_or_else(|| panic!("{needle} rendered"));
        let _ = h.app.on_mouse(mouse_move(2, row));
        assert_eq!(
            h.app.hovered_rect(),
            None,
            "{needle} must not be a hover target"
        );
        term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
        assert!(
            row_unchanged(&term, row),
            "{needle} paints no hover highlight"
        );
    }

    // Collapsed, the shell section's summary is a click/expand target and
    // hoverable.
    let summary_row = screen_row_of(&term, "Ran 1 command").expect("summary rendered");
    assert!(h.app.on_mouse(mouse_move(2, summary_row)));
    assert!(
        h.app.hovered_rect().is_some(),
        "a collapsed section summary is a hover target"
    );

    // Under /verbose the section is already fully expanded, so its summary and
    // rendered tool calls hold no action and are not hover targets.
    h.app.verbose = true;
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let verbose_summary_row =
        screen_row_of(&term, "Ran 1 command").expect("verbose summary rendered");
    let _ = h.app.on_mouse(mouse_move(2, verbose_summary_row));
    assert_eq!(
        h.app.hovered_rect(),
        None,
        "a verbose-expanded section summary must not be hoverable"
    );
    let seq = h.app.tool_hits.clone();
    assert!(
        seq.iter()
            .all(|(_, target)| !matches!(target, ui::ChunkTarget::SectionSummary(_))),
        "verbose-expanded section summaries publish no hit target"
    );

    // Move off and capture the verbose frame, then hover each verbose section
    // row and confirm nothing highlights.
    let _ = h.app.on_mouse(mouse_move(0, 0));
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let verbose_baseline = term.backend().buffer().clone();
    let verbose_unchanged = |term: &Terminal<TestBackend>, row: u16| -> bool {
        let after = term.backend().buffer();
        (0..after.area.width).all(|x| {
            let pos = Position::new(x, row);
            match (verbose_baseline.cell(pos), after.cell(pos)) {
                (Some(before), Some(after)) => {
                    before.bg == after.bg
                        && before.fg == after.fg
                        && before.modifier == after.modifier
                }
                _ => false,
            }
        })
    };
    for needle in ["Ran 1 command", "✓ shell"] {
        let row = screen_row_of(&term, needle).unwrap_or_else(|| panic!("{needle} rendered"));
        let _ = h.app.on_mouse(mouse_move(2, row));
        assert_eq!(
            h.app.hovered_rect(),
            None,
            "verbose-expanded section {needle:?} must not be a hover target"
        );
        term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
        assert!(
            verbose_unchanged(&term, row),
            "verbose-expanded section {needle:?} paints no hover highlight"
        );
        assert!(!rect_any_underlined(&term, row));
    }

    // Without /verbose, expanding the section by clicking it puts its tool call
    // on screen as part of the collapsible section, so it stays hoverable.
    h.app.verbose = false;
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let summary_row = screen_row_of(&term, "Ran 1 command").expect("summary rendered");
    click_at(&mut h.app, 2, summary_row);
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let _ = h.app.on_mouse(mouse_move(0, 0));
    let tool_row = screen_row_of(&term, "✓ shell").expect("expanded tool rendered");
    assert!(
        h.app.on_mouse(mouse_move(2, tool_row)),
        "entering an expanded section's tool block triggers a hover redraw"
    );
    assert!(
        h.app.hovered_rect().is_some(),
        "an expanded section's tool block is a hover target (click collapses it)"
    );
}

/// Hovering a summary line highlights the pad row above its text, the text
/// and the pad row below it. The rows themselves keep the layout they had
/// before: the gap row between the summary and the model's reply is the
/// summary's own bottom pad, and the reply starts with its text. The reply is
/// not a hover target, so the highlight stops at the summary's bottom pad.
#[tokio::test]
async fn hovering_a_summary_covers_the_pad_rows_around_its_text() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::user("PROMPT"));
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "c1".into(),
        name: "shell".into(),
        args: r#"{"command":"ls"}"#.into(),
        result: "RES".into(),
        ok: true,
        done: true,
    }));
    h.app.push_entry(Entry::assistant("REPLY"));

    let mut term = Terminal::new(TestBackend::new(40, 20)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let baseline = term.backend().buffer().clone();
    let buf = term.backend().buffer();
    let screen = buffer_to_string(buf);
    let row = |y: u16| -> String {
        (0..buf.area.width.saturating_sub(1))
            .filter_map(|x| {
                buf.cell(Position::new(x, y))
                    .map(|c| c.symbol().to_string())
            })
            .collect()
    };
    let blank = |y: u16| without_bar(&row(y)).is_empty();

    let prompt = screen_row_of(&term, "PROMPT").expect("prompt rendered");
    let summary = screen_row_of(&term, "Ran 1 command").expect("summary rendered");
    let reply = screen_row_of(&term, "REPLY").expect("reply rendered");
    // The visible layout: prompt (top pad, text, bottom pad), summary (top pad,
    // text, bottom pad), reply (text, bottom pad).
    assert_eq!(prompt, 1, "{screen}");
    assert_eq!(summary, prompt + 3, "{screen}");
    assert_eq!(reply, summary + 2, "{screen}");
    for y in [0, prompt + 1, summary - 1, summary + 1, reply + 1] {
        assert!(blank(y), "row {y} is a blank pad row:\n{screen}");
    }

    // Hover the summary text row: its rect spans the pad above, the text and
    // the pad below.
    assert!(h.app.on_mouse(mouse_move(2, summary)));
    let rect = h.app.hovered_rect().expect("the summary is a hover target");
    assert_eq!(rect.y, summary - 1, "starts on the pad row above the text");
    assert_eq!(rect.h, 3, "pad row + text + pad row");
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let after = term.backend().buffer();

    let hovered = summary - 1..=summary + 1;
    for y in 0..h.app.transcript_height {
        let changed = (0..after.area.width).any(|x| {
            let pos = Position::new(x, y);
            match (baseline.cell(pos), after.cell(pos)) {
                (Some(before), Some(after)) => {
                    before.bg != after.bg
                        || before.fg != after.fg
                        || before.symbol() != after.symbol()
                }
                _ => false,
            }
        });
        assert_eq!(
            changed,
            hovered.contains(&y),
            "row {y} highlight membership:\n{}",
            buffer_to_string(after)
        );
    }
    // Painting the hover moves no symbol: the visible layout is unchanged.
    for y in 0..after.area.height {
        for x in 0..after.area.width {
            let pos = Position::new(x, y);
            assert_eq!(
                baseline.cell(pos).map(|c| c.symbol()),
                after.cell(pos).map(|c| c.symbol()),
                "symbol at ({x}, {y}) moved under hover"
            );
        }
    }
}

/// In the compact layout style a summary line has no pad rows to cover: the
/// blocks sit flush — prompt, summary and reply on consecutive rows — and the
/// hover highlight hugs the summary's own text row, touching no other.
#[tokio::test]
async fn a_compact_summary_hover_hugs_its_text_row() {
    let mut h = Harness::build_with_ui(
        vec![],
        50,
        hrdr_tools::SandboxMode::None,
        false,
        |_| {},
        |ui| ui.layout = Some("compact".to_string()),
    )
    .await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::user("PROMPT"));
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "c1".into(),
        name: "shell".into(),
        args: r#"{"command":"ls"}"#.into(),
        result: "RES".into(),
        ok: true,
        done: true,
    }));
    h.app.push_entry(Entry::assistant("REPLY"));

    let mut term = Terminal::new(TestBackend::new(40, 20)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let baseline = term.backend().buffer().clone();
    let screen = buffer_to_string(term.backend().buffer());

    let prompt = screen_row_of(&term, "PROMPT").expect("prompt rendered");
    let summary = screen_row_of(&term, "Ran 1 command").expect("summary rendered");
    let reply = screen_row_of(&term, "REPLY").expect("reply rendered");
    assert_eq!(summary, prompt + 1, "no pad row under the prompt: {screen}");
    assert_eq!(reply, summary + 1, "no pad row under the summary: {screen}");

    // Hover the summary text row: its rect is that row and nothing else.
    assert!(h.app.on_mouse(mouse_move(2, summary)));
    let rect = h.app.hovered_rect().expect("the summary is a hover target");
    assert_eq!(rect.y, summary, "starts on the text row: {screen}");
    assert_eq!(
        rect.h, 1,
        "the text row alone — no pad row to cover: {screen}"
    );
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let after = term.backend().buffer();

    for y in 0..h.app.transcript_height {
        let changed = (0..after.area.width).any(|x| {
            let pos = Position::new(x, y);
            match (baseline.cell(pos), after.cell(pos)) {
                (Some(before), Some(after)) => {
                    before.bg != after.bg
                        || before.fg != after.fg
                        || before.symbol() != after.symbol()
                }
                _ => false,
            }
        });
        assert_eq!(
            changed,
            y == summary,
            "row {y} highlight membership:\n{}",
            buffer_to_string(after)
        );
    }
}

/// A wrapped summary line still owns both pad rows, and every wrapped text row
/// sits inside its hover rect.
#[tokio::test]
async fn a_wrapped_summary_hover_covers_every_text_row_and_both_pads() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "a".into(),
        name: "shell".into(),
        args: r#"{"command":"ls"}"#.into(),
        result: "A".into(),
        ok: true,
        done: true,
    }));
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "b".into(),
        name: "read".into(),
        args: r#"{"path":"x.rs"}"#.into(),
        result: "B".into(),
        ok: true,
        done: true,
    }));
    h.app.push_entry(Entry::assistant("REPLY"));

    let mut term = Terminal::new(TestBackend::new(24, 20)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    let first = screen_row_of(&term, "Ran 1 command").expect("first summary row rendered");
    let last = screen_row_of(&term, "Read 1 file")
        .unwrap_or_else(|| panic!("the summary wraps to a second row:\n{screen}"));
    assert!(last > first, "the summary wraps:\n{screen}");

    assert!(h.app.on_mouse(mouse_move(2, first)));
    let rect = h.app.hovered_rect().expect("the summary is a hover target");
    assert_eq!(
        rect.y,
        first - 1,
        "starts on the pad row above the first text row:\n{screen}"
    );
    assert_eq!(
        rect.y + rect.h - 1,
        last + 1,
        "ends on the pad row below the last text row:\n{screen}"
    );
    assert_eq!(
        rect.h,
        (last - first + 1) + 2,
        "pad row + every wrapped text row + pad row:\n{screen}"
    );
}

/// Clicking a position on the transcript's scrollbar scrolls the transcript to
/// that position: the arrow heads jump to the top and bottom, the track maps in
/// order across the session, and a drag follows the pointer without starting a
/// text selection.
#[tokio::test]
async fn clicking_or_dragging_the_scrollbar_scrolls_to_that_position() {
    use crossterm::event::{
        KeyModifiers,
        MouseButton,
        MouseEvent,
        MouseEventKind,
    };
    const WIDTH: u16 = 60;
    const HEIGHT: u16 = 20;

    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::user("start"));
    for i in 0..40 {
        h.app.push_entry(Entry::assistant(format!("message {i}")));
    }

    let mut term = Terminal::new(TestBackend::new(WIDTH, HEIGHT)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(
        h.app.max_scroll > 0,
        "the transcript overflows the viewport"
    );

    let transcript = h.app.transcript_rect;
    let scrollbar_col = WIDTH - 1;
    assert_eq!(
        transcript.x + transcript.w,
        scrollbar_col,
        "the scrollbar sits one column past the content band"
    );
    let top_row = transcript.y;
    let bottom_row = transcript.y + transcript.h - 1;
    assert!(
        transcript.h > 2,
        "the scrollbar has a track between its arrows"
    );
    let mouse = |kind, row| MouseEvent {
        kind,
        column: scrollbar_col,
        row,
        modifiers: KeyModifiers::empty(),
    };
    let click = |h: &mut Harness, row: u16| {
        h.app
            .on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), row));
        h.app
            .on_mouse(mouse(MouseEventKind::Up(MouseButton::Left), row));
    };

    // Top arrow: the top of the session; bottom arrow: following the newest.
    click(&mut h, top_row);
    assert_eq!(
        h.app.scroll_offset, h.app.max_scroll,
        "clicking the top arrow jumps to the top"
    );
    assert!(
        h.app.selection.is_none(),
        "the scrollbar is not text and starts no selection"
    );
    click(&mut h, bottom_row);
    assert_eq!(
        h.app.scroll_offset, 0,
        "clicking the bottom arrow resumes following"
    );

    // The track maps in order from the top of the session to the bottom.
    let track_last = transcript.h - 3;
    let click_track = |h: &mut Harness, track_row: u16| click(h, top_row + 1 + track_row);
    click_track(&mut h, 0);
    let top_track = h.app.scroll_offset;
    click_track(&mut h, track_last / 2);
    let middle = h.app.scroll_offset;
    click_track(&mut h, track_last);
    let bottom_track = h.app.scroll_offset;
    assert_eq!(
        top_track, h.app.max_scroll,
        "the first track row reaches the top"
    );
    assert_eq!(bottom_track, 0, "the last track row reaches the bottom");
    assert!(
        top_track > middle && middle > bottom_track,
        "track clicks scroll monotonically downward: {top_track} > {middle} > {bottom_track}"
    );

    // Dragging: press on the top arrow, drag to the bottom arrow, release.
    h.app
        .on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), top_row));
    assert_eq!(h.app.scroll_offset, h.app.max_scroll);
    h.app
        .on_mouse(mouse(MouseEventKind::Drag(MouseButton::Left), bottom_row));
    assert_eq!(
        h.app.scroll_offset, 0,
        "dragging the scrollbar follows the pointer"
    );
    h.app
        .on_mouse(mouse(MouseEventKind::Up(MouseButton::Left), bottom_row));
    assert_eq!(h.app.scroll_offset, 0);
    assert!(
        h.app.selection.is_none(),
        "a scrollbar drag selects no text"
    );
}

/// At a narrow width the END and HOME pills fill the banner row and the HOME
/// pill's rightmost cell lands in the scrollbar's column. The button is the
/// specific target there, so a click on that cell jumps to the top instead of
/// starting a scrollbar drag.
#[tokio::test]
async fn a_narrow_home_button_wins_over_the_scrollbar_column() {
    use crossterm::event::{
        KeyModifiers,
        MouseEvent,
        MouseEventKind,
    };
    const WIDTH: u16 = 32;
    const HEIGHT: u16 = 20;

    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::user("start"));
    for i in 0..40 {
        h.app.push_entry(Entry::assistant(format!("message {i}")));
    }

    let mut term = Terminal::new(TestBackend::new(WIDTH, HEIGHT)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(
        h.app.max_scroll > 0,
        "the transcript overflows the viewport"
    );

    // Wheel up one notch so the END/HOME pills render.
    h.app.on_mouse(MouseEvent {
        kind: MouseEventKind::ScrollUp,
        column: 1,
        row: h.app.transcript_rect.y,
        modifiers: KeyModifiers::empty(),
    });
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();

    let home = h.app.home_button.expect("the banner publishes HOME");
    let scrollbar_col = h.app.scrollbar_rect.x;
    assert!(
        home.x <= scrollbar_col && scrollbar_col < home.x + home.w,
        "the HOME pill covers the scrollbar column at this width: {home:?} vs column {scrollbar_col}"
    );
    assert!(
        h.app.scroll_offset > 0 && h.app.scroll_offset < h.app.max_scroll,
        "the click starts between the ends of the session"
    );

    click_at(&mut h.app, scrollbar_col, home.y);
    assert_eq!(
        h.app.scroll_offset, h.app.max_scroll,
        "the HOME button wins over the scrollbar column"
    );
    assert!(!h.app.scrollbar_dragging, "and starts no scrollbar drag");
}

/// A scrollbar drag stops when a modal takes the page: the modal owns every
/// mouse event beyond its `[X]`, so a drag over it must neither scroll the
/// transcript behind the modal nor leave the drag armed.
#[tokio::test]
async fn a_scrollbar_drag_stops_when_a_modal_takes_the_page() {
    use crossterm::event::{
        KeyModifiers,
        MouseButton,
        MouseEvent,
        MouseEventKind,
    };
    const WIDTH: u16 = 60;
    const HEIGHT: u16 = 20;

    let mut h = Harness::native().await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::user("start"));
    for i in 0..40 {
        h.app.push_entry(Entry::assistant(format!("message {i}")));
    }

    let mut term = Terminal::new(TestBackend::new(WIDTH, HEIGHT)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let transcript = h.app.transcript_rect;
    let scrollbar_col = WIDTH - 1;
    let top_row = transcript.y;
    let bottom_row = transcript.y + transcript.h - 1;
    let mouse = |kind, row| MouseEvent {
        kind,
        column: scrollbar_col,
        row,
        modifiers: KeyModifiers::empty(),
    };

    // A press on the top arrow arms the drag at the top of the session.
    h.app
        .on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), top_row));
    assert_eq!(h.app.scroll_offset, h.app.max_scroll);
    assert!(
        h.app.scrollbar_dragging,
        "the press armed the scrollbar drag"
    );

    // A full-page modal opens before the pointer moves.
    h.type_str("/help");
    h.press(KeyCode::Enter);
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(h.app.modal_close.is_some(), "the help modal owns the page");
    // Park the transcript mid-session: a drag to the bottom arrow would move it
    // to the bottom if the modal did not own the page.
    let mid = h.app.max_scroll / 2;
    assert!(mid > 0, "the transcript has a middle to park at");
    h.app.scroll_offset = mid;

    h.app
        .on_mouse(mouse(MouseEventKind::Drag(MouseButton::Left), bottom_row));
    assert_eq!(
        h.app.scroll_offset, mid,
        "a drag under a modal must not scroll the transcript it hides"
    );
    assert!(
        !h.app.scrollbar_dragging,
        "the modal drops the scrollbar drag"
    );
    h.app
        .on_mouse(mouse(MouseEventKind::Up(MouseButton::Left), bottom_row));
    assert!(h.app.selection.is_none(), "and leaves no selection behind");
}

/// A notice popup swallows clicks the way the selectors do: a click where the
/// composer was or a click on a transcript row under the page starts no
/// selection and toggles nothing, while the page's `[X]` and the status bar's
/// live background count still take their clicks.
#[tokio::test]
async fn a_notice_popup_swallows_clicks_outside_its_close_button() {
    use crossterm::event::{
        KeyModifiers,
        MouseButton,
        MouseEvent,
        MouseEventKind,
    };

    let mut h = Harness::native().await;
    push_background_command(&mut h, 42, "shell: sleep 30", "");
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "c1".into(),
        name: "shell".into(),
        args: r#"{"command":"ls"}"#.into(),
        result: "SELECTABLE".into(),
        ok: true,
        done: true,
    }));

    let mut term = Terminal::new(TestBackend::new(90, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let composer_row = h.app.input_rect.y + 1;
    let (tool_rect, _) = h.app.tool_hits.first().copied().expect("a tool hit rect");
    let bg_btn = h
        .app
        .background_button
        .expect("running command publishes background_button");

    h.type_str("/help");
    h.press(KeyCode::Enter);
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(h.app.popup.is_some(), "the help page is open");

    let mouse = |kind, column, row| MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::empty(),
    };
    let click = |app: &mut App, column, row| {
        app.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), column, row));
        app.on_mouse(mouse(MouseEventKind::Up(MouseButton::Left), column, row));
    };

    // Where the composer was: the page owns those rows now, so the press starts
    // no selection and focuses nothing.
    h.app.on_mouse(mouse(
        MouseEventKind::Down(MouseButton::Left),
        10,
        composer_row,
    ));
    assert!(
        h.app.selection.is_none(),
        "a click where the composer was starts no selection"
    );
    h.app.on_mouse(mouse(
        MouseEventKind::Up(MouseButton::Left),
        10,
        composer_row,
    ));
    assert!(
        h.app.selection.is_none(),
        "and leaves nothing behind on release"
    );

    // A transcript row under the page: the press starts no selection, and the
    // release toggles no block.
    h.app.on_mouse(mouse(
        MouseEventKind::Down(MouseButton::Left),
        tool_rect.x + 2,
        tool_rect.y + 1,
    ));
    assert!(
        h.app.selection.is_none(),
        "a click on the covered transcript starts no selection"
    );
    h.app.on_mouse(mouse(
        MouseEventKind::Up(MouseButton::Left),
        tool_rect.x + 2,
        tool_rect.y + 1,
    ));
    assert!(
        h.app.tool_groups.is_empty() && h.app.open_entries.is_empty(),
        "a click on the covered transcript toggles nothing"
    );
    assert!(h.app.popup.is_some(), "the click leaves the page open");

    // The status bar's background count stays a live control under the page.
    click(&mut h.app, bg_btn.x + 1, bg_btn.y);
    assert!(
        matches!(
            h.app.popup.as_ref().map(|p| &p.kind),
            Some(crate::app::PopupKind::BackgroundList { .. })
        ),
        "clicking the count opens the background list under the page"
    );
    h.press(KeyCode::Esc);
    assert!(h.app.popup.is_none(), "Esc closes the list");

    // The page's own `[X]` still closes it.
    h.type_str("/help");
    h.press(KeyCode::Enter);
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let close = h.app.modal_close.expect("the page publishes its [X]");
    click(&mut h.app, close.x + 1, close.y);
    assert!(h.app.popup.is_none(), "clicking [X] closes the page");
}

/// Every full-page modal swallows a left click on the transcript beneath it:
/// the press starts no selection and the release toggles no block, whichever
/// modal's arm handles it (here the theme selector and the login key field).
#[tokio::test]
async fn every_full_page_modal_swallows_transcript_clicks() {
    use crossterm::event::{
        KeyModifiers,
        MouseButton,
        MouseEvent,
        MouseEventKind,
    };

    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "c1".into(),
        name: "shell".into(),
        args: r#"{"command":"ls"}"#.into(),
        result: "SELECTABLE".into(),
        ok: true,
        done: true,
    }));
    let mut term = Terminal::new(TestBackend::new(90, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let (tool_rect, _) = h.app.tool_hits.first().copied().expect("a tool hit rect");
    let (col, row) = (tool_rect.x + 2, tool_rect.y + 1);
    let click = |app: &mut App| {
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            app.on_mouse(MouseEvent {
                kind,
                column: col,
                row,
                modifiers: KeyModifiers::empty(),
            });
        }
    };

    // A selector modal.
    h.type_str("/theme");
    h.press(KeyCode::Enter);
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(h.app.theme_selector.is_some(), "the theme picker is open");
    click(&mut h.app);
    assert!(
        h.app.selection.is_none(),
        "a click under a selector starts no selection"
    );
    assert!(
        h.app.tool_groups.is_empty() && h.app.open_entries.is_empty(),
        "a click under a selector toggles nothing"
    );
    assert!(
        h.app.theme_selector.is_some(),
        "the click leaves the picker open"
    );
    h.press(KeyCode::Esc);

    // The login modal's key field: no list to scroll, and clicks are swallowed.
    h.app.login_modal = Some(LoginModal::Key {
        name: "openai".to_string(),
        label: "OpenAI".to_string(),
        warning: String::new(),
        input: String::new(),
    });
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    click(&mut h.app);
    assert!(
        h.app.selection.is_none(),
        "a click under the login modal starts no selection"
    );
    assert!(
        h.app.tool_groups.is_empty() && h.app.open_entries.is_empty(),
        "a click under the login modal toggles nothing"
    );
    assert!(
        h.app.login_modal.is_some(),
        "the click leaves the login modal open"
    );
}

/// `MouseEventKind::Moved` reports a redraw only when the hovered hit rect
/// changes (not across non-clickable cells or within the same rect); under a
/// notice popup `[X]` and `background_button` stay hoverable while underlying
/// rows do not, and under a selector only `[X]` is hoverable.
#[tokio::test]
async fn mouse_motion_redraws_only_on_hover_target_transitions_and_respects_modals() {
    let mut h = Harness::native().await;
    push_background_command(&mut h, 42, "shell: sleep 30", "");

    let mut term = Terminal::new(TestBackend::new(90, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();

    let bg_btn = h
        .app
        .background_button
        .expect("running command publishes background_button");
    let bg_row = h
        .app
        .row_hits
        .iter()
        .find_map(|(r, hit)| matches!(hit, ui::RowHit::Background(42, None)).then_some(*r))
        .expect("running command publishes a clickable row");

    assert!(
        !h.app.on_mouse(mouse_move(0, 0)),
        "moving onto a non-clickable cell from None triggers no redraw"
    );
    assert!(
        !h.app.on_mouse(mouse_move(1, 0)),
        "moving between non-clickable cells triggers no redraw"
    );
    assert!(
        h.app.on_mouse(mouse_move(bg_row.x, bg_row.y)),
        "entering a clickable row triggers a redraw"
    );
    assert_eq!(h.app.hovered_rect(), Some(bg_row));
    assert!(
        !h.app.on_mouse(mouse_move(bg_row.x + 1, bg_row.y)),
        "moving within the same clickable row triggers no redraw"
    );
    assert!(
        h.app.on_mouse(mouse_move(bg_btn.x, bg_btn.y)),
        "jumping directly to another clickable rect triggers a redraw"
    );
    assert_eq!(h.app.hovered_rect(), Some(bg_btn));
    assert!(
        h.app.on_mouse(mouse_move(0, 0)),
        "leaving a clickable rect triggers a redraw"
    );
    assert_eq!(h.app.hovered_rect(), None);
    assert!(
        !h.app.on_mouse(mouse_move(2, 0)),
        "moving to another non-clickable cell triggers no redraw"
    );

    // Open a notice popup: underlying transcript rows must not hover, while the
    // status bar's background count stays live below it and `[X]` hovers.
    h.type_str("/help");
    h.press(KeyCode::Enter);
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let close = h.app.modal_close.expect("the modal publishes its [X]");

    assert!(
        !h.app.on_mouse(mouse_move(bg_row.x, bg_row.y)),
        "moving over an underlying row behind a notice popup does not hover it"
    );
    assert_eq!(h.app.hovered_rect(), None);
    assert!(
        h.app.on_mouse(mouse_move(bg_btn.x, bg_btn.y)),
        "the status bar's bg count stays hoverable under a notice popup"
    );
    assert_eq!(h.app.hovered_rect(), Some(bg_btn));
    assert!(
        h.app.on_mouse(mouse_move(close.x, close.y)),
        "entering the modal's [X] triggers a redraw"
    );
    assert_eq!(h.app.hovered_rect(), Some(close));

    // Open a selector modal: selectors intercept all mouse events beyond `[X]`,
    // so neither underlying rows nor `background_button` can be hovered.
    h.press(KeyCode::Esc);
    h.type_str("/theme");
    h.press(KeyCode::Enter);
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let sel_close = h
        .app
        .modal_close
        .expect("the theme selector publishes its [X]");
    let _ = h.app.on_mouse(mouse_move(0, 0));
    assert!(
        !h.app.on_mouse(mouse_move(bg_btn.x, bg_btn.y)),
        "a selector modal blocks hovering background_button"
    );
    assert_eq!(h.app.hovered_rect(), None);
    assert!(
        h.app.on_mouse(mouse_move(sel_close.x, sel_close.y)),
        "a selector modal's [X] still hovers"
    );
    assert_eq!(h.app.hovered_rect(), Some(sel_close));

    // A terminal resize smaller than the pointer cell clears `hover`.
    h.app.clear_hover_if_oob(sel_close.x, sel_close.y);
    assert_eq!(h.app.hover, None);
}
