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
                .contains("ran 1 command")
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

    // The block pads one row top; find the first text cell on its content row
    // (skipping the padding blanks and the left border) and select a short run.
    let text_row = rect.y + 1;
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

/// Moving the pointer over a clickable row or status-bar segment paints
/// `Modifier::UNDERLINED` across its cells; with no pointer input or when the
/// pointer moves elsewhere, the cells stay un-underlined.
#[tokio::test]
async fn hovering_a_clickable_row_or_segment_underlines_its_cells_and_clears_elsewhere() {
    use ratatui::style::Modifier;

    let mut h = Harness::native().await;
    push_background_command(&mut h, 41, "shell: sleep 30", "");

    let mut term = Terminal::new(TestBackend::new(90, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();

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

    let rect_all_underlined = |term: &Terminal<TestBackend>, rect: crate::app::HitRect| -> bool {
        let buf = term.backend().buffer();
        (rect.y..rect.y + rect.h).all(|y| {
            (rect.x..rect.x + rect.w).all(|x| {
                buf.cell(Position::new(x, y))
                    .is_some_and(|c| c.modifier.contains(Modifier::UNDERLINED))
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
        "no hover modifier is painted before the terminal reports pointer motion"
    );

    assert!(h.app.on_mouse(mouse_move(bg_row.x + 1, bg_row.y)));
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(
        rect_all_underlined(&term, bg_row),
        "hovering a clickable row underlines every cell in its hit rect"
    );
    assert!(
        !rect_any_underlined(&term, bg_btn),
        "other clickable rects stay un-underlined"
    );

    assert!(h.app.on_mouse(mouse_move(bg_btn.x + 1, bg_btn.y)));
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(
        rect_all_underlined(&term, bg_btn),
        "hovering the status bar's bg count segment underlines its cells"
    );
    assert!(
        !rect_any_underlined(&term, bg_row),
        "moving away from the row clears its hover underline"
    );

    assert!(h.app.on_mouse(mouse_move(0, 0)));
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(
        !rect_any_underlined(&term, bg_row) && !rect_any_underlined(&term, bg_btn),
        "moving onto a non-clickable cell clears hover everywhere"
    );
}

/// Hover is a cell modifier (`UNDERLINED`), not a glyph, so it survives both
/// the ASCII glyph pass and monochrome (`ColorDepth::None`) sanitization on a
/// modal's `[X]` close button (such as the `?` / `/help` layout).
#[tokio::test]
async fn hover_modifier_survives_ascii_and_monochrome_sanitization_on_modal_close() {
    use ratatui::style::Modifier;

    let mut h = Harness::native().await;
    h.app.glyphs = hrdr_app::Glyphs::Ascii;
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
            cell.modifier.contains(Modifier::UNDERLINED),
            "cell at ({x}, {}) must keep UNDERLINED after ASCII/monochrome sanitize",
            close.y
        );
    }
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
