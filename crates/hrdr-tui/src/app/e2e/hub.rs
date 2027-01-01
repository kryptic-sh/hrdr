//! Remote control: connecting to a hub, hub prompts and cancels, and what is
//! published back.

use super::*;

fn hub_test_app(
    base_url: String,
    cwd: std::path::PathBuf,
    hub: &TestHub,
    auto_connect: bool,
    auto_resume: bool,
    defer_startup_io: bool,
) -> App {
    let config = AgentConfig {
        base_url,
        model: "local://test-model".parse().unwrap(),
        cwd,
        sandbox: hrdr_tools::SandboxMode::None,
        hub: hub.config(auto_connect),
        ..Default::default()
    };
    let ui = hrdr_app::UiConfig {
        auto_resume,
        ..Default::default()
    };
    App::new_with_options(
        config,
        ui,
        TEST_LOGO,
        false,
        defer_startup_io,
        test_clipboard,
    )
    .unwrap()
}

async fn next_auto_resume_loaded(app: &mut App, rx: &mut mpsc::Receiver<TurnMsg>) -> TurnMsg {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let msg = rx.recv().await.expect("turn channel closed");
            match msg {
                msg @ TurnMsg::AutoResumeLoaded { .. } => return msg,
                other => app.on_turn_msg(other),
            }
        }
    })
    .await
    .expect("timed out waiting for AutoResumeLoaded")
}

#[tokio::test]
async fn deferred_auto_connect_waits_for_auto_resume_and_registers_resumed_session_only() {
    let _data_home = isolated_data_home();
    let mock = MockServer::start(vec![]).await;
    let cwd_dir = tempfile::tempdir().unwrap();
    let cwd = cwd_dir.path().to_path_buf();
    let cwd_str = cwd.display().to_string();
    let saved_id = save_hub_test_session(&mock.base_url, &cwd_str, "Resumed Hub Session");
    let mut hub = TestHub::start().await;
    let mut app = hub_test_app(mock.base_url.clone(), cwd, &hub, true, true, true);
    let mut rx = app.rx.take().expect("fresh app has its receiver");

    app.spawn_auto_resume();
    assert!(app.auto_resume_in_flight);
    app.spawn_auto_connect_hub();
    assert!(
        app.hub_client.is_none(),
        "auto-connect must not start the hub client while auto-resume is in flight"
    );
    assert!(app.deferred_hub_connect);
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(
        hub.registration_count(),
        0,
        "no provisional registration may reach the hub before auto-resume settles"
    );

    let loaded = next_auto_resume_loaded(&mut app, &mut rx).await;
    assert!(
        app.hub_client.is_none(),
        "still deferred until AutoResumeLoaded is applied"
    );
    app.on_turn_msg(loaded);

    assert_eq!(app.state().id.as_deref(), Some(saved_id.as_str()));
    assert!(
        app.hub_client.is_some(),
        "deferred auto-connect must start once auto-resume settles"
    );
    hub.wait_registration(|reg| reg.session_id == saved_id)
        .await;
    let ids: Vec<String> = hub
        .registrations_rx
        .borrow()
        .iter()
        .map(|reg| reg.session_id.clone())
        .collect();
    assert!(
        ids.iter().all(|id| id == &saved_id),
        "hub must see only the resumed session id, got {ids:?}"
    );
    assert!(
        ids.iter().all(|id| !id.starts_with("new-")),
        "hub must never see a provisional session id, got {ids:?}"
    );
}

#[tokio::test]
async fn cancelled_auto_resume_still_runs_deferred_auto_connect() {
    let _data_home = isolated_data_home();
    let mock = MockServer::start(vec![MockReply::Text("fresh reply".into())]).await;
    let cwd_dir = tempfile::tempdir().unwrap();
    let cwd = cwd_dir.path().to_path_buf();
    let cwd_str = cwd.display().to_string();
    let saved_id = save_hub_test_session(&mock.base_url, &cwd_str, "Old Session");
    let mut hub = TestHub::start().await;
    let mut app = hub_test_app(mock.base_url.clone(), cwd, &hub, true, true, true);
    let _rx = app.rx.take().expect("fresh app has its receiver");

    app.spawn_auto_resume();
    app.spawn_auto_connect_hub();
    assert!(app.hub_client.is_none());
    assert!(app.deferred_hub_connect);

    // Submitting input cancels the in-flight auto-resume and mints a fresh id.
    app.submit_input("fresh prompt".to_string());
    assert!(!app.auto_resume_in_flight);
    assert!(!app.deferred_hub_connect);
    assert!(
        app.hub_client.is_some(),
        "cancelling auto-resume must still run the deferred auto-connect"
    );
    let fresh_id = app
        .state()
        .id
        .clone()
        .expect("submit mints the fresh session id");
    assert_ne!(fresh_id, saved_id);
    assert!(!fresh_id.starts_with("new-"));

    hub.wait_registration(|reg| reg.session_id == fresh_id)
        .await;
    let ids: Vec<String> = hub
        .registrations_rx
        .borrow()
        .iter()
        .map(|reg| reg.session_id.clone())
        .collect();
    assert!(
        ids.iter().all(|id| id == &fresh_id),
        "hub must see only the fresh session id, got {ids:?}"
    );
    if app.running() {
        app.cancel_turn();
    }
}

#[tokio::test]
async fn pending_auto_resume_cancelled_by_new_still_runs_deferred_auto_connect() {
    let _env = shared_data_home();
    let mock = MockServer::start(vec![]).await;
    let cwd_dir = tempfile::tempdir().unwrap();
    let mut hub = TestHub::start().await;
    let cwd = cwd_dir.path().to_path_buf();
    let mut app = hub_test_app(mock.base_url.clone(), cwd, &hub, true, true, true);

    assert!(app.pending_auto_resume);
    app.spawn_auto_connect_hub();
    assert!(app.hub_client.is_none());
    assert!(app.deferred_hub_connect);

    app.submit_input("/new".to_string());
    assert!(!app.pending_auto_resume);
    assert!(!app.deferred_hub_connect);
    assert!(
        app.hub_client.is_some(),
        "/new cancelling a pending auto-resume must still run the deferred auto-connect"
    );
    // The fresh conversation has no id yet, so the hub gets a random one —
    // minted here, never derived from the pid, which another process can take.
    hub.wait_registration(|reg| reg.session_id.starts_with("new-"))
        .await;
    let registered = hub
        .latest_registration()
        .expect("fresh registration")
        .session_id;
    assert_ne!(
        registered,
        super::super::messaging::provisional_session_id(),
        "the hub id must not come from the pid"
    );
    let ids: Vec<String> = hub
        .registrations_rx
        .borrow()
        .iter()
        .map(|reg| reg.session_id.clone())
        .collect();
    assert!(
        ids.iter().all(|id| id == &registered),
        "hub must see only the fresh session id, got {ids:?}"
    );
}

#[tokio::test]
async fn auto_connect_without_auto_resume_connects_immediately() {
    let mock = MockServer::start(vec![]).await;
    let cwd_dir = tempfile::tempdir().unwrap();
    let mut hub = TestHub::start().await;
    let app = hub_test_app(
        mock.base_url.clone(),
        cwd_dir.path().to_path_buf(),
        &hub,
        true,
        false,
        false,
    );

    assert!(
        app.hub_client.is_some(),
        "auto-connect with auto-resume disabled starts immediately"
    );
    hub.wait_registered().await;
}

#[tokio::test]
async fn synchronous_auto_resume_connects_hub_with_resumed_session_immediately() {
    let _data_home = isolated_data_home();
    let mock = MockServer::start(vec![]).await;
    let cwd_dir = tempfile::tempdir().unwrap();
    let cwd = cwd_dir.path().to_path_buf();
    let cwd_str = cwd.display().to_string();
    let saved_id = save_hub_test_session(&mock.base_url, &cwd_str, "Sync Resumed Session");
    let mut hub = TestHub::start().await;
    let app = hub_test_app(mock.base_url.clone(), cwd, &hub, true, true, false);

    assert_eq!(app.state().id.as_deref(), Some(saved_id.as_str()));
    assert!(
        app.hub_client.is_some(),
        "auto-connect starts immediately after synchronous auto-resume"
    );
    hub.wait_registration(|reg| reg.session_id == saved_id)
        .await;
    let ids: Vec<String> = hub
        .registrations_rx
        .borrow()
        .iter()
        .map(|reg| reg.session_id.clone())
        .collect();
    assert!(
        ids.iter().all(|id| id == &saved_id),
        "synchronous resume must register only the resumed id, got {ids:?}"
    );
}

/// Dropping the app closes the hub link: the hub's reader sees the connection
/// end. Keeps `TestHub::wait_disconnected` live on every platform.
#[tokio::test]
async fn dropping_a_connected_app_closes_the_hub_link() {
    let mut h = Harness::new(vec![]).await;
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;
    assert!(h.app.hub_client.is_some());

    drop(h);
    hub.wait_disconnected().await;
}

#[tokio::test]
async fn remote_control_on_defers_connect_while_auto_resume_is_in_flight() {
    let _data_home = isolated_data_home();
    let mock = MockServer::start(vec![]).await;
    let cwd_dir = tempfile::tempdir().unwrap();
    let cwd = cwd_dir.path().to_path_buf();
    let cwd_str = cwd.display().to_string();
    let saved_id = save_hub_test_session(&mock.base_url, &cwd_str, "Manual Hub Session");
    let mut hub = TestHub::start().await;
    let mut app = hub_test_app(mock.base_url.clone(), cwd, &hub, false, true, true);
    let mut rx = app.rx.take().expect("fresh app has its receiver");

    app.spawn_auto_resume();
    assert!(app.auto_resume_in_flight);
    app.submit_input("/remote-control on".to_string());
    assert!(
        app.hub_client.is_none(),
        "manual /remote-control on must not connect while auto-resume is in flight"
    );
    assert!(app.deferred_hub_connect);
    assert!(app.auto_resume_in_flight);

    let addr = app.cfg.hub.addr.clone().expect("hub addr");
    let fp = app
        .cfg
        .hub
        .effective_fingerprint()
        .expect("hub fingerprint");
    app.submit_input("/remote-control status".to_string());
    let status = app.toasts.last_body().unwrap_or_default().to_string();
    assert!(
        status.contains("waiting for auto-resume to settle before connecting"),
        "status must report the deferred connect, got: {status}"
    );
    assert!(
        status.contains(&addr) && status.contains(&fp),
        "status must still include addr and fingerprint, got: {status}"
    );

    let loaded = next_auto_resume_loaded(&mut app, &mut rx).await;
    app.on_turn_msg(loaded);
    assert_eq!(app.state().id.as_deref(), Some(saved_id.as_str()));
    assert!(
        app.hub_client.is_some(),
        "deferred manual connect runs once auto-resume settles"
    );
    hub.wait_registration(|reg| reg.session_id == saved_id)
        .await;
    let ids: Vec<String> = hub
        .registrations_rx
        .borrow()
        .iter()
        .map(|reg| reg.session_id.clone())
        .collect();
    assert!(
        ids.iter().all(|id| id == &saved_id),
        "deferred manual connect must register only the resumed id, got {ids:?}"
    );
}

#[tokio::test]
async fn explicit_resume_settles_deferred_auto_connect_with_resumed_session() {
    let _data_home = isolated_data_home();
    let mock = MockServer::start(vec![]).await;
    let cwd_dir = tempfile::tempdir().unwrap();
    let cwd = cwd_dir.path().to_path_buf();
    let cwd_str = cwd.display().to_string();
    let saved_id = save_hub_test_session(&mock.base_url, &cwd_str, "Explicit Resume Session");
    let mut hub = TestHub::start().await;
    let mut app = hub_test_app(mock.base_url.clone(), cwd, &hub, true, true, true);

    assert!(app.pending_auto_resume);
    app.spawn_auto_connect_hub();
    assert!(app.hub_client.is_none());
    assert!(app.deferred_hub_connect);

    app.submit_input(format!("/resume {saved_id}"));
    assert!(!app.pending_auto_resume);
    assert!(!app.deferred_hub_connect);
    assert_eq!(app.state().id.as_deref(), Some(saved_id.as_str()));
    assert!(
        app.hub_client.is_some(),
        "explicit /resume cancelling auto-resume must run the deferred auto-connect"
    );
    hub.wait_registration(|reg| reg.session_id == saved_id)
        .await;
    let ids: Vec<String> = hub
        .registrations_rx
        .borrow()
        .iter()
        .map(|reg| reg.session_id.clone())
        .collect();
    assert!(
        ids.iter().all(|id| id == &saved_id),
        "explicit /resume must register only the resumed id, got {ids:?}"
    );
}

#[tokio::test]
async fn fork_settles_deferred_auto_connect_with_forked_session() {
    let _data_home = isolated_data_home();
    let mock = MockServer::start(vec![]).await;
    let cwd_dir = tempfile::tempdir().unwrap();
    let cwd = cwd_dir.path().to_path_buf();
    let cwd_str = cwd.display().to_string();
    let saved = hrdr_app::SessionState {
        name: "Fork Source Session".to_string(),
        cwd: cwd_str.clone(),
        model: "local://test-model".parse().unwrap(),
        base_url: mock.base_url.clone(),
        messages: vec![
            hrdr_agent::Message::system("sys"),
            hrdr_agent::Message::user("fork me"),
            hrdr_agent::Message::assistant("forked reply"),
        ],
        transcript: vec![Entry::user("fork me")],
        ..Default::default()
    };
    let outcome = hrdr_app::save_session(&saved, true).unwrap().unwrap();
    let source_id = outcome.id.clone();
    let _source_lock = outcome
        .open_lock
        .expect("saved source session takes an open-lock");
    let path = hrdr_app::session_file_path(&cwd_str, &source_id);
    let mut hub = TestHub::start().await;
    let mut app = hub_test_app(mock.base_url.clone(), cwd, &hub, true, true, true);

    assert!(app.pending_auto_resume);
    app.spawn_auto_connect_hub();
    assert!(app.hub_client.is_none());
    assert!(app.deferred_hub_connect);

    // Arm the busy-resume fork offer, then accept it with `f`: the fork must
    // cancel the pending auto-resume and settle the deferred hub connect.
    app.pending_fork = Some((source_id.clone(), path));
    let _ = app.on_key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::empty()));
    assert!(app.pending_fork.is_none());
    assert!(!app.pending_auto_resume);
    assert!(!app.deferred_hub_connect);
    let fork_id = app
        .state()
        .id
        .clone()
        .expect("fork becomes the active session");
    assert_ne!(fork_id, source_id);
    assert!(!fork_id.starts_with("new-"));
    assert!(
        app.hub_client.is_some(),
        "fork must settle the deferred auto-connect"
    );
    hub.wait_registration(|reg| reg.session_id == fork_id).await;
    let ids: Vec<String> = hub
        .registrations_rx
        .borrow()
        .iter()
        .map(|reg| reg.session_id.clone())
        .collect();
    assert!(
        ids.iter().all(|id| id == &fork_id),
        "fork must register only the forked session id, got {ids:?}"
    );
}

#[tokio::test]
async fn remote_control_off_cancels_deferred_connect_and_never_connects() {
    let _env = shared_data_home();
    let mock = MockServer::start(vec![]).await;
    let cwd_dir = tempfile::tempdir().unwrap();
    let hub = TestHub::start().await;
    let cwd = cwd_dir.path().to_path_buf();
    let mut app = hub_test_app(mock.base_url.clone(), cwd, &hub, true, true, true);
    let mut rx = app.rx.take().expect("fresh app has its receiver");

    assert!(app.pending_auto_resume);
    app.spawn_auto_connect_hub();
    assert!(app.hub_client.is_none());
    assert!(app.deferred_hub_connect);

    app.submit_input("/remote-control off".to_string());
    assert!(!app.deferred_hub_connect);
    assert!(app.hub_client.is_none());
    app.submit_input("/remote-control status".to_string());
    let status = app.toasts.last_body().unwrap_or_default();
    assert!(
        status.starts_with("remote-control: off"),
        "status after off must report off, got: {status}"
    );

    app.spawn_auto_resume();
    let loaded = next_auto_resume_loaded(&mut app, &mut rx).await;
    app.on_turn_msg(loaded);
    assert!(
        app.hub_client.is_none(),
        "/remote-control off must cancel the deferred connect across auto-resume settlement"
    );
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(
        hub.registration_count(),
        0,
        "cancelled deferred connect must never register on the hub"
    );
}

#[tokio::test]
async fn invalid_hub_config_reports_error_immediately_during_auto_resume() {
    let _env = shared_data_home();
    let mock = MockServer::start(vec![]).await;
    let cwd_dir = tempfile::tempdir().unwrap();
    let hub = TestHub::start().await;
    let cwd = cwd_dir.path().to_path_buf();
    let mut app = hub_test_app(mock.base_url.clone(), cwd, &hub, false, true, true);
    app.cfg.hub = hrdr_agent::HubConfig::default();

    assert!(app.pending_auto_resume);
    app.submit_input("/remote-control on".to_string());
    assert!(app.pending_auto_resume);
    assert!(
        !app.deferred_hub_connect,
        "invalid hub config must not arm a deferred connect"
    );
    assert!(app.hub_client.is_none());
    let body = app.toasts.last_body().unwrap_or_default();
    assert!(
        body.contains("remote-control not configured"),
        "invalid hub config must report its error immediately, got: {body}"
    );
}

#[tokio::test]
async fn remote_control_command_toggles_status_and_executes_verified_hub_prompt_and_cancel() {
    use hrdr_agent::hub::{
        HubCommand,
        HubConnectionStatus,
        HubEvent,
        HubFrame,
        SignedHubCommand,
        noise_accept_node,
    };
    use hrdr_agent::messaging::identity::{
        InstallKey,
        unix_now_secs,
    };
    use std::time::Duration;

    let mut h = Harness::new(vec![
        MockReply::Text("remote ok".to_string()),
        MockReply::ToolCall {
            name: "slow_marker".to_string(),
            args: "{}".to_string(),
        },
    ])
    .await;
    let marker = h._tmp.path().join("remote-cancel-marker");
    assert!(
        h.app
            .agent
            .lock()
            .await
            .register_tool(Arc::new(SlowMarkerTool {
                marker,
                delay: Duration::from_secs(30),
            })),
        "the test tool is registered on the main agent"
    );

    // 1. Unconfigured `/remote-control status` and `/remote-control on` stay off.
    h.submit("/remote-control status").await;
    assert!(h.app.hub_client.is_none());
    h.submit("/remote-control on").await;
    assert!(h.app.hub_client.is_none());

    // 2. Spin up a loopback Noise IK mock hub and configure `[hub]`.
    let hub_key = InstallKey::generate();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    h.app.cfg.hub = hrdr_agent::HubConfig {
        addr: Some(addr.to_string()),
        public_key: Some(hub_key.public_key_b64()),
        noise_public_key: Some(hub_key.noise_keypair().public_key_b64()),
        fingerprint: Some(hub_key.fingerprint()),
        ..hrdr_agent::HubConfig::default()
    };

    let (send_prompt_tx, send_prompt_rx) = tokio::sync::oneshot::channel::<()>();
    let (got_text_tx, got_text_rx) = tokio::sync::oneshot::channel::<String>();
    let (send_cancel_tx, send_cancel_rx) = tokio::sync::oneshot::channel::<()>();
    let (cancel_ack_tx, cancel_ack_rx) = tokio::sync::oneshot::channel::<bool>();

    let server = tokio::spawn(async move {
        let (sock, _) = listener.accept().await.unwrap();
        let (mut stream, _remote_static) = noise_accept_node(
            sock,
            &hub_key.noise_keypair(),
            |_| true,
            Duration::from_secs(5),
        )
        .await
        .unwrap();

        let reg_frame = stream.read_frame(Duration::from_secs(5)).await.unwrap();
        let mut session_id = match reg_frame {
            HubFrame::Register(reg) => reg.session_id,
            other => panic!("expected Register frame, got {other:?}"),
        };
        stream
            .write_frame(&HubFrame::RegisterAccepted, Duration::from_secs(5))
            .await
            .unwrap();

        // Wait until the test finishes `/remote-control status` before sending
        // the hub Prompt command, draining any incoming frames until then.
        let mut send_prompt_rx = send_prompt_rx;
        loop {
            tokio::select! {
                _ = &mut send_prompt_rx => break,
                frame = stream.read_frame(Duration::from_secs(10)) => {
                    if let Ok(HubFrame::Register(reg)) = frame {
                        session_id = reg.session_id;
                    }
                }
            }
        }

        // Send verified Prompt command.
        let prompt_cmd = SignedHubCommand::new_signed(
            &hub_key,
            "11111111111111111111111111111111",
            unix_now_secs(),
            &session_id,
            HubCommand::Prompt {
                text: "hello from hub".to_string(),
            },
        );
        stream
            .write_frame(&HubFrame::Command(prompt_cmd), Duration::from_secs(5))
            .await
            .unwrap();

        // Collect frames until we see both CommandAck(ok) and the streamed TextDelta.
        let mut saw_ack = false;
        let mut streamed_text = String::new();
        while !(saw_ack && streamed_text.contains("remote ok")) {
            match stream.read_frame(Duration::from_secs(10)).await.unwrap() {
                HubFrame::Register(reg) => {
                    session_id = reg.session_id;
                }
                HubFrame::CommandAck { request_id, ok, .. }
                    if request_id == "11111111111111111111111111111111" =>
                {
                    assert!(ok);
                    saw_ack = true;
                }
                HubFrame::Event(env) => {
                    if let HubEvent::TextDelta { text } = env.event {
                        streamed_text.push_str(&text);
                    }
                }
                _ => {}
            }
        }
        let _ = got_text_tx.send(streamed_text);

        // Wait until the test signals that a second (long-running) turn has started,
        // draining any registration/event frames until then.
        let mut send_cancel_rx = send_cancel_rx;
        loop {
            tokio::select! {
                _ = &mut send_cancel_rx => break,
                frame = stream.read_frame(Duration::from_secs(10)) => {
                    if let Ok(HubFrame::Register(reg)) = frame {
                        session_id = reg.session_id;
                    }
                }
            }
        }

        // Send verified Cancel command.
        let cancel_cmd = SignedHubCommand::new_signed(
            &hub_key,
            "22222222222222222222222222222222",
            unix_now_secs(),
            &session_id,
            HubCommand::Cancel,
        );
        stream
            .write_frame(&HubFrame::Command(cancel_cmd), Duration::from_secs(5))
            .await
            .unwrap();

        loop {
            match stream.read_frame(Duration::from_secs(10)).await.unwrap() {
                HubFrame::CommandAck { request_id, ok, .. }
                    if request_id == "22222222222222222222222222222222" =>
                {
                    let _ = cancel_ack_tx.send(ok);
                    break;
                }
                _ => {}
            }
        }
    });

    // 3. `/remote-control on` connects and `/remote-control status` reports connected.
    h.submit("/remote-control on").await;
    assert!(h.app.hub_client.is_some());

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if h.app
                .hub_client
                .as_ref()
                .is_some_and(|c| c.status() == HubConnectionStatus::Connected)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("TUI hub client should connect");

    h.submit("/remote-control status").await;

    // 4. Signal the mock hub to send Prompt, then pump the TUI event loop so
    //    the hub's Prompt command executes and finishes.
    let _ = send_prompt_tx.send(());
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let msg = h.rx.recv().await.expect("turn channel open");
            let done = matches!(msg, TurnMsg::Done(_));
            h.app.on_turn_msg(msg);
            if done {
                break;
            }
        }
    })
    .await
    .expect("hub-initiated prompt turn should finish");

    let hub_seen = tokio::time::timeout(Duration::from_secs(5), got_text_rx)
        .await
        .expect("hub should receive streamed text")
        .unwrap();
    assert!(hub_seen.contains("remote ok"), "hub saw: {hub_seen:?}");

    let screen = h.render();
    assert!(
        screen.contains("hello from hub"),
        "prompt missing from transcript:\n{screen}"
    );
    assert!(
        screen.contains("remote ok"),
        "reply missing from transcript:\n{screen}"
    );

    // 5. Launch a long-running tool turn, then cancel it via verified HubCommand::Cancel.
    h.type_str("run long sleep");
    h.press(KeyCode::Enter);
    h.await_tool_start("slow_marker").await;
    assert!(h.app.running());

    let _ = send_cancel_tx.send(());
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if !h.app.running() && h.app.turn_handle.is_none() {
                break;
            }
            if let Ok(msg) = tokio::time::timeout(Duration::from_millis(50), h.rx.recv()).await
                && let Some(msg) = msg
            {
                h.app.on_turn_msg(msg);
            }
        }
    })
    .await
    .expect("hub Cancel command should cancel the active turn");

    assert!(
        tokio::time::timeout(Duration::from_secs(5), cancel_ack_rx)
            .await
            .expect("cancel ack")
            .unwrap()
    );
    server.await.unwrap();

    // 6. `/remote-control off` disconnects cleanly.
    h.submit("/remote-control off").await;
    assert!(h.app.hub_client.is_none());
}

#[tokio::test]
async fn hub_prompt_routes_like_local_input_and_preserves_draft_and_attachments() {
    use hrdr_agent::hub::HubCommand;

    let mut h = Harness::new(vec![MockReply::Text("remote reply".to_string())]).await;
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;

    install_png_clipboard(&mut h);
    h.app.editor.set_content("local draft");
    h.ctrl(']');
    assert_eq!(h.app.pending_attachments.len(), 1);
    h.app.history.record("local history anchor");

    let req = hub.send(HubCommand::Prompt {
        text: "hello from hub".to_string(),
    });
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(ok, "prompt accepted: {err:?}");
    h.pump().await;
    assert_eq!(
        h.app.history.recall_prev(""),
        Some("local history anchor".to_string()),
        "remote prompt must not record local history"
    );
    assert_eq!(h.app.editor.content().trim(), "local draft");
    assert_eq!(h.app.pending_attachments.len(), 1);
    let bodies = h._mock.bodies();
    assert!(
        bodies[0].contains("hello from hub"),
        "remote prompt reached model: {}",
        bodies[0]
    );
    assert!(
        !bodies[0].contains("local draft"),
        "remote prompt must not consume the local draft: {}",
        bodies[0]
    );
    assert!(h.render().contains("remote reply"));

    // Empty input and malformed slash input fail the acknowledgement.
    let req = hub.send(HubCommand::Prompt {
        text: "   ".to_string(),
    });
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(!ok, "empty prompt must be rejected");
    assert!(err.is_some());
    let req = hub.send(HubCommand::Prompt {
        text: "/definitely-not-a-command".to_string(),
    });
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(!ok, "unknown slash command must be rejected");
    assert!(err.unwrap_or_default().contains("unknown command"));

    // Slash commands route locally without touching the composer.
    let req = hub.send(HubCommand::Prompt {
        text: "/help".to_string(),
    });
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(ok, "slash prompt accepted: {err:?}");
    assert_eq!(h.app.editor.content().trim(), "local draft");
    assert_eq!(h.app.pending_attachments.len(), 1);

    // `!command` routes to the user shell, still leaving draft/attachments alone.
    if !no_user_shell() {
        let req = hub.send(HubCommand::Prompt {
            text: "!sleep 30".to_string(),
        });
        let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
        assert!(ok, "shell prompt accepted: {err:?}");
        assert!(
            h.app.user_shell.is_some(),
            "hub !command started user shell"
        );
        assert_eq!(h.app.editor.content().trim(), "local draft");
        assert_eq!(h.app.pending_attachments.len(), 1);
        let req = hub.send(HubCommand::Cancel);
        let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
        assert!(ok, "cancel accepted: {err:?}");
        assert!(h.app.user_shell.is_none(), "remote cancel stopped !command");
    }
}

/// A draft sent over the hub stops at the item that fails, and the reply names
/// the lines after it: there is no composer out there to put them back into.
#[tokio::test]
async fn a_hub_prompt_that_fails_mid_draft_names_the_lines_it_did_not_run() {
    use hrdr_agent::hub::HubCommand;

    let mut h = Harness::new(vec![]).await;
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;

    let req = hub.send(HubCommand::Prompt {
        text: "/definitely-not-a-command\nkeep this line".to_string(),
    });
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(!ok, "the unknown command fails the prompt");
    let err = err.unwrap_or_default();
    assert!(
        err.contains("unknown command: /definitely-not-a-command"),
        "the failing item's own error: {err}"
    );
    assert!(
        err.contains("the lines after it were not run:\nkeep this line"),
        "and the lines the draft never ran: {err}"
    );
    assert!(
        h._mock.bodies().is_empty(),
        "nothing reached the model: {:?}",
        h._mock.bodies()
    );
}

#[tokio::test]
async fn hub_prompt_while_running_is_delivered_at_the_next_round_boundary() {
    use hrdr_agent::hub::HubCommand;
    use std::time::Duration;

    let mut h = Harness::new(vec![
        MockReply::ToolCall {
            name: "slow_marker".to_string(),
            args: "{}".to_string(),
        },
        MockReply::Text("queued reply".to_string()),
    ])
    .await;
    let marker = h._tmp.path().join("hub-queue-marker");
    assert!(
        h.app
            .agent
            .lock()
            .await
            .register_tool(Arc::new(SlowMarkerTool {
                marker,
                delay: Duration::from_millis(500),
            }))
    );
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;

    h.type_str("start slow");
    h.press(KeyCode::Enter);
    h.await_tool_start("slow_marker").await;
    assert!(h.app.running());

    let req = hub.send(HubCommand::Prompt {
        text: "queued from hub".to_string(),
    });
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(ok, "busy prompt queued: {err:?}");
    assert!(
        h.app
            .pending()
            .iter()
            .any(|msg| msg.contains("queued from hub")),
        "queued prompt waiting on the mailbox: {:?}",
        h.app.pending()
    );
    h.pump().await;
    let bodies = h._mock.bodies();
    assert_eq!(
        bodies.len(),
        2,
        "the queued prompt joined the running turn instead of starting its own"
    );
    let tool_result = bodies[1]
        .find("wrote the marker")
        .expect("second request carries the tool round's result");
    let prompt = bodies[1]
        .find("queued from hub")
        .expect("second request carries the queued prompt");
    assert!(
        tool_result < prompt,
        "the prompt went in after the tool round, at the round boundary: {}",
        bodies[1]
    );
    assert!(h.render().contains("queued reply"));
}

/// A prompt queued behind a running turn reaches the hub with the status, and
/// leaves it when the turn drains it at the next round boundary: the page draws
/// the queue from the node's own pane pending list.
#[tokio::test]
async fn a_queued_prompt_reaches_the_hub_and_leaves_when_the_turn_drains_it() {
    use hrdr_agent::hub::HubCommand;
    use hrdr_agent::hub::HubEvent;
    use hrdr_agent::hub::HubQueuedOrigin;
    use hrdr_agent::hub::HubQueuedPrompt;
    use hrdr_agent::hub::HubRunState;
    use std::time::Duration;

    let mut h = Harness::new(vec![
        MockReply::ToolCall {
            name: "slow_marker".to_string(),
            args: "{}".to_string(),
        },
        MockReply::Text("queued reply".to_string()),
    ])
    .await;
    let marker = h._tmp.path().join("hub-queued-status-marker");
    assert!(
        h.app
            .agent
            .lock()
            .await
            .register_tool(Arc::new(SlowMarkerTool {
                marker,
                delay: Duration::from_millis(500),
            }))
    );
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;

    h.type_str("start slow");
    h.press(KeyCode::Enter);
    h.await_tool_start("slow_marker").await;
    assert!(h.app.running());

    let req = hub.send(HubCommand::Prompt {
        text: "queued from hub".to_string(),
    });
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(ok, "busy prompt queued: {err:?}");
    // A frame is what brings the pane's pending list up to date, and the status
    // the hub is told follows it.
    h.render();

    let upload = wait_hub_event(
        &mut hub,
        |event| matches!(event, HubEvent::StatusUpdate { queued, .. } if !queued.is_empty()),
    )
    .await;
    assert_eq!(
        upload.event,
        HubEvent::StatusUpdate {
            run_state: HubRunState::Running,
            detail: None,
            queued: vec![HubQueuedPrompt {
                text: "queued from hub".to_string(),
                origin: HubQueuedOrigin::User,
            }],
        },
        "the queued prompt reaches the hub with its provenance"
    );

    // The running turn drains it at the next round boundary and answers: the
    // next status states the empty queue, while the turn is still running, which
    // is what clears the prompt from the page as its turn starts.
    h.pump().await;
    let drained = wait_hub_event(
        &mut hub,
        |event| matches!(event, HubEvent::StatusUpdate { queued, .. } if queued.is_empty()),
    )
    .await;
    assert_eq!(
        drained.event,
        HubEvent::StatusUpdate {
            run_state: HubRunState::Running,
            detail: None,
            queued: Vec::new(),
        }
    );
}

/// A link that drops and comes back re-states the session's status: a hub that
/// restarted has a fresh record and an empty stream, so the node says what it
/// has again instead of leaving the page without its queued prompt until the
/// next change.
#[tokio::test]
async fn a_returning_hub_link_states_the_queued_prompt_again() {
    use hrdr_agent::hub::HubCommand;
    use hrdr_agent::hub::HubEvent;
    use std::time::Duration;

    let mut h = Harness::new(vec![
        MockReply::ToolCall {
            name: "slow_marker".to_string(),
            args: "{}".to_string(),
        },
        MockReply::Text("queued reply".to_string()),
    ])
    .await;
    let marker = h._tmp.path().join("hub-queued-reconnect-marker");
    assert!(
        h.app
            .agent
            .lock()
            .await
            .register_tool(Arc::new(SlowMarkerTool {
                marker,
                delay: Duration::from_secs(5),
            }))
    );
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;

    h.type_str("start slow");
    h.press(KeyCode::Enter);
    h.await_tool_start("slow_marker").await;
    let req = hub.send(HubCommand::Prompt {
        text: "queued across a reconnect".to_string(),
    });
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(ok, "busy prompt queued: {err:?}");
    h.render();
    let carried = |upload: &hrdr_agent::hub::HubEventUpload| matches!(&upload.event, HubEvent::StatusUpdate { queued, .. } if !queued.is_empty());
    wait_hub_event(
        &mut hub,
        |event| matches!(event, HubEvent::StatusUpdate { queued, .. } if !queued.is_empty()),
    )
    .await;

    // The link drops while the prompt still waits on the node's queue. The
    // replayed outbox brings the status back once on the new link; the node's
    // own re-statement is the second, and is what a hub with a fresh record
    // relies on.
    hub.drop_link();
    let mut stated = 0;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            h.render();
            while let Ok(upload) = hub.event_rx.try_recv() {
                if carried(&upload) {
                    stated += 1;
                    if stated == 2 {
                        return;
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the node states its queue again on the returning link");
}

#[tokio::test]
async fn hub_prompt_starts_an_idle_turn_and_queues_while_busy_without_touching_composer() {
    use hrdr_agent::hub::HubCommand;
    use std::time::Duration;

    let mut h = Harness::new(vec![
        MockReply::Text("idle reply".to_string()),
        MockReply::Text("after compaction reply".to_string()),
        MockReply::ToolCall {
            name: "slow_marker".to_string(),
            args: "{}".to_string(),
        },
        MockReply::Text("queued reply".to_string()),
    ])
    .await;
    let marker = h._tmp.path().join("hub-prompt-marker");
    assert!(
        h.app
            .agent
            .lock()
            .await
            .register_tool(Arc::new(SlowMarkerTool {
                marker,
                delay: Duration::from_millis(500),
            }))
    );
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;

    // Idle: the prompt starts a turn, leaving the local draft/attachments alone.
    install_png_clipboard(&mut h);
    h.app.editor.set_content("local draft");
    h.ctrl(']');
    assert_eq!(h.app.pending_attachments.len(), 1);
    let req = hub.send(HubCommand::Prompt {
        text: "idle prompt".to_string(),
    });
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(ok, "idle prompt accepted: {err:?}");
    h.pump().await;
    assert!(!h.app.running());
    let bodies = h._mock.bodies();
    assert_eq!(bodies.len(), 1, "the idle prompt ran one turn");
    assert!(
        bodies[0].contains("idle prompt"),
        "idle prompt started a turn: {}",
        bodies[0]
    );
    assert!(h.render().contains("idle reply"));
    assert_eq!(h.app.editor.content().trim(), "local draft");
    assert_eq!(h.app.pending_attachments.len(), 1);

    // Compacting: the prompt waits on the mailbox rather than being refused, and
    // the real `TurnMsg::Compacted` handler relaunches it once the pass lands.
    // The pass itself is simulated with the registry state a `/compact` holds
    // (`spawn_compaction_for`'s `begin_turn`, `CompactingGuard`'s flag); the
    // handler and the relaunched turn are the production paths.
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    h.app
        .registry
        .update(hrdr_agent::MAIN_KEY, |entry| entry.compacting = true);
    let req = hub.send(HubCommand::Prompt {
        text: "compacting prompt".to_string(),
    });
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(ok, "prompt while compacting accepted: {err:?}");
    assert!(
        h.app
            .pending()
            .iter()
            .any(|msg| msg.contains("compacting prompt")),
        "prompt while compacting waits on the mailbox: {:?}",
        h.app.pending()
    );
    assert_eq!(
        h._mock.bodies().len(),
        1,
        "nothing is sent while compacting"
    );
    assert_eq!(h.app.editor.content().trim(), "local draft");
    assert_eq!(h.app.pending_attachments.len(), 1);
    // The guard drops before the task reports, as in `run_compaction`.
    h.app
        .registry
        .update(hrdr_agent::MAIN_KEY, |entry| entry.compacting = false);
    h.app.on_turn_msg(TurnMsg::Compacted {
        agent_generation: h.app.agent_generation,
        pane: hrdr_app::PaneId::MAIN,
        generation: h.app.registry.turn_generation(hrdr_app::PaneId::MAIN.key()),
        answered: false,
        result: Ok(hrdr_agent::CompactionReport {
            reason: hrdr_agent::CompactionReason::UserRequested,
            before: 3,
            after: 3,
            context_after: 0,
            prompt_tokens: 0,
            cached_prompt_tokens: None,
            output_tokens: 0,
            cost_usd: None,
            stage: hrdr_agent::ShrinkStage::Full,
            attempts: 0,
        }),
    });
    assert!(h.app.running(), "the queued prompt relaunched a turn");
    h.pump().await;
    let bodies = h._mock.bodies();
    assert_eq!(bodies.len(), 2, "one turn ran for the queued prompt");
    assert!(
        bodies[1].contains("compacting prompt"),
        "the prompt queued during compaction opened the relaunched turn: {}",
        bodies[1]
    );
    assert!(h.render().contains("after compaction reply"));
    assert!(!h.app.running());

    // A local turn that runs a slow tool, for the running case below.
    h.app.editor.set_content("");
    h.app.pending_attachments.clear();
    h.type_str("start slow");
    h.press(KeyCode::Enter);
    h.await_tool_start("slow_marker").await;

    // Running: a local draft and attachment placed mid-turn survive the prompt.
    h.app.editor.set_content("keep draft");
    h.ctrl(']');
    assert_eq!(h.app.pending_attachments.len(), 1);
    let req = hub.send(HubCommand::Prompt {
        text: "while running".to_string(),
    });
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(ok, "prompt while running accepted: {err:?}");
    h.pump().await;
    let bodies = h._mock.bodies();
    assert!(bodies.len() >= 4);
    assert!(
        bodies[3].contains("while running"),
        "the running prompt reached the next model request: {}",
        bodies[3]
    );
    assert_eq!(h.app.editor.content().trim(), "keep draft");
    assert_eq!(h.app.pending_attachments.len(), 1);
    assert!(h.render().contains("queued reply"));
}

#[tokio::test]
async fn hub_cancel_stops_model_and_shell_discards_queue_and_preserves_composer() {
    use hrdr_agent::hub::{
        HubCommand,
        HubEvent,
    };
    use std::time::Duration;

    let mut h = Harness::new(vec![MockReply::ToolCall {
        name: "slow_marker".to_string(),
        args: "{}".to_string(),
    }])
    .await;
    let marker = h._tmp.path().join("hub-cancel-marker");
    assert!(
        h.app
            .agent
            .lock()
            .await
            .register_tool(Arc::new(SlowMarkerTool {
                marker,
                delay: Duration::from_secs(30),
            }))
    );
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;

    let has_shell = !no_user_shell();
    if has_shell {
        h.type_str("!sleep 30");
        h.press(KeyCode::Enter);
        assert!(
            h.app.user_shell.is_some(),
            "user shell started before the turn"
        );
    }

    h.type_str("start slow");
    h.press(KeyCode::Enter);
    h.await_tool_start("slow_marker").await;
    assert!(h.app.running());

    install_png_clipboard(&mut h);
    h.app.editor.set_content("keep draft");
    h.ctrl(']');
    assert_eq!(h.app.pending_attachments.len(), 1);

    let req = hub.send(HubCommand::Prompt {
        text: "queued discard".to_string(),
    });
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(ok, "queued prompt accepted: {err:?}");
    assert_eq!(h.app.pending().len(), 1);

    let req = hub.send(HubCommand::Cancel);
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(ok, "remote cancel acked: {err:?}");
    assert!(!h.app.running(), "model turn stopped");
    assert!(h.app.turn_handle.is_none());
    assert!(h.app.pending().is_empty(), "queued prompt discarded");
    if has_shell {
        assert!(h.app.user_shell.is_none(), "user !command cancelled");
    }
    assert_eq!(h.app.editor.content().trim(), "keep draft");
    assert_eq!(h.app.pending_attachments.len(), 1);
    assert!(
        h.app.transcript().iter().any(|entry| {
            matches!(
                &entry.kind,
                EntryKind::System(msg)
                    if msg.contains("[cancelled · 1 queued message(s) discarded]")
            )
        }),
        "transcript carries the cancellation summary"
    );
    let notice = wait_hub_event(&mut hub, |event| {
        matches!(event, HubEvent::Notice { message } if message.contains("cancelled active model turn"))
    })
    .await;
    let HubEvent::Notice { message } = notice.event else {
        unreachable!();
    };
    assert!(
        message.contains("discarded 1 queued message(s)"),
        "notice names discarded queue: {message}"
    );
    if has_shell {
        assert!(
            message.contains("cancelled running !command"),
            "notice names the cancelled shell command: {message}"
        );
    }

    // Queued-only cancellation discards the user's pending messages and keeps
    // special deliveries (peers) queued, counting each in the Notice.
    let status = h.app.registry.enqueue(
        hrdr_agent::MAIN_KEY,
        hrdr_agent::Envelope::user(hrdr_agent::Steer::plain("orphan queued")),
    );
    assert_eq!(status, hrdr_agent::messaging::SendStatus::Accepted);
    let status = h
        .app
        .registry
        .enqueue(hrdr_agent::MAIN_KEY, queued_peer("orphan peer"));
    assert_eq!(status, hrdr_agent::messaging::SendStatus::Accepted);
    assert_eq!(h.app.pending().len(), 2);
    let req = hub.send(HubCommand::Cancel);
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(ok, "queued-only cancel acked: {err:?}");
    assert_eq!(
        h.app.pending().len(),
        1,
        "the peer stays queued, only the user's message is discarded"
    );
    assert_eq!(h.app.registry.pending_peers(hrdr_agent::MAIN_KEY), 1);
    assert_eq!(h.app.editor.content().trim(), "keep draft");
    assert_eq!(h.app.pending_attachments.len(), 1);
    let notice = wait_hub_event(&mut hub, |event| {
        matches!(event, HubEvent::Notice { message } if message.contains("discarded 1 queued message(s)"))
    })
    .await;
    let HubEvent::Notice { message } = notice.event else {
        unreachable!();
    };
    assert!(
        message.contains("discarded 1 queued message(s)"),
        "notice names one discarded human message: {message}"
    );
    assert!(
        message.contains("kept 1 queued message(s)"),
        "notice names the peer left queued: {message}"
    );
    assert!(
        !message.contains("discarded 1 queued peer message(s)"),
        "the peer stays queued, it is not reported discarded: {message}"
    );
    assert!(
        !message.contains("discarded 2 queued message(s)"),
        "notice must not fold peers into the human count: {message}"
    );

    // Drop the kept peer before the idle no-op check below.
    assert!(h.app.registry.take_pending(hrdr_agent::MAIN_KEY).is_some());

    // Idle Cancel with nothing active or queued is an ok no-op.
    while hub.event_rx.try_recv().is_ok() {}
    let entries_before = h.app.transcript().len();
    let req = hub.send(HubCommand::Cancel);
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(ok, "idle cancel acked ok: {err:?}");
    assert_eq!(h.app.transcript().len(), entries_before);
    assert!(
        tokio::time::timeout(Duration::from_millis(200), hub.event_rx.recv())
            .await
            .is_err(),
        "idle cancel emits no summary notice"
    );
    assert!(
        matches!(
            h.app.cancel_user_shell(),
            super::super::UserShellCancelOutcome::Noop
        ),
        "cancelling a finished/absent !command reports Noop"
    );
}

#[tokio::test]
async fn hub_prompt_rejects_slash_paste_without_mutating_local_composer() {
    use hrdr_agent::hub::HubCommand;

    let mut h = Harness::new(vec![]).await;
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;

    install_png_clipboard(&mut h);
    h.app.editor.set_content("local draft");
    h.ctrl(']');
    assert_eq!(h.app.pending_attachments.len(), 1);

    // Put text on the clipboard that `/paste` would insert locally.
    let m = mock_clipboard(hjkl_clipboard::Capabilities::all());
    m.preset_available(
        hjkl_clipboard::Selection::Clipboard,
        Ok(vec![hjkl_clipboard::MimeType::Text]),
    );
    m.preset_get(
        hjkl_clipboard::Selection::Clipboard,
        hjkl_clipboard::MimeType::Text,
        Ok(b"pasted words".to_vec()),
    );
    h.app.clipboard = Some(hjkl_clipboard::Clipboard::with_backend(Box::new(m)));

    let req = hub.send(HubCommand::Prompt {
        text: "/paste".to_string(),
    });
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(!ok, "remote /paste must be rejected");
    assert!(
        err.unwrap_or_default().contains("/paste"),
        "error names the rejected command"
    );
    assert_eq!(h.app.editor.content().trim(), "local draft");
    assert!(
        !h.app.editor.content().contains("pasted words"),
        "remote /paste must not paste into the local composer: {:?}",
        h.app.editor.content()
    );
    assert_eq!(h.app.pending_attachments.len(), 1);
}

#[tokio::test]
async fn hub_prompt_acp_slash_while_running_preserves_pending_attachments() {
    use hrdr_agent::hub::HubCommand;
    use std::time::Duration;

    let mut h = Harness::new(vec![MockReply::ToolCall {
        name: "slow_marker".to_string(),
        args: "{}".to_string(),
    }])
    .await;
    let marker = h._tmp.path().join("hub-acp-marker");
    assert!(
        h.app
            .agent
            .lock()
            .await
            .register_tool(Arc::new(SlowMarkerTool {
                marker,
                delay: Duration::from_secs(30),
            }))
    );
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;

    h.type_str("start slow");
    h.press(KeyCode::Enter);
    h.await_tool_start("slow_marker").await;

    install_png_clipboard(&mut h);
    h.app.editor.set_content("local draft");
    h.ctrl(']');
    assert_eq!(h.app.pending_attachments.len(), 1);

    // The running turn holds the agent lock, so /acp accepts and queues the
    // forwarded command; it must not take the local pending attachment.
    let req = hub.send(HubCommand::Prompt {
        text: "/acp plan".to_string(),
    });
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(ok, "busy /acp accepted: {err:?}");
    assert!(
        h.app
            .pending()
            .iter()
            .any(|message| message.contains("/plan")),
        "forwarded ACP command queued: {:?}",
        h.app.pending()
    );
    assert_eq!(h.app.editor.content().trim(), "local draft");
    assert_eq!(
        h.app.pending_attachments.len(),
        1,
        "remote /acp must not consume the local pending attachment"
    );

    let req = hub.send(HubCommand::Cancel);
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(ok, "cancel accepted: {err:?}");
    assert_eq!(h.app.editor.content().trim(), "local draft");
    assert_eq!(h.app.pending_attachments.len(), 1);
}

#[tokio::test]
async fn hub_prompt_quit_words_discard_queued_prompts_without_restoring_composer() {
    use hrdr_agent::hub::HubCommand;

    for quit in ["/exit", "quit"] {
        let mut h = Harness::new(vec![]).await;
        let mut hub = TestHub::start().await;
        connect_to_test_hub(&mut h, &mut hub).await;

        h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
        install_png_clipboard(&mut h);
        h.app.editor.set_content("keep draft");
        h.ctrl(']');
        assert_eq!(h.app.pending_attachments.len(), 1);

        let req = hub.send(HubCommand::Prompt {
            text: "queued before quit".to_string(),
        });
        let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
        assert!(ok, "queued prompt accepted before {quit}: {err:?}");
        assert_eq!(h.app.pending().len(), 1);

        let req = hub.send(HubCommand::Prompt {
            text: quit.to_string(),
        });
        let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
        assert!(ok, "remote quit {quit} accepted: {err:?}");
        assert!(h.app.should_quit, "{quit} requests quit");
        assert!(h.app.pending().is_empty(), "{quit} discards queued prompts");
        assert_eq!(
            h.app.editor.content().trim(),
            "keep draft",
            "{quit} must not restore queued prompts into the local composer"
        );
        assert_eq!(h.app.pending_attachments.len(), 1);
    }
}

#[tokio::test]
async fn hub_prompt_new_and_clear_discard_queued_prompts_without_mutating_composer() {
    use hrdr_agent::hub::HubCommand;

    for cmd in ["/new", "/clear"] {
        let mut h = Harness::new(vec![]).await;
        let mut hub = TestHub::start().await;
        connect_to_test_hub(&mut h, &mut hub).await;

        h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
        install_png_clipboard(&mut h);
        h.app.editor.set_content("keep draft");
        h.ctrl(']');
        assert_eq!(h.app.pending_attachments.len(), 1);

        let req = hub.send(HubCommand::Prompt {
            text: "queued before reset".to_string(),
        });
        let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
        assert!(ok, "queued prompt accepted before {cmd}: {err:?}");
        assert_eq!(h.app.pending().len(), 1);

        let req = hub.send(HubCommand::Prompt {
            text: cmd.to_string(),
        });
        let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
        assert!(ok, "remote {cmd} accepted: {err:?}");
        assert!(!h.app.should_quit, "{cmd} does not quit");
        assert!(h.app.pending().is_empty(), "{cmd} discards queued prompts");
        assert_eq!(h.app.editor.content().trim(), "keep draft");
        assert_eq!(h.app.pending_attachments.len(), 1);
    }
}

#[tokio::test]
async fn local_submit_cancels_pending_auto_resume_on_subagent_branch_and_queue_refusal() {
    // Queue refusal: the mailbox is full, so the human submit is refused but
    // must still cancel any pending/in-flight auto resume.
    let mut h = Harness::new(vec![]).await;
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    for i in 0..hrdr_agent::seam::MAX_INBOX_MESSAGES {
        assert_eq!(
            h.app.mailbox.send(queued_peer(&format!("peer {i}"))),
            hrdr_agent::messaging::SendStatus::Accepted
        );
    }
    h.app.pending_auto_resume = true;
    h.app.auto_resume_in_flight = true;
    let generation = h.app.auto_resume_generation;
    h.type_str("one too many");
    h.press(KeyCode::Enter);
    assert_eq!(h.app.editor.content(), "one too many");
    assert!(
        !h.app.pending_auto_resume,
        "queue refusal must cancel pending auto_resume"
    );
    assert!(!h.app.auto_resume_in_flight);
    assert_ne!(h.app.auto_resume_generation, generation);

    // Sub-agent branch: submitting to a focused sub-agent must cancel pending
    // auto_resume before the branch returns early.
    let mut h = Harness::new(vec![]).await;
    let sub_key = h.app.registry.next_id();
    register_subagent_with_tool(&mut h.app, sub_key, "sub-call", "ok");
    h.app.registry.update(sub_key, |entry| {
        entry.running = true;
        entry.done = false;
    });
    h.app.sync_panes();
    h.app.focus_pane(hrdr_app::PaneId(sub_key));
    h.app.pending_auto_resume = true;
    h.app.auto_resume_in_flight = true;
    let generation = h.app.auto_resume_generation;
    h.type_str("for the sub");
    h.press(KeyCode::Enter);
    assert!(
        !h.app.pending_auto_resume,
        "sub-agent submit must cancel pending auto_resume"
    );
    assert!(!h.app.auto_resume_in_flight);
    assert_ne!(h.app.auto_resume_generation, generation);
    assert!(
        h.app
            .registry
            .pending(sub_key)
            .iter()
            .any(|message| message.contains("for the sub")),
        "sub-agent received the prompt"
    );
}

#[tokio::test]
async fn hub_slash_busy_and_invalid_refusals_fail_ack_and_valid_slash_succeeds() {
    use hrdr_agent::hub::HubCommand;

    let mut h = Harness::new(vec![]).await;
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;
    let original_cwd = h.app.current_cwd();

    // Busy guards across the shared dispatcher all fail the acknowledgement.
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    for (command, needle) in [
        ("/init", "/init"),
        ("/grill-me", "/grill-me"),
        ("/resume some-session", "/resume"),
    ] {
        let req = hub.send(HubCommand::Prompt {
            text: command.to_string(),
        });
        let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
        assert!(!ok, "{command} while busy must fail its ack");
        assert!(
            err.unwrap_or_default().contains(needle),
            "{command} error names the refused command"
        );
    }
    // `/goal <text>` is the exception: never refused for being busy, it sets
    // the goal now and tells the agent with a note, queuing no command.
    let req = hub.send(HubCommand::Prompt {
        text: "/goal finish tests".to_string(),
    });
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(ok, "/goal while busy succeeds: {err:?}");
    assert_eq!(
        *h.app.goal.lock().unwrap(),
        Some(hrdr_agent::Goal::new("finish tests".to_string()))
    );
    assert_eq!(h.app.queued_commands(), 0);
    h.app.registry.end_turn(hrdr_agent::MAIN_KEY);

    // Invalid arguments fail the acknowledgement without changing state.
    let req = hub.send(HubCommand::Prompt {
        text: "/cwd definitely-missing-hub-dir".to_string(),
    });
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(!ok, "invalid /cwd must fail its ack");
    assert!(err.unwrap_or_default().contains("not a directory"));
    assert_eq!(h.app.current_cwd(), original_cwd);

    let temp_before = h.app.agent.lock().await.temperature();
    let req = hub.send(HubCommand::Prompt {
        text: "/temp 9".to_string(),
    });
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(!ok, "invalid /temp must fail its ack");
    assert!(err.unwrap_or_default().contains("usage: /temp"));
    assert_eq!(h.app.agent.lock().await.temperature(), temp_before);

    for command in [
        "/background 999999",
        "/remote-control bogus",
        "/mode whatever",
        "/commands foo",
        "/login foo",
    ] {
        let req = hub.send(HubCommand::Prompt {
            text: command.to_string(),
        });
        let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
        assert!(!ok, "{command} must fail its ack");
        assert!(err.is_some(), "{command} reports an error");
    }
    assert!(
        h.app.command_selector.is_none(),
        "/commands foo must not open the command selector"
    );
    assert!(
        h.app.login_modal.is_none(),
        "/login foo must not open the login wizard"
    );

    // A valid slash command still succeeds.
    let req = hub.send(HubCommand::Prompt {
        text: "/status".to_string(),
    });
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(ok, "valid /status succeeds: {err:?}");
}

#[tokio::test]
async fn hub_prompt_remote_control_off_acks_before_disconnecting() {
    use hrdr_agent::hub::HubCommand;
    use std::time::Duration;

    let mut h = Harness::new(vec![]).await;
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;
    assert!(h.app.hub_client.is_some());

    let req = hub.send(HubCommand::Prompt {
        text: "/remote-control off".to_string(),
    });
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(
        ok,
        "/remote-control off acked success before disconnect: {err:?}"
    );

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if h.app.hub_client.is_none() {
                break;
            }
            let msg = h.rx.recv().await.expect("turn channel open");
            h.app.on_turn_msg(msg);
        }
    })
    .await
    .expect("hub disconnected after acknowledgment");
    assert!(h.app.hub_client.is_none());
}

#[tokio::test]
async fn hub_remote_control_off_disconnects_after_failing_followup_command() {
    use hrdr_agent::hub::HubCommand;
    use std::time::Duration;

    let mut h = Harness::new(vec![]).await;
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;

    let off_id = hub.send(HubCommand::Prompt {
        text: "/remote-control off".to_string(),
    });
    let temp_id = hub.send(HubCommand::Prompt {
        text: "/temp 9".to_string(),
    });

    // Process both hub commands before feeding any deferred HubDisconnect, so
    // the failing `/temp 9` runs while `/remote-control off` is in flight.
    let mut processed = 0;
    let mut stored_disconnect = None;
    while processed < 2 {
        let msg = tokio::time::timeout(Duration::from_secs(5), h.rx.recv())
            .await
            .expect("hub commands arrive")
            .expect("turn channel open");
        match msg {
            TurnMsg::HubCommand(_) => {
                h.app.on_turn_msg(msg);
                processed += 1;
            }
            TurnMsg::HubDisconnect(generation) => stored_disconnect = Some(generation),
            other => h.app.on_turn_msg(other),
        }
    }

    let mut off_ok = None;
    let mut temp_ok = None;
    tokio::time::timeout(Duration::from_secs(5), async {
        while off_ok.is_none() || temp_ok.is_none() {
            let (id, ok, _error) = hub.ack_rx.recv().await.expect("hub ack channel open");
            if id == off_id {
                off_ok = Some(ok);
            } else if id == temp_id {
                temp_ok = Some(ok);
            }
        }
    })
    .await
    .expect("both acknowledgements arrive");
    assert_eq!(off_ok, Some(true), "/remote-control off acked ok");
    assert_eq!(temp_ok, Some(false), "failing /temp 9 acked false");

    if stored_disconnect.is_none() {
        let generation = loop {
            let msg = tokio::time::timeout(Duration::from_secs(5), h.rx.recv())
                .await
                .expect("HubDisconnect arrives")
                .expect("turn channel open");
            if let TurnMsg::HubDisconnect(generation) = msg {
                break generation;
            }
            h.app.on_turn_msg(msg);
        };
        stored_disconnect = Some(generation);
    }
    h.app.on_turn_msg(TurnMsg::HubDisconnect(
        stored_disconnect.expect("disconnect scheduled"),
    ));
    assert!(
        h.app.hub_client.is_none(),
        "hub still disconnects after the failing follow-up command"
    );
}

#[tokio::test]
async fn stale_hub_disconnect_does_not_disconnect_a_reconnected_hub() {
    use hrdr_agent::hub::HubCommand;
    use std::time::Duration;

    let mut h = Harness::new(vec![]).await;
    let mut hub1 = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub1).await;

    let off_id = hub1.send(HubCommand::Prompt {
        text: "/remote-control off".to_string(),
    });
    let msg = tokio::time::timeout(Duration::from_secs(5), h.rx.recv())
        .await
        .expect("off command arrives")
        .expect("turn channel open");
    assert!(
        matches!(msg, TurnMsg::HubCommand(_)),
        "expected the off command"
    );
    h.app.on_turn_msg(msg);
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let (id, ok, _error) = hub1.ack_rx.recv().await.expect("ack channel open");
            if id == off_id {
                assert!(ok, "off acked ok");
                break;
            }
        }
    })
    .await
    .expect("off acknowledgement arrives");
    let stale_disconnect = loop {
        let msg = tokio::time::timeout(Duration::from_secs(5), h.rx.recv())
            .await
            .expect("HubDisconnect arrives")
            .expect("turn channel open");
        if matches!(msg, TurnMsg::HubDisconnect(_)) {
            break msg;
        }
        h.app.on_turn_msg(msg);
    };

    // Local disconnect and reconnect before the stale deferred message lands.
    h.submit("/remote-control off").await;
    assert!(h.app.hub_client.is_none());
    let mut hub2 = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub2).await;
    assert!(h.app.hub_client.is_some());

    h.app.on_turn_msg(stale_disconnect);
    assert!(
        h.app.hub_client.is_some(),
        "stale HubDisconnect must not disconnect the new hub connection"
    );

    // The new connection still serves commands.
    let req = hub2.send(HubCommand::Prompt {
        text: "/status".to_string(),
    });
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub2, &req).await;
    assert!(ok, "reconnected hub still works: {err:?}");
}

#[tokio::test]
async fn hub_resume_busy_reports_error_without_arming_local_fork_offer() {
    use hrdr_agent::hub::HubCommand;
    use std::path::PathBuf;

    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let cwd = h.app.current_cwd();
    let st = hrdr_app::SessionState {
        name: "Other".into(),
        cwd: cwd.clone(),
        model: "local://test-model".parse().unwrap(),
        messages: vec![hrdr_agent::Message::user("hello there")],
        ..Default::default()
    };
    let outcome = hrdr_app::save_session(&st, true).unwrap().unwrap();
    let busy_id = outcome.id.clone();
    let _other = outcome.open_lock.expect("first save takes the open-lock");

    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;
    h.app.pending_fork = Some(("local-offer".to_string(), PathBuf::from("/local-offer")));

    let req = hub.send(HubCommand::Prompt {
        text: format!("/resume {busy_id}"),
    });
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(!ok, "busy hub /resume must fail its ack");
    assert!(err.unwrap_or_default().contains("another hrdr window"));
    assert_eq!(
        h.app.pending_fork,
        Some(("local-offer".to_string(), PathBuf::from("/local-offer"))),
        "hub refused resume leaves local fork offer untouched"
    );
    assert!(h.app.state().id.is_none());
}

#[tokio::test]
async fn hub_cancel_discards_output_of_finished_undelivered_user_command() {
    use hrdr_agent::hub::{
        HubCommand,
        HubEvent,
    };

    let mut h = Harness::new(vec![]).await;
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;

    h.app.user_shell = Some(super::super::UserShell {
        bg_id: 42,
        command: "echo done".to_string(),
    });
    *h.app.background_tasks.lock().unwrap() = vec![hrdr_tools::BackgroundTask {
        id: 42,
        label: "echo done".to_string(),
        done: true,
        result: Some("done".to_string()),
        delivered: false,
        ..Default::default()
    }];

    let req = hub.send(HubCommand::Cancel);
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(ok, "cancel accepted: {err:?}");
    let notice = wait_hub_event(&mut hub, |event| {
        matches!(
            event,
            HubEvent::Notice { message }
                if message.contains("discarded !command output from a finished command")
        )
    })
    .await;
    let HubEvent::Notice { message } = notice.event else {
        unreachable!();
    };
    assert!(
        message.contains("discarded !command output from a finished command"),
        "{message}"
    );
    assert!(h.app.user_shell.is_none());
}

#[tokio::test]
async fn hub_first_prompt_keeps_the_id_the_connection_registered() {
    use hrdr_agent::hub::{
        HubEvent,
        HubRunState,
    };

    let mut h = Harness::new(vec![MockReply::Text("hidden done".to_string())]).await;
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;
    assert!(
        h.app.state().id.is_none(),
        "fresh session has no durable id"
    );

    // The fresh conversation registers under a random hub id, kept for as long
    // as the conversation lives — never the pid, which another process can take.
    let registered = hub
        .latest_registration()
        .expect("initial registration")
        .session_id;
    assert!(registered.starts_with("new-"));
    assert_ne!(
        registered,
        super::super::messaging::provisional_session_id(),
        "the hub id must not come from the pid"
    );
    assert_eq!(h.app.state().hub_id.as_deref(), Some(registered.as_str()));

    h.app.launch_hidden("hidden init prompt".to_string());
    // Wait for the TurnStart upload while the turn is still open.
    let start = wait_hub_event(&mut hub, |ev| matches!(ev, HubEvent::TurnStart)).await;
    assert_eq!(
        start.session_id, registered,
        "the launch publishes under the id the connection registered"
    );
    let epoch = start.producer_epoch.clone();

    h.wait_for("hidden turn done", |msg| matches!(msg, TurnMsg::Done(_)))
        .await;
    h.save_drain().await;

    let real_id = h
        .app
        .state()
        .id
        .clone()
        .expect("autosave minted the real session id");
    // Read the name from the session's state: `build_hub_registration` mints
    // and stores an id now, so it is no longer a pure read.
    let expected_name = h.app.state().name.clone();
    assert_ne!(real_id, registered);
    assert_eq!(
        h.app.state().hub_id.as_deref(),
        Some(registered.as_str()),
        "the first prompt keeps the hub id the conversation registered with"
    );

    let mut uploads = Vec::new();
    loop {
        let upload = tokio::time::timeout(std::time::Duration::from_secs(10), hub.event_rx.recv())
            .await
            .expect("hub uploads within timeout")
            .expect("hub event channel open");
        let done = matches!(upload.event, HubEvent::TurnEnd { .. });
        uploads.push(upload);
        if done {
            break;
        }
    }
    // The session id never changed, so every upload stays on the registered id
    // under its one producer epoch, with sequence numbers continuing rather
    // than restarting under a new record.
    assert!(
        uploads.iter().all(|upload| upload.session_id == registered),
        "post-autosave events keep the registered id: {uploads:?}"
    );
    assert!(
        uploads.iter().all(|upload| upload.producer_epoch == epoch),
        "the same id keeps its producer epoch: {uploads:?}"
    );
    let seqs: Vec<u64> = uploads.iter().map(|upload| upload.seq).collect();
    let expected: Vec<u64> = (seqs[0]..=seqs[0] + seqs.len() as u64 - 1).collect();
    assert_eq!(
        seqs, expected,
        "the id's sequence continues without a restart"
    );
    assert!(
        uploads.iter().any(|upload| matches!(
            upload.event,
            HubEvent::StatusUpdate {
                run_state: HubRunState::Idle,
                ..
            }
        )),
        "the settled turn publishes its idle status: {uploads:?}"
    );
    let turn_end = uploads.last().expect("turn end upload");
    assert_eq!(turn_end.event, HubEvent::TurnEnd { error: None });
    assert_eq!(turn_end.seq, *seqs.last().expect("a last seq"));

    let reg = hub
        .wait_registration(|reg| reg.session_id == registered && reg.run_state == HubRunState::Idle)
        .await;
    assert_eq!(reg.session_id, registered);
    assert_eq!(reg.session_name, expected_name);
    let state_name = h.app.state().name.clone();
    if !state_name.trim().is_empty() {
        assert_eq!(reg.session_name, state_name);
    }
    assert_eq!(hub.latest_registration(), Some(reg));
}

#[tokio::test]
async fn hub_local_cancel_publishes_idle_status_and_turn_end() {
    use hrdr_agent::hub::{
        HubEvent,
        HubRunState,
    };
    use std::time::Duration;

    let mut h = Harness::new(vec![MockReply::ToolCall {
        name: "slow_marker".to_string(),
        args: "{}".to_string(),
    }])
    .await;
    let marker = h._tmp.path().join("hub-local-cancel-marker");
    assert!(
        h.app
            .agent
            .lock()
            .await
            .register_tool(Arc::new(SlowMarkerTool {
                marker,
                delay: Duration::from_secs(30),
            }))
    );
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;

    let before = hub.registration_count();
    h.type_str("start slow");
    h.press(KeyCode::Enter);
    h.await_tool_start("slow_marker").await;
    assert!(h.app.running());
    hub.wait_registration_count(before + 1).await;
    let running = hub.latest_registration().expect("running registration");
    assert_eq!(running.run_state, HubRunState::Running);
    let _ = wait_hub_event(&mut hub, |ev| matches!(ev, HubEvent::TurnStart)).await;

    // Local Ctrl+C cancels the active turn.
    h.ctrl('c');
    assert!(!h.app.running(), "local cancel stops the turn");
    assert!(h.app.turn_handle.is_none());

    let mut after_cancel = Vec::new();
    loop {
        let upload = tokio::time::timeout(Duration::from_secs(10), hub.event_rx.recv())
            .await
            .expect("cancel events within timeout")
            .expect("hub event channel open");
        let done = matches!(upload.event, HubEvent::TurnEnd { .. });
        after_cancel.push(upload);
        if done {
            break;
        }
    }
    assert!(
        after_cancel.iter().any(|upload| matches!(
            upload.event,
            HubEvent::StatusUpdate {
                run_state: HubRunState::Idle,
                ..
            }
        )),
        "cancel publishes an Idle StatusUpdate: {after_cancel:?}"
    );
    let end = after_cancel.last().expect("turn end upload");
    assert_eq!(end.event, HubEvent::TurnEnd { error: None });
    let reg = hub
        .wait_registration(|reg| {
            reg.session_id == end.session_id && reg.run_state == HubRunState::Idle
        })
        .await;
    assert_eq!(reg.run_state, HubRunState::Idle);
}

#[tokio::test]
async fn hub_metadata_changes_publish_registration_and_status_update_without_duplicates() {
    use hrdr_agent::hub::{
        HubEvent,
        HubRunState,
    };

    let mut h = Harness::new(vec![]).await;
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;

    // /rename updates the registration name and emits a StatusUpdate.
    let before = hub.registration_count();
    h.submit("/rename Demo Renamed").await;
    let reg = hub
        .wait_registration(|reg| reg.session_name == "Demo Renamed")
        .await;
    assert_eq!(reg.session_name, "Demo Renamed");
    assert_eq!(hub.registration_count(), before + 1);
    let status = wait_hub_event(&mut hub, |ev| {
        matches!(
            ev,
            HubEvent::StatusUpdate {
                run_state: HubRunState::Idle,
                ..
            }
        )
    })
    .await;
    assert_eq!(status.session_id, reg.session_id);

    // A no-op sync must not send a duplicate Register or StatusUpdate.
    let count = hub.registration_count();
    h.app.sync_hub_registration();
    assert_eq!(
        hub.registration_count(),
        count,
        "unchanged registration must not be re-sent"
    );
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(200), hub.event_rx.recv())
            .await
            .is_err(),
        "unchanged sync must not emit a StatusUpdate"
    );

    // Model update through TuiHost::set_model_ref.
    {
        use hrdr_app::CommandHost;
        let mut host = super::super::commands::TuiHost {
            app: &mut h.app,
            from_hub: false,
            hub_error: None,
        };
        host.set_model_ref("local://other-model".parse().unwrap());
    }
    let reg = hub
        .wait_registration(|reg| reg.model == "other-model")
        .await;
    assert_eq!(reg.model, "other-model");
    assert_eq!(reg.provider, "local");
    let _ = wait_hub_event(&mut hub, |ev| {
        matches!(
            ev,
            HubEvent::StatusUpdate {
                run_state: HubRunState::Idle,
                ..
            }
        )
    })
    .await;

    // Provider update through TuiHost::set_model_ref.
    {
        use hrdr_app::CommandHost;
        let mut host = super::super::commands::TuiHost {
            app: &mut h.app,
            from_hub: false,
            hub_error: None,
        };
        host.set_model_ref("zen://kimi-k2".parse().unwrap());
    }
    let reg = hub
        .wait_registration(|reg| reg.provider == "zen" && reg.model == "kimi-k2")
        .await;
    assert_eq!(reg.provider, "zen");
    assert_eq!(reg.model, "kimi-k2");
    let _ = wait_hub_event(&mut hub, |ev| {
        matches!(
            ev,
            HubEvent::StatusUpdate {
                run_state: HubRunState::Idle,
                ..
            }
        )
    })
    .await;

    // /cwd updates the registration cwd and cwd-derived name.
    let new = tempfile::tempdir().unwrap();
    let new_path = hrdr_tools::canonical_cwd(new.path()).unwrap();
    hrdr_agent::trust::trust(&new_path, true).expect("record the trust answer");
    h.submit(&format!("/cwd {}", new_path.display())).await;
    let expected_cwd = new_path.display().to_string();
    let reg = hub.wait_registration(|reg| reg.cwd == expected_cwd).await;
    assert_eq!(reg.cwd, expected_cwd);
    let _ = wait_hub_event(&mut hub, |ev| {
        matches!(
            ev,
            HubEvent::StatusUpdate {
                run_state: HubRunState::Idle,
                ..
            }
        )
    })
    .await;
}

#[tokio::test]
async fn hub_clear_new_resume_and_fork_publish_distinct_conversation_ids() {
    use hrdr_agent::hub::HubEvent;

    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![MockReply::Text("hello reply".to_string())]).await;
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;

    // The connection registered the fresh conversation under its own id; the
    // first prompt mints the file id without changing the hub's id.
    let first = hub
        .latest_registration()
        .expect("initial registration")
        .session_id;
    h.type_str("hello");
    h.press(KeyCode::Enter);
    h.wait_for("turn done", |msg| matches!(msg, TurnMsg::Done(_)))
        .await;
    h.save_drain().await;
    let _turn_end = wait_hub_event(&mut hub, |ev| matches!(ev, HubEvent::TurnEnd { .. })).await;
    let saved_id = h.app.state().id.clone().expect("turn minted session id");
    assert_ne!(saved_id, first);
    let ids: Vec<String> = hub
        .registrations_rx
        .borrow()
        .iter()
        .map(|reg| reg.session_id.clone())
        .collect();
    assert!(
        ids.iter().all(|id| id == &first),
        "the first prompt must not re-register the conversation, got {ids:?}"
    );
    assert_eq!(h.app.state().hub_id.as_deref(), Some(first.as_str()));
    let dir_name = h
        .app
        .dir_cwd
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::to_string)
        .expect("cwd basename");

    // /clear starts a new conversation, so the hub sees a fresh id.
    h.submit("/clear").await;
    let cleared = hub.wait_registration(|reg| reg.session_id != first).await;
    assert!(cleared.session_id.starts_with("new-"));
    assert_eq!(cleared.session_name, dir_name);
    assert_eq!(
        h.app.state().hub_id.as_deref(),
        Some(cleared.session_id.as_str())
    );

    // /new <name> names another fresh one: twice in one process gives two
    // different ids, so the old conversation never inherits the new one's.
    h.submit("/new Named Session").await;
    let renewed = hub
        .wait_registration(|reg| reg.session_name == "Named Session")
        .await;
    assert_ne!(renewed.session_id, cleared.session_id);
    assert!(renewed.session_id.starts_with("new-"));

    // An old file without the field registers with its file id.
    let cwd = h.app.current_cwd();
    let st = hrdr_app::SessionState {
        name: "Resumed Session".into(),
        cwd: cwd.clone(),
        model: "local://test-model".parse().unwrap(),
        messages: vec![hrdr_agent::Message::user("resumed hello")],
        ..Default::default()
    };
    let outcome = hrdr_app::save_session(&st, true).unwrap().unwrap();
    let resumed_id = outcome.id.clone();
    drop(outcome.open_lock);
    h.submit(&format!("/resume {resumed_id}")).await;
    assert_eq!(h.app.state().id.as_deref(), Some(resumed_id.as_str()));
    assert!(
        h.app.state().hub_id.is_none(),
        "a file written before the field has no hub id"
    );
    let reg = hub
        .wait_registration(|reg| reg.session_id == resumed_id)
        .await;
    assert_eq!(reg.session_id, resumed_id);
    assert_eq!(reg.session_name, "Resumed Session");

    // A saved hub id survives save and resume: the conversation keeps the id
    // the hub has known it by, not the file's.
    let kept_hub_id = "new-0123456789abcdef0123456789abcdef".to_string();
    let st = hrdr_app::SessionState {
        name: "Kept Hub Id".into(),
        cwd: cwd.clone(),
        model: "local://test-model".parse().unwrap(),
        hub_id: Some(kept_hub_id.clone()),
        messages: vec![hrdr_agent::Message::user("kept hello")],
        ..Default::default()
    };
    let outcome = hrdr_app::save_session(&st, true).unwrap().unwrap();
    let kept_file_id = outcome.id.clone();
    drop(outcome.open_lock);
    h.submit(&format!("/resume {kept_file_id}")).await;
    assert_eq!(h.app.state().hub_id.as_deref(), Some(kept_hub_id.as_str()));
    hub.wait_registration(|reg| reg.session_id == kept_hub_id)
        .await;

    // A fork is another conversation on the hub: it drops the source's hub id
    // and registers under its own file id.
    let source_path = hrdr_app::session_file_path(&cwd, &kept_file_id);
    let (fork_id, _fork, fork_lock) =
        hrdr_app::Session::fork(&cwd, &source_path, true).expect("fork of the kept session");
    drop(fork_lock);
    assert_ne!(fork_id, kept_hub_id);
    h.submit(&format!("/resume {fork_id}")).await;
    assert_eq!(h.app.state().id.as_deref(), Some(fork_id.as_str()));
    assert!(
        h.app.state().hub_id.is_none(),
        "a fork starts without the source's hub id"
    );
    hub.wait_registration(|reg| reg.session_id == fork_id).await;
}

/// A prompt sent over the hub connection reaches the session that connection
/// registered — the id the page and the hub know, not the session id the first
/// prompt minted. Commands belong to the connection, not to an address: they
/// keep working across a `/clear`, where the fresh conversation has registered
/// its own id on that same connection.
#[tokio::test]
async fn a_hub_prompt_for_the_conversation_id_reaches_the_session() {
    use hrdr_agent::hub::HubCommand;

    let mut h = Harness::new(vec![MockReply::Text("remote ok".to_string())]).await;
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;

    // Before the first prompt: the hub id is the only id there is.
    let hub_id = hub
        .latest_registration()
        .expect("initial registration")
        .session_id;
    assert!(hub_id.starts_with("new-"));

    let req = hub.send(HubCommand::Prompt {
        text: "reach me".to_string(),
    });
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(ok, "the hub-id prompt was accepted: {err:?}");
    h.pump().await;
    let bodies = h._mock.bodies();
    assert!(
        bodies[0].contains("reach me"),
        "the prompt reached the model through the hub id: {}",
        bodies.join(" | ")
    );

    // The first turn mints the file id; the hub id stays, so the next
    // command — signed for the id captured before that prompt — still
    // reaches this conversation.
    h.pump().await;
    h.save_drain().await;
    let file_id = h.app.state().id.clone().expect("turn minted session id");
    assert_ne!(file_id, hub_id);

    let req = hub.send_for(
        &hub_id,
        HubCommand::Prompt {
            text: "reach me again".to_string(),
        },
    );
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(
        ok,
        "the hub-id prompt still lands after the id mint: {err:?}"
    );
    h.pump().await;
    let bodies = h._mock.bodies();
    assert_eq!(bodies.len(), 2, "one request per prompt");
    assert!(
        bodies[1].contains("reach me again"),
        "the second prompt reached the model: {}",
        bodies[1]
    );

    // After /clear the fresh conversation has a hub id of its own; a command
    // for THAT id reaches the fresh session too. Only a registration /clear
    // itself brought counts: one from before it names the old conversation.
    let pre_clear_ids = hub.registration_ids();
    h.submit("/clear").await;
    let cleared_id = hub
        .wait_registration(|reg| !pre_clear_ids.contains(&reg.session_id))
        .await
        .session_id;
    assert!(cleared_id.starts_with("new-"));
    let req = hub.send_for(
        &cleared_id,
        HubCommand::Prompt {
            text: "reach the fresh one".to_string(),
        },
    );
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(
        ok,
        "the fresh conversation's hub-id prompt was accepted: {err:?}"
    );
    h.pump().await;
    let bodies = h._mock.bodies();
    assert_eq!(bodies.len(), 3, "one request per prompt");
    assert!(
        bodies[2].contains("reach the fresh one"),
        "the prompt reached the fresh conversation's model: {}",
        bodies[2]
    );
}

#[tokio::test]
async fn hub_compaction_publishes_running_then_idle_registration() {
    use hrdr_agent::hub::{
        HubEvent,
        HubRunState,
    };

    let mut h = Harness::new(vec![
        MockReply::Text("first reply".to_string()),
        MockReply::Text("compaction summary".to_string()),
    ])
    .await;
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;
    h.type_str("hello");
    h.press(KeyCode::Enter);
    h.wait_for("turn done", |msg| matches!(msg, TurnMsg::Done(_)))
        .await;
    h.save_drain().await;
    let _ = wait_hub_event(&mut hub, |ev| matches!(ev, HubEvent::TurnEnd { .. })).await;

    let before = hub.registration_count();
    h.app.spawn_compaction(None);
    hub.wait_registration_count(before + 1).await;
    let running = hub
        .latest_registration()
        .expect("compaction running registration");
    assert_eq!(running.run_state, HubRunState::Running);
    let _ = wait_hub_event(&mut hub, |ev| {
        matches!(
            ev,
            HubEvent::StatusUpdate {
                run_state: HubRunState::Running,
                ..
            }
        )
    })
    .await;

    let before_idle = hub.registration_count();
    h.wait_for("compaction completion", |msg| {
        matches!(msg, TurnMsg::Compacted { .. })
    })
    .await;
    hub.wait_registration_count(before_idle + 1).await;
    let idle = hub
        .latest_registration()
        .expect("compaction idle registration");
    assert_eq!(idle.run_state, HubRunState::Idle);
    let _ = wait_hub_event(&mut hub, |ev| {
        matches!(
            ev,
            HubEvent::StatusUpdate {
                run_state: HubRunState::Idle,
                ..
            }
        )
    })
    .await;
}

/// A hub Cancel during a turn with a `/compact` queued drops the `/compact`
/// and names it in the cancel summary.
#[tokio::test]
async fn hub_cancel_names_a_dropped_queued_compact() {
    use hrdr_agent::hub::{
        HubCommand,
        HubEvent,
    };
    use std::time::Duration;

    let mut h = Harness::new(vec![MockReply::ToolCall {
        name: "slow_marker".to_string(),
        args: "{}".to_string(),
    }])
    .await;
    let marker = h._tmp.path().join("hub-cancel-compact-marker");
    assert!(
        h.app
            .agent
            .lock()
            .await
            .register_tool(Arc::new(SlowMarkerTool {
                marker,
                delay: Duration::from_secs(30),
            }))
    );
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;

    h.type_str("start slow");
    h.press(KeyCode::Enter);
    h.await_tool_start("slow_marker").await;
    h.type_str("/compact");
    h.press(KeyCode::Enter);
    assert_eq!(h.app.queued_commands(), 1);

    let req = hub.send(HubCommand::Cancel);
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(ok, "remote cancel acked: {err:?}");
    assert_eq!(h.app.queued_commands(), 0, "the /compact was dropped");
    let notice = wait_hub_event(&mut hub, |event| {
        matches!(event, HubEvent::Notice { message } if message.contains("cancelled active model turn"))
    })
    .await;
    let HubEvent::Notice { message } = notice.event else {
        unreachable!();
    };
    assert!(
        message.contains("dropped 1 queued command(s)"),
        "the notice names the dropped /compact: {message}"
    );
}

#[tokio::test]
async fn hub_cancelling_compaction_syncs_idle_without_unmatched_turn_end() {
    use hrdr_agent::hub::{
        HubEvent,
        HubRunState,
    };
    use std::time::Duration;

    let mut h = Harness::new(vec![MockReply::Text("summary".to_string())]).await;
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;

    // Hold the agent lock so the compaction task stays pending while we cancel.
    let agent = h.app.agent.clone();
    let _lock = agent.lock().await;
    let before = hub.registration_count();
    h.app.spawn_compaction(None);
    hub.wait_registration_count(before + 1).await;
    let running = hub
        .latest_registration()
        .expect("compaction running registration");
    assert_eq!(running.run_state, HubRunState::Running);
    let _ = wait_hub_event(&mut hub, |ev| {
        matches!(
            ev,
            HubEvent::StatusUpdate {
                run_state: HubRunState::Running,
                ..
            }
        )
    })
    .await;

    let before_idle = hub.registration_count();
    h.ctrl('c');
    assert!(
        h.app.turn_handle.is_none(),
        "cancelled compaction handle cleared"
    );
    assert!(!h.app.running());
    hub.wait_registration_count(before_idle + 1).await;
    let idle = hub
        .latest_registration()
        .expect("compaction cancel idle registration");
    assert_eq!(idle.run_state, HubRunState::Idle);
    let _ = wait_hub_event(&mut hub, |ev| {
        matches!(
            ev,
            HubEvent::StatusUpdate {
                run_state: HubRunState::Idle,
                ..
            }
        )
    })
    .await;
    assert!(
        tokio::time::timeout(Duration::from_millis(200), hub.event_rx.recv())
            .await
            .is_err(),
        "cancelling compaction must not emit an unmatched TurnEnd"
    );
    drop(_lock);
}

#[tokio::test]
async fn hub_quit_and_clear_settle_pending_turn_handle_without_running_flag() {
    use hrdr_agent::hub::HubEvent;

    // Local quit (restore_queued=true).
    let mut h = Harness::new(vec![]).await;
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;
    h.app.turn_handle = Some(tokio::spawn(async {}));
    assert!(!h.app.running(), "registry reports no running turn");
    h.app.request_quit_with(true);
    assert!(h.app.should_quit);
    assert!(h.app.turn_handle.is_none());
    let end = wait_hub_event(&mut hub, |ev| matches!(ev, HubEvent::TurnEnd { .. })).await;
    assert_eq!(end.event, HubEvent::TurnEnd { error: None });

    // Local clear (restore_queued=true).
    let mut h = Harness::new(vec![]).await;
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;
    let left_behind = hub
        .latest_registration()
        .expect("initial registration")
        .session_id;
    h.app.turn_handle = Some(tokio::spawn(async {}));
    assert!(!h.app.running(), "registry reports no running turn");
    h.app.clear_all();
    assert!(h.app.turn_handle.is_none());
    // The swap drops the cancelled turn's TurnEnd with the old id's queued
    // events: the conversation left behind goes offline as it stands, and the
    // fresh conversation never ran a turn, so it must not be settled with one.
    let cleared = hub
        .wait_registration(|reg| reg.session_id != left_behind)
        .await;
    assert!(cleared.session_id.starts_with("new-"));
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(300);
    loop {
        match tokio::time::timeout_at(deadline, hub.event_rx.recv()).await {
            Ok(Some(upload)) => assert!(
                !matches!(upload.event, HubEvent::TurnEnd { .. })
                    || upload.session_id != cleared.session_id,
                "the fresh conversation never ran a turn: {upload:?}"
            ),
            Ok(None) => panic!("hub event channel closed"),
            Err(_) => break,
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hub_resume_to_different_cwd_syncs_new_cwd_without_stale_registration() {
    use hrdr_agent::hub::{
        HubEvent,
        HubRunState,
    };

    let mut h = Harness::new(vec![]).await;
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;
    let new_dir = tempfile::tempdir().unwrap();
    let new_cwd = hrdr_tools::canonical_cwd(new_dir.path()).unwrap();
    let old_cwd = h.app.dir_cwd.display().to_string();
    assert_ne!(old_cwd, new_cwd.display().to_string());
    hrdr_agent::trust::trust(&new_cwd, true).expect("record the trust answer");

    let saved = hrdr_app::SessionState {
        name: "Other Cwd".into(),
        cwd: new_cwd.display().to_string(),
        model: "local://test-model".parse().unwrap(),
        messages: vec![hrdr_agent::Message::user("elsewhere")],
        ..Default::default()
    };
    let before = hub.registration_count();
    h.app
        .apply_session("other-cwd".to_string(), hrdr_app::Session::new(saved));
    assert_eq!(h.app.state().id.as_deref(), Some("other-cwd"));
    hub.wait_registration_count(before + 1).await;
    let expected_cwd = new_cwd.display().to_string();
    let reg = hub
        .wait_registration(|reg| reg.session_id == "other-cwd" && reg.cwd == expected_cwd)
        .await;
    assert_eq!(reg.cwd, expected_cwd);
    {
        let history = hub.registrations_rx.borrow();
        for entry in &history[before..] {
            assert_eq!(entry.session_id, "other-cwd");
            assert_eq!(
                entry.cwd, expected_cwd,
                "resume must not publish an intermediate registration with the old cwd"
            );
        }
    }
    let _ = wait_hub_event(&mut hub, |ev| {
        matches!(
            ev,
            HubEvent::StatusUpdate {
                run_state: HubRunState::Idle,
                ..
            }
        )
    })
    .await;
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(200), hub.event_rx.recv())
            .await
            .is_err(),
        "resume must publish one status/registration, not an old-cwd intermediate"
    );
}

/// The TUI end of the hub path: a tool call in a turn is uploaded as its start,
/// its streamed output and its end, in the order the turn ran them.
#[tokio::test]
async fn a_tool_call_in_a_turn_is_uploaded_to_the_hub_as_start_output_and_end() {
    use hrdr_agent::hub::HubEvent;

    let mut h = Harness::new(vec![
        MockReply::ToolCall {
            name: "shell".to_string(),
            args: r#"{"command":"echo hi"}"#.to_string(),
        },
        MockReply::Text("done".to_string()),
    ])
    .await;
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;
    h.submit("run it").await;

    let mut uploaded = Vec::new();
    loop {
        let upload = tokio::time::timeout(std::time::Duration::from_secs(10), hub.event_rx.recv())
            .await
            .expect("hub uploads within timeout")
            .expect("hub event channel open");
        let done = matches!(upload.event, HubEvent::TurnEnd { .. });
        uploaded.push(upload.event);
        if done {
            break;
        }
    }
    let transcript: Vec<String> = uploaded
        .iter()
        .filter_map(|event| match event {
            HubEvent::TurnStart => Some("turn_start".to_string()),
            HubEvent::UserMessage { text } => Some(format!("user_message {text}")),
            HubEvent::ToolStart { id, name, args } => {
                assert!(args.contains("echo hi"), "the call's arguments: {args}");
                Some(format!("tool_start {id} {name}"))
            }
            HubEvent::ToolOutput { id, chunk } => {
                assert!(chunk.contains("hi"), "the call's output: {chunk:?}");
                Some(format!("tool_output {id}"))
            }
            HubEvent::ToolEnd { id, name, ok, .. } => Some(format!("tool_end {id} {name} {ok}")),
            HubEvent::TextDelta { text } => Some(format!("text {text}")),
            HubEvent::TurnEnd { error } => Some(format!("turn_end {error:?}")),
            _ => None,
        })
        .collect();
    assert_eq!(
        transcript,
        [
            "turn_start",
            "user_message run it",
            "tool_start call_0 shell",
            "tool_output call_0",
            "tool_end call_0 shell true",
            "text done",
            "turn_end None",
        ]
    );
}

/// The user messages in one turn's uploads, in order.
fn uploaded_user_messages(events: &[hrdr_agent::hub::HubEvent]) -> Vec<&str> {
    events
        .iter()
        .filter_map(|event| match event {
            hrdr_agent::hub::HubEvent::UserMessage { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

/// A prompt typed in the TUI reaches the hub as the user's own message, once,
/// in the turn it starts.
#[tokio::test]
async fn a_tui_prompt_is_uploaded_to_the_hub_as_one_user_message() {
    let mut h = Harness::new(vec![MockReply::Text("ack".to_string())]).await;
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;

    h.submit("wire the hub").await;
    let uploads = uploads_through_turn_end(&mut hub).await;
    assert_eq!(
        uploaded_user_messages(&uploads),
        ["wire the hub"],
        "one user message for the prompt typed here: {uploads:?}"
    );
}

/// A prompt sent from the hub reaches the hub's own stream as one user message:
/// the TUI's forward of it is the record the page replays after a refresh.
#[tokio::test]
async fn a_hub_prompt_is_uploaded_as_one_user_message() {
    use hrdr_agent::hub::HubCommand;

    let mut h = Harness::new(vec![MockReply::Text("ack".to_string())]).await;
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;

    let req = hub.send(HubCommand::Prompt {
        text: "from the hub".to_string(),
    });
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(ok, "prompt accepted: {err:?}");
    h.pump().await;
    let uploads = uploads_through_turn_end(&mut hub).await;
    assert_eq!(
        uploaded_user_messages(&uploads),
        ["from the hub"],
        "one user message for the hub's prompt: {uploads:?}"
    );
}

/// A prompt typed while a turn runs is queued and delivered mid-turn; it is
/// the user speaking all the same and reaches the hub once, beside the prompt
/// that opened the turn.
#[tokio::test]
async fn a_prompt_steered_mid_turn_is_uploaded_as_one_user_message() {
    use std::time::Duration;

    let mut h = Harness::new(vec![
        MockReply::ToolCall {
            name: "slow_marker".to_string(),
            args: "{}".to_string(),
        },
        MockReply::Text("steered".to_string()),
    ])
    .await;
    let marker = h._tmp.path().join("hub-user-message-steer-marker");
    assert!(
        h.app
            .agent
            .lock()
            .await
            .register_tool(Arc::new(SlowMarkerTool {
                marker,
                delay: Duration::from_millis(500),
            }))
    );
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;

    h.type_str("open the turn");
    h.press(KeyCode::Enter);
    h.await_tool_start("slow_marker").await;
    h.type_str("steer it");
    h.press(KeyCode::Enter);
    h.pump().await;

    let uploads = uploads_through_turn_end(&mut hub).await;
    assert_eq!(
        uploaded_user_messages(&uploads),
        ["open the turn", "steer it"],
        "the opener and the mid-turn steer, each once: {uploads:?}"
    );
}

/// A peer message and a `/goal` harness note enter the main agent's history
/// without the user typing them, so neither is uploaded as a user message.
#[tokio::test]
async fn peer_and_harness_messages_are_not_uploaded_as_user_messages() {
    let mut replies = vec![
        MockReply::Text("noted".to_string()),
        MockReply::Text("goal noted".to_string()),
    ];
    replies.extend((0..4).map(|i| MockReply::Text(format!("spare {i}"))));
    let mut h = Harness::new(replies).await;
    h.render();
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;

    assert_eq!(
        h.app.mailbox.send(queued_peer("build is green")),
        hrdr_agent::messaging::SendStatus::Accepted
    );
    h.app.maybe_deliver_peer();
    assert!(h.app.running(), "the peer arrival wakes the idle agent");
    h.pump().await;
    let peer_uploads = uploads_through_turn_end(&mut hub).await;
    assert!(
        peer_uploads
            .iter()
            .any(|event| matches!(event, hrdr_agent::hub::HubEvent::TurnEnd { .. })),
        "the peer's turn ran: {peer_uploads:?}"
    );
    assert!(
        uploaded_user_messages(&peer_uploads).is_empty(),
        "a peer message is not the user speaking: {peer_uploads:?}"
    );

    h.submit("/goal ship this slice").await;
    let goal_uploads = uploads_through_turn_end(&mut hub).await;
    assert!(
        uploaded_user_messages(&goal_uploads).is_empty(),
        "a harness goal note is not the user speaking: {goal_uploads:?}"
    );
}
