//! End-to-end TUI tests for the interactive `ask` question page: rendering,
//! hover, selection via keys and clicks, composer preservation, chord
//! swallowing, covered-selector isolation, Ctrl+C abort, `interrupt_and_flush`
//! parking, and too-small terminal fallback.

use ratatui::style::Modifier;
use serde_json::json;

use super::*;

fn ask_call(question: &str, options: &[&str]) -> MockReply {
    MockReply::ToolCall {
        name: "ask".to_string(),
        args: json!({
            "question": question,
            "options": options,
        })
        .to_string(),
    }
}

fn rect_all_underlined(buf: &Buffer, rect: crate::app::HitRect) -> bool {
    (rect.y..rect.y + rect.h).all(|y| {
        (rect.x..rect.x + rect.w).all(|x| {
            buf.cell(Position::new(x, y))
                .is_some_and(|c| c.modifier.contains(Modifier::UNDERLINED))
        })
    })
}

fn rect_any_underlined(buf: &Buffer, rect: crate::app::HitRect) -> bool {
    (rect.y..rect.y + rect.h).any(|y| {
        (rect.x..rect.x + rect.w).any(|x| {
            buf.cell(Position::new(x, y))
                .is_some_and(|c| c.modifier.contains(Modifier::UNDERLINED))
        })
    })
}

#[tokio::test]
async fn ask_modal_renders_question_options_and_chat_row_and_hover_underlines_option_row() {
    let mut h = Harness::new(vec![
        ask_call("Which database should we use?", &["SQLite", "Postgres"]),
        MockReply::Text("Using Postgres.".to_string()),
    ])
    .await;

    h.type_str("set up storage");
    h.press(KeyCode::Enter);
    h.await_ask().await;

    let buf = h.frame();
    let rendered = buffer_to_string(&buf);
    assert!(
        rendered.contains("Which database should we use?"),
        "rendered page should contain the question:\n{rendered}"
    );
    assert!(
        rendered.contains("SQLite") && rendered.contains("Postgres"),
        "rendered page should contain every model option:\n{rendered}"
    );
    assert!(
        rendered.contains("Chat about this"),
        "rendered page should contain the fixed final row:\n{rendered}"
    );
    assert_eq!(
        h.app.ask_hits.len(),
        3,
        "two model options plus the fixed chat row should publish 3 hit rects"
    );

    let row0 = h.app.ask_hits[0].0;
    let row1 = h.app.ask_hits[1].0;
    let close = h
        .app
        .modal_close
        .expect("ask modal should publish [X] close rect");

    assert!(
        !rect_any_underlined(&buf, row1),
        "no hover underline before pointer motion"
    );

    // Hover the second option row.
    assert!(h.app.on_mouse(mouse_move(row1.x + 1, row1.y)));
    let buf = h.frame();
    assert!(
        rect_all_underlined(&buf, row1),
        "hovering an ask option row should underline all its cells"
    );
    assert!(
        !rect_any_underlined(&buf, row0),
        "non-hovered ask option rows should stay un-underlined"
    );

    // Move hover onto [X].
    assert!(h.app.on_mouse(mouse_move(close.x, close.y)));
    let buf = h.frame();
    assert!(
        rect_all_underlined(&buf, close),
        "hovering [X] on the ask modal should underline it"
    );
    assert!(
        !rect_any_underlined(&buf, row1),
        "moving off the option row should clear its underline"
    );

    // Pick option 2 via number key while composer is empty.
    h.press(KeyCode::Char('2'));
    h.pump().await;

    let bodies = h._mock.bodies();
    assert!(
        bodies.len() >= 2,
        "expected follow-up request after answering ask, got {}",
        bodies.len()
    );
    assert!(
        bodies[1].contains("the user chose option 2 of 2: \\\"Postgres\\\""),
        "next request should carry the chosen option result:\n{}",
        bodies[1]
    );
    assert!(
        h.render().contains("Using Postgres."),
        "turn should finish with the assistant's text reply"
    );
}

#[tokio::test]
async fn arrows_plus_enter_and_click_on_row_each_pick_the_selected_ask_option() {
    // 1. Arrows + Enter
    let mut h = Harness::new(vec![
        ask_call("Pick a target", &["Alpha", "Beta", "Gamma"]),
        MockReply::Text("Picked Gamma.".to_string()),
    ])
    .await;

    h.type_str("start");
    h.press(KeyCode::Enter);
    h.await_ask().await;

    h.press(KeyCode::Down);
    h.press(KeyCode::Down);
    h.press(KeyCode::Enter);
    h.pump().await;

    let bodies = h._mock.bodies();
    assert!(
        bodies[1].contains("the user chose option 3 of 3: \\\"Gamma\\\""),
        "Down+Down+Enter should pick option 3:\n{}",
        bodies[1]
    );

    // 2. Click on row
    let mut h = Harness::new(vec![
        ask_call("Pick a color", &["Red", "Blue"]),
        MockReply::Text("Picked Blue.".to_string()),
    ])
    .await;

    h.type_str("start");
    h.press(KeyCode::Enter);
    h.await_ask().await;
    let _ = h.frame();

    let row1 = h.app.ask_hits[1].0;
    click_at(&mut h.app, row1.x + 1, row1.y);
    h.pump().await;

    let bodies = h._mock.bodies();
    assert!(
        bodies[1].contains("the user chose option 2 of 2: \\\"Blue\\\""),
        "clicking row 2 should pick Blue:\n{}",
        bodies[1]
    );
}

#[tokio::test]
async fn typing_and_digits_into_non_empty_composer_stay_in_composer_while_ask_is_open() {
    let mut h = Harness::new(vec![
        ask_call("Continue?", &["Yes", "No"]),
        MockReply::Text("Okay.".to_string()),
    ])
    .await;

    h.type_str("go");
    h.press(KeyCode::Enter);
    h.await_ask().await;

    // Type text and digits while the ask modal is open.
    h.type_str("draft ");
    h.press(KeyCode::Char('1'));
    h.press(KeyCode::Char('2'));

    assert!(
        h.app.ask_open(),
        "digits typed into a non-empty composer must not select an option"
    );
    assert_eq!(
        h.app.editor.content().trim(),
        "draft 12",
        "text and digits typed while ask is open must remain in the composer"
    );

    // Enter with non-empty composer inserts a newline instead of picking or submitting.
    h.press(KeyCode::Enter);
    assert!(
        h.app.ask_open(),
        "Enter on a non-empty composer must not pick an option"
    );
    assert!(
        h.app.pending().is_empty(),
        "Enter on a non-empty composer while ask is open must not submit"
    );

    // Settle via click and confirm the composer draft survives.
    let _ = h.frame();
    let row0 = h.app.ask_hits[0].0;
    click_at(&mut h.app, row0.x + 1, row0.y);
    h.pump().await;

    assert!(
        h.app.editor.content().starts_with("draft 12"),
        "draft typed while ask was open should remain intact after answering, got {:?}",
        h.app.editor.content()
    );
}

#[tokio::test]
async fn chat_about_this_row_returns_chat_reply_with_question_echoed() {
    let mut h = Harness::new(vec![
        ask_call("Deploy to staging now?", &["Deploy", "Hold"]),
        MockReply::Text("Let's discuss staging first.".to_string()),
    ])
    .await;

    h.type_str("check deploy");
    h.press(KeyCode::Enter);
    h.await_ask().await;

    // Move to the fixed third row ("Chat about this") and pick with Enter.
    h.press(KeyCode::Down);
    h.press(KeyCode::Down);
    h.press(KeyCode::Enter);
    h.pump().await;

    let bodies = h._mock.bodies();
    assert!(
        bodies.len() >= 2,
        "expected follow-up request after Chat about this"
    );
    assert!(
        bodies[1].contains("the user wants to talk about this")
            && bodies[1].contains("Deploy to staging now?"),
        "Chat about this reply must echo the question:\n{}",
        bodies[1]
    );
    assert!(h.render().contains("Let's discuss staging first."));
}

#[tokio::test]
async fn esc_and_clicking_close_button_cancel_ask_and_turn_runs_to_text_reply() {
    // 1. Esc
    let mut h = Harness::new(vec![
        ask_call("Proceed?", &["A", "B"]),
        MockReply::Text("Understood, cancelled.".to_string()),
    ])
    .await;

    h.type_str("go");
    h.press(KeyCode::Enter);
    h.await_ask().await;

    h.press(KeyCode::Esc);
    h.pump().await;

    let bodies = h._mock.bodies();
    assert!(
        bodies[1].contains("the user cancelled without answering"),
        "Esc should return the cancelled result:\n{}",
        bodies[1]
    );
    assert!(h.render().contains("Understood, cancelled."));

    // 2. Click on [X]
    let mut h = Harness::new(vec![
        ask_call("Proceed again?", &["A", "B"]),
        MockReply::Text("Closed via X.".to_string()),
    ])
    .await;

    h.type_str("go");
    h.press(KeyCode::Enter);
    h.await_ask().await;
    let _ = h.frame();

    let close = h
        .app
        .modal_close
        .expect("ask modal should publish [X] rect");
    click_at(&mut h.app, close.x, close.y);
    h.pump().await;

    let bodies = h._mock.bodies();
    assert!(
        bodies[1].contains("the user cancelled without answering"),
        "clicking [X] should return the cancelled result:\n{}",
        bodies[1]
    );
    assert!(h.render().contains("Closed via X."));
}

#[tokio::test]
async fn ask_modal_swallows_chords_and_blocks_fallthrough_to_covered_model_selector() {
    let mut h = Harness::new(vec![
        ask_call("Choose mode", &["Fast", "Careful"]),
        MockReply::Text("All done.".to_string()),
    ])
    .await;

    h.type_str("run");
    h.press(KeyCode::Enter);
    h.await_ask().await;

    // Open a `/model` selector beneath the open ask page.
    h.app.model_selector = Some(crate::app::model_selector(vec![
        hrdr_agent::ModelChoice {
            provider: "mock".to_string(),
            model: "alpha-model".to_string(),
            provider_label: "Mock".to_string(),
            model_label: "Alpha Model".to_string(),
            context_window: None,
        },
        hrdr_agent::ModelChoice {
            provider: "mock".to_string(),
            model: "beta-model".to_string(),
            provider_label: "Mock".to_string(),
            model_label: "Beta Model".to_string(),
            context_window: None,
        },
    ]));

    // Typing a letter goes to the composer, NOT the covered selector's filter.
    h.press(KeyCode::Char('z'));
    assert_eq!(
        h.app.model_selector.as_ref().unwrap().filter,
        "",
        "covered /model selector filter must remain unchanged"
    );
    assert_eq!(
        h.app.editor.content().trim(),
        "z",
        "typed letter should land in the composer"
    );
    assert!(
        h.app.pending().is_empty(),
        "typing should not submit anything"
    );

    // Enter with non-empty composer does not submit.
    h.press(KeyCode::Enter);
    assert!(
        h.app.pending().is_empty(),
        "Enter on non-empty draft while ask is open must not submit"
    );
    assert!(h.app.ask_open());

    // Ctrl+Enter returns Action::None (never Action::Flush).
    let flush_action = h
        .app
        .on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL));
    assert!(
        matches!(flush_action, Action::None),
        "Ctrl+Enter while ask is open must return Action::None"
    );

    // Ctrl+S neither stashes the draft nor pops a stash.
    let stash_action = h
        .app
        .on_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
    assert!(matches!(stash_action, Action::None));
    assert!(
        h.app.stash.is_empty(),
        "Ctrl+S while ask is open must not stash the draft"
    );
    assert!(
        h.app.editor.content().starts_with('z'),
        "Ctrl+S while ask is open must leave the draft intact"
    );

    // Dismissing the ask reveals the covered selector still intact.
    h.press(KeyCode::Esc);
    h.pump().await;
    assert!(
        h.app.model_selector.is_some(),
        "covered /model selector should remain open after ask closes"
    );
    assert_eq!(h.app.model_selector.as_ref().unwrap().filter, "");
}

#[tokio::test]
async fn ctrl_c_while_ask_is_open_ends_turn_drains_queue_and_next_turn_carries_interrupted() {
    let mut h = Harness::new(vec![
        ask_call("Which branch?", &["main", "dev"]),
        MockReply::Text("Second turn reply.".to_string()),
    ])
    .await;

    h.type_str("first turn");
    h.press(KeyCode::Enter);
    h.await_ask().await;

    // Ctrl+C ends the turn and drains the ask queue.
    let action = h
        .app
        .on_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
    assert!(matches!(action, Action::None));

    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        h.app.reap_cancelled_turn().await;
    })
    .await
    .expect("aborted turn reaped within 5s");

    assert!(
        h.app.pending_asks.lock().unwrap().is_empty(),
        "Ctrl+C must drain pending_asks"
    );
    assert!(h.app.ask.is_none(), "Ctrl+C must clear App.ask");
    assert!(!h.app.running(), "agent must be idle after Ctrl+C");

    // Submit a second turn and verify the dangling ask call was repaired with [interrupted].
    h.type_str("second turn");
    h.press(KeyCode::Enter);
    h.pump().await;

    let bodies = h._mock.bodies();
    assert!(
        bodies.len() >= 2,
        "expected second turn request body, got {}",
        bodies.len()
    );
    assert!(
        bodies[1].contains("[interrupted]"),
        "second turn after Ctrl+C must report the ask call as [interrupted]:\n{}",
        bodies[1]
    );
}

#[tokio::test]
async fn interrupt_and_flush_parks_ask_settles_with_cancel_and_delivers_background_result() {
    let mut h = Harness::new(vec![
        ask_call("Which region?", &["us-east", "eu-west"]),
        MockReply::Text("Steer handled.".to_string()),
        MockReply::Text("Background noticed.".to_string()),
    ])
    .await;

    h.type_str("first turn");
    h.press(KeyCode::Enter);
    h.await_ask().await;

    // Type a steer message into the composer, then invoke interrupt_and_flush
    // directly (since the ask page swallows Ctrl+Enter).
    h.type_str("change of plans");
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        h.app.interrupt_and_flush(),
    )
    .await
    .expect("interrupt_and_flush settled the parked ask without hanging");

    h.pump().await;

    let bodies = h._mock.bodies();
    assert!(
        bodies.len() >= 2,
        "expected flushed turn request body, got {}",
        bodies.len()
    );
    let combined = bodies[1..].join("\n---\n");
    assert!(
        combined.contains("[moved to background task #"),
        "flushed ask call should be answered as moved to background:\n{combined}"
    );
    assert!(
        !combined.contains("[interrupted]"),
        "flushed ask call must not be reported as [interrupted]:\n{combined}"
    );
    assert!(
        combined.contains("[Background task #")
            && combined.contains("(ask) finished")
            && combined.contains("the user cancelled without answering"),
        "parked ask's cancelled result should arrive as a background task result:\n{combined}"
    );
}

#[tokio::test]
async fn too_small_area_draws_nothing_leaves_ask_hits_empty_and_esc_still_cancels() {
    let mut h = Harness::new(vec![
        ask_call("Tiny terminal question?", &["One", "Two"]),
        MockReply::Text("Recovered after tiny frame.".to_string()),
    ])
    .await;

    h.type_str("go");
    h.press(KeyCode::Enter);
    h.await_ask().await;

    // Draw into an area too small for modal_frame (inner.width < 6 or inner.height < 2).
    let mut term = Terminal::new(TestBackend::new(8, 5)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let rendered = buffer_to_string(term.backend().buffer());

    assert!(
        !rendered.contains("Tiny terminal question?"),
        "too-small frame must not draw the question:\n{rendered}"
    );
    assert!(
        h.app.ask_hits.is_empty(),
        "too-small frame must leave ask_hits empty"
    );
    assert!(
        h.app.modal_close.is_none(),
        "too-small frame must leave modal_close None"
    );

    // Clicking inside the tiny area picks nothing.
    click_at(&mut h.app, 2, 2);
    assert!(
        h.app.ask_open(),
        "click on a too-small frame must not settle the ask"
    );

    // Esc still cancels cleanly and the turn finishes.
    h.press(KeyCode::Esc);
    h.pump().await;

    let bodies = h._mock.bodies();
    assert!(
        bodies[1].contains("the user cancelled without answering"),
        "Esc after a too-small frame must still cancel the ask:\n{}",
        bodies[1]
    );
}
