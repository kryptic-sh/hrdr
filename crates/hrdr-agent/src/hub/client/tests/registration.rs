//! Registration updates and their ordering against events and acks.

use super::*;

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
