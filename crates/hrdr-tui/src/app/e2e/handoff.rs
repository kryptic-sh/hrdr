//! End-to-end tests for the self-update handoff: the sidecar that carries a
//! queued steer across the update, the journal-driven commit and recovery, and
//! the turn-end saves they wait on.

use super::super::HandoffTurnSave;
use super::*;
#[tokio::test]
async fn handoff_gate_carries_a_text_queue_and_refuses_an_oversized_one() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.app.reserve_session_id("queued handoff gate");
    h.app.await_saves().await;
    assert!(
        h.app.handoff_quiescent(),
        "a saved, idle session with an empty queue is quiescent"
    );

    h.app
        .registry
        .enqueue(hrdr_agent::MAIN_KEY, hrdr_agent::Steer::plain("carry me"));
    assert!(
        h.app.handoff_quiescent(),
        "a text-only main steering message rides the sidecar"
    );
    assert_eq!(
        h.app.steering.lock().unwrap().len(),
        1,
        "the registry queue is the app's steering queue"
    );

    let image = hrdr_tools::Attachment::new(
        vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a],
        hrdr_tools::MediaType::Png,
        "shot.png",
    )
    .unwrap();
    h.app.registry.enqueue(
        hrdr_agent::MAIN_KEY,
        hrdr_agent::Steer::plain("look").with_attachments(vec![image]),
    );
    assert!(
        !h.app.handoff_quiescent(),
        "an attachment-bearing queue cannot ride the sidecar"
    );

    let oversized = hrdr_agent::Steer::plain("x".repeat(hrdr_agent::MAX_HANDOFF_QUEUE_BYTES));
    // Start from an empty queue: adjacent non-peer messages merge, so an
    // oversized text added after the attachment above would prove nothing —
    // the attachment alone already refuses the handoff.
    h.app
        .steering
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clear();
    assert!(
        h.app.handoff_quiescent(),
        "an empty queue is carriable again"
    );
    h.app.registry.enqueue(hrdr_agent::MAIN_KEY, oversized);
    assert!(
        !h.app.handoff_quiescent(),
        "a queue past the sidecar bound refuses the handoff"
    );
}

#[tokio::test]
async fn recovered_handoff_replays_the_sidecar_messages_as_the_opener() {
    let _data_home = isolated_data_home();
    let mock = MockServer::start(vec![MockReply::Text("continued".to_string())]).await;
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().to_string_lossy().into_owned();
    let id = "queued-recovery";
    let operation_id = hrdr_agent::UpdateOperationId::new("recovery-op").unwrap();
    let queue_path = hrdr_agent::handoff_queue_path(&cwd, id);
    std::fs::create_dir_all(queue_path.parent().unwrap()).unwrap();
    let sender = hrdr_agent::PeerIdentity {
        session_id: "peer-1".to_string(),
        session_name: "sender".to_string(),
        cwd: "/repo".to_string(),
        agent: "main".to_string(),
    };
    let encoded = hrdr_agent::encode_handoff_queue(
        id,
        operation_id.as_str(),
        &[
            hrdr_agent::Steer::new("expanded opener", "replayed opener"),
            hrdr_agent::Steer::peer(hrdr_agent::PeerMessage {
                sender,
                body: "peer body".to_string(),
            }),
        ],
    )
    .unwrap();
    hrdr_agent::write_atomic(&queue_path, &encoded).unwrap();

    let config = AgentConfig {
        base_url: mock.base_url.clone(),
        model: "local://test-model".parse().unwrap(),
        cwd: tmp.path().to_path_buf(),
        context_window: Some(1000),
        sandbox: hrdr_tools::SandboxMode::None,
        ..Default::default()
    };
    let ui = hrdr_app::UiConfig {
        auto_resume: false,
        ..Default::default()
    };
    let mut app = App::new_recovery(
        config,
        ui,
        TEST_LOGO,
        hrdr_agent::HandoffIntent::UpdateContinuation,
    )
    .unwrap();
    app.recovery_state = Some(hrdr_app::SessionState {
        id: Some(id.to_string()),
        cwd: cwd.clone(),
        model: "local://test-model".parse().unwrap(),
        messages: vec![
            hrdr_agent::Message::user("run update"),
            hrdr_agent::Message::tool_result("call_0", "saved update result"),
        ],
        ..Default::default()
    });
    let mut rx = app.rx.take().unwrap();

    app.adopt_handoff_queue(Some(&operation_id));
    assert!(
        queue_path.exists(),
        "the claimed sidecar stays until the opener is saved"
    );
    assert!(app.activate_update_continuation().await);
    // `Done` may arrive before the running flag drops, so break on it directly
    // instead of looping on `running()` and leaving it for a later `recv`.
    loop {
        let msg = rx.recv().await.unwrap();
        let done = matches!(msg, TurnMsg::Done(_));
        app.on_turn_msg(msg);
        if done {
            break;
        }
    }
    // `Done` triggers the autosave; wait for the save it enqueues so the
    // sidecar's delayed removal is observable.
    while app.save_in_flight || app.pending_save.is_some() {
        app.on_turn_msg(rx.recv().await.unwrap());
    }
    assert!(
        !queue_path.exists(),
        "the first successful save removes the claimed sidecar"
    );

    assert_eq!(
        mock.request_count(),
        1,
        "only the continuation is requested"
    );
    let bodies = mock.request_bodies();
    assert_eq!(bodies.len(), 1);
    let request: serde_json::Value = serde_json::from_str(&bodies[0]).unwrap();
    let messages = request["messages"].as_array().unwrap();
    let opener: Vec<_> = messages
        .iter()
        .filter(|message| {
            message["role"] == "user"
                && message["content"]
                    .as_str()
                    .is_some_and(|content| content.ends_with("expanded opener"))
        })
        .collect();
    let non_system: Vec<_> = messages
        .iter()
        .filter(|message| message["role"] != "system")
        .map(ToString::to_string)
        .collect();
    assert_eq!(
        opener.len(),
        1,
        "the carried message is the opener; non-system messages: {non_system:?}"
    );
    assert!(
        messages.iter().any(|message| message["content"]
            .as_str()
            .is_some_and(|content| content.contains("peer body"))),
        "the carried peer message reaches the model; non-system messages: {non_system:?}"
    );
    assert!(
        app.transcript()
            .iter()
            .any(|entry| matches!(&entry.kind, EntryKind::User(text) if text == "replayed opener")),
        "the carried message renders as a normal user entry"
    );
    assert!(
        app.transcript().iter().any(|entry| matches!(
            &entry.kind,
            EntryKind::System(text)
                if text.contains("[Peer message")
                    && text.contains("\"session_id\":\"peer-1\"")
                    && text.contains("peer body")
        )),
        "the carried peer message renders as peer input from its sender"
    );
}

#[tokio::test]
async fn invalid_handoff_sidecar_is_ignored_but_the_session_recovers() {
    let _data_home = isolated_data_home();
    let mock = MockServer::start(vec![MockReply::Text("continued".to_string())]).await;
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().to_string_lossy().into_owned();
    let id = "broken-queue";
    let operation_id = hrdr_agent::UpdateOperationId::new("broken-op").unwrap();
    let queue_path = hrdr_agent::handoff_queue_path(&cwd, id);
    std::fs::create_dir_all(queue_path.parent().unwrap()).unwrap();
    hrdr_agent::write_atomic(&queue_path, b"not json").unwrap();

    let config = AgentConfig {
        base_url: mock.base_url.clone(),
        model: "local://test-model".parse().unwrap(),
        cwd: tmp.path().to_path_buf(),
        context_window: Some(1000),
        sandbox: hrdr_tools::SandboxMode::None,
        ..Default::default()
    };
    let ui = hrdr_app::UiConfig {
        auto_resume: false,
        ..Default::default()
    };
    let mut app = App::new_recovery(
        config,
        ui,
        TEST_LOGO,
        hrdr_agent::HandoffIntent::UpdateContinuation,
    )
    .unwrap();
    app.recovery_state = Some(hrdr_app::SessionState {
        id: Some(id.to_string()),
        cwd: cwd.clone(),
        model: "local://test-model".parse().unwrap(),
        messages: vec![
            hrdr_agent::Message::user("run update"),
            hrdr_agent::Message::tool_result("call_0", "saved update result"),
        ],
        ..Default::default()
    });
    let mut rx = app.rx.take().unwrap();

    app.adopt_handoff_queue(Some(&operation_id));
    assert!(
        !queue_path.exists(),
        "an invalid sidecar cannot belong to the claim and is removed; transcript: {:?}",
        app.transcript()
            .iter()
            .map(|entry| format!("{:?}", entry.kind))
            .collect::<Vec<_>>()
    );
    assert!(app.activate_update_continuation().await);
    while app.running() {
        app.on_turn_msg(rx.recv().await.unwrap());
    }
    while let Ok(msg) = rx.try_recv() {
        app.on_turn_msg(msg);
    }

    assert_eq!(mock.request_count(), 1);
    let bodies = mock.request_bodies();
    assert_eq!(bodies.len(), 1);
    let request: serde_json::Value = serde_json::from_str(&bodies[0]).unwrap();
    assert!(
        request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .all(|message| message["content"] != "not json"),
        "the invalid sidecar contributes no opener"
    );
    assert!(
        app.toasts
            .last_body()
            .is_some_and(|body| body.contains("ignoring handoff steering queue")),
        "the ignored sidecar is named in a notice"
    );
}

#[tokio::test]
async fn queued_text_steer_commits_with_the_update_and_replays_as_the_continuation_opener() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.app.reserve_session_id("carry the queued update message");
    h.app.await_saves().await;
    let id = h.app.state().id.clone().unwrap();
    let operation_id = hrdr_agent::UpdateOperationId::new("queued-update").unwrap();

    h.app.registry.enqueue(
        hrdr_agent::MAIN_KEY,
        hrdr_agent::Steer::new("carried opener", "carried opener"),
    );
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    h.app.turn_handle = Some(tokio::spawn(std::future::pending()));
    let launches = Arc::new(AtomicUsize::new(0));
    h.app.admitted_update = Some(AdmittedUpdate::new(
        operation_id.clone(),
        TestPreparedUpdate {
            launches: launches.clone(),
            fail: false,
        },
    ));

    // `Done` must leave the queued message for the sidecar instead of relaunching
    // it as an ordinary next turn.
    h.app.on_turn_msg(TurnMsg::Done(None));
    h.save_drain().await;
    h.app.commit_pending_update().await;
    assert_eq!(
        launches.load(Ordering::SeqCst),
        1,
        "the update committed and its coordinator launched (last toast: {:?})",
        h.app.toasts.last_body()
    );
    assert!(h.app.should_quit);
    assert_eq!(
        h.app.steering_len_for_test(),
        1,
        "the queued message stayed queued for the handoff"
    );
    let queue_path = hrdr_agent::handoff_queue_path(&h.app.current_cwd(), &id);
    let queued = hrdr_agent::read_handoff_queue(&queue_path, &id, operation_id.as_str())
        .unwrap()
        .expect("the sidecar was written before the handoff committed");
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].sent, "carried opener");

    // Recover on a fresh app and mock: the carried message is the continuation's
    // opener, and nothing else is requested.
    let saved = h.app.state().clone();
    let mock = MockServer::start(vec![MockReply::Text("continued".to_string())]).await;
    let config = AgentConfig {
        base_url: mock.base_url.clone(),
        model: "local://test-model".parse().unwrap(),
        cwd: std::path::PathBuf::from(&saved.cwd),
        context_window: Some(1000),
        sandbox: hrdr_tools::SandboxMode::None,
        ..Default::default()
    };
    let ui = hrdr_app::UiConfig {
        auto_resume: false,
        ..Default::default()
    };
    let mut app = App::new_recovery(
        config,
        ui,
        TEST_LOGO,
        hrdr_agent::HandoffIntent::UpdateContinuation,
    )
    .unwrap();
    app.recovery_state = Some(saved);
    let mut rx = app.rx.take().unwrap();
    app.adopt_handoff_queue(Some(&operation_id));
    assert!(app.activate_update_continuation().await);
    while app.running() {
        app.on_turn_msg(rx.recv().await.unwrap());
    }
    while let Ok(msg) = rx.try_recv() {
        app.on_turn_msg(msg);
    }

    assert_eq!(mock.request_count(), 1);
    let bodies = mock.request_bodies();
    assert_eq!(bodies.len(), 1);
    let request: serde_json::Value = serde_json::from_str(&bodies[0]).unwrap();
    let messages = request["messages"].as_array().unwrap();
    let opener: Vec<_> = messages
        .iter()
        .filter(|message| {
            message["role"] == "user"
                && message["content"]
                    .as_str()
                    .is_some_and(|content| content.ends_with("carried opener"))
        })
        .collect();
    assert_eq!(opener.len(), 1);
    assert!(
        messages.last().unwrap()["content"]
            .as_str()
            .is_some_and(|content| content.ends_with("carried opener"))
    );
}

#[tokio::test]
async fn failed_admitted_update_launch_aborts_and_keeps_the_tui_running() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.app.reserve_session_id("abort update handoff");
    h.app.await_saves().await;
    let id = h.app.state().id.clone().unwrap();
    h.app.registry.enqueue(
        hrdr_agent::MAIN_KEY,
        hrdr_agent::Steer::plain("must not survive a failed launch"),
    );

    let launches = Arc::new(AtomicUsize::new(0));
    let update = AdmittedUpdate::new(
        hrdr_agent::UpdateOperationId::new("update-2").unwrap(),
        TestPreparedUpdate {
            launches: Arc::clone(&launches),
            fail: true,
        },
    );
    assert!(h.app.commit_admitted_update(update).await.is_err());
    assert_eq!(launches.load(Ordering::SeqCst), 1);
    assert!(
        !hrdr_agent::handoff_queue_path(&h.app.current_cwd(), &id).exists(),
        "a failed launch removes the steering queue sidecar"
    );
    assert!(!h.app.handoff_gate);
    assert!(!h.app.handoff_exit);
    assert!(
        !h.app.should_quit,
        "the TUI must not exit before a launch succeeds"
    );

    let lock = h.app.active_lock.as_ref().unwrap();
    assert!(
        !hrdr_agent::HandoffJournal::requires_recovery(&h.app.current_cwd(), &id, lock).unwrap()
    );
    let journal = hrdr_agent::HandoffJournal::open(&h.app.current_cwd(), &id, lock).unwrap();
    assert!(journal.claimable().unwrap().is_none());
}

#[tokio::test]
async fn failed_handoff_commit_relaunches_the_held_message() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![MockReply::Text("ran the held message".into())]).await;
    h.app.reserve_session_id("relaunch after a failed handoff");
    h.app.await_saves().await;
    let id = h.app.state().id.clone().unwrap();
    h.app.registry.enqueue(
        hrdr_agent::MAIN_KEY,
        hrdr_agent::Steer::plain("held through the failed handoff"),
    );
    let launches = Arc::new(AtomicUsize::new(0));
    h.app.admitted_update = Some(AdmittedUpdate::new(
        hrdr_agent::UpdateOperationId::new("relaunch-held").unwrap(),
        TestPreparedUpdate {
            launches: launches.clone(),
            fail: true,
        },
    ));

    h.app.commit_pending_update().await;
    assert_eq!(
        launches.load(Ordering::SeqCst),
        1,
        "the handoff committed before the coordinator launch failed"
    );
    assert!(
        h.app.running(),
        "a failed commit relaunches the held message instead of leaving it queued"
    );
    assert!(!h.app.handoff_gate);
    assert!(!h.app.handoff_exit);
    assert!(!h.app.should_quit, "the TUI keeps running");
    assert!(
        !hrdr_agent::handoff_queue_path(&h.app.current_cwd(), &id).exists(),
        "the aborted commit removed its sidecar"
    );

    h.pump().await;
    assert_eq!(
        h._mock.request_count(),
        1,
        "the relaunched turn asks the model"
    );
    let bodies = h._mock.request_bodies();
    assert_eq!(bodies.len(), 1);
    assert!(
        bodies[0].contains("held through the failed handoff"),
        "the relaunched turn carries the held message: {}",
        bodies[0]
    );
}

#[tokio::test]
async fn failed_handoff_journal_append_removes_the_steering_queue_sidecar() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.app.reserve_session_id("abort journal update handoff");
    h.app.await_saves().await;
    let id = h.app.state().id.clone().unwrap();
    let operation_id = hrdr_agent::UpdateOperationId::new("abort-journal").unwrap();
    h.app.registry.enqueue(
        hrdr_agent::MAIN_KEY,
        hrdr_agent::Steer::plain("must not outlive the aborted commit"),
    );
    let handoff = hrdr_agent::session_file_path(&h.app.current_cwd(), &id)
        .with_file_name(format!("{id}.handoff"));
    std::fs::create_dir(&handoff).unwrap();

    let launches = Arc::new(AtomicUsize::new(0));
    let update = AdmittedUpdate::new(
        operation_id,
        TestPreparedUpdate {
            launches: launches.clone(),
            fail: true,
        },
    );
    assert!(h.app.commit_admitted_update(update).await.is_err());
    assert_eq!(launches.load(Ordering::SeqCst), 0);
    assert!(!h.app.handoff_gate);
    assert!(
        !hrdr_agent::handoff_queue_path(&h.app.current_cwd(), &id).exists(),
        "an aborted commit removes the steering queue sidecar"
    );
    std::fs::remove_dir(&handoff).unwrap();
}

#[tokio::test]
async fn done_saves_the_final_reply_before_committing_the_handoff() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.app
        .reserve_session_id("save the final reply into the handoff");
    h.app.await_saves().await;
    while let Ok(msg) = h.rx.try_recv() {
        h.app.on_turn_msg(msg);
    }
    let id = h.app.state().id.clone().unwrap();
    let cwd = h.app.current_cwd();
    // A plain-text answer emits no `History` event (that lands at the end of a
    // tool round), so the agent's history is ahead of `state.messages` until
    // the turn-end autosave syncs them.
    h.app.with_agent(|agent| {
        agent.set_messages(vec![
            hrdr_agent::Message::user("run update"),
            hrdr_agent::Message::assistant("update requested"),
        ]);
    });
    assert!(
        !h.app
            .state()
            .messages
            .iter()
            .any(|message| message.content.as_deref() == Some("update requested")),
        "the reply is not in the persisted mirror before the turn ends"
    );
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    h.app.turn_handle = Some(tokio::spawn(std::future::pending()));

    // Drive the real deferred path: the request is admitted only after `Done`,
    // so `update_preparing` is true across the turn-end save. Setting
    // `admitted_update` directly would leave it false and the old
    // `if !update_preparing { autosave() }` guard would still save.
    let (sender, receiver) = crate::update_request_bridge();
    h.app.update_requests = Some(receiver);
    let prepared = Arc::new(AtomicUsize::new(0));
    let launches = Arc::new(AtomicUsize::new(0));
    sender
        .send(Box::new(TestDeferredUpdate {
            prepared: prepared.clone(),
            recovery_cwd: Arc::new(Mutex::new(None)),
            launches: launches.clone(),
        }))
        .unwrap();
    assert!(!h.app.update_preparing);

    h.app.on_turn_msg(TurnMsg::Done(None));
    assert!(
        h.app.update_preparing,
        "the admission waits for the turn-end save instead of racing it"
    );
    h.wait_for("deferred update preparation", |msg| {
        matches!(msg, TurnMsg::UpdatePrepared(Ok(_)))
    })
    .await;
    assert_eq!(prepared.load(Ordering::SeqCst), 1);
    h.save_drain().await;
    h.app.commit_pending_update().await;

    assert_eq!(
        launches.load(Ordering::SeqCst),
        1,
        "the handoff committed (last toast: {:?})",
        h.app.toasts.last_body()
    );
    assert!(h.app.should_quit);
    let saved = hrdr_app::Session::load(&cwd, &id, true).unwrap();
    assert!(
        saved
            .state
            .messages
            .iter()
            .any(|message| message.content.as_deref() == Some("update requested")),
        "the committed snapshot carries the final assistant reply: {:?}",
        saved.state.messages
    );
}

#[tokio::test]
async fn handoff_done_waits_for_the_agent_lock_and_saves_the_final_reply() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.app
        .reserve_session_id("wait for the lock before the handoff save");
    h.app.await_saves().await;
    while let Ok(msg) = h.rx.try_recv() {
        h.app.on_turn_msg(msg);
    }
    let id = h.app.state().id.clone().unwrap();
    let cwd = h.app.current_cwd();
    h.app.with_agent(|agent| {
        agent.set_messages(vec![
            hrdr_agent::Message::user("run update"),
            hrdr_agent::Message::assistant("update requested"),
        ]);
    });
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    let launches = Arc::new(AtomicUsize::new(0));
    h.app.admitted_update = Some(AdmittedUpdate::new(
        hrdr_agent::UpdateOperationId::new("locked-turn-end-save").unwrap(),
        TestPreparedUpdate {
            launches: launches.clone(),
            fail: false,
        },
    ));

    // A concurrent lock-holder at the instant `Done` runs: the ordinary
    // `autosave`'s `try_lock` fails, and a skip must not read as "saved".
    let agent_lock = h.app.agent.clone().lock_owned().await;
    h.app.on_turn_msg(TurnMsg::Done(None));
    assert_eq!(
        h.app.handoff_turn_save,
        HandoffTurnSave::WaitingForLock,
        "the handoff takes the save path that waits for the lock"
    );
    assert!(
        !h.app.save_in_flight && h.app.pending_save.is_none(),
        "the skippable autosave did not run"
    );
    h.app.commit_pending_update().await;
    assert_eq!(
        launches.load(Ordering::SeqCst),
        0,
        "the gate refuses the commit while the turn-end save is owed"
    );
    let before = hrdr_app::Session::load(&cwd, &id, true).unwrap();
    assert!(
        !before
            .state
            .messages
            .iter()
            .any(|message| message.content.as_deref() == Some("update requested")),
        "nothing has persisted the reply yet"
    );

    drop(agent_lock);
    h.wait_for("turn-end sync after the lock is released", |msg| {
        matches!(msg, TurnMsg::TurnEndSynced { .. })
    })
    .await;
    h.save_drain().await;

    assert_eq!(
        launches.load(Ordering::SeqCst),
        1,
        "the commit runs once the turn-end save has settled (last toast: {:?})",
        h.app.toasts.last_body()
    );
    assert!(h.app.should_quit);
    let saved = hrdr_app::Session::load(&cwd, &id, true).unwrap();
    assert!(
        saved
            .state
            .messages
            .iter()
            .any(|message| message.content.as_deref() == Some("update requested")),
        "the committed snapshot carries the final assistant reply: {:?}",
        saved.state.messages
    );
}

#[tokio::test]
async fn handoff_save_is_not_skipped_when_a_draft_holds_the_commit() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.app
        .reserve_session_id("save the reply while a draft holds the handoff");
    h.app.await_saves().await;
    while let Ok(msg) = h.rx.try_recv() {
        h.app.on_turn_msg(msg);
    }
    let id = h.app.state().id.clone().unwrap();
    let cwd = h.app.current_cwd();
    h.app.with_agent(|agent| {
        agent.set_messages(vec![
            hrdr_agent::Message::user("run update"),
            hrdr_agent::Message::assistant("update requested"),
        ]);
    });
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    let launches = Arc::new(AtomicUsize::new(0));
    h.app.admitted_update = Some(AdmittedUpdate::new(
        hrdr_agent::UpdateOperationId::new("draft-blocked-save").unwrap(),
        TestPreparedUpdate {
            launches: launches.clone(),
            fail: false,
        },
    ));

    // A draft keeps the session nonquiescent, so the commit waits. The turn-end
    // save must NOT: `autosave` returns without enqueuing while the agent lock
    // is held, and the gate cannot tell that skip from "saved".
    h.type_str("draft holds the handoff");
    let agent_lock = h.app.agent.clone().lock_owned().await;
    h.app.on_turn_msg(TurnMsg::Done(None));
    assert_eq!(
        h.app.handoff_turn_save,
        HandoffTurnSave::WaitingForLock,
        "the non-skippable save runs even though a draft blocks the handoff"
    );
    assert!(
        !h.app.save_in_flight && h.app.pending_save.is_none(),
        "the skippable autosave did not run"
    );
    h.app.commit_pending_update().await;
    assert_eq!(
        launches.load(Ordering::SeqCst),
        0,
        "the draft refuses the commit"
    );
    let before = hrdr_app::Session::load(&cwd, &id, true).unwrap();
    assert!(
        !before
            .state
            .messages
            .iter()
            .any(|message| message.content.as_deref() == Some("update requested")),
        "nothing has persisted the reply yet"
    );

    drop(agent_lock);
    h.wait_for("turn-end sync after the lock is released", |msg| {
        matches!(msg, TurnMsg::TurnEndSynced { .. })
    })
    .await;
    h.save_drain().await;

    // The blocker clears: the commit proceeds on a snapshot that contains the
    // final reply.
    h.app.editor.set_content("");
    h.app.commit_pending_update().await;
    assert_eq!(
        launches.load(Ordering::SeqCst),
        1,
        "the commit runs once the draft is cleared (last toast: {:?})",
        h.app.toasts.last_body()
    );
    assert!(h.app.should_quit);
    let saved = hrdr_app::Session::load(&cwd, &id, true).unwrap();
    assert!(
        saved
            .state
            .messages
            .iter()
            .any(|message| message.content.as_deref() == Some("update requested")),
        "the committed snapshot carries the final assistant reply: {:?}",
        saved.state.messages
    );
}

#[tokio::test]
async fn failed_save_keeps_the_claimed_handoff_sidecar() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.app
        .reserve_session_id("keep the sidecar when the save fails");
    h.app.await_saves().await;
    let id = h.app.state().id.clone().unwrap();
    let path = hrdr_agent::handoff_queue_path(&h.app.current_cwd(), &id);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    hrdr_agent::write_atomic(&path, b"claimed").unwrap();
    h.app.handoff_queue_to_clear = Some(path.clone());
    h.app.handoff_queue_session = Some(id.clone());
    h.app.handoff_queue_opener_base = Some(0);
    // A snapshot that does contain the opener: success would clear the file, so
    // only the failed-save guard can keep it here.
    h.app
        .state_mut()
        .messages
        .push(hrdr_agent::Message::user("replayed opener"));

    h.app.on_turn_msg(TurnMsg::SaveDone {
        result: Err("disk full".to_string()),
        messages: 1,
    });

    assert!(
        path.exists(),
        "a failed save cannot have made the opener durable"
    );

    // The positive control: the same claim, a save that succeeded, and the file
    // goes — so the assertion above is about the failure, not about a claim the
    // clear would have refused anyway.
    h.app.on_turn_msg(TurnMsg::SaveDone {
        result: Ok(String::new()),
        messages: 1,
    });
    assert!(!path.exists(), "a successful save clears the sidecar");
}

#[tokio::test]
async fn cleared_session_clears_the_waiting_handoff_save_marker() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.app
        .reserve_session_id("clear while a handoff save waits for the lock");
    h.app.await_saves().await;
    h.app.handoff_turn_save = HandoffTurnSave::WaitingForLock;
    // The real command, not a hand-set state: `/clear` detaches the session the
    // lock-waiting sync belongs to, so no `SaveDone` is coming to clear it.
    h.submit("/clear").await;

    assert_eq!(h.app.state().id, None, "/clear detaches the session");
    assert_eq!(
        h.app.handoff_turn_save,
        HandoffTurnSave::None,
        "the cleared session's handoff is moot, not waiting forever"
    );

    // A sync that arrives afterwards carries the old id, so it is dropped
    // rather than queued against the session the user cleared to.
    h.app.enqueue_handoff_turn_save(vec![], String::new());
    assert_eq!(
        h.app.handoff_turn_save,
        HandoffTurnSave::None,
        "there is no session left to save into"
    );
}

#[tokio::test]
async fn a_claimed_sidecar_is_cleared_only_by_its_own_sessions_save() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.app
        .reserve_session_id("sidecar claim is scoped to its session");
    h.app.await_saves().await;
    let id = h.app.state().id.clone().unwrap();
    let path = hrdr_agent::handoff_queue_path(&h.app.current_cwd(), &id);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    hrdr_agent::write_atomic(&path, b"claimed").unwrap();
    h.app.handoff_queue_to_clear = Some(path.clone());
    h.app.handoff_queue_session = Some(id.clone());
    h.app.handoff_queue_opener_base = Some(2);

    // A save of another session (after `/clear` or `/resume`) says nothing
    // about whether this opener reached its own session file.
    h.app.state_mut().id = Some("another-session".to_string());
    h.app.clear_adopted_handoff_queue(3);
    assert!(
        path.exists(),
        "another session's save must not clear the only copy"
    );
    assert_eq!(
        h.app.handoff_queue_to_clear.as_deref(),
        Some(path.as_path())
    );

    // Its own session's save, with the opener in the snapshot, does.
    h.app.state_mut().id = Some(id.clone());
    h.app.clear_adopted_handoff_queue(3);
    assert!(!path.exists(), "the claimed session's save clears it");
    assert_eq!(h.app.handoff_queue_to_clear, None);
    assert_eq!(h.app.handoff_queue_session, None);
}

#[tokio::test]
async fn a_late_turn_end_sync_with_no_session_does_not_land() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    // No session on either side: `None == None` is a cleared session, not a
    // match, so the stale conversation must not be adopted.
    assert_eq!(h.app.state().id, None);
    h.app.handoff_turn_save = HandoffTurnSave::WaitingForLock;

    h.app.on_turn_msg(TurnMsg::TurnEndSynced {
        id: None,
        messages: vec![hrdr_agent::Message::user("stale turn")],
        cwd: String::new(),
    });

    assert!(h.app.state().messages.is_empty(), "nothing was adopted");
    assert_eq!(h.app.state().id, None, "no session was minted by the sync");
}

#[tokio::test]
async fn quit_drain_lands_a_late_turn_end_sync() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.app.reserve_session_id("quit drain");
    h.app.await_saves().await;
    let id = h.app.state().id.clone().unwrap();
    let cwd = h.app.current_cwd();

    // The task that waited for the agent lock posts this after the quit path's
    // reap released it; the quit drain must save the turn instead of dropping
    // the message.
    h.app
        .on_turn_end_synced_at_quit(
            Some(id.clone()),
            vec![
                hrdr_agent::Message::user("finish this"),
                hrdr_agent::Message::assistant("finished"),
            ],
            cwd.clone(),
        )
        .await;
    assert!(
        !h.app.save_in_flight && h.app.pending_save.is_none(),
        "the save the sync queued has landed"
    );

    let loaded = hrdr_app::Session::load(&cwd, &id, true).expect("the save landed");
    assert_eq!(loaded.state.messages.len(), 2);
    assert_eq!(
        loaded.state.messages[1].content.as_deref(),
        Some("finished")
    );
}

#[tokio::test]
async fn quit_settles_a_turn_end_save_still_waiting_for_the_lock() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.app
        .reserve_session_id("settle a turn-end save waiting for the lock");
    h.app.await_saves().await;
    let id = h.app.state().id.clone().unwrap();
    let cwd = h.app.current_cwd();
    h.app.with_agent(|agent| {
        agent.set_messages(vec![
            hrdr_agent::Message::user("finish this"),
            hrdr_agent::Message::assistant("finished"),
        ]);
    });
    // The lock-waiting task has not posted its sync yet: an empty channel on
    // the quit path must not mean the reply is lost.
    h.app.handoff_turn_save = HandoffTurnSave::WaitingForLock;

    assert!(
        h.app.settle_handoff_turn_save_at_quit().await,
        "a waiting turn-end save is settled, not abandoned"
    );

    let loaded = hrdr_app::Session::load(&cwd, &id, true).expect("the save landed");
    assert_eq!(
        loaded
            .state
            .messages
            .last()
            .and_then(|m| m.content.as_deref()),
        Some("finished"),
        "the quit path persisted the completed turn"
    );
}

#[tokio::test]
async fn a_running_watch_is_quiescent_but_a_finished_one_is_not() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.app.reserve_session_id("watch gate");
    h.app.await_saves().await;
    assert!(h.app.handoff_quiescent());

    let mut watch = hrdr_tools::BackgroundTask {
        id: 11,
        kind: hrdr_tools::BackgroundKind::Watch,
        label: "watch: ci".to_string(),
        watch: Some(hrdr_tools::WatchSpec {
            check: "true".to_string(),
            interval_secs: 30,
            timeout_secs: 600,
        }),
        started: Some(std::time::Instant::now()),
        ..Default::default()
    };
    h.app
        .background_tasks
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push(watch.clone());
    assert!(
        h.app.handoff_quiescent(),
        "a running watch rides the handoff sidecar"
    );

    watch.done = true;
    watch.result = Some("watch #11 finished".to_string());
    *h.app
        .background_tasks
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = vec![watch];
    assert!(
        !h.app.handoff_quiescent(),
        "a finished, undelivered result cannot be carried"
    );
}

#[tokio::test]
async fn a_running_watch_rides_the_handoff_sidecar_with_its_remaining_budget() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.app.reserve_session_id("carry a watch");
    h.app.await_saves().await;
    let id = h.app.state().id.clone().unwrap();
    h.app
        .background_tasks
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push(hrdr_tools::BackgroundTask {
            id: 4242,
            kind: hrdr_tools::BackgroundKind::Watch,
            label: "watch: ci".to_string(),
            watch: Some(hrdr_tools::WatchSpec {
                check: "true".to_string(),
                interval_secs: 30,
                timeout_secs: 600,
            }),
            started: Some(std::time::Instant::now() - std::time::Duration::from_secs(60)),
            ..Default::default()
        });

    let launches = Arc::new(AtomicUsize::new(0));
    let update = AdmittedUpdate::new(
        hrdr_agent::UpdateOperationId::new("watch-op").unwrap(),
        TestPreparedUpdate {
            launches: launches.clone(),
            fail: false,
        },
    );
    assert!(h.app.commit_admitted_update(update).await.unwrap());
    assert_eq!(launches.load(Ordering::SeqCst), 1);

    let path = hrdr_agent::handoff_watches_path(&h.app.current_cwd(), &id);
    let watches = hrdr_agent::read_handoff_watches(&path, &id, "watch-op")
        .expect("read the sidecar")
        .expect("the running watch was carried");
    assert_eq!(watches.len(), 1);
    assert_eq!(watches[0].id, 4242);
    assert_eq!(watches[0].check, "true");
    assert_eq!(watches[0].interval_secs, 30);
    assert!(
        (530..=540).contains(&watches[0].remaining_secs),
        "the carried budget is what is left of the ceiling, got {}",
        watches[0].remaining_secs
    );
}

#[tokio::test]
async fn a_carried_watch_rearms_under_its_id_after_recovery() {
    let _data_home = isolated_data_home();
    let mock = MockServer::start(vec![MockReply::Text("continued".to_string())]).await;
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().to_string_lossy().into_owned();
    let id = "carried-watch";
    let operation_id = hrdr_agent::UpdateOperationId::new("carried-watch-op").unwrap();
    let path = hrdr_agent::handoff_watches_path(&cwd, id);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let bytes = hrdr_agent::encode_handoff_watches(
        id,
        operation_id.as_str(),
        &[hrdr_agent::HandoffWatch {
            id: 99,
            check: "true".to_string(),
            interval_secs: 30,
            remaining_secs: 60,
            label: "watch: ci".to_string(),
        }],
    )
    .unwrap();
    hrdr_agent::write_atomic(&path, &bytes).unwrap();

    let config = AgentConfig {
        base_url: mock.base_url.clone(),
        model: "local://test-model".parse().unwrap(),
        cwd: tmp.path().to_path_buf(),
        context_window: Some(1000),
        sandbox: hrdr_tools::SandboxMode::None,
        ..Default::default()
    };
    let ui = hrdr_app::UiConfig {
        auto_resume: false,
        ..Default::default()
    };
    let mut app = App::new_recovery(
        config,
        ui,
        TEST_LOGO,
        hrdr_agent::HandoffIntent::UpdateContinuation,
    )
    .unwrap();
    app.recovery_state = Some(hrdr_app::SessionState {
        id: Some(id.to_string()),
        cwd: cwd.clone(),
        model: "local://test-model".parse().unwrap(),
        messages: vec![
            hrdr_agent::Message::user("run update"),
            hrdr_agent::Message::tool_result("call_0", "saved update result"),
        ],
        ..Default::default()
    });
    let mut rx = app.rx.take().unwrap();

    app.adopt_handoff_watches(Some(&operation_id));
    assert!(app.activate_update_continuation().await);

    let armed = app
        .background_tasks
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .iter()
        .find(|task| task.id == 99)
        .cloned()
        .unwrap_or_else(|| {
            let ids: Vec<u64> = app
                .background_tasks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .iter()
                .map(|task| task.id)
                .collect();
            panic!(
                "the carried watch keeps its id; armed ids {ids:?}; transcript {:?}",
                app.transcript()
                    .iter()
                    .map(|entry| format!("{:?}", entry.kind))
                    .collect::<Vec<_>>()
            )
        });
    assert_eq!(armed.kind, hrdr_tools::BackgroundKind::Watch);
    assert_eq!(
        armed.watch.as_ref().map(|spec| spec.check.as_str()),
        Some("true")
    );
    assert!(armed.started.is_some());
    assert!(
        !path.exists(),
        "the sidecar is removed once its watches are armed"
    );

    while app.running() {
        app.on_turn_msg(rx.recv().await.unwrap());
    }
    while let Ok(msg) = rx.try_recv() {
        app.on_turn_msg(msg);
    }
}

#[tokio::test]
async fn a_draft_and_stash_ride_the_handoff_sidecar() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.app.reserve_session_id("carry a draft");
    h.app.await_saves().await;
    let id = h.app.state().id.clone().unwrap();
    h.type_str("half a thought");
    h.app.stash.push(crate::app::StashedDraft {
        text: "earlier thought".to_string(),
        attachments: Vec::new(),
    });

    let launches = Arc::new(AtomicUsize::new(0));
    let update = AdmittedUpdate::new(
        hrdr_agent::UpdateOperationId::new("draft-op").unwrap(),
        TestPreparedUpdate {
            launches: launches.clone(),
            fail: false,
        },
    );
    assert!(h.app.commit_admitted_update(update).await.unwrap());
    assert_eq!(launches.load(Ordering::SeqCst), 1);

    let path = hrdr_agent::handoff_drafts_path(&h.app.current_cwd(), &id);
    let drafts = hrdr_agent::read_handoff_drafts(&path, &id, "draft-op")
        .expect("read the sidecar")
        .expect("the draft was carried");
    assert_eq!(drafts.composer.as_deref(), Some("half a thought"));
    assert_eq!(drafts.stash.len(), 1);
    assert_eq!(drafts.stash[0].text, "earlier thought");
}

#[tokio::test]
async fn a_stash_entry_holding_an_attachment_blocks_the_handoff() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.app.reserve_session_id("attachment in the stash");
    h.app.await_saves().await;
    let image = hrdr_tools::Attachment::new(
        vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a],
        hrdr_tools::MediaType::Png,
        "shot.png",
    )
    .unwrap();
    h.app.stash.push(crate::app::StashedDraft {
        text: "look".to_string(),
        attachments: vec![image],
    });

    assert!(
        !h.app.handoff_quiescent(),
        "an attachment has no durable form in the draft sidecar"
    );
}

#[tokio::test]
async fn a_carried_draft_is_restored_before_the_continuation_turn() {
    let _data_home = isolated_data_home();
    let mock = MockServer::start(vec![MockReply::Text("continued".to_string())]).await;
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().to_string_lossy().into_owned();
    let id = "carried-draft";
    let operation_id = hrdr_agent::UpdateOperationId::new("carried-draft-op").unwrap();
    let path = hrdr_agent::handoff_drafts_path(&cwd, id);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let bytes = hrdr_agent::encode_handoff_drafts(
        id,
        operation_id.as_str(),
        &hrdr_agent::HandoffDrafts {
            composer: Some("half a thought".to_string()),
            stash: vec![hrdr_agent::HandoffStashDraft {
                text: "earlier thought".to_string(),
            }],
        },
    )
    .unwrap();
    hrdr_agent::write_atomic(&path, &bytes).unwrap();

    let config = AgentConfig {
        base_url: mock.base_url.clone(),
        model: "local://test-model".parse().unwrap(),
        cwd: tmp.path().to_path_buf(),
        context_window: Some(1000),
        sandbox: hrdr_tools::SandboxMode::None,
        ..Default::default()
    };
    let ui = hrdr_app::UiConfig {
        auto_resume: false,
        ..Default::default()
    };
    let mut app = App::new_recovery(
        config,
        ui,
        TEST_LOGO,
        hrdr_agent::HandoffIntent::UpdateContinuation,
    )
    .unwrap();
    app.recovery_state = Some(hrdr_app::SessionState {
        id: Some(id.to_string()),
        cwd: cwd.clone(),
        model: "local://test-model".parse().unwrap(),
        messages: vec![
            hrdr_agent::Message::user("run update"),
            hrdr_agent::Message::tool_result("call_0", "saved update result"),
        ],
        ..Default::default()
    });
    let mut rx = app.rx.take().unwrap();

    app.adopt_handoff_drafts(Some(&operation_id));
    assert!(app.activate_update_continuation().await);

    assert_eq!(app.editor.content(), "half a thought");
    assert_eq!(app.stash.len(), 1);
    assert_eq!(app.stash[0].text, "earlier thought");
    assert!(!path.exists(), "the sidecar is removed once restored");

    while app.running() {
        app.on_turn_msg(rx.recv().await.unwrap());
    }
    while let Ok(msg) = rx.try_recv() {
        app.on_turn_msg(msg);
    }
}

#[tokio::test]
async fn sidecar_clear_uses_the_completed_saves_snapshot_count() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.app
        .reserve_session_id("clear the sidecar from the completed save");
    h.app.await_saves().await;
    let id = h.app.state().id.clone().unwrap();
    let path = hrdr_agent::handoff_queue_path(&h.app.current_cwd(), &id);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    hrdr_agent::write_atomic(&path, b"claimed").unwrap();
    h.app.handoff_queue_to_clear = Some(path.clone());
    h.app.handoff_queue_session = Some(id.clone());
    h.app.handoff_queue_opener_base = Some(2);
    // The live mirror already holds the opener, but the save completing below
    // was captured before it landed.
    h.app
        .state_mut()
        .messages
        .push(hrdr_agent::Message::user("replayed opener"));
    h.app
        .state_mut()
        .messages
        .push(hrdr_agent::Message::assistant("late reply"));

    h.app.on_turn_msg(TurnMsg::SaveDone {
        result: Ok(String::new()),
        messages: 2,
    });

    assert!(
        path.exists(),
        "a save whose snapshot predates the opener must not clear the only copy"
    );
    assert_eq!(
        h.app.handoff_queue_opener_base,
        Some(2),
        "the claim still waits for a save that contains the opener"
    );

    h.app.on_turn_msg(TurnMsg::SaveDone {
        result: Ok(String::new()),
        messages: 3,
    });

    assert!(!path.exists(), "a save that contains the opener clears it");
}

#[tokio::test]
async fn an_undeletable_orphan_sidecar_does_not_abort_the_commit() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.app.reserve_session_id("tolerate an orphan sidecar");
    h.app.await_saves().await;
    while let Ok(msg) = h.rx.try_recv() {
        h.app.on_turn_msg(msg);
    }
    let id = h.app.state().id.clone().unwrap();
    let queue_path = hrdr_agent::handoff_queue_path(&h.app.current_cwd(), &id);
    // A directory where the sidecar file belongs: `remove_file` refuses, which
    // must be a notice rather than a commit abort.
    std::fs::create_dir(&queue_path).unwrap();

    let launches = Arc::new(AtomicUsize::new(0));
    let update = AdmittedUpdate::new(
        hrdr_agent::UpdateOperationId::new("orphan-sidecar").unwrap(),
        TestPreparedUpdate {
            launches: launches.clone(),
            fail: false,
        },
    );
    assert!(h.app.commit_admitted_update(update).await.unwrap());
    assert_eq!(
        launches.load(Ordering::SeqCst),
        1,
        "the commit proceeds past the failed removal (last toast: {:?})",
        h.app.toasts.last_body()
    );
    assert!(h.app.should_quit);
    std::fs::remove_dir(&queue_path).unwrap();
}

#[tokio::test]
async fn update_evidence_save_failure_restores_messages_without_handoff_or_launch() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.app.reserve_session_id("save failure update handoff");
    h.app.await_saves().await;
    let id = h.app.state().id.clone().unwrap();
    let path = hrdr_agent::session_file_path(&h.app.current_cwd(), &id);
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();

    let before = serde_json::to_value(h.app.agent.lock().await.messages_owned()).unwrap();
    let launches = Arc::new(AtomicUsize::new(0));
    let update = AdmittedUpdate::new(
        hrdr_agent::UpdateOperationId::new("save-failure").unwrap(),
        TestPreparedUpdate {
            launches: launches.clone(),
            fail: false,
        },
    );
    assert!(h.app.commit_admitted_update(update).await.is_err());

    assert_eq!(
        serde_json::to_value(h.app.agent.lock().await.messages_owned()).unwrap(),
        before
    );
    assert_eq!(launches.load(Ordering::SeqCst), 0);
    assert!(!h.app.handoff_gate);
    assert!(!h.app.should_quit);
    assert!(!path.with_file_name(format!("{id}.handoff")).exists());
}

#[tokio::test]
async fn late_turn_end_sync_does_not_overwrite_a_switched_session() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.app
        .reserve_session_id("wait for the lock while another session is resumed");
    h.app.await_saves().await;
    while let Ok(msg) = h.rx.try_recv() {
        h.app.on_turn_msg(msg);
    }
    let cwd = h.app.current_cwd();
    h.app.with_agent(|agent| {
        agent.set_messages(vec![
            hrdr_agent::Message::user("run update"),
            hrdr_agent::Message::assistant("old session reply"),
        ]);
    });
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    let launches = Arc::new(AtomicUsize::new(0));
    h.app.admitted_update = Some(AdmittedUpdate::new(
        hrdr_agent::UpdateOperationId::new("switch-while-waiting").unwrap(),
        TestPreparedUpdate {
            launches: launches.clone(),
            fail: false,
        },
    ));

    // The task that will read the completed turn waits on the held lock.
    let agent_lock = h.app.agent.clone().lock_owned().await;
    h.app.on_turn_msg(TurnMsg::Done(None));
    assert_eq!(
        h.app.handoff_turn_save,
        HandoffTurnSave::WaitingForLock,
        "Done parked the save on the agent lock"
    );

    // Another session is resumed while the wait is outstanding.
    let other = hrdr_app::SessionState {
        name: "other chat".into(),
        cwd: cwd.clone(),
        messages: vec![
            hrdr_agent::Message::user("other opener"),
            hrdr_agent::Message::assistant("other reply"),
        ],
        ..Default::default()
    };
    hrdr_app::Session::new(other.clone())
        .save("other-session", h.app.unix_style_paths())
        .unwrap();
    h.app
        .apply_session("other-session".to_string(), hrdr_app::Session::new(other));
    assert_eq!(
        h.app.handoff_turn_save,
        HandoffTurnSave::None,
        "a session switch cancels the wait"
    );

    drop(agent_lock);
    h.wait_for("late turn-end sync after the switch", |msg| {
        matches!(msg, TurnMsg::TurnEndSynced { .. })
    })
    .await;
    h.save_drain().await;

    assert_eq!(
        h.app.state().id.as_deref(),
        Some("other-session"),
        "the resumed session is still the active one"
    );
    assert!(
        h.app
            .state()
            .messages
            .iter()
            .any(|message| message.content.as_deref() == Some("other reply"))
            && !h
                .app
                .state()
                .messages
                .iter()
                .any(|message| message.content.as_deref() == Some("old session reply")),
        "the old conversation was not synced into the resumed session's state: {:?}",
        h.app.state().messages
    );
    let saved = hrdr_app::Session::load(&cwd, "other-session", true).unwrap();
    assert!(
        saved
            .state
            .messages
            .iter()
            .any(|message| message.content.as_deref() == Some("other reply")),
        "the resumed session's file was not overwritten: {:?}",
        saved.state.messages
    );
    assert_eq!(
        launches.load(Ordering::SeqCst),
        0,
        "no coordinator launched"
    );
}

#[tokio::test]
async fn abandoned_handoff_still_saves_the_late_completed_turn() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.app
        .reserve_session_id("save the reply after the update is abandoned");
    h.app.await_saves().await;
    while let Ok(msg) = h.rx.try_recv() {
        h.app.on_turn_msg(msg);
    }
    let id = h.app.state().id.clone().unwrap();
    let cwd = h.app.current_cwd();
    h.app.with_agent(|agent| {
        agent.set_messages(vec![
            hrdr_agent::Message::user("run update"),
            hrdr_agent::Message::assistant("late update reply"),
        ]);
    });
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    // A deferred update whose preparation will fail.
    let (sender, receiver) = crate::update_request_bridge();
    h.app.update_requests = Some(receiver);
    let prepared = Arc::new(AtomicUsize::new(0));
    sender
        .send(Box::new(FailingDeferredUpdate {
            prepared: prepared.clone(),
        }))
        .unwrap();

    let agent_lock = h.app.agent.clone().lock_owned().await;
    h.app.on_turn_msg(TurnMsg::Done(None));
    assert_eq!(
        h.app.handoff_turn_save,
        HandoffTurnSave::WaitingForLock,
        "Done parked the save on the agent lock"
    );

    // The update is abandoned before the lock is released: the handoff will
    // never commit, but the completed turn still belongs to the session.
    h.wait_for("failed update preparation", |msg| {
        matches!(msg, TurnMsg::UpdatePrepared(Err(_)))
    })
    .await;
    assert_eq!(prepared.load(Ordering::SeqCst), 1);
    assert_eq!(
        h.app.handoff_turn_save,
        HandoffTurnSave::None,
        "the abandoned handoff no longer waits for the save"
    );
    assert!(h.app.admitted_update.is_none());
    let before = hrdr_app::Session::load(&cwd, &id, true).unwrap();
    assert!(
        !before
            .state
            .messages
            .iter()
            .any(|message| message.content.as_deref() == Some("late update reply")),
        "nothing has persisted the reply yet"
    );

    drop(agent_lock);
    h.wait_for("turn-end sync after the abandoned handoff", |msg| {
        matches!(msg, TurnMsg::TurnEndSynced { .. })
    })
    .await;
    h.save_drain().await;

    let saved = hrdr_app::Session::load(&cwd, &id, true).unwrap();
    assert!(
        saved
            .state
            .messages
            .iter()
            .any(|message| message.content.as_deref() == Some("late update reply")),
        "the abandoned handoff still persists the completed turn: {:?}",
        saved.state.messages
    );
    assert!(
        !h.app.should_quit && !h.app.handoff_gate,
        "no handoff committed and the TUI keeps running"
    );
}

#[tokio::test]
async fn commit_does_not_delete_a_sidecar_the_recovered_continuation_claims() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.app
        .reserve_session_id("keep the claimed sidecar through a commit");
    h.app.await_saves().await;
    while let Ok(msg) = h.rx.try_recv() {
        h.app.on_turn_msg(msg);
    }
    let id = h.app.state().id.clone().unwrap();
    let path = hrdr_agent::handoff_queue_path(&h.app.state().cwd, &id);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    hrdr_agent::write_atomic(&path, b"claimed opener").unwrap();
    h.app.handoff_queue_to_clear = Some(path.clone());
    h.app.handoff_queue_opener_base = Some(0);
    h.app
        .state_mut()
        .messages
        .push(hrdr_agent::Message::user("replayed opener"));

    let launches = Arc::new(AtomicUsize::new(0));
    let update = AdmittedUpdate::new(
        hrdr_agent::UpdateOperationId::new("claim-preserving-commit").unwrap(),
        TestPreparedUpdate {
            launches: launches.clone(),
            fail: false,
        },
    );
    assert!(h.app.commit_admitted_update(update).await.unwrap());
    assert_eq!(launches.load(Ordering::SeqCst), 1);
    assert!(
        path.exists(),
        "the commit must not delete the only durable copy of a claimed opener"
    );
}
/// A sub-agent cannot resume, but the handoff records what it was asked to do
/// so recovery can say it was interrupted and offer the re-brief.
#[tokio::test]
async fn an_interrupted_subagent_rides_the_handoff_sidecar() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.app.reserve_session_id("carry a sub-agent");
    h.app.await_saves().await;
    let id = h.app.state().id.clone().unwrap();
    let busy = hrdr_tools::BackgroundTask {
        id: 55,
        kind: hrdr_tools::BackgroundKind::Task,
        label: "explore".to_string(),
        brief: Some(hrdr_tools::SubagentBrief {
            prompt: "trace the retry path".to_string(),
            model: "zen://deepseek-v4.1-flash-free".to_string(),
            cwd: "/repo".to_string(),
        }),
        ..Default::default()
    };
    h.app
        .background_tasks
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push(busy.clone());
    assert!(
        h.app.handoff_quiescent(),
        "a running sub-agent with a brief rides the sidecar"
    );

    // A sub-agent spawned without a brief cannot be re-issued, so it blocks.
    let mut anonymous = busy.clone();
    anonymous.id = 56;
    anonymous.brief = None;
    h.app
        .background_tasks
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push(anonymous);
    assert!(
        !h.app.handoff_quiescent(),
        "a sub-agent with no brief is not carriable"
    );
    h.app
        .background_tasks
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .retain(|task| task.id != 56);

    let launches = Arc::new(AtomicUsize::new(0));
    let update = AdmittedUpdate::new(
        hrdr_agent::UpdateOperationId::new("subagent-op").unwrap(),
        TestPreparedUpdate {
            launches: launches.clone(),
            fail: false,
        },
    );
    assert!(h.app.commit_admitted_update(update).await.unwrap());
    assert_eq!(launches.load(Ordering::SeqCst), 1);

    let path = hrdr_agent::handoff_subagents_path(&h.app.current_cwd(), &id);
    let carried = hrdr_agent::read_handoff_subagents(&path, &id, "subagent-op")
        .expect("read the sidecar")
        .expect("the interrupted sub-agent was recorded");
    assert_eq!(carried.len(), 1);
    assert_eq!(carried[0].id, 55);
    assert_eq!(carried[0].prompt, "trace the retry path");
}

#[tokio::test]
async fn recovery_reports_an_interrupted_subagent_instead_of_pretending() {
    let _data_home = isolated_data_home();
    let mock = MockServer::start(vec![MockReply::Text("continued".to_string())]).await;
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().to_string_lossy().into_owned();
    let id = "interrupted-subagent";
    let operation_id = hrdr_agent::UpdateOperationId::new("interrupted-op").unwrap();
    let path = hrdr_agent::handoff_subagents_path(&cwd, id);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let bytes = hrdr_agent::encode_handoff_subagents(
        id,
        operation_id.as_str(),
        &[hrdr_agent::HandoffSubagent {
            id: 55,
            label: "explore".to_string(),
            prompt: "trace the retry path".to_string(),
            model: "zen://deepseek-v4.1-flash-free".to_string(),
            cwd: "/repo".to_string(),
        }],
    )
    .unwrap();
    hrdr_agent::write_atomic(&path, &bytes).unwrap();

    let config = AgentConfig {
        base_url: mock.base_url.clone(),
        model: "local://test-model".parse().unwrap(),
        cwd: tmp.path().to_path_buf(),
        context_window: Some(1000),
        sandbox: hrdr_tools::SandboxMode::None,
        ..Default::default()
    };
    let ui = hrdr_app::UiConfig {
        auto_resume: false,
        ..Default::default()
    };
    let mut app = App::new_recovery(
        config,
        ui,
        TEST_LOGO,
        hrdr_agent::HandoffIntent::UpdateContinuation,
    )
    .unwrap();
    app.recovery_state = Some(hrdr_app::SessionState {
        id: Some(id.to_string()),
        cwd: cwd.clone(),
        model: "local://test-model".parse().unwrap(),
        messages: vec![
            hrdr_agent::Message::user("run update"),
            hrdr_agent::Message::tool_result("call_0", "saved update result"),
        ],
        ..Default::default()
    });
    let mut rx = app.rx.take().unwrap();

    app.adopt_handoff_subagents(Some(&operation_id));
    assert!(app.activate_update_continuation().await);

    let notice = app
        .toasts
        .history()
        .map(|holler| holler.display_body())
        .find(|text| text.contains("was interrupted"))
        .expect("recovery says the sub-agent did not continue");
    assert!(notice.contains("#55"), "{notice}");
    assert!(notice.contains("explore"), "{notice}");
    assert!(notice.contains("trace the retry path"), "{notice}");
    assert!(!path.exists(), "the sidecar is removed once reported");

    while app.running() {
        app.on_turn_msg(rx.recv().await.unwrap());
    }
    while let Ok(msg) = rx.try_recv() {
        app.on_turn_msg(msg);
    }
}
/// `/clear` cancels an update the cleared session had already admitted: the
/// handoff belongs to that session, and committing it afterwards would exit the
/// process out from under whatever the user started next.
#[tokio::test]
async fn clearing_the_session_cancels_an_admitted_update() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.app.reserve_session_id("clear cancels the update");
    h.app.await_saves().await;
    let launches = Arc::new(AtomicUsize::new(0));
    h.app.admitted_update = Some(AdmittedUpdate::new(
        hrdr_agent::UpdateOperationId::new("cleared-op").unwrap(),
        TestPreparedUpdate {
            launches: launches.clone(),
            fail: false,
        },
    ));

    h.submit("/clear").await;

    assert!(
        h.app.admitted_update.is_none(),
        "the cleared session's admitted update is dropped"
    );
    h.app.commit_pending_update_now();
    assert_eq!(
        launches.load(Ordering::SeqCst),
        0,
        "no coordinator launched for a cleared session"
    );
    assert!(!h.app.should_quit, "the TUI keeps running");
    assert!(!h.app.handoff_gate);
}
