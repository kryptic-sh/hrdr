use super::*;
use crate::app::{
    App,
    Entry,
    HitRect,
};
use crate::ui;
use crossterm::event::{
    KeyCode,
    KeyEvent,
    KeyModifiers,
};
use hrdr_agent::AgentConfig;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::layout::Position;

/// The width every transcript below is drawn at, and the height of the whole
/// terminal: the transcript area is 15 of those rows (one spacer, the
/// three-row input pane and the single-row status bar take the rest), and a
/// block's content is laid out 36 columns wide (`inner_width`).
const WIDTH: u16 = 40;
const HEIGHT: u16 = 20;

/// Three user messages at rows `[0, 3)`, `[10, 13)` and `[20, 23)`.
fn marks() -> Vec<UserMark> {
    vec![
        UserMark {
            number: 1,
            entry: 1,
            top: 0,
            end: 3,
        },
        UserMark {
            number: 2,
            entry: 4,
            top: 10,
            end: 13,
        },
        UserMark {
            number: 3,
            entry: 7,
            top: 20,
            end: 23,
        },
    ]
}

/// The excerpt names the newest user message whose block has ended at or above
/// the viewport's first row — never one that still reaches into the viewport.
#[test]
fn the_excerpt_names_the_newest_user_message_wholly_above_the_viewport() {
    let marks = marks();
    assert_eq!(
        excerpt_target(&marks, 0),
        None,
        "a viewport at row 0 has nothing above it"
    );
    assert_eq!(
        excerpt_target(&marks, 2),
        None,
        "message 1 still reaches into a viewport starting at row 2"
    );
    assert_eq!(
        excerpt_target(&marks, 3).map(|m| m.number),
        Some(1),
        "message 1 ended at row 3, exactly the viewport's first row"
    );
    assert_eq!(excerpt_target(&marks, 12).map(|m| m.number), Some(1));
    assert_eq!(
        excerpt_target(&marks, 13).map(|m| m.number),
        Some(2),
        "message 2 ended at row 13"
    );
    assert_eq!(
        excerpt_target(&marks, 22).map(|m| m.number),
        Some(2),
        "message 3 still reaches into a viewport starting at row 22"
    );
    assert_eq!(
        excerpt_target(&marks, 23).map(|m| m.number),
        Some(3),
        "several messages are above: the last one above the first visible row"
    );
    assert_eq!(
        excerpt_target(&marks, 400).map(|m| m.number),
        Some(3),
        "past the end the newest is still the last one above"
    );
    assert_eq!(excerpt_target(&[], 9), None, "no user message, no excerpt");
}

/// `Shift+Up` steps to the newest user message whose block starts above the
/// viewport's top row: each press lands strictly earlier, and at the first
/// message there is nothing above to land on.
#[test]
fn the_previous_user_message_is_the_newest_one_starting_above_the_viewport() {
    let marks = marks();
    assert_eq!(
        previous_user_message(&marks, 0),
        None,
        "the first message starts at the viewport's top row: nothing above it"
    );
    assert_eq!(
        previous_user_message(&marks, 1).map(|m| m.number),
        Some(1),
        "message 1 starts above the viewport"
    );
    assert_eq!(
        previous_user_message(&marks, 10).map(|m| m.number),
        Some(1),
        "message 2 starts at the viewport's top row, so it is not above it"
    );
    assert_eq!(
        previous_user_message(&marks, 11).map(|m| m.number),
        Some(2),
        "a message reaching into the viewport still starts above it"
    );
    assert_eq!(previous_user_message(&marks, 21).map(|m| m.number), Some(3));
    assert_eq!(
        previous_user_message(&marks, 400).map(|m| m.number),
        Some(3),
        "past the end — the bottom — the newest message is the one above"
    );
    assert_eq!(previous_user_message(&[], 9), None);

    // Landing a message puts its block at the viewport's top row, which is what
    // makes each press strictly earlier: from message 3's own row the target is
    // message 2, never message 3 again.
    assert_eq!(previous_user_message(&marks, 20).map(|m| m.number), Some(2));
}

/// `Shift+Down` steps to the next user message after the one the viewport's
/// top row sits at, and reports none once the last one is at or above it.
#[test]
fn the_next_user_message_follows_the_one_at_the_viewport_top() {
    let marks = marks();
    assert_eq!(
        next_user_message(&marks, 0).map(|m| m.number),
        Some(2),
        "message 1 is at the top, so the next is 2"
    );
    assert_eq!(next_user_message(&marks, 9).map(|m| m.number), Some(2));
    assert_eq!(next_user_message(&marks, 19).map(|m| m.number), Some(3));
    assert_eq!(
        next_user_message(&marks, 23),
        None,
        "the last user message is above the viewport: nothing follows it"
    );

    // Above every user message, the next one is the first.
    let lowered: Vec<UserMark> = marks
        .iter()
        .map(|m| UserMark {
            top: m.top + 5,
            end: m.end + 5,
            ..*m
        })
        .collect();
    assert_eq!(
        next_user_message(&lowered, 2).map(|m| m.number),
        Some(1),
        "a view above them all steps into the first"
    );
}

/// The band is one row on the user's own surface — the prompt bar, the padded
/// columns, the user background — carrying the `↑` marker and the message's
/// first non-empty line, cut to the width rather than wrapped.
#[test]
fn the_band_is_a_one_row_user_surface_cut_to_the_width() {
    let theme = Theme::default();
    let row = band_line("first line\nsecond line", 20, &theme);
    let text: String = row.spans.iter().map(|s| s.content.as_ref()).collect();
    assert_eq!(
        text,
        format!("┃ ↑ first line{}", " ".repeat(20 - 1 - 1 - 2 - 10)),
        "one row, padding columns filled to the width"
    );
    let border = &row.spans[0];
    assert_eq!(border.content, "┃");
    assert_eq!(border.style.fg, Some(theme.prompt_border));
    assert_eq!(border.style.bg, Some(theme.user_bg));
    let label = row
        .spans
        .iter()
        .find(|span| span.content == "first line")
        .expect("the message's text span");
    assert_eq!(label.style.fg, Some(theme.md_theme().text));

    // A line wider than the row is cut, never wrapped into a second row.
    let long = band_line(&"x".repeat(60), 20, &theme);
    let text: String = long.spans.iter().map(|s| s.content.as_ref()).collect();
    assert_eq!(
        text,
        format!("┃ ↑ {}{}", "x".repeat(14), " ".repeat(2)),
        "16 content columns: the marker and 14 x's, then the right padding"
    );
    assert_eq!(long.spans.iter().map(Span::width).sum::<usize>(), 20);

    // A leading blank line does not leave the band empty.
    let text: String = band_line("\n\n  hello  ", 20, &theme)
        .spans
        .iter()
        .map(|s| s.content.as_ref())
        .collect();
    assert_eq!(text, format!("┃ ↑ hello{}", " ".repeat(20 - 1 - 1 - 2 - 5)));
}

/// A test app whose transcript is exactly `entries`, with the session's opening
/// chrome dropped so the rows a test asserts on are its own.
fn app_with(entries: Vec<Entry>) -> (tempfile::TempDir, App) {
    let tmp = tempfile::tempdir().expect("temporary cwd");
    let mut app = App::new(
        AgentConfig {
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
    for entry in entries {
        app.transcript_mut().push(entry);
    }
    app.invalidate_transcript_view();
    (tmp, app)
}

/// Paint the whole UI and hand back the buffer it painted.
fn draw(app: &mut App, term: &mut Terminal<TestBackend>) -> Buffer {
    term.draw(|f| ui::draw(f, app)).expect("draw");
    term.backend().buffer().clone()
}

/// The cells of screen row `row` across `cols`, as text.
fn row_text(buf: &Buffer, row: u16, cols: u16) -> String {
    (0..cols)
        .filter_map(|x| buf.cell(Position::new(x, row)))
        .map(|cell| cell.symbol().to_string())
        .collect()
}

/// Click a cell: a press and its release, what the transcript's hit targets
/// answer to.
fn click_at(app: &mut App, column: u16, row: u16) {
    use crossterm::event::{
        MouseButton,
        MouseEvent,
        MouseEventKind,
    };
    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
    ] {
        app.on_mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::empty(),
        });
    }
}

/// Press a key with Shift held.
fn shift(app: &mut App, code: KeyCode) {
    app.on_key(KeyEvent::new(code, KeyModifiers::SHIFT));
}

/// Three user messages, each with a one-line reply, then filler replies that
/// carry the transcript past one screen:
///
/// * `first prompt`  — rows 0..3 (message 1)
/// * `reply one`     — rows 3..6 (message 2)
/// * `second prompt` — rows 6..9 (message 3)
/// * `reply two`     — rows 9..12 (message 4)
/// * `third prompt`  — rows 12..15 (message 5)
/// * `reply three` + eight filler replies — rows 15..34.
///
/// 34 rows in a 15-row viewport: `max_scroll` is 19.
fn three_prompts() -> Vec<Entry> {
    let mut entries = vec![
        Entry::user("first prompt"),
        Entry::assistant("reply one"),
        Entry::user("second prompt"),
        Entry::assistant("reply two"),
        Entry::user("third prompt"),
        Entry::assistant("reply three"),
    ];
    entries.extend((1..=8).map(|i| Entry::assistant(format!("filler {i}"))));
    entries
}

/// The marks of [`three_prompts`]: where each user message's block starts and
/// ends, in from-top rows.
fn three_prompts_marks() -> Vec<UserMark> {
    vec![
        UserMark {
            number: 1,
            entry: 0,
            top: 0,
            end: 3,
        },
        UserMark {
            number: 3,
            entry: 2,
            top: 6,
            end: 9,
        },
        UserMark {
            number: 5,
            entry: 4,
            top: 12,
            end: 15,
        },
    ]
}

/// Following the newest output there is no excerpt: the last user message is
/// the one being answered. The transcript rows are untouched — the band is an
/// overlay, so `max_scroll` is the same whether it shows or not.
#[test]
fn no_excerpt_while_following_the_newest_output() {
    let (_tmp, mut app) = app_with(three_prompts());
    let mut term = Terminal::new(TestBackend::new(WIDTH, HEIGHT)).expect("test terminal");
    let buf = draw(&mut app, &mut term);

    assert_eq!(app.scroll_offset, 0, "the bottom is the initial position");
    assert_eq!(app.max_scroll, 19, "34 rows in a 15-row viewport");
    assert_eq!(app.user_marks, three_prompts_marks());
    assert_eq!(app.sticky_hit, None, "no excerpt while following");
    assert_eq!(
        row_text(&buf, 0, WIDTH - 1),
        " ".repeat((WIDTH - 1) as usize),
        "the transcript's own first row, no band over it"
    );
}

/// Scrolled up one row off the bottom, the band shows the last user message
/// above the viewport — and it covers the transcript's first row without
/// moving a single row beneath it.
#[test]
fn one_row_off_the_bottom_shows_the_band_over_the_first_row() {
    let (_tmp, mut app) = app_with(three_prompts());
    let mut term = Terminal::new(TestBackend::new(WIDTH, HEIGHT)).expect("test terminal");
    draw(&mut app, &mut term);
    app.scroll_offset = 1;
    let buf = draw(&mut app, &mut term);

    assert_eq!(app.max_scroll, 19, "the band reserves no row of its own");
    assert_eq!(
        app.sticky_hit,
        Some((
            HitRect {
                x: 0,
                y: 0,
                w: WIDTH - 1,
                h: 1,
            },
            5
        )),
        "the band's own row, the text area's width, naming the third prompt"
    );
    assert_eq!(
        row_text(&buf, 0, WIDTH - 1),
        format!("┃ ↑ third prompt{}", " ".repeat((WIDTH - 1) as usize - 16)),
        "the band names the third prompt, cut to the text area's width"
    );
}

/// Several user messages above the viewport: the band names the last one above
/// the first visible row — including when a newer one is only partly on screen.
#[test]
fn the_band_names_the_last_user_message_above_the_first_visible_row() {
    let (_tmp, mut app) = app_with(three_prompts());
    let mut term = Terminal::new(TestBackend::new(WIDTH, HEIGHT)).expect("test terminal");
    draw(&mut app, &mut term);

    // `viewport_top` 14: rows 12..15 of the third prompt are half above, half on
    // screen, so it has not ended above the viewport and the second prompt is
    // the last one that has.
    app.scroll_offset = 19 - 14;
    let buf = draw(&mut app, &mut term);
    assert_eq!(
        app.sticky_hit.map(|(_, msg)| msg),
        Some(3),
        "the second prompt (message 3) is the last wholly above"
    );
    assert_eq!(
        row_text(&buf, 0, WIDTH - 1),
        format!("┃ ↑ second prompt{}", " ".repeat((WIDTH - 1) as usize - 17))
    );

    // `viewport_top` 15: the third prompt's block (rows 12..15) is wholly above
    // the viewport, so the band names it.
    app.scroll_offset = 19 - 15;
    let buf = draw(&mut app, &mut term);
    assert_eq!(app.sticky_hit.map(|(_, msg)| msg), Some(5));
    assert_eq!(
        row_text(&buf, 0, WIDTH - 1),
        format!("┃ ↑ third prompt{}", " ".repeat((WIDTH - 1) as usize - 16))
    );
}

/// A prompt straddling the viewport's top edge is the next stop for
/// `Shift+Up` — its block starts above the first visible row — even though the
/// band still names the older message that has ended above it entirely.
#[test]
fn shift_up_lands_on_a_prompt_straddling_the_top_edge() {
    let (_tmp, mut app) = app_with(three_prompts());
    let mut term = Terminal::new(TestBackend::new(WIDTH, HEIGHT)).expect("test terminal");
    draw(&mut app, &mut term);
    app.scroll_offset = 19 - 13;
    draw(&mut app, &mut term);
    assert_eq!(
        app.sticky_hit.map(|(_, msg)| msg),
        Some(3),
        "the band names the second prompt, the last one wholly above"
    );

    shift(&mut app, KeyCode::Up);
    assert_eq!(
        app.pending_goto,
        Some(5),
        "the third prompt starts above the viewport's first row"
    );
    draw(&mut app, &mut term);
    assert_eq!(
        app.scroll_offset,
        19 - 12,
        "its block at the viewport's top"
    );
    assert_eq!(
        app.sticky_hit.map(|(_, msg)| msg),
        Some(3),
        "the band still names the second prompt above the new viewport"
    );

    // And the walk continues from there, one prompt earlier each press.
    shift(&mut app, KeyCode::Up);
    assert_eq!(app.pending_goto, Some(3));
}

/// At the very top of the transcript nothing is above the viewport, so the
/// band hides even though the view is scrolled up.
#[test]
fn no_band_when_no_user_message_is_above_the_viewport() {
    let (_tmp, mut app) = app_with(three_prompts());
    let mut term = Terminal::new(TestBackend::new(WIDTH, HEIGHT)).expect("test terminal");
    draw(&mut app, &mut term);
    app.scroll_offset = app.max_scroll;
    let buf = draw(&mut app, &mut term);

    assert_eq!(app.scroll_offset, 19, "the view is at the top");
    assert_eq!(app.sticky_hit, None, "the first prompt is on screen");
    assert_eq!(
        row_text(&buf, 0, WIDTH - 1).trim(),
        "┃",
        "the prompt's own top padding row, not a band"
    );
    assert_eq!(
        row_text(&buf, 1, WIDTH - 1).trim(),
        "┃ first prompt",
        "the prompt's own block row below it"
    );
}

/// A wrapped prompt takes its wrapped rows into the marks: the next message's
/// block starts below them, not a fixed three rows down.
#[test]
fn wrapped_prompts_move_the_marks_by_their_wrapped_rows() {
    // 80 columns of unbroken text at 36 columns per row: 36 + 36 + 8, three
    // body rows, so the block is 5 rows tall and not 3.
    let mut entries = vec![
        Entry::user("a".repeat(80)),
        Entry::assistant("reply one"),
        Entry::user("second prompt"),
        Entry::assistant("reply two"),
    ];
    entries.extend((1..=8).map(|i| Entry::assistant(format!("filler {i}"))));
    let (_tmp, mut app) = app_with(entries);
    let mut term = Terminal::new(TestBackend::new(WIDTH, HEIGHT)).expect("test terminal");
    draw(&mut app, &mut term);

    assert_eq!(
        app.user_marks,
        vec![
            UserMark {
                number: 1,
                entry: 0,
                top: 0,
                end: 5,
            },
            UserMark {
                number: 3,
                entry: 2,
                top: 8,
                end: 11,
            },
        ],
        "the wrapped prompt's 5 rows push the second prompt to row 8"
    );
    assert_eq!(app.max_scroll, 15, "30 rows in a 15-row viewport");

    // `viewport_top` 11: the second prompt's block ends exactly at the viewport's
    // first row, so the band shows it.
    app.scroll_offset = app.max_scroll - 11;
    draw(&mut app, &mut term);
    assert_eq!(app.sticky_hit.map(|(_, msg)| msg), Some(3));
}

/// Clicking the band jumps the transcript to the message it names, exactly as
/// a `/find` jump would; the band then names the message above the new
/// viewport.
#[test]
fn clicking_the_band_jumps_to_the_message_it_names() {
    let (_tmp, mut app) = app_with(three_prompts());
    let mut term = Terminal::new(TestBackend::new(WIDTH, HEIGHT)).expect("test terminal");
    draw(&mut app, &mut term);
    app.scroll_offset = 1;
    draw(&mut app, &mut term);
    assert_eq!(app.sticky_hit.map(|(_, msg)| msg), Some(5));

    click_at(&mut app, 1, 0);
    assert_eq!(
        app.pending_goto,
        Some(5),
        "the click takes the goto jump, not a scroll of its own"
    );
    let buf = draw(&mut app, &mut term);
    assert_eq!(
        app.scroll_offset, 7,
        "the third prompt's block top (row 12) sits at the viewport's first row"
    );
    assert_eq!(
        app.sticky_hit.map(|(_, msg)| msg),
        Some(3),
        "the band now names the second prompt above the new viewport"
    );
    assert_eq!(
        row_text(&buf, 0, WIDTH - 1),
        format!("┃ ↑ second prompt{}", " ".repeat((WIDTH - 1) as usize - 17))
    );
}

/// The keyboard walk starts at the bottom: `Shift+Up` lands on each prompt in
/// turn — bottom, last, previous, first — strictly earlier every press, never
/// the same one twice; `Shift+Down` walks back and past the last one returns to
/// the newest output.
#[test]
fn shift_up_and_down_walk_the_user_messages() {
    let (_tmp, mut app) = app_with(three_prompts());
    let mut term = Terminal::new(TestBackend::new(WIDTH, HEIGHT)).expect("test terminal");
    draw(&mut app, &mut term);
    assert_eq!(app.scroll_offset, 0, "following the newest output");
    assert_eq!(app.sticky_hit, None, "no band while following");

    // Following the newest output, Shift+Up still goes somewhere: the newest
    // prompt, whose block (rows 12..15) is hidden above the bottom viewport.
    shift(&mut app, KeyCode::Up);
    assert_eq!(app.pending_goto, Some(5));
    draw(&mut app, &mut term);
    assert_eq!(app.scroll_offset, 19 - 12, "the third prompt at the top");
    assert_eq!(
        app.sticky_hit.map(|(_, msg)| msg),
        Some(3),
        "the band now names the prompt above it"
    );

    // Each further press lands one prompt earlier, never the same one again.
    shift(&mut app, KeyCode::Up);
    assert_eq!(app.pending_goto, Some(3));
    draw(&mut app, &mut term);
    assert_eq!(app.scroll_offset, 19 - 6);
    assert_eq!(
        app.sticky_hit.map(|(_, msg)| msg),
        Some(1),
        "the band follows the jump: the first prompt is above the viewport"
    );

    shift(&mut app, KeyCode::Up);
    assert_eq!(app.pending_goto, Some(1));
    draw(&mut app, &mut term);
    assert_eq!(app.scroll_offset, 19, "the first prompt at the top");
    assert_eq!(app.sticky_hit, None, "nothing is above the oldest prompt");

    // At the oldest user message Shift+Up stays put.
    shift(&mut app, KeyCode::Up);
    assert_eq!(app.pending_goto, None, "no message above the oldest");
    draw(&mut app, &mut term);
    assert_eq!(app.scroll_offset, 19, "the view did not move");

    // Shift+Down walks back down: 1, 3, then past the last one to the bottom.
    shift(&mut app, KeyCode::Down);
    assert_eq!(app.pending_goto, Some(3));
    draw(&mut app, &mut term);
    assert_eq!(app.scroll_offset, 19 - 6);

    shift(&mut app, KeyCode::Down);
    assert_eq!(app.pending_goto, Some(5));
    draw(&mut app, &mut term);
    assert_eq!(app.scroll_offset, 19 - 12);

    shift(&mut app, KeyCode::Down);
    assert_eq!(app.pending_goto, None, "nothing lies below the last prompt");
    draw(&mut app, &mut term);
    assert_eq!(app.scroll_offset, 0, "back to following the newest output");
    assert_eq!(app.sticky_hit, None);

    // At the bottom Shift+Down is a no-op: the view already follows the output.
    shift(&mut app, KeyCode::Down);
    assert_eq!(app.pending_goto, None);
    draw(&mut app, &mut term);
    assert_eq!(app.scroll_offset, 0);
}

/// A single `Shift+Up` from the bottom goes through the press/release cycle the
/// event loop runs, and lands so the band's next name is the earlier prompt.
#[test]
fn shift_up_at_the_bottom_lands_on_the_last_prompt() {
    let (_tmp, mut app) = app_with(three_prompts());
    let mut term = Terminal::new(TestBackend::new(WIDTH, HEIGHT)).expect("test terminal");
    let buf = draw(&mut app, &mut term);
    assert!(
        !row_text(&buf, 0, WIDTH - 1).contains('↑'),
        "no band while following: {:?}",
        row_text(&buf, 0, WIDTH - 1)
    );

    shift(&mut app, KeyCode::Up);
    let buf = draw(&mut app, &mut term);
    assert_eq!(app.scroll_offset, 7);
    assert_eq!(
        app.sticky_hit.map(|(_, msg)| msg),
        Some(3),
        "the band names the second prompt, the one above the new viewport"
    );
    assert_eq!(
        row_text(&buf, 0, WIDTH - 1),
        format!("┃ ↑ second prompt{}", " ".repeat((WIDTH - 1) as usize - 17))
    );
}

/// The newest prompt can be on screen and still be the wrong target: at the
/// bottom with the last prompt fully visible there is nothing to bring it up
/// for, so `Shift+Up` takes the newest prompt hidden above the viewport.
#[test]
fn shift_up_at_the_bottom_goes_to_the_newest_prompt_above_a_visible_last_one() {
    let mut entries = vec![
        Entry::user("first prompt"),
        Entry::assistant("reply one"),
        Entry::user("second prompt"),
        Entry::assistant("reply two"),
    ];
    entries.extend((1..=8).map(|i| Entry::assistant(format!("filler {i}"))));
    entries.push(Entry::user("third prompt"));
    let (_tmp, mut app) = app_with(entries);
    let mut term = Terminal::new(TestBackend::new(WIDTH, HEIGHT)).expect("test terminal");
    draw(&mut app, &mut term);

    assert_eq!(app.scroll_offset, 0, "following the newest output");
    assert_eq!(app.max_scroll, 16, "31 rows in a 15-row viewport");
    assert_eq!(
        app.user_marks,
        vec![
            UserMark {
                number: 1,
                entry: 0,
                top: 0,
                end: 3,
            },
            UserMark {
                number: 3,
                entry: 2,
                top: 6,
                end: 9,
            },
            UserMark {
                number: 13,
                entry: 12,
                top: 28,
                end: 31,
            },
        ],
        "the last prompt sits in the bottom viewport"
    );
    assert_eq!(app.sticky_hit, None, "the last prompt is on screen");

    shift(&mut app, KeyCode::Up);
    assert_eq!(
        app.pending_goto,
        Some(3),
        "the newest prompt hidden above the viewport, not the visible last one"
    );
    draw(&mut app, &mut term);
    assert_eq!(app.scroll_offset, 16 - 6, "the second prompt at the top");
    assert_eq!(app.sticky_hit.map(|(_, msg)| msg), Some(1));

    // Up again reaches the first prompt, then the key stays there.
    shift(&mut app, KeyCode::Up);
    assert_eq!(app.pending_goto, Some(1));
    draw(&mut app, &mut term);
    assert_eq!(app.scroll_offset, 16);
    shift(&mut app, KeyCode::Up);
    assert_eq!(app.pending_goto, None);
}

/// The Shift arrows are scroll jumps, never editor input: they do not recall
/// history or touch the draft, while a plain `Up` still does.
#[test]
fn shift_arrows_do_not_reach_the_editor_as_history_recall() {
    let (_tmp, mut app) = app_with(three_prompts());
    let mut term = Terminal::new(TestBackend::new(WIDTH, HEIGHT)).expect("test terminal");
    draw(&mut app, &mut term);
    app.history.record("an earlier prompt");

    shift(&mut app, KeyCode::Up);
    draw(&mut app, &mut term);
    shift(&mut app, KeyCode::Down);
    draw(&mut app, &mut term);
    assert_eq!(
        app.editor.content(),
        "",
        "the Shift arrows are scroll jumps, not history recall"
    );

    // The control: the same app still recalls history on a plain Up.
    app.on_key(KeyEvent::new(KeyCode::Up, KeyModifiers::empty()));
    assert_eq!(app.editor.content(), "an earlier prompt");
}
