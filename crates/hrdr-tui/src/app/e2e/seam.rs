//! The main session host seam: the prompt, main events, cancel and interactive
//! `ask` all travel through the attached `SessionHandle`.

use std::time::Duration;

use super::*;
use crate::app::{
    SessionLaunchAck,
    SessionSubmitAck,
};

fn ask_call(question: &str, options: &[&str]) -> MockReply {
    MockReply::ToolCall {
        name: "ask".to_string(),
        args: serde_json::json!({
            "question": question,
            "options": options,
        })
        .to_string(),
    }
}

async fn host_events(h: &Harness) -> Vec<hrdr_agent::SessionEvent> {
    let session = h
        .app
        .main_session
        .as_ref()
        .expect("the main session is attached");
    let handle = session.handle();
    let mut cursor = hrdr_agent::EventCursor::new(0);
    let mut events = Vec::new();
    loop {
        let page = handle
            .wait(cursor, Duration::ZERO)
            .await
            .expect("the host serves its event log");
        cursor = page.next;
        events.extend(page.events);
        if !page.has_more {
            return events;
        }
    }
}

#[tokio::test]
async fn interrupt_and_flush_relaunch_renders_its_turn_events() {
    let mut h = Harness::new(vec![
        ask_call("Which one?", &["A", "B"]),
        // No reply: the asking turn is still in flight when the flush lands.
        MockReply::Silence,
        MockReply::Text("after the flush".to_string()),
    ])
    .await;
    h.type_str("first turn");
    h.press(KeyCode::Enter);
    h.await_ask().await;
    h.type_str("flush with this");
    tokio::time::timeout(Duration::from_secs(10), h.app.interrupt_and_flush())
        .await
        .expect("interrupt_and_flush settles");
    h.pump().await;
    // The relaunched turn's reply is in the transcript; the open question page
    // covers it on screen, so it is read off the transcript itself.
    assert!(
        h.app.transcript().iter().any(|entry| matches!(
            &entry.kind,
            crate::app::EntryKind::Assistant(text) if text.contains("after the flush")
        )),
        "the relaunched turn's text renders through the host stream: {:?}",
        h.app.transcript()
    );
    assert!(
        h.app.ask_open(),
        "the queued question stays open across the flush"
    );
    assert!(
        h._mock
            .bodies()
            .iter()
            .any(|body| body.contains("flush with this")),
        "the queued steer reached the relaunched turn: {:?}",
        h._mock.bodies()
    );
    let events = host_events(&h).await;
    assert!(
        events.iter().any(|event| matches!(
            &event.body,
            hrdr_agent::SessionEventBody::Record {
                agent: hrdr_agent::AgentRef::Main,
                record,
            } if matches!(&record.body, hrdr_transcript::EventBody::Text(t) if t.contains("after the flush"))
        )),
        "the flushed turn's reply is a host record: {events:?}"
    );
}

#[tokio::test]
async fn main_prompt_and_events_stream_through_the_session_handle() {
    let mut h = Harness::new(vec![MockReply::Text("streamed reply".to_string())]).await;
    h.submit("hello seam").await;

    assert!(h.render().contains("streamed reply"));
    let events = host_events(&h).await;
    assert!(
        events.iter().any(|event| matches!(
            &event.body,
            hrdr_agent::SessionEventBody::Record {
                agent: hrdr_agent::AgentRef::Main,
                record,
            } if matches!(&record.body, hrdr_transcript::EventBody::Text(t) if t.contains("streamed reply"))
        )),
        "the reply reached the TUI as a host record: {events:?}"
    );
    assert!(
        events.iter().any(|event| matches!(
            event.body,
            hrdr_agent::SessionEventBody::TurnEnded {
                agent: hrdr_agent::AgentRef::Main,
                outcome: hrdr_agent::session_host::TurnOutcome::Ended(_),
                ..
            }
        )),
        "the turn end came from the host: {events:?}"
    );
    let snapshot = h
        .app
        .main_session
        .as_ref()
        .expect("the main session is attached")
        .handle()
        .snapshot();
    assert!(snapshot.event_head.get() > 0);
    assert!(snapshot.last_turn.is_some());
}

#[tokio::test]
async fn cancel_goes_through_the_session_handle_and_keeps_the_question_open() {
    let mut h = Harness::new(vec![
        ask_call("Still there?", &["Yes", "No"]),
        // No reply: the asking turn is still in flight when the cancel lands.
        MockReply::Silence,
    ])
    .await;
    h.type_str("start");
    h.press(KeyCode::Enter);
    h.await_ask().await;

    let session = h.app.main_session.as_ref().expect("session attached");
    let ask_id = session.handle().snapshot().pending_asks[0].id;
    h.app.cancel_turn();
    tokio::time::timeout(Duration::from_secs(5), h.app.reap_cancelled_turn())
        .await
        .expect("the host cancel settles");

    let snapshot = h
        .app
        .main_session
        .as_ref()
        .expect("session attached")
        .handle()
        .snapshot();
    assert_eq!(
        snapshot.pending_asks.len(),
        1,
        "the queued question stays open in the host across the cancel"
    );
    assert_eq!(snapshot.pending_asks[0].id, ask_id);
    assert_eq!(snapshot.status, hrdr_agent::SessionStatus::Idle);
    let events = host_events(&h).await;
    assert!(
        !events
            .iter()
            .any(|event| matches!(event.body, hrdr_agent::SessionEventBody::AskClosed { .. })),
        "a cancelled turn does not close a queued question: {events:?}"
    );
    assert!(
        events.iter().any(|event| matches!(
            event.body,
            hrdr_agent::SessionEventBody::TurnEnded {
                agent: hrdr_agent::AgentRef::Main,
                outcome: hrdr_agent::session_host::TurnOutcome::Cancelled,
                ..
            }
        )),
        "the host recorded the cancelled turn: {events:?}"
    );
    assert!(!h.app.running());
    assert!(
        h.app.ask_open(),
        "the question page stays open after the cancel"
    );
}

#[tokio::test]
async fn stale_or_cancelled_turn_ended_does_not_settle_a_newer_turn() {
    let mut h = Harness::new(vec![
        MockReply::Text("first".to_string()),
        ask_call("second?", &["A", "B"]),
    ])
    .await;
    h.submit("first question").await;
    let old_generation = h.app.registry.turn_generation(hrdr_agent::MAIN_KEY);
    h.type_str("second question");
    h.press(KeyCode::Enter);
    h.await_ask().await;
    let new_generation = h.app.registry.turn_generation(hrdr_agent::MAIN_KEY);
    assert!(
        new_generation > old_generation,
        "{old_generation} {new_generation}"
    );

    let ended = |outcome, generation| hrdr_agent::SessionEvent {
        cursor: hrdr_agent::EventCursor::new(0),
        body: hrdr_agent::SessionEventBody::TurnEnded {
            agent: hrdr_agent::AgentRef::Main,
            outcome,
            generation,
        },
    };
    h.app.on_session_event(ended(
        hrdr_agent::session_host::TurnOutcome::Cancelled,
        old_generation,
    ));
    h.app.on_session_event(ended(
        hrdr_agent::session_host::TurnOutcome::Ended(hrdr_agent::TurnEndReason::Completed),
        old_generation,
    ));
    h.app.on_session_event(ended(
        hrdr_agent::session_host::TurnOutcome::Ended(hrdr_agent::TurnEndReason::Completed),
        new_generation + 100,
    ));
    h.app.on_session_event(ended(
        hrdr_agent::session_host::TurnOutcome::Cancelled,
        new_generation,
    ));
    assert!(
        h.app.running(),
        "stale or cancelled TurnEnded must not settle the newer turn"
    );
    assert!(h.app.ask_open(), "the newer turn's ask stays open");
    h.app.cancel_turn();
    tokio::time::timeout(Duration::from_secs(5), h.app.reap_cancelled_turn())
        .await
        .expect("cleanup cancel settles");
}

#[tokio::test]
async fn turn_ended_for_an_idle_session_is_ignored() {
    let mut h = Harness::new(vec![]).await;
    assert!(!h.app.session_turn_active());
    assert!(h.app.turn_handle.is_none());
    let generation = h
        .app
        .registry
        .turn_generation(hrdr_agent::MAIN_KEY)
        .saturating_add(1);
    h.app.on_session_event(hrdr_agent::SessionEvent {
        cursor: hrdr_agent::EventCursor::new(0),
        body: hrdr_agent::SessionEventBody::TurnEnded {
            agent: hrdr_agent::AgentRef::Main,
            outcome: hrdr_agent::session_host::TurnOutcome::Ended(
                hrdr_agent::TurnEndReason::Completed,
            ),
            generation,
        },
    });
    assert!(!h.app.session_turn_active());
    assert!(
        h.app.turn_handle.is_none(),
        "an idle session must not gain a turn handle"
    );
}

#[tokio::test]
async fn stale_command_acks_are_dropped_and_busy_launch_stays_silent() {
    let mut h = Harness::new(vec![]).await;
    let generation = h.app.session_generation;
    h.app.editor.set_content("keep draft");
    h.app.on_turn_msg(TurnMsg::SubmitAck(SessionSubmitAck {
        generation: generation + 1,
        result: Err(hrdr_agent::SessionError::TooLarge { bytes: 5 }),
        sent: "x".to_string(),
        display: "x".to_string(),
        attachments: Vec::new(),
        notices: vec!["stale notice".to_string()],
        restore_on_refusal: true,
    }));
    assert_eq!(
        h.app.editor.content(),
        "keep draft",
        "a stale submit ack must not touch the composer"
    );
    assert!(
        !h.render().contains("stale notice"),
        "a stale submit ack must not emit notices"
    );

    h.app.on_turn_msg(TurnMsg::LaunchAck(SessionLaunchAck {
        generation: generation + 1,
        result: Err(hrdr_agent::SessionError::Unknown),
    }));
    assert!(
        !h.render().contains("no agent to run this turn on"),
        "a stale launch ack must be dropped"
    );

    h.app.on_turn_msg(TurnMsg::LaunchAck(SessionLaunchAck {
        generation,
        result: Ok(None),
    }));
    assert!(
        !h.render().contains("no agent to run this turn on"),
        "a busy refusal is not a missing-agent error"
    );

    h.app.on_turn_msg(TurnMsg::LaunchAck(SessionLaunchAck {
        generation,
        result: Err(hrdr_agent::SessionError::Unknown),
    }));
    assert!(
        h.render().contains("no agent to run this turn on"),
        "a missing agent still reports the no-agent error"
    );
}

#[tokio::test]
async fn interactive_ask_is_answered_through_the_session_handle() {
    let mut h = Harness::new(vec![
        ask_call("Ship it?", &["Yes", "No"]),
        MockReply::Text("Then ship.".to_string()),
    ])
    .await;
    h.type_str("go");
    h.press(KeyCode::Enter);
    h.await_ask().await;

    let session = h.app.main_session.as_ref().expect("session attached");
    let pending = session.handle().snapshot().pending_asks;
    assert_eq!(pending.len(), 1);
    let ask_id = pending[0].id;
    assert_eq!(pending[0].question, "Ship it?");
    assert_eq!(
        pending[0].options,
        vec!["Yes".to_string(), "No".to_string()]
    );
    assert_eq!(
        h.app.ask.as_ref().map(|ask| ask.ask_id),
        Some(ask_id),
        "the modal names the host ask"
    );

    h.press(KeyCode::Char('2'));
    h.pump().await;

    let answered = h.await_body("the user answered question#").await;
    assert!(
        answered.contains("they chose option 2 of 2: \\\"No\\\""),
        "the answer reached the model through the host:\n{answered}"
    );
    assert!(h.render().contains("Then ship."));
    let snapshot = h
        .app
        .main_session
        .as_ref()
        .expect("session attached")
        .handle()
        .snapshot();
    assert!(snapshot.pending_asks.is_empty());
    let events = host_events(&h).await;
    assert!(
        events.iter().any(|event| matches!(
            event.body,
            hrdr_agent::SessionEventBody::Ask { ref ask } if ask.id == ask_id
        )),
        "the ask was broadcast on the host: {events:?}"
    );
    assert!(
        events.iter().any(|event| matches!(
            event.body,
            hrdr_agent::SessionEventBody::AskClosed { id } if id == ask_id
        )),
        "the answer closed the host ask: {events:?}"
    );
}
