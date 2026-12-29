//! Child registrations, child events and their replay.

use super::*;
use crate::hub::protocol::{
    HUB_CHILD_ID_MAX_BYTES,
    HUB_CHILD_LABEL_MAX_BYTES,
};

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
