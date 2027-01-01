use super::*;

#[test]
fn hub_record_event_assigns_contiguous_hub_sequence_across_producer_epochs_and_ignores_duplicates()
{
    let state = test_hub_state();
    let (hub_id, _rx) = register_test_session(&state, "sess-seq");
    let send = |epoch: &str, seq: u64, text: &str| HubEventUpload {
        seq,
        ts: seq,
        session_id: "sess-seq".to_string(),
        producer_epoch: epoch.to_string(),
        event: HubEvent::TextDelta {
            text: text.to_string(),
        },
        child_id: None,
        truncated: false,
    };

    state.record_event(send("epoch-a", 1, "a1"), &hub_id, 1);
    state.record_event(send("epoch-b", 1, "b1"), &hub_id, 1);
    state.record_event(send("epoch-a", 2, "a2"), &hub_id, 1);
    // Replayed uploads from either epoch are ignored outright.
    state.record_event(send("epoch-a", 1, "dup-a1"), &hub_id, 1);
    state.record_event(send("epoch-a", 2, "dup-a2"), &hub_id, 1);
    state.record_event(send("epoch-b", 1, "dup-b1"), &hub_id, 1);

    {
        let sessions = state.sessions.lock().unwrap();
        let record = sessions.get(&hub_id).expect("record exists");
        assert_eq!(record.next_seq, 4);
        let seqs: Vec<u64> = record.replay.iter().map(|e| e.envelope.seq).collect();
        assert_eq!(seqs, vec![1, 2, 3]);
        assert_eq!(
            record.replay[0].envelope.event,
            HubEvent::TextDelta {
                text: "a1".to_string()
            }
        );
        assert_eq!(
            record.replay[1].envelope.event,
            HubEvent::TextDelta {
                text: "b1".to_string()
            }
        );
        assert_eq!(
            record.replay[2].envelope.event,
            HubEvent::TextDelta {
                text: "a2".to_string()
            }
        );
        let epoch = &record.stream_epoch;
        assert_eq!(epoch.len(), 32);
        assert!(
            epoch
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        );
        assert!(
            record
                .replay
                .iter()
                .all(|e| e.envelope.stream_epoch == *epoch && !e.envelope.truncated)
        );
    }

    // A reconnecting node re-registers and replays old (epoch, seq) uploads.
    let fp = node_fingerprint(&state.install_key);
    let (tx2, _rx2) = mpsc::channel(HUB_NODE_COMMAND_QUEUE_CAPACITY);
    assert_eq!(
        state
            .register_session(sample_registration("sess-seq"), &fp, 2, tx2)
            .expect("reconnect register"),
        hub_id
    );
    state.record_event(send("epoch-a", 1, "replayed-a1"), &hub_id, 2);
    state.record_event(send("epoch-a", 2, "replayed-a2"), &hub_id, 2);
    state.record_event(send("epoch-b", 1, "replayed-b1"), &hub_id, 2);
    let sessions = state.sessions.lock().unwrap();
    let record = sessions.get(&hub_id).expect("record exists");
    assert_eq!(record.next_seq, 4);
    assert_eq!(record.replay.len(), 3);
    assert_eq!(record.replay[2].envelope.seq, 3);
    let metrics = state.snapshot_metrics();
    assert_eq!(metrics.events_accepted, 3);
    assert_eq!(metrics.events_duplicate, 6);
    assert_eq!(metrics.events_truncated, 0);
    assert_eq!(metrics.events_missing_from_producer, 0);
}

#[test]
fn hub_record_event_gap_inserts_notice_before_event_and_bounds_payload() {
    let state = test_hub_state();
    let (hub_id, _rx) = register_test_session(&state, "sess-seq");
    let send = |epoch: &str, seq: u64, event: HubEvent| HubEventUpload {
        seq,
        ts: seq,
        session_id: "sess-seq".to_string(),
        producer_epoch: epoch.to_string(),
        event,
        child_id: None,
        truncated: false,
    };

    state.record_event(
        send(
            "epoch-gap",
            1,
            HubEvent::TextDelta {
                text: "first".to_string(),
            },
        ),
        &hub_id,
        1,
    );
    let oversized = "y".repeat(crate::hub::protocol::HUB_EVENT_TEXT_MAX_BYTES * 3);
    state.record_event(
        send("epoch-gap", 4, HubEvent::TextDelta { text: oversized }),
        &hub_id,
        1,
    );
    // A brand new producer epoch starting past 1 also reports the missing prefix.
    state.record_event(
        send(
            "epoch-new",
            3,
            HubEvent::TextDelta {
                text: "new".to_string(),
            },
        ),
        &hub_id,
        1,
    );

    let sessions = state.sessions.lock().unwrap();
    let record = sessions.get(&hub_id).expect("record exists");
    let seqs: Vec<u64> = record.replay.iter().map(|e| e.envelope.seq).collect();
    assert_eq!(seqs, vec![1, 2, 3, 4, 5]);
    assert_eq!(
        record.replay[1].envelope.event,
        HubEvent::Notice {
            message: "2 event(s) did not reach the hub".to_string()
        }
    );
    assert!(!record.replay[1].envelope.truncated);
    let HubEvent::TextDelta { text } = &record.replay[2].envelope.event else {
        panic!("expected bounded TextDelta");
    };
    assert!(record.replay[2].envelope.truncated);
    assert_eq!(text.len(), crate::hub::protocol::HUB_EVENT_TEXT_MAX_BYTES);
    assert!(text.ends_with("…[truncated]"));
    assert_eq!(
        record.replay[3].envelope.event,
        HubEvent::Notice {
            message: "2 event(s) did not reach the hub".to_string()
        }
    );
    assert_eq!(
        record.replay[4].envelope.event,
        HubEvent::TextDelta {
            text: "new".to_string()
        }
    );
    drop(sessions);
    let metrics = state.snapshot_metrics();
    assert_eq!(metrics.events_accepted, 3);
    assert_eq!(metrics.events_truncated, 1);
    assert_eq!(metrics.events_missing_from_producer, 4);
    assert_eq!(metrics.events_duplicate, 0);
}

#[test]
fn hub_record_event_evicts_replay_on_byte_cap_and_skips_oversized_single_event() {
    let mut state = test_hub_state();
    state.replay_max_bytes = 1024;
    state.replay_capacity = 50;
    let (hub_id, _rx) = register_test_session(&state, "sess-seq");
    // Fixed timestamp makes each serialized envelope deterministic in size,
    // so exact retained count, bytes, and eviction delta are asserted.
    let fixed_ts_upload = |seq: u64| HubEventUpload {
        seq,
        ts: 42,
        session_id: "sess-seq".to_string(),
        producer_epoch: "epoch-bytes".to_string(),
        // Notices, not deltas: a run of deltas would fold instead of evict.
        event: HubEvent::Notice {
            message: "x".repeat(120),
        },
        child_id: None,
        truncated: false,
    };
    for seq in 1..=10 {
        state.record_event(fixed_ts_upload(seq), &hub_id, 1);
    }
    let (retained_len, retained_bytes) = {
        let sessions = state.sessions.lock().unwrap();
        let record = sessions.get(&hub_id).expect("record exists");
        assert!(record.replay_bytes <= state.replay_max_bytes);
        assert_eq!(
            record.replay_bytes,
            record
                .replay
                .iter()
                .map(|stored| stored.bytes)
                .sum::<usize>()
        );
        let newest = record.replay.back().expect("newest event retained");
        let expected_json = serde_json::to_string(&newest.envelope).expect("serialize");
        assert_eq!(newest.json, expected_json);
        let seqs: Vec<u64> = record
            .replay
            .iter()
            .map(|stored| stored.envelope.seq)
            .collect();
        assert_eq!(
            seqs,
            vec![8, 9, 10],
            "expected exact byte-cap retained suffix"
        );
        assert_eq!(record.replay_bytes, 805);
        assert_eq!(record.replay.len(), 3);
        (record.replay.len(), record.replay_bytes)
    };
    let metrics_before = state.snapshot_metrics();
    assert_eq!(metrics_before.events_accepted, 10);
    assert_eq!(
        metrics_before.replay_evicted, 7,
        "expected exactly seven oldest events evicted"
    );

    // One event that alone exceeds replay_max_bytes is rejected/skipped
    // without evicting retained events or counting as accepted.
    state.record_event(
        HubEventUpload {
            seq: 11,
            ts: 42,
            session_id: "sess-seq".to_string(),
            producer_epoch: "epoch-bytes".to_string(),
            event: HubEvent::TextDelta {
                text: "y".repeat(2000),
            },
            child_id: None,
            truncated: false,
        },
        &hub_id,
        1,
    );
    {
        let sessions = state.sessions.lock().unwrap();
        let record = sessions.get(&hub_id).expect("record exists");
        assert_eq!(record.replay.len(), retained_len);
        assert_eq!(record.replay_bytes, retained_bytes);
        assert_eq!(
            record.next_seq, 11,
            "a skipped oversized event must not consume a hub sequence"
        );
    }
    let metrics_after = state.snapshot_metrics();
    assert_eq!(metrics_after.events_accepted, 10);
    assert_eq!(metrics_after.replay_evicted, 7);
    assert_eq!(metrics_after.events_truncated, 0);
}

#[test]
fn huge_replay_capacity_does_not_allocate_eagerly() {
    let mut state = test_hub_state();
    state.replay_capacity = usize::MAX;
    state.replay_max_bytes = DEFAULT_HUB_REPLAY_MAX_BYTES;
    let (hub_id, _rx) = register_test_session(&state, "sess-seq");
    state.record_event(
        upload(
            "epoch-huge",
            1,
            HubEvent::TextDelta {
                text: "small".to_string(),
            },
        ),
        &hub_id,
        1,
    );
    let sessions = state.sessions.lock().unwrap();
    let record = sessions.get(&hub_id).expect("record exists");
    assert_eq!(record.replay.len(), 1);
    assert_eq!(record.replay[0].envelope.seq, 1);
}

#[test]
fn skipped_oversized_events_do_not_mutate_run_state_or_truncated_counter() {
    let mut state = test_hub_state();
    state.replay_max_bytes = 1024;
    let (hub_id, _rx) = register_test_session(&state, "sess-seq");
    let send = |seq: u64, event: HubEvent| HubEventUpload {
        seq,
        ts: 42,
        session_id: "sess-seq".to_string(),
        producer_epoch: "epoch-skip".to_string(),
        event,
        child_id: None,
        truncated: false,
    };
    state.record_event(
        send(
            1,
            HubEvent::TextDelta {
                text: "x".repeat(crate::hub::protocol::HUB_EVENT_TEXT_MAX_BYTES + 1024),
            },
        ),
        &hub_id,
        1,
    );
    state.record_event(
        send(
            2,
            HubEvent::StatusUpdate {
                run_state: HubRunState::Running,
                detail: Some("d".repeat(2000)),
                queued: Vec::new(),
            },
        ),
        &hub_id,
        1,
    );
    {
        let sessions = state.sessions.lock().unwrap();
        let record = sessions.get(&hub_id).expect("record exists");
        assert!(record.replay.is_empty());
        assert_eq!(record.replay_bytes, 0);
        assert_eq!(record.next_seq, 1);
        assert_eq!(record.registration.run_state, HubRunState::Idle);
    }
    let metrics = state.snapshot_metrics();
    assert_eq!(metrics.events_accepted, 0);
    assert_eq!(metrics.events_truncated, 0);
    assert_eq!(metrics.replay_evicted, 0);
}

/// The queue a session reports rides its status: the hub stores it in the
/// session's live stream and serves that stored event to a page which connects
/// after the change (a reload, a second device, a reconnected stream), and the
/// next status — the drain at the round boundary — states the queue it now has.
#[test]
fn a_queued_status_is_stored_and_replayed_to_a_subscriber_that_connects_later() {
    fn replayed(state: &HubServerState, hub_id: &str) -> Vec<(HubEvent, String)> {
        let sessions = state.sessions.lock().unwrap();
        let record = sessions.get(hub_id).expect("record exists");
        plan_stream_catch_up(&record.stream_epoch, &record.replay, None)
            .events
            .iter()
            .map(|stored| (stored.envelope.event.clone(), stored.json.clone()))
            .collect()
    }

    let state = test_hub_state();
    let (hub_id, _rx) = register_test_session(&state, "sess-seq");
    let queued = vec![
        HubQueuedPrompt {
            text: "typed mid-turn".to_string(),
            origin: HubQueuedOrigin::User,
        },
        HubQueuedPrompt {
            text: "from a peer".to_string(),
            origin: HubQueuedOrigin::Peer,
        },
    ];
    state.record_event(
        upload(
            "epoch-queue",
            1,
            HubEvent::StatusUpdate {
                run_state: HubRunState::Running,
                detail: None,
                queued: queued.clone(),
            },
        ),
        &hub_id,
        1,
    );
    let events = replayed(&state, &hub_id);
    assert_eq!(
        events
            .iter()
            .map(|(event, _)| event.clone())
            .collect::<Vec<_>>(),
        vec![HubEvent::StatusUpdate {
            run_state: HubRunState::Running,
            detail: None,
            queued: queued.clone(),
        }],
        "the queue reaches a page that connects after it was reported"
    );
    let json = &events[0].1;
    assert!(
        json.contains("typed mid-turn"),
        "the served event names the queued prompt: {json}"
    );
    assert!(
        json.contains("\"origin\":\"peer\""),
        "provenance travels with it: {json}"
    );

    // The turn drains what was queued: the node states the queue again, empty,
    // and that is what the session's live stream now carries.
    state.record_event(
        upload(
            "epoch-queue",
            2,
            HubEvent::StatusUpdate {
                run_state: HubRunState::Running,
                detail: None,
                queued: Vec::new(),
            },
        ),
        &hub_id,
        1,
    );
    let events = replayed(&state, &hub_id);
    assert_eq!(events.len(), 2);
    assert_eq!(
        events[1].0,
        HubEvent::StatusUpdate {
            run_state: HubRunState::Running,
            detail: None,
            queued: Vec::new(),
        }
    );
    assert!(
        !events[1].1.contains("queued"),
        "a drained queue is omitted from the served status: {}",
        events[1].1
    );
}

#[test]
fn hub_record_event_evicts_oldest_producer_epoch_when_cap_exceeded() {
    let state = test_hub_state();
    let (hub_id, _rx) = register_test_session(&state, "sess-seq");
    for i in 0..=HUB_PRODUCER_EPOCH_MAX {
        let epoch = format!("epoch-{i}");
        state.record_event(
            upload(
                &epoch,
                1,
                HubEvent::TextDelta {
                    text: format!("event-{i}"),
                },
            ),
            &hub_id,
            1,
        );
    }
    {
        let sessions = state.sessions.lock().unwrap();
        let record = sessions.get(&hub_id).expect("record exists");
        assert_eq!(record.producer_cursors.len(), HUB_PRODUCER_EPOCH_MAX);
        assert_eq!(record.replay.len(), HUB_PRODUCER_EPOCH_MAX + 1);
        assert!(
            record
                .producer_cursors
                .iter()
                .all(|cursor| cursor.epoch != "epoch-0")
        );
    }
    // The evicted epoch is treated as a fresh producer stream, so its seq 2
    // is accepted after a gap notice rather than deduplicated away.
    state.record_event(
        upload(
            "epoch-0",
            2,
            HubEvent::TextDelta {
                text: "epoch-0-late".to_string(),
            },
        ),
        &hub_id,
        1,
    );
    let sessions = state.sessions.lock().unwrap();
    let record = sessions.get(&hub_id).expect("record exists");
    assert_eq!(record.replay.len(), HUB_PRODUCER_EPOCH_MAX + 3);
    assert_eq!(
        record.replay[HUB_PRODUCER_EPOCH_MAX + 1].envelope.event,
        HubEvent::Notice {
            message: "1 event(s) did not reach the hub".to_string()
        }
    );
    assert_eq!(
        record.replay[HUB_PRODUCER_EPOCH_MAX + 2].envelope.event,
        HubEvent::TextDelta {
            text: "epoch-0-late".to_string()
        }
    );
    assert_eq!(record.producer_cursors.len(), HUB_PRODUCER_EPOCH_MAX);
}

/// Send `events` from the node, waiting for the hub to accept each batch so
/// the node's bounded outbox never has to drop one.
async fn send_accepted(hub: &TestNodeHub, events: Vec<HubEvent>) {
    const BATCH: usize = 64;
    let base = hub.server.metrics().events_accepted;
    let mut sent = 0u64;
    for batch in events.chunks(BATCH) {
        for event in batch {
            hub.node.send_event(event.clone());
        }
        sent += batch.len() as u64;
        timeout(Duration::from_secs(10), async {
            while hub.server.metrics().events_accepted < base + sent {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("hub accepts every sent event");
    }
}

#[tokio::test]
async fn a_new_subscriber_still_replays_tool_calls_behind_long_delta_runs() {
    const ROUNDS: usize = 4;
    let hub = start_hub_with_node("sess-sse-folded").await;
    let mut events = vec![HubEvent::TurnStart];
    let mut reasoning = String::new();
    for round in 0..ROUNDS {
        // One reply alone streams more deltas than the ring holds events.
        for i in 0..DEFAULT_HUB_REPLAY_CAPACITY {
            let text = format!("r{round}-{i} ");
            reasoning.push_str(&text);
            events.push(HubEvent::ReasoningDelta { text });
        }
        let id = format!("call_{round}");
        events.push(HubEvent::ToolStart {
            id: id.clone(),
            name: "shell".to_string(),
            args: r#"{"command":"echo hi"}"#.to_string(),
        });
        events.push(HubEvent::ToolOutput {
            id: id.clone(),
            chunk: "hi\n".to_string(),
        });
        events.push(HubEvent::ToolEnd {
            id,
            name: "shell".to_string(),
            result: "hi".to_string(),
            ok: true,
        });
    }
    events.push(HubEvent::TurnEnd { error: None });
    send_accepted(&hub, events).await;

    let mut sse = open_sse_stream(hub.server.http_addr(), &hub.hub_id, &hub.token).await;
    let mut replayed = Vec::new();
    loop {
        let envelope = timeout(Duration::from_secs(5), read_next_sse_envelope(&mut sse))
            .await
            .expect("replayed event");
        let done = matches!(envelope.event, HubEvent::TurnEnd { .. });
        replayed.push(envelope.event);
        if done {
            break;
        }
    }
    let tool_starts: Vec<&str> = replayed
        .iter()
        .filter_map(|event| match event {
            HubEvent::ToolStart { id, .. } => Some(id.as_str()),
            _ => None,
        })
        .collect();
    let expected: Vec<String> = (0..ROUNDS).map(|round| format!("call_{round}")).collect();
    assert_eq!(tool_starts, expected, "every tool call is replayed");
    assert_eq!(
        replayed
            .iter()
            .filter(|event| matches!(event, HubEvent::ToolEnd { ok: true, .. }))
            .count(),
        ROUNDS,
        "every tool call's end is replayed"
    );
    let replayed_reasoning: String = replayed
        .iter()
        .filter_map(|event| match event {
            HubEvent::ReasoningDelta { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(replayed_reasoning, reasoning, "no reasoning is lost");
    assert_eq!(hub.server.metrics().replay_evicted, 0);
}

/// The `(seq, event)` pairs a subscriber whose cursor is `seq` is sent,
/// checking each stored JSON is its envelope.
fn resume_from(record: &HubSessionRecord, seq: u64) -> Vec<(u64, HubEvent)> {
    let cursor = HubStreamCursor {
        stream_epoch: record.stream_epoch.clone(),
        seq,
    };
    let plan = plan_stream_catch_up(&record.stream_epoch, &record.replay, Some(&cursor));
    assert!(plan.control.is_none(), "no gap at seq {seq}");
    plan.events
        .iter()
        .map(|stored| {
            let parsed: HubEventEnvelope =
                serde_json::from_str(&stored.json).expect("stored JSON parses");
            assert_eq!(parsed, stored.envelope, "JSON matches the envelope");
            (parsed.seq, parsed.event)
        })
        .collect()
}

fn reasoning(text: &str) -> HubEvent {
    HubEvent::ReasoningDelta {
        text: text.to_string(),
    }
}

#[test]
fn a_cursor_inside_a_folded_delta_run_resumes_with_the_unseen_suffix() {
    let state = test_hub_state();
    let (hub_id, _commands) = register_test_session(&state, "sess-fold");
    let mut sessions = state.sessions.lock().unwrap();
    let record = sessions.get_mut(&hub_id).expect("registered record");
    record.replay_capacity = 5;
    let output = |id: &str, chunk: &str| HubEvent::ToolOutput {
        id: id.to_string(),
        chunk: chunk.to_string(),
    };
    let notice = HubEvent::Notice {
        message: "n".to_string(),
    };
    for event in [
        reasoning("a"),
        reasoning("b"),
        HubEvent::TextDelta {
            text: "c".to_string(),
        },
        output("t1", "x"),
        output("t2", "y"),
        output("t2", "z"),
        // The ring is full: the run that just ended folds, then the one
        // that ended while there was room, and nothing is evicted.
        notice.clone(),
    ] {
        assert!(record.push_event(event, false, 1, &state.metrics));
    }
    assert_eq!(state.metrics.snapshot().replay_evicted, 0);
    let retained: Vec<(u64, HubEvent)> = record
        .replay
        .iter()
        .map(|stored| (stored.envelope.seq, stored.envelope.event.clone()))
        .collect();
    assert_eq!(
        retained,
        vec![
            (2, reasoning("ab")),
            (
                3,
                HubEvent::TextDelta {
                    text: "c".to_string()
                }
            ),
            (4, output("t1", "x")),
            (6, output("t2", "yz")),
            (7, notice.clone()),
        ],
        "only consecutive deltas of one kind and one call fold"
    );
    assert_eq!(
        record.replay_bytes,
        record
            .replay
            .iter()
            .map(|stored| stored.bytes)
            .sum::<usize>()
    );

    let from_one = resume_from(record, 1);
    assert_eq!(
        from_one[0],
        (2, reasoning("b")),
        "a cursor inside the run gets only its unseen suffix"
    );
    assert_eq!(from_one.len(), 5);
    assert_eq!(
        resume_from(record, 2)[0].0,
        3,
        "a cursor at a run's end skips it"
    );
    assert_eq!(resume_from(record, 5)[0], (6, output("t2", "z")));

    let full = plan_stream_catch_up(&record.stream_epoch, &record.replay, None);
    assert_eq!(full.events[0].envelope.event, reasoning("ab"));
    let stale = HubStreamCursor {
        stream_epoch: record.stream_epoch.clone(),
        seq: 0,
    };
    let plan = plan_stream_catch_up(&record.stream_epoch, &record.replay, Some(&stale));
    assert!(
        plan.control.is_none(),
        "the folded run still starts at seq 1, so nothing is missing"
    );
    assert_eq!(
        plan.events[0].envelope,
        HubEventEnvelope {
            seq: 2,
            event: reasoning("ab"),
            ..plan.events[0].envelope.clone()
        },
        "a cursor before the run gets all of it"
    );
}

#[test]
fn a_run_longer_than_the_text_cap_folds_into_chunks_that_resume_exactly() {
    const DELTA: &str = "日本語 ";
    let state = test_hub_state();
    let (hub_id, _commands) = register_test_session(&state, "sess-fold-cap");
    let mut sessions = state.sessions.lock().unwrap();
    let record = sessions.get_mut(&hub_id).expect("registered record");
    record.replay_capacity = 3;
    let deltas = HUB_EVENT_TEXT_MAX_BYTES * 3 / 2 / DELTA.len();
    for _ in 0..deltas {
        assert!(record.push_event(reasoning(DELTA), false, 1, &state.metrics));
    }
    assert!(record.push_event(
        HubEvent::Notice {
            message: "end".to_string()
        },
        false,
        1,
        &state.metrics
    ));
    assert_eq!(state.metrics.snapshot().replay_evicted, 0);
    let chunks: Vec<(u64, u64, &str)> = record
        .replay
        .iter()
        .filter_map(|stored| {
            let text = delta_text(&stored.envelope.event)?;
            Some((stored.first_seq(), stored.envelope.seq, text))
        })
        .collect();
    assert_eq!(chunks.len(), 2, "the run splits at the text cap");
    for (_, _, text) in &chunks {
        assert!(text.len() <= HUB_EVENT_TEXT_MAX_BYTES);
    }
    let joined: String = chunks.iter().map(|(_, _, text)| *text).collect();
    assert_eq!(
        joined,
        DELTA.repeat(deltas),
        "the chunks concatenate exactly"
    );

    let (second_first, second_last, _) = chunks[1];
    let cursor = second_first + 10;
    assert!(
        cursor < second_last,
        "the cursor is inside the second chunk"
    );
    let resumed: String = resume_from(record, cursor)
        .into_iter()
        .filter_map(|(_, event)| delta_text(&event).map(str::to_string))
        .collect();
    let unseen = deltas - usize::try_from(cursor).unwrap();
    assert_eq!(resumed, DELTA.repeat(unseen));
}

#[test]
fn a_cursor_inside_a_refolded_entry_resumes_with_the_unseen_suffix() {
    let stored = |seq: u64, text: &str| {
        Arc::new(
            StoredHubEvent::new(
                HubEventEnvelope {
                    seq,
                    stream_epoch: "e".repeat(32),
                    ts: 1,
                    session_id: "sess".to_string(),
                    event: reasoning(text),
                    truncated: false,
                },
                Vec::new(),
            )
            .expect("serializes"),
        )
    };
    let [ab] = <[_; 1]>::try_from(fold_delta_run(vec![stored(1, "a"), stored(2, "bb")]))
        .ok()
        .expect("one folded entry");
    let [abc] = <[_; 1]>::try_from(fold_delta_run(vec![ab, stored(3, "ccc")]))
        .ok()
        .expect("one refolded entry");
    assert_eq!(abc.envelope.event, reasoning("abbccc"));
    assert_eq!(abc.first_seq(), 1);
    let text_after = |seq: u64| {
        abc.after(seq)
            .map(|entry| (entry.envelope.seq, entry.envelope.event.clone()))
    };
    assert_eq!(text_after(0), Some((3, reasoning("abbccc"))));
    assert_eq!(text_after(1), Some((3, reasoning("bbccc"))));
    assert_eq!(text_after(2), Some((3, reasoning("ccc"))));
    assert_eq!(text_after(3), None);
}

/// Bytes passed through a fold per byte pushed, and how many times the open
/// run was folded early, over `runs` runs of `run_deltas` deltas of `delta`
/// each ending in a notice, on a ring of `capacity` events and `max_bytes`
/// bytes.
fn fold_work_per_byte(
    capacity: usize,
    max_bytes: usize,
    runs: usize,
    run_deltas: usize,
    delta: &str,
) -> (f64, usize) {
    let state = test_hub_state();
    let (hub_id, _commands) = register_test_session(&state, "sess-fold-work");
    let mut sessions = state.sessions.lock().unwrap();
    let record = sessions.get_mut(&hub_id).expect("registered record");
    record.replay_capacity = capacity;
    record.replay_max_bytes = max_bytes;
    for run in 0..runs {
        for _ in 0..run_deltas {
            assert!(record.push_event(reasoning(delta), false, 1, &state.metrics));
        }
        assert!(record.push_event(
            HubEvent::Notice {
                message: format!("end {run}")
            },
            false,
            1,
            &state.metrics
        ));
    }
    assert!(
        state.metrics.snapshot().replay_evicted > 0,
        "the ring filled and turned over"
    );
    (
        record.delta_runs.work as f64 / record.delta_runs.pushed_bytes as f64,
        record.delta_runs.open_folds,
    )
}

#[test]
fn folding_does_work_in_proportion_to_what_was_pushed() {
    // An early fold of a streaming run happens only once the entries after
    // its head outweigh the head, so it folds at most twice the bytes
    // pushed since the previous one; the fold when the run ends passes
    // them about once more, for an analytic worst case of about three.
    // Measured 2026-12-21: 1.04 on the count-bound ring and 1.36 on the
    // byte-bound one, against 3.60 when the open run refolds on every
    // event and 15.59 when the ring is swept on every insert. The bound
    // is a margin above the first two and below both of those.
    const MAX_FOLDED_PER_PUSHED: f64 = 1.75;
    let (by_count, _) = fold_work_per_byte(200, DEFAULT_HUB_REPLAY_MAX_BYTES, 400, 30, "token ");
    assert!(
        by_count <= MAX_FOLDED_PER_PUSHED,
        "{by_count} bytes folded per byte pushed"
    );
    // Long runs of one-byte deltas against the byte cap fold their open
    // run as they stream.
    let (by_bytes, open_folds) = fold_work_per_byte(200, 64 * 1024, 20, 8000, "x");
    assert!(open_folds > 0, "the open run was folded under the byte cap");
    assert!(
        by_bytes <= MAX_FOLDED_PER_PUSHED,
        "{by_bytes} bytes folded per byte pushed"
    );
}

/// A sub-agent view's ring after a tool call and then a run of one-byte
/// deltas as long as the text cap allows, still streaming. Returns the
/// tool call's `seq` and the run's length.
fn child_view_after_a_long_run(
    record: &mut HubSessionRecord,
    metrics: &HubServerMetricCounters,
) -> (u64, usize) {
    record.replay_capacity = HUB_CHILD_REPLAY_CAPACITY;
    record.replay_max_bytes = HUB_CHILD_REPLAY_MAX_BYTES;
    let tool_seq = record.next_seq;
    assert!(record.push_event(
        HubEvent::ToolStart {
            id: "call_0".to_string(),
            name: "shell".to_string(),
            args: "{}".to_string(),
        },
        false,
        1,
        metrics
    ));
    let deltas = HUB_EVENT_TEXT_MAX_BYTES;
    for _ in 0..deltas {
        assert!(record.push_event(reasoning("x"), false, 1, metrics));
    }
    assert!(record.replay_bytes <= record.replay_max_bytes);
    (tool_seq, deltas)
}

#[test]
fn a_streaming_run_under_the_byte_cap_does_not_evict_the_tool_call_before_it() {
    let state = test_hub_state();
    let (hub_id, _commands) = register_test_session(&state, "sess-fold-bytes");
    let mut sessions = state.sessions.lock().unwrap();
    let record = sessions.get_mut(&hub_id).expect("registered record");
    let (tool_seq, deltas) = child_view_after_a_long_run(record, &state.metrics);
    assert!(record.push_event(
        HubEvent::Notice {
            message: "end".to_string()
        },
        false,
        1,
        &state.metrics
    ));
    assert_eq!(state.metrics.snapshot().replay_evicted, 0);
    let replayed = resume_from(record, 0);
    assert!(
        matches!(&replayed[0], (seq, HubEvent::ToolStart { .. }) if *seq == tool_seq),
        "the tool call is still replayed: {:?}",
        replayed[0]
    );
    let text: String = replayed
        .iter()
        .filter_map(|(_, event)| delta_text(event))
        .collect();
    assert_eq!(text, "x".repeat(deltas));
}

#[test]
fn a_run_past_the_text_cap_after_early_folds_splits_into_chunks_that_resume_exactly() {
    let state = test_hub_state();
    let (hub_id, _commands) = register_test_session(&state, "sess-fold-early-cap");
    let mut sessions = state.sessions.lock().unwrap();
    let record = sessions.get_mut(&hub_id).expect("registered record");
    record.replay_capacity = HUB_CHILD_REPLAY_CAPACITY;
    record.replay_max_bytes = HUB_CHILD_REPLAY_MAX_BYTES;
    assert!(record.push_event(
        HubEvent::ToolStart {
            id: "call_0".to_string(),
            name: "shell".to_string(),
            args: "{}".to_string(),
        },
        false,
        1,
        &state.metrics
    ));
    let deltas = HUB_EVENT_TEXT_MAX_BYTES * 3 / 2;
    for _ in 0..deltas {
        assert!(record.push_event(reasoning("x"), false, 1, &state.metrics));
    }
    let end_seq = record.next_seq;
    assert!(record.push_event(
        HubEvent::Notice {
            message: "end".to_string()
        },
        false,
        1,
        &state.metrics
    ));
    assert!(record.delta_runs.open_folds > 0, "the run folded early");
    assert_eq!(state.metrics.snapshot().replay_evicted, 0);

    let chunks: Vec<&StoredHubEvent> = record
        .replay
        .iter()
        .filter(|stored| delta_text(&stored.envelope.event).is_some())
        .map(Arc::as_ref)
        .collect();
    let folded: Vec<&&StoredHubEvent> = chunks
        .iter()
        .filter(|stored| stored.delta_ends.len() > 1)
        .collect();
    assert!(folded.len() >= 2, "the run splits at the text cap");
    let mut joined = String::new();
    for chunk in &chunks {
        let text = delta_text(&chunk.envelope.event).expect("a delta");
        assert!(text.len() <= HUB_EVENT_TEXT_MAX_BYTES);
        joined.push_str(text);
    }
    assert_eq!(joined, "x".repeat(deltas), "the chunks join back exactly");

    for chunk in folded {
        let cursor = chunk.first_seq() + chunk.delta_ends.len() as u64 / 2;
        assert!(
            cursor < chunk.envelope.seq,
            "the cursor is inside the chunk"
        );
        let resumed: String = resume_from(record, cursor)
            .iter()
            .filter_map(|(_, event)| delta_text(event))
            .collect();
        let unseen = usize::try_from(end_seq - 1 - cursor).unwrap();
        assert_eq!(resumed, "x".repeat(unseen), "resuming at seq {cursor}");
    }
}

#[test]
fn a_cursor_inside_the_folded_part_of_a_streaming_run_resumes_with_the_unseen_suffix() {
    let state = test_hub_state();
    let (hub_id, _commands) = register_test_session(&state, "sess-fold-open");
    let mut sessions = state.sessions.lock().unwrap();
    let record = sessions.get_mut(&hub_id).expect("registered record");
    let (tool_seq, deltas) = child_view_after_a_long_run(record, &state.metrics);
    let head = &record.replay[1];
    assert!(
        head.delta_ends.len() > 1 && record.delta_runs.open > 1,
        "the run is still streaming on from a folded entry"
    );
    let seen = 100;
    assert!(
        tool_seq + seen < head.envelope.seq,
        "the cursor is in the fold"
    );
    let resumed: String = resume_from(record, tool_seq + seen)
        .iter()
        .filter_map(|(_, event)| delta_text(event))
        .collect();
    assert_eq!(resumed, "x".repeat(deltas - seen as usize));
}

#[test]
fn hub_record_event_rejects_invalid_uploads_without_poisoning_state() {
    let state = test_hub_state();
    let (hub_id, _rx) = register_test_session(&state, "sess-seq");
    state.record_event(
        upload(
            "epoch-valid",
            1,
            HubEvent::TextDelta {
                text: "one".to_string(),
            },
        ),
        &hub_id,
        1,
    );

    let bad_uploads = [
        upload(
            "epoch-valid",
            0,
            HubEvent::TextDelta {
                text: "seq-zero".to_string(),
            },
        ),
        upload(
            "epoch-valid",
            HUB_PRODUCER_SEQ_MAX + 1,
            HubEvent::TextDelta {
                text: "seq-over-max".to_string(),
            },
        ),
        upload(
            "epoch-valid",
            u64::MAX,
            HubEvent::TextDelta {
                text: "seq-u64-max".to_string(),
            },
        ),
        upload(
            "",
            2,
            HubEvent::TextDelta {
                text: "empty-epoch".to_string(),
            },
        ),
        upload(
            &"e".repeat(HUB_PRODUCER_EPOCH_MAX_BYTES + 1),
            2,
            HubEvent::TextDelta {
                text: "long-epoch".to_string(),
            },
        ),
        upload(
            "bad/epoch",
            2,
            HubEvent::TextDelta {
                text: "slash-epoch".to_string(),
            },
        ),
        HubEventUpload {
            session_id: "s".repeat(HUB_REGISTRATION_SESSION_ID_MAX_BYTES + 1),
            ..upload(
                "epoch-valid",
                2,
                HubEvent::TextDelta {
                    text: "long-session".to_string(),
                },
            )
        },
    ];
    for bad in bad_uploads {
        state.record_event(bad, &hub_id, 1);
    }
    {
        let sessions = state.sessions.lock().unwrap();
        let record = sessions.get(&hub_id).expect("record exists");
        assert_eq!(record.next_seq, 2);
        assert_eq!(record.replay.len(), 1);
        assert_eq!(record.replay[0].envelope.seq, 1);
        assert_eq!(record.producer_cursors.len(), 1);
        assert_eq!(record.producer_cursors[0].max_seq, 1);
    }

    // The cursor is not poisoned: the next valid upload appends with no gap.
    state.record_event(
        upload(
            "epoch-valid",
            2,
            HubEvent::TextDelta {
                text: "two".to_string(),
            },
        ),
        &hub_id,
        1,
    );
    let sessions = state.sessions.lock().unwrap();
    let record = sessions.get(&hub_id).expect("record exists");
    let seqs: Vec<u64> = record.replay.iter().map(|e| e.envelope.seq).collect();
    assert_eq!(seqs, vec![1, 2]);
    assert_eq!(
        record.replay[1].envelope.event,
        HubEvent::TextDelta {
            text: "two".to_string()
        }
    );
    assert_eq!(record.producer_cursors.len(), 1);
    assert_eq!(record.producer_cursors[0].max_seq, 2);
}
