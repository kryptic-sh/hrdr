//! Connecting, acknowledging commands, rejected registrations and the pinned
//! hub fingerprint.

use super::*;

#[tokio::test]
async fn hub_client_connects_over_noise_ik_streams_events_and_dedupes_signed_commands() {
    let hub_key = InstallKey::generate();
    let node_key = InstallKey::generate();
    let expected_node_noise = node_key.noise_keypair().public;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let config = HubClientConfig::for_install_key(addr.to_string(), &hub_key);

    let server = tokio::spawn(async move {
        let (sock, _) = listener.accept().await.unwrap();
        let (mut stream, remote_static) = noise_accept_node(
            sock,
            &hub_key.noise_keypair(),
            |k| *k == expected_node_noise,
            HANG_TIMEOUT,
        )
        .await
        .unwrap();
        assert_eq!(remote_static, expected_node_noise);

        // 1. Receive Register frame.
        let reg_frame = stream.read_frame(HANG_TIMEOUT).await.unwrap();
        match reg_frame {
            HubFrame::Register(reg) => {
                assert_eq!(reg.session_id, "sess-alpha");
                assert_eq!(reg.session_name, "demo");
            }
            other => panic!("expected Register frame, got {other:?}"),
        }
        accept_registration(&mut stream).await;
        expect_child_sync_complete(&mut stream).await;

        // 2. Receive streamed TextDelta event.
        let ev_frame = stream.read_frame(HANG_TIMEOUT).await.unwrap();
        match ev_frame {
            HubFrame::Event(upload) => {
                assert_eq!(upload.seq, 1);
                assert_eq!(upload.session_id, "sess-alpha");
                assert_eq!(upload.producer_epoch.len(), 32);
                assert!(
                    upload
                        .producer_epoch
                        .bytes()
                        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                );
                assert!(!upload.truncated);
                assert_eq!(
                    upload.event,
                    HubEvent::TextDelta {
                        text: "hello hub".to_string()
                    }
                );
            }
            other => panic!("expected Event frame, got {other:?}"),
        }

        // 3. Send a valid signed command, then replay the exact same request_id.
        let cmd = SignedHubCommand::new_signed(
            &hub_key,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            unix_now_secs(),
            "sess-alpha",
            HubCommand::Prompt {
                text: "ping".to_string(),
            },
        );
        stream
            .write_frame(&HubFrame::Command(cmd.clone()), HANG_TIMEOUT)
            .await
            .unwrap();
        let ack1 = stream.read_frame(HANG_TIMEOUT).await.unwrap();
        assert_eq!(
            ack1,
            HubFrame::CommandAck {
                request_id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
                ok: true,
                error: None,
            }
        );

        // Replay same request_id -> must be rejected as duplicate!
        stream
            .write_frame(&HubFrame::Command(cmd), HANG_TIMEOUT)
            .await
            .unwrap();
        let ack2 = stream.read_frame(HANG_TIMEOUT).await.unwrap();
        match ack2 {
            HubFrame::CommandAck {
                request_id,
                ok,
                error,
            } => {
                assert_eq!(request_id, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
                assert!(!ok);
                assert!(
                    error.as_deref().is_some_and(|e| e.contains("duplicate")),
                    "expected duplicate error, got {error:?}"
                );
            }
            other => panic!("expected CommandAck, got {other:?}"),
        }

        // Send a second distinct command (Cancel) to prove the stream stays healthy.
        let cancel = SignedHubCommand::new_signed(
            &hub_key,
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            unix_now_secs(),
            "sess-alpha",
            HubCommand::Cancel,
        );
        stream
            .write_frame(&HubFrame::Command(cancel), HANG_TIMEOUT)
            .await
            .unwrap();
        let ack3 = stream.read_frame(HANG_TIMEOUT).await.unwrap();
        assert_eq!(
            ack3,
            HubFrame::CommandAck {
                request_id: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string(),
                ok: true,
                error: None,
            }
        );
    });

    let mut handle = HubClient::start(node_key, config, sample_registration("sess-alpha"));

    // Wait briefly for Connected status.
    timeout(HANG_TIMEOUT, async {
        loop {
            if handle.status() == HubConnectionStatus::Connected {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("hub client should connect");

    handle.send_event(HubEvent::TextDelta {
        text: "hello hub".to_string(),
    });

    let cmd1 = timeout(HANG_TIMEOUT, handle.recv_command())
        .await
        .expect("should receive first command")
        .expect("command channel open");
    assert_eq!(cmd1.request_id, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
    assert_eq!(
        cmd1.command,
        HubCommand::Prompt {
            text: "ping".to_string()
        }
    );
    cmd1.ack(true, None);

    // Next received command MUST be Cancel (the replayed Prompt was dropped by dedupe).
    let cmd2 = timeout(HANG_TIMEOUT, handle.recv_command())
        .await
        .expect("should receive cancel command")
        .expect("command channel open");
    assert_eq!(cmd2.request_id, "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
    assert_eq!(cmd2.command, HubCommand::Cancel);
    cmd2.ack(true, None);

    server.await.unwrap();
}

#[tokio::test]
async fn hub_client_acks_only_when_called_and_drop_sends_one_failure_ack() {
    let hub_key = InstallKey::generate();
    let node_key = InstallKey::generate();
    let expected_node_noise = node_key.noise_keypair().public;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let config = HubClientConfig::for_install_key(addr.to_string(), &hub_key);
    let (allow_ack_tx, allow_ack_rx) = tokio::sync::oneshot::channel::<()>();

    let server = tokio::spawn(async move {
        let (sock, _) = listener.accept().await.unwrap();
        let (mut stream, _) = noise_accept_node(
            sock,
            &hub_key.noise_keypair(),
            |k| *k == expected_node_noise,
            HANG_TIMEOUT,
        )
        .await
        .unwrap();
        let reg = stream.read_frame(HANG_TIMEOUT).await.unwrap();
        assert!(matches!(reg, HubFrame::Register(_)));
        accept_registration(&mut stream).await;
        expect_child_sync_complete(&mut stream).await;

        let first = SignedHubCommand::new_signed(
            &hub_key,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            unix_now_secs(),
            "sess-ack",
            HubCommand::Prompt {
                text: "ack me".to_string(),
            },
        );
        stream
            .write_frame(&HubFrame::Command(first), HANG_TIMEOUT)
            .await
            .unwrap();
        // No auto-ack: nothing arrives until the caller explicitly acks.
        assert!(
            timeout(
                Duration::from_millis(200),
                stream.read_frame(Duration::from_secs(1))
            )
            .await
            .is_err(),
            "client must not acknowledge a command before the caller does"
        );
        let _ = allow_ack_tx.send(());
        let ack1 = stream.read_frame(HANG_TIMEOUT).await.unwrap();
        assert_eq!(
            ack1,
            HubFrame::CommandAck {
                request_id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
                ok: true,
                error: None,
            }
        );

        let second = SignedHubCommand::new_signed(
            &hub_key,
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            unix_now_secs(),
            "sess-ack",
            HubCommand::Cancel,
        );
        stream
            .write_frame(&HubFrame::Command(second), HANG_TIMEOUT)
            .await
            .unwrap();
        let ack2 = stream.read_frame(HANG_TIMEOUT).await.unwrap();
        assert_eq!(
            ack2,
            HubFrame::CommandAck {
                request_id: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string(),
                ok: false,
                error: Some("command was dropped without acknowledgement".to_string()),
            }
        );
        // Dropping the command sends one failure ack, never a second.
        assert!(
            timeout(
                Duration::from_millis(300),
                stream.read_frame(Duration::from_secs(1))
            )
            .await
            .is_err(),
            "dropped command must not send a duplicate ack"
        );
    });

    let mut handle = HubClient::start(node_key, config, sample_registration("sess-ack"));
    timeout(HANG_TIMEOUT, async {
        loop {
            if handle.status() == HubConnectionStatus::Connected {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("hub client should connect");

    let first = timeout(HANG_TIMEOUT, handle.recv_command())
        .await
        .expect("first command")
        .expect("command channel open");
    assert_eq!(first.request_id, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
    allow_ack_rx.await.expect("server allows ack");
    first.ack(true, None);

    let second = timeout(HANG_TIMEOUT, handle.recv_command())
        .await
        .expect("second command")
        .expect("command channel open");
    assert_eq!(second.request_id, "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
    drop(second);

    server.await.unwrap();
}

#[tokio::test]
async fn hub_client_reports_invalid_registration_without_connecting() {
    let hub_key = InstallKey::generate();
    let config = HubClientConfig::for_install_key("127.0.0.1:1", &hub_key);
    let mut registration = sample_registration("sess-bad");
    registration.session_id =
        "s".repeat(crate::hub::protocol::HUB_REGISTRATION_SESSION_ID_MAX_BYTES + 1);
    let handle = HubClient::start(InstallKey::generate(), config, registration);
    timeout(HANG_TIMEOUT, async {
        loop {
            if let HubConnectionStatus::Reconnecting { last_error, .. } = handle.status()
                && last_error.contains("invalid hub registration")
            {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("invalid registration should be reported without connecting");
    assert_eq!(handle.metrics().reconnect_attempts, 1);
}

#[tokio::test]
async fn hub_client_reports_register_rejection_reason_with_increasing_backoff() {
    let hub_key = InstallKey::generate();
    let node_key = InstallKey::generate();
    let expected_node_noise = node_key.noise_keypair().public;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let config = HubClientConfig::for_install_key(addr.to_string(), &hub_key);
    let reason = "hub connected session cap reached (max 1)".to_string();
    let server_reason = reason.clone();
    // Each connection reports when it was accepted and when its rejection
    // write began; a backoff is measured from one rejection to the next
    // accept, so handshake time under load does not count toward it.
    let (times_tx, mut times_rx) = mpsc::unbounded_channel::<(Instant, Instant)>();
    let (release_tx, release_rx) = oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        // Hold every rejected link open: closing it with the client's
        // unread frames would reset the connection, and a reset can
        // reach the client before the rejection it must report.
        let mut rejected = Vec::new();
        for _ in 0..3 {
            let (sock, _) = listener.accept().await.unwrap();
            let accepted_at = Instant::now();
            let (mut stream, _) = noise_accept_node(
                sock,
                &hub_key.noise_keypair(),
                |k| *k == expected_node_noise,
                HANG_TIMEOUT,
            )
            .await
            .unwrap();
            let reg = stream.read_frame(HANG_TIMEOUT).await.unwrap();
            assert!(matches!(reg, HubFrame::Register(_)));
            let rejected_at = Instant::now();
            stream
                .write_frame(
                    &HubFrame::RegisterRejected {
                        reason: server_reason.clone(),
                    },
                    HANG_TIMEOUT,
                )
                .await
                .unwrap();
            let _ = times_tx.send((accepted_at, rejected_at));
            rejected.push(stream);
        }
        // Keep the listener so the next reconnect stalls in its handshake
        // instead of failing with a new error. That holds the third
        // rejection's status for its backoff plus `HUB_IO_DEADLINE`, when
        // the stalled handshake gives up.
        let _ = release_rx.await;
    });

    let handle = HubClient::start(node_key, config, sample_registration("sess-rejected"));
    let mut times = Vec::new();
    timeout(HANG_TIMEOUT, async {
        while times.len() < 3 {
            times.push(
                times_rx
                    .recv()
                    .await
                    .expect("server records each connection"),
            );
        }
    })
    .await
    .expect("three rejected connections should occur");

    timeout(HANG_TIMEOUT, async {
        loop {
            if let HubConnectionStatus::Reconnecting {
                attempt,
                last_error,
            } = handle.status()
                && attempt == 3
                && last_error.contains(&reason)
            {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("consecutive rejections must increment attempt and keep the reason");
    assert_eq!(handle.metrics().reconnect_attempts, 3);
    let _ = release_tx.send(());
    timeout(HANG_TIMEOUT, server)
        .await
        .expect("server task within timeout")
        .expect("server task");
    let first_delay = times[1].0.saturating_duration_since(times[0].1);
    let second_delay = times[2].0.saturating_duration_since(times[1].1);
    assert!(
        first_delay >= Duration::from_millis(800),
        "first rejection backoff too short: {first_delay:?}"
    );
    assert!(
        second_delay >= Duration::from_millis(1700),
        "second rejection backoff must grow: {second_delay:?}"
    );
    assert!(
        second_delay > first_delay,
        "reconnect delays must increase: {first_delay:?} then {second_delay:?}"
    );
    assert!(
        second_delay <= HUB_RECONNECT_MAX_DELAY + Duration::from_secs(1),
        "reconnect delay must stay bounded: {second_delay:?}"
    );
    drop(handle);
}

#[tokio::test]
async fn hub_client_with_nonempty_outbox_surfaces_register_rejection_reason() {
    let hub_key = InstallKey::generate();
    let node_key = InstallKey::generate();
    let expected_node_noise = node_key.noise_keypair().public;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let config = HubClientConfig::for_install_key(addr.to_string(), &hub_key);
    let reason = "hub connected session cap reached (max 1)".to_string();

    let handle = HubClient::start(
        node_key,
        config,
        sample_registration("sess-outbox-rejected"),
    );
    // The client task has not completed the Noise IK handshake yet, so this
    // event is in the outbox before `Register` is sent.
    handle.send_event(HubEvent::TextDelta {
        text: "queued before rejection".to_string(),
    });
    assert_eq!(handle.metrics().outbox_events, 1);

    let server_reason = reason.clone();
    let (release_tx, release_rx) = oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        let (sock, _) = listener.accept().await.unwrap();
        let (mut stream, _) = noise_accept_node(
            sock,
            &hub_key.noise_keypair(),
            |k| *k == expected_node_noise,
            HANG_TIMEOUT,
        )
        .await
        .unwrap();
        let reg = stream.read_frame(HANG_TIMEOUT).await.unwrap();
        assert!(matches!(reg, HubFrame::Register(_)));
        stream
            .write_frame(
                &HubFrame::RegisterRejected {
                    reason: server_reason,
                },
                HANG_TIMEOUT,
            )
            .await
            .unwrap();
        // Keep the link open, so the queued outbox frames left unread
        // cannot turn a close into a reset that beats the rejection to the
        // client, and keep the listener, so the reconnect stalls in its
        // handshake instead of failing with a new error. That holds the
        // rejection's status for its backoff plus `HUB_IO_DEADLINE`, when
        // the stalled handshake gives up.
        let _ = release_rx.await;
        drop(stream);
    });

    timeout(HANG_TIMEOUT, async {
        loop {
            if let HubConnectionStatus::Reconnecting {
                attempt,
                last_error,
            } = handle.status()
                && attempt == 1
                && last_error.contains(&reason)
            {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("non-empty outbox must not lose the register rejection reason");
    let metrics = handle.metrics();
    assert_eq!(metrics.reconnect_attempts, 1);
    assert_eq!(metrics.outbox_events, 1);
    let _ = release_tx.send(());
    let _ = timeout(HANG_TIMEOUT, server).await;
    drop(handle);
}

#[tokio::test]
async fn hub_client_acceptance_resets_attempt_and_backoff_before_next_rejection() {
    let hub_key = InstallKey::generate();
    let node_key = InstallKey::generate();
    let expected_node_noise = node_key.noise_keypair().public;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let config = HubClientConfig::for_install_key(addr.to_string(), &hub_key);
    let reason = "hub connected session cap reached (max 1)".to_string();
    let server_reason = reason.clone();
    // A backoff is measured from the start of a rejection's write to the
    // next accept, so handshake time under load does not count toward it.
    let (rejected_tx, mut rejected_rx) = mpsc::channel::<Instant>(2);
    let (accepted_tx, mut accepted_rx) = mpsc::channel::<Instant>(2);
    let (observed_tx, observed_rx) = oneshot::channel::<()>();
    let (release_tx, release_rx) = oneshot::channel::<()>();

    let server = tokio::spawn(async move {
        // Hold every rejected link open: closing it with the client's
        // unread frames would reset the connection, and a reset can
        // reach the client before the rejection it must report.
        let mut rejected = Vec::new();

        // Connection 1: reject.
        let (sock, _) = listener.accept().await.unwrap();
        let (mut stream, _) = noise_accept_node(
            sock,
            &hub_key.noise_keypair(),
            |k| *k == expected_node_noise,
            HANG_TIMEOUT,
        )
        .await
        .unwrap();
        let reg = stream.read_frame(HANG_TIMEOUT).await.unwrap();
        assert!(matches!(reg, HubFrame::Register(_)));
        let rejected_at = Instant::now();
        stream
            .write_frame(
                &HubFrame::RegisterRejected {
                    reason: server_reason.clone(),
                },
                HANG_TIMEOUT,
            )
            .await
            .unwrap();
        rejected_tx.send(rejected_at).await.unwrap();
        rejected.push(stream);

        // Connection 2: accept, then reject (resets attempt/backoff before
        // the second rejection).
        let (sock, _) = listener.accept().await.unwrap();
        accepted_tx.send(Instant::now()).await.unwrap();
        let (mut stream, _) = noise_accept_node(
            sock,
            &hub_key.noise_keypair(),
            |k| *k == expected_node_noise,
            HANG_TIMEOUT,
        )
        .await
        .unwrap();
        let reg = stream.read_frame(HANG_TIMEOUT).await.unwrap();
        assert!(matches!(reg, HubFrame::Register(_)));
        stream
            .write_frame(&HubFrame::RegisterAccepted, HANG_TIMEOUT)
            .await
            .unwrap();
        let rejected_at = Instant::now();
        stream
            .write_frame(
                &HubFrame::RegisterRejected {
                    reason: server_reason,
                },
                HANG_TIMEOUT,
            )
            .await
            .unwrap();
        rejected_tx.send(rejected_at).await.unwrap();
        rejected.push(stream);

        // Connection 3: hold the handshake until the test has read the
        // status the second rejection left (the client gives up on it
        // after `HUB_IO_DEADLINE`), then accept and hold so the client
        // settles Connected.
        let (sock, _) = listener.accept().await.unwrap();
        accepted_tx.send(Instant::now()).await.unwrap();
        let _ = observed_rx.await;
        let (mut stream, _) = noise_accept_node(
            sock,
            &hub_key.noise_keypair(),
            |k| *k == expected_node_noise,
            HANG_TIMEOUT,
        )
        .await
        .unwrap();
        let reg = stream.read_frame(HANG_TIMEOUT).await.unwrap();
        assert!(matches!(reg, HubFrame::Register(_)));
        stream
            .write_frame(&HubFrame::RegisterAccepted, HANG_TIMEOUT)
            .await
            .unwrap();
        let _ = release_rx.await;
    });

    let handle = HubClient::start(node_key, config, sample_registration("sess-reset-backoff"));
    let first_rejected = timeout(HANG_TIMEOUT, rejected_rx.recv())
        .await
        .expect("first rejection")
        .expect("rejection time");
    let second_accepted = timeout(HANG_TIMEOUT, accepted_rx.recv())
        .await
        .expect("second connection")
        .expect("connection time");
    let second_rejected = timeout(HANG_TIMEOUT, rejected_rx.recv())
        .await
        .expect("second rejection")
        .expect("rejection time");
    timeout(HANG_TIMEOUT, async {
        loop {
            let metrics = handle.metrics();
            if metrics.reconnect_attempts == 2
                && let HubConnectionStatus::Reconnecting {
                    attempt,
                    last_error,
                } = handle.status()
                && attempt == 1
                && last_error.contains(&reason)
            {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("acceptance must reset attempt before the next rejection");
    let _ = observed_tx.send(());
    let third_accepted = timeout(HANG_TIMEOUT, accepted_rx.recv())
        .await
        .expect("third connection")
        .expect("connection time");
    timeout(HANG_TIMEOUT, async {
        loop {
            if handle.status() == HubConnectionStatus::Connected {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("third connection should be accepted");
    assert_eq!(handle.metrics().reconnect_attempts, 2);

    let first_delay = second_accepted.saturating_duration_since(first_rejected);
    let second_delay = third_accepted.saturating_duration_since(second_rejected);
    assert!(
        first_delay >= Duration::from_millis(800),
        "first rejection backoff too short: {first_delay:?}"
    );
    assert!(
        second_delay >= Duration::from_millis(800),
        "reset initial backoff too short: {second_delay:?}"
    );
    assert!(
        second_delay < HUB_RECONNECT_INITIAL_DELAY.saturating_mul(2),
        "acceptance must reset backoff to the initial delay, not double it: {first_delay:?} then {second_delay:?}"
    );
    let _ = release_tx.send(());
    timeout(HANG_TIMEOUT, server)
        .await
        .expect("server task within timeout")
        .expect("server task");
    drop(handle);
}

#[tokio::test]
async fn hub_client_refuses_mismatched_hub_fingerprint() {
    let actual_hub_key = InstallKey::generate();
    let pinned_other_key = InstallKey::generate();
    let node_key = InstallKey::generate();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    // Server presents `actual_hub_key`, while the client pins `pinned_other_key`.
    let server = tokio::spawn(async move {
        let (sock, _) = listener.accept().await.unwrap();
        let res = noise_accept_node(
            sock,
            &actual_hub_key.noise_keypair(),
            |_| true,
            HANG_TIMEOUT,
        )
        .await;
        // Handshake MUST fail because the client encrypted msg1 to a different static key.
        assert!(
            res.is_err(),
            "mismatched hub key must fail Noise IK handshake"
        );
    });

    let config = HubClientConfig::for_install_key(addr.to_string(), &pinned_other_key);
    let handle = HubClient::start(node_key, config, sample_registration("sess-mismatch"));

    // Client should transition to Reconnecting (never Connected).
    timeout(HANG_TIMEOUT, async {
        loop {
            match handle.status() {
                HubConnectionStatus::Reconnecting { attempt, .. } if attempt >= 1 => break,
                HubConnectionStatus::Connected => {
                    panic!("client must never connect to a mismatched hub key")
                }
                _ => sleep(Duration::from_millis(10)).await,
            }
        }
    })
    .await
    .expect("client should report reconnecting after handshake refusal");

    server.await.unwrap();
    drop(handle);

    // Also verify that even if Noise keys matched, a mismatched fingerprint in config
    // refuses to start connecting at all.
    let bad_config = HubClientConfig {
        addr: addr.to_string(),
        hub_fingerprint: "sha256:0000000000000000000000000000000000000000000000000000000000000000"
            .to_string(),
        hub_public_key: pinned_other_key.public_key_b64(),
        hub_noise_public_key: pinned_other_key.noise_keypair().public_key_b64(),
    };
    let handle2 = HubClient::start(
        InstallKey::generate(),
        bad_config,
        sample_registration("sess-bad-fp"),
    );
    timeout(HANG_TIMEOUT, async {
        loop {
            if let HubConnectionStatus::Reconnecting { last_error, .. } = handle2.status()
                && last_error.contains("fingerprint mismatch")
            {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("config fingerprint mismatch should be refused");
}
