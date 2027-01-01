//! The bounded event, command and ack queues, and replay after a reconnect.

use super::*;
use crate::hub::protocol::HUB_FRAME_MAX_BYTES;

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
    wait_until_connected(&handle).await;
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

/// The outbox keeps the encoded frame it sends: the bytes it counts are the
/// bytes on the wire, so a queued event is serialized once.
#[tokio::test]
async fn outbox_bytes_are_the_length_of_the_frame_that_is_sent() {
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

    let handle = HubClient::start(node_key, config, sample_registration("sess-frame-bytes"));
    wait_until_connected(&handle).await;
    handle.send_event(HubEvent::TextDelta {
        text: "counted once".to_string(),
    });
    let upload = timeout(HANG_TIMEOUT, server)
        .await
        .expect("event delivered")
        .expect("server task");
    let frame_len = serde_json::to_vec(&HubFrame::Event(upload))
        .expect("serialize received frame")
        .len();
    let metrics = handle.metrics();
    assert_eq!(metrics.outbox_events, 1);
    assert_eq!(
        metrics.outbox_bytes, frame_len,
        "the outbox must count the frame bytes it sends, not a second encoding"
    );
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
        .map(queued_upload)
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
        let seqs: Vec<u64> = outbox.events.iter().map(|pending| pending.seq).collect();
        let first_retained = (total - HUB_REPLAY_CAPACITY + 1) as u64;
        assert_eq!(
            seqs,
            (first_retained..=total as u64).collect::<Vec<_>>(),
            "oldest events must be evicted from the front"
        );
        let sum: usize = outbox
            .events
            .iter()
            .map(|pending| pending.frame.len())
            .sum();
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
    let sum: usize = outbox
        .events
        .iter()
        .map(|pending| pending.frame.len())
        .sum();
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
    wait_until_connected(&handle).await;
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
    wait_until_connected(&handle).await;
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
        let frame = serde_json::to_vec(&HubFrame::Event(upload)).unwrap();
        let bytes = frame.len();
        outbox.events.push_back(PendingHubEvent {
            seq,
            session_id: "sess-poison".to_string(),
            frame,
        });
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
    // The client can replay its events before it has read that it was accepted.
    wait_until_connected(&handle).await;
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
    wait_until_connected(&handle).await;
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
