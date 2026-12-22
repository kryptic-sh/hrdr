use super::*;

async fn dispatch_command_response(
    state: &HubServerState,
    hub_id: &str,
    command: HubCommand,
) -> (u16, String) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind dispatch listener");
    let addr = listener.local_addr().expect("dispatch addr");
    let mut client = TcpStream::connect(addr).await.expect("connect dispatch");
    let (mut server_sock, _) = listener.accept().await.expect("accept dispatch");
    let mut access = HttpAccessLog::new(None);
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    dispatch_http_command(
        &mut server_sock,
        &mut access,
        state,
        hub_id,
        command,
        shutdown_rx,
    )
    .await
    .expect("dispatch command");
    drop(server_sock);
    let mut response = String::new();
    client
        .read_to_string(&mut response)
        .await
        .expect("read dispatch response");
    let status = response
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .expect("parse dispatch status");
    (status, response)
}

#[tokio::test]
async fn hub_server_registers_node_streams_sse_replay_and_dispatches_signed_prompt_and_cancel() {
    let hub_key = InstallKey::generate();
    let node_key = InstallKey::generate();
    let expected_node_fp = node_fingerprint(&node_key);
    let expected_hub_id = derive_hub_session_id(&expected_node_fp, "sess-e2e");
    let token = generate_hub_bearer_token();

    let server = HubServer::start(
        hub_key,
        config_allowing_nodes(
            HubHttpAuth::Bearer(token.clone()),
            [expected_node_fp.clone()],
        ),
    )
    .await
    .expect("start hub server");

    let client_cfg = HubClientConfig {
        addr: server.node_addr().to_string(),
        hub_fingerprint: server.hub_fingerprint().to_string(),
        hub_public_key: server.hub_public_key_b64().to_string(),
        hub_noise_public_key: server.hub_noise_public_key_b64().to_string(),
    };
    let mut node = HubClient::start(node_key, client_cfg, sample_registration("sess-e2e"));

    // Wait until the outbound Noise IK client connects and registers.
    timeout(Duration::from_secs(5), async {
        loop {
            if node.status() == HubConnectionStatus::Connected {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("node should connect to hub");

    // Emit one event BEFORE opening SSE so it must arrive via replay.
    node.send_event(HubEvent::TextDelta {
        text: "replayed chunk".to_string(),
    });

    let http = http_client();
    let base_url = format!("http://{}", server.http_addr());

    // Poll GET /api/sessions until the session and its replayed event are visible.
    let sessions = timeout(Duration::from_secs(5), async {
        loop {
            let resp = http
                .get(format!("{base_url}/api/sessions"))
                .header("Authorization", format!("Bearer {token}"))
                .send()
                .await
                .expect("GET /api/sessions");
            assert_eq!(resp.status().as_u16(), 200);
            let list: Vec<HubSessionSummary> = resp.json().await.expect("sessions json");
            if let Some(first) = list.first()
                && first.session_id == "sess-e2e"
                && first.connected
                && first.event_count >= 1
            {
                break list;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("registered session should appear in /api/sessions");

    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].session_id, "sess-e2e");
    assert_eq!(sessions[0].hub_session_id, expected_hub_id);
    assert_eq!(sessions[0].node_fingerprint, expected_node_fp);
    assert_eq!(sessions[0].machine, "devbox");
    assert_eq!(sessions[0].run_state, HubRunState::Idle);
    assert_eq!(sessions[0].event_count, 1);
    let hub_session_id = sessions[0].hub_session_id.clone();

    // Open raw TCP SSE stream with header auth (no query-string token).
    let mut sse_reader = open_sse_stream(server.http_addr(), &hub_session_id, &token).await;

    // Read first SSE event (replayed seq 1).
    let replayed = timeout(
        Duration::from_secs(5),
        read_next_sse_envelope(&mut sse_reader),
    )
    .await
    .expect("receive replayed SSE event");
    assert_eq!(replayed.seq, 1);
    assert_eq!(replayed.session_id, "sess-e2e");
    assert_eq!(
        replayed.event,
        HubEvent::TextDelta {
            text: "replayed chunk".to_string()
        }
    );

    // Emit a second live event while SSE is open and verify it streams live.
    node.send_event(HubEvent::TextDelta {
        text: "live chunk".to_string(),
    });
    let live = timeout(
        Duration::from_secs(5),
        read_next_sse_envelope(&mut sse_reader),
    )
    .await
    .expect("receive live SSE event");
    assert_eq!(live.seq, 2);
    assert_eq!(
        live.event,
        HubEvent::TextDelta {
            text: "live chunk".to_string()
        }
    );

    // Dispatch POST /api/sessions/:hub_session_id/prompt -> verified command + 200 OK ack.
    let prompt_task = spawn_post_command(
        &http,
        format!("{base_url}/api/sessions/{hub_session_id}/prompt"),
        &token,
        Some(json!({ "text": "run cargo test" })),
    );
    let received_prompt = timeout(Duration::from_secs(5), node.recv_command())
        .await
        .expect("node receives prompt command")
        .expect("command channel open");
    assert_eq!(received_prompt.session_id, "sess-e2e");
    assert_eq!(
        received_prompt.command,
        HubCommand::Prompt {
            text: "run cargo test".to_string()
        }
    );
    received_prompt.ack(true, None);

    let prompt_resp = prompt_task.await.expect("prompt task");
    assert_eq!(prompt_resp.status().as_u16(), 200);
    let prompt_ack: HubCommandAckResponse = prompt_resp.json().await.expect("prompt ack json");
    assert!(prompt_ack.ok);
    assert_eq!(prompt_ack.error, None);

    // Dispatch POST /api/sessions/:hub_session_id/cancel -> verified command + 200 OK ack.
    let cancel_task = spawn_post_command(
        &http,
        format!("{base_url}/api/sessions/{hub_session_id}/cancel"),
        &token,
        None,
    );
    let received_cancel = timeout(Duration::from_secs(5), node.recv_command())
        .await
        .expect("node receives cancel command")
        .expect("command channel open");
    assert_eq!(received_cancel.session_id, "sess-e2e");
    assert_eq!(received_cancel.command, HubCommand::Cancel);
    received_cancel.ack(true, None);

    let cancel_resp = cancel_task.await.expect("cancel task");
    assert_eq!(cancel_resp.status().as_u16(), 200);
    let cancel_ack: HubCommandAckResponse = cancel_resp.json().await.expect("cancel ack json");
    assert!(cancel_ack.ok);

    // Disconnect the node and verify the session stays visible as `offline`
    // with its last replay snapshot intact, and prompt returns 409 Conflict.
    drop(node);

    let offline_sessions = timeout(Duration::from_secs(5), async {
        loop {
            let resp = http
                .get(format!("{base_url}/api/sessions"))
                .header("Authorization", format!("Bearer {token}"))
                .send()
                .await
                .expect("GET /api/sessions after disconnect");
            let list: Vec<HubSessionSummary> = resp.json().await.expect("sessions json");
            if let Some(first) = list.first()
                && !first.connected
                && first.run_state == HubRunState::Offline
            {
                break list;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("disconnected session should remain visible as offline");

    assert_eq!(offline_sessions.len(), 1);
    assert_eq!(offline_sessions[0].session_id, "sess-e2e");
    assert_eq!(offline_sessions[0].hub_session_id, expected_hub_id);
    assert_eq!(offline_sessions[0].node_fingerprint, expected_node_fp);
    assert!(!offline_sessions[0].connected);
    assert_eq!(offline_sessions[0].run_state, HubRunState::Offline);
    assert_eq!(offline_sessions[0].event_count, 2);

    let conflict_resp = http
        .post(format!("{base_url}/api/sessions/{hub_session_id}/prompt"))
        .header("Authorization", format!("Bearer {token}"))
        .json(&json!({ "text": "still there?" }))
        .send()
        .await
        .expect("POST prompt to offline session");
    assert_eq!(conflict_resp.status().as_u16(), 409);

    // The node-local slug is not a routing identifier anymore.
    let local_id_resp = http
        .post(format!("{base_url}/api/sessions/sess-e2e/cancel"))
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
        .expect("POST cancel to local session id");
    assert_eq!(local_id_resp.status().as_u16(), 404);

    let missing_resp = http
        .post(format!("{base_url}/api/sessions/unknown-session/cancel"))
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
        .expect("POST cancel to unknown session");
    assert_eq!(missing_resp.status().as_u16(), 404);
}

#[tokio::test]
async fn register_accepted_is_sent_before_concurrently_dispatched_command() {
    let hub_key = InstallKey::generate();
    let node_key = InstallKey::generate();
    let fp = node_fingerprint(&node_key);
    let token = generate_hub_bearer_token();
    let server = HubServer::start(
        hub_key,
        config_allowing_nodes(HubHttpAuth::Bearer(token.clone()), [fp.clone()]),
    )
    .await
    .expect("start hub server");
    let http = http_client();
    let base_url = format!("http://{}", server.http_addr());

    for index in 0..2 {
        let session_id = format!("sess-order-{index}");
        let hub_id = derive_hub_session_id(&fp, &session_id);
        let mut raw = connect_raw_node(&server, &node_key).await;
        write_frame(
            &mut raw,
            &HubFrame::Register(sample_registration(&session_id)),
        )
        .await;
        wait_for_sessions(&http, &base_url, &token, |list| {
            list.iter()
                .any(|summary| summary.hub_session_id == hub_id && summary.connected)
        })
        .await;
        let prompt_task = spawn_post_command(
            &http,
            format!("{base_url}/api/sessions/{hub_id}/prompt"),
            &token,
            Some(json!({ "text": "ordered prompt" })),
        );
        let first = timeout(
            Duration::from_secs(5),
            raw.read_frame(Duration::from_secs(5)),
        )
        .await
        .expect("first node frame within timeout")
        .expect("read first node frame");
        assert!(
            matches!(first, HubFrame::RegisterAccepted),
            "RegisterAccepted must precede any command, got {first:?}"
        );
        let second = timeout(
            Duration::from_secs(5),
            raw.read_frame(Duration::from_secs(5)),
        )
        .await
        .expect("command frame within timeout")
        .expect("read command frame");
        let HubFrame::Command(cmd) = second else {
            panic!("expected Command after Accept, got {second:?}");
        };
        assert_eq!(cmd.session_id, session_id);
        write_frame(
            &mut raw,
            &HubFrame::CommandAck {
                request_id: cmd.request_id,
                ok: true,
                error: None,
            },
        )
        .await;
        let resp = timeout(Duration::from_secs(5), prompt_task)
            .await
            .expect("prompt response")
            .expect("prompt task");
        assert_eq!(resp.status().as_u16(), 200);
    }
}

#[tokio::test]
async fn hub_server_enforces_capabilities_and_rejects_malformed_approval_and_ask_paths() {
    let hub_key = InstallKey::generate();
    let node_key = InstallKey::generate();
    let fp = node_fingerprint(&node_key);
    let hub_id = derive_hub_session_id(&fp, "sess-caps");
    let token = generate_hub_bearer_token();
    let server = HubServer::start(
        hub_key,
        config_allowing_nodes(HubHttpAuth::Bearer(token.clone()), [fp.clone()]),
    )
    .await
    .expect("start hub server");
    let client_cfg = HubClientConfig {
        addr: server.node_addr().to_string(),
        hub_fingerprint: server.hub_fingerprint().to_string(),
        hub_public_key: server.hub_public_key_b64().to_string(),
        hub_noise_public_key: server.hub_noise_public_key_b64().to_string(),
    };
    let mut reg = sample_registration("sess-caps");
    reg.capabilities.interrupt = false;
    reg.capabilities.ask = false;
    let mut node = HubClient::start(node_key, client_cfg, reg);
    wait_until_connected(&node).await;

    let http = http_client();
    let base_url = format!("http://{}", server.http_addr());
    wait_for_sessions(&http, &base_url, &token, |list| {
        list.len() == 1 && list[0].connected && list[0].hub_session_id == hub_id
    })
    .await;

    // Cancel is rejected with 409 when interrupt capability is off; no command is sent.
    let cancel_resp = http
        .post(format!("{base_url}/api/sessions/{hub_id}/cancel"))
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
        .expect("POST cancel");
    assert_eq!(cancel_resp.status().as_u16(), 409);
    assert!(
        timeout(Duration::from_millis(200), node.recv_command())
            .await
            .is_err(),
        "capability-rejected cancel must not reach the node"
    );

    // AskReply is rejected with 409 when ask capability is off; no command is sent.
    let ask_resp = http
        .post(format!("{base_url}/api/sessions/{hub_id}/ask/ask-req-1"))
        .header("Authorization", format!("Bearer {token}"))
        .json(&json!({ "option": 0 }))
        .send()
        .await
        .expect("POST ask");
    assert_eq!(ask_resp.status().as_u16(), 409);
    assert!(
        timeout(Duration::from_millis(200), node.recv_command())
            .await
            .is_err(),
        "capability-rejected ask reply must not reach the node"
    );

    // Both option and chat_about_it are rejected with 400 before dispatch.
    let both_resp = http
        .post(format!("{base_url}/api/sessions/{hub_id}/ask/ask-req-1"))
        .header("Authorization", format!("Bearer {token}"))
        .json(&json!({ "option": 1, "chat_about_it": true }))
        .send()
        .await
        .expect("POST ask both");
    assert_eq!(both_resp.status().as_u16(), 400);
    assert!(
        timeout(Duration::from_millis(200), node.recv_command())
            .await
            .is_err(),
        "malformed ask reply must not reach the node"
    );

    // The removed approval route is gone: unknown route returns 404.
    let approval_resp = http
        .post(format!("{base_url}/api/sessions/{hub_id}/approval/req-1"))
        .header("Authorization", format!("Bearer {token}"))
        .json(&json!({ "approved": true }))
        .send()
        .await
        .expect("POST approval");
    assert_eq!(approval_resp.status().as_u16(), 404);

    // Prompt is baseline: still delivered and acknowledged.
    let prompt_task = spawn_post_command(
        &http,
        format!("{base_url}/api/sessions/{hub_id}/prompt"),
        &token,
        Some(json!({ "text": "baseline prompt" })),
    );
    let prompt_cmd = timeout(Duration::from_secs(5), node.recv_command())
        .await
        .expect("prompt delivered")
        .expect("command channel open");
    assert_eq!(
        prompt_cmd.command,
        HubCommand::Prompt {
            text: "baseline prompt".to_string()
        }
    );
    prompt_cmd.ack(true, None);
    assert_eq!(
        prompt_task.await.expect("prompt task").status().as_u16(),
        200
    );

    // The removed `steer` flag is an unknown field now: refused with 400
    // before dispatch, never quietly read as a plain prompt.
    let steer_resp = http
        .post(format!("{base_url}/api/sessions/{hub_id}/prompt"))
        .header("Authorization", format!("Bearer {token}"))
        .json(&json!({ "text": "removed flag", "steer": true }))
        .send()
        .await
        .expect("POST prompt with steer");
    assert_eq!(steer_resp.status().as_u16(), 400);
    assert!(
        timeout(Duration::from_millis(200), node.recv_command())
            .await
            .is_err(),
        "a prompt carrying the removed steer flag must not reach the node"
    );
}

#[tokio::test]
async fn hub_http_command_failure_ack_returns_conflict_with_error_json() {
    let hub_key = InstallKey::generate();
    let node_key = InstallKey::generate();
    let fp = node_fingerprint(&node_key);
    let hub_id = derive_hub_session_id(&fp, "sess-reject");
    let token = generate_hub_bearer_token();
    let server = HubServer::start(
        hub_key,
        config_allowing_nodes(HubHttpAuth::Bearer(token.clone()), [fp.clone()]),
    )
    .await
    .expect("start hub server");
    let client_cfg = HubClientConfig {
        addr: server.node_addr().to_string(),
        hub_fingerprint: server.hub_fingerprint().to_string(),
        hub_public_key: server.hub_public_key_b64().to_string(),
        hub_noise_public_key: server.hub_noise_public_key_b64().to_string(),
    };
    let mut node = HubClient::start(node_key, client_cfg, sample_registration("sess-reject"));
    wait_until_connected(&node).await;

    let http = http_client();
    let base_url = format!("http://{}", server.http_addr());
    wait_for_sessions(&http, &base_url, &token, |list| {
        list.len() == 1 && list[0].connected && list[0].hub_session_id == hub_id
    })
    .await;

    let prompt_task = spawn_post_command(
        &http,
        format!("{base_url}/api/sessions/{hub_id}/prompt"),
        &token,
        Some(json!({ "text": "will fail" })),
    );
    let cmd = timeout(Duration::from_secs(5), node.recv_command())
        .await
        .expect("prompt delivered")
        .expect("command channel open");
    cmd.ack(false, Some("rejected by test".to_string()));
    let resp = prompt_task.await.expect("prompt task");
    assert_eq!(resp.status().as_u16(), 409);
    let body: Value = resp.json().await.expect("error json");
    assert_eq!(body["error"], "rejected by test");
}

#[tokio::test]
async fn hub_command_queue_full_returns_503_and_cleans_pending_ack() {
    let state = test_hub_state();
    let (hub_id, _rx) = register_test_session(&state, "sess-queue-full");
    {
        let sessions = state.sessions.lock().unwrap();
        let record = sessions.get(&hub_id).expect("record exists");
        let tx = record.command_tx.clone().expect("command channel");
        for i in 0..HUB_NODE_COMMAND_QUEUE_CAPACITY {
            let cmd = SignedHubCommand::new_signed(
                &state.install_key,
                format!("{i:032x}"),
                unix_now_secs(),
                "sess-queue-full",
                HubCommand::Cancel,
            );
            tx.try_send(cmd).expect("fill command queue");
        }
    }
    let (status, body) = dispatch_command_response(&state, &hub_id, HubCommand::Cancel).await;
    assert_eq!(status, 503, "{body}");
    assert!(body.contains("session command queue full"), "{body}");
    assert!(
        state.pending_acks.lock().unwrap().is_empty(),
        "queue-full send must not leak a pending ack"
    );
    let metrics = state.snapshot_metrics();
    assert_eq!(metrics.command_queue_rejections, 1);
    assert_eq!(metrics.pending_ack_rejections, 0);
}

#[tokio::test]
async fn hub_command_to_closed_channel_returns_409_and_cleans_pending_ack() {
    let state = test_hub_state();
    let (hub_id, rx) = register_test_session(&state, "sess-closed");
    drop(rx);
    let (status, body) = dispatch_command_response(&state, &hub_id, HubCommand::Cancel).await;
    assert_eq!(status, 409, "{body}");
    assert!(body.contains("session is offline"), "{body}");
    assert!(
        state.pending_acks.lock().unwrap().is_empty(),
        "closed send must not leak a pending ack"
    );
    let metrics = state.snapshot_metrics();
    assert_eq!(metrics.command_queue_rejections, 0);
}

#[tokio::test]
async fn hub_pending_ack_cap_returns_503_without_inserting_another_entry() {
    let state = test_hub_state();
    let (hub_id, _rx) = register_test_session(&state, "sess-pending-cap");
    let mut receivers = Vec::with_capacity(HUB_MAX_PENDING_ACKS);
    {
        let mut pending = state.pending_acks.lock().unwrap();
        for i in 0..HUB_MAX_PENDING_ACKS {
            let (tx, rx) = oneshot::channel();
            receivers.push(rx);
            pending.insert(
                format!("pending-{i:032}"),
                PendingAck {
                    connection_id: 1,
                    tx,
                },
            );
        }
    }
    let (status, body) = dispatch_command_response(&state, &hub_id, HubCommand::Cancel).await;
    assert_eq!(status, 503, "{body}");
    assert!(body.contains("too many pending commands"), "{body}");
    assert_eq!(
        state.pending_acks.lock().unwrap().len(),
        HUB_MAX_PENDING_ACKS
    );
    let metrics = state.snapshot_metrics();
    assert_eq!(metrics.pending_ack_rejections, 1);
    assert_eq!(metrics.command_queue_rejections, 0);
    drop(receivers);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dispatch_admission_is_atomic_with_disconnect() {
    let state = Arc::new(test_hub_state());
    let (hub_id, _rx) = register_test_session(&state, "sess-race");

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut client = TcpStream::connect(addr).await.unwrap();
    let (mut server_sock, _) = listener.accept().await.unwrap();

    // Hold pending_acks so dispatch blocks on admission while holding the
    // sessions lock; a concurrent disconnect must serialize behind it.
    let lock_state = Arc::clone(&state);
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let locker = std::thread::spawn(move || {
        let _guard = lock_state.pending_acks.lock().unwrap();
        let _ = held_tx.send(());
        let _ = release_rx.recv();
    });
    held_rx.recv().expect("pending lock thread holds lock");

    let (started_tx, started_rx) = oneshot::channel();
    let dispatch_state = Arc::clone(&state);
    let dispatch_id = hub_id.clone();
    let dispatch = tokio::spawn(async move {
        let _ = started_tx.send(());
        let mut access = HttpAccessLog::new(None);
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        dispatch_http_command(
            &mut server_sock,
            &mut access,
            &dispatch_state,
            &dispatch_id,
            HubCommand::Cancel,
            shutdown_rx,
        )
        .await
    });
    started_rx.await.expect("dispatch task started");
    timeout(Duration::from_secs(2), async {
        loop {
            match state.sessions.try_lock() {
                Err(std::sync::TryLockError::WouldBlock) => break,
                Err(std::sync::TryLockError::Poisoned(_)) => {
                    panic!("sessions lock poisoned")
                }
                Ok(guard) => drop(guard),
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("dispatch must acquire the sessions lock");
    // The old non-atomic path released sessions before blocking on
    // pending admission; the atomic path still holds it here.
    sleep(Duration::from_millis(50)).await;
    assert!(
        matches!(
            state.sessions.try_lock(),
            Err(std::sync::TryLockError::WouldBlock)
        ),
        "dispatch must hold the sessions lock while blocked on pending admission"
    );

    let offline_state = Arc::clone(&state);
    let offline_id = hub_id.clone();
    let offline = tokio::task::spawn_blocking(move || {
        offline_state.mark_connection_offline(&offline_id, 1);
    });
    sleep(Duration::from_millis(20)).await;
    release_tx.send(()).expect("release pending lock");
    locker.join().expect("pending lock thread");

    let dispatch_result = timeout(Duration::from_secs(2), dispatch)
        .await
        .expect("dispatch must not wait for the 10s ack timeout")
        .expect("dispatch task");
    assert!(dispatch_result.is_ok(), "{dispatch_result:?}");
    offline.await.expect("offline task");
    assert!(
        state.pending_acks.lock().unwrap().is_empty(),
        "disconnect must clean up the pending admission"
    );

    let mut response = String::new();
    client
        .read_to_string(&mut response)
        .await
        .expect("read dispatch response");
    assert!(
        response.starts_with("HTTP/1.1 409 Conflict"),
        "unexpected dispatch response: {response}"
    );
}

#[tokio::test]
async fn live_unacked_command_times_out_with_504() {
    let hub_key = InstallKey::generate();
    let node_key = InstallKey::generate();
    let fp = node_fingerprint(&node_key);
    let token = generate_hub_bearer_token();
    let server = HubServer::start(
        hub_key,
        config_allowing_nodes(HubHttpAuth::Bearer(token.clone()), [fp.clone()]),
    )
    .await
    .expect("start hub server");
    let http = http_client();
    let base_url = format!("http://{}", server.http_addr());
    let hub_id = derive_hub_session_id(&fp, "sess-unacked");

    let mut raw = connect_raw_node(&server, &node_key).await;
    write_frame(
        &mut raw,
        &HubFrame::Register(sample_registration("sess-unacked")),
    )
    .await;
    wait_for_sessions(&http, &base_url, &token, |list| {
        list.len() == 1 && list[0].connected && list[0].hub_session_id == hub_id
    })
    .await;
    expect_register_accepted(&mut raw).await;

    let prompt_task = spawn_post_command(
        &http,
        format!("{base_url}/api/sessions/{hub_id}/prompt"),
        &token,
        Some(json!({ "text": "no ack coming" })),
    );
    let delivered = timeout(
        Duration::from_secs(5),
        raw.read_frame(Duration::from_secs(5)),
    )
    .await
    .expect("command delivered within timeout")
    .expect("read command frame");
    assert!(matches!(delivered, HubFrame::Command(_)));

    let resp = timeout(
        HUB_COMMAND_ACK_TIMEOUT + Duration::from_secs(5),
        prompt_task,
    )
    .await
    .expect("live unacked command must time out")
    .expect("prompt task");
    assert_eq!(resp.status().as_u16(), 504);
    let body: Value = resp.json().await.expect("error json");
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|error| error.contains("timed out")),
        "unexpected error body: {body}"
    );
}

#[test]
fn hub_command_kind_labels_each_command() {
    assert_eq!(
        hub_command_kind(&HubCommand::Prompt { text: "x".into() }),
        "prompt"
    );
    assert_eq!(hub_command_kind(&HubCommand::Cancel), "cancel");
    assert_eq!(
        hub_command_kind(&HubCommand::AskReply {
            request_id: "r".into(),
            option: None,
            chat_about_it: false,
        }),
        "ask_reply"
    );
}
