use tokio::net::TcpListener;

use super::*;
use crate::hub::protocol::{
    HUB_CHILD_ID_MAX_BYTES, HUB_CHILD_LABEL_MAX_BYTES, HUB_EVENT_TEXT_MAX_BYTES,
    HUB_FRAME_MAX_BYTES, HubCapabilities, HubRunState, SignedHubCommand, noise_accept_node,
};

/// Bound on every wait here that should only expire on a real hang. The
/// effective bounds are tighter and owned by the client: a stalled
/// handshake fails after `HUB_IO_DEADLINE`, so a state the server holds
/// for the test lasts that long past its backoff, and a server read that
/// expects frames in strict order sees a heartbeat after
/// `HUB_HEARTBEAT_INTERVAL`.
const HANG_TIMEOUT: Duration = Duration::from_secs(30);

fn sample_registration(session_id: &str) -> HubSessionRegistration {
    HubSessionRegistration {
        session_id: session_id.to_string(),
        session_name: "demo".to_string(),
        machine: "workstation".to_string(),
        cwd: "/tmp/demo".to_string(),
        provider: "openai".to_string(),
        model: "gpt-5".to_string(),
        run_state: HubRunState::Idle,
        capabilities: HubCapabilities::default(),
    }
}

#[test]
fn hub_host_port_accepts_hosts_ipv4_bracketed_ipv6_and_ports() {
    let cases: [(&str, (&str, Option<u16>)); 12] = [
        ("hub.tailnet.ts.net", ("hub.tailnet.ts.net", None)),
        (
            "hub.tailnet.ts.net:9877",
            ("hub.tailnet.ts.net", Some(9877)),
        ),
        (
            "hub-1.tailnet.ts.net:9877",
            ("hub-1.tailnet.ts.net", Some(9877)),
        ),
        ("my_hub:9877", ("my_hub", Some(9877))),
        ("localhost:45850", ("localhost", Some(45850))),
        ("127.0.0.1:45850", ("127.0.0.1", Some(45850))),
        ("0.0.0.0:45850", ("0.0.0.0", Some(45850))),
        ("[fd7a::1]", ("[fd7a::1]", None)),
        ("[fd7a::1]:45850", ("[fd7a::1]", Some(45850))),
        ("[fd7a:0::1]:45850", ("[fd7a::1]", Some(45850))),
        ("example.com:1", ("example.com", Some(1))),
        ("example.com:65535", ("example.com", Some(65535))),
    ];
    for (raw, (host, port)) in cases {
        assert_eq!(
            parse_hub_host_port(raw),
            Ok((host.to_string(), port)),
            "{raw:?}"
        );
    }
}

#[test]
fn hub_host_port_rejects_malformed_targets_and_unbracketed_ipv6() {
    for raw in ["", " ", " hub:1", "hub:1 ", "hub :1", "hub:1\n", "hub\t:1"] {
        let err = parse_hub_host_port(raw).expect_err(raw);
        assert!(
            err.contains("empty") || err.contains("whitespace"),
            "{raw:?}: {err}"
        );
    }
    for (raw, expected) in [
        ("http://hub:9877", "scheme"),
        ("https://hub.tailnet.ts.net:9877", "scheme"),
        ("hub:9877/api", "path"),
        ("hub:9877?token=1", "path"),
        ("hub:9877#frag", "path"),
        ("user@hub:9877", "userinfo"),
        (":45850", "host"),
        ("hub:", "port"),
        ("[fd7a::1", "closing"),
        ("[]:1", "IPv6"),
        ("[not-ipv6]:1", "IPv6"),
        ("[fd7a::1]junk", "bracketed"),
        ("hub]:1", "brackets"),
        ("hub\":9877", "invalid character"),
        ("a\\b:9877", "invalid character"),
        ("%2f:9877", "invalid character"),
        ("..:9877", "empty label"),
        ("-:9877", "hyphen"),
        ("a..b:9877", "empty label"),
        (".a:9877", "empty label"),
        ("a.:9877", "empty label"),
        ("-a:9877", "hyphen"),
        ("a-:9877", "hyphen"),
        ("999.999.999.999:9877", "IPv4"),
    ] {
        let err = parse_hub_host_port(raw).expect_err(raw);
        assert!(err.contains(expected), "{raw:?}: {err}");
    }
    for raw in ["hub\"", "a\\b", "%2f", "..", "-"] {
        let err = parse_hub_host_port(raw).expect_err(raw);
        assert!(!err.is_empty(), "{raw:?}: {err}");
    }
    let long_label = format!("{}:9877", "a".repeat(64));
    assert!(
        parse_hub_host_port(&long_label)
            .expect_err("label over 63 chars")
            .contains("longer than 63"),
        "{long_label}"
    );
    let long_host = format!(
        "{}.{}.{}.{}:1",
        "a".repeat(63),
        "b".repeat(63),
        "c".repeat(63),
        "d".repeat(62)
    );
    assert!(
        parse_hub_host_port(&long_host)
            .expect_err("host over 253 bytes")
            .contains("too long"),
        "{long_host}"
    );
    for raw in ["fd7a::1", "::1", "fd7a::1:45850"] {
        let err = parse_hub_host_port(raw).expect_err(raw);
        assert!(
            err.contains(r#"bracket IPv6 addresses, e.g. "[fd7a::1]:45850""#),
            "{raw:?}: {err}"
        );
    }
    for raw in ["hub:0", "hub:65536", "hub:999999"] {
        let err = parse_hub_host_port(raw).expect_err(raw);
        assert!(err.contains("range"), "{raw:?}: {err}");
    }
    for raw in ["hub:abc", "hub:12a", "hub:-1", "hub:+1", "hub:１２"] {
        let err = parse_hub_host_port(raw).expect_err(raw);
        assert!(err.contains("numeric"), "{raw:?}: {err}");
    }
}

#[test]
fn hub_node_addr_requires_a_port_and_returns_normalized_host_port() {
    let missing = r#"missing a port; expected "host:port" with port 1..=65535 (e.g. "hub.tailnet.ts.net:9877")"#;
    for raw in ["hub.tailnet.ts.net", "[fd7a::1]"] {
        assert_eq!(
            validate_hub_node_addr(raw),
            Err(missing.to_string()),
            "{raw:?}"
        );
    }
    assert_eq!(
        validate_hub_node_addr("hub.tailnet.ts.net:9877"),
        Ok("hub.tailnet.ts.net:9877".to_string())
    );
    assert_eq!(
        validate_hub_node_addr("my_hub:9877"),
        Ok("my_hub:9877".to_string())
    );
    assert_eq!(
        validate_hub_node_addr("[fd7a:0::1]:45850"),
        Ok("[fd7a::1]:45850".to_string())
    );
    assert!(
        validate_hub_node_addr("http://hub:9877")
            .expect_err("scheme must be rejected")
            .contains("scheme")
    );
    assert!(
        validate_hub_node_addr("hub:0")
            .expect_err("port 0 must be rejected")
            .contains("range")
    );
    assert!(
        validate_hub_node_addr("hub\":9877")
            .expect_err("host quote must be rejected")
            .contains("invalid character")
    );
}

#[test]
fn from_hub_config_validates_and_normalizes_hub_addr() {
    let hub_key = InstallKey::generate();
    let mut cfg = HubConfig {
        addr: Some("[fd7a:0::1]:45850".to_string()),
        public_key: Some(hub_key.public_key_b64()),
        noise_public_key: Some(hub_key.noise_keypair().public_key_b64()),
        fingerprint: None,
        auto_connect: false,
    };
    let resolved = HubClientConfig::from_hub_config(&cfg).expect("valid hub config");
    assert_eq!(resolved.addr, "[fd7a::1]:45850");

    for bad in [
        "hub.tailnet.ts.net",
        "http://hub:9877",
        "hub:0",
        "fd7a::1",
        "hub\":9877",
        "a\\b:9877",
        "..:9877",
    ] {
        cfg.addr = Some(bad.to_string());
        let err = HubClientConfig::from_hub_config(&cfg).expect_err(bad);
        assert!(
            err.starts_with(&format!("hub.addr = {bad:?} is invalid; ")),
            "{bad:?}: {err}"
        );
    }
    cfg.addr = Some("   ".to_string());
    assert_eq!(
        HubClientConfig::from_hub_config(&cfg),
        Err(
            "hub.addr = \"   \" is invalid; must not contain whitespace or control characters"
                .to_string()
        )
    );
    cfg.addr = Some(String::new());
    assert_eq!(
        HubClientConfig::from_hub_config(&cfg),
        Err("hub.addr = \"\" is invalid; must not be empty".to_string())
    );
    cfg.addr = None;
    assert_eq!(
        HubClientConfig::from_hub_config(&cfg),
        Err("hub.addr is not configured".to_string())
    );
}

#[test]
fn accepted_hub_hosts_yield_parseable_hub_toml() {
    #[derive(serde::Deserialize)]
    struct ConfigRoot {
        hub: HubConfig,
    }

    let hub_key = InstallKey::generate();
    let noise_public_key = hub_key.noise_keypair().public_key_b64();
    let fingerprint = hub_key.fingerprint();
    for host in [
        "hub.tailnet.ts.net",
        "hub-1.tailnet.ts.net",
        "my_hub",
        "localhost",
        "127.0.0.1",
        "[fd7a::1]",
    ] {
        let addr = validate_hub_node_addr(&format!("{host}:9877"))
            .unwrap_or_else(|err| panic!("{host}: {err}"));
        let block = format!(
            "[hub]\naddr = \"{addr}\"\npublic_key = \"{}\"\nnoise_public_key = \"{noise_public_key}\"\nfingerprint = \"{fingerprint}\"",
            hub_key.public_key_b64(),
        );
        let parsed: ConfigRoot =
            toml::from_str(&block).unwrap_or_else(|err| panic!("{host}: {block}: {err}"));
        assert_eq!(parsed.hub.addr.as_deref(), Some(addr.as_str()), "{host}");
        assert!(
            parsed.hub.validate().is_empty(),
            "{host}: {:?}",
            parsed.hub.validate()
        );
    }
}

async fn accept_registration(stream: &mut crate::hub::protocol::HubNoiseStream) {
    stream
        .write_frame(&HubFrame::RegisterAccepted, HANG_TIMEOUT)
        .await
        .unwrap();
}

async fn expect_child_sync_complete(stream: &mut crate::hub::protocol::HubNoiseStream) {
    let frame = stream.read_frame(HANG_TIMEOUT).await.unwrap();
    assert_eq!(frame, HubFrame::ChildSyncComplete);
}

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
async fn hub_client_bounds_oversized_events_before_enqueue() {
    use crate::hub::protocol::HUB_EVENT_TEXT_MAX_BYTES;

    let hub_key = InstallKey::generate();
    let node_key = InstallKey::generate();
    let expected_node_noise = node_key.noise_keypair().public;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let config = HubClientConfig::for_install_key(addr.to_string(), &hub_key);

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
        let HubFrame::Event(upload) = stream.read_frame(HANG_TIMEOUT).await.unwrap() else {
            panic!("expected Event frame");
        };
        upload
    });

    let handle = HubClient::start(node_key, config, sample_registration("sess-bound"));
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
        text: "x".repeat(HUB_EVENT_TEXT_MAX_BYTES * 4),
    });
    let upload = timeout(HANG_TIMEOUT, server)
        .await
        .expect("bounded event delivered")
        .expect("server task");
    assert_eq!(upload.seq, 1);
    assert!(upload.truncated);
    let HubEvent::TextDelta { text } = upload.event else {
        panic!("expected TextDelta");
    };
    assert_eq!(text.len(), HUB_EVENT_TEXT_MAX_BYTES);
    assert!(text.ends_with("…[truncated]"));
}

#[test]
fn concurrent_send_event_allocates_contiguous_ordered_sequences() {
    const THREADS: usize = 8;
    // Total stays within HUB_REPLAY_CAPACITY so no event is evicted.
    const PER_THREAD: usize = HUB_REPLAY_CAPACITY / THREADS;

    let shared = Arc::new(SharedClientState::new(sample_registration(
        "sess-concurrent",
    )));
    let mut handles = Vec::new();
    for thread in 0..THREADS {
        let shared = Arc::clone(&shared);
        handles.push(std::thread::spawn(move || {
            for i in 0..PER_THREAD {
                assert!(enqueue_event(
                    &shared,
                    HubEvent::TextDelta {
                        text: format!("t{thread}-{i}"),
                    }
                ));
            }
        }));
    }
    for handle in handles {
        handle.join().expect("sender thread");
    }

    let uploads: Vec<HubEventUpload> = shared
        .outbox
        .lock()
        .unwrap()
        .events
        .iter()
        .map(|pending| pending.upload.clone())
        .collect();
    let total = THREADS * PER_THREAD;
    assert_eq!(uploads.len(), total);
    let seqs: Vec<u64> = uploads.iter().map(|upload| upload.seq).collect();
    assert_eq!(seqs, (1..=total as u64).collect::<Vec<_>>());
    let epoch = uploads[0].producer_epoch.clone();
    assert!(
        uploads
            .iter()
            .all(|upload| upload.producer_epoch == epoch && !upload.truncated)
    );
    let mut texts: Vec<&str> = uploads
        .iter()
        .map(|upload| match &upload.event {
            HubEvent::TextDelta { text } => text.as_str(),
            other => panic!("unexpected event {other:?}"),
        })
        .collect();
    texts.sort_unstable();
    texts.dedup();
    assert_eq!(texts.len(), total);
    assert_eq!(shared.outbox.lock().unwrap().next_seq, total as u64 + 1);
    let metrics = shared.metrics();
    assert_eq!(metrics.queued, total as u64);
    assert_eq!(metrics.dropped, 0);
    assert_eq!(metrics.outbox_events, total);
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
async fn draining_queued_ack_envelopes_resolves_flush_waiters_immediately() {
    let (tx, mut rx) = mpsc::channel::<AckEnvelope>(8);
    let (flush1_tx, flush1_rx) = oneshot::channel();
    let (flush2_tx, flush2_rx) = oneshot::channel();
    tx.try_send(AckEnvelope {
        frame: HubFrame::CommandAck {
            request_id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
            ok: true,
            error: None,
        },
        flushed: Some(flush1_tx),
    })
    .unwrap();
    tx.try_send(AckEnvelope {
        frame: HubFrame::CommandAck {
            request_id: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string(),
            ok: false,
            error: None,
        },
        flushed: Some(flush2_tx),
    })
    .unwrap();

    drain_ack_envelopes(&mut rx);
    assert!(
        timeout(Duration::from_millis(50), flush1_rx).await.is_ok(),
        "first queued flush waiter resolves when drained"
    );
    assert!(
        timeout(Duration::from_millis(50), flush2_rx).await.is_ok(),
        "second queued flush waiter resolves when drained"
    );
    drop(rx);
    let (flush3_tx, _flush3_rx) = oneshot::channel();
    assert!(
        tx.try_send(AckEnvelope {
            frame: HubFrame::CommandAck {
                request_id: "cccccccccccccccccccccccccccccccc".to_string(),
                ok: true,
                error: None,
            },
            flushed: Some(flush3_tx),
        })
        .is_err(),
        "closed ack channel rejects subsequent acks"
    );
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

#[test]
fn outbox_bounds_event_count_and_bytes_and_counts_drops() {
    let shared = SharedClientState::new(sample_registration("sess-cap"));
    let total = HUB_REPLAY_CAPACITY + 24;
    for i in 0..total {
        assert!(enqueue_event(
            &shared,
            HubEvent::TextDelta {
                text: format!("small-{i}"),
            }
        ));
    }
    let metrics = shared.metrics();
    assert_eq!(metrics.queued, total as u64);
    assert_eq!(metrics.dropped, (total - HUB_REPLAY_CAPACITY) as u64);
    assert_eq!(metrics.outbox_events, HUB_REPLAY_CAPACITY);
    {
        let outbox = shared.outbox.lock().unwrap();
        let seqs: Vec<u64> = outbox
            .events
            .iter()
            .map(|pending| pending.upload.seq)
            .collect();
        let first_retained = (total - HUB_REPLAY_CAPACITY + 1) as u64;
        assert_eq!(
            seqs,
            (first_retained..=total as u64).collect::<Vec<_>>(),
            "oldest events must be evicted from the front"
        );
        let sum: usize = outbox.events.iter().map(|pending| pending.bytes).sum();
        assert_eq!(outbox.total_bytes, sum);
    }

    // Control characters expand sixfold under JSON escaping, so the byte cap
    // triggers well before the 256-event count cap.
    let shared = SharedClientState::new(sample_registration("sess-byte-cap"));
    let big_text = "\u{0001}".repeat(8 * 1024);
    let total = 120;
    for _ in 0..total {
        assert!(enqueue_event(
            &shared,
            HubEvent::TextDelta {
                text: big_text.clone(),
            }
        ));
    }
    let metrics = shared.metrics();
    assert_eq!(metrics.queued, total as u64);
    assert_eq!(metrics.truncated, 0, "8 KiB text is under the text cap");
    assert!(
        metrics.outbox_events < total,
        "byte cap must evict below the event count cap"
    );
    assert!(metrics.outbox_events <= HUB_REPLAY_CAPACITY);
    assert_eq!(metrics.dropped, (total - metrics.outbox_events) as u64);
    assert!(
        metrics.outbox_bytes <= HUB_REPLAY_MAX_BYTES,
        "outbox bytes {} exceed cap",
        metrics.outbox_bytes
    );
    let outbox = shared.outbox.lock().unwrap();
    let sum: usize = outbox.events.iter().map(|pending| pending.bytes).sum();
    assert_eq!(outbox.total_bytes, sum);
}

#[tokio::test]
async fn events_queued_during_reconnect_backoff_arrive_after_connect() {
    let hub_key = InstallKey::generate();
    let node_key = InstallKey::generate();
    let expected_node_noise = node_key.noise_keypair().public;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let config = HubClientConfig::for_install_key(addr.to_string(), &hub_key);
    let (allow_reconnect_tx, allow_reconnect_rx) = oneshot::channel::<()>();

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
        let HubFrame::Event(first) = stream.read_frame(HANG_TIMEOUT).await.unwrap() else {
            panic!("expected first Event");
        };
        assert_eq!(first.seq, 1);
        // Drop the link abruptly so the client reconnects and replays.
        drop(stream);

        // Hold the reconnect until the test has acted while the client
        // is offline: the client stays offline for its backoff plus
        // `HUB_IO_DEADLINE`, when the stalled handshake gives up.
        let _ = allow_reconnect_rx.await;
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
        let HubFrame::Event(replayed) = stream.read_frame(HANG_TIMEOUT).await.unwrap() else {
            panic!("expected replayed Event");
        };
        let HubFrame::Event(during_backoff) = stream.read_frame(HANG_TIMEOUT).await.unwrap() else {
            panic!("expected backoff Event");
        };
        (replayed, during_backoff)
    });

    let handle = HubClient::start(node_key, config, sample_registration("sess-replay"));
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
        text: "before-disconnect".to_string(),
    });

    timeout(HANG_TIMEOUT, async {
        loop {
            if matches!(handle.status(), HubConnectionStatus::Reconnecting { .. }) {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("client should enter reconnect backoff");
    handle.send_event(HubEvent::TextDelta {
        text: "during-backoff".to_string(),
    });
    allow_reconnect_tx
        .send(())
        .expect("release gated reconnect");

    let (replayed, during_backoff) = timeout(HANG_TIMEOUT, server)
        .await
        .expect("second connection within timeout")
        .expect("server task");
    assert_eq!(replayed.seq, 1);
    assert_eq!(
        replayed.event,
        HubEvent::TextDelta {
            text: "before-disconnect".to_string()
        }
    );
    assert_eq!(during_backoff.seq, 2);
    assert_eq!(
        during_backoff.event,
        HubEvent::TextDelta {
            text: "during-backoff".to_string()
        }
    );
    let metrics = handle.metrics();
    assert!(metrics.reconnect_attempts >= 1);
    assert!(metrics.outbox_events >= 2);
}

#[tokio::test]
async fn oversized_tool_end_is_truncated_once_and_connect_succeeds() {
    use crate::hub::protocol::HUB_EVENT_TEXT_MAX_BYTES;

    let hub_key = InstallKey::generate();
    let node_key = InstallKey::generate();
    let expected_node_noise = node_key.noise_keypair().public;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let config = HubClientConfig::for_install_key(addr.to_string(), &hub_key);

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
        let HubFrame::Event(upload) = stream.read_frame(HANG_TIMEOUT).await.unwrap() else {
            panic!("expected Event frame");
        };
        upload
    });

    let handle = HubClient::start(node_key, config, sample_registration("sess-tool-end"));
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
    handle.send_event(HubEvent::ToolEnd {
        id: "tool-1".to_string(),
        name: "shell".to_string(),
        result: "z".repeat(HUB_EVENT_TEXT_MAX_BYTES * 8),
        ok: true,
    });

    let upload = timeout(HANG_TIMEOUT, server)
        .await
        .expect("bounded ToolEnd delivered")
        .expect("server task");
    assert!(upload.truncated);
    let HubEvent::ToolEnd { result, .. } = upload.event else {
        panic!("expected ToolEnd");
    };
    assert_eq!(result.len(), HUB_EVENT_TEXT_MAX_BYTES);
    assert!(result.ends_with("…[truncated]"));
    let metrics = handle.metrics();
    assert_eq!(metrics.truncated, 1);
    assert_eq!(metrics.reconnect_attempts, 0);
    assert_eq!(handle.status(), HubConnectionStatus::Connected);
}

#[tokio::test]
async fn poison_replay_event_is_skipped_while_later_events_deliver() {
    let hub_key = InstallKey::generate();
    let node_key = InstallKey::generate();
    let expected_node_noise = node_key.noise_keypair().public;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let config = HubClientConfig::for_install_key(addr.to_string(), &hub_key);
    let (allow_reconnect_tx, allow_reconnect_rx) = oneshot::channel::<()>();
    let (upload_tx, upload_rx) = oneshot::channel::<HubEventUpload>();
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
        accept_registration(&mut stream).await;
        drop(stream);

        // Hold the reconnect until the test has acted while the client
        // is offline: the client stays offline for its backoff plus
        // `HUB_IO_DEADLINE`, when the stalled handshake gives up.
        let _ = allow_reconnect_rx.await;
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
        let HubFrame::Event(upload) = stream.read_frame(HANG_TIMEOUT).await.unwrap() else {
            panic!("expected later Event after poison skip");
        };
        let _ = upload_tx.send(upload);
        let _ = release_rx.await;
    });

    let handle = HubClient::start(node_key, config, sample_registration("sess-poison"));
    timeout(HANG_TIMEOUT, async {
        loop {
            if matches!(handle.status(), HubConnectionStatus::Reconnecting { .. }) {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("client should enter reconnect backoff after first drop");

    // Inject a replay-only poison event whose wire frame exceeds the frame
    // cap, bypassing client-side bounding just like a persisted bad record.
    let poison_seq = {
        let mut outbox = handle.shared.outbox.lock().unwrap();
        let seq = outbox.next_seq;
        outbox.next_seq = seq + 1;
        let upload = HubEventUpload {
            seq,
            ts: unix_now_secs(),
            session_id: "sess-poison".to_string(),
            producer_epoch: outbox.producer_epoch.clone(),
            event: HubEvent::TextDelta {
                text: "p".repeat(HUB_FRAME_MAX_BYTES + 1024),
            },
            child_id: None,
            truncated: false,
        };
        let bytes = serde_json::to_vec(&upload).unwrap().len();
        outbox.events.push_back(PendingHubEvent { upload, bytes });
        outbox.total_bytes += bytes;
        seq
    };
    assert_eq!(poison_seq, 1);
    handle.send_event(HubEvent::TextDelta {
        text: "after-poison".to_string(),
    });
    allow_reconnect_tx
        .send(())
        .expect("release gated reconnect");

    let upload = timeout(HANG_TIMEOUT, upload_rx)
        .await
        .expect("reconnect and delivery within timeout")
        .expect("server records upload");
    assert_eq!(upload.seq, 2);
    assert_eq!(
        upload.event,
        HubEvent::TextDelta {
            text: "after-poison".to_string()
        }
    );
    timeout(HANG_TIMEOUT, async {
        loop {
            if handle.metrics().poison_skipped == 1 {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("poison skip counted");
    let metrics = handle.metrics();
    assert_eq!(metrics.poison_skipped, 1);
    assert_eq!(metrics.outbox_events, 1, "poison event is removed");
    assert_eq!(metrics.reconnect_attempts, 1);
    assert_eq!(handle.status(), HubConnectionStatus::Connected);
    let _ = release_tx.send(());
    timeout(HANG_TIMEOUT, server)
        .await
        .expect("server task within timeout")
        .expect("server task");
}

#[tokio::test]
async fn full_command_queue_acknowledges_failure_instead_of_buffering() {
    let hub_key = InstallKey::generate();
    let node_key = InstallKey::generate();
    let expected_node_noise = node_key.noise_keypair().public;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let config = HubClientConfig::for_install_key(addr.to_string(), &hub_key);
    let total = HUB_CLIENT_COMMAND_QUEUE_CAPACITY + 1;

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
        for i in 0..total {
            let cmd = SignedHubCommand::new_signed(
                &hub_key,
                format!("{:032x}", i + 1),
                unix_now_secs(),
                "sess-queue",
                HubCommand::Cancel,
            );
            stream
                .write_frame(&HubFrame::Command(cmd), HANG_TIMEOUT)
                .await
                .unwrap();
        }
        stream.read_frame(HANG_TIMEOUT).await.unwrap()
    });

    let handle = HubClient::start(node_key, config, sample_registration("sess-queue"));
    let frame = timeout(HANG_TIMEOUT, server)
        .await
        .expect("queue-full ack within timeout")
        .expect("server task");
    assert_eq!(
        frame,
        HubFrame::CommandAck {
            request_id: format!("{:032x}", total),
            ok: false,
            error: Some("session command queue is full".to_string()),
        }
    );
    drop(handle);
}

#[tokio::test]
async fn full_ack_queue_drops_acks_without_blocking_or_panicking() {
    let (tx, mut rx) = mpsc::channel::<AckEnvelope>(HUB_CLIENT_ACK_QUEUE_CAPACITY);
    for i in 0..HUB_CLIENT_ACK_QUEUE_CAPACITY {
        tx.try_send(AckEnvelope {
            frame: HubFrame::CommandAck {
                request_id: format!("{:032x}", i),
                ok: true,
                error: None,
            },
            flushed: None,
        })
        .unwrap();
    }
    let make_cmd = |request_id: String| VerifiedHubCommand {
        request_id,
        ts: 0,
        session_id: "sess-ack-overflow".to_string(),
        command: HubCommand::Cancel,
        ack: Some(tx.clone()),
    };

    let cmd = make_cmd("a".repeat(32));
    cmd.ack(true, None);
    assert_eq!(rx.len(), HUB_CLIENT_ACK_QUEUE_CAPACITY);

    let cmd = make_cmd("b".repeat(32));
    timeout(Duration::from_millis(100), cmd.ack_flushed(true, None))
        .await
        .expect("ack_flushed resolves immediately when its ack is dropped");
    assert_eq!(rx.len(), HUB_CLIENT_ACK_QUEUE_CAPACITY);

    let cmd = make_cmd("c".repeat(32));
    drop(cmd);
    assert_eq!(rx.len(), HUB_CLIENT_ACK_QUEUE_CAPACITY);

    let mut drained = 0;
    while rx.try_recv().is_ok() {
        drained += 1;
    }
    assert_eq!(drained, HUB_CLIENT_ACK_QUEUE_CAPACITY);
}

#[tokio::test]
async fn live_registration_update_is_sent_while_connected() {
    let hub_key = InstallKey::generate();
    let node_key = InstallKey::generate();
    let expected_node_noise = node_key.noise_keypair().public;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let config = HubClientConfig::for_install_key(addr.to_string(), &hub_key);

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
        let initial = stream.read_frame(HANG_TIMEOUT).await.unwrap();
        let HubFrame::Register(initial) = initial else {
            panic!("expected initial Register");
        };
        assert_eq!(initial.session_name, "demo");
        accept_registration(&mut stream).await;
        expect_child_sync_complete(&mut stream).await;
        let updated = stream.read_frame(HANG_TIMEOUT).await.unwrap();
        let HubFrame::Register(updated) = updated else {
            panic!("expected updated Register");
        };
        (initial, updated)
    });

    let handle = HubClient::start(node_key, config, sample_registration("sess-live-reg"));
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
    let mut updated = sample_registration("sess-live-reg");
    updated.session_name = "renamed".to_string();
    updated.model = "gpt-5-mini".to_string();
    updated.run_state = HubRunState::Running;
    handle.update_registration(updated.clone());

    let (initial, observed) = timeout(HANG_TIMEOUT, server)
        .await
        .expect("registration update delivered")
        .expect("server task");
    assert_eq!(initial.session_id, "sess-live-reg");
    assert_eq!(observed, updated);
}

#[test]
fn session_id_change_resets_producer_epoch_seq_and_drops_stale_events() {
    let shared = SharedClientState::new(sample_registration("sess-old"));
    let old_epoch = {
        let outbox = shared.outbox.lock().unwrap();
        assert_eq!(outbox.next_seq, 1);
        outbox.producer_epoch.clone()
    };
    assert!(enqueue_event(&shared, HubEvent::TurnStart));
    assert!(enqueue_event(&shared, HubEvent::TurnEnd { error: None }));
    let old_events: Vec<_> = shared
        .outbox
        .lock()
        .unwrap()
        .events
        .iter()
        .map(|pending| pending.upload.clone())
        .collect();
    assert_eq!(old_events.len(), 2);
    assert!(
        old_events
            .iter()
            .all(|upload| upload.session_id == "sess-old")
    );

    let mut revision = shared.revision.subscribe();
    let new_reg = sample_registration("sess-new");
    update_registration_state(&shared, new_reg.clone());
    assert_eq!(*shared.registration.lock().unwrap(), new_reg);
    assert!(
        revision.has_changed().unwrap(),
        "the changed registration must bump the revision"
    );
    let _ = revision.borrow_and_update();
    // A second identical update must not notify the connection loop.
    update_registration_state(&shared, new_reg.clone());
    assert!(
        !revision.has_changed().unwrap(),
        "an identical registration update must not notify"
    );

    {
        let outbox = shared.outbox.lock().unwrap();
        assert_eq!(outbox.next_seq, 1, "sequence restarts for the new session");
        assert_eq!(
            outbox.events.len(),
            0,
            "events from the old session must be dropped"
        );
        assert_eq!(outbox.total_bytes, 0);
        assert_eq!(outbox.dropped, 2);
        assert_ne!(outbox.producer_epoch, old_epoch);
        assert_eq!(outbox.producer_epoch.len(), 32);
    }

    assert!(enqueue_event(&shared, HubEvent::TurnStart));
    assert!(enqueue_event(&shared, HubEvent::TurnEnd { error: None }));
    let uploads: Vec<HubEventUpload> = shared
        .outbox
        .lock()
        .unwrap()
        .events
        .iter()
        .map(|pending| pending.upload.clone())
        .collect();
    assert_eq!(uploads.len(), 2);
    assert_eq!(uploads[0].seq, 1);
    assert_eq!(uploads[1].seq, 2);
    assert!(uploads.iter().all(|upload| upload.session_id == "sess-new"));
    assert_ne!(uploads[0].producer_epoch, old_epoch);
    assert_eq!(uploads[0].producer_epoch, uploads[1].producer_epoch);
    assert_eq!(shared.metrics().dropped, 2);

    // An invalid registration is ignored without changing the stored snapshot.
    let mut invalid = new_reg.clone();
    invalid.session_id =
        "s".repeat(crate::hub::protocol::HUB_REGISTRATION_SESSION_ID_MAX_BYTES + 1);
    update_registration_state(&shared, invalid);
    assert_eq!(*shared.registration.lock().unwrap(), new_reg);
    assert!(enqueue_event(&shared, HubEvent::TurnStart));
    let last = shared
        .outbox
        .lock()
        .unwrap()
        .events
        .back()
        .map(|pending| pending.upload.seq);
    assert_eq!(last, Some(3));
}

#[tokio::test]
async fn reconnect_sends_latest_registration_snapshot_queued_during_backoff() {
    let hub_key = InstallKey::generate();
    let node_key = InstallKey::generate();
    let expected_node_noise = node_key.noise_keypair().public;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let config = HubClientConfig::for_install_key(addr.to_string(), &hub_key);
    let (allow_reconnect_tx, allow_reconnect_rx) = oneshot::channel::<()>();

    let (first_seen_tx, first_seen_rx) = oneshot::channel::<()>();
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
        let HubFrame::Register(first) = stream.read_frame(HANG_TIMEOUT).await.unwrap() else {
            panic!("expected initial Register");
        };
        assert_eq!(first.session_id, "sess-reconnect");
        assert_eq!(first.session_name, "demo");
        accept_registration(&mut stream).await;
        // Keep the link up until the test has observed `Connected`.
        let _ = first_seen_rx.await;
        // Drop the link abruptly so the client reconnects.
        drop(stream);

        // Hold the reconnect until the test has acted while the client
        // is offline: the client stays offline for its backoff plus
        // `HUB_IO_DEADLINE`, when the stalled handshake gives up.
        let _ = allow_reconnect_rx.await;
        let (sock, _) = listener.accept().await.unwrap();
        let (mut stream, _) = noise_accept_node(
            sock,
            &hub_key.noise_keypair(),
            |k| *k == expected_node_noise,
            HANG_TIMEOUT,
        )
        .await
        .unwrap();
        let HubFrame::Register(second) = stream.read_frame(HANG_TIMEOUT).await.unwrap() else {
            panic!("expected reconnect Register");
        };
        accept_registration(&mut stream).await;
        second
    });

    let handle = HubClient::start(node_key, config, sample_registration("sess-reconnect"));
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
    let _ = first_seen_tx.send(());
    timeout(HANG_TIMEOUT, async {
        loop {
            if matches!(handle.status(), HubConnectionStatus::Reconnecting { .. }) {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("client enters reconnect backoff");
    let mut updated = sample_registration("sess-reconnect");
    updated.session_name = "renamed-during-backoff".to_string();
    updated.model = "gpt-5-mini".to_string();
    handle.update_registration(updated.clone());
    allow_reconnect_tx
        .send(())
        .expect("release gated reconnect");

    let second = timeout(HANG_TIMEOUT, server)
        .await
        .expect("second connection within timeout")
        .expect("server task");
    assert_eq!(second, updated);
    drop(handle);
}

#[tokio::test]
async fn identical_registration_update_emits_no_duplicate_register() {
    let hub_key = InstallKey::generate();
    let node_key = InstallKey::generate();
    let expected_node_noise = node_key.noise_keypair().public;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let config = HubClientConfig::for_install_key(addr.to_string(), &hub_key);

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
        let initial = stream.read_frame(HANG_TIMEOUT).await.unwrap();
        let HubFrame::Register(initial) = initial else {
            panic!("expected initial Register");
        };
        assert_eq!(initial.session_name, "demo");
        accept_registration(&mut stream).await;
        expect_child_sync_complete(&mut stream).await;
        let next = stream.read_frame(HANG_TIMEOUT).await.unwrap();
        (initial, next)
    });

    let handle = HubClient::start(node_key, config, sample_registration("sess-dedupe"));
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
    // Identical to the registration already sent: must not emit a frame.
    handle.update_registration(sample_registration("sess-dedupe"));
    let mut renamed = sample_registration("sess-dedupe");
    renamed.session_name = "renamed".to_string();
    handle.update_registration(renamed.clone());

    let (_initial, next) = timeout(HANG_TIMEOUT, server)
        .await
        .expect("updated register within timeout")
        .expect("server task");
    assert_eq!(
        next,
        HubFrame::Register(renamed),
        "the next frame must be the changed registration, not a duplicate"
    );
    drop(handle);
}

#[tokio::test]
async fn registration_update_is_sent_before_event_for_new_session() {
    let hub_key = InstallKey::generate();
    let node_key = InstallKey::generate();
    let expected_node_noise = node_key.noise_keypair().public;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let config = HubClientConfig::for_install_key(addr.to_string(), &hub_key);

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
        let initial = stream.read_frame(HANG_TIMEOUT).await.unwrap();
        let HubFrame::Register(initial) = initial else {
            panic!("expected initial Register");
        };
        assert_eq!(initial.session_id, "sess-order-old");
        accept_registration(&mut stream).await;
        expect_child_sync_complete(&mut stream).await;
        let next = stream.read_frame(HANG_TIMEOUT).await.unwrap();
        let event = stream.read_frame(HANG_TIMEOUT).await.unwrap();
        (next, event)
    });

    let handle = HubClient::start(node_key, config, sample_registration("sess-order-old"));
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
    // Old-session event is dropped by the session switch; the new-session
    // event must follow the new Register frame.
    handle.send_event(HubEvent::TextDelta {
        text: "stale old-session".to_string(),
    });
    let mut new_reg = sample_registration("sess-order-new");
    new_reg.model = "gpt-5-mini".to_string();
    handle.update_registration(new_reg.clone());
    handle.send_event(HubEvent::TextDelta {
        text: "fresh new-session".to_string(),
    });

    let (next, event) = timeout(HANG_TIMEOUT, server)
        .await
        .expect("frames within timeout")
        .expect("server task");
    assert_eq!(
        next,
        HubFrame::Register(new_reg),
        "Register with the new session id must precede the new event"
    );
    let HubFrame::Event(upload) = event else {
        panic!("expected Event frame, got {event:?}");
    };
    assert_eq!(upload.session_id, "sess-order-new");
    assert_eq!(upload.seq, 1);
    assert_eq!(
        upload.event,
        HubEvent::TextDelta {
            text: "fresh new-session".to_string()
        }
    );
    drop(handle);
}

#[test]
fn outbox_snapshot_captures_registration_epoch_and_events_consistently() {
    use std::collections::HashSet;
    use std::sync::Barrier;
    use std::sync::atomic::AtomicBool;

    let shared = Arc::new(SharedClientState::new(sample_registration("sess-atomic-a")));
    let stop = Arc::new(AtomicBool::new(false));
    let iterations = Arc::new(AtomicU64::new(0));
    let first_ready = Arc::new(Barrier::new(2));
    let updater = {
        let shared = Arc::clone(&shared);
        let stop = Arc::clone(&stop);
        let iterations = Arc::clone(&iterations);
        let first_ready = Arc::clone(&first_ready);
        std::thread::spawn(move || {
            let mut i = 0u64;
            while !stop.load(Ordering::Relaxed) {
                i += 1;
                let id = if i.is_multiple_of(2) {
                    "sess-atomic-a"
                } else {
                    "sess-atomic-b"
                };
                let mut reg = sample_registration(id);
                reg.session_name = format!("name-{i}");
                update_registration_state(&shared, reg);
                let _ = enqueue_event(
                    &shared,
                    HubEvent::TextDelta {
                        text: format!("event-{i}"),
                    },
                );
                iterations.store(i, Ordering::Relaxed);
                if i == 1 {
                    // Do not let the snapshot loop start before the updater
                    // has produced a registration and an event to observe.
                    first_ready.wait();
                } else {
                    std::thread::yield_now();
                }
            }
        })
    };
    first_ready.wait();
    let mut observed_events = 0usize;
    let mut observed_sessions = HashSet::new();
    let mut observed_epochs = HashSet::new();
    let deadline = Instant::now() + HANG_TIMEOUT;
    while Instant::now() < deadline
        && !(observed_events >= 1 && observed_sessions.len() == 2 && observed_epochs.len() >= 2)
    {
        let snapshot = outbox_snapshot(&shared, 0, None, 64);
        for pending in &snapshot.events {
            assert_eq!(
                pending.upload.session_id, snapshot.registration.session_id,
                "snapshot event session must match its registration"
            );
            assert_eq!(
                pending.upload.producer_epoch, snapshot.producer_epoch,
                "snapshot event epoch must match the snapshot epoch"
            );
            observed_events += 1;
        }
        if !snapshot.events.is_empty() {
            observed_sessions.insert(snapshot.registration.session_id.clone());
            observed_epochs.insert(snapshot.producer_epoch.clone());
        }
        std::thread::yield_now();
    }
    stop.store(true, Ordering::Relaxed);
    updater.join().expect("updater thread");
    assert!(
        iterations.load(Ordering::Relaxed) >= 2,
        "updater thread must have made progress"
    );
    assert!(
        observed_events >= 1,
        "the invariant check must observe at least one queued event"
    );
    assert_eq!(
        observed_sessions.len(),
        2,
        "snapshots must observe events for both registrations: {observed_sessions:?}"
    );
    assert!(
        observed_epochs.len() >= 2,
        "snapshots must observe events across both producer epochs: {observed_epochs:?}"
    );
}

#[tokio::test]
async fn rapid_session_flip_restarts_new_epoch_at_seq_one_with_register_first() {
    let hub_key = InstallKey::generate();
    let node_key = InstallKey::generate();
    let expected_node_noise = node_key.noise_keypair().public;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let config = HubClientConfig::for_install_key(addr.to_string(), &hub_key);
    let (first_ev_tx, first_ev_rx) = oneshot::channel::<HubEventUpload>();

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
        let initial = stream.read_frame(HANG_TIMEOUT).await.unwrap();
        let HubFrame::Register(initial) = initial else {
            panic!("expected initial Register");
        };
        assert_eq!(initial.session_id, "sess-flip");
        accept_registration(&mut stream).await;
        expect_child_sync_complete(&mut stream).await;
        let HubFrame::Event(first) = stream.read_frame(HANG_TIMEOUT).await.unwrap() else {
            panic!("expected first Event");
        };
        assert_eq!(first.session_id, "sess-flip");
        assert_eq!(first.seq, 1);
        let _ = first_ev_tx.send(first.clone());

        let next = stream.read_frame(HANG_TIMEOUT).await.unwrap();
        let HubFrame::Register(reg) = next else {
            panic!("a new epoch must resend Register before events, got {next:?}");
        };
        assert_eq!(reg.session_id, "sess-flip");
        let after = stream.read_frame(HANG_TIMEOUT).await.unwrap();
        let HubFrame::Event(second) = after else {
            panic!("expected new-epoch Event, got {after:?}");
        };
        (first, second)
    });

    let handle = HubClient::start(node_key, config, sample_registration("sess-flip"));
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
        text: "old-epoch".to_string(),
    });
    let _old = timeout(HANG_TIMEOUT, first_ev_rx)
        .await
        .expect("first event sent")
        .expect("first event channel");
    // The client's sent cursor has already moved: `flush_outbox` advances it
    // in the same poll as the event's last write, before the server can
    // read the event. That holds only on `#[tokio::test]`'s current-thread
    // runtime; a multi-thread runtime would need an explicit sync here.

    // A -> B -> A all before the loop observes the intermediate flip.
    handle.update_registration(sample_registration("sess-flip-b"));
    handle.update_registration(sample_registration("sess-flip"));
    handle.send_event(HubEvent::TextDelta {
        text: "new-epoch".to_string(),
    });

    let (first, second) = timeout(HANG_TIMEOUT, server)
        .await
        .expect("flip frames within timeout")
        .expect("server task");
    assert_ne!(second.producer_epoch, first.producer_epoch);
    assert_eq!(second.session_id, "sess-flip");
    assert_eq!(
        second.seq, 1,
        "the new epoch must restart at seq 1 and not be dropped behind the old cursor"
    );
    assert_eq!(
        second.event,
        HubEvent::TextDelta {
            text: "new-epoch".to_string()
        }
    );
    drop(handle);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn events_never_precede_their_registration_under_concurrent_updates() {
    let hub_key = InstallKey::generate();
    let node_key = InstallKey::generate();
    let expected_node_noise = node_key.noise_keypair().public;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let config = HubClientConfig::for_install_key(addr.to_string(), &hub_key);
    let (result_tx, result_rx) = oneshot::channel::<Result<usize, String>>();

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
        let initial = stream.read_frame(HANG_TIMEOUT).await.unwrap();
        let HubFrame::Register(initial) = initial else {
            panic!("expected initial Register");
        };
        let mut registered_session = initial.session_id;
        accept_registration(&mut stream).await;
        let mut events = 0usize;
        loop {
            match stream.read_frame(HANG_TIMEOUT).await {
                Ok(HubFrame::Register(reg)) => {
                    registered_session = reg.session_id;
                }
                Ok(HubFrame::Event(upload)) => {
                    if upload.session_id != registered_session {
                        let _ = result_tx.send(Err(format!(
                            "event session {} arrived after Register {}",
                            upload.session_id, registered_session
                        )));
                        return;
                    }
                    events += 1;
                    if matches!(
                        &upload.event,
                        HubEvent::TextDelta { text } if text == "sentinel"
                    ) {
                        let _ = result_tx.send(Ok(events));
                        return;
                    }
                }
                Ok(_) => {}
                Err(err) => {
                    let _ = result_tx.send(Err(format!("stream read failed: {err}")));
                    return;
                }
            }
        }
    });

    let handle = HubClient::start(node_key, config, sample_registration("sess-race-0"));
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
    for i in 0..100usize {
        let id = format!("sess-race-{}", i % 5);
        let mut reg = sample_registration(&id);
        reg.session_name = format!("race-{i}");
        handle.update_registration(reg);
        handle.send_event(HubEvent::TextDelta {
            text: format!("event-{i}"),
        });
        tokio::task::yield_now().await;
    }
    let mut final_reg = sample_registration("sess-race-final");
    final_reg.session_name = "race-final".to_string();
    handle.update_registration(final_reg);
    handle.send_event(HubEvent::TextDelta {
        text: "sentinel".to_string(),
    });

    let events = timeout(HANG_TIMEOUT, result_rx)
        .await
        .expect("sentinel event within timeout")
        .expect("server result channel");
    assert!(
        events.expect("every event must follow its Register") >= 1,
        "at least one event must have been delivered"
    );
    timeout(HANG_TIMEOUT, server)
        .await
        .expect("server task within timeout")
        .expect("server task");
    drop(handle);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn command_ack_interleaves_with_multi_event_outbox_flush() {
    let hub_key = InstallKey::generate();
    let node_key = InstallKey::generate();
    let expected_node_noise = node_key.noise_keypair().public;
    // Keep the server receive window small so the gated server blocks the
    // client writer long before the 240-event outbox can be flushed.
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.set_recv_buffer_size(4 * 1024).unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let listener = socket.listen(128).unwrap();
    let addr = listener.local_addr().unwrap();
    let config = HubClientConfig::for_install_key(addr.to_string(), &hub_key);
    let total = 240usize;
    let (first_event_tx, first_event_rx) = oneshot::channel::<()>();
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
        accept_registration(&mut stream).await;
        expect_child_sync_complete(&mut stream).await;
        let cmd = SignedHubCommand::new_signed(
            &hub_key,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            unix_now_secs(),
            "sess-interleave",
            HubCommand::Cancel,
        );
        stream
            .write_frame(&HubFrame::Command(cmd), HANG_TIMEOUT)
            .await
            .unwrap();

        // Read exactly one event to prove flushing started, then pause the
        // server until the test has queued the ack. With the tiny receive
        // buffer the client cannot finish the burst while gated.
        let first = stream.read_frame(HANG_TIMEOUT).await.unwrap();
        assert!(
            matches!(first, HubFrame::Event(_)),
            "expected first Event frame, got {first:?}"
        );
        let mut events_seen = 1usize;
        first_event_tx.send(()).unwrap();
        release_rx.await.unwrap();

        let mut events_before_ack = None;
        let mut ack_ok = None;
        while events_seen < total || ack_ok.is_none() {
            match stream.read_frame(HANG_TIMEOUT).await.unwrap() {
                HubFrame::Event(_) => {
                    events_seen += 1;
                }
                HubFrame::CommandAck { ok, .. } => {
                    events_before_ack = Some(events_seen);
                    ack_ok = Some(ok);
                }
                other => panic!("unexpected frame {other:?}"),
            }
        }
        (events_seen, events_before_ack, ack_ok)
    });

    let mut handle = HubClient::start(node_key, config, sample_registration("sess-interleave"));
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
    let cmd = timeout(HANG_TIMEOUT, handle.recv_command())
        .await
        .expect("command delivered")
        .expect("command channel open");
    assert_eq!(cmd.request_id, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");

    let text = "a".repeat(16 * 1024);
    for _ in 0..total {
        handle.send_event(HubEvent::TextDelta { text: text.clone() });
    }
    timeout(HANG_TIMEOUT, first_event_rx)
        .await
        .expect("first event flushed")
        .expect("first event signal");
    cmd.ack(true, None);
    release_tx.send(()).unwrap();

    let (events_seen, events_before_ack, ack_ok) = timeout(HANG_TIMEOUT, server)
        .await
        .expect("multi-event flush completes within timeout")
        .expect("server task");
    assert_eq!(events_seen, total);
    assert_eq!(ack_ok, Some(true));
    let events_before_ack = events_before_ack.expect("ack observed");
    assert!(
        events_before_ack < total,
        "ack must interleave before the final event, got {events_before_ack}/{total}"
    );
}

fn sample_child(child_id: &str) -> HubChildRegistration {
    HubChildRegistration {
        child_id: child_id.to_string(),
        label: format!("label-{child_id}"),
        provider: "anthropic".to_string(),
        model: "claude-sonnet".to_string(),
        run_state: HubRunState::Running,
    }
}

#[tokio::test]
async fn client_reconnect_orders_child_register_before_replayed_child_events() {
    let hub_key = InstallKey::generate();
    let node_key = InstallKey::generate();
    let expected_node_noise = node_key.noise_keypair().public;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let config = HubClientConfig::for_install_key(addr.to_string(), &hub_key);
    let (allow_reconnect_tx, allow_reconnect_rx) = oneshot::channel::<()>();
    let (child1_seen_tx, child1_seen_rx) = oneshot::channel::<HubChildRegistration>();
    let (event1_seen_tx, event1_seen_rx) = oneshot::channel::<HubEventUpload>();
    let (drop_tx, drop_rx) = oneshot::channel::<()>();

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
        assert_eq!(
            stream.read_frame(HANG_TIMEOUT).await.unwrap(),
            HubFrame::ChildSyncComplete
        );
        let child1 = match stream.read_frame(HANG_TIMEOUT).await.unwrap() {
            HubFrame::ChildRegister(reg) => reg,
            other => panic!("expected ChildRegister, got {other:?}"),
        };
        let _ = child1_seen_tx.send(child1);
        let event1 = match stream.read_frame(HANG_TIMEOUT).await.unwrap() {
            HubFrame::Event(upload) => upload,
            other => panic!("expected first child Event, got {other:?}"),
        };
        let _ = event1_seen_tx.send(event1);
        let _ = drop_rx.await;
        drop(stream);

        // Hold the reconnect until the test has acted while the client
        // is offline: the client stays offline for its backoff plus
        // `HUB_IO_DEADLINE`, when the stalled handshake gives up.
        let _ = allow_reconnect_rx.await;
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
        let HubFrame::Register(reg) = reg else {
            panic!("expected reconnect Register, got {reg:?}");
        };
        assert_eq!(reg.session_id, "sess-child-order");
        accept_registration(&mut stream).await;
        let mut frames = Vec::new();
        for _ in 0..6 {
            frames.push(stream.read_frame(HANG_TIMEOUT).await.unwrap());
        }
        frames
    });

    let handle = HubClient::start(node_key, config, sample_registration("sess-child-order"));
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

    handle.register_child(sample_child("sub-1"));
    let child1 = timeout(HANG_TIMEOUT, child1_seen_rx)
        .await
        .expect("child register frame")
        .expect("child register channel");
    assert_eq!(child1, sample_child("sub-1"));
    handle.send_child_event(
        "sub-1",
        HubEvent::UserMessage {
            text: "child-one".to_string(),
        },
    );
    let event1 = timeout(HANG_TIMEOUT, event1_seen_rx)
        .await
        .expect("child event frame")
        .expect("child event channel");
    assert_eq!(event1.seq, 1);
    assert_eq!(event1.child_id.as_deref(), Some("sub-1"));
    assert_eq!(event1.session_id, "sess-child-order");
    assert_eq!(event1.producer_epoch.len(), 32);
    assert_eq!(
        event1.event,
        HubEvent::UserMessage {
            text: "child-one".to_string()
        }
    );

    drop_tx.send(()).unwrap();
    timeout(HANG_TIMEOUT, async {
        loop {
            if matches!(handle.status(), HubConnectionStatus::Reconnecting { .. }) {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("client enters reconnect backoff");
    handle.register_child(sample_child("sub-2"));
    handle.send_child_event(
        "sub-2",
        HubEvent::TextDelta {
            text: "offline-child".to_string(),
        },
    );
    handle.send_event(HubEvent::TextDelta {
        text: "offline-parent".to_string(),
    });
    allow_reconnect_tx
        .send(())
        .expect("release gated reconnect");

    let frames = timeout(HANG_TIMEOUT, server)
        .await
        .expect("reconnect frames within timeout")
        .expect("server task");
    assert_eq!(
        &frames[0..2],
        &[
            HubFrame::ChildRegister(sample_child("sub-1")),
            HubFrame::ChildRegister(sample_child("sub-2")),
        ],
        "every retained child must be registered before replayed child events"
    );
    assert_eq!(frames[2], HubFrame::ChildSyncComplete);
    let uploads: Vec<HubEventUpload> = frames[3..]
        .iter()
        .map(|frame| match frame {
            HubFrame::Event(upload) => upload.clone(),
            other => panic!("expected replayed Event, got {other:?}"),
        })
        .collect();
    assert_eq!(
        uploads.iter().map(|u| u.seq).collect::<Vec<_>>(),
        vec![1, 2, 3]
    );
    assert!(
        uploads
            .iter()
            .all(|upload| upload.producer_epoch == event1.producer_epoch
                && upload.session_id == "sess-child-order")
    );
    assert_eq!(uploads[0], event1, "seq 1 child upload replays identically");
    assert_eq!(uploads[1].child_id.as_deref(), Some("sub-2"));
    assert_eq!(
        uploads[1].event,
        HubEvent::TextDelta {
            text: "offline-child".to_string()
        }
    );
    assert_eq!(uploads[2].child_id, None);
    assert_eq!(
        uploads[2].event,
        HubEvent::TextDelta {
            text: "offline-parent".to_string()
        }
    );
}

#[tokio::test]
async fn client_retires_child_removed_while_offline_on_reconnect() {
    let hub_key = InstallKey::generate();
    let node_key = InstallKey::generate();
    let expected_node_noise = node_key.noise_keypair().public;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let config = HubClientConfig::for_install_key(addr.to_string(), &hub_key);
    let (event_seen_tx, event_seen_rx) = oneshot::channel::<HubEventUpload>();
    let (allow_reconnect_tx, allow_reconnect_rx) = oneshot::channel::<()>();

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
        assert_eq!(
            stream.read_frame(HANG_TIMEOUT).await.unwrap(),
            HubFrame::ChildSyncComplete
        );
        let child = stream.read_frame(HANG_TIMEOUT).await.unwrap();
        assert_eq!(child, HubFrame::ChildRegister(sample_child("sub-retire")));
        let event = match stream.read_frame(HANG_TIMEOUT).await.unwrap() {
            HubFrame::Event(upload) => upload,
            other => panic!("expected Event, got {other:?}"),
        };
        let _ = event_seen_tx.send(event);
        drop(stream);
        let _ = allow_reconnect_rx.await;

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
        let retire = stream.read_frame(HANG_TIMEOUT).await.unwrap();
        assert_eq!(
            stream.read_frame(HANG_TIMEOUT).await.unwrap(),
            HubFrame::ChildSyncComplete
        );
        let replayed = stream.read_frame(HANG_TIMEOUT).await.unwrap();
        (retire, replayed)
    });

    let handle = HubClient::start(node_key, config, sample_registration("sess-retire-offline"));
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
    handle.register_child(sample_child("sub-retire"));
    handle.send_event(HubEvent::TextDelta {
        text: "queued-before-drop".to_string(),
    });
    let event = timeout(HANG_TIMEOUT, event_seen_rx)
        .await
        .expect("first event delivered")
        .expect("event channel");
    assert_eq!(event.seq, 1);
    timeout(HANG_TIMEOUT, async {
        loop {
            if matches!(handle.status(), HubConnectionStatus::Reconnecting { .. }) {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("client enters reconnect backoff");
    handle.retire_child("sub-retire");
    allow_reconnect_tx
        .send(())
        .expect("release gated reconnect after retire");

    let (retire, replayed) = timeout(HANG_TIMEOUT, server)
        .await
        .expect("reconnect retire frames within timeout")
        .expect("server task");
    assert_eq!(
        retire,
        HubFrame::ChildRetire {
            child_id: "sub-retire".to_string()
        },
        "retire-while-offline must be sent before replayed events"
    );
    let HubFrame::Event(replayed) = replayed else {
        panic!("expected replayed Event after ChildRetire, got {replayed:?}");
    };
    assert_eq!(replayed.seq, 1);
    assert_eq!(
        replayed.event,
        HubEvent::TextDelta {
            text: "queued-before-drop".to_string()
        }
    );
}

#[tokio::test]
async fn client_session_switch_clears_children_without_replaying_old_child_events() {
    let hub_key = InstallKey::generate();
    let node_key = InstallKey::generate();
    let expected_node_noise = node_key.noise_keypair().public;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let config = HubClientConfig::for_install_key(addr.to_string(), &hub_key);
    let (old_event_tx, old_event_rx) = oneshot::channel::<HubEventUpload>();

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
        let HubFrame::Register(reg) = reg else {
            panic!("expected initial Register");
        };
        assert_eq!(reg.session_id, "sess-switch-old");
        accept_registration(&mut stream).await;
        assert_eq!(
            stream.read_frame(HANG_TIMEOUT).await.unwrap(),
            HubFrame::ChildSyncComplete
        );
        let child = stream.read_frame(HANG_TIMEOUT).await.unwrap();
        assert_eq!(child, HubFrame::ChildRegister(sample_child("sub-old")));
        let old_event = match stream.read_frame(HANG_TIMEOUT).await.unwrap() {
            HubFrame::Event(upload) => upload,
            other => panic!("expected old Event, got {other:?}"),
        };
        let _ = old_event_tx.send(old_event);
        let mut frames = Vec::new();
        for _ in 0..4 {
            frames.push(stream.read_frame(HANG_TIMEOUT).await.unwrap());
        }
        frames
    });

    let handle = HubClient::start(node_key, config, sample_registration("sess-switch-old"));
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
    handle.register_child(sample_child("sub-old"));
    handle.send_child_event(
        "sub-old",
        HubEvent::TextDelta {
            text: "old-child-event".to_string(),
        },
    );
    let old_event = timeout(HANG_TIMEOUT, old_event_rx)
        .await
        .expect("old child event delivered")
        .expect("old event channel");
    assert_eq!(old_event.child_id.as_deref(), Some("sub-old"));
    assert_eq!(old_event.seq, 1);

    handle.update_registration(sample_registration("sess-switch-new"));
    handle.register_child(sample_child("sub-new"));
    handle.send_child_event(
        "sub-new",
        HubEvent::TextDelta {
            text: "new-child-event".to_string(),
        },
    );
    handle.send_event(HubEvent::TextDelta {
        text: "new-parent-event".to_string(),
    });

    let frames = timeout(HANG_TIMEOUT, server)
        .await
        .expect("switch frames within timeout")
        .expect("server task");
    let HubFrame::Register(new_reg) = &frames[0] else {
        panic!("expected new Register, got {:?}", frames[0]);
    };
    assert_eq!(new_reg.session_id, "sess-switch-new");
    assert_eq!(
        frames[1],
        HubFrame::ChildRegister(sample_child("sub-new")),
        "old child must be cleared without a ChildRetire or re-registration"
    );
    let uploads: Vec<HubEventUpload> = frames[2..]
        .iter()
        .map(|frame| match frame {
            HubFrame::Event(upload) => upload.clone(),
            other => panic!("expected new Event, got {other:?}"),
        })
        .collect();
    assert_eq!(uploads.len(), 2);
    assert_ne!(uploads[0].producer_epoch, old_event.producer_epoch);
    assert_eq!(uploads[0].producer_epoch, uploads[1].producer_epoch);
    assert_eq!(uploads[0].seq, 1);
    assert_eq!(uploads[1].seq, 2);
    assert!(
        uploads
            .iter()
            .all(|upload| upload.session_id == "sess-switch-new")
    );
    assert_eq!(uploads[0].child_id.as_deref(), Some("sub-new"));
    assert_eq!(
        uploads[0].event,
        HubEvent::TextDelta {
            text: "new-child-event".to_string()
        }
    );
    assert_eq!(uploads[1].child_id, None);
    assert_eq!(
        uploads[1].event,
        HubEvent::TextDelta {
            text: "new-parent-event".to_string()
        }
    );
}

#[test]
fn client_child_state_ignores_invalid_enforces_cap_and_retires() {
    let shared = SharedClientState::new(sample_registration("sess-child-state"));
    let mut revision = shared.revision.subscribe();

    let mut invalid = sample_child("bad/id");
    register_child_state(&shared, invalid.clone());
    invalid.child_id = "a".repeat(HUB_CHILD_ID_MAX_BYTES + 1);
    register_child_state(&shared, invalid);
    let mut overlong_label = sample_child("overlong-label");
    overlong_label.label = "l".repeat(HUB_CHILD_LABEL_MAX_BYTES + 1);
    register_child_state(&shared, overlong_label);
    assert!(shared.children.lock().unwrap().is_empty());
    assert!(!revision.has_changed().unwrap());

    register_child_state(&shared, sample_child("child-0"));
    assert_eq!(shared.children.lock().unwrap().len(), 1);
    assert_eq!(
        shared.children.lock().unwrap().get("child-0").cloned(),
        Some(sample_child("child-0"))
    );
    assert!(revision.has_changed().unwrap());
    let _ = revision.borrow_and_update();
    register_child_state(&shared, sample_child("child-0"));
    assert!(
        !revision.has_changed().unwrap(),
        "identical child registration must not notify"
    );

    for i in 1..HUB_MAX_CHILDREN_PER_SESSION {
        register_child_state(&shared, sample_child(&format!("child-{i}")));
    }
    assert_eq!(
        shared.children.lock().unwrap().len(),
        HUB_MAX_CHILDREN_PER_SESSION
    );
    let _ = revision.borrow_and_update();
    register_child_state(&shared, sample_child("child-over-cap"));
    assert_eq!(
        shared.children.lock().unwrap().len(),
        HUB_MAX_CHILDREN_PER_SESSION
    );
    assert!(
        !shared
            .children
            .lock()
            .unwrap()
            .contains_key("child-over-cap")
    );
    assert!(!revision.has_changed().unwrap());

    let mut updated = sample_child("child-0");
    updated.label = "updated".to_string();
    updated.run_state = HubRunState::Finished;
    register_child_state(&shared, updated.clone());
    assert_eq!(
        shared.children.lock().unwrap().len(),
        HUB_MAX_CHILDREN_PER_SESSION
    );
    assert_eq!(
        shared.children.lock().unwrap().get("child-0").cloned(),
        Some(updated)
    );
    assert!(revision.has_changed().unwrap());
    let _ = revision.borrow_and_update();

    retire_child_state(&shared, "bad/id");
    retire_child_state(&shared, "missing-child");
    assert_eq!(
        shared.children.lock().unwrap().len(),
        HUB_MAX_CHILDREN_PER_SESSION
    );
    assert!(!revision.has_changed().unwrap());
    retire_child_state(&shared, "child-0");
    assert_eq!(
        shared.children.lock().unwrap().len(),
        HUB_MAX_CHILDREN_PER_SESSION - 1
    );
    assert!(!shared.children.lock().unwrap().contains_key("child-0"));
    assert!(revision.has_changed().unwrap());
}

#[test]
fn client_child_events_share_bounds_truncation_and_producer_stream() {
    let shared = SharedClientState::new(sample_registration("sess-child-bounds"));
    assert!(!enqueue_child_event(&shared, "bad/id", HubEvent::TurnStart));
    assert!(!enqueue_child_event(
        &shared,
        &"a".repeat(HUB_CHILD_ID_MAX_BYTES + 1),
        HubEvent::TurnStart
    ));
    assert!(!enqueue_child_event(
        &shared,
        "unregistered-child",
        HubEvent::TurnStart
    ));
    assert!(shared.outbox.lock().unwrap().events.is_empty());
    register_child_state(&shared, sample_child("child-1"));

    assert!(enqueue_child_event(
        &shared,
        "child-1",
        HubEvent::TextDelta {
            text: "z".repeat(HUB_EVENT_TEXT_MAX_BYTES * 2),
        },
    ));
    let upload = {
        let outbox = shared.outbox.lock().unwrap();
        assert_eq!(outbox.events.len(), 1);
        outbox.events[0].upload.clone()
    };
    let metrics = shared.metrics();
    assert_eq!(upload.child_id.as_deref(), Some("child-1"));
    assert_eq!(upload.session_id, "sess-child-bounds");
    assert_eq!(upload.seq, 1);
    assert_eq!(upload.producer_epoch.len(), 32);
    assert!(upload.truncated);
    let HubEvent::TextDelta { text } = &upload.event else {
        panic!("expected TextDelta");
    };
    assert!(text.len() <= HUB_EVENT_TEXT_MAX_BYTES);
    assert!(text.ends_with("…[truncated]"));
    assert_eq!(metrics.truncated, 1);

    let extra = HUB_REPLAY_CAPACITY + 10;
    for i in 0..extra {
        assert!(enqueue_child_event(
            &shared,
            "child-1",
            HubEvent::TextDelta {
                text: format!("event-{i}"),
            },
        ));
    }
    let outbox = shared.outbox.lock().unwrap();
    assert_eq!(outbox.events.len(), HUB_REPLAY_CAPACITY);
    assert_eq!(outbox.dropped, (1 + extra - HUB_REPLAY_CAPACITY) as u64);
    assert!(
        outbox
            .events
            .iter()
            .all(|pending| pending.upload.child_id.as_deref() == Some("child-1"))
    );
    let total_created = (1 + extra) as u64;
    assert_eq!(outbox.events.back().unwrap().upload.seq, total_created);
    assert_eq!(
        outbox.events.front().unwrap().upload.seq,
        total_created - HUB_REPLAY_CAPACITY as u64 + 1
    );
    assert_eq!(
        outbox
            .events
            .iter()
            .map(|pending| pending.bytes)
            .sum::<usize>(),
        outbox.total_bytes
    );
    assert!(outbox.total_bytes <= HUB_REPLAY_MAX_BYTES);
    assert_eq!(
        outbox
            .events
            .iter()
            .filter(|pending| pending.upload.producer_epoch == upload.producer_epoch)
            .count(),
        HUB_REPLAY_CAPACITY
    );
    let outbox_bytes = outbox.total_bytes;
    drop(outbox);
    let metrics = shared.metrics();
    assert_eq!(metrics.outbox_events, HUB_REPLAY_CAPACITY);
    assert_eq!(metrics.outbox_bytes, outbox_bytes);
    assert_eq!(metrics.queued, 1 + extra as u64);
}

#[test]
fn client_child_events_require_registered_child_and_keep_queued_sequence_after_retire() {
    let shared = SharedClientState::new(sample_registration("sess-child-retire"));
    register_child_state(&shared, sample_child("child-1"));
    assert!(enqueue_child_event(&shared, "child-1", HubEvent::TurnStart));
    retire_child_state(&shared, "child-1");
    assert!(
        !enqueue_child_event(&shared, "child-1", HubEvent::TurnEnd { error: None }),
        "retired child events must not allocate a shared producer sequence"
    );
    assert!(enqueue_event(&shared, HubEvent::TurnStart));
    let uploads: Vec<HubEventUpload> = shared
        .outbox
        .lock()
        .unwrap()
        .events
        .iter()
        .map(|pending| pending.upload.clone())
        .collect();
    assert_eq!(uploads.len(), 2);
    assert_eq!(uploads[0].seq, 1);
    assert_eq!(uploads[0].child_id.as_deref(), Some("child-1"));
    assert_eq!(uploads[1].seq, 2);
    assert_eq!(uploads[1].child_id, None);
}

#[tokio::test]
async fn client_reconnect_reregisters_unchanged_child_before_replayed_events() {
    let hub_key = InstallKey::generate();
    let node_key = InstallKey::generate();
    let expected_node_noise = node_key.noise_keypair().public;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let config = HubClientConfig::for_install_key(addr.to_string(), &hub_key);
    let (allow_reconnect_tx, allow_reconnect_rx) = oneshot::channel::<()>();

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
        assert_eq!(
            stream.read_frame(HANG_TIMEOUT).await.unwrap(),
            HubFrame::ChildSyncComplete
        );
        let child = stream.read_frame(HANG_TIMEOUT).await.unwrap();
        assert_eq!(child, HubFrame::ChildRegister(sample_child("sub-keep")));
        let first_event = match stream.read_frame(HANG_TIMEOUT).await.unwrap() {
            HubFrame::Event(upload) => upload,
            other => panic!("expected first child Event, got {other:?}"),
        };
        assert_eq!(first_event.seq, 1);
        assert_eq!(first_event.child_id.as_deref(), Some("sub-keep"));
        drop(stream);

        // Hold the reconnect until the test has acted while the client
        // is offline: the client stays offline for its backoff plus
        // `HUB_IO_DEADLINE`, when the stalled handshake gives up.
        let _ = allow_reconnect_rx.await;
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
        let HubFrame::Register(reg) = reg else {
            panic!("expected reconnect Register, got {reg:?}");
        };
        assert_eq!(reg.session_id, "sess-child-same");
        accept_registration(&mut stream).await;
        let mut frames = Vec::new();
        for _ in 0..4 {
            frames.push(stream.read_frame(HANG_TIMEOUT).await.unwrap());
        }
        (first_event, frames)
    });

    let handle = HubClient::start(node_key, config, sample_registration("sess-child-same"));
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
    handle.register_child(sample_child("sub-keep"));
    handle.send_child_event(
        "sub-keep",
        HubEvent::TextDelta {
            text: "before-drop".to_string(),
        },
    );
    timeout(HANG_TIMEOUT, async {
        loop {
            if matches!(handle.status(), HubConnectionStatus::Reconnecting { .. }) {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("client enters reconnect backoff");
    handle.send_child_event(
        "sub-keep",
        HubEvent::TextDelta {
            text: "after-drop".to_string(),
        },
    );
    allow_reconnect_tx
        .send(())
        .expect("release gated reconnect");

    let (first_event, frames) = timeout(HANG_TIMEOUT, server)
        .await
        .expect("reconnect frames within timeout")
        .expect("server task");
    assert_eq!(
        frames[0],
        HubFrame::ChildRegister(sample_child("sub-keep")),
        "an unchanged child must be re-registered on every new connection"
    );
    assert_eq!(frames[1], HubFrame::ChildSyncComplete);
    let uploads: Vec<HubEventUpload> = frames[2..]
        .iter()
        .map(|frame| match frame {
            HubFrame::Event(upload) => upload.clone(),
            other => panic!("expected replayed Event, got {other:?}"),
        })
        .collect();
    assert_eq!(uploads.len(), 2);
    assert_eq!(uploads[0], first_event);
    assert_eq!(uploads[1].seq, 2);
    assert_eq!(uploads[1].child_id.as_deref(), Some("sub-keep"));
    assert_eq!(
        uploads[1].event,
        HubEvent::TextDelta {
            text: "after-drop".to_string()
        }
    );
}

#[tokio::test]
async fn client_child_registered_after_connect_is_sent_as_live_update() {
    let hub_key = InstallKey::generate();
    let node_key = InstallKey::generate();
    let expected_node_noise = node_key.noise_keypair().public;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let config = HubClientConfig::for_install_key(addr.to_string(), &hub_key);
    let (sync_complete_tx, sync_complete_rx) = oneshot::channel::<()>();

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
        assert_eq!(
            stream.read_frame(HANG_TIMEOUT).await.unwrap(),
            HubFrame::ChildSyncComplete
        );
        let _ = sync_complete_tx.send(());
        let child = stream.read_frame(HANG_TIMEOUT).await.unwrap();
        let event = stream.read_frame(HANG_TIMEOUT).await.unwrap();
        (child, event)
    });

    let handle = HubClient::start(node_key, config, sample_registration("sess-live-child"));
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
    timeout(HANG_TIMEOUT, sync_complete_rx)
        .await
        .expect("initial empty child sync completes")
        .expect("sync channel");
    handle.register_child(sample_child("sub-live"));
    handle.send_child_event(
        "sub-live",
        HubEvent::TextDelta {
            text: "live-event".to_string(),
        },
    );

    let (child, event) = timeout(HANG_TIMEOUT, server)
        .await
        .expect("live child frames within timeout")
        .expect("server task");
    assert_eq!(child, HubFrame::ChildRegister(sample_child("sub-live")));
    let HubFrame::Event(upload) = event else {
        panic!("expected live child Event, got {event:?}");
    };
    assert_eq!(upload.seq, 1);
    assert_eq!(upload.child_id.as_deref(), Some("sub-live"));
    assert_eq!(upload.session_id, "sess-live-child");
    assert_eq!(
        upload.event,
        HubEvent::TextDelta {
            text: "live-event".to_string()
        }
    );
}
