use super::*;

fn sample_child_registration(child_id: &str) -> HubChildRegistration {
    HubChildRegistration {
        child_id: child_id.to_string(),
        label: format!("label-{child_id}"),
        provider: "anthropic".to_string(),
        model: "claude-sonnet".to_string(),
        run_state: HubRunState::Running,
    }
}

fn make_upload(
    epoch: &str,
    seq: u64,
    session_id: &str,
    child_id: Option<&str>,
    event: HubEvent,
) -> HubEventUpload {
    HubEventUpload {
        seq,
        ts: unix_now_secs(),
        session_id: session_id.to_string(),
        producer_epoch: epoch.to_string(),
        event,
        child_id: child_id.map(str::to_string),
        truncated: false,
    }
}

#[test]
fn derive_child_hub_session_id_is_deterministic_domain_separated_and_collision_resistant() {
    let fp = format!("sha256:{}", "a".repeat(64));
    let id = derive_child_hub_session_id(&fp, "parent", "child-1");
    assert_eq!(id, derive_child_hub_session_id(&fp, "parent", "child-1"));
    assert_eq!(id.len(), 67);
    assert!(id.strip_prefix("hc_").is_some_and(
        |hex| hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    ));
    assert_ne!(id, derive_hub_session_id(&fp, "parent"));
    assert!(
        !id.starts_with("hs_"),
        "child ids must be domain-separated from parent hub ids"
    );
    assert_ne!(
        derive_child_hub_session_id(&fp, "ab", "c"),
        derive_child_hub_session_id(&fp, "a", "bc")
    );
    assert_ne!(
        derive_child_hub_session_id(&fp, "parent", "child-1"),
        derive_child_hub_session_id(&fp, "parent", "child-2")
    );
    assert_ne!(
        derive_child_hub_session_id(&fp, "parent", "child-1"),
        derive_child_hub_session_id(&fp, "other", "child-1")
    );
    assert_ne!(
        derive_child_hub_session_id(&fp, "parent", "child-1"),
        derive_child_hub_session_id(&format!("sha256:{}", "b".repeat(64)), "parent", "child-1")
    );
}

#[test]
fn hub_child_record_inherits_parent_metadata_is_view_only_and_bounds_replay() {
    assert_eq!(HUB_CHILD_REPLAY_CAPACITY, 200);
    assert_eq!(HUB_CHILD_REPLAY_MAX_BYTES, 1024 * 1024);
    let state = test_hub_state();
    let fp = node_fingerprint(&state.install_key);
    let (tx, _rx) = mpsc::channel(HUB_NODE_COMMAND_QUEUE_CAPACITY);
    let parent_reg = HubSessionRegistration {
        session_id: "parent".to_string(),
        session_name: "parent-name".to_string(),
        machine: "host-a".to_string(),
        cwd: "/parent/cwd".to_string(),
        provider: "openai".to_string(),
        model: "gpt-5".to_string(),
        run_state: HubRunState::Running,
        capabilities: HubCapabilities::default(),
    };
    let parent_id = state
        .register_session(parent_reg, &fp, 1, tx)
        .expect("register parent");
    let child_reg = HubChildRegistration {
        child_id: "child-1".to_string(),
        label: "Explore".to_string(),
        provider: "anthropic".to_string(),
        model: "claude-x".to_string(),
        run_state: HubRunState::WaitingAsk,
    };
    state.register_child(&parent_id, 1, child_reg);
    let child_id = derive_child_hub_session_id(&fp, "parent", "child-1");
    let (parent_summary, child_summary, child_epoch, parent_epoch) = {
        let sessions = state.sessions.lock().unwrap();
        let parent = sessions.get(&parent_id).expect("parent record");
        assert_eq!(parent.children, HashSet::from([child_id.clone()]));
        let parent_summary = parent.summary();
        assert_eq!(parent_summary.parent_hub_session_id, None);
        assert_eq!(parent_summary.child_label, None);
        let child = sessions.get(&child_id).expect("child record");
        assert_eq!(child.registration.session_id, "child-1");
        assert_eq!(child.registration.session_name, "parent-name");
        assert_eq!(child.registration.machine, "host-a");
        assert_eq!(child.registration.cwd, "/parent/cwd");
        assert_eq!(child.registration.provider, "anthropic");
        assert_eq!(child.registration.model, "claude-x");
        assert_eq!(child.registration.run_state, HubRunState::WaitingAsk);
        assert_eq!(
            child.registration.capabilities,
            HubCapabilities {
                live_stream: true,
                interrupt: false,
                ask: false,
            }
        );
        assert!(child.connected);
        assert_eq!(child.connection_id, 1);
        assert!(child.command_tx.is_none());
        assert_eq!(
            child.parent_hub_session_id.as_deref(),
            Some(parent_id.as_str())
        );
        assert_eq!(child.child_label.as_deref(), Some("Explore"));
        assert!(child.children.is_empty());
        assert_eq!(child.replay_capacity, HUB_CHILD_REPLAY_CAPACITY);
        assert_eq!(child.replay_max_bytes, HUB_CHILD_REPLAY_MAX_BYTES);
        assert_eq!(child.replay_capacity, 200);
        assert_eq!(child.replay_max_bytes, 1024 * 1024);
        assert_ne!(child.stream_epoch, parent.stream_epoch);
        (
            parent_summary,
            child.summary(),
            child.stream_epoch.clone(),
            parent.stream_epoch.clone(),
        )
    };
    assert_eq!(
        child_summary.parent_hub_session_id.as_deref(),
        Some(parent_id.as_str())
    );
    assert_eq!(child_summary.child_label.as_deref(), Some("Explore"));
    assert_eq!(child_summary.run_state, HubRunState::WaitingAsk);
    assert_eq!(child_summary.session_id, "child-1");
    assert_eq!(child_summary.session_name, "parent-name");
    assert_eq!(child_summary.machine, "host-a");
    assert_eq!(child_summary.cwd, "/parent/cwd");
    assert_eq!(
        child_summary.capabilities,
        HubCapabilities {
            live_stream: true,
            interrupt: false,
            ask: false,
        }
    );
    assert_ne!(child_epoch, parent_epoch);

    let parent_json = serde_json::to_value(&parent_summary).expect("parent summary json");
    assert!(parent_json.get("parent_hub_session_id").is_none());
    assert!(parent_json.get("child_label").is_none());
    let old_parent_json = serde_json::json!({
        "hub_session_id": "hs_legacy",
        "session_id": "legacy",
        "node_fingerprint": "sha256:legacy",
        "session_name": "legacy",
        "machine": "old",
        "cwd": "/old",
        "provider": "openai",
        "model": "gpt-4",
        "run_state": "idle",
        "connected": true,
        "last_seen_ts": 1,
        "capabilities": {"live_stream": true, "interrupt": true, "ask": true},
        "event_count": 0
    });
    let old_parent: HubSessionSummary =
        serde_json::from_value(old_parent_json).expect("legacy summary parses");
    assert_eq!(old_parent.parent_hub_session_id, None);
    assert_eq!(old_parent.child_label, None);
    let child_json = serde_json::to_value(&child_summary).expect("child summary json");
    assert_eq!(child_json["parent_hub_session_id"], parent_id);
    assert_eq!(child_json["child_label"], "Explore");
    assert_eq!(child_json["run_state"], "waiting_ask");
    assert_eq!(
        serde_json::from_value::<HubSessionSummary>(child_json).expect("child summary parses"),
        child_summary
    );

    // A smaller hub replay config caps the child record below its own caps.
    let small_state = test_hub_state();
    let small_fp = node_fingerprint(&small_state.install_key);
    let mut small_state = small_state;
    small_state.replay_capacity = 50;
    small_state.replay_max_bytes = HUB_EVENT_MAX_BYTES;
    let (tx, _rx) = mpsc::channel(HUB_NODE_COMMAND_QUEUE_CAPACITY);
    let small_parent_id = small_state
        .register_session(sample_registration("small-parent"), &small_fp, 1, tx)
        .expect("register small parent");
    small_state.register_child(
        &small_parent_id,
        1,
        sample_child_registration("small-child"),
    );
    let small_child_id = derive_child_hub_session_id(&small_fp, "small-parent", "small-child");
    let sessions = small_state.sessions.lock().unwrap();
    let small_child = sessions.get(&small_child_id).expect("small child record");
    assert_eq!(small_child.replay_capacity, 50);
    assert_eq!(small_child.replay_max_bytes, HUB_EVENT_MAX_BYTES);
}

#[test]
fn a_finished_child_reports_the_finished_run_state_in_its_summary() {
    let state = test_hub_state();
    let fp = node_fingerprint(&state.install_key);
    let (tx, _rx) = mpsc::channel(HUB_NODE_COMMAND_QUEUE_CAPACITY);
    let parent_id = state
        .register_session(sample_registration("parent-finish"), &fp, 1, tx)
        .expect("register parent");
    state.register_child(&parent_id, 1, sample_child_registration("child-finish"));
    let mut finished = sample_child_registration("child-finish");
    finished.run_state = HubRunState::Finished;
    state.register_child(&parent_id, 1, finished);

    let child_hub_id = derive_child_hub_session_id(&fp, "parent-finish", "child-finish");
    let child_summary = state
        .list_sessions()
        .into_iter()
        .find(|summary| summary.hub_session_id == child_hub_id)
        .expect("child summary listed");
    assert_eq!(child_summary.run_state, HubRunState::Finished);
    let child_json = serde_json::to_value(&child_summary).expect("child summary json");
    assert_eq!(child_json["run_state"], "finished");
}

#[test]
fn child_uploads_share_parent_producer_cursor_and_missing_targets_consume_sequences() {
    let state = test_hub_state();
    let fp = node_fingerprint(&state.install_key);
    let (tx, _rx) = mpsc::channel(HUB_NODE_COMMAND_QUEUE_CAPACITY);
    let parent_id = state
        .register_session(
            HubSessionRegistration {
                session_id: "parent".to_string(),
                run_state: HubRunState::Idle,
                ..sample_registration("parent")
            },
            &fp,
            1,
            tx,
        )
        .expect("register parent");
    state.register_child(&parent_id, 1, sample_child_registration("child-a"));
    let child_hub_id = derive_child_hub_session_id(&fp, "parent", "child-a");
    let epoch = "epoch-shared";

    state.record_event(
        make_upload(
            epoch,
            1,
            "parent",
            None,
            HubEvent::TextDelta {
                text: "parent-1".to_string(),
            },
        ),
        &parent_id,
        1,
    );
    {
        let sessions = state.sessions.lock().unwrap();
        let parent = sessions.get(&parent_id).unwrap();
        let child = sessions.get(&child_hub_id).unwrap();
        assert_eq!(parent.replay.len(), 1);
        assert_eq!(parent.replay[0].envelope.seq, 1);
        assert_eq!(parent.replay[0].envelope.session_id, "parent");
        assert_eq!(parent.producer_cursors.len(), 1);
        assert_eq!(parent.producer_cursors[0].max_seq, 1);
        assert_eq!(child.replay.len(), 0);
        assert!(child.producer_cursors.is_empty());
    }

    state.record_event(
        make_upload(
            epoch,
            2,
            "parent",
            Some("child-a"),
            HubEvent::UserMessage {
                text: "child-1".to_string(),
            },
        ),
        &parent_id,
        1,
    );
    {
        let sessions = state.sessions.lock().unwrap();
        let parent = sessions.get(&parent_id).unwrap();
        let child = sessions.get(&child_hub_id).unwrap();
        assert_eq!(parent.replay.len(), 1, "child event must not enter parent");
        assert_eq!(parent.producer_cursors[0].max_seq, 2);
        assert_eq!(child.replay.len(), 1);
        assert_eq!(child.producer_cursors.len(), 0);
        let env = &child.replay[0].envelope;
        assert_eq!(env.seq, 1);
        assert_eq!(env.stream_epoch, child.stream_epoch);
        assert_eq!(env.session_id, "child-a");
        assert_eq!(
            env.event,
            HubEvent::UserMessage {
                text: "child-1".to_string()
            }
        );
    }

    state.record_event(
        make_upload(
            epoch,
            2,
            "parent",
            Some("child-a"),
            HubEvent::TextDelta {
                text: "duplicate".to_string(),
            },
        ),
        &parent_id,
        1,
    );
    let after_duplicate = state.snapshot_metrics();
    assert_eq!(after_duplicate.events_duplicate, 1);
    assert_eq!(after_duplicate.events_accepted, 2);
    {
        let sessions = state.sessions.lock().unwrap();
        assert_eq!(sessions.get(&child_hub_id).unwrap().replay.len(), 1);
    }

    // A validated upload for an unknown child consumes its shared parent
    // sequence but stores nothing and creates no gap in later uploads.
    state.record_event(
        make_upload(
            epoch,
            3,
            "parent",
            Some("unknown-child"),
            HubEvent::TextDelta {
                text: "ignored".to_string(),
            },
        ),
        &parent_id,
        1,
    );
    {
        let sessions = state.sessions.lock().unwrap();
        let parent = sessions.get(&parent_id).unwrap();
        assert_eq!(
            parent.producer_cursors[0].max_seq, 3,
            "validated missing-child upload must consume its parent sequence"
        );
        assert_eq!(parent.replay.len(), 1);
        assert_eq!(sessions.get(&child_hub_id).unwrap().replay.len(), 1);
    }
    let after_unknown = state.snapshot_metrics();
    assert_eq!(after_unknown.events_accepted, 2);
    assert_eq!(after_unknown.events_missing_from_producer, 0);

    // Reusing the consumed seq 3 is a duplicate; the next upload is seq 4.
    state.record_event(
        make_upload(
            epoch,
            3,
            "parent",
            None,
            HubEvent::TextDelta {
                text: "duplicate-after-unknown".to_string(),
            },
        ),
        &parent_id,
        1,
    );
    assert_eq!(state.snapshot_metrics().events_duplicate, 2);
    state.record_event(
        make_upload(
            epoch,
            4,
            "parent",
            None,
            HubEvent::TextDelta {
                text: "parent-4".to_string(),
            },
        ),
        &parent_id,
        1,
    );
    {
        let sessions = state.sessions.lock().unwrap();
        let parent = sessions.get(&parent_id).unwrap();
        assert_eq!(parent.replay.len(), 2);
        assert_eq!(parent.replay[1].envelope.seq, 2);
        assert_eq!(
            parent.replay[1].envelope.event,
            HubEvent::TextDelta {
                text: "parent-4".to_string()
            }
        );
    }
    assert_eq!(state.snapshot_metrics().events_missing_from_producer, 0);

    // A skipped sequence inserts the gap notice in the target stream only.
    state.record_event(
        make_upload(
            epoch,
            6,
            "parent",
            Some("child-a"),
            HubEvent::TextDelta {
                text: "child-6".to_string(),
            },
        ),
        &parent_id,
        1,
    );
    {
        let sessions = state.sessions.lock().unwrap();
        let parent = sessions.get(&parent_id).unwrap();
        let child = sessions.get(&child_hub_id).unwrap();
        assert_eq!(parent.replay.len(), 2);
        assert_eq!(child.replay.len(), 3);
        assert_eq!(
            child.replay[1].envelope.event,
            HubEvent::Notice {
                message: "1 event(s) did not reach the hub".to_string()
            }
        );
        assert_eq!(child.replay[2].envelope.seq, 3);
        assert_eq!(
            child.replay[2].envelope.event,
            HubEvent::TextDelta {
                text: "child-6".to_string()
            }
        );
    }
    assert_eq!(state.snapshot_metrics().events_missing_from_producer, 1);

    state.record_event(
        make_upload(
            epoch,
            9,
            "parent",
            None,
            HubEvent::StatusUpdate {
                run_state: HubRunState::Running,
                detail: None,
                queued: Vec::new(),
            },
        ),
        &parent_id,
        1,
    );
    {
        let sessions = state.sessions.lock().unwrap();
        let parent = sessions.get(&parent_id).unwrap();
        let child = sessions.get(&child_hub_id).unwrap();
        assert_eq!(parent.replay.len(), 4);
        assert_eq!(
            parent.replay[2].envelope.event,
            HubEvent::Notice {
                message: "2 event(s) did not reach the hub".to_string()
            }
        );
        assert_eq!(parent.replay[3].envelope.seq, 4);
        assert_eq!(parent.registration.run_state, HubRunState::Running);
        assert_eq!(child.replay.len(), 3);
        assert_eq!(
            child.registration.run_state,
            HubRunState::Running,
            "parent status update must not change child run_state"
        );
    }
    assert_eq!(state.snapshot_metrics().events_missing_from_producer, 3);

    state.record_event(
        make_upload(
            epoch,
            10,
            "parent",
            Some("child-a"),
            HubEvent::StatusUpdate {
                run_state: HubRunState::Idle,
                detail: None,
                queued: Vec::new(),
            },
        ),
        &parent_id,
        1,
    );
    {
        let sessions = state.sessions.lock().unwrap();
        let parent = sessions.get(&parent_id).unwrap();
        let child = sessions.get(&child_hub_id).unwrap();
        assert_eq!(child.replay.len(), 4);
        assert_eq!(child.registration.run_state, HubRunState::Idle);
        assert_eq!(parent.registration.run_state, HubRunState::Running);
    }

    // Parent heartbeats refresh last_seen on children without changing
    // their own run_state.
    {
        let mut sessions = state.sessions.lock().unwrap();
        sessions.get_mut(&parent_id).unwrap().last_seen_ts = 0;
        sessions.get_mut(&child_hub_id).unwrap().last_seen_ts = 0;
    }
    state.record_heartbeat(&parent_id, HubRunState::WaitingAsk, 1);
    {
        let sessions = state.sessions.lock().unwrap();
        let parent = sessions.get(&parent_id).unwrap();
        let child = sessions.get(&child_hub_id).unwrap();
        assert_ne!(parent.last_seen_ts, 0);
        assert_eq!(child.last_seen_ts, parent.last_seen_ts);
        assert_eq!(parent.registration.run_state, HubRunState::WaitingAsk);
        assert_eq!(child.registration.run_state, HubRunState::Idle);
    }

    // Retired-child uploads likewise consume their shared sequence without
    // storing an event or creating a gap for the following accepted event.
    state.retire_child(&parent_id, 1, "child-a");
    state.record_event(
        make_upload(
            epoch,
            11,
            "parent",
            Some("child-a"),
            HubEvent::TextDelta {
                text: "retired".to_string(),
            },
        ),
        &parent_id,
        1,
    );
    {
        let sessions = state.sessions.lock().unwrap();
        let parent = sessions.get(&parent_id).unwrap();
        assert_eq!(parent.producer_cursors[0].max_seq, 11);
        assert_eq!(parent.replay.len(), 4);
        assert!(!sessions.contains_key(&child_hub_id));
    }
    let after_retired = state.snapshot_metrics();
    assert_eq!(after_retired.events_accepted, 6);
    assert_eq!(after_retired.events_missing_from_producer, 3);
    state.record_event(
        make_upload(
            epoch,
            12,
            "parent",
            None,
            HubEvent::TextDelta {
                text: "parent-12".to_string(),
            },
        ),
        &parent_id,
        1,
    );
    {
        let sessions = state.sessions.lock().unwrap();
        let parent = sessions.get(&parent_id).unwrap();
        assert_eq!(parent.replay.len(), 5);
        assert_eq!(parent.producer_cursors[0].max_seq, 12);
        assert_eq!(
            parent.replay[4].envelope.event,
            HubEvent::TextDelta {
                text: "parent-12".to_string()
            }
        );
    }
    let after_followup = state.snapshot_metrics();
    assert_eq!(after_followup.events_accepted, 7);
    assert_eq!(after_followup.events_missing_from_producer, 3);
}

#[test]
fn child_reregister_updates_metadata_and_cap_and_retire_remove_record() {
    let state = test_hub_state();
    let fp = node_fingerprint(&state.install_key);
    let (tx, _rx) = mpsc::channel(HUB_NODE_COMMAND_QUEUE_CAPACITY);
    let parent_id = state
        .register_session(sample_registration("parent"), &fp, 1, tx)
        .expect("register parent");
    state.register_child(&parent_id, 1, sample_child_registration("child-update"));
    let child_hub_id = derive_child_hub_session_id(&fp, "parent", "child-update");
    state.record_event(
        make_upload(
            "epoch",
            1,
            "parent",
            Some("child-update"),
            HubEvent::TextDelta {
                text: "kept".to_string(),
            },
        ),
        &parent_id,
        1,
    );
    let (stream_epoch, replay_len) = {
        let sessions = state.sessions.lock().unwrap();
        let child = sessions.get(&child_hub_id).unwrap();
        (child.stream_epoch.clone(), child.replay.len())
    };
    assert_eq!(replay_len, 1);

    let updated = HubChildRegistration {
        child_id: "child-update".to_string(),
        label: "Updated label".to_string(),
        provider: "google".to_string(),
        model: "gemini-3".to_string(),
        run_state: HubRunState::Finished,
    };
    state.register_child(&parent_id, 1, updated.clone());
    {
        let sessions = state.sessions.lock().unwrap();
        let parent = sessions.get(&parent_id).unwrap();
        assert_eq!(parent.children.len(), 1);
        let child = sessions.get(&child_hub_id).unwrap();
        assert_eq!(child.child_label.as_deref(), Some("Updated label"));
        assert!(child.connected);
        assert_eq!(child.connection_id, 1);
        assert_eq!(child.registration.provider, "google");
        assert_eq!(child.registration.model, "gemini-3");
        assert_eq!(child.registration.run_state, HubRunState::Finished);
        assert_eq!(
            child.registration.session_name,
            sample_registration("parent").session_name
        );
        assert_eq!(child.stream_epoch, stream_epoch);
        assert_eq!(child.replay.len(), replay_len);
        assert_eq!(child.next_seq, 2);
    }

    state.retire_child(&parent_id, 1, "bad/child");
    state.retire_child(&parent_id, 1, "missing-child");
    {
        let sessions = state.sessions.lock().unwrap();
        assert!(sessions.contains_key(&child_hub_id));
    }
    state.retire_child(&parent_id, 1, "child-update");
    {
        let sessions = state.sessions.lock().unwrap();
        assert!(!sessions.contains_key(&child_hub_id));
        assert!(sessions.get(&parent_id).unwrap().children.is_empty());
    }

    for i in 0..HUB_MAX_CHILDREN_PER_SESSION {
        state.register_child(
            &parent_id,
            1,
            sample_child_registration(&format!("cap-child-{i}")),
        );
    }
    let too_many = sample_child_registration("cap-child-extra");
    state.register_child(&parent_id, 1, too_many);
    let mut invalid = sample_child_registration("invalid-child");
    invalid.label = "l".repeat(crate::hub::protocol::HUB_CHILD_LABEL_MAX_BYTES + 1);
    state.register_child(&parent_id, 1, invalid);
    state.register_child(&parent_id, 1, sample_child_registration("bad/id"));
    {
        let sessions = state.sessions.lock().unwrap();
        let parent = sessions.get(&parent_id).unwrap();
        assert_eq!(parent.children.len(), HUB_MAX_CHILDREN_PER_SESSION);
        let extra_id = derive_child_hub_session_id(&fp, "parent", "cap-child-extra");
        assert!(!sessions.contains_key(&extra_id));
    }
    // Updating an existing child is still allowed at the cap.
    let mut cap_update = sample_child_registration("cap-child-0");
    cap_update.label = "cap-updated".to_string();
    cap_update.run_state = HubRunState::Finished;
    state.register_child(&parent_id, 1, cap_update);
    let cap_child_id = derive_child_hub_session_id(&fp, "parent", "cap-child-0");
    let sessions = state.sessions.lock().unwrap();
    let child = sessions.get(&cap_child_id).unwrap();
    assert_eq!(child.child_label.as_deref(), Some("cap-updated"));
    assert_eq!(child.registration.run_state, HubRunState::Finished);
}

#[test]
fn parent_takeover_preserves_child_replay_and_ignores_old_connection_frames() {
    let state = test_hub_state();
    let fp = node_fingerprint(&state.install_key);
    let (tx, _rx) = mpsc::channel(HUB_NODE_COMMAND_QUEUE_CAPACITY);
    let parent_id = state
        .register_session(sample_registration("parent-a"), &fp, 1, tx)
        .expect("register parent");
    state.register_child(&parent_id, 1, sample_child_registration("child-a"));
    state.register_child(&parent_id, 1, sample_child_registration("child-retire"));
    let child_hub_id = derive_child_hub_session_id(&fp, "parent-a", "child-a");
    let retire_hub_id = derive_child_hub_session_id(&fp, "parent-a", "child-retire");
    state.record_event(
        make_upload(
            "epoch-takeover",
            1,
            "parent-a",
            Some("child-a"),
            HubEvent::TextDelta {
                text: "before-reconnect".to_string(),
            },
        ),
        &parent_id,
        1,
    );
    let (old_child_epoch, old_replay_bytes, mut child_events) = {
        let sessions = state.sessions.lock().unwrap();
        let child = sessions.get(&child_hub_id).unwrap();
        assert_eq!(child.replay.len(), 1);
        assert_eq!(child.next_seq, 2);
        (
            child.stream_epoch.clone(),
            child.replay_bytes,
            child.events_tx.subscribe(),
        )
    };

    // A newer connection takes over the parent record; prior children are
    // preserved detached/offline so reattachment keeps their epoch and
    // replay, and can be reclaimed if unclaimed.
    let (tx, _rx) = mpsc::channel(HUB_NODE_COMMAND_QUEUE_CAPACITY);
    assert_eq!(
        state
            .register_session(sample_registration("parent-a"), &fp, 2, tx)
            .expect("takeover parent"),
        parent_id
    );
    {
        let sessions = state.sessions.lock().unwrap();
        let parent = sessions.get(&parent_id).unwrap();
        assert!(parent.connected);
        assert_eq!(parent.connection_id, 2);
        assert_eq!(
            parent.children,
            HashSet::from([child_hub_id.clone(), retire_hub_id.clone()])
        );
        let child = sessions.get(&child_hub_id).expect("child preserved");
        assert!(!child.connected);
        assert_eq!(child.registration.run_state, HubRunState::Offline);
        assert_eq!(child.connection_id, 1);
        assert_eq!(child.stream_epoch, old_child_epoch);
        assert_eq!(child.replay.len(), 1);
        assert_eq!(child.next_seq, 2);
        assert_eq!(child.replay_bytes, old_replay_bytes);
        assert_eq!(
            child.replay[0].envelope.event,
            HubEvent::TextDelta {
                text: "before-reconnect".to_string()
            }
        );
    }

    // Delayed child frames from the superseded connection are ignored.
    state.register_child(&parent_id, 1, sample_child_registration("stale-child"));
    state.register_child(
        &parent_id,
        1,
        HubChildRegistration {
            label: "stale-update".to_string(),
            ..sample_child_registration("child-a")
        },
    );
    state.retire_child(&parent_id, 1, "child-a");
    {
        let sessions = state.sessions.lock().unwrap();
        let stale_id = derive_child_hub_session_id(&fp, "parent-a", "stale-child");
        assert!(!sessions.contains_key(&stale_id));
        let child = sessions.get(&child_hub_id).expect("child still present");
        assert_eq!(child.child_label.as_deref(), Some("label-child-a"));
        assert_eq!(child.connection_id, 1);
    }

    // A detached stale-connection child upload consumes the parent
    // sequence without storing an event.
    state.record_event(
        make_upload(
            "epoch-takeover",
            2,
            "parent-a",
            Some("child-a"),
            HubEvent::TextDelta {
                text: "stale child".to_string(),
            },
        ),
        &parent_id,
        2,
    );
    {
        let sessions = state.sessions.lock().unwrap();
        let parent = sessions.get(&parent_id).unwrap();
        let child = sessions.get(&child_hub_id).unwrap();
        assert_eq!(parent.producer_cursors[0].max_seq, 2);
        assert_eq!(child.replay.len(), 1);
    }
    assert_eq!(state.snapshot_metrics().events_accepted, 1);
    assert_eq!(state.snapshot_metrics().events_missing_from_producer, 0);

    let reattached = HubChildRegistration {
        child_id: "child-a".to_string(),
        label: "Reattached".to_string(),
        provider: "google".to_string(),
        model: "gemini".to_string(),
        run_state: HubRunState::Finished,
    };
    state.register_child(&parent_id, 2, reattached);
    {
        let sessions = state.sessions.lock().unwrap();
        let parent = sessions.get(&parent_id).unwrap();
        assert_eq!(
            parent.children,
            HashSet::from([child_hub_id.clone(), retire_hub_id.clone()])
        );
        let child = sessions.get(&child_hub_id).unwrap();
        assert!(child.connected);
        assert_eq!(child.connection_id, 2);
        assert_eq!(child.child_label.as_deref(), Some("Reattached"));
        assert_eq!(child.registration.run_state, HubRunState::Finished);
        assert_eq!(child.registration.provider, "google");
        assert_eq!(child.registration.model, "gemini");
        assert_eq!(child.stream_epoch, old_child_epoch);
        assert_eq!(child.replay.len(), 1);
        assert_eq!(child.next_seq, 2);
        assert_eq!(child.replay_bytes, old_replay_bytes);
    }

    // Replayed old parent sequence is still deduplicated; a new child event
    // appends to the preserved `events_tx`/replay under the same epoch.
    state.record_event(
        make_upload(
            "epoch-takeover",
            1,
            "parent-a",
            Some("child-a"),
            HubEvent::TextDelta {
                text: "duplicate".to_string(),
            },
        ),
        &parent_id,
        2,
    );
    assert_eq!(state.snapshot_metrics().events_duplicate, 1);
    state.record_event(
        make_upload(
            "epoch-takeover",
            3,
            "parent-a",
            Some("child-a"),
            HubEvent::TextDelta {
                text: "after-reconnect".to_string(),
            },
        ),
        &parent_id,
        2,
    );
    {
        let sessions = state.sessions.lock().unwrap();
        let child = sessions.get(&child_hub_id).unwrap();
        assert_eq!(child.replay.len(), 2);
        assert_eq!(child.next_seq, 3);
        assert_eq!(child.stream_epoch, old_child_epoch);
        assert_eq!(child.replay[1].envelope.seq, 2);
        assert_eq!(
            child.replay[1].envelope.event,
            HubEvent::TextDelta {
                text: "after-reconnect".to_string()
            }
        );
    }
    assert_eq!(state.snapshot_metrics().events_accepted, 2);
    let pushed = child_events.try_recv().expect("preserved events_tx");
    assert_eq!(pushed.envelope.seq, 2);
    assert_eq!(
        pushed.envelope.event,
        HubEvent::TextDelta {
            text: "after-reconnect".to_string()
        }
    );

    // Retiring a child that was never reattached on the new connection
    // still removes its preserved record.
    state.retire_child(&parent_id, 2, "child-retire");
    {
        let sessions = state.sessions.lock().unwrap();
        assert!(!sessions.contains_key(&retire_hub_id));
        assert_eq!(
            sessions.get(&parent_id).unwrap().children,
            HashSet::from([child_hub_id.clone()])
        );
    }

    state.mark_connection_offline(&parent_id, 2);
    {
        let sessions = state.sessions.lock().unwrap();
        let parent = sessions.get(&parent_id).unwrap();
        let child = sessions.get(&child_hub_id).unwrap();
        assert!(!parent.connected);
        assert_eq!(parent.registration.run_state, HubRunState::Offline);
        assert!(parent.command_tx.is_none());
        assert!(!child.connected);
        assert_eq!(child.registration.run_state, HubRunState::Offline);
        assert!(child.command_tx.is_none());
        assert_eq!(child.stream_epoch, old_child_epoch);
        assert_eq!(child.replay.len(), 2);
    }
}

#[test]
fn same_connection_switch_away_and_back_drops_old_children_and_reclaims_cap() {
    let state = test_hub_state();
    let fp = node_fingerprint(&state.install_key);
    let (tx, _rx) = mpsc::channel(HUB_NODE_COMMAND_QUEUE_CAPACITY);
    let parent_a = state
        .register_session(sample_registration("sess-switch-a"), &fp, 1, tx)
        .expect("register parent a");
    for i in 0..HUB_MAX_CHILDREN_PER_SESSION {
        state.register_child(
            &parent_a,
            1,
            sample_child_registration(&format!("old-child-{i}")),
        );
    }
    let old_child_ids: Vec<String> = (0..HUB_MAX_CHILDREN_PER_SESSION)
        .map(|i| derive_child_hub_session_id(&fp, "sess-switch-a", &format!("old-child-{i}")))
        .collect();
    let (tx, _rx) = mpsc::channel(HUB_NODE_COMMAND_QUEUE_CAPACITY);
    let parent_b = state
        .register_session(sample_registration("sess-switch-b"), &fp, 1, tx)
        .expect("register parent b");
    state.mark_connection_offline(&parent_a, 1);
    {
        let sessions = state.sessions.lock().unwrap();
        assert!(!sessions.get(&parent_a).unwrap().connected);
        assert!(
            old_child_ids
                .iter()
                .all(|child_id| sessions.contains_key(child_id)),
            "switching away keeps prior children offline until reactivation"
        );
        assert!(sessions.get(&parent_b).unwrap().connected);
    }

    // Switching back on the same connection reactivates A and drops its
    // stale children, freeing the child cap for fresh registrations.
    let (tx, _rx) = mpsc::channel(HUB_NODE_COMMAND_QUEUE_CAPACITY);
    assert_eq!(
        state
            .register_session(sample_registration("sess-switch-a"), &fp, 1, tx)
            .expect("reactivate parent a"),
        parent_a
    );
    {
        let sessions = state.sessions.lock().unwrap();
        let parent = sessions.get(&parent_a).unwrap();
        assert!(parent.connected);
        assert!(parent.children.is_empty());
        assert!(
            old_child_ids
                .iter()
                .all(|child_id| !sessions.contains_key(child_id)),
            "reactivated parent must not retain stale child records"
        );
    }
    state.register_child(&parent_a, 1, sample_child_registration("fresh-child"));
    let fresh_id = derive_child_hub_session_id(&fp, "sess-switch-a", "fresh-child");
    {
        let sessions = state.sessions.lock().unwrap();
        let parent = sessions.get(&parent_a).unwrap();
        assert_eq!(parent.children, HashSet::from([fresh_id.clone()]));
        assert_eq!(
            sessions.get(&fresh_id).unwrap().child_label.as_deref(),
            Some("label-fresh-child")
        );
    }
}

#[test]
fn detached_children_are_protected_during_sync_and_cleaned_at_complete_or_offline() {
    let state = test_hub_state();
    let fp = node_fingerprint(&state.install_key);
    let (tx, _rx) = mpsc::channel(HUB_NODE_COMMAND_QUEUE_CAPACITY);
    let parent_id = state
        .register_session(sample_registration("parent-cap"), &fp, 1, tx)
        .expect("register parent");
    state.register_child(&parent_id, 1, sample_child_registration("old-unclaimed"));
    let old_hub_id = derive_child_hub_session_id(&fp, "parent-cap", "old-unclaimed");
    let (tx, _rx) = mpsc::channel(HUB_NODE_COMMAND_QUEUE_CAPACITY);
    state
        .register_session(sample_registration("parent-cap"), &fp, 2, tx)
        .expect("reconnect parent");
    {
        let sessions = state.sessions.lock().unwrap();
        assert!(sessions.get(&parent_id).unwrap().children_sync_pending);
    }
    for i in 0..(HUB_MAX_CHILDREN_PER_SESSION - 1) {
        state.register_child(
            &parent_id,
            2,
            sample_child_registration(&format!("new-{i}")),
        );
    }
    {
        let sessions = state.sessions.lock().unwrap();
        let parent = sessions.get(&parent_id).unwrap();
        assert_eq!(parent.children.len(), HUB_MAX_CHILDREN_PER_SESSION);
        assert!(sessions.contains_key(&old_hub_id));
        assert_eq!(sessions.get(&old_hub_id).unwrap().connection_id, 1);
        assert!(!sessions.get(&old_hub_id).unwrap().connected);
    }
    // During the pending reconnect batch new children are accepted without
    // reclaiming detached children that may still be re-registered.
    state.register_child(&parent_id, 2, sample_child_registration("new-final"));
    let final_hub_id = derive_child_hub_session_id(&fp, "parent-cap", "new-final");
    {
        let sessions = state.sessions.lock().unwrap();
        let parent = sessions.get(&parent_id).unwrap();
        assert_eq!(parent.children.len(), HUB_MAX_CHILDREN_PER_SESSION + 1);
        assert!(sessions.contains_key(&old_hub_id));
        assert!(sessions.contains_key(&final_hub_id));
    }
    // ChildSyncComplete prunes unattached detached children and restores cap.
    state.complete_child_sync(&parent_id, 2);
    {
        let sessions = state.sessions.lock().unwrap();
        let parent = sessions.get(&parent_id).unwrap();
        assert!(!parent.children_sync_pending);
        assert_eq!(parent.children.len(), HUB_MAX_CHILDREN_PER_SESSION);
        assert!(!sessions.contains_key(&old_hub_id));
        assert!(!parent.children.contains(&old_hub_id));
        assert!(sessions.contains_key(&final_hub_id));
        assert!(parent.children.contains(&final_hub_id));
    }

    // Unclaimed detached children are dropped when the parent goes offline.
    let (tx, _rx) = mpsc::channel(HUB_NODE_COMMAND_QUEUE_CAPACITY);
    let offline_parent = state
        .register_session(sample_registration("parent-detached-offline"), &fp, 1, tx)
        .expect("register offline parent");
    state.register_child(
        &offline_parent,
        1,
        sample_child_registration("detached-offline-child"),
    );
    let detached_hub_id =
        derive_child_hub_session_id(&fp, "parent-detached-offline", "detached-offline-child");
    let (tx, _rx) = mpsc::channel(HUB_NODE_COMMAND_QUEUE_CAPACITY);
    state
        .register_session(sample_registration("parent-detached-offline"), &fp, 2, tx)
        .expect("reconnect offline parent");
    {
        let sessions = state.sessions.lock().unwrap();
        assert!(sessions.contains_key(&detached_hub_id));
    }
    state.mark_connection_offline(&offline_parent, 2);
    {
        let sessions = state.sessions.lock().unwrap();
        let parent = sessions.get(&offline_parent).unwrap();
        assert!(!parent.children_sync_pending);
        assert!(!sessions.contains_key(&detached_hub_id));
        assert!(parent.children.is_empty());
    }
}

#[test]
fn missing_child_upload_with_skipped_sequence_puts_gap_notice_on_parent_stream() {
    let state = test_hub_state();
    let fp = node_fingerprint(&state.install_key);
    let (tx, _rx) = mpsc::channel(HUB_NODE_COMMAND_QUEUE_CAPACITY);
    let parent_id = state
        .register_session(sample_registration("parent-gap"), &fp, 1, tx)
        .expect("register parent");
    state.record_event(
        make_upload(
            "epoch-gap",
            3,
            "parent-gap",
            Some("unknown-child"),
            HubEvent::TextDelta {
                text: "ignored".to_string(),
            },
        ),
        &parent_id,
        1,
    );
    {
        let sessions = state.sessions.lock().unwrap();
        let parent = sessions.get(&parent_id).unwrap();
        assert_eq!(parent.producer_cursors[0].max_seq, 3);
        assert_eq!(parent.replay.len(), 1);
        assert_eq!(parent.replay[0].envelope.seq, 1);
        assert_eq!(parent.replay[0].envelope.session_id, "parent-gap");
        assert_eq!(
            parent.replay[0].envelope.event,
            HubEvent::Notice {
                message: "2 event(s) did not reach the hub".to_string()
            }
        );
        let unknown_hub_id = derive_child_hub_session_id(&fp, "parent-gap", "unknown-child");
        assert!(!sessions.contains_key(&unknown_hub_id));
    }
    let metrics = state.snapshot_metrics();
    assert_eq!(metrics.events_accepted, 0);
    assert_eq!(metrics.events_missing_from_producer, 2);
    assert_eq!(metrics.events_truncated, 0);
    state.record_event(
        make_upload(
            "epoch-gap",
            4,
            "parent-gap",
            None,
            HubEvent::TextDelta {
                text: "after".to_string(),
            },
        ),
        &parent_id,
        1,
    );
    {
        let sessions = state.sessions.lock().unwrap();
        let parent = sessions.get(&parent_id).unwrap();
        assert_eq!(parent.replay.len(), 2);
        assert_eq!(parent.replay[1].envelope.seq, 2);
        assert_eq!(
            parent.replay[1].envelope.event,
            HubEvent::TextDelta {
                text: "after".to_string()
            }
        );
    }
    let metrics = state.snapshot_metrics();
    assert_eq!(metrics.events_accepted, 1);
    assert_eq!(metrics.events_missing_from_producer, 2);

    // A skipped sequence for a retired child likewise lands the gap notice
    // on the parent stream without storing a child event.
    state.register_child(&parent_id, 1, sample_child_registration("retired-child"));
    let retired_hub_id = derive_child_hub_session_id(&fp, "parent-gap", "retired-child");
    state.retire_child(&parent_id, 1, "retired-child");
    state.record_event(
        make_upload(
            "epoch-gap",
            6,
            "parent-gap",
            Some("retired-child"),
            HubEvent::TextDelta {
                text: "retired-ignored".to_string(),
            },
        ),
        &parent_id,
        1,
    );
    {
        let sessions = state.sessions.lock().unwrap();
        let parent = sessions.get(&parent_id).unwrap();
        assert_eq!(parent.producer_cursors[0].max_seq, 6);
        assert_eq!(parent.replay.len(), 3);
        assert_eq!(
            parent.replay[2].envelope.event,
            HubEvent::Notice {
                message: "1 event(s) did not reach the hub".to_string()
            }
        );
        assert!(!sessions.contains_key(&retired_hub_id));
    }
    let metrics = state.snapshot_metrics();
    assert_eq!(metrics.events_accepted, 1);
    assert_eq!(metrics.events_missing_from_producer, 3);
}

#[test]
fn parent_metadata_reregister_propagates_inherited_fields_to_children_only() {
    let state = test_hub_state();
    let fp = node_fingerprint(&state.install_key);
    let (tx, _rx) = mpsc::channel(HUB_NODE_COMMAND_QUEUE_CAPACITY);
    let initial = HubSessionRegistration {
        session_id: "parent-meta".to_string(),
        session_name: "old-name".to_string(),
        machine: "old-machine".to_string(),
        cwd: "/old/cwd".to_string(),
        provider: "openai".to_string(),
        model: "gpt-5".to_string(),
        run_state: HubRunState::Idle,
        capabilities: HubCapabilities::default(),
    };
    let parent_id = state
        .register_session(initial, &fp, 1, tx)
        .expect("register parent");
    let child_reg = HubChildRegistration {
        child_id: "child-meta".to_string(),
        label: "Child".to_string(),
        provider: "anthropic".to_string(),
        model: "claude-x".to_string(),
        run_state: HubRunState::Idle,
    };
    state.register_child(&parent_id, 1, child_reg);
    let child_hub_id = derive_child_hub_session_id(&fp, "parent-meta", "child-meta");
    state.record_event(
        make_upload(
            "epoch-meta",
            1,
            "parent-meta",
            Some("child-meta"),
            HubEvent::TextDelta {
                text: "kept".to_string(),
            },
        ),
        &parent_id,
        1,
    );
    let (child_epoch, child_replay) = {
        let sessions = state.sessions.lock().unwrap();
        let child = sessions.get(&child_hub_id).unwrap();
        (child.stream_epoch.clone(), child.replay.len())
    };

    let updated = HubSessionRegistration {
        session_id: "parent-meta".to_string(),
        session_name: "new-name".to_string(),
        machine: "new-machine".to_string(),
        cwd: "/new/cwd".to_string(),
        provider: "google".to_string(),
        model: "gemini".to_string(),
        run_state: HubRunState::Running,
        capabilities: HubCapabilities::default(),
    };
    let (tx, _rx) = mpsc::channel(HUB_NODE_COMMAND_QUEUE_CAPACITY);
    assert_eq!(
        state
            .register_session(updated, &fp, 1, tx)
            .expect("update parent metadata"),
        parent_id
    );
    let sessions = state.sessions.lock().unwrap();
    let child = sessions.get(&child_hub_id).expect("child kept");
    assert_eq!(child.registration.session_name, "new-name");
    assert_eq!(child.registration.machine, "new-machine");
    assert_eq!(child.registration.cwd, "/new/cwd");
    assert_eq!(child.registration.provider, "anthropic");
    assert_eq!(child.registration.model, "claude-x");
    assert_eq!(child.registration.run_state, HubRunState::Idle);
    assert_eq!(
        child.registration.capabilities,
        HubCapabilities {
            live_stream: true,
            interrupt: false,
            ask: false,
        }
    );
    assert_eq!(child.stream_epoch, child_epoch);
    assert_eq!(child.replay.len(), child_replay);
}

#[test]
fn offline_eviction_counts_parents_only_and_removes_children_and_orphans() {
    let state = test_hub_state();
    let fp = node_fingerprint(&state.install_key);
    let mut pairs = Vec::new();
    for i in 0..HUB_MAX_OFFLINE_SESSIONS {
        let local_session_id = format!("offline-parent-{i:03}");
        let child_id = format!("child-{i:03}");
        let (tx, _rx) = mpsc::channel(HUB_NODE_COMMAND_QUEUE_CAPACITY);
        let parent_id = state
            .register_session(sample_registration(&local_session_id), &fp, 1, tx)
            .expect("register offline parent");
        state.register_child(&parent_id, 1, sample_child_registration(&child_id));
        let child_hub_id = derive_child_hub_session_id(&fp, &local_session_id, &child_id);
        state.mark_connection_offline(&parent_id, 1);
        pairs.push((parent_id, child_hub_id));
    }
    {
        let sessions = state.sessions.lock().unwrap();
        assert_eq!(sessions.len(), HUB_MAX_OFFLINE_SESSIONS * 2);
        assert_eq!(
            sessions
                .values()
                .filter(|r| !r.connected && r.parent_hub_session_id.is_none())
                .count(),
            HUB_MAX_OFFLINE_SESSIONS,
            "offline children must not count against the parent cap"
        );
    }

    // Adding one more offline parent+child parents count 129; one oldest
    // parent and its child are evicted together.
    let extra_local = "offline-parent-extra";
    let (tx, _rx) = mpsc::channel(HUB_NODE_COMMAND_QUEUE_CAPACITY);
    let extra_parent = state
        .register_session(sample_registration(extra_local), &fp, 1, tx)
        .expect("register extra parent");
    state.register_child(&extra_parent, 1, sample_child_registration("child-extra"));
    let extra_child = derive_child_hub_session_id(&fp, extra_local, "child-extra");
    state.mark_connection_offline(&extra_parent, 1);
    pairs.push((extra_parent, extra_child));
    let sessions = state.sessions.lock().unwrap();
    assert_eq!(sessions.len(), HUB_MAX_OFFLINE_SESSIONS * 2);
    let missing: Vec<_> = pairs
        .iter()
        .filter(|(parent_id, _)| !sessions.contains_key(parent_id))
        .collect();
    assert_eq!(missing.len(), 1, "exactly one offline parent evicted");
    assert!(
        !sessions.contains_key(&missing[0].1),
        "evicted parent's child must be removed too"
    );
    assert_eq!(
        sessions
            .values()
            .filter(|r| r.parent_hub_session_id.is_none())
            .count(),
        HUB_MAX_OFFLINE_SESSIONS
    );
    assert_eq!(
        sessions
            .values()
            .filter(|r| r.parent_hub_session_id.is_some())
            .count(),
        HUB_MAX_OFFLINE_SESSIONS
    );

    // Defensive orphan cleanup: a child whose parent disappeared is removed
    // the next time session eviction runs.
    let (orphan_parent, orphan_child) = pairs
        .iter()
        .find(|(parent_id, child_id)| {
            sessions.contains_key(parent_id) && sessions.contains_key(child_id)
        })
        .cloned()
        .expect("remaining parent/child pair");
    drop(sessions);
    {
        let mut sessions = state.sessions.lock().unwrap();
        sessions.remove(&orphan_parent);
    }
    let (tx, _rx) = mpsc::channel(HUB_NODE_COMMAND_QUEUE_CAPACITY);
    state
        .register_session(sample_registration("trigger-cleanup"), &fp, 1, tx)
        .expect("register cleanup trigger");
    let sessions = state.sessions.lock().unwrap();
    assert!(
        !sessions.contains_key(&orphan_child),
        "orphan child must be removed once its parent is gone"
    );
}

#[tokio::test]
async fn hub_child_http_routes_are_view_only_403_and_parent_commands_still_work() {
    let mut hub = start_hub_with_node("sess-child-http").await;
    let child_hub_id =
        derive_child_hub_session_id(&hub.node_fingerprint, "sess-child-http", "child-http");
    let mut commands = hub.node.take_commands().expect("command receiver");
    hub.node
        .register_child(sample_child_registration("child-http"));
    wait_for_sessions(&hub.http, &hub.base_url, &hub.token, |list| {
        list.len() == 2
            && list.iter().any(|session| {
                session.hub_session_id == child_hub_id
                    && session.parent_hub_session_id.as_deref() == Some(hub.hub_id.as_str())
                    && session.child_label.as_deref() == Some("label-child-http")
                    && session.run_state == HubRunState::Running
                    && session.capabilities
                        == HubCapabilities {
                            live_stream: true,
                            interrupt: false,
                            ask: false,
                        }
                    && session.cwd == sample_registration("sess-child-http").cwd
            })
    })
    .await;

    let child_url = format!("{}/api/sessions/{child_hub_id}", hub.base_url);
    let prompt = hub
        .http
        .post(format!("{child_url}/prompt"))
        .header("Authorization", format!("Bearer {}", hub.token))
        .json(&json!({"text": "not allowed"}))
        .send()
        .await
        .expect("POST child prompt");
    assert_eq!(prompt.status().as_u16(), 403);
    let body: Value = prompt.json().await.expect("child prompt error json");
    assert_eq!(body["error"], "child sessions are view-only");

    let cancel = hub
        .http
        .post(format!("{child_url}/cancel"))
        .header("Authorization", format!("Bearer {}", hub.token))
        .send()
        .await
        .expect("POST child cancel");
    assert_eq!(cancel.status().as_u16(), 403);
    let body: Value = cancel.json().await.expect("child cancel error json");
    assert_eq!(body["error"], "child sessions are view-only");

    let ask = hub
        .http
        .post(format!("{child_url}/ask/req-1"))
        .header("Authorization", format!("Bearer {}", hub.token))
        .json(&json!({"option": 0}))
        .send()
        .await
        .expect("POST child ask");
    assert_eq!(ask.status().as_u16(), 403);
    let body: Value = ask.json().await.expect("child ask error json");
    assert_eq!(body["error"], "child sessions are view-only");
    assert!(
        timeout(Duration::from_millis(100), commands.recv())
            .await
            .is_err(),
        "child commands must never be dispatched to the node"
    );

    // Parent prompt and cancel still dispatch and acknowledge normally.
    for (path, payload, expected) in [
        (
            format!("{}/api/sessions/{}/prompt", hub.base_url, hub.hub_id),
            Some(json!({"text": "parent prompt"})),
            HubCommand::Prompt {
                text: "parent prompt".to_string(),
            },
        ),
        (
            format!("{}/api/sessions/{}/cancel", hub.base_url, hub.hub_id),
            None,
            HubCommand::Cancel,
        ),
    ] {
        let http = hub.http.clone();
        let token = hub.token.clone();
        let request = tokio::spawn(async move {
            let mut req = http
                .post(path)
                .header("Authorization", format!("Bearer {token}"));
            if let Some(payload) = payload {
                req = req.json(&payload);
            }
            req.send().await.expect("POST parent command")
        });
        let command = timeout(Duration::from_secs(2), commands.recv())
            .await
            .expect("parent command dispatched")
            .expect("command channel open");
        assert_eq!(command.session_id, "sess-child-http");
        assert_eq!(command.command, expected);
        command.ack(true, None);
        let response = timeout(Duration::from_secs(2), request)
            .await
            .expect("parent command response")
            .expect("request task");
        assert_eq!(response.status().as_u16(), 200);
    }
}

#[tokio::test]
async fn hub_child_events_stream_only_to_child_and_child_stream_requires_auth() {
    let hub = start_hub_with_node("sess-child-stream").await;
    hub.node
        .register_child(sample_child_registration("child-a"));
    hub.node
        .register_child(sample_child_registration("child-b"));
    let child_a_hub_id = child_id_for_test(&hub, "sess-child-stream", "child-a");
    let child_b_hub_id = child_id_for_test(&hub, "sess-child-stream", "child-b");
    wait_for_sessions(&hub.http, &hub.base_url, &hub.token, |list| {
        list.len() == 3
            && list.iter().any(|s| s.hub_session_id == hub.hub_id)
            && list.iter().any(|s| s.hub_session_id == child_a_hub_id)
            && list.iter().any(|s| s.hub_session_id == child_b_hub_id)
    })
    .await;

    let mut parent_stream = open_sse_stream(hub.server.http_addr(), &hub.hub_id, &hub.token).await;
    let mut child_a_stream =
        open_sse_stream(hub.server.http_addr(), &child_a_hub_id, &hub.token).await;
    let mut child_b_stream =
        open_sse_stream(hub.server.http_addr(), &child_b_hub_id, &hub.token).await;

    // Parent event must not reach either child stream: each child's own
    // sentinel is queued immediately after it, so the child's next frame
    // must be that sentinel (any leaked parent event would arrive first).
    hub.node.send_event(HubEvent::TextDelta {
        text: "parent-live".to_string(),
    });
    hub.node.send_child_event(
        "child-a",
        HubEvent::TextDelta {
            text: "child-a-sentinel-1".to_string(),
        },
    );
    hub.node.send_child_event(
        "child-b",
        HubEvent::TextDelta {
            text: "child-b-sentinel-1".to_string(),
        },
    );
    let parent_env = timeout(
        Duration::from_secs(5),
        read_next_sse_envelope(&mut parent_stream),
    )
    .await
    .expect("parent live event");
    let parent_epoch = parent_env.stream_epoch.clone();
    assert_eq!(parent_env.seq, 1);
    assert_eq!(parent_env.session_id, "sess-child-stream");
    assert_eq!(
        parent_env.event,
        HubEvent::TextDelta {
            text: "parent-live".to_string()
        }
    );
    let child_a_env = timeout(
        Duration::from_secs(5),
        read_next_sse_envelope(&mut child_a_stream),
    )
    .await
    .expect("child-a sentinel after parent event");
    let child_a_epoch = child_a_env.stream_epoch.clone();
    assert_eq!(child_a_env.seq, 1);
    assert_eq!(child_a_env.session_id, "child-a");
    assert_ne!(child_a_epoch, parent_epoch);
    assert_eq!(
        child_a_env.event,
        HubEvent::TextDelta {
            text: "child-a-sentinel-1".to_string()
        },
        "parent event must not reach child-a stream"
    );
    let child_b_env = timeout(
        Duration::from_secs(5),
        read_next_sse_envelope(&mut child_b_stream),
    )
    .await
    .expect("child-b sentinel after parent event");
    let child_b_epoch = child_b_env.stream_epoch.clone();
    assert_eq!(child_b_env.seq, 1);
    assert_eq!(child_b_env.session_id, "child-b");
    assert_ne!(child_b_epoch, parent_epoch);
    assert_ne!(child_b_epoch, child_a_epoch);
    assert_eq!(
        child_b_env.event,
        HubEvent::TextDelta {
            text: "child-b-sentinel-1".to_string()
        },
        "parent event must not reach sibling stream"
    );

    // A child-a event must not reach the parent or sibling stream: queue
    // parent and child-b sentinels immediately after it and assert order.
    hub.node.send_child_event(
        "child-a",
        HubEvent::UserMessage {
            text: "child-live".to_string(),
        },
    );
    hub.node.send_event(HubEvent::TextDelta {
        text: "parent-sentinel-2".to_string(),
    });
    hub.node.send_child_event(
        "child-b",
        HubEvent::TextDelta {
            text: "child-b-sentinel-2".to_string(),
        },
    );
    let parent_sentinel = timeout(
        Duration::from_secs(5),
        read_next_sse_envelope(&mut parent_stream),
    )
    .await
    .expect("parent sentinel after child event");
    assert_eq!(parent_sentinel.seq, 2);
    assert_eq!(parent_sentinel.session_id, "sess-child-stream");
    assert_eq!(parent_sentinel.stream_epoch, parent_epoch);
    assert_eq!(
        parent_sentinel.event,
        HubEvent::TextDelta {
            text: "parent-sentinel-2".to_string()
        },
        "child event must not reach parent stream"
    );
    let child_b_sentinel = timeout(
        Duration::from_secs(5),
        read_next_sse_envelope(&mut child_b_stream),
    )
    .await
    .expect("child-b sentinel after child-a event");
    assert_eq!(child_b_sentinel.seq, 2);
    assert_eq!(child_b_sentinel.session_id, "child-b");
    assert_eq!(child_b_sentinel.stream_epoch, child_b_epoch);
    assert_eq!(
        child_b_sentinel.event,
        HubEvent::TextDelta {
            text: "child-b-sentinel-2".to_string()
        },
        "child event must not reach sibling stream"
    );
    let child_a_live = timeout(
        Duration::from_secs(5),
        read_next_sse_envelope(&mut child_a_stream),
    )
    .await
    .expect("child-a live event");
    assert_eq!(child_a_live.seq, 2);
    assert_eq!(child_a_live.session_id, "child-a");
    assert_eq!(child_a_live.stream_epoch, child_a_epoch);
    assert_eq!(
        child_a_live.event,
        HubEvent::UserMessage {
            text: "child-live".to_string()
        }
    );

    let unauthorized = hub
        .http
        .get(format!(
            "{}/api/sessions/{child_a_hub_id}/stream",
            hub.base_url
        ))
        .send()
        .await
        .expect("GET child stream without auth");
    assert_eq!(unauthorized.status().as_u16(), 401);
}

fn child_id_for_test(hub: &TestNodeHub, parent_local_session_id: &str, child_id: &str) -> String {
    derive_child_hub_session_id(&hub.node_fingerprint, parent_local_session_id, child_id)
}

#[tokio::test]
async fn hub_child_stream_replays_gaps_and_resets_within_child_caps() {
    let hub = start_hub_with_node("sess-child-replay").await;
    hub.node
        .register_child(sample_child_registration("child-replay"));
    let child_hub_id = child_id_for_test(&hub, "sess-child-replay", "child-replay");
    wait_for_sessions(&hub.http, &hub.base_url, &hub.token, |list| {
        list.iter()
            .any(|s| s.hub_session_id == child_hub_id && s.child_label.is_some())
    })
    .await;

    let total = HUB_CHILD_REPLAY_CAPACITY + 5;
    for i in 1..=total {
        let event = if i == total {
            HubEvent::StatusUpdate {
                run_state: HubRunState::WaitingAsk,
                detail: None,
                queued: Vec::new(),
            }
        } else {
            // Notices, not deltas: a run of deltas would fold instead of evict.
            HubEvent::Notice {
                message: format!("child-event-{i}"),
            }
        };
        hub.node.send_child_event("child-replay", event);
    }
    wait_for_sessions(&hub.http, &hub.base_url, &hub.token, |list| {
        list.iter().any(|s| {
            s.hub_session_id == child_hub_id
                && s.event_count == HUB_CHILD_REPLAY_CAPACITY
                && s.run_state == HubRunState::WaitingAsk
                && s.connected
        }) && list
            .iter()
            .find(|s| s.hub_session_id == hub.hub_id)
            .is_some_and(|parent| parent.event_count == 0)
    })
    .await;

    let mut full = open_sse_stream(hub.server.http_addr(), &child_hub_id, &hub.token).await;
    let first = timeout(Duration::from_secs(5), read_next_sse_envelope(&mut full))
        .await
        .expect("first retained child event");
    let epoch = first.stream_epoch.clone();
    assert_eq!(first.seq, (total - HUB_CHILD_REPLAY_CAPACITY + 1) as u64);
    assert_eq!(first.session_id, "child-replay");
    assert_eq!(
        first.event,
        HubEvent::Notice {
            message: format!("child-event-{}", total - HUB_CHILD_REPLAY_CAPACITY + 1)
        }
    );
    drop(full);

    // Cursor inside the evicted prefix yields an exact Gap then retained events.
    let gap_cursor = format!("{epoch}:2");
    let mut gap_stream = open_sse_stream_with_last_event_id(
        hub.server.http_addr(),
        &child_hub_id,
        &hub.token,
        Some(&gap_cursor),
    )
    .await;
    let control = timeout(Duration::from_secs(5), read_next_sse_frame(&mut gap_stream))
        .await
        .expect("child gap control");
    assert_eq!(
        control,
        SseFrame::Control(HubStreamControl::Gap {
            stream_epoch: epoch.clone(),
            from_seq: 3,
            to_seq: 5,
            oldest_seq: Some(6),
            latest_seq: Some(total as u64),
        })
    );
    let retained = timeout(
        Duration::from_secs(5),
        read_next_sse_envelope(&mut gap_stream),
    )
    .await
    .expect("first retained after gap");
    assert_eq!(retained.seq, 6);
    assert_eq!(retained.stream_epoch, epoch);

    // Wrong epoch yields Reset with the child's own bounds and full replay.
    let wrong_epoch = if epoch == "0".repeat(32) {
        "1".repeat(32)
    } else {
        "0".repeat(32)
    };
    let mut reset_stream = open_sse_stream_with_last_event_id(
        hub.server.http_addr(),
        &child_hub_id,
        &hub.token,
        Some(&format!("{wrong_epoch}:1")),
    )
    .await;
    let control = timeout(
        Duration::from_secs(5),
        read_next_sse_frame(&mut reset_stream),
    )
    .await
    .expect("child reset control");
    assert_eq!(
        control,
        SseFrame::Control(HubStreamControl::Reset {
            stream_epoch: epoch.clone(),
            oldest_seq: Some(6),
            latest_seq: Some(total as u64),
        })
    );
    let replayed = timeout(
        Duration::from_secs(5),
        read_next_sse_envelope(&mut reset_stream),
    )
    .await
    .expect("first reset replay event");
    assert_eq!(replayed.seq, 6);
    assert_eq!(replayed.stream_epoch, epoch);
    assert_eq!(hub.server.metrics().sse_gap_notices, 1);
    assert_eq!(hub.server.metrics().sse_reset_notices, 1);
}

#[tokio::test]
async fn hub_server_session_switch_marks_previous_parent_children_offline() {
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
    let parent_a = derive_hub_session_id(&fp, "switch-a");
    let parent_b = derive_hub_session_id(&fp, "switch-b");
    let child_hub_id = derive_child_hub_session_id(&fp, "switch-a", "switch-child");

    let mut raw = connect_raw_node(&server, &node_key).await;
    write_frame(
        &mut raw,
        &HubFrame::Register(sample_registration("switch-a")),
    )
    .await;
    expect_register_accepted(&mut raw).await;
    write_frame(
        &mut raw,
        &HubFrame::ChildRegister(sample_child_registration("switch-child")),
    )
    .await;
    wait_for_sessions(&http, &base_url, &token, |list| {
        list.len() == 2
            && list
                .iter()
                .any(|s| s.hub_session_id == parent_a && s.connected)
            && list
                .iter()
                .any(|s| s.hub_session_id == child_hub_id && s.connected)
    })
    .await;

    write_frame(
        &mut raw,
        &HubFrame::Register(sample_registration("switch-b")),
    )
    .await;
    let sessions = wait_for_sessions(&http, &base_url, &token, |list| {
        list.len() == 3
            && list
                .iter()
                .any(|s| s.hub_session_id == parent_b && s.connected)
            && list
                .iter()
                .any(|s| s.hub_session_id == parent_a && !s.connected)
            && list
                .iter()
                .any(|s| s.hub_session_id == child_hub_id && !s.connected)
    })
    .await;
    let child = sessions
        .iter()
        .find(|s| s.hub_session_id == child_hub_id)
        .expect("child summary");
    assert_eq!(
        child.parent_hub_session_id.as_deref(),
        Some(parent_a.as_str())
    );
    assert_eq!(child.run_state, HubRunState::Offline);
    assert_eq!(
        child.capabilities,
        HubCapabilities {
            live_stream: true,
            interrupt: false,
            ask: false,
        }
    );

    // Switching back to A on the same connection reactivates A without
    // stale children from before the switch.
    write_frame(
        &mut raw,
        &HubFrame::Register(sample_registration("switch-a")),
    )
    .await;
    let sessions = wait_for_sessions(&http, &base_url, &token, |list| {
        list.len() == 2
            && list
                .iter()
                .any(|s| s.hub_session_id == parent_a && s.connected)
            && list
                .iter()
                .any(|s| s.hub_session_id == parent_b && !s.connected)
            && list.iter().all(|s| s.hub_session_id != child_hub_id)
    })
    .await;
    assert!(
        sessions.iter().all(|s| s.hub_session_id != child_hub_id),
        "reactivated parent must drop stale child records"
    );

    write_frame(
        &mut raw,
        &HubFrame::ChildRegister(sample_child_registration("fresh-child")),
    )
    .await;
    let fresh_child_id = derive_child_hub_session_id(&fp, "switch-a", "fresh-child");
    wait_for_sessions(&http, &base_url, &token, |list| {
        list.len() == 3
            && list
                .iter()
                .any(|s| s.hub_session_id == fresh_child_id && s.connected)
    })
    .await;
}

#[tokio::test]
async fn hub_server_child_retire_removes_summary_and_closes_child_stream() {
    let hub = start_hub_with_node("sess-child-retire").await;
    hub.node
        .register_child(sample_child_registration("child-retire"));
    let child_hub_id = child_id_for_test(&hub, "sess-child-retire", "child-retire");
    hub.node.send_child_event(
        "child-retire",
        HubEvent::TextDelta {
            text: "before-retire".to_string(),
        },
    );
    wait_for_sessions(&hub.http, &hub.base_url, &hub.token, |list| {
        list.iter()
            .any(|s| s.hub_session_id == child_hub_id && s.event_count == 1)
    })
    .await;
    let mut stream = open_sse_stream(hub.server.http_addr(), &child_hub_id, &hub.token).await;
    let first = timeout(Duration::from_secs(5), read_next_sse_envelope(&mut stream))
        .await
        .expect("child replay before retire");
    assert_eq!(first.seq, 1);
    assert_eq!(first.session_id, "child-retire");

    hub.node.retire_child("child-retire");
    let sessions = wait_for_sessions(&hub.http, &hub.base_url, &hub.token, |list| {
        list.len() == 1 && list[0].hub_session_id == hub.hub_id
    })
    .await;
    assert!(
        !sessions.iter().any(|s| s.hub_session_id == child_hub_id),
        "retired child must disappear from /api/sessions"
    );
    let mut buf = [0u8; 1];
    let read = timeout(Duration::from_secs(5), stream.read(&mut buf))
        .await
        .expect("child stream should close after retire")
        .expect("read closed child stream");
    assert_eq!(read, 0, "child stream should reach EOF after retire");
}

#[tokio::test]
async fn hub_client_reconnect_preserves_child_replay_and_reclaims_unclaimed_child_at_cap() {
    use rand::RngExt as _;

    let hub_key = InstallKey::generate();
    let mut node_secret = [0u8; 32];
    rand::rng().fill(&mut node_secret);
    let fp = node_fingerprint(&InstallKey::from_bytes(&node_secret));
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
    let http = http_client();
    let base_url = format!("http://{}", server.http_addr());
    let parent_local = "sess-e2e-child";
    let parent_hub = derive_hub_session_id(&fp, parent_local);
    let keep_hub = derive_child_hub_session_id(&fp, parent_local, "keep-child");
    let old_hub = derive_child_hub_session_id(&fp, parent_local, "old-unclaimed");

    let handle1 = HubClient::start(
        InstallKey::from_bytes(&node_secret),
        client_cfg.clone(),
        sample_registration(parent_local),
    );
    wait_until_connected(&handle1).await;
    handle1.register_child(sample_child_registration("keep-child"));
    handle1.register_child(sample_child_registration("old-unclaimed"));
    wait_for_sessions(&http, &base_url, &token, |list| {
        list.len() == 3
            && list
                .iter()
                .any(|s| s.hub_session_id == parent_hub && s.connected)
            && list
                .iter()
                .any(|s| s.hub_session_id == keep_hub && s.connected)
            && list
                .iter()
                .any(|s| s.hub_session_id == old_hub && s.connected)
    })
    .await;
    handle1.send_child_event(
        "keep-child",
        HubEvent::TextDelta {
            text: "keep-1".to_string(),
        },
    );
    handle1.send_child_event(
        "keep-child",
        HubEvent::TextDelta {
            text: "keep-2".to_string(),
        },
    );
    wait_for_sessions(&http, &base_url, &token, |list| {
        list.iter()
            .any(|s| s.hub_session_id == keep_hub && s.event_count == 2)
    })
    .await;

    let mut full = open_sse_stream(server.http_addr(), &keep_hub, &token).await;
    let first = timeout(Duration::from_secs(5), read_next_sse_envelope(&mut full))
        .await
        .expect("first child replay");
    let epoch = first.stream_epoch.clone();
    assert_eq!(first.seq, 1);
    assert_eq!(first.session_id, "keep-child");
    assert_eq!(
        first.event,
        HubEvent::TextDelta {
            text: "keep-1".to_string()
        }
    );
    let second = timeout(Duration::from_secs(5), read_next_sse_envelope(&mut full))
        .await
        .expect("second child replay");
    assert_eq!(second.seq, 2);
    assert_eq!(second.stream_epoch, epoch);
    assert_eq!(
        second.event,
        HubEvent::TextDelta {
            text: "keep-2".to_string()
        }
    );
    drop(full);

    drop(handle1);
    wait_for_sessions(&http, &base_url, &token, |list| {
        list.iter()
            .any(|s| s.hub_session_id == parent_hub && !s.connected)
            && list
                .iter()
                .any(|s| s.hub_session_id == keep_hub && !s.connected && s.event_count == 2)
    })
    .await;

    let handle2 = HubClient::start_with_children(
        InstallKey::from_bytes(&node_secret),
        client_cfg,
        sample_registration(parent_local),
        [sample_child_registration("keep-child")],
    );
    wait_until_connected(&handle2).await;
    wait_for_sessions(&http, &base_url, &token, |list| {
        list.iter()
            .any(|s| s.hub_session_id == keep_hub && s.connected && s.event_count == 2)
            && list
                .iter()
                .any(|s| s.hub_session_id == parent_hub && s.connected)
    })
    .await;

    // Resuming from the pre-reconnect cursor replays the preserved event
    // under the same epoch without a Reset, then streams a new live event.
    let cursor = format!("{epoch}:1");
    let mut resumed =
        open_sse_stream_with_last_event_id(server.http_addr(), &keep_hub, &token, Some(&cursor))
            .await;
    let resumed_first = timeout(Duration::from_secs(5), read_next_sse_frame(&mut resumed))
        .await
        .expect("resumed child cursor frame");
    let SseFrame::Message { envelope, .. } = resumed_first else {
        panic!("expected preserved child replay without Reset, got {resumed_first:?}");
    };
    assert_eq!(envelope.seq, 2);
    assert_eq!(envelope.stream_epoch, epoch);
    assert_eq!(
        envelope.event,
        HubEvent::TextDelta {
            text: "keep-2".to_string()
        }
    );
    handle2.send_child_event(
        "keep-child",
        HubEvent::TextDelta {
            text: "keep-3".to_string(),
        },
    );
    let live = timeout(Duration::from_secs(5), read_next_sse_envelope(&mut resumed))
        .await
        .expect("live child event after reconnect");
    assert_eq!(live.seq, 3);
    assert_eq!(live.stream_epoch, epoch);
    assert_eq!(live.session_id, "keep-child");
    assert_eq!(
        live.event,
        HubEvent::TextDelta {
            text: "keep-3".to_string()
        }
    );
    drop(resumed);

    // Fill the child cap on the new connection; the unclaimed old child is
    // reclaimed instead of blocking the new registration.
    for i in 0..(HUB_MAX_CHILDREN_PER_SESSION - 2) {
        handle2.register_child(sample_child_registration(&format!("new-{i}")));
    }
    handle2.register_child(sample_child_registration("new-final"));
    let final_hub = derive_child_hub_session_id(&fp, parent_local, "new-final");
    wait_for_sessions(&http, &base_url, &token, |list| {
        list.len() == 1 + HUB_MAX_CHILDREN_PER_SESSION
            && list
                .iter()
                .any(|s| s.hub_session_id == keep_hub && s.connected && s.event_count == 3)
            && list
                .iter()
                .any(|s| s.hub_session_id == final_hub && s.connected)
            && list.iter().all(|s| s.hub_session_id != old_hub)
    })
    .await;

    // Retiring a reattached child after reconnect still removes it.
    handle2.retire_child("keep-child");
    wait_for_sessions(&http, &base_url, &token, |list| {
        list.len() == HUB_MAX_CHILDREN_PER_SESSION
            && list.iter().all(|s| s.hub_session_id != keep_hub)
            && list.iter().any(|s| s.hub_session_id == final_hub)
    })
    .await;
}

#[tokio::test]
async fn hub_client_fresh_handle_batch_protects_retained_child_at_cap() {
    use rand::RngExt as _;

    let hub_key = InstallKey::generate();
    let mut node_secret = [0u8; 32];
    rand::rng().fill(&mut node_secret);
    let fp = node_fingerprint(&InstallKey::from_bytes(&node_secret));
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
    let http = http_client();
    let base_url = format!("http://{}", server.http_addr());
    let parent_local = "sess-e2e-batch";
    let parent_hub = derive_hub_session_id(&fp, parent_local);
    let replacement_child_id = "a-replacement";
    let replacement_hub = derive_child_hub_session_id(&fp, parent_local, replacement_child_id);

    // The node key is random, so the derived hub ids' order is too. Take a
    // full cap of candidates and retain the one whose derived hub id sorts
    // first: a premature reclaim would then deterministically delete the
    // retained child before any filler. Every candidate's child id sorts
    // after the replacement's, so the batch below sends the replacement
    // first.
    let mut candidates: Vec<(String, String)> = (0..HUB_MAX_CHILDREN_PER_SESSION)
        .map(|n| {
            let child_id = format!("z-child-{n}");
            let hub_id = derive_child_hub_session_id(&fp, parent_local, &child_id);
            (hub_id, child_id)
        })
        .collect();
    candidates.sort();
    let mut candidates = candidates.into_iter();
    let (retained_hub, retained_child_id) = candidates.next().expect("retained candidate");
    let retained_child_id = retained_child_id.as_str();
    let (filler_hubs, filler_ids): (Vec<String>, Vec<String>) = candidates.unzip();

    let handle1 = HubClient::start(
        InstallKey::from_bytes(&node_secret),
        client_cfg.clone(),
        sample_registration(parent_local),
    );
    wait_until_connected(&handle1).await;
    handle1.register_child(sample_child_registration(retained_child_id));
    for child_id in &filler_ids {
        handle1.register_child(sample_child_registration(child_id));
    }
    wait_for_sessions(&http, &base_url, &token, |list| {
        list.len() == 1 + HUB_MAX_CHILDREN_PER_SESSION
            && list
                .iter()
                .any(|s| s.hub_session_id == retained_hub && s.connected)
    })
    .await;
    handle1.send_child_event(
        retained_child_id,
        HubEvent::TextDelta {
            text: "keep-1".to_string(),
        },
    );
    handle1.send_child_event(
        retained_child_id,
        HubEvent::TextDelta {
            text: "keep-2".to_string(),
        },
    );
    wait_for_sessions(&http, &base_url, &token, |list| {
        list.iter()
            .any(|s| s.hub_session_id == retained_hub && s.event_count == 2)
    })
    .await;
    let mut full = open_sse_stream(server.http_addr(), &retained_hub, &token).await;
    let first = timeout(Duration::from_secs(5), read_next_sse_envelope(&mut full))
        .await
        .expect("first retained event");
    let epoch = first.stream_epoch.clone();
    assert_eq!(first.seq, 1);
    let second = timeout(Duration::from_secs(5), read_next_sse_envelope(&mut full))
        .await
        .expect("second retained event");
    assert_eq!(second.seq, 2);
    assert_eq!(second.stream_epoch, epoch);
    drop(full);

    drop(handle1);
    wait_for_sessions(&http, &base_url, &token, |list| {
        list.iter()
            .any(|s| s.hub_session_id == parent_hub && !s.connected)
            && list
                .iter()
                .any(|s| s.hub_session_id == retained_hub && !s.connected && s.event_count == 2)
    })
    .await;

    // Fresh handle with both children passed atomically to
    // `start_with_children`: the replacement id sorts before the retained
    // id in the BTreeMap batch, and must not reclaim the still-awaiting
    // retained child.
    let handle2 = HubClient::start_with_children(
        InstallKey::from_bytes(&node_secret),
        client_cfg,
        sample_registration(parent_local),
        [
            sample_child_registration(replacement_child_id),
            sample_child_registration(retained_child_id),
        ],
    );
    wait_until_connected(&handle2).await;
    let sessions = wait_for_sessions(&http, &base_url, &token, |list| {
        list.len() == 3
            && list
                .iter()
                .any(|s| s.hub_session_id == parent_hub && s.connected)
            && list
                .iter()
                .any(|s| s.hub_session_id == retained_hub && s.connected && s.event_count == 2)
            && list
                .iter()
                .any(|s| s.hub_session_id == replacement_hub && s.connected)
    })
    .await;
    assert!(
        sessions
            .iter()
            .all(|s| !filler_hubs.contains(&s.hub_session_id)),
        "unclaimed detached children must be cleaned up at ChildSyncComplete"
    );

    let cursor = format!("{epoch}:1");
    let mut resumed = open_sse_stream_with_last_event_id(
        server.http_addr(),
        &retained_hub,
        &token,
        Some(&cursor),
    )
    .await;
    let frame = timeout(Duration::from_secs(5), read_next_sse_frame(&mut resumed))
        .await
        .expect("resumed retained child frame");
    let SseFrame::Message { envelope, .. } = frame else {
        panic!("expected retained child replay under original epoch, got {frame:?}");
    };
    assert_eq!(envelope.seq, 2);
    assert_eq!(envelope.stream_epoch, epoch);
    assert_eq!(
        envelope.event,
        HubEvent::TextDelta {
            text: "keep-2".to_string()
        }
    );
}

#[tokio::test]
async fn hub_client_empty_child_batch_sends_sync_complete_and_prunes_detached() {
    use rand::RngExt as _;

    let hub_key = InstallKey::generate();
    let mut node_secret = [0u8; 32];
    rand::rng().fill(&mut node_secret);
    let fp = node_fingerprint(&InstallKey::from_bytes(&node_secret));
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
    let http = http_client();
    let base_url = format!("http://{}", server.http_addr());
    let parent_local = "sess-e2e-empty-child-batch";
    let parent_hub = derive_hub_session_id(&fp, parent_local);
    let detached_hub = derive_child_hub_session_id(&fp, parent_local, "detached-child");

    let handle1 = HubClient::start(
        InstallKey::from_bytes(&node_secret),
        client_cfg.clone(),
        sample_registration(parent_local),
    );
    wait_until_connected(&handle1).await;
    handle1.register_child(sample_child_registration("detached-child"));
    wait_for_sessions(&http, &base_url, &token, |list| {
        list.len() == 2
            && list
                .iter()
                .any(|s| s.hub_session_id == detached_hub && s.connected)
    })
    .await;
    drop(handle1);
    wait_for_sessions(&http, &base_url, &token, |list| {
        list.iter()
            .any(|s| s.hub_session_id == parent_hub && !s.connected)
            && list
                .iter()
                .any(|s| s.hub_session_id == detached_hub && !s.connected)
    })
    .await;

    let handle2 = HubClient::start(
        InstallKey::from_bytes(&node_secret),
        client_cfg,
        sample_registration(parent_local),
    );
    wait_until_connected(&handle2).await;
    wait_for_sessions(&http, &base_url, &token, |list| {
        list.len() == 1 && list[0].hub_session_id == parent_hub && list[0].connected
    })
    .await;
    {
        let sessions = server.state.sessions.lock().unwrap();
        let parent = sessions.get(&parent_hub).expect("parent record");
        assert!(!parent.children_sync_pending);
        assert!(parent.children.is_empty());
        assert!(!sessions.contains_key(&detached_hub));
    }

    // Later child registrations work normally and leave live children alone.
    handle2.register_child(sample_child_registration("live-a"));
    handle2.register_child(sample_child_registration("live-b"));
    let live_a = derive_child_hub_session_id(&fp, parent_local, "live-a");
    let live_b = derive_child_hub_session_id(&fp, parent_local, "live-b");
    handle2.send_child_event(
        "live-a",
        HubEvent::TextDelta {
            text: "live-event".to_string(),
        },
    );
    wait_for_sessions(&http, &base_url, &token, |list| {
        list.len() == 3
            && list
                .iter()
                .any(|s| s.hub_session_id == live_a && s.connected && s.event_count == 1)
            && list
                .iter()
                .any(|s| s.hub_session_id == live_b && s.connected)
            && list
                .iter()
                .any(|s| s.hub_session_id == parent_hub && s.connected)
    })
    .await;
    let sessions = server.state.sessions.lock().unwrap();
    let parent = sessions.get(&parent_hub).expect("parent record");
    assert!(!parent.children_sync_pending);
    assert_eq!(
        parent.children,
        HashSet::from([live_a.clone(), live_b.clone()])
    );
    assert!(sessions.contains_key(&live_a));
    assert!(sessions.contains_key(&live_b));
}
