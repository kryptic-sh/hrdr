use super::*;

#[tokio::test]
async fn hub_server_rejects_zero_node_idle_timeout() {
    let mut cfg = HubServerConfig::new(
        loopback_addr(),
        loopback_addr(),
        HubHttpAuth::Bearer("tok".to_string()),
    );
    cfg.node_idle_timeout = Duration::ZERO;
    let err = match HubServer::start(InstallKey::generate(), cfg).await {
        Ok(_) => panic!("zero node_idle_timeout must be rejected"),
        Err(err) => err,
    };
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    assert!(err.to_string().contains("node_idle_timeout"));
}

#[test]
fn hub_server_config_defaults_have_expected_memory_and_session_ceilings() {
    let cfg = HubServerConfig::new(
        loopback_addr(),
        loopback_addr(),
        HubHttpAuth::Bearer("tok".to_string()),
    );
    assert_eq!(DEFAULT_HUB_MAX_CONNECTED_SESSIONS, 256);
    assert_eq!(DEFAULT_HUB_REPLAY_CAPACITY, 500);
    assert_eq!(DEFAULT_HUB_REPLAY_MAX_BYTES, 8 * 1024 * 1024);
    assert_eq!(
        cfg.max_connected_sessions,
        DEFAULT_HUB_MAX_CONNECTED_SESSIONS
    );
    assert_eq!(cfg.replay_capacity, DEFAULT_HUB_REPLAY_CAPACITY);
    assert_eq!(cfg.replay_max_bytes, DEFAULT_HUB_REPLAY_MAX_BYTES);
    assert_eq!(HUB_MAX_PENDING_ACKS, 256);
    assert_eq!(HUB_NODE_COMMAND_QUEUE_CAPACITY, 32);
}

#[tokio::test]
async fn hub_server_start_rejects_invalid_memory_and_session_ceilings_before_binding() {
    let held_listener = TcpListener::bind(loopback_addr())
        .await
        .expect("bind held listener");
    let held_addr = held_listener.local_addr().expect("held listener addr");

    async fn expect_rejected(cfg: HubServerConfig, expected_field: &str) {
        let err = match HubServer::start(InstallKey::generate(), cfg).await {
            Ok(_) => panic!("{expected_field} must be validated before binding"),
            Err(err) => err,
        };
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{expected_field}");
        assert!(
            err.to_string().contains(expected_field),
            "expected {expected_field} in error: {err}"
        );
    }
    let config = || {
        HubServerConfig::new(
            held_addr,
            loopback_addr(),
            HubHttpAuth::Bearer("tok".to_string()),
        )
    };
    let mut cfg = config();
    cfg.replay_max_bytes = HUB_EVENT_MAX_BYTES - 1;
    expect_rejected(cfg, "replay_max_bytes").await;
    let mut cfg = config();
    cfg.replay_capacity = 0;
    expect_rejected(cfg, "replay_capacity").await;
    let mut cfg = config();
    cfg.max_connected_sessions = 0;
    expect_rejected(cfg, "max_connected_sessions").await;
}

#[tokio::test]
async fn silent_node_expires_after_idle_timeout_and_commands_return_409() {
    let hub_key = InstallKey::generate();
    let node_key = InstallKey::generate();
    let fp = node_fingerprint(&node_key);
    let token = generate_hub_bearer_token();
    let mut cfg = config_allowing_nodes(HubHttpAuth::Bearer(token.clone()), [fp.clone()]);
    cfg.node_idle_timeout = Duration::from_secs(1);
    let server = HubServer::start(hub_key, cfg)
        .await
        .expect("start hub server");
    let http = http_client();
    let base_url = format!("http://{}", server.http_addr());
    let hub_id = derive_hub_session_id(&fp, "sess-idle");

    let mut raw = connect_raw_node(&server, &node_key).await;
    write_frame(
        &mut raw,
        &HubFrame::Register(sample_registration("sess-idle")),
    )
    .await;
    wait_for_sessions(&http, &base_url, &token, |list| {
        list.len() == 1 && list[0].connected && list[0].hub_session_id == hub_id
    })
    .await;
    expect_register_accepted(&mut raw).await;

    // Keep the TCP link open, deliver one command, then never ack and stay
    // silent: the per-frame idle deadline must expire the node and fail the
    // pending acknowledgement promptly with 409 (not the 10s ack timeout).
    let prompt_task = spawn_post_command(
        &http,
        format!("{base_url}/api/sessions/{hub_id}/prompt"),
        &token,
        Some(json!({ "text": "never acked" })),
    );
    let delivered = timeout(
        Duration::from_secs(5),
        raw.read_frame(Duration::from_secs(5)),
    )
    .await
    .expect("command delivered within timeout")
    .expect("read command frame");
    assert!(matches!(delivered, HubFrame::Command(_)));

    let started = std::time::Instant::now();
    let resp = timeout(Duration::from_secs(3), prompt_task)
        .await
        .expect("idle timeout must fail pending ack promptly")
        .expect("prompt task");
    assert_eq!(
        resp.status().as_u16(),
        409,
        "idle-timeout pending ack failure must be 409"
    );
    let body: Value = resp.json().await.expect("error json");
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|error| error.contains("disconnected")),
        "unexpected error body: {body}"
    );
    assert!(
        started.elapsed() < HUB_COMMAND_ACK_TIMEOUT,
        "idle-timeout pending ack failure must not wait for the ack timeout"
    );

    let offline = timeout(Duration::from_secs(3), async {
        loop {
            let list = fetch_sessions(&http, &base_url, &token).await;
            if list
                .iter()
                .any(|summary| summary.hub_session_id == hub_id && !summary.connected)
            {
                break list;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("silent node must expire after idle timeout");
    let summary = offline
        .into_iter()
        .find(|summary| summary.hub_session_id == hub_id)
        .expect("offline session summary");
    assert_eq!(summary.run_state, HubRunState::Offline);
    assert_eq!(server.metrics().node_idle_timeouts, 1);

    let started = std::time::Instant::now();
    let resp = http
        .post(format!("{base_url}/api/sessions/{hub_id}/prompt"))
        .header("Authorization", format!("Bearer {token}"))
        .json(&json!({ "text": "hello" }))
        .send()
        .await
        .expect("POST prompt");
    assert_eq!(resp.status().as_u16(), 409, "offline session must be 409");
    let body: Value = resp.json().await.expect("error json");
    assert_eq!(body["error"], "session is offline");
    assert!(
        started.elapsed() < HUB_COMMAND_ACK_TIMEOUT,
        "offline command must not wait for the ack timeout"
    );
    drop(raw);
    drop(server);
}

#[tokio::test]
async fn heartbeat_prevents_node_idle_expiry() {
    let hub_key = InstallKey::generate();
    let node_key = InstallKey::generate();
    let fp = node_fingerprint(&node_key);
    let token = generate_hub_bearer_token();
    let mut cfg = config_allowing_nodes(HubHttpAuth::Bearer(token.clone()), [fp.clone()]);
    cfg.node_idle_timeout = Duration::from_secs(1);
    let server = HubServer::start(hub_key, cfg)
        .await
        .expect("start hub server");
    let http = http_client();
    let base_url = format!("http://{}", server.http_addr());
    let hub_id = derive_hub_session_id(&fp, "sess-heartbeat");

    let mut raw = connect_raw_node(&server, &node_key).await;
    write_frame(
        &mut raw,
        &HubFrame::Register(sample_registration("sess-heartbeat")),
    )
    .await;
    wait_for_sessions(&http, &base_url, &token, |list| {
        list.len() == 1 && list[0].connected && list[0].hub_session_id == hub_id
    })
    .await;

    // Repeated heartbeats reset the per-frame idle deadline well past it.
    for _ in 0..50 {
        sleep(Duration::from_millis(25)).await;
        write_frame(
            &mut raw,
            &HubFrame::Heartbeat {
                session_id: "sess-heartbeat".to_string(),
                run_state: HubRunState::Running,
                ts: unix_now_secs(),
            },
        )
        .await;
    }
    let sessions = fetch_sessions(&http, &base_url, &token).await;
    assert_eq!(sessions.len(), 1);
    assert!(
        sessions[0].connected,
        "heartbeats must keep the session connected past the idle timeout"
    );
    assert_eq!(sessions[0].run_state, HubRunState::Running);

    // Once heartbeats stop, the idle timeout still expires the node.
    let offline = timeout(Duration::from_secs(3), async {
        loop {
            let list = fetch_sessions(&http, &base_url, &token).await;
            if list
                .iter()
                .any(|summary| summary.hub_session_id == hub_id && !summary.connected)
            {
                break list;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("node must expire after heartbeats stop");
    assert_eq!(offline[0].run_state, HubRunState::Offline);
    assert_eq!(server.metrics().node_idle_timeouts, 1);
}

#[tokio::test]
async fn abrupt_disconnect_marks_offline_promptly_and_fails_pending_ack_with_409() {
    let hub_key = InstallKey::generate();
    let node_key = InstallKey::generate();
    let fp = node_fingerprint(&node_key);
    let token = generate_hub_bearer_token();
    let mut cfg = config_allowing_nodes(HubHttpAuth::Bearer(token.clone()), [fp.clone()]);
    // Much longer than the test's promptness bound: disconnect detection
    // must not wait for the idle timeout.
    cfg.node_idle_timeout = Duration::from_secs(30);
    let server = HubServer::start(hub_key, cfg)
        .await
        .expect("start hub server");
    let http = http_client();
    let base_url = format!("http://{}", server.http_addr());
    let hub_id = derive_hub_session_id(&fp, "sess-abrupt");

    let mut raw = connect_raw_node(&server, &node_key).await;
    write_frame(
        &mut raw,
        &HubFrame::Register(sample_registration("sess-abrupt")),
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
        Some(json!({ "text": "never acked" })),
    );
    let delivered = timeout(
        Duration::from_secs(5),
        raw.read_frame(Duration::from_secs(5)),
    )
    .await
    .expect("command delivered within timeout")
    .expect("read command frame");
    assert!(
        matches!(delivered, HubFrame::Command(_)),
        "expected Command frame, got {delivered:?}"
    );

    let started = std::time::Instant::now();
    drop(raw);
    let resp = timeout(Duration::from_secs(2), prompt_task)
        .await
        .expect("pending ack must fail promptly on disconnect")
        .expect("prompt task");
    assert_eq!(resp.status().as_u16(), 409, "disconnect ack failure is 409");
    let body: Value = resp.json().await.expect("error json");
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|error| error.contains("disconnected")),
        "unexpected error body: {body}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "pending ack failure must not wait for the 30s idle timeout"
    );

    let offline = timeout(Duration::from_secs(2), async {
        loop {
            let list = fetch_sessions(&http, &base_url, &token).await;
            if list
                .iter()
                .any(|summary| summary.hub_session_id == hub_id && !summary.connected)
            {
                break list;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("abruptly disconnected node must go offline promptly");
    assert_eq!(offline[0].run_state, HubRunState::Offline);
}

#[tokio::test]
async fn hub_writer_write_failure_breaks_connection_and_fails_pending_ack() {
    let hub_key = InstallKey::generate();
    let node_key = InstallKey::generate();
    let hub_noise_keypair = hub_key.noise_keypair();
    let hub_noise_public_b64 = hub_noise_keypair.public_key_b64();
    let fp = node_fingerprint(&node_key);
    let state = Arc::new(HubServerState {
        install_key: hub_key,
        hub_noise_keypair,
        http_auth: HubHttpAuth::Bearer("tok".to_string()),
        allowed_node_fingerprints: HashSet::from([fp.clone()]),
        node_idle_timeout: Duration::from_secs(30),
        max_connected_sessions: DEFAULT_HUB_MAX_CONNECTED_SESSIONS,
        replay_capacity: DEFAULT_HUB_REPLAY_CAPACITY,
        replay_max_bytes: DEFAULT_HUB_REPLAY_MAX_BYTES,
        durable: None,
        build_version: HubBuildVersion::default(),
        metrics: HubServerMetricCounters::default(),
        active_connections: AtomicUsize::new(0),
        connections_drained: Notify::new(),
        sessions: Mutex::new(HashMap::new()),
        pending_acks: Mutex::new(HashMap::new()),
        next_connection_id: AtomicU64::new(1),
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let accept_state = Arc::clone(&state);
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let conn_task = tokio::spawn(async move {
        let (sock, _) = listener.accept().await.unwrap();
        let _ = sock.set_nodelay(true);
        handle_node_connection(sock, accept_state, shutdown_rx).await;
    });

    let tcp = TcpStream::connect(addr).await.unwrap();
    let hub_noise_pk = decode_noise_public_key(&hub_noise_public_b64).unwrap();
    let mut raw = noise_connect_to_hub(
        tcp,
        &node_key.noise_keypair(),
        &hub_noise_pk,
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    write_frame(
        &mut raw,
        &HubFrame::Register(sample_registration("sess-write-fail")),
    )
    .await;
    let hub_id = derive_hub_session_id(&fp, "sess-write-fail");
    let (connection_id, cmd_tx) = timeout(Duration::from_secs(2), async {
        loop {
            let found = {
                let sessions = state.sessions.lock().unwrap();
                sessions.get(&hub_id).and_then(|record| {
                    if record.connected {
                        record
                            .command_tx
                            .clone()
                            .map(|tx| (record.connection_id, tx))
                    } else {
                        None
                    }
                })
            };
            if let Some(found) = found {
                break found;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("node registered");

    let request_id = "dddddddddddddddddddddddddddddddd".to_string();
    let (ack_tx, ack_rx) = oneshot::channel();
    state.pending_acks.lock().unwrap().insert(
        request_id.clone(),
        PendingAck {
            connection_id,
            tx: ack_tx,
        },
    );
    // A command that cannot be framed locally makes the writer task fail
    // while the node's reader stays open and silent (no peer EOF).
    let oversized = SignedHubCommand::new_signed(
        &state.install_key,
        request_id,
        unix_now_secs(),
        "sess-write-fail",
        HubCommand::Prompt {
            text: "x".repeat(HUB_FRAME_MAX_BYTES + 1024),
        },
    );
    cmd_tx.try_send(oversized).unwrap();

    let started = std::time::Instant::now();
    let ack_result = timeout(Duration::from_secs(2), ack_rx)
        .await
        .expect("pending ack fails promptly on writer error");
    assert!(
        ack_result.is_err(),
        "pending ack sender must be dropped when the writer fails"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "writer failure must break the link before the 30s idle timeout"
    );
    timeout(Duration::from_secs(2), async {
        loop {
            let offline = state
                .sessions
                .lock()
                .unwrap()
                .get(&hub_id)
                .is_some_and(|record| !record.connected);
            if offline {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("writer failure must mark the session offline");
    assert!(state.pending_acks.lock().unwrap().is_empty());
    timeout(Duration::from_secs(2), conn_task)
        .await
        .expect("connection task exits after writer failure")
        .expect("connection task result");
    drop(raw);
}

#[tokio::test]
async fn shutdown_stops_accepting_and_closes_active_sse_streams() {
    let hub_key = InstallKey::generate();
    let node_key = InstallKey::generate();
    let node_fp = node_fingerprint(&node_key);
    let token = generate_hub_bearer_token();
    let server = HubServer::start(
        hub_key,
        config_allowing_nodes(HubHttpAuth::Bearer(token.clone()), [node_fp.clone()]),
    )
    .await
    .expect("start hub server");
    let node_addr = server.node_addr();
    let http_addr = server.http_addr();
    let client_cfg = HubClientConfig {
        addr: node_addr.to_string(),
        hub_fingerprint: server.hub_fingerprint().to_string(),
        hub_public_key: server.hub_public_key_b64().to_string(),
        hub_noise_public_key: server.hub_noise_public_key_b64().to_string(),
    };
    let mut node = HubClient::start(node_key, client_cfg, sample_registration("sess-shutdown"));
    wait_until_connected(&node).await;
    let hub_id = derive_hub_session_id(&node_fp, "sess-shutdown");

    let mut sse_reader = open_sse_stream(http_addr, &hub_id, &token).await;
    let http = http_client();
    let base_url = format!("http://{http_addr}");
    let prompt_task = spawn_post_command(
        &http,
        format!("{base_url}/api/sessions/{hub_id}/prompt"),
        &token,
        Some(json!({ "text": "pending prompt" })),
    );
    let pending_command = timeout(Duration::from_secs(5), node.recv_command())
        .await
        .expect("node receives prompt")
        .expect("command channel open");

    server.shutdown(Duration::from_secs(5)).await;

    let prompt_resp = timeout(Duration::from_secs(5), prompt_task)
        .await
        .expect("in-flight prompt completes on shutdown")
        .expect("prompt task");
    assert_eq!(prompt_resp.status().as_u16(), 503);
    let body = prompt_resp.text().await.expect("prompt response body");
    assert!(body.contains("hub is shutting down"), "{body}");

    let mut line = String::new();
    let read = timeout(Duration::from_secs(5), sse_reader.read_line(&mut line))
        .await
        .expect("SSE stream closes on shutdown");
    assert_eq!(read.expect("read SSE EOF"), 0, "expected EOF, got {line:?}");

    for addr in [node_addr, http_addr] {
        let connect = timeout(Duration::from_secs(2), TcpStream::connect(addr)).await;
        assert!(
            !matches!(connect, Ok(Ok(_))),
            "listener at {addr} must refuse new connections after shutdown"
        );
    }
    drop(pending_command);
    drop(node);
}

#[tokio::test]
async fn shutdown_closes_half_open_node_handshakes_and_idle_http_connections() {
    let server = HubServer::start(
        InstallKey::generate(),
        HubServerConfig::new(
            loopback_addr(),
            loopback_addr(),
            HubHttpAuth::Bearer("tok".to_string()),
        ),
    )
    .await
    .expect("start hub server");
    let node_addr = server.node_addr();
    let http_addr = server.http_addr();
    let mut node_conn = TcpStream::connect(node_addr).await.expect("connect node");
    let mut http_conn = TcpStream::connect(http_addr).await.expect("connect http");
    timeout(Duration::from_secs(5), async {
        loop {
            if server.state.active_connections.load(Ordering::Acquire) == 2 {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("both connections accepted");

    let started = Instant::now();
    server.shutdown(Duration::from_secs(5)).await;
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(2),
        "shutdown took {elapsed:?} with half-open handshake and idle HTTP connection"
    );

    let mut buf = [0u8; 1];
    for (name, conn) in [("node", &mut node_conn), ("http", &mut http_conn)] {
        let read = timeout(Duration::from_secs(2), conn.read(&mut buf))
            .await
            .unwrap_or_else(|_| panic!("{name} connection did not close"));
        assert_eq!(
            read.expect("read closed connection"),
            0,
            "{name} connection should be EOF"
        );
    }
}
