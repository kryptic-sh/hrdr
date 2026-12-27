//! A failed turn is started again on the history as it stands: when, how often,
//! and what stops it.

use std::time::{Duration, Instant};

use super::*;

const MINUTE: Duration = Duration::from_secs(60);

/// A refused request: this HTTP status, with a short body.
fn refused(status: u16) -> MockReply {
    MockReply::Error {
        status,
        body: r#"{"error":"refused"}"#.to_string(),
    }
}

/// Drive the turn to its end, its `Done` handled.
async fn settle(h: &mut Harness) {
    tokio::time::timeout(Duration::from_secs(20), async {
        while h.app.turn_handle.is_some() || h.app.running() {
            let msg = h.rx.recv().await.expect("turn channel closed");
            h.app.on_turn_msg(msg);
        }
    })
    .await
    .expect("the turn ends and its Done message is handled");
}

/// A harness whose first turn, on "hello there", got these replies.
async fn after_first_turn(replies: Vec<MockReply>) -> Harness {
    let mut h = Harness::new(replies).await;
    h.render();
    h.type_str("hello there");
    h.press(KeyCode::Enter);
    settle(&mut h).await;
    h
}

/// Assert that the next try is due `pause` after the turn that just ended.
fn due_after(h: &Harness, pause: Duration) -> Instant {
    let due = h.app.turn_retry_deadline().expect("a try is due");
    let left = due - Instant::now();
    assert!(
        left <= pause && left + MINUTE > pause,
        "due in {left:?}, not {pause:?}"
    );
    due
}

fn failed_turn(h: &Harness) -> Option<&hrdr_agent::FailedTurn> {
    h.app.state().failed_turn.as_ref()
}

/// The session's file.
fn saved(h: &Harness) -> serde_json::Value {
    let path = hrdr_app::session_file_path(
        &h.app.state().cwd,
        h.app.state().id.as_deref().expect("saved"),
    );
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// A finished one-shot watch whose report nobody has read.
fn land_report(h: &mut Harness, id: u64, report: &str) {
    push_background_command(h, id, "shell: watch", "");
    let mut tasks = h.app.background_tasks.lock().unwrap();
    let task = tasks.last_mut().unwrap();
    task.done = true;
    task.result = Some(report.to_string());
}

fn count(body: &str, needle: &str) -> usize {
    body.matches(needle).count()
}

fn says(h: &Harness, text: &str) -> bool {
    h.app
        .transcript()
        .iter()
        .any(|e| matches!(&e.kind, EntryKind::System(line) if line.contains(text)))
}

#[tokio::test]
async fn a_turn_a_provider_failed_is_tried_with_growing_pauses_until_it_succeeds() {
    let _data_home = isolated_data_home();
    let mut h = after_first_turn(vec![
        refused(402),
        refused(402),
        refused(402),
        MockReply::Text("back again".to_string()),
    ])
    .await;

    for (attempts, pause) in [(1, 5 * MINUTE), (2, 10 * MINUTE), (3, 20 * MINUTE)] {
        let due = due_after(&h, pause);
        assert_eq!(
            h.app.next_event_wake(None),
            Some(due),
            "the loop wakes for it"
        );
        let failed = failed_turn(&h).expect("the failure is recorded").clone();
        assert_eq!(failed.attempts, attempts);
        assert!(failed.error.contains("402"), "{}", failed.error);
        assert_eq!(
            failed.next_try_at_ms,
            Some(failed.failed_at_ms + pause.as_millis() as u64)
        );
        let screen = h.render();
        assert!(
            screen.contains("Turn failed · next try ") && screen.contains("Esc twice stops it"),
            "{screen}"
        );

        h.app.maybe_retry_turn_at(due - Duration::from_secs(1));
        assert!(!h.app.running(), "not before it is due");
        h.app.maybe_retry_turn_at(due);
        assert!(h.app.running());
        assert_eq!(
            h.app.next_event_wake(None),
            None,
            "nothing due while it runs"
        );
        assert_eq!(failed_turn(&h).unwrap().next_try_at_ms, None);
        settle(&mut h).await;
    }

    let bodies = h._mock.bodies();
    assert_eq!(bodies.len(), 4);
    for body in &bodies {
        assert_eq!(count(body, "hello there"), 1, "said once: {body}");
    }
    assert_eq!(failed_turn(&h), None);
    assert_eq!(h.app.turn_retry_deadline(), None);
    assert!(!h.render().contains("Turn failed"));
    assert_eq!(user_entries(&h), ["hello there"]);
}

/// The file is what a watcher outside reads.
#[tokio::test]
async fn the_session_file_has_the_failure_until_the_session_exits() {
    let _data_home = isolated_data_home();
    let mut h = after_first_turn(vec![refused(402)]).await;
    h.save_drain().await;
    let file = saved(&h);
    assert_eq!(
        file["failed_turn"]["attempts"], 1,
        "{}",
        file["failed_turn"]
    );
    assert!(file["failed_turn"]["next_try_at_ms"].is_u64());
    assert!(file.get("turn_in_progress").is_none());

    h.press(KeyCode::Esc);
    h.press(KeyCode::Esc);
    h.save_drain().await;
    let file = saved(&h);
    assert_eq!(file["failed_turn"]["attempts"], 1, "it still failed");
    assert!(
        file["failed_turn"].get("next_try_at_ms").is_none(),
        "but nothing tries it: {}",
        file["failed_turn"]
    );

    h.app.save_on_graceful_exit().await.unwrap();
    assert!(saved(&h).get("failed_turn").is_none());
}

/// Neither is delivered again: each is in the history, and only the turn is new.
#[tokio::test]
async fn a_report_and_a_peer_message_are_answered_by_the_retry_and_said_once() {
    let _data_home = isolated_data_home();
    let mut h = after_first_turn(vec![
        MockReply::Text("hi".to_string()),
        refused(402),
        MockReply::Text("read it".to_string()),
        refused(402),
        MockReply::Text("read that too".to_string()),
    ])
    .await;

    land_report(&mut h, 7, "the build is green");
    h.app.maybe_deliver_background();
    settle(&mut h).await;
    let due = due_after(&h, 5 * MINUTE);
    h.app.maybe_deliver_background();
    assert!(!h.app.running(), "nothing is owed, so no event would come");
    h.app.maybe_retry_turn_at(due);
    settle(&mut h).await;
    let bodies = h._mock.bodies();
    assert_eq!(count(bodies.last().unwrap(), "the build is green"), 1);

    h.app.mailbox.send(hrdr_agent::Envelope::sibling_peer(
        hrdr_agent::PeerMessage {
            sender: hrdr_agent::PeerIdentity {
                session_id: "peer".to_string(),
                session_name: "peer".to_string(),
                agent: "main".to_string(),
                cwd: "/peer".to_string(),
                machine: None,
                fingerprint: None,
                harness: None,
            },
            body: "please review".to_string(),
            content_type: hrdr_agent::messaging::DEFAULT_CONTENT_TYPE.to_string(),
            attachments: Vec::new(),
        },
    ));
    h.app.maybe_deliver_peer();
    settle(&mut h).await;
    let due = due_after(&h, 5 * MINUTE);
    h.app.maybe_retry_turn_at(due);
    settle(&mut h).await;
    let bodies = h._mock.bodies();
    assert_eq!(bodies.len(), 5);
    assert_eq!(count(bodies.last().unwrap(), "please review"), 1);
    assert_eq!(failed_turn(&h), None);
}

#[tokio::test]
async fn a_retry_after_a_tool_round_does_not_run_the_tool_again() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    let mut h = after_first_turn(vec![
        MockReply::ToolCall {
            name: "shell".to_string(),
            args: r#"{"command":"echo ran >> tool-runs"}"#.to_string(),
        },
        refused(402),
        MockReply::Text("done".to_string()),
    ])
    .await;
    let due = due_after(&h, 5 * MINUTE);
    h.app.maybe_retry_turn_at(due);
    settle(&mut h).await;

    let runs = std::fs::read_to_string(h._tmp.path().join("tool-runs")).unwrap();
    assert_eq!(runs.lines().count(), 1);
    let bodies = h._mock.bodies();
    assert_eq!(bodies.len(), 3);
    assert_eq!(count(&bodies[2], r#""role":"tool""#), 1, "{}", bodies[2]);
}

/// The provider was back in between, so its next failure is a new outage.
#[tokio::test]
async fn a_retry_that_got_an_answer_before_it_failed_starts_the_pauses_again() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    let mut h = after_first_turn(vec![
        refused(402),
        refused(402),
        MockReply::ToolCall {
            name: "shell".to_string(),
            args: r#"{"command":"echo ran"}"#.to_string(),
        },
        refused(402),
    ])
    .await;
    let due = due_after(&h, 5 * MINUTE);
    h.app.maybe_retry_turn_at(due);
    settle(&mut h).await;
    let due = due_after(&h, 10 * MINUTE);
    h.app.maybe_retry_turn_at(due);
    settle(&mut h).await;
    assert_eq!(h._mock.bodies().len(), 4);
    due_after(&h, 5 * MINUTE);
    assert_eq!(failed_turn(&h).unwrap().attempts, 3, "three failed turns");
}

#[tokio::test]
async fn a_refused_request_and_a_refused_key_are_recorded_but_not_on_the_timer() {
    let _data_home = isolated_data_home();
    for (status, screen) in [(400, None), (401, Some("/login or /model tries it again"))] {
        let mut h = after_first_turn(vec![refused(status)]).await;
        assert_eq!(h.app.turn_retry_deadline(), None, "{status}");
        let failed = failed_turn(&h).expect("recorded").clone();
        assert_eq!((failed.attempts, failed.next_try_at_ms), (1, None));
        let painted = h.render();
        match screen {
            Some(text) => assert!(painted.contains(text), "{painted}"),
            None => assert!(!painted.contains("Turn failed ·"), "{painted}"),
        }
    }
}

/// An event starts its turn at once, as always. When that fails too, the pause goes
/// on from where it was.
#[tokio::test]
async fn an_event_during_the_pause_starts_a_turn_and_keeps_the_count() {
    let _data_home = isolated_data_home();
    let mut h = after_first_turn(vec![
        refused(402),
        refused(402),
        MockReply::Text("both read".to_string()),
    ])
    .await;
    due_after(&h, 5 * MINUTE);
    land_report(&mut h, 7, "disk is full");
    h.app.maybe_deliver_background();
    assert!(h.app.running());
    settle(&mut h).await;
    assert_eq!(failed_turn(&h).unwrap().attempts, 2);
    let due = due_after(&h, 10 * MINUTE);
    h.app.maybe_retry_turn_at(due);
    settle(&mut h).await;
    let last = h._mock.bodies().pop().unwrap();
    assert_eq!(count(&last, "hello there"), 1);
    assert_eq!(count(&last, "disk is full"), 1);
}

#[tokio::test]
async fn esc_twice_stops_it_and_a_draft_does_not() {
    let _data_home = isolated_data_home();
    let mut h = after_first_turn(vec![refused(402), refused(402)]).await;
    h.type_str("a draft");
    due_after(&h, 5 * MINUTE);
    h.press(KeyCode::Esc);
    assert!(h.app.turn_retry_armed(), "one press only arms");
    assert!(
        h.render()
            .contains("Press Esc again to stop trying the failed turn")
    );
    h.press(KeyCode::Esc);
    assert!(!h.app.turn_retry_armed());
    assert!(says(&h, "The failed turn is not tried again."));
    assert!(!h.render().contains("Turn failed ·"));
    assert_eq!(failed_turn(&h).unwrap().next_try_at_ms, None);
    assert_eq!(h.app.editor.content().trim(), "a draft");
}

/// A turn that only waits for a key is let go of too, so that a later switch does not
/// start what the user stopped.
#[tokio::test]
async fn a_stop_holds_for_a_turn_that_is_not_on_the_timer() {
    let _data_home = isolated_data_home();
    let mut h = after_first_turn(vec![refused(401)]).await;
    h.press(KeyCode::Esc);
    h.press(KeyCode::Esc);
    assert!(says(&h, "The failed turn is not tried again."));
    assert!(!h.render().contains("Turn failed ·"));
    finish_switch(&mut h, hrdr_app::PaneId::MAIN, true);
    h.app.start_due_turns(Instant::now());
    assert!(!h.app.running());
    assert!(failed_turn(&h).is_some(), "it still failed");
}

#[tokio::test]
async fn ctrl_c_stops_it_on_an_empty_input_only() {
    let _data_home = isolated_data_home();
    let mut h = after_first_turn(vec![refused(402)]).await;
    h.type_str("a draft");
    h.ctrl('c');
    assert!(h.app.turn_retry_armed(), "that cleared the draft");
    h.ctrl('c');
    assert!(!h.app.turn_retry_armed());
    assert!(!h.app.quit_armed, "and did not ask to quit");
}

/// In vim, Esc first leaves Insert mode, as it does while a turn runs.
#[tokio::test]
async fn leaving_vim_insert_mode_does_not_stop_it() {
    let _data_home = isolated_data_home();
    let mut h = Harness::build_with_ui(
        vec![refused(402)],
        50,
        hrdr_tools::SandboxMode::None,
        false,
        |_| {},
        |ui| ui.vim_mode = true,
    )
    .await;
    h.app.submit_input("hello there".to_string());
    settle(&mut h).await;
    h.press(KeyCode::Char('i'));
    h.press(KeyCode::Esc);
    assert!(!h.app.cancel_armed, "that Esc belongs to vim");
    h.press(KeyCode::Esc);
    assert!(h.app.turn_retry_armed(), "the first press in Normal mode");
    h.press(KeyCode::Esc);
    assert!(!h.app.turn_retry_armed());
}

#[tokio::test]
async fn a_message_from_the_user_counts_anew() {
    let _data_home = isolated_data_home();
    let mut h = after_first_turn(vec![refused(402), refused(402), refused(402)]).await;
    let due = due_after(&h, 5 * MINUTE);
    h.app.maybe_retry_turn_at(due);
    settle(&mut h).await;
    due_after(&h, 10 * MINUTE);
    h.type_str("try now");
    h.press(KeyCode::Enter);
    settle(&mut h).await;
    due_after(&h, 5 * MINUTE);
    assert_eq!(failed_turn(&h).unwrap().attempts, 1);
}

/// `/goal` and `/init` are the user speaking as well.
#[tokio::test]
async fn a_goal_and_an_init_count_anew() {
    let _data_home = isolated_data_home();
    for command in ["/goal ship it", "/init"] {
        let mut h = after_first_turn(vec![refused(402), refused(402)]).await;
        h.type_str(command);
        h.press(KeyCode::Enter);
        assert!(h.app.running(), "{command}");
        settle(&mut h).await;
        due_after(&h, 5 * MINUTE);
        assert_eq!(failed_turn(&h).unwrap().attempts, 1, "{command}");
    }
}

/// A cancelled turn never reaches `Done`, which would have settled the count.
#[tokio::test]
async fn cancelling_a_running_retry_ends_the_retries() {
    let _data_home = isolated_data_home();
    let mut h = after_first_turn(vec![refused(402)]).await;
    let due = due_after(&h, 5 * MINUTE);
    h.app.maybe_retry_turn_at(due);
    assert!(h.app.running());
    h.press(KeyCode::Esc);
    h.press(KeyCode::Esc);
    assert!(!h.app.running());
    h.app.reap_cancelled_turn().await;
    while let Ok(msg) = h.rx.try_recv() {
        h.app.on_turn_msg(msg);
    }
    assert_eq!(h.app.turn_retry_deadline(), None);
    assert!(!h.app.waits_for_provider());
}

/// The turn that failed is not in the conversation that was resumed.
#[tokio::test]
async fn a_resumed_session_does_not_inherit_the_retry() {
    let _data_home = isolated_data_home();
    let mut h = after_first_turn(vec![refused(402)]).await;
    let resumed = hrdr_app::SessionState {
        messages: vec![hrdr_agent::Message::user("another question")],
        ..Default::default()
    };
    h.app
        .adopt_state_inner(resumed, Some("other".to_string()), false, None);
    assert!(!h.app.turn_retry_armed());
    assert!(!h.app.waits_for_provider());
    assert_eq!(failed_turn(&h), None);
}

#[tokio::test]
async fn a_new_session_has_no_failed_turn() {
    let _data_home = isolated_data_home();
    let mut h = after_first_turn(vec![refused(402)]).await;
    h.save_drain().await;
    let left = hrdr_app::session_file_path(
        &h.app.state().cwd,
        h.app.state().id.as_deref().expect("saved"),
    );
    h.submit("/new").await;
    assert_eq!(h.app.turn_retry_deadline(), None);
    assert_eq!(failed_turn(&h), None);
    h.save_drain().await;
    let file: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(left).unwrap()).unwrap();
    assert_eq!(file["failed_turn"]["attempts"], 1);
    assert!(
        file["failed_turn"].get("next_try_at_ms").is_none(),
        "nobody tries a turn of the session that was left"
    );
}

/// The save that takes the next try out of the file waits for the one being written,
/// and by then the session has been left.
#[tokio::test]
async fn a_new_session_during_a_save_leaves_no_next_try_in_the_old_file() {
    let _data_home = isolated_data_home();
    let mut h = after_first_turn(vec![refused(402)]).await;
    h.save_drain().await;
    let id = h.app.state().id.clone().expect("saved");
    let cwd = h.app.state().cwd.clone();
    let left = hrdr_app::session_file_path(&cwd, &id);
    h.app.enqueue_save();
    assert!(h.app.save_in_flight);

    h.app.clear_all();
    assert!(
        matches!(
            hrdr_app::Session::open_path(&left, false),
            Err(hrdr_app::OpenError::Busy { .. })
        ),
        "nobody else opens it before that save is written"
    );
    h.app.await_saves().await.expect("both saves land");
    let file: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&left).unwrap()).unwrap();
    assert_eq!(file["failed_turn"]["attempts"], 1);
    assert!(
        file["failed_turn"].get("next_try_at_ms").is_none(),
        "{}",
        file["failed_turn"]
    );
    assert!(h.app.state().id.is_none(), "the new session has no file");
    assert!(
        hrdr_app::Session::open_path(&left, false).is_ok(),
        "and is free again"
    );
}

/// Our own lock is no other window.
#[tokio::test]
async fn resuming_the_session_just_left_says_that_it_is_still_being_saved() {
    let _data_home = isolated_data_home();
    let mut h = after_first_turn(vec![refused(402)]).await;
    h.save_drain().await;
    let id = h.app.state().id.clone().expect("saved");
    let path = hrdr_app::session_file_path(&h.app.state().cwd, &id);
    h.app.enqueue_save();
    h.app.clear_all();
    h.app.resume_locked_path(id.clone(), &path);
    let said = h.app.toasts.last_body().unwrap_or_default();
    assert!(said.contains("is still being saved"), "{said}");
    assert!(h.app.pending_fork.is_none(), "no copy is offered");

    h.app.await_saves().await.expect("both saves land");
    h.app.resume_locked_path(id.clone(), &path);
    assert_eq!(h.app.state().id, Some(id));
}

/// What a switch reports, without the network a real one may need.
fn finish_switch(h: &mut Harness, pane: hrdr_app::PaneId, succeeded: bool) {
    h.app.on_turn_msg(TurnMsg::SwitchComplete(
        pane,
        0,
        hrdr_app::SwitchCompletion {
            succeeded,
            ..Default::default()
        },
    ));
}

#[tokio::test]
async fn a_switch_tries_once_at_once_and_a_refused_one_changes_nothing() {
    let _data_home = isolated_data_home();
    for status in [401, 402] {
        let mut h = after_first_turn(vec![
            refused(status),
            refused(402),
            MockReply::Text("hi".to_string()),
        ])
        .await;
        let before = h.app.turn_retry_deadline();
        finish_switch(&mut h, hrdr_app::PaneId::MAIN, false);
        assert_eq!(h.app.turn_retry_deadline(), before, "refused: {status}");
        finish_switch(&mut h, hrdr_app::PaneId(9), true);
        assert_eq!(h.app.turn_retry_deadline(), before, "another agent's");

        finish_switch(&mut h, hrdr_app::PaneId::MAIN, true);
        h.app.maybe_retry_turn_at(Instant::now());
        assert!(h.app.running(), "tried at once: {status}");
        settle(&mut h).await;
        due_after(&h, 5 * MINUTE);
        assert_eq!(failed_turn(&h).unwrap().attempts, 1, "counted anew");
    }
    // Nothing failed, nothing to try.
    let mut h = after_first_turn(vec![MockReply::Text("hi".to_string())]).await;
    finish_switch(&mut h, hrdr_app::PaneId::MAIN, true);
    h.app.maybe_retry_turn_at(Instant::now());
    assert!(!h.app.running());
}

/// A new key for the same provider and model is a switch like any other.
#[tokio::test]
async fn a_login_tries_the_turn_a_refused_key_failed() {
    let _data_home = isolated_data_home();
    let mut h = Harness::build_with(
        vec![refused(401), MockReply::Text("welcome".to_string())],
        50,
        hrdr_tools::SandboxMode::None,
        false,
        |cfg| {
            cfg.providers.insert(
                "mock".to_string(),
                hrdr_agent::ProviderConfig {
                    base_url: cfg.base_url.clone(),
                    model: Some("test-model".to_string()),
                    ..Default::default()
                },
            );
            cfg.model = "mock://test-model".parse().unwrap();
        },
    )
    .await;
    h.render();
    h.type_str("hello there");
    h.press(KeyCode::Enter);
    settle(&mut h).await;
    assert!(failed_turn(&h).is_some());

    h.app.login_modal = Some(LoginModal::Key {
        name: "mock".to_string(),
        label: "Mock".to_string(),
        warning: String::new(),
        input: String::new(),
    });
    h.type_str("sk-new");
    h.press(KeyCode::Enter);
    h.settle_switch().await;
    h.app.maybe_retry_turn_at(Instant::now());
    assert!(h.app.running());
    settle(&mut h).await;
    assert_eq!(failed_turn(&h), None);
    assert_eq!(h._mock.bodies().len(), 2);
}

/// After a tool round an ACP agent would be sent nothing, and the empty turn would
/// pass for a success.
#[tokio::test]
async fn a_switch_to_an_acp_agent_tries_only_what_it_can_be_sent() {
    let _data_home = isolated_data_home();
    for (last, tried) in [
        (hrdr_agent::Message::user("hello there"), true),
        (hrdr_agent::Message::assistant("a tool round"), false),
    ] {
        let mut h = Harness::build_with(vec![], 50, hrdr_tools::SandboxMode::None, false, |cfg| {
            cfg.model = "claude-acp://opus".parse().expect("a model ref")
        })
        .await;
        h.app
            .agent
            .try_lock()
            .expect("idle")
            .set_messages(vec![last]);
        h.app.reserve_session_id("hello there");
        h.app
            .note_turn_failed("402", hrdr_agent::TurnFailure::Provider);
        h.app.enqueue_save();
        h.save_drain().await;
        assert!(saved(&h)["failed_turn"]["next_try_at_ms"].is_u64());

        finish_switch(&mut h, hrdr_app::PaneId::MAIN, true);
        assert_eq!(h.app.turn_retry_armed(), tried);
        let failed = failed_turn(&h).expect("nothing was answered yet");
        assert_eq!(failed.next_try_at_ms, None);
        if !tried {
            // Where it is tried, the turn that starts saves.
            h.save_drain().await;
            let file = saved(&h);
            assert_eq!(file["failed_turn"]["attempts"], 1);
            assert!(
                file["failed_turn"].get("next_try_at_ms").is_none(),
                "the file promises no try: {}",
                file["failed_turn"]
            );
        }
    }
}

/// What the run loop does on each pass, and when it wakes for the next one.
#[tokio::test]
async fn the_run_loop_wakes_for_the_retry_and_starts_it() {
    let _data_home = isolated_data_home();
    let mut h = after_first_turn(vec![refused(402), MockReply::Text("back".to_string())]).await;
    let due = due_after(&h, 5 * MINUTE);
    h.app.start_due_turns(Instant::now());
    assert!(!h.app.running());
    assert_eq!(h.app.next_event_wake(None), Some(due));
    h.app.start_due_turns(due);
    assert!(h.app.running());
    settle(&mut h).await;
    assert_eq!(failed_turn(&h), None);
}

/// A time that has passed would wake the loop again at once, for as long as the
/// retry cannot start.
#[tokio::test]
async fn a_due_retry_that_cannot_start_does_not_wake_the_loop() {
    let _data_home = isolated_data_home();
    let mut h = after_first_turn(vec![refused(402)]).await;
    let due = due_after(&h, 5 * MINUTE);
    let late = due + MINUTE;
    let assert_held = |h: &mut Harness, why: &str| {
        assert_eq!(h.app.next_event_wake(None), None, "{why}");
        h.app.maybe_retry_turn_at(late);
        assert!(!h.app.running(), "{why}");
        assert!(h.app.turn_retry_armed(), "kept for later: {why}");
    };

    h.app.set_flush_in_flight_for_test(true);
    assert_held(&mut h, "a flush");
    h.app.set_flush_in_flight_for_test(false);

    h.app.held_startup_input = Some("waiting".to_string());
    assert_held(&mut h, "a held message");
    h.app.held_startup_input = None;

    h.app.adoption_switch = Some(1);
    assert_held(&mut h, "a session's own switch");
    h.app.adoption_switch = None;

    h.app
        .switches_in_flight
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    assert_held(&mut h, "a switch");
    h.app
        .switches_in_flight
        .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);

    // It opens the next turn itself.
    h.app
        .mailbox
        .send(hrdr_agent::Envelope::user(hrdr_agent::Steer::plain("wait")));
    assert_held(&mut h, "a queued message");
    assert!(h.app.mailbox.try_recv().is_some());

    h.app.should_quit = true;
    assert_held(&mut h, "quitting");
    h.app.should_quit = false;

    assert_eq!(h.app.next_event_wake(None), Some(due));
    h.app.maybe_retry_turn_at(late);
    assert!(h.app.running());
}

/// A `/compact` typed while the turn runs comes first, and the retry waits for it.
#[tokio::test]
async fn a_queued_compact_runs_before_the_retry() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![
        refused(402),
        MockReply::Text("a summary".to_string()),
        MockReply::Text("hi".to_string()),
    ])
    .await;
    h.render();
    h.type_str("hello there");
    h.press(KeyCode::Enter);
    h.type_str("/compact");
    h.press(KeyCode::Enter);
    assert_eq!(h.app.queued_commands(), 1);
    h.wait_for("the failed turn", |msg| matches!(msg, TurnMsg::Done(_)))
        .await;
    assert!(h.app.turn_handle_is_compaction(), "the /compact runs");
    assert!(h.app.turn_retry_armed());
    assert_eq!(
        h.app.turn_retry_deadline(),
        None,
        "and holds the retry back"
    );
    h.wait_for("the compaction", |msg| {
        matches!(msg, TurnMsg::Compacted { .. })
    })
    .await;
    due_after(&h, 5 * MINUTE);
}

/// An answer to a compaction is an answer as well, whatever became of it, but only
/// for the agent that got it.
#[tokio::test]
async fn a_compaction_the_model_answered_ends_the_outage() {
    let _data_home = isolated_data_home();
    for (pane, answered, pause) in [
        (hrdr_app::PaneId::MAIN, true, 5 * MINUTE),
        (hrdr_app::PaneId::MAIN, false, 10 * MINUTE),
        (hrdr_app::PaneId(9), true, 10 * MINUTE),
    ] {
        let mut h = after_first_turn(vec![refused(402), refused(402)]).await;
        let due = due_after(&h, 5 * MINUTE);
        h.app.on_turn_msg(TurnMsg::Compacted {
            agent_generation: h.app.agent_generation,
            pane,
            generation: h.app.registry.turn_generation(pane.key()),
            answered,
            result: Err("the summary was cut off".to_string()),
        });
        assert_eq!(h.app.turn_retry_deadline(), Some(due), "still due then");
        h.app.maybe_retry_turn_at(due);
        settle(&mut h).await;
        due_after(&h, pause);
    }
}

/// The compaction itself says whether it was answered.
#[tokio::test]
async fn a_real_compaction_reports_its_answer() {
    let _data_home = isolated_data_home();
    for (reply, expected) in [
        (MockReply::Text("a summary".to_string()), true),
        (refused(402), false),
    ] {
        let mut h = Harness::new(vec![reply]).await;
        {
            let mut agent = h.app.agent.lock().await;
            for i in 0..3 {
                agent.push_user_note(format!("{} turn {i}", "x".repeat(120_000)));
            }
        }
        assert!(h.app.spawn_compaction_for(hrdr_app::PaneId::MAIN, None));
        let TurnMsg::Compacted { answered, .. } = next_compaction_end(&mut h).await else {
            unreachable!("waited for it");
        };
        assert_eq!(h._mock.bodies().len(), 1, "it asked");
        assert_eq!(answered, expected);
    }
}

/// Handle messages up to the end of a compaction, which is returned unhandled.
async fn next_compaction_end(h: &mut Harness) -> TurnMsg {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            match h.rx.recv().await.expect("turn channel closed") {
                end @ (TurnMsg::Compacted { .. } | TurnMsg::CacheExpiryCompacted { .. }) => {
                    return end;
                }
                msg => h.app.on_turn_msg(msg),
            }
        }
    })
    .await
    .expect("the compaction ends")
}

/// Its end can be on its way when the user cancels it and sends a message.
#[tokio::test]
async fn a_late_end_of_a_cancelled_compaction_does_not_end_the_turn_that_followed() {
    let _data_home = isolated_data_home();
    for cache_expiry in [false, true] {
        let mut h = after_first_turn(vec![
            MockReply::Text("hi".to_string()),
            MockReply::Text("second answer".to_string()),
        ])
        .await;
        h.type_str("/compact");
        h.press(KeyCode::Enter);
        let mut end = next_compaction_end(&mut h).await;
        if cache_expiry {
            let TurnMsg::Compacted { generation, .. } = end else {
                unreachable!("a /compact")
            };
            end = TurnMsg::CacheExpiryCompacted {
                generation,
                report: None,
            };
        }
        h.press(KeyCode::Esc);
        h.press(KeyCode::Esc);
        assert!(!h.app.running(), "cancelled");
        h.type_str("second question");
        h.press(KeyCode::Enter);
        // Once it has taken its message, nothing is queued that could start another.
        while !h.app.pending().is_empty() {
            tokio::task::yield_now().await;
        }
        let second = h.app.registry.turn_generation(hrdr_agent::MAIN_KEY);

        let said = h.app.transcript().len();
        h.app.on_turn_msg(end);
        assert_eq!(h.app.transcript().len(), said, "it says nothing");
        assert!(h.app.running(), "the turn still runs");
        assert_eq!(
            h.app.registry.turn_generation(hrdr_agent::MAIN_KEY),
            second,
            "and no other replaced it"
        );
        assert!(h.app.turn_handle.is_some(), "and can still be cancelled");
        settle(&mut h).await;
        assert_eq!(user_entries(&h), ["hello there", "second question"]);
    }
}

/// A sub-agent's compaction leaves the session's agent idle, so a turn can take the
/// one slot there is. The compaction ends on its own pane then.
#[tokio::test]
async fn the_end_of_a_sub_agents_compaction_leaves_the_sessions_turn_alone() {
    let _data_home = isolated_data_home();
    const SUB: hrdr_app::PaneId = hrdr_app::PaneId(7);
    let mut h = Harness::new(vec![MockReply::Text("hi".to_string())]).await;
    h.app
        .registry
        .register(subagent_entry(SUB.key(), "parent-sub".to_string(), false));
    h.app.sync_panes();
    assert!(h.app.spawn_compaction_for(SUB, None));
    let end = next_compaction_end(&mut h).await;
    h.type_str("hello there");
    h.press(KeyCode::Enter);
    assert!(h.app.running());

    h.app.on_turn_msg(end);
    assert!(!h.app.registry.is_running(SUB.key()), "its own clock stops");
    assert!(h.app.turn_handle.is_some(), "the turn keeps its handle");
    settle(&mut h).await;
}

/// A sub-agent whose compaction has ended, with that end not handled yet. A message
/// for the session's agent waits behind it.
async fn sub_agents_compaction_with_its_end_unhandled(
    sub: hrdr_app::PaneId,
    restored: bool,
) -> (Harness, TurnMsg) {
    let mut h = Harness::new(vec![MockReply::Text("read it".to_string())]).await;
    let mut entry = subagent_entry(sub.key(), "explorer".to_string(), false);
    if restored {
        entry.restored = Some(Arc::new(hrdr_agent::RestoredRun {
            record: hrdr_agent::PersistedSubagentRun {
                spawn_bg_id: 11,
                label: "explorer".to_string(),
                transcript_dir: h._tmp.path().join("left"),
                transcript_stem: "000-explore".to_string(),
                snapshot: None,
                model: h.app.state().model.clone(),
                base_url: h.app.state().base_url.clone(),
                cwd: h._tmp.path().to_path_buf(),
                read_only: true,
                allowed_tools: None,
                sandbox: hrdr_tools::SandboxMode::Read,
                builtin_prisoner: Some(false),
                unix_style_paths: true,
                finished_at: None,
            },
            history: Vec::new(),
            rebuild_error: None,
        }));
    }
    h.app.registry.register(entry);
    h.app.sync_panes();
    assert!(h.app.spawn_compaction_for(sub, None));
    let end = next_compaction_end(&mut h).await;
    (h, end)
}

/// Handle `end`: the slot is free, and the report that waited for it starts a turn.
async fn assert_the_slot_is_freed(h: &mut Harness, end: TurnMsg) {
    land_report(h, 41, "the build is green");
    h.app.maybe_deliver_background();
    assert!(!h.app.running(), "the compaction holds the slot");
    h.app.on_turn_msg(end);
    assert!(h.app.turn_handle.is_none() && !h.app.turn_handle_is_compaction());
    h.app.maybe_deliver_background();
    assert!(h.app.running(), "the report starts its turn");
    settle(h).await;
    let bodies = h._mock.bodies();
    assert_eq!(count(bodies.last().unwrap(), "the build is green"), 1);
}

/// A retained sub-agent takes a steer as a turn of its own, begun while the
/// compaction still has its agent.
#[tokio::test]
async fn a_compaction_whose_sub_agent_was_woken_meanwhile_frees_the_slot() {
    let _data_home = isolated_data_home();
    const SUB: hrdr_app::PaneId = hrdr_app::PaneId(7);
    let (mut h, mut end) = sub_agents_compaction_with_its_end_unhandled(SUB, false).await;
    let TurnMsg::Compacted { result, .. } = &mut end else {
        panic!("the end of a compaction");
    };
    *result = Ok(hrdr_agent::CompactionReport {
        reason: hrdr_agent::CompactionReason::UserRequested,
        before: 10,
        after: 3,
        context_after: 4242,
        prompt_tokens: 0,
        cached_prompt_tokens: None,
        output_tokens: 0,
        cost_usd: None,
        stage: hrdr_agent::ShrinkStage::Full,
        attempts: 1,
    });
    let registry = h.app.registry.clone();
    registry.begin_turn(SUB.key());
    registry.update(SUB.key(), |entry| entry.usage.set_last(Some((100, 5))));
    assert_the_slot_is_freed(&mut h, end).await;
    assert!(registry.is_running(SUB.key()), "its new turn runs on");
    let mut reading = None;
    registry.update(SUB.key(), |entry| reading = entry.usage.last());
    assert_eq!(reading, Some((100, 5)), "the reading is of its new turn");
}

/// A message that waits behind the compaction starts with its end.
#[tokio::test]
async fn a_queued_message_starts_when_a_woken_sub_agents_compaction_ends() {
    let _data_home = isolated_data_home();
    const SUB: hrdr_app::PaneId = hrdr_app::PaneId(7);
    let (mut h, end) = sub_agents_compaction_with_its_end_unhandled(SUB, false).await;
    h.app.registry.begin_turn(SUB.key());
    h.app
        .mailbox
        .send(hrdr_agent::Envelope::user(hrdr_agent::Steer::plain(
            "look at the lathe",
        )));
    h.app.on_turn_msg(end);
    assert!(h.app.running(), "no other event has to come first");
    settle(&mut h).await;
    assert_eq!(
        count(h._mock.bodies().last().unwrap(), "look at the lathe"),
        1
    );
}

#[tokio::test]
async fn a_compaction_whose_sub_agent_a_resume_removed_frees_the_slot() {
    let _data_home = isolated_data_home();
    const SUB: hrdr_app::PaneId = hrdr_app::PaneId(7);
    let (mut h, end) = sub_agents_compaction_with_its_end_unhandled(SUB, true).await;
    let other = hrdr_app::SessionState {
        messages: vec![hrdr_agent::Message::user("another question")],
        model: h.app.state().model.clone(),
        base_url: h.app.state().base_url.clone(),
        ..Default::default()
    };
    h.app
        .apply_session("other".to_string(), hrdr_app::Session::new(other));
    assert_eq!(h.app.state().id.as_deref(), Some("other"), "not refused");
    assert_eq!(h.app.registry.turn_generation(SUB.key()), 0, "it is gone");
    assert_the_slot_is_freed(&mut h, end).await;
    assert!(
        !says(&h, "compact"),
        "the session that was resumed was not compacted"
    );
}

/// In the new registry the ids start over, so another sub-agent can have the pane
/// of the one that was compacted. A message that waited starts with the end.
#[tokio::test]
async fn a_compaction_of_a_replaced_agent_only_frees_the_slot() {
    let _data_home = isolated_data_home();
    const SUB: hrdr_app::PaneId = hrdr_app::PaneId(7);
    let (mut h, end) = sub_agents_compaction_with_its_end_unhandled(SUB, false).await;
    h.app
        .mailbox
        .send(hrdr_agent::Envelope::user(hrdr_agent::Steer::plain(
            "look at the lathe",
        )));
    h.app.force_jail_agent().expect("jailed");

    h.app
        .registry
        .register(subagent_entry(SUB.key(), "other".to_string(), false));
    h.app.registry.begin_turn(SUB.key());
    h.app.sync_panes();
    h.app.on_turn_msg(end);
    assert!(h.app.registry.is_running(SUB.key()), "its own turn runs on");
    assert!(!says(&h, "compact"), "nothing here was compacted");
    assert!(h.app.running(), "the message starts its turn");
    settle(&mut h).await;
    assert_eq!(
        count(h._mock.bodies().last().unwrap(), "look at the lathe"),
        1
    );
}

/// The answer to the prompt is refused while a turn runs.
#[tokio::test]
async fn a_due_try_waits_for_the_answer_to_a_jailed_resume() {
    let mut h = after_first_turn(vec![refused(402)]).await;
    let due = due_after(&h, 5 * MINUTE);
    h.app.pending_jailed_resume = Some(crate::app::PendingJailedResume::Fork {
        source_id: "jailed".to_string(),
        path: h._tmp.path().join("jailed.json"),
    });
    h.app.maybe_retry_turn_at(due);
    assert!(!h.app.running(), "the prompt is open");
    h.press(KeyCode::Esc);
    h.app.maybe_retry_turn_at(due);
    assert!(h.app.running(), "it is answered");
    settle(&mut h).await;
}

/// A harness whose first turn failed and whose `/compact` runs.
async fn compacting_after_a_failed_turn() -> Harness {
    let mut h =
        after_first_turn(vec![refused(402), MockReply::Text("a summary".to_string())]).await;
    h.type_str("/compact");
    h.press(KeyCode::Enter);
    assert!(h.app.turn_handle_is_compaction(), "the /compact runs");
    h
}

#[tokio::test]
async fn cancelling_a_compaction_leaves_the_retry_waiting() {
    let _data_home = isolated_data_home();
    let mut h = compacting_after_a_failed_turn().await;
    h.press(KeyCode::Esc);
    h.press(KeyCode::Esc);
    assert!(!h.app.running(), "the compaction is stopped");
    due_after(&h, 5 * MINUTE);
    assert!(failed_turn(&h).unwrap().next_try_at_ms.is_some());
    assert!(h.render().contains("Turn failed · next try "));

    h.press(KeyCode::Esc);
    h.press(KeyCode::Esc);
    assert!(!h.app.turn_retry_armed(), "the next stop is for the retry");
}

/// Assert that a try whose time has passed was put off, here and in the file, and
/// that nothing starts.
async fn assert_put_off(h: &mut Harness) {
    h.app.start_due_turns(Instant::now());
    assert!(!h.app.running(), "a stop starts nothing");
    due_after(h, 5 * MINUTE);
    let next = failed_turn(h).unwrap().next_try_at_ms.unwrap();
    let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_millis() as u64;
    assert!(
        next > now + 4 * 60_000 && next <= now + 5 * 60_000,
        "{next} is not 5 minutes after {now}"
    );
    h.save_drain().await;
    assert_eq!(saved(h)["failed_turn"]["next_try_at_ms"], next);
}

#[tokio::test]
async fn stopping_what_held_an_overdue_retry_does_not_start_it() {
    let _data_home = isolated_data_home();
    let mut h = compacting_after_a_failed_turn().await;
    h.app.pass_the_next_try_for_test();
    // The stopped pass lets go of the agent a moment later, so the save that a stop
    // makes of the conversation is skipped.
    let agent = h.app.agent.clone();
    let held = agent.try_lock().expect("the pass has not begun");
    h.press(KeyCode::Esc);
    h.press(KeyCode::Esc);
    drop(held);
    assert_put_off(&mut h).await;
}

/// One request from the hub stops all there is, and says so.
#[tokio::test]
async fn the_hubs_cancel_during_a_compaction_stops_the_retry_too() {
    let _data_home = isolated_data_home();
    let mut h = compacting_after_a_failed_turn().await;
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;
    let request = hub.send(hrdr_agent::hub::HubCommand::Cancel);
    let (ok, error) = pump_until_hub_ack(&mut h, &mut hub, &request).await;
    assert!(ok, "{error:?}");
    assert!(!h.app.turn_retry_armed());
    assert!(says(&h, "The failed turn is not tried again."));
}

/// Nobody asked for these, and each sends the history to a provider that failed.
#[tokio::test]
async fn hrdr_asks_the_model_nothing_on_its_own_while_the_provider_fails() {
    let _data_home = isolated_data_home();
    for status in [401, 402] {
        let mut h = Harness::build_with(
            vec![refused(status), MockReply::Text("hi".to_string())],
            50,
            hrdr_tools::SandboxMode::None,
            false,
            |cfg| cfg.idle_nudge_timeout_secs = Some(1),
        )
        .await;
        h.render();
        h.type_str("hello there");
        h.press(KeyCode::Enter);
        settle(&mut h).await;
        push_background_command(&mut h, 36, "shell: long build", "");
        *h.app.goal.lock().unwrap() = Some(hrdr_agent::Goal {
            content: "ship it".to_string(),
            status: hrdr_tools::GoalStatus::Pending,
        });
        {
            let mut agent = h.app.agent.lock().await;
            for i in 0..3 {
                agent.push_user_note(format!("{} turn {i}", "x".repeat(120_000)));
            }
            agent.set_context_window(Some(100_000));
            agent.set_cache_expiry_for_test(
                Some(Duration::from_secs(300)),
                Some(Instant::now() - Duration::from_secs(250)),
                None,
            );
        }
        let now = Instant::now();
        h.app.maybe_idle_nudge_at(now);
        h.app.maybe_idle_nudge_at(now + Duration::from_secs(3600));
        assert!(!h.app.running(), "no idle nudge: {status}");
        h.app.maybe_compact_expiring_cache();
        assert!(!h.app.running(), "no compaction: {status}");

        // Once the user took over, both are back.
        h.app.forget_failed_turns();
        h.app.maybe_idle_nudge_at(now);
        assert!(h.app.idle_nudge_deadline().is_some(), "{status}");
        h.app.maybe_compact_expiring_cache();
        assert!(h.app.running(), "{status}");
    }
}

/// An ACP agent keeps the conversation itself: sending the last message again could
/// say it twice. That holds when its answer reads like a provider's failure too.
#[tokio::test]
async fn an_acp_agents_failure_is_not_tried_again() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    let _data_home = isolated_data_home();
    let mut h = Harness::build_with(vec![], 50, hrdr_tools::SandboxMode::None, false, |cfg| {
        cfg.model = "claude-acp://opus".parse().expect("a model ref")
    })
    .await;
    let (client_out, server_in) = tokio::io::duplex(64 * 1024);
    let (mut server_out, client_in) = tokio::io::duplex(64 * 1024);
    let client = Arc::new(hrdr_agent::acp::AcpClient::from_io(
        tokio::io::BufReader::new(client_in),
        client_out,
    ));
    h.app.agent.try_lock().expect("idle").set_acp_client(client);
    // Refuses everything it is asked.
    tokio::spawn(async move {
        let mut requests = tokio::io::BufReader::new(server_in).lines();
        while let Ok(Some(line)) = requests.next_line().await {
            let request: serde_json::Value = serde_json::from_str(&line).expect("json");
            let mut reply = serde_json::json!({
                "jsonrpc": "2.0",
                "id": request["id"],
                "error": { "code": -32000, "message": "request failed: connection reset" },
            })
            .to_string();
            reply.push('\n');
            if server_out.write_all(reply.as_bytes()).await.is_err() {
                break;
            }
        }
    });
    h.type_str("hello there");
    h.press(KeyCode::Enter);
    settle(&mut h).await;
    let error = &failed_turn(&h).expect("it failed").error;
    assert!(error.contains("connection reset"), "{error}");
    assert_eq!(h.app.turn_retry_deadline(), None);
    assert!(!h.app.waits_for_provider());
}

/// The next status the hub is sent.
async fn next_status(hub: &mut TestHub) -> (hrdr_agent::hub::HubRunState, Option<String>) {
    use hrdr_agent::hub::HubEvent;

    let upload = wait_hub_event(hub, |event| matches!(event, HubEvent::StatusUpdate { .. })).await;
    let HubEvent::StatusUpdate { run_state, detail } = upload.event else {
        unreachable!("waited for a status");
    };
    (run_state, detail)
}

/// The next status that is idle.
async fn next_idle_note(hub: &mut TestHub) -> Option<String> {
    loop {
        let (run_state, note) = next_status(hub).await;
        if run_state == hrdr_agent::hub::HubRunState::Idle {
            return note;
        }
        assert_eq!(note, None, "only an idle session waits");
    }
}

/// A session on a hub, whose turn on "hello there" got these replies.
async fn after_first_turn_on_a_hub(replies: Vec<MockReply>) -> (Harness, TestHub) {
    let mut h = Harness::new(replies).await;
    let mut hub = TestHub::start().await;
    assert_eq!(connect_to_test_hub(&mut h, &mut hub).await, None);
    h.type_str("hello there");
    h.press(KeyCode::Enter);
    settle(&mut h).await;
    (h, hub)
}

#[tokio::test]
async fn the_hub_hears_when_the_next_try_is_and_that_it_runs() {
    let _data_home = isolated_data_home();
    let (mut h, mut hub) = after_first_turn_on_a_hub(vec![
        refused(402),
        MockReply::Text("back again".to_string()),
    ])
    .await;

    let at_ms = failed_turn(&h).unwrap().next_try_at_ms.unwrap();
    let at = jiff::Timestamp::from_millisecond(at_ms as i64)
        .unwrap()
        .to_zoned_datetime(jiff::tz::TimeZone::system());
    assert_eq!(
        next_idle_note(&mut hub).await,
        Some(format!(
            "failed turn: next try {}",
            at.strftime("%H:%M (UTC%:z)")
        ))
    );

    h.app
        .maybe_retry_turn_at(h.app.turn_retry_deadline().unwrap());
    let running = hrdr_agent::hub::HubRunState::Running;
    assert_eq!(next_status(&mut hub).await, (running, None));
    settle(&mut h).await;
    assert_eq!(next_idle_note(&mut hub).await, None);
}

#[tokio::test]
async fn a_local_stop_takes_the_note_back_from_the_hub() {
    let _data_home = isolated_data_home();
    let (mut h, mut hub) = after_first_turn_on_a_hub(vec![refused(402)]).await;
    assert!(next_idle_note(&mut hub).await.is_some());

    h.press(KeyCode::Esc);
    h.press(KeyCode::Esc);
    assert!(!h.app.turn_retry_armed());
    assert_eq!(next_idle_note(&mut hub).await, None);
}

#[tokio::test]
async fn the_hub_hears_what_a_turn_off_the_timer_waits_for() {
    let _data_home = isolated_data_home();
    let (mut h, mut hub) = after_first_turn_on_a_hub(vec![refused(401)]).await;
    assert_eq!(
        next_idle_note(&mut hub).await.as_deref(),
        Some("failed turn: waits for /login or another model")
    );

    let request = hub.send(hrdr_agent::hub::HubCommand::Cancel);
    let (ok, error) = pump_until_hub_ack(&mut h, &mut hub, &request).await;
    assert!(ok, "{error:?}");
    assert!(!h.app.waits_for_provider());
    assert_eq!(next_idle_note(&mut hub).await, None);
}

/// A retry that runs, its status read.
async fn running_retry_on_a_hub() -> (Harness, TestHub) {
    let (mut h, mut hub) = after_first_turn_on_a_hub(vec![refused(402)]).await;
    assert!(next_idle_note(&mut hub).await.is_some());
    h.app
        .maybe_retry_turn_at(h.app.turn_retry_deadline().unwrap());
    let running = hrdr_agent::hub::HubRunState::Running;
    assert_eq!(next_status(&mut hub).await, (running, None));
    (h, hub)
}

/// The abort tells the hub that the session is idle, and nothing waits then.
#[tokio::test]
async fn cancelling_a_running_retry_sends_the_hub_no_note() {
    let _data_home = isolated_data_home();
    let (mut h, mut hub) = running_retry_on_a_hub().await;
    h.press(KeyCode::Esc);
    h.press(KeyCode::Esc);
    assert!(!h.app.running());
    assert_eq!(next_idle_note(&mut hub).await, None, "stopped here");

    let (mut h, mut hub) = running_retry_on_a_hub().await;
    let request = hub.send(hrdr_agent::hub::HubCommand::Cancel);
    let (ok, error) = pump_until_hub_ack(&mut h, &mut hub, &request).await;
    assert!(ok, "{error:?}");
    assert_eq!(next_idle_note(&mut hub).await, None, "stopped by the hub");
}

/// Of two messages queued behind a turn that fails, the second waits while the
/// first has its turn. A flush then is idle for a moment, with a failure held.
#[tokio::test]
async fn a_flush_during_a_retry_sends_the_hub_no_note() {
    let _data_home = isolated_data_home();
    let (mut h, mut hub) = running_retry_on_a_hub().await;
    h.app
        .mailbox
        .send(hrdr_agent::Envelope::user(hrdr_agent::Steer::plain("wait")));
    h.app.interrupt_and_flush().await;
    assert!(h.app.running(), "started again");
    assert_eq!(next_idle_note(&mut hub).await, None);
}

/// Something can hold the retry that a switch made due: the old time is wrong then.
#[tokio::test]
async fn a_switch_corrects_the_note_while_something_holds_the_retry() {
    let _data_home = isolated_data_home();
    let (mut h, mut hub) = after_first_turn_on_a_hub(vec![refused(402)]).await;
    assert!(next_idle_note(&mut hub).await.is_some());
    // The switch that settles below, and a second one still on its way.
    h.app
        .switches_in_flight
        .fetch_add(2, std::sync::atomic::Ordering::Relaxed);

    finish_switch(&mut h, hrdr_app::PaneId::MAIN, true);
    assert_eq!(h.app.turn_retry_deadline(), None, "held");
    assert_eq!(
        next_idle_note(&mut hub).await.as_deref(),
        Some("failed turn: about to be tried again")
    );
    let screen = h.render();
    assert!(
        screen.contains("Turn failed · about to be tried again"),
        "{screen}"
    );
}

/// `!npm run dev` may run for hours, and its end starts no turn. What a command that
/// ended has printed goes with the retry.
#[tokio::test]
async fn a_running_user_command_does_not_hold_the_retry_back() {
    let _data_home = isolated_data_home();
    let mut h = after_first_turn(vec![refused(402), MockReply::Text("back".to_string())]).await;
    for (id, command) in [(41, "make"), (42, "npm run dev")] {
        push_background_command(&mut h, id, &format!("!{command}"), "");
        let mut tasks = h.app.background_tasks.lock().unwrap();
        let row = tasks.iter_mut().find(|task| task.id == id).unwrap();
        row.user_command = Some(command.to_string());
        if command == "make" {
            row.done = true;
            row.passed = true;
            row.result = Some("built it".to_string());
        }
    }
    h.app.user_shell = Some(crate::app::UserShell {
        bg_id: 42,
        command: "npm run dev".to_string(),
    });
    assert!(h.app.user_command_running());

    let due = due_after(&h, 5 * MINUTE);
    h.app.start_due_turns(Instant::now());
    assert!(!h.app.running(), "the output alone starts no turn");
    assert_eq!(h.app.next_event_wake(None), Some(due));
    h.app.start_due_turns(due);
    assert!(h.app.running(), "beside the command");
    settle(&mut h).await;
    assert_eq!(failed_turn(&h), None);
    let bodies = h._mock.bodies();
    assert_eq!(bodies.len(), 2);
    let sent = bodies[1].to_string();
    assert!(sent.contains("hello there"), "{sent}");
    assert!(sent.contains("built it"), "{sent}");
    assert!(h.app.user_command_running(), "it still runs");
}

/// `Esc` is for the command first, and the screen does not say otherwise.
#[tokio::test]
async fn stopping_a_user_command_leaves_the_retry_waiting() {
    let _data_home = isolated_data_home();
    let mut h = after_first_turn(vec![refused(402)]).await;
    let due = due_after(&h, 5 * MINUTE);
    push_background_command(&mut h, 41, "!make", "");
    h.app.user_shell = Some(crate::app::UserShell {
        bg_id: 41,
        command: "make".to_string(),
    });
    let screen = h.render();
    assert!(screen.contains("Turn failed · next try "), "{screen}");
    assert!(!screen.contains("Esc twice stops it"), "{screen}");

    h.press(KeyCode::Esc);
    h.press(KeyCode::Esc);
    assert!(!h.app.user_command_running(), "stopped");
    assert_eq!(h.app.turn_retry_deadline(), Some(due));
    assert!(failed_turn(&h).unwrap().next_try_at_ms.is_some());
    let screen = h.render();
    assert!(screen.contains("Esc twice stops it"), "{screen}");
}

#[tokio::test]
async fn a_hub_that_is_connected_later_hears_of_the_waiting_turn() {
    let _data_home = isolated_data_home();
    let mut h = after_first_turn(vec![refused(402)]).await;
    let mut hub = TestHub::start().await;
    let note = connect_to_test_hub(&mut h, &mut hub)
        .await
        .expect("a turn waits");
    assert!(note.starts_with("failed turn: next try "), "{note}");
}

#[tokio::test]
async fn the_hubs_cancel_stops_it_and_says_so() {
    use hrdr_agent::hub::{HubCommand, HubEvent};

    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![refused(402)]).await;
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;
    h.type_str("hello there");
    h.press(KeyCode::Enter);
    settle(&mut h).await;
    assert!(h.app.turn_retry_armed());

    let request = hub.send(HubCommand::Cancel);
    let (ok, error) = pump_until_hub_ack(&mut h, &mut hub, &request).await;
    assert!(ok, "{error:?}");
    assert!(!h.app.turn_retry_armed());
    assert!(says(&h, "The failed turn is not tried again."));
    wait_hub_event(&mut hub, |event| {
        matches!(event, HubEvent::Notice { message }
            if message.contains("the failed turn is not tried again"))
    })
    .await;
}
