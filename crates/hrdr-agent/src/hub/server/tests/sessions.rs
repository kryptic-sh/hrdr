use super::*;

#[test]
fn derive_hub_session_id_is_deterministic_and_domain_separated() {
    let fp = format!("sha256:{}", "a".repeat(64));
    let id = derive_hub_session_id(&fp, "sess-e2e");
    assert_eq!(
        id,
        "hs_4a12498335a4bc2572f9b647f510214d46b2dbb1300d0436e66b726f052e1dce"
    );
    assert_eq!(id.len(), 67);
    assert!(id.strip_prefix("hs_").is_some_and(
        |hex| hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    ));
    assert_eq!(id, derive_hub_session_id(&fp, "sess-e2e"));
    // Length prefixes keep concatenated inputs unambiguous.
    assert_ne!(
        derive_hub_session_id("ab", "c"),
        derive_hub_session_id("a", "bc")
    );
    assert_ne!(
        derive_hub_session_id(&fp, "sess-e2e"),
        derive_hub_session_id(&fp, "sess-e2f")
    );
    assert_ne!(
        derive_hub_session_id(&fp, "sess-e2e"),
        derive_hub_session_id(&format!("sha256:{}", "b".repeat(64)), "sess-e2e")
    );
}

#[tokio::test]
async fn hub_server_keeps_same_local_slug_sessions_from_two_nodes_distinct() {
    let hub_key = InstallKey::generate();
    let token = generate_hub_bearer_token();
    let node_a_key = InstallKey::generate();
    let node_b_key = InstallKey::generate();
    let fp_a = node_fingerprint(&node_a_key);
    let fp_b = node_fingerprint(&node_b_key);
    assert_ne!(fp_a, fp_b);
    let server = HubServer::start(
        hub_key,
        config_allowing_nodes(
            HubHttpAuth::Bearer(token.clone()),
            [fp_a.clone(), fp_b.clone()],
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

    let hub_a = derive_hub_session_id(&fp_a, "same-slug");
    let hub_b = derive_hub_session_id(&fp_b, "same-slug");
    assert_ne!(hub_a, hub_b);

    let mut node_a = HubClient::start(
        node_a_key,
        client_cfg.clone(),
        sample_registration("same-slug"),
    );
    let mut node_b = HubClient::start(node_b_key, client_cfg, sample_registration("same-slug"));
    wait_until_connected(&node_a).await;
    wait_until_connected(&node_b).await;

    node_a.send_event(HubEvent::TextDelta {
        text: "from node a".to_string(),
    });
    node_b.send_event(HubEvent::TextDelta {
        text: "from node b".to_string(),
    });

    let http = http_client();
    let base_url = format!("http://{}", server.http_addr());
    let sessions = wait_for_sessions(&http, &base_url, &token, |list| {
        list.len() == 2 && list.iter().all(|s| s.connected && s.event_count == 1)
    })
    .await;
    let session_a = sessions
        .iter()
        .find(|s| s.hub_session_id == hub_a)
        .expect("node a session present");
    let session_b = sessions
        .iter()
        .find(|s| s.hub_session_id == hub_b)
        .expect("node b session present");
    assert_eq!(session_a.session_id, "same-slug");
    assert_eq!(session_b.session_id, "same-slug");
    assert_eq!(session_a.node_fingerprint, fp_a);
    assert_eq!(session_b.node_fingerprint, fp_b);
    assert_eq!(session_a.event_count, 1);
    assert_eq!(session_b.event_count, 1);

    // SSE on node A's hub id replays only node A's event.
    let mut sse_a = open_sse_stream(server.http_addr(), &hub_a, &token).await;
    let replayed = timeout(Duration::from_secs(5), read_next_sse_envelope(&mut sse_a))
        .await
        .expect("receive node a replay");
    assert_eq!(replayed.seq, 1);
    assert_eq!(replayed.session_id, "same-slug");
    assert_eq!(
        replayed.event,
        HubEvent::TextDelta {
            text: "from node a".to_string()
        }
    );
    drop(sse_a);

    // Prompt routed by hub id reaches only node A.
    let prompt_task = spawn_post_command(
        &http,
        format!("{base_url}/api/sessions/{hub_a}/prompt"),
        &token,
        Some(json!({ "text": "for node a" })),
    );
    let cmd_a = timeout(Duration::from_secs(5), node_a.recv_command())
        .await
        .expect("node a receives command")
        .expect("node a command channel open");
    assert_eq!(cmd_a.session_id, "same-slug");
    assert_eq!(
        cmd_a.command,
        HubCommand::Prompt {
            text: "for node a".to_string()
        }
    );
    assert!(
        timeout(Duration::from_millis(200), node_b.recv_command())
            .await
            .is_err(),
        "node b must not receive node a's command"
    );
    cmd_a.ack(true, None);
    let prompt_resp = prompt_task.await.expect("prompt task");
    assert_eq!(prompt_resp.status().as_u16(), 200);

    // Cancel routed by hub id reaches only node B.
    let cancel_task = spawn_post_command(
        &http,
        format!("{base_url}/api/sessions/{hub_b}/cancel"),
        &token,
        None,
    );
    let cmd_b = timeout(Duration::from_secs(5), node_b.recv_command())
        .await
        .expect("node b receives command")
        .expect("node b command channel open");
    assert_eq!(cmd_b.session_id, "same-slug");
    assert_eq!(cmd_b.command, HubCommand::Cancel);
    assert!(
        timeout(Duration::from_millis(200), node_a.recv_command())
            .await
            .is_err(),
        "node a must not receive node b's command"
    );
    cmd_b.ack(true, None);
    let cancel_resp = cancel_task.await.expect("cancel task");
    assert_eq!(cancel_resp.status().as_u16(), 200);

    // The node-local slug is rejected as a route identifier.
    let local_resp = http
        .post(format!("{base_url}/api/sessions/same-slug/cancel"))
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
        .expect("POST cancel to local slug");
    assert_eq!(local_resp.status().as_u16(), 404);

    // Disconnecting node A keeps both collision-free records distinct.
    drop(node_a);
    let after = wait_for_sessions(&http, &base_url, &token, |list| {
        list.len() == 2
            && list
                .iter()
                .any(|s| s.hub_session_id == hub_a && !s.connected)
            && list
                .iter()
                .any(|s| s.hub_session_id == hub_b && s.connected)
    })
    .await;
    let offline_a = after
        .iter()
        .find(|s| s.hub_session_id == hub_a)
        .expect("node a record remains offline");
    let online_b = after
        .iter()
        .find(|s| s.hub_session_id == hub_b)
        .expect("node b record remains online");
    assert_eq!(offline_a.session_id, "same-slug");
    assert_eq!(offline_a.node_fingerprint, fp_a);
    assert_eq!(offline_a.run_state, HubRunState::Offline);
    assert_eq!(offline_a.event_count, 1);
    assert_eq!(online_b.session_id, "same-slug");
    assert_eq!(online_b.node_fingerprint, fp_b);
    assert_eq!(online_b.run_state, HubRunState::Idle);
    assert_eq!(online_b.event_count, 1);
    let _ = node_b;
}

#[tokio::test]
async fn hub_server_keeps_hub_session_id_stable_across_reconnect_and_takeover() {
    let hub_key = InstallKey::generate();
    let token = generate_hub_bearer_token();
    let seed = [0x5a; 32];
    let expected_fp = node_fingerprint(&InstallKey::from_bytes(&seed));
    let expected_hub_id = derive_hub_session_id(&expected_fp, "sess-stable");
    let server = HubServer::start(
        hub_key,
        config_allowing_nodes(HubHttpAuth::Bearer(token.clone()), [expected_fp.clone()]),
    )
    .await
    .expect("start hub server");
    let client_cfg = HubClientConfig {
        addr: server.node_addr().to_string(),
        hub_fingerprint: server.hub_fingerprint().to_string(),
        hub_public_key: server.hub_public_key_b64().to_string(),
        hub_noise_public_key: server.hub_noise_public_key_b64().to_string(),
    };

    let first = HubClient::start(
        InstallKey::from_bytes(&seed),
        client_cfg.clone(),
        sample_registration("sess-stable"),
    );
    wait_until_connected(&first).await;
    let http = http_client();
    let base_url = format!("http://{}", server.http_addr());
    let sessions = wait_for_sessions(&http, &base_url, &token, |list| {
        list.len() == 1 && list[0].connected && list[0].hub_session_id == expected_hub_id
    })
    .await;
    assert_eq!(sessions[0].session_id, "sess-stable");
    assert_eq!(sessions[0].node_fingerprint, expected_fp);

    // A reconnect with the same key and slug reuses the same hub identity.
    drop(first);
    wait_for_sessions(&http, &base_url, &token, |list| {
        list.len() == 1 && !list[0].connected && list[0].hub_session_id == expected_hub_id
    })
    .await;
    let mut reconnected = HubClient::start(
        InstallKey::from_bytes(&seed),
        client_cfg.clone(),
        sample_registration("sess-stable"),
    );
    wait_until_connected(&reconnected).await;
    let sessions = wait_for_sessions(&http, &base_url, &token, |list| {
        list.len() == 1 && list[0].connected && list[0].hub_session_id == expected_hub_id
    })
    .await;
    assert_eq!(sessions[0].session_id, "sess-stable");

    let prompt_task = spawn_post_command(
        &http,
        format!("{base_url}/api/sessions/{expected_hub_id}/prompt"),
        &token,
        Some(json!({ "text": "after reconnect" })),
    );
    let cmd = timeout(Duration::from_secs(5), reconnected.recv_command())
        .await
        .expect("reconnected node receives command")
        .expect("command channel open");
    assert_eq!(cmd.session_id, "sess-stable");
    assert_eq!(
        cmd.command,
        HubCommand::Prompt {
            text: "after reconnect".to_string()
        }
    );
    cmd.ack(true, None);
    let prompt_resp = prompt_task.await.expect("prompt task");
    assert_eq!(prompt_resp.status().as_u16(), 200);

    // A replacement connection with the same key and slug takes over the hub record.
    let mut replacement = HubClient::start(
        InstallKey::from_bytes(&seed),
        client_cfg,
        sample_registration("sess-stable"),
    );
    wait_until_connected(&replacement).await;
    let mut got_takeover = false;
    for _ in 0..50 {
        let prompt_task = spawn_post_command(
            &http,
            format!("{base_url}/api/sessions/{expected_hub_id}/prompt"),
            &token,
            Some(json!({ "text": "takeover" })),
        );
        let mut on_replacement = false;
        tokio::select! {
            res = timeout(Duration::from_secs(5), replacement.recv_command()) => {
                if let Ok(Some(cmd)) = res {
                    assert_eq!(cmd.session_id, "sess-stable");
                    if matches!(&cmd.command, HubCommand::Prompt { text } if text == "takeover") {
                        cmd.ack(true, None);
                        on_replacement = true;
                    } else {
                        cmd.ack(false, Some("unexpected prompt".to_string()));
                    }
                }
            }
            res = timeout(Duration::from_secs(5), reconnected.recv_command()) => {
                if let Ok(Some(cmd)) = res {
                    cmd.ack(false, Some("superseded connection owns the route".to_string()));
                }
            }
        }
        let resp = prompt_task.await.expect("takeover prompt task");
        if on_replacement {
            assert_eq!(resp.status().as_u16(), 200);
            got_takeover = true;
            break;
        }
        assert_eq!(resp.status().as_u16(), 409);
        sleep(Duration::from_millis(20)).await;
    }
    assert!(
        got_takeover,
        "replacement connection should receive commands"
    );

    // Dropping the older connection must not mark the replacement's record offline.
    drop(reconnected);
    sleep(Duration::from_millis(150)).await;
    let sessions = wait_for_sessions(&http, &base_url, &token, |list| {
        list.len() == 1 && list[0].connected && list[0].hub_session_id == expected_hub_id
    })
    .await;
    assert_eq!(sessions[0].session_id, "sess-stable");
    assert_eq!(sessions[0].node_fingerprint, expected_fp);

    let prompt_task = spawn_post_command(
        &http,
        format!("{base_url}/api/sessions/{expected_hub_id}/prompt"),
        &token,
        Some(json!({ "text": "after old drop" })),
    );
    let cmd = timeout(Duration::from_secs(5), replacement.recv_command())
        .await
        .expect("replacement node receives command")
        .expect("command channel open");
    assert_eq!(cmd.session_id, "sess-stable");
    assert_eq!(
        cmd.command,
        HubCommand::Prompt {
            text: "after old drop".to_string()
        }
    );
    cmd.ack(true, None);
    let prompt_resp = prompt_task.await.expect("prompt task");
    assert_eq!(prompt_resp.status().as_u16(), 200);
}

#[test]
fn register_session_enqueues_acceptance_before_exposing_command_tx() {
    let state = test_hub_state();
    let fp = node_fingerprint(&state.install_key);
    let (control_tx, mut control_rx) = mpsc::channel(1);
    let (cmd_tx, _cmd_rx) = mpsc::channel(HUB_NODE_COMMAND_QUEUE_CAPACITY);
    let hub_id = state
        .register_session_with_acceptance(
            sample_registration("sess-order"),
            &fp,
            1,
            cmd_tx,
            Some(&control_tx),
        )
        .expect("register with acceptance");
    match control_rx
        .try_recv()
        .expect("acceptance enqueued before registration returns")
    {
        NodeWriterControl::Send(HubFrame::RegisterAccepted) => {}
        _ => panic!("expected RegisterAccepted control frame"),
    }
    assert!(state.sessions.lock().unwrap().contains_key(&hub_id));
}

#[test]
fn register_session_rejects_invalid_registration_without_overwriting() {
    let state = test_hub_state();
    let (hub_id, _rx) = register_test_session(&state, "sess-valid");
    let fp = node_fingerprint(&state.install_key);

    let mut over_cwd = sample_registration("sess-valid");
    over_cwd.session_name = "replacement".to_string();
    over_cwd.cwd = "c".repeat(HUB_REGISTRATION_CWD_MAX_BYTES + 1);
    let (tx_over, _rx_over) = mpsc::channel(HUB_NODE_COMMAND_QUEUE_CAPACITY);
    assert!(state.register_session(over_cwd, &fp, 2, tx_over).is_err());
    {
        let sessions = state.sessions.lock().unwrap();
        let record = sessions.get(&hub_id).expect("record exists");
        assert_eq!(record.connection_id, 1);
        assert_eq!(record.registration.session_name, "demo-session");
        assert_eq!(record.registration.cwd, "/tmp/demo");
        assert_eq!(sessions.len(), 1);
    }

    let mut over_id = sample_registration("x");
    over_id.session_id = "s".repeat(HUB_REGISTRATION_SESSION_ID_MAX_BYTES + 1);
    let (tx_id, _rx_id) = mpsc::channel(HUB_NODE_COMMAND_QUEUE_CAPACITY);
    assert!(state.register_session(over_id, &fp, 2, tx_id).is_err());
    let sessions = state.sessions.lock().unwrap();
    assert_eq!(sessions.len(), 1);
}

#[tokio::test]
async fn hub_server_closes_connection_on_invalid_registration_to_force_reconnect() {
    let hub_key = InstallKey::generate();
    let node_key = InstallKey::generate();
    let fp = node_fingerprint(&node_key);
    let token = generate_hub_bearer_token();
    let server = HubServer::start(
        hub_key,
        config_allowing_nodes(HubHttpAuth::Bearer(token.clone()), [fp]),
    )
    .await
    .expect("start hub server");
    let http = http_client();
    let base_url = format!("http://{}", server.http_addr());

    let mut raw = connect_raw_node(&server, &node_key).await;
    let mut bad = sample_registration("sess-bad");
    bad.session_id = "s".repeat(HUB_REGISTRATION_SESSION_ID_MAX_BYTES + 1);
    write_frame(&mut raw, &HubFrame::Register(bad)).await;
    let rejected = timeout(
        Duration::from_secs(2),
        raw.read_frame(Duration::from_secs(5)),
    )
    .await
    .expect("hub should send RegisterRejected after invalid registration")
    .expect("read rejection frame");
    let HubFrame::RegisterRejected { reason } = rejected else {
        panic!("expected RegisterRejected, got {rejected:?}");
    };
    assert!(
        reason.contains("invalid registration") && reason.contains("session_id"),
        "unexpected rejection reason: {reason}"
    );
    assert_eq!(server.metrics().registrations_rejected, 1);
    let read = timeout(
        Duration::from_secs(2),
        raw.read_frame(Duration::from_secs(5)),
    )
    .await
    .expect("hub should close connection after invalid registration");
    assert!(
        read.is_err(),
        "invalid registration must close the node link for reconnect, got {read:?}"
    );
    let sessions = fetch_sessions(&http, &base_url, &token).await;
    assert!(
        sessions.is_empty(),
        "invalid registration must not create a record: {sessions:?}"
    );
}

#[test]
fn register_session_enforces_connected_cap_without_evicting_and_frees_slot_offline() {
    let mut state = test_hub_state();
    state.max_connected_sessions = 1;
    let (hub_a, _rx_a) = register_test_session(&state, "sess-cap-unit-a");
    let fp = node_fingerprint(&state.install_key);
    let (tx_b, _rx_b) = mpsc::channel(HUB_NODE_COMMAND_QUEUE_CAPACITY);
    let rejection = state
        .register_session(sample_registration("sess-cap-unit-b"), &fp, 2, tx_b)
        .expect_err("second connected session must be rejected at cap");
    let RegisterSessionError::Rejected(reason) = rejection else {
        panic!("expected Rejected, got {rejection:?}");
    };
    assert!(reason.contains("session cap"), "{reason}");
    {
        let sessions = state.sessions.lock().unwrap();
        assert_eq!(sessions.len(), 1);
        assert!(sessions.get(&hub_a).is_some_and(|r| r.connected));
    }
    assert_eq!(state.snapshot_metrics().registrations_rejected, 1);

    state.mark_connection_offline(&hub_a, 1);
    let (tx_b2, _rx_b2) = mpsc::channel(HUB_NODE_COMMAND_QUEUE_CAPACITY);
    let hub_b = state
        .register_session(sample_registration("sess-cap-unit-b"), &fp, 2, tx_b2)
        .expect("offline record must not occupy the connected-session cap");
    {
        let sessions = state.sessions.lock().unwrap();
        assert_eq!(sessions.len(), 2);
        assert!(!sessions.get(&hub_a).expect("a").connected);
        assert!(sessions.get(&hub_b).is_some_and(|r| r.connected));
    }
    assert_eq!(state.snapshot_metrics().registrations_rejected, 1);
}

#[tokio::test]
async fn hub_server_rejects_registration_at_connected_session_cap_without_eviction() {
    let hub_key = InstallKey::generate();
    let node_key = InstallKey::generate();
    let fp = node_fingerprint(&node_key);
    let token = generate_hub_bearer_token();
    let mut cfg = config_allowing_nodes(HubHttpAuth::Bearer(token.clone()), [fp.clone()]);
    cfg.max_connected_sessions = 1;
    let server = HubServer::start(hub_key, cfg)
        .await
        .expect("start capped hub server");
    let http = http_client();
    let base_url = format!("http://{}", server.http_addr());
    let hub_a = derive_hub_session_id(&fp, "sess-cap-a");
    let hub_b = derive_hub_session_id(&fp, "sess-cap-b");

    let mut c1 = connect_raw_node(&server, &node_key).await;
    write_frame(
        &mut c1,
        &HubFrame::Register(sample_registration("sess-cap-a")),
    )
    .await;
    wait_for_sessions(&http, &base_url, &token, |list| {
        list.len() == 1 && list[0].connected && list[0].hub_session_id == hub_a
    })
    .await;

    let mut c2 = connect_raw_node(&server, &node_key).await;
    write_frame(
        &mut c2,
        &HubFrame::Register(sample_registration("sess-cap-b")),
    )
    .await;
    // Send a following frame before reading the rejection so the hub must
    // drain unread peer data instead of resetting the link and losing the
    // rejection frame.
    write_frame(
        &mut c2,
        &HubFrame::Event(HubEventUpload {
            seq: 1,
            ts: unix_now_secs(),
            session_id: "sess-cap-b".to_string(),
            producer_epoch: "epoch-cap-b".to_string(),
            event: HubEvent::TextDelta {
                text: "rejected tail".to_string(),
            },
            child_id: None,
            truncated: false,
        }),
    )
    .await;
    let rejected = timeout(
        Duration::from_secs(2),
        c2.read_frame(Duration::from_secs(5)),
    )
    .await
    .expect("over-cap registration should be rejected")
    .expect("read rejection frame");
    let HubFrame::RegisterRejected { reason } = rejected else {
        panic!("expected RegisterRejected, got {rejected:?}");
    };
    assert!(
        reason.contains("session cap"),
        "unexpected reason: {reason}"
    );
    let closed = timeout(
        Duration::from_secs(2),
        c2.read_frame(Duration::from_secs(5)),
    )
    .await
    .expect("over-cap link should close after rejection");
    assert!(
        closed.is_err(),
        "over-cap registration must close the node link, got {closed:?}"
    );
    assert_eq!(server.metrics().registrations_rejected, 1);

    // The connected session stays registered and functional; nothing was
    // evicted to admit the new session.
    let sessions = fetch_sessions(&http, &base_url, &token).await;
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].hub_session_id, hub_a);
    assert!(sessions[0].connected);
    assert!(
        sessions
            .iter()
            .all(|summary| summary.hub_session_id != hub_b)
    );
    write_frame(
        &mut c1,
        &HubFrame::Event(HubEventUpload {
            seq: 1,
            ts: unix_now_secs(),
            session_id: "sess-cap-a".to_string(),
            producer_epoch: "epoch-cap-a".to_string(),
            event: HubEvent::TextDelta {
                text: "still connected".to_string(),
            },
            child_id: None,
            truncated: false,
        }),
    )
    .await;
    wait_for_sessions(&http, &base_url, &token, |list| {
        list.iter()
            .any(|summary| summary.hub_session_id == hub_a && summary.event_count == 1)
    })
    .await;
}

#[test]
fn superseded_connection_cannot_take_over_a_record_or_mutate_it() {
    let key = InstallKey::generate();
    let fp = fingerprint_from_bytes(&key.noise_keypair().public);
    let noise_keypair = key.noise_keypair();
    let state = HubServerState {
        install_key: key,
        hub_noise_keypair: noise_keypair,
        http_auth: HubHttpAuth::Bearer("tok".to_string()),
        allowed_node_fingerprints: HashSet::new(),
        node_idle_timeout: DEFAULT_HUB_NODE_IDLE_TIMEOUT,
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
    };
    let hub_id = derive_hub_session_id(&fp, "same-slug");
    let (tx_newer, mut rx_newer) =
        mpsc::channel::<SignedHubCommand>(HUB_NODE_COMMAND_QUEUE_CAPACITY);
    let (tx_older, mut rx_older) =
        mpsc::channel::<SignedHubCommand>(HUB_NODE_COMMAND_QUEUE_CAPACITY);

    assert_eq!(
        state
            .register_session(sample_registration("same-slug"), &fp, 2, tx_newer)
            .expect("newer register"),
        hub_id
    );
    // A superseded connection's delayed Register is ignored outright and
    // is not counted as a rejected registration (no rejection frame sent).
    assert!(matches!(
        state.register_session(sample_registration("same-slug"), &fp, 1, tx_older),
        Err(RegisterSessionError::Superseded)
    ));
    assert_eq!(state.snapshot_metrics().registrations_rejected, 0);

    // Equal connection_id (re-registration/update) is allowed.
    let (tx_updated, mut rx_updated) =
        mpsc::channel::<SignedHubCommand>(HUB_NODE_COMMAND_QUEUE_CAPACITY);
    let mut updated = sample_registration("same-slug");
    updated.session_name = "renamed".to_string();
    assert_eq!(
        state
            .register_session(updated, &fp, 2, tx_updated)
            .expect("update register"),
        hub_id
    );

    // Stale connection heartbeat, event, and disconnect are all ignored.
    state.record_heartbeat(&hub_id, HubRunState::Running, 1);
    state.record_event(
        HubEventUpload {
            seq: 1,
            ts: unix_now_secs(),
            session_id: "same-slug".to_string(),
            producer_epoch: "stale-epoch".to_string(),
            event: HubEvent::TextDelta {
                text: "stale".to_string(),
            },
            child_id: None,
            truncated: false,
        },
        &hub_id,
        1,
    );
    state.mark_connection_offline(&hub_id, 1);

    {
        let sessions = state.sessions.lock().unwrap();
        let record = sessions.get(&hub_id).expect("record exists");
        assert_eq!(record.connection_id, 2);
        assert!(record.connected);
        assert_eq!(record.registration.session_name, "renamed");
        assert_eq!(record.registration.run_state, HubRunState::Idle);
        assert_eq!(record.replay.len(), 0);
        record
            .command_tx
            .as_ref()
            .expect("command channel")
            .try_send(SignedHubCommand::new_signed(
                &state.install_key,
                "req-1",
                unix_now_secs(),
                "same-slug",
                HubCommand::Cancel,
            ))
            .expect("send command to active connection");
    }
    assert!(rx_updated.try_recv().is_ok());
    assert!(rx_newer.try_recv().is_err());
    assert!(rx_older.try_recv().is_err());
}

#[tokio::test]
async fn hub_server_ignores_frames_for_a_stale_local_session_after_switching() {
    let hub_key = InstallKey::generate();
    let node_key = InstallKey::generate();
    let fp = node_fingerprint(&node_key);
    let hub_a = derive_hub_session_id(&fp, "sess-a");
    let hub_b = derive_hub_session_id(&fp, "sess-b");
    let token = generate_hub_bearer_token();
    let server = HubServer::start(
        hub_key,
        config_allowing_nodes(HubHttpAuth::Bearer(token.clone()), [fp.clone()]),
    )
    .await
    .expect("start hub server");
    let http = http_client();
    let base_url = format!("http://{}", server.http_addr());

    let mut raw = connect_raw_node(&server, &node_key).await;
    write_frame(&mut raw, &HubFrame::Register(sample_registration("sess-a"))).await;
    wait_for_sessions(&http, &base_url, &token, |list| {
        list.len() == 1 && list[0].connected && list[0].hub_session_id == hub_a
    })
    .await;

    // Switch the connection's active session to B; A becomes an offline
    // record whose connection_id still equals this connection's id.
    write_frame(&mut raw, &HubFrame::Register(sample_registration("sess-b"))).await;
    wait_for_sessions(&http, &base_url, &token, |list| {
        list.len() == 2
            && list
                .iter()
                .any(|s| s.hub_session_id == hub_a && !s.connected)
            && list
                .iter()
                .any(|s| s.hub_session_id == hub_b && s.connected)
    })
    .await;

    let ts = unix_now_secs();
    for stale_session in ["sess-a", "nonexistent"] {
        write_frame(
            &mut raw,
            &HubFrame::Heartbeat {
                session_id: stale_session.to_string(),
                run_state: HubRunState::WaitingAsk,
                ts,
            },
        )
        .await;
        write_frame(
            &mut raw,
            &HubFrame::Event(HubEventUpload {
                seq: 1,
                ts,
                session_id: stale_session.to_string(),
                producer_epoch: "epoch-stale".to_string(),
                event: HubEvent::TextDelta {
                    text: "stale".to_string(),
                },
                child_id: None,
                truncated: false,
            }),
        )
        .await;
    }
    // Ordered after the stale frames on the same connection, so observing
    // it proves they were processed and ignored.
    write_frame(
        &mut raw,
        &HubFrame::Event(HubEventUpload {
            seq: 1,
            ts,
            session_id: "sess-b".to_string(),
            producer_epoch: "epoch-b".to_string(),
            event: HubEvent::TextDelta {
                text: "matching".to_string(),
            },
            child_id: None,
            truncated: false,
        }),
    )
    .await;

    let sessions = wait_for_sessions(&http, &base_url, &token, |list| {
        list.iter()
            .any(|s| s.hub_session_id == hub_b && s.event_count == 1)
    })
    .await;
    let session_a = sessions
        .iter()
        .find(|s| s.hub_session_id == hub_a)
        .expect("stale session A remains offline");
    assert!(!session_a.connected);
    assert_eq!(session_a.run_state, HubRunState::Offline);
    assert_eq!(session_a.event_count, 0);
    let session_b = sessions
        .iter()
        .find(|s| s.hub_session_id == hub_b)
        .expect("active session B present");
    assert!(session_b.connected);
    assert_eq!(session_b.run_state, HubRunState::Idle);
    assert_eq!(session_b.event_count, 1);

    let mut sse_b = open_sse_stream(server.http_addr(), &hub_b, &token).await;
    let replayed = timeout(Duration::from_secs(5), read_next_sse_envelope(&mut sse_b))
        .await
        .expect("receive replay");
    assert_eq!(replayed.seq, 1);
    assert_eq!(replayed.session_id, "sess-b");
    assert_eq!(
        replayed.event,
        HubEvent::TextDelta {
            text: "matching".to_string()
        }
    );
}

#[tokio::test]
async fn hub_server_rejected_register_leaves_owning_connection_session_online() {
    let hub_key = InstallKey::generate();
    let node_key = InstallKey::generate();
    let fp = node_fingerprint(&node_key);
    let hub_a = derive_hub_session_id(&fp, "sess-a");
    let hub_b = derive_hub_session_id(&fp, "sess-b");
    let token = generate_hub_bearer_token();
    let server = HubServer::start(
        hub_key,
        config_allowing_nodes(HubHttpAuth::Bearer(token.clone()), [fp.clone()]),
    )
    .await
    .expect("start hub server");
    let http = http_client();
    let base_url = format!("http://{}", server.http_addr());

    // C1 owns session A; newer C2 owns session B (same node key).
    let mut c1 = connect_raw_node(&server, &node_key).await;
    write_frame(&mut c1, &HubFrame::Register(sample_registration("sess-a"))).await;
    wait_for_sessions(&http, &base_url, &token, |list| {
        list.len() == 1 && list[0].connected && list[0].hub_session_id == hub_a
    })
    .await;
    let mut c2 = connect_raw_node(&server, &node_key).await;
    write_frame(&mut c2, &HubFrame::Register(sample_registration("sess-b"))).await;
    wait_for_sessions(&http, &base_url, &token, |list| {
        list.len() == 2
            && list
                .iter()
                .any(|s| s.hub_session_id == hub_b && s.connected)
    })
    .await;

    // C1 tries to register B, which belongs to the newer C2 and is rejected.
    // Frames sent after it on C1's connection stay ordered behind it.
    write_frame(&mut c1, &HubFrame::Register(sample_registration("sess-b"))).await;
    write_frame(
        &mut c1,
        &HubFrame::Heartbeat {
            session_id: "sess-a".to_string(),
            run_state: HubRunState::Running,
            ts: unix_now_secs(),
        },
    )
    .await;
    write_frame(
        &mut c1,
        &HubFrame::Event(HubEventUpload {
            seq: 1,
            ts: unix_now_secs(),
            session_id: "sess-a".to_string(),
            producer_epoch: "epoch-c1-a".to_string(),
            event: HubEvent::TextDelta {
                text: "from c1 on a".to_string(),
            },
            child_id: None,
            truncated: false,
        }),
    )
    .await;

    let sessions = wait_for_sessions(&http, &base_url, &token, |list| {
        list.iter()
            .any(|s| s.hub_session_id == hub_a && s.event_count == 1)
    })
    .await;
    let session_a = sessions
        .iter()
        .find(|s| s.hub_session_id == hub_a)
        .expect("session A present");
    assert!(
        session_a.connected,
        "rejected register for B must not mark A offline"
    );
    assert_eq!(session_a.run_state, HubRunState::Running);
    assert_eq!(session_a.event_count, 1);
    let session_b = sessions
        .iter()
        .find(|s| s.hub_session_id == hub_b)
        .expect("session B present");
    assert!(session_b.connected);
    assert_eq!(session_b.run_state, HubRunState::Idle);
    assert_eq!(session_b.event_count, 0);
}

#[tokio::test]
async fn hub_server_ignores_superseded_connection_register_events_and_heartbeats() {
    let hub_key = InstallKey::generate();
    let node_key = InstallKey::generate();
    let fp = node_fingerprint(&node_key);
    let hub_id = derive_hub_session_id(&fp, "sess-takeover");
    let token = generate_hub_bearer_token();
    let server = HubServer::start(
        hub_key,
        config_allowing_nodes(HubHttpAuth::Bearer(token.clone()), [fp.clone()]),
    )
    .await
    .expect("start hub server");
    let http = http_client();
    let base_url = format!("http://{}", server.http_addr());

    // Older connection C1 registers the session.
    let mut c1 = connect_raw_node(&server, &node_key).await;
    write_frame(
        &mut c1,
        &HubFrame::Register(sample_registration("sess-takeover")),
    )
    .await;
    wait_for_sessions(&http, &base_url, &token, |list| {
        list.len() == 1 && list[0].connected && list[0].hub_session_id == hub_id
    })
    .await;

    // Newer connection C2 with the same node key and slug takes over.
    let mut c2 = connect_raw_node(&server, &node_key).await;
    write_frame(
        &mut c2,
        &HubFrame::Register(sample_registration("sess-takeover")),
    )
    .await;
    let ts = unix_now_secs();
    write_frame(
        &mut c2,
        &HubFrame::Event(HubEventUpload {
            seq: 1,
            ts,
            session_id: "sess-takeover".to_string(),
            producer_epoch: "epoch-c2".to_string(),
            event: HubEvent::TextDelta {
                text: "replacement".to_string(),
            },
            child_id: None,
            truncated: false,
        }),
    )
    .await;
    wait_for_sessions(&http, &base_url, &token, |list| {
        list.len() == 1 && list[0].event_count == 1
    })
    .await;

    // C1's delayed Register, Heartbeat, and Event must all be ignored.
    expect_register_accepted(&mut c1).await;
    expect_register_accepted(&mut c2).await;
    let mut stale_reg = sample_registration("sess-takeover");
    stale_reg.session_name = "stale-name".to_string();
    stale_reg.run_state = HubRunState::WaitingAsk;
    write_frame(&mut c1, &HubFrame::Register(stale_reg)).await;
    write_frame(
        &mut c1,
        &HubFrame::Heartbeat {
            session_id: "sess-takeover".to_string(),
            run_state: HubRunState::WaitingAsk,
            ts: unix_now_secs(),
        },
    )
    .await;
    write_frame(
        &mut c1,
        &HubFrame::Event(HubEventUpload {
            seq: 1,
            ts: unix_now_secs(),
            session_id: "sess-takeover".to_string(),
            producer_epoch: "epoch-c1-stale".to_string(),
            event: HubEvent::TextDelta {
                text: "stale".to_string(),
            },
            child_id: None,
            truncated: false,
        }),
    )
    .await;

    // Bounded observation window: the stale frames must leave state alone.
    let deadline = tokio::time::Instant::now() + Duration::from_millis(200);
    loop {
        let list = fetch_sessions(&http, &base_url, &token).await;
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].hub_session_id, hub_id);
        assert!(list[0].connected);
        assert_eq!(list[0].event_count, 1, "stale event must be dropped");
        assert_eq!(
            list[0].session_name, "demo-session",
            "stale register must be ignored"
        );
        assert_eq!(
            list[0].run_state,
            HubRunState::Idle,
            "stale heartbeat/register must be ignored"
        );
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        sleep(Duration::from_millis(10)).await;
    }

    // Commands still route to C2 rather than C1.
    let prompt_http = http.clone();
    let prompt_url = format!("{base_url}/api/sessions/{hub_id}/prompt");
    let prompt_token = token.clone();
    let prompt_task = tokio::spawn(async move {
        prompt_http
            .post(prompt_url)
            .header("Authorization", format!("Bearer {prompt_token}"))
            .json(&json!({ "text": "still replacement" }))
            .send()
            .await
            .expect("POST prompt after stale frames")
    });
    let frame = timeout(
        Duration::from_secs(2),
        c2.read_frame(Duration::from_secs(2)),
    )
    .await
    .expect("replacement still receives commands")
    .expect("read command frame");
    let HubFrame::Command(cmd) = frame else {
        panic!("expected command frame");
    };
    assert_eq!(cmd.session_id, "sess-takeover");
    assert_eq!(
        cmd.command,
        HubCommand::Prompt {
            text: "still replacement".to_string()
        }
    );
    write_frame(
        &mut c2,
        &HubFrame::CommandAck {
            request_id: cmd.request_id,
            ok: true,
            error: None,
        },
    )
    .await;
    let resp = prompt_task.await.expect("prompt task");
    assert_eq!(resp.status().as_u16(), 200);

    assert!(
        timeout(
            Duration::from_millis(100),
            c1.read_frame(Duration::from_secs(1))
        )
        .await
        .is_err(),
        "superseded connection must not receive commands"
    );
}
