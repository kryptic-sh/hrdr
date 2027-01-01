//! End-to-end TUI tests for the interactive `ask` question page: rendering,
//! hover, selection via keys and clicks, composer preservation, chord
//! swallowing, covered-selector isolation, Ctrl+C abort, `interrupt_and_flush`
//! leaving a queued question open, and too-small terminal fallback.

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

/// The `question#N` id the open page is showing.
fn open_question(h: &Harness) -> String {
    format!(
        "question#{}",
        h.app.ask.as_ref().expect("the ask page is open").ask_id
    )
}

/// Uploads to the hub up to and including the next `TurnEnd`, draining turn
/// messages as they arrive so a turn the host started reaches `Done`.
async fn uploads_until_turn_end(
    h: &mut Harness,
    hub: &mut TestHub,
) -> Vec<hrdr_agent::hub::HubEventUpload> {
    let mut uploads = Vec::new();
    loop {
        tokio::select! {
            msg = h.rx.recv() => {
                h.app.on_turn_msg(msg.expect("turn channel open"));
            }
            upload = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                hub.event_rx.recv(),
            ) => {
                let upload = upload
                    .expect("hub upload within timeout")
                    .expect("hub event channel open");
                let done = matches!(upload.event, hrdr_agent::hub::HubEvent::TurnEnd { .. });
                uploads.push(upload);
                if done {
                    return uploads;
                }
            }
        }
    }
}

/// Pump until `n` questions are queued: a turn that asks twice queues both
/// without waiting for either answer. Pumps even while the agent is idle, so a
/// turn's closing `Done` is still applied (see [`Harness::await_body`]).
async fn await_queued(h: &mut Harness, n: usize) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if h.app.pending_asks.lock().unwrap().len() >= n {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "only {} of {n} questions were queued",
            h.app.pending_asks.lock().unwrap().len()
        );
        h.pump().await;
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

fn rect_all_background_changed(before: &Buffer, after: &Buffer, rect: crate::app::HitRect) -> bool {
    (rect.y..rect.y + rect.h).all(|y| {
        (rect.x..rect.x + rect.w).all(|x| {
            let pos = Position::new(x, y);
            match (before.cell(pos), after.cell(pos)) {
                (Some(before), Some(after)) => {
                    after.bg != before.bg && !after.modifier.contains(Modifier::UNDERLINED)
                }
                _ => false,
            }
        })
    })
}

fn rect_unchanged(before: &Buffer, after: &Buffer, rect: crate::app::HitRect) -> bool {
    (rect.y..rect.y + rect.h).all(|y| {
        (rect.x..rect.x + rect.w).all(|x| {
            let pos = Position::new(x, y);
            match (before.cell(pos), after.cell(pos)) {
                (Some(before), Some(after)) => {
                    before.bg == after.bg
                        && before.fg == after.fg
                        && before.modifier == after.modifier
                }
                _ => false,
            }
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
async fn ask_modal_renders_question_options_and_chat_row_and_hover_highlights_option_row() {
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

    let before = h.frame();
    assert!(
        !rect_any_underlined(&before, row1) && !rect_any_underlined(&before, row0),
        "no hover underline before pointer motion"
    );

    // Hover the second option row.
    assert!(h.app.on_mouse(mouse_move(row1.x + 1, row1.y)));
    let hovered = h.frame();
    assert!(
        rect_all_background_changed(&before, &hovered, row1),
        "hovering an ask option row should change every cell's background without an underline"
    );
    assert!(
        rect_unchanged(&before, &hovered, row0),
        "non-hovered ask option rows should keep their cells unchanged"
    );

    // Moving off the row clears the highlight.
    assert!(h.app.on_mouse(mouse_move(0, 0)));
    let cleared = h.frame();
    assert!(
        rect_unchanged(&before, &cleared, row1),
        "moving off the option row should restore its background"
    );

    // Move hover onto [X].
    assert!(h.app.on_mouse(mouse_move(close.x, close.y)));
    let close_hovered = h.frame();
    assert!(
        rect_all_background_changed(&cleared, &close_hovered, close),
        "hovering [X] on the ask modal should change its background without an underline"
    );
    assert!(
        rect_unchanged(&before, &close_hovered, row1),
        "hovering [X] should leave the option row unchanged"
    );

    // Pick option 2 via number key while composer is empty.
    let id = open_question(&h);
    h.press(KeyCode::Char('2'));
    h.pump().await;

    // The turn carried on with the queued result, and the answer reached the
    // asking agent later as a message naming the question.
    let queued = h.await_body(&format!("{id} is queued for the user")).await;
    assert!(
        queued.contains("there is no answer yet"),
        "the asking turn was told the question is queued:\n{queued}"
    );
    let answered = h.await_body(&format!("the user answered {id}")).await;
    assert!(
        answered.contains("they chose option 2 of 2: \\\"Postgres\\\""),
        "the answer message should carry the chosen option:\n{answered}"
    );
    assert!(
        h.render().contains("Using Postgres."),
        "the asking turn should finish with the assistant's text reply"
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
    let id = open_question(&h);

    h.press(KeyCode::Down);
    h.press(KeyCode::Down);
    h.press(KeyCode::Enter);
    h.pump().await;

    let answered = h.await_body(&format!("the user answered {id}")).await;
    assert!(
        answered.contains("they chose option 3 of 3: \\\"Gamma\\\""),
        "Down+Down+Enter should pick option 3:\n{answered}"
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
    let id = open_question(&h);

    let row1 = h.app.ask_hits[1].0;
    click_at(&mut h.app, row1.x + 1, row1.y);
    h.pump().await;

    let answered = h.await_body(&format!("the user answered {id}")).await;
    assert!(
        answered.contains("they chose option 2 of 2: \\\"Blue\\\""),
        "clicking row 2 should pick Blue:\n{answered}"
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
    let id = open_question(&h);

    // Move to the fixed third row ("Chat about this") and pick with Enter.
    h.press(KeyCode::Down);
    h.press(KeyCode::Down);
    h.press(KeyCode::Enter);
    h.pump().await;

    let chat = h
        .await_body(&format!("the user wants to chat about {id}"))
        .await;
    assert!(
        chat.contains("Deploy to staging now?") && chat.contains("they did not pick an option"),
        "Chat about this reply must echo the question and say no option was picked:\n{chat}"
    );
    assert!(h.render().contains("Let's discuss staging first."));
}

#[tokio::test]
async fn esc_and_clicking_close_button_dismiss_ask_and_tell_the_asking_agent() {
    // 1. Esc: the question is dismissed, not answered, and the agent is told.
    let mut h = Harness::new(vec![
        ask_call("Proceed?", &["A", "B"]),
        MockReply::Text("Understood, cancelled.".to_string()),
    ])
    .await;

    h.type_str("go");
    h.press(KeyCode::Enter);
    h.await_ask().await;
    let id = open_question(&h);

    h.press(KeyCode::Esc);
    h.pump().await;

    let dismissed = h.await_body(&format!("the user dismissed {id}")).await;
    assert!(
        dismissed.contains("Proceed?") && dismissed.contains("without answering"),
        "Esc should deliver a dismissal naming the question:\n{dismissed}"
    );
    assert!(h.render().contains("Understood, cancelled."));

    // 2. Click on [X] dismisses the same way.
    let mut h = Harness::new(vec![
        ask_call("Proceed again?", &["A", "B"]),
        MockReply::Text("Closed via X.".to_string()),
    ])
    .await;

    h.type_str("go");
    h.press(KeyCode::Enter);
    h.await_ask().await;
    let _ = h.frame();
    let id = open_question(&h);

    let close = h.app.modal_close.expect("ask page should publish [X] rect");
    click_at(&mut h.app, close.x, close.y);
    h.pump().await;

    let dismissed = h.await_body(&format!("the user dismissed {id}")).await;
    assert!(
        dismissed.contains("Proceed again?") && dismissed.contains("without answering"),
        "clicking [X] should deliver a dismissal naming the question:\n{dismissed}"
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
async fn ctrl_c_ends_the_turn_and_leaves_a_queued_question_open() {
    let mut h = Harness::new(vec![
        ask_call("Which branch?", &["main", "dev"]),
        // No reply: the turn stays in flight until Ctrl+C ends it.
        MockReply::Silence,
    ])
    .await;

    h.type_str("first turn");
    h.press(KeyCode::Enter);
    h.await_ask().await;
    let id = open_question(&h);

    // Ctrl+C ends the turn. A queued question is not a parked tool call, so it
    // stays open and stays on the page.
    let action = h
        .app
        .on_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
    assert!(matches!(action, Action::None));

    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        h.app.reap_cancelled_turn().await;
    })
    .await
    .expect("aborted turn reaped within 5s");

    assert_eq!(
        h.app.pending_asks.lock().unwrap().len(),
        1,
        "Ctrl+C must leave the queued question open"
    );
    assert!(
        h.app.ask_open(),
        "the question page stays open for the queued question"
    );
    assert!(!h.app.running(), "agent must be idle after Ctrl+C");

    // The question is still answerable, and the answer reaches the agent.
    h.press(KeyCode::Char('1'));
    h.pump().await;
    let answered = h.await_body(&format!("the user answered {id}")).await;
    assert!(
        answered.contains("they chose option 1 of 2: \\\"main\\\""),
        "the question opened before Ctrl+C is still answerable:\n{answered}"
    );
    assert!(
        !answered.contains("dismissed"),
        "cancelling the turn must not dismiss the question:\n{answered}"
    );
}

#[tokio::test]
async fn interrupt_and_flush_leaves_a_queued_question_open_and_delivers_the_steer() {
    let mut h = Harness::new(vec![
        ask_call("Which region?", &["us-east", "eu-west"]),
        // No reply: the asking turn is still in flight when the flush lands.
        MockReply::Silence,
        MockReply::Text("Steer handled.".to_string()),
    ])
    .await;

    h.type_str("first turn");
    h.press(KeyCode::Enter);
    h.await_ask().await;
    let id = open_question(&h);

    // Type a steer message into the composer, then invoke interrupt_and_flush
    // directly (since the ask page swallows Ctrl+Enter).
    h.type_str("change of plans");
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        h.app.interrupt_and_flush(),
    )
    .await
    .expect("interrupt_and_flush settled without hanging");

    h.pump().await;

    assert!(
        h.app.ask_open(),
        "the flush must leave the queued question open"
    );
    let combined = h._mock.bodies().join("\n---\n");
    assert!(
        combined.contains("change of plans"),
        "the flushed steer still reaches the model:\n{combined}"
    );
    assert!(
        !combined.contains("[interrupted]"),
        "the queued question is no parked call to interrupt:\n{combined}"
    );

    // Answering it afterwards still delivers the answer to the asking agent.
    h.press(KeyCode::Char('2'));
    h.pump().await;
    let answered = h.await_body(&format!("the user answered {id}")).await;
    assert!(
        answered.contains("they chose option 2 of 2: \\\"eu-west\\\""),
        "the flushed question is still answerable:\n{answered}"
    );
}

#[tokio::test]
async fn too_small_area_draws_nothing_leaves_ask_hits_empty_and_esc_still_dismisses() {
    let mut h = Harness::new(vec![
        ask_call("Tiny terminal question?", &["One", "Two"]),
        MockReply::Text("Recovered after tiny frame.".to_string()),
    ])
    .await;

    h.type_str("go");
    h.press(KeyCode::Enter);
    h.await_ask().await;
    let id = open_question(&h);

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

    // Esc still settles it cleanly from the keyboard.
    h.press(KeyCode::Esc);
    h.pump().await;

    let dismissed = h.await_body(&format!("the user dismissed {id}")).await;
    assert!(
        dismissed.contains("Tiny terminal question?") && dismissed.contains("without answering"),
        "Esc after a too-small frame must still settle the ask:\n{dismissed}"
    );
}

#[tokio::test]
async fn hub_ask_reply_validates_then_applies_option_cancel_and_chat() {
    use hrdr_agent::hub::{
        HubCommand,
        HubEvent,
    };

    let mut h = Harness::new(vec![
        ask_call("Q1", &["A", "B"]),
        ask_call("Q2", &["C", "D"]),
        ask_call("Q3", &["E", "F"]),
        MockReply::Text("all done".to_string()),
    ])
    .await;
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;

    h.type_str("go");
    h.press(KeyCode::Enter);
    h.await_ask().await;
    // One turn asks all three, and none of them blocks it: the queue holds
    // every open question and the page is its front.
    await_queued(&mut h, 3).await;
    let ask1_id = h.app.ask.as_ref().unwrap().request_id.clone();
    assert_eq!(h.app.ask.as_ref().unwrap().options, vec!["A", "B"]);
    assert_eq!(h.app.ask.as_ref().unwrap().question, "Q1");
    h.press(KeyCode::Down);
    assert_eq!(h.app.ask.as_ref().unwrap().selected, 1);

    let event = wait_hub_event(
        &mut hub,
        |event| matches!(event, HubEvent::AskPrompt { question, .. } if question == "Q1"),
    )
    .await;
    let HubEvent::AskPrompt {
        request_id,
        options,
        ..
    } = event.event
    else {
        unreachable!();
    };
    assert_eq!(request_id, ask1_id);
    assert_eq!(options, vec!["A".to_string(), "B".to_string()]);

    // Stale request_id is rejected without touching ask state.
    let req = hub.send(HubCommand::AskReply {
        request_id: "00000000000000000000000000000000".to_string(),
        option: Some(0),
        chat_about_it: false,
    });
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(!ok, "stale ask request_id must be rejected");
    assert!(err.is_some());
    assert!(h.app.ask_open());
    assert_eq!(h.app.ask.as_ref().unwrap().request_id, ask1_id);
    assert_eq!(h.app.ask.as_ref().unwrap().selected, 1);
    assert_eq!(h.app.pending_asks.lock().unwrap().len(), 3);

    // Out-of-range option (including the fixed chat row index) is rejected.
    let req = hub.send(HubCommand::AskReply {
        request_id: ask1_id.clone(),
        option: Some(2),
        chat_about_it: false,
    });
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(!ok, "out-of-range option must be rejected");
    assert!(err.unwrap_or_default().contains("out of range"));
    assert!(h.app.ask_open());
    assert_eq!(h.app.ask.as_ref().unwrap().selected, 1);
    assert_eq!(h.app.pending_asks.lock().unwrap().len(), 3);

    // Specifying both option and chat_about_it is rejected.
    let req = hub.send(HubCommand::AskReply {
        request_id: ask1_id.clone(),
        option: Some(0),
        chat_about_it: true,
    });
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(!ok, "option plus chat_about_it must be rejected");
    assert!(err.unwrap_or_default().contains("both"));
    assert!(h.app.ask_open());
    assert_eq!(h.app.ask.as_ref().unwrap().selected, 1);
    assert_eq!(h.app.pending_asks.lock().unwrap().len(), 3);

    // Valid option reply moves the page on to the next open question (Q2),
    // emitting its AskPrompt.
    let req = hub.send(HubCommand::AskReply {
        request_id: ask1_id.clone(),
        option: Some(1),
        chat_about_it: false,
    });
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(ok, "valid option accepted: {err:?}");
    let ask2_id = h.app.ask.as_ref().unwrap().request_id.clone();
    assert_ne!(ask2_id, ask1_id);
    assert_eq!(h.app.ask.as_ref().unwrap().options, vec!["C", "D"]);
    assert_eq!(h.app.ask.as_ref().unwrap().question, "Q2");
    let event = wait_hub_event(
        &mut hub,
        |event| matches!(event, HubEvent::AskPrompt { question, .. } if question == "Q2"),
    )
    .await;
    let HubEvent::AskPrompt {
        request_id: second_prompt_id,
        ..
    } = event.event
    else {
        unreachable!();
    };
    assert_eq!(second_prompt_id, ask2_id);

    // None/false dismisses the open question; the page moves to Q3.
    let req = hub.send(HubCommand::AskReply {
        request_id: ask2_id,
        option: None,
        chat_about_it: false,
    });
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(ok, "cancel reply accepted: {err:?}");
    let ask3_id = h.app.ask.as_ref().unwrap().request_id.clone();
    assert_eq!(h.app.ask.as_ref().unwrap().options, vec!["E", "F"]);
    assert_eq!(h.app.ask.as_ref().unwrap().question, "Q3");
    let event = wait_hub_event(
        &mut hub,
        |event| matches!(event, HubEvent::AskPrompt { question, .. } if question == "Q3"),
    )
    .await;
    let HubEvent::AskPrompt {
        request_id: third_prompt_id,
        ..
    } = event.event
    else {
        unreachable!();
    };
    assert_eq!(third_prompt_id, ask3_id);

    // chat_about_it reply is applied, the queue empties and the page closes.
    let req = hub.send(HubCommand::AskReply {
        request_id: ask3_id,
        option: None,
        chat_about_it: true,
    });
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(ok, "chat reply accepted: {err:?}");
    h.pump().await;
    assert!(h.app.pending_asks.lock().unwrap().is_empty());
    assert!(!h.app.ask_open());
    let bodies = h._mock.bodies().join("\n---\n");
    assert!(
        bodies.contains("they chose option 2 of 2: \\\"B\\\""),
        "option reply reached the model: {bodies}"
    );
    assert!(
        bodies.contains("the user dismissed question#") && bodies.contains("without answering"),
        "dismissal reached the model: {bodies}"
    );
    assert!(
        bodies.contains("the user wants to chat about question#") && bodies.contains("Q3"),
        "chat reply reached the model: {bodies}"
    );
    // The page is gone from the screen and the transcript shows the answers,
    // each one a message in a turn the host started.
    let shown = h.render();
    assert!(
        shown.contains("the user wants to chat about question#3"),
        "the closed page leaves the transcript on screen:\n{shown}"
    );
    assert!(
        h.app.transcript().iter().any(|entry| matches!(
            &entry.kind,
            EntryKind::Assistant(text) if text.contains("all done")
        )),
        "the asking turn's own reply is still in the transcript"
    );
}

#[tokio::test]
async fn the_hub_draws_the_whole_open_queue_and_answers_a_question_behind_the_page() {
    use hrdr_agent::hub::{
        HubCommand,
        HubEvent,
    };

    let mut h = Harness::new(vec![
        ask_call("Q1", &["A", "B"]),
        ask_call("Q2", &["C", "D"]),
        ask_call("Q3", &["E", "F"]),
        MockReply::Text("all done".to_string()),
    ])
    .await;
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;
    // The queue is stated as soon as the link is up, empty or not, so a hub
    // that restarted is told no question is waiting here.
    let opening =
        wait_hub_event(&mut hub, |event| matches!(event, HubEvent::AskQueue { .. })).await;
    let HubEvent::AskQueue { asks } = opening.event else {
        unreachable!();
    };
    assert!(asks.is_empty(), "no question is open at connect: {asks:?}");

    h.type_str("go");
    h.press(KeyCode::Enter);
    h.await_ask().await;
    await_queued(&mut h, 3).await;
    let ask1_id = h.app.ask.as_ref().unwrap().request_id.clone();
    assert_eq!(h.app.ask.as_ref().unwrap().question, "Q1");
    let queued: Vec<(String, hrdr_agent::AskId)> = h
        .app
        .pending_asks
        .lock()
        .unwrap()
        .iter()
        .map(|ask| (ask.question.clone(), ask.id))
        .collect();
    assert_eq!(
        queued.iter().map(|(q, _)| q.as_str()).collect::<Vec<_>>(),
        vec!["Q1", "Q2", "Q3"]
    );

    // The queue the hub is told holds every open question, the page's front
    // first, each named by the request id a reply addresses.
    let event = wait_hub_event(
        &mut hub,
        |event| matches!(event, HubEvent::AskQueue { asks } if asks.len() == 3),
    )
    .await;
    let HubEvent::AskQueue { asks } = event.event else {
        unreachable!();
    };
    assert_eq!(
        asks.iter()
            .map(|ask| ask.question.as_str())
            .collect::<Vec<_>>(),
        vec!["Q1", "Q2", "Q3"]
    );
    assert_eq!(asks[0].request_id, ask1_id, "the front is the page's ask");
    assert_eq!(
        asks[1].options,
        vec!["C".to_string(), "D".to_string()],
        "a waiting question carries its own options"
    );
    // The id the page sends back is the ask's own, so a question keeps its
    // name for as long as it is open.
    assert_eq!(asks[1].request_id, format!("ask-{}", queued[1].1));
    let ask2_id = asks[1].request_id.clone();
    let ask3_id = asks[2].request_id.clone();

    // A question behind the page is answerable: its reply reaches the agent
    // that asked it, and the page keeps the front it was showing.
    let req = hub.send(HubCommand::AskReply {
        request_id: ask2_id,
        option: Some(0),
        chat_about_it: false,
    });
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(
        ok,
        "a queued question behind the page is answerable: {err:?}"
    );
    h.pump().await;
    assert_eq!(
        h.app.ask.as_ref().unwrap().question,
        "Q1",
        "answering behind the page leaves the page where it was"
    );
    let answered = h
        .await_body(&format!("the user answered question#{}", queued[1].1))
        .await;
    assert!(
        answered.contains("they chose option 1 of 2: \\\"C\\\""),
        "the answer reaches the asking agent:\n{answered}"
    );
    let event = wait_hub_event(
        &mut hub,
        |event| matches!(event, HubEvent::AskQueue { asks } if asks.len() == 2),
    )
    .await;
    let HubEvent::AskQueue { asks } = event.event else {
        unreachable!();
    };
    assert_eq!(
        asks.iter()
            .map(|ask| ask.request_id.clone())
            .collect::<Vec<_>>(),
        vec![ask1_id.clone(), ask3_id.clone()],
        "the queue states what is still open, in arrival order"
    );

    // Answering the last two drains the queue the hub draws.
    for request_id in [ask1_id, ask3_id] {
        let req = hub.send(HubCommand::AskReply {
            request_id,
            option: Some(1),
            chat_about_it: false,
        });
        let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
        assert!(ok, "a remaining question is answerable: {err:?}");
    }
    let drained = wait_hub_event(
        &mut hub,
        |event| matches!(event, HubEvent::AskQueue { asks } if asks.is_empty()),
    )
    .await;
    let HubEvent::AskQueue { asks } = drained.event else {
        unreachable!();
    };
    assert!(asks.is_empty(), "an empty queue closes the page's view");
    h.pump().await;
    assert!(!h.app.ask_open(), "the page closes with the queue");
}

#[tokio::test]
async fn hub_guardrail_approval_is_an_ask_prompt_deny_fails_closed_and_allow_once_is_per_call() {
    use hrdr_agent::hub::{
        HubCommand,
        HubEvent,
        HubRunState,
    };

    if no_user_shell() {
        return;
    }
    let shell_args = serde_json::json!({ "command": "git branch -D test-branch" }).to_string();
    let mut h = Harness::build_with(
        vec![
            MockReply::ToolCall {
                name: "shell".to_string(),
                args: shell_args.clone(),
            },
            MockReply::ToolCall {
                name: "shell".to_string(),
                args: shell_args,
            },
            MockReply::Text("guardrail done".to_string()),
        ],
        50,
        hrdr_tools::SandboxMode::Read,
        false,
        |_| {},
    )
    .await;
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;

    h.type_str("try dangerous");
    h.press(KeyCode::Enter);
    h.await_ask().await;
    // A blocking approval has no id the model saw, so the title names it by
    // kind rather than carrying a `question#N`.
    let rendered = h.render();
    assert!(
        rendered.contains("approval"),
        "a blocking approval is titled by kind:\n{rendered}"
    );
    assert!(
        !rendered.contains("question#"),
        "a blocking approval's title carries no question# id:\n{rendered}"
    );
    let ask1_id = h.app.ask.as_ref().unwrap().request_id.clone();
    assert_eq!(
        h.app.ask.as_ref().unwrap().options,
        vec!["Deny".to_string(), "Allow once".to_string()],
        "guardrail approval options"
    );
    assert_eq!(
        h.app.current_hub_run_state(),
        HubRunState::WaitingAsk,
        "ask modal sets waiting_ask"
    );
    let event = wait_hub_event(&mut hub, |event| {
        matches!(event, HubEvent::AskPrompt { question, .. } if question.contains("Allow destructive shell command?"))
    })
    .await;
    let HubEvent::AskPrompt {
        request_id,
        options,
        ..
    } = event.event
    else {
        unreachable!();
    };
    assert_eq!(request_id, ask1_id);
    assert_eq!(options, vec!["Deny".to_string(), "Allow once".to_string()]);

    // A bad (out-of-range) reply is rejected and leaves the approval pending.
    let req = hub.send(HubCommand::AskReply {
        request_id: ask1_id.clone(),
        option: Some(9),
        chat_about_it: false,
    });
    let (ok, _) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(!ok, "invalid approval option must be rejected");
    assert!(h.app.ask_open());
    assert_eq!(h.app.ask.as_ref().unwrap().request_id, ask1_id);

    // Allow once runs the first command; a second matching call asks again.
    let req = hub.send(HubCommand::AskReply {
        request_id: ask1_id.clone(),
        option: Some(1),
        chat_about_it: false,
    });
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(ok, "Allow once accepted: {err:?}");
    h.await_ask().await;
    let ask2_id = h.app.ask.as_ref().unwrap().request_id.clone();
    assert_ne!(ask2_id, ask1_id, "a later call asks for approval again");
    assert_eq!(
        h.app.ask.as_ref().unwrap().options,
        vec!["Deny".to_string(), "Allow once".to_string()]
    );
    let event = wait_hub_event(
        &mut hub,
        |event| matches!(event, HubEvent::AskPrompt { request_id, .. } if request_id == &ask2_id),
    )
    .await;
    let HubEvent::AskPrompt { request_id, .. } = event.event else {
        unreachable!();
    };
    assert_eq!(request_id, ask2_id);

    // Deny fails closed: the command is blocked and the turn completes.
    let req = hub.send(HubCommand::AskReply {
        request_id: ask2_id,
        option: Some(0),
        chat_about_it: false,
    });
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(ok, "Deny accepted: {err:?}");
    h.pump().await;
    let bodies = h._mock.bodies();
    assert!(
        bodies.len() >= 3,
        "expected three requests, got {}",
        bodies.len()
    );
    assert!(
        !bodies[1].contains("command blocked: user denied approval"),
        "first call was approved once: {}",
        bodies[1]
    );
    assert!(
        bodies[2].contains("command blocked: user denied approval"),
        "denied second call fails closed: {}",
        bodies[2]
    );
    assert!(h.render().contains("guardrail done"));
}

#[tokio::test]
async fn hub_prompt_is_delivered_while_a_queued_question_is_open() {
    use hrdr_agent::hub::HubCommand;

    let mut h = Harness::new(vec![
        ask_call("Continue?", &["Yes", "No"]),
        MockReply::Text("reply after ask".to_string()),
    ])
    .await;
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;

    h.type_str("start");
    h.press(KeyCode::Enter);
    h.await_ask().await;
    let id = open_question(&h);

    // A queued question does not hold the mailbox: the prompt is delivered as
    // its own turn while the question waits for the user.
    let req = hub.send(HubCommand::Prompt {
        text: "prompt after ask".to_string(),
    });
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(ok, "prompt while a question is queued accepted: {err:?}");
    let body = h.await_body("prompt after ask").await;
    assert!(
        !body.contains(&format!("the user answered {id}")),
        "the question is still unanswered:\n{body}"
    );
    assert!(h.app.ask_open(), "the queued question stays open");
    assert_eq!(h.app.pending_asks.lock().unwrap().len(), 1);

    // Answering it then delivers the answer to the asking agent.
    h.press(KeyCode::Char('1'));
    h.pump().await;
    let answered = h.await_body(&format!("the user answered {id}")).await;
    assert!(
        answered.contains("they chose option 1 of 2: \\\"Yes\\\""),
        "the answer reaches the model after the prompt:\n{answered}"
    );
    assert!(
        !h.app.ask_open(),
        "answering the only question closes the page"
    );
}

#[tokio::test]
async fn two_open_questions_show_the_queue_and_answer_in_turn() {
    let mut h = Harness::new(vec![
        ask_call("Which DB?", &["SQLite", "Postgres"]),
        ask_call("Which cache?", &["Memory", "Redis"]),
        MockReply::Text("noted both".to_string()),
    ])
    .await;

    h.type_str("set it up");
    h.press(KeyCode::Enter);
    h.await_ask().await;
    await_queued(&mut h, 2).await;

    // The page shows the front question, titled with the id the model was
    // told, and how many are open.
    let rendered = h.render();
    assert!(
        rendered.contains("2 open"),
        "the title says how many questions are open:\n{rendered}"
    );
    let first = open_question(&h);
    assert!(
        rendered.contains(&first),
        "the title names the front question {first}:\n{rendered}"
    );
    assert!(
        rendered.contains("Which DB?"),
        "the page shows the oldest open question:\n{rendered}"
    );

    // Answering it moves the page on to the next open question.
    h.press(KeyCode::Char('2'));
    h.pump().await;
    let rendered = h.render();
    assert!(
        rendered.contains("Which cache?"),
        "the page moves to the next queued question:\n{rendered}"
    );
    let second = open_question(&h);
    assert_ne!(first, second, "each open question is its own");

    h.press(KeyCode::Char('1'));
    h.pump().await;
    assert!(
        !h.app.ask_open(),
        "answering the last question closes the page"
    );

    // Each answer reaches the asking agent naming its own question.
    let first_body = h.await_body(&format!("the user answered {first}")).await;
    assert!(
        first_body.contains("Which DB?") && first_body.contains("option 2 of 2"),
        "the first answer names its question and choice:\n{first_body}"
    );
    let second_body = h.await_body(&format!("the user answered {second}")).await;
    assert!(
        second_body.contains("Which cache?") && second_body.contains("option 1 of 2"),
        "the second answer names its question and choice:\n{second_body}"
    );
}

#[tokio::test]
async fn queued_question_stays_answerable_after_the_asking_turn_ends() {
    let mut h = Harness::new(vec![
        ask_call("Which branch?", &["main", "dev"]),
        MockReply::Text("carrying on without it".to_string()),
    ])
    .await;

    h.type_str("ship it");
    h.press(KeyCode::Enter);
    h.await_ask().await;
    let id = open_question(&h);

    // The asking turn finishes without waiting for the answer.
    h.pump().await;
    assert!(!h.app.running(), "the asking turn has ended");
    assert!(
        h.app.ask_open(),
        "the question outlives the turn that asked it"
    );
    assert!(h.render().contains("Which branch?"));

    // Answering it afterwards delivers the answer as a message in a new turn.
    h.press(KeyCode::Char('2'));
    h.pump().await;
    let answered = h.await_body(&format!("the user answered {id}")).await;
    assert!(
        answered.contains("Which branch?") && answered.contains("option 2 of 2: \\\"dev\\\""),
        "the answer reaches the agent after the asking turn ended:\n{answered}"
    );
    assert!(!h.app.ask_open(), "the answered question leaves the page");
}

/// Drain turn messages until `pred` holds on the app — a turn that must be
/// watched while it is in flight, which [`Harness::pump`] would run to its end.
async fn await_app(h: &mut Harness, what: &str, pred: impl Fn(&Harness) -> bool) {
    let wait = async {
        loop {
            if pred(h) {
                return;
            }
            match h.rx.recv().await {
                Some(msg) => h.app.on_turn_msg(msg),
                None => panic!("the turn channel closed while waiting for {what}"),
            }
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), wait)
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

#[tokio::test]
async fn a_message_queued_during_the_answer_turn_runs_after_it() {
    let mut h = Harness::new(vec![
        ask_call("Which branch?", &["main", "dev"]),
        // The answer turn is held open so a message can be queued behind it.
        MockReply::Delayed {
            delay: std::time::Duration::from_secs(2),
            reply: Box::new(MockReply::Text("answered".to_string())),
        },
        MockReply::Text("queued reply".to_string()),
    ])
    .await;

    h.type_str("go");
    h.press(KeyCode::Enter);
    h.await_ask().await;
    let id = open_question(&h);

    // The asking turn finishes without waiting for the answer.
    h.pump().await;
    assert!(!h.app.running(), "the asking turn has ended");

    // Answering starts a turn the host owns: its answer is the turn's opener,
    // so the app must be applying that turn's events.
    let opener = format!("the user answered {id}");
    h.press(KeyCode::Char('1'));
    await_app(&mut h, "the answer turn's opener in the transcript", |h| {
        h.app
            .transcript()
            .iter()
            .any(|entry| matches!(&entry.kind, EntryKind::User(text) if text.contains(&opener)))
    })
    .await;
    assert!(
        h.app.running(),
        "the answer turn is in flight while the reply is held"
    );

    // A message typed while that turn runs waits behind it.
    h.type_str("and then this");
    h.press(KeyCode::Enter);
    assert_eq!(
        h.app.pending(),
        ["and then this"],
        "the message is queued, not sent"
    );

    // Its turn ends: the message queued behind it runs as a turn of its own.
    h.pump().await;
    let queued = h.await_body("and then this").await;
    assert!(
        queued.contains("and then this"),
        "the queued message reaches the model after the answer turn:\n{queued}"
    );
    assert!(
        h.app.transcript().iter().any(|entry| matches!(
            &entry.kind,
            EntryKind::Assistant(text) if text.contains("queued reply")
        )),
        "the queued message's own turn is in the transcript"
    );
    assert!(h.app.pending().is_empty(), "the queue drained");
}

#[tokio::test]
async fn hub_cancel_keeps_a_queued_question_open_and_reports_it() {
    use hrdr_agent::hub::{
        HubCommand,
        HubEvent,
    };

    let mut h = Harness::new(vec![ask_call("Keep me?", &["A", "B"])]).await;
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;
    h.type_str("go");
    h.press(KeyCode::Enter);
    h.await_ask().await;
    h.pump().await;
    assert!(h.app.ask_open(), "the question is queued and on the page");

    let req = hub.send(HubCommand::Cancel);
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(ok, "remote cancel accepted: {err:?}");
    assert!(
        h.app.ask_open(),
        "cancel keeps the queued question on the page"
    );
    let notice = wait_hub_event(&mut hub, |event| {
        matches!(event, HubEvent::Notice { message } if message.contains("queued question"))
    })
    .await;
    let HubEvent::Notice { message } = notice.event else {
        unreachable!()
    };
    assert!(
        message.contains("kept the queued question open") && !message.contains("discarded"),
        "the ack says the question was kept, not discarded: {message}"
    );
}

#[tokio::test]
async fn hub_ask_lifecycle_publishes_waiting_ask_running_and_idle_states() {
    use hrdr_agent::hub::{
        HubEvent,
        HubRunState,
    };

    // Open -> WaitingAsk + AskPrompt; answering returns to Running then Idle.
    let mut h = Harness::new(vec![
        ask_call("Pick one", &["A", "B"]),
        MockReply::Text("picked".to_string()),
    ])
    .await;
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;

    h.type_str("go");
    h.press(KeyCode::Enter);
    h.await_ask().await;
    let waiting = hub
        .wait_registration(|reg| reg.run_state == HubRunState::WaitingAsk)
        .await;
    assert_eq!(waiting.run_state, HubRunState::WaitingAsk);

    // The asking turn finishes with the question still queued; the hub saw the
    // waiting ask and its prompt on the way.
    let asking = uploads_until_turn_end(&mut h, &mut hub).await;
    assert!(
        asking.iter().any(|upload| matches!(
            &upload.event,
            HubEvent::AskPrompt { question, .. } if question == "Pick one"
        )),
        "the ask prompt was published: {asking:?}"
    );
    let end = asking.last().expect("turn end upload");
    assert_eq!(end.event, HubEvent::TurnEnd { error: None });
    assert!(h.app.ask_open(), "the queued question stays open");

    // Answering it delivers the answer to the asking agent and empties the page.
    h.press(KeyCode::Char('1'));
    h.pump().await;
    let answered = h.await_body("the user answered question#").await;
    assert!(
        answered.contains("they chose option 1 of 2: \\\"A\\\""),
        "the answer reaches the asking agent:\n{answered}"
    );
    assert!(
        !h.app.ask_open(),
        "answering the only question closes the page"
    );

    // That answer runs in a turn the host started, and the hub sees it as a
    // turn: `TurnStart` .. answer .. `TurnEnd`, with the run state Running then
    // Idle for it.
    let answer_turn = uploads_until_turn_end(&mut h, &mut hub).await;
    let start = answer_turn
        .iter()
        .position(|upload| upload.event == HubEvent::TurnStart)
        .unwrap_or_else(|| panic!("the answer turn publishes a TurnStart: {answer_turn:?}"));
    let end = answer_turn.len() - 1;
    assert!(
        start < end,
        "the answer turn starts before it ends: {answer_turn:?}"
    );
    assert_eq!(answer_turn[end].event, HubEvent::TurnEnd { error: None });
    assert!(
        answer_turn[start..end].iter().any(|upload| matches!(
            &upload.event,
            HubEvent::UserMessage { text } if text.contains("the user answered question#")
        )),
        "the answer is published inside that turn: {answer_turn:?}"
    );
    let _ = hub
        .wait_registration(|reg| reg.run_state == HubRunState::Idle)
        .await;
    let states: Vec<HubRunState> = answer_turn
        .iter()
        .filter_map(|upload| match &upload.event {
            HubEvent::StatusUpdate { run_state, .. } => Some(*run_state),
            _ => None,
        })
        .collect();
    assert!(
        states
            .windows(2)
            .any(|pair| pair == [HubRunState::Running, HubRunState::Idle]),
        "answering returns to Running then Idle: {states:?}"
    );

    // Ctrl+C while a queued question is open cancels the turn and leaves the
    // question waiting: the hub sees the turn end, with the ask still open.
    let mut h = Harness::new(vec![
        ask_call("Stop?", &["Yes", "No"]),
        // No reply: the asking turn is still in flight when Ctrl+C lands.
        MockReply::Silence,
    ])
    .await;
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;
    h.type_str("go");
    h.press(KeyCode::Enter);
    h.await_ask().await;
    let _ = hub
        .wait_registration(|reg| reg.run_state == HubRunState::WaitingAsk)
        .await;
    let _ = wait_hub_event(&mut hub, |ev| matches!(ev, HubEvent::AskPrompt { .. })).await;

    h.ctrl('c');
    assert!(
        h.app.ask_open(),
        "cancel leaves the queued question open on the page"
    );
    assert!(!h.app.running(), "cancel stops the turn");
    let uploads = uploads_until_turn_end(&mut h, &mut hub).await;
    let end = uploads.last().expect("turn end upload");
    assert_eq!(end.event, HubEvent::TurnEnd { error: None });
    let waiting = hub
        .wait_registration(|reg| {
            reg.session_id == end.session_id && reg.run_state == HubRunState::WaitingAsk
        })
        .await;
    assert_eq!(
        waiting.run_state,
        HubRunState::WaitingAsk,
        "the question is still open after the turn was cancelled"
    );
}

/// A queued question nobody answered is saved with the session, and resuming
/// that session brings it back: the page shows it again, and answering it still
/// reaches the agent that asked.
#[tokio::test]
async fn an_unanswered_question_comes_back_on_resume() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![
        ask_call("Which DB?", &["SQLite", "Postgres"]),
        MockReply::Text("carrying on".to_string()),
        MockReply::Text("noted".to_string()),
    ])
    .await;
    h.submit("go").await;
    await_queued(&mut h, 1).await;
    let asked = h
        .app
        .pending_asks
        .lock()
        .unwrap()
        .front()
        .cloned()
        .expect("the question waits in the queue");
    h.save_drain().await;
    let id = h
        .app
        .state()
        .id
        .clone()
        .expect("the turn's autosave assigned a session id");
    let saved = hrdr_app::Session::load(&h.app.current_cwd(), &id, true).expect("session file");
    assert_eq!(
        saved.state.pending_asks,
        vec![hrdr_agent::PersistedAsk {
            id: asked.id.get(),
            question: "Which DB?".to_string(),
            options: vec!["SQLite".to_string(), "Postgres".to_string()],
        }],
        "the unanswered question is saved with the session"
    );

    h.app.apply_session(id.clone(), saved);
    // `rebirth` clears a resumed session's continuation marker with a save
    // straight through `self.state()`, before any queue sync: the open question
    // must still be in the file that save writes.
    hrdr_app::save_session_in(&h.app.sessions, h.app.state(), h.app.unix_style_paths())
        .expect("the save the rebirth path makes writes the session");
    let reloaded =
        hrdr_app::Session::load(&h.app.current_cwd(), &id, true).expect("session file reloads");
    assert_eq!(
        reloaded.state.pending_asks,
        vec![hrdr_agent::PersistedAsk {
            id: asked.id.get(),
            question: "Which DB?".to_string(),
            options: vec!["SQLite".to_string(), "Postgres".to_string()],
        }],
        "a save before the first queue sync still carries the open question"
    );
    h.await_ask().await;
    assert_eq!(
        h.app.pending_asks.lock().unwrap().len(),
        1,
        "the restored question is the whole queue"
    );
    assert!(
        h.app.ask_open(),
        "the resumed session opens the ask page on the restored question"
    );
    assert_eq!(open_question(&h), format!("question#{}", asked.id));
    let screen = h.render();
    assert!(
        screen.contains("Which DB?") && screen.contains("Postgres"),
        "the restored question and its options are on screen:\n{screen}"
    );

    h.press(KeyCode::Down);
    h.press(KeyCode::Enter);
    let body = h.await_body("the user answered question#").await;
    assert!(
        body.contains(&format!("the user answered question#{}", asked.id))
            && body.contains("they chose option 2 of 2: \\\"Postgres\\\""),
        "the answer to the restored question reached the agent that asked: {body}"
    );
}
