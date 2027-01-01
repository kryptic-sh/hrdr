use super::*;

#[tokio::test]
async fn tool_events_from_a_node_reach_the_sse_stream_in_order() {
    let hub = start_hub_with_node("sess-sse-tools").await;
    let events = vec![
        HubEvent::TurnStart,
        HubEvent::TextDelta {
            text: "looking".to_string(),
        },
        HubEvent::ToolStart {
            id: "call_1".to_string(),
            name: "read".to_string(),
            args: r#"{"path":"src/main.rs"}"#.to_string(),
        },
        HubEvent::ToolOutput {
            id: "call_1".to_string(),
            chunk: "fn main() {}\n".to_string(),
        },
        HubEvent::ToolEnd {
            id: "call_1".to_string(),
            name: "read".to_string(),
            result: "fn main() {}\n".to_string(),
            ok: true,
        },
        HubEvent::TurnEnd { error: None },
    ];
    for event in events.clone() {
        hub.node.send_event(event);
    }
    let mut sse = open_sse_stream(hub.server.http_addr(), &hub.hub_id, &hub.token).await;
    let mut received = Vec::new();
    for _ in 0..events.len() {
        let envelope = timeout(Duration::from_secs(5), read_next_sse_envelope(&mut sse))
            .await
            .expect("tool event reaches the SSE stream");
        received.push(envelope.event);
    }
    assert_eq!(received, events);
}

/// A user prompt uploaded by the session reaches an open stream and stays in
/// the replay ring, so a page opened after it — a refresh, or a session
/// resumed into a new record — gets the prompt back.
#[tokio::test]
async fn a_user_message_is_streamed_live_and_replayed_to_a_later_subscriber() {
    let hub = start_hub_with_node("sess-sse-user-message").await;
    let mut live = open_sse_stream(hub.server.http_addr(), &hub.hub_id, &hub.token).await;

    let prompt = HubEvent::UserMessage {
        text: "typed in the tui".to_string(),
    };
    hub.node.send_event(prompt.clone());
    let streamed = timeout(Duration::from_secs(5), read_next_sse_envelope(&mut live))
        .await
        .expect("user message reaches an open stream");
    assert_eq!(streamed.seq, 1);
    assert_eq!(streamed.event, prompt);
    let epoch = streamed.stream_epoch.clone();

    let mut later = open_sse_stream(hub.server.http_addr(), &hub.hub_id, &hub.token).await;
    let replayed = timeout(Duration::from_secs(5), read_next_sse_envelope(&mut later))
        .await
        .expect("user message replayed to a subscriber that opened later");
    assert_eq!(replayed.seq, 1);
    assert_eq!(replayed.stream_epoch, epoch);
    assert_eq!(replayed.event, prompt);
}

#[tokio::test]
async fn sse_last_event_id_replays_only_newer_events_including_live() {
    let hub = start_hub_with_node("sess-sse-resume").await;
    for text in ["one", "two", "three"] {
        hub.node.send_event(HubEvent::TextDelta {
            text: text.to_string(),
        });
    }
    wait_for_sessions(&hub.http, &hub.base_url, &hub.token, |list| {
        list.len() == 1 && list[0].event_count == 3
    })
    .await;

    // Learn the stream epoch from a full replay, then drop that connection.
    let mut full = open_sse_stream(hub.server.http_addr(), &hub.hub_id, &hub.token).await;
    let first = timeout(Duration::from_secs(5), read_next_sse_envelope(&mut full))
        .await
        .expect("full replay event");
    assert_eq!(first.seq, 1);
    let epoch = first.stream_epoch.clone();
    drop(full);

    let cursor = format!("{epoch}:2");
    let mut resumed = open_sse_stream_with_last_event_id(
        hub.server.http_addr(),
        &hub.hub_id,
        &hub.token,
        Some(&cursor),
    )
    .await;
    let frame = timeout(Duration::from_secs(5), read_next_sse_frame(&mut resumed))
        .await
        .expect("resumed replay event");
    let SseFrame::Message { id, envelope } = frame else {
        panic!("expected message frame after resume");
    };
    let expected_id = format!("{epoch}:3");
    assert_eq!(id.as_deref(), Some(expected_id.as_str()));
    assert_eq!(envelope.seq, 3);
    assert_eq!(envelope.stream_epoch, epoch);
    assert_eq!(
        envelope.event,
        HubEvent::TextDelta {
            text: "three".to_string()
        }
    );

    hub.node.send_event(HubEvent::TextDelta {
        text: "four".to_string(),
    });
    let live = timeout(Duration::from_secs(5), read_next_sse_envelope(&mut resumed))
        .await
        .expect("live event after resume");
    assert_eq!(live.seq, 4);
    assert_eq!(
        live.event,
        HubEvent::TextDelta {
            text: "four".to_string()
        }
    );
}

#[tokio::test]
async fn sse_last_event_id_evicted_range_sends_exact_gap_then_retained() {
    let hub = start_hub_with_node("sess-sse-gap").await;
    hub.node.send_event(HubEvent::TextDelta {
        text: "seed".to_string(),
    });
    wait_for_sessions(&hub.http, &hub.base_url, &hub.token, |list| {
        list.len() == 1 && list[0].event_count >= 1
    })
    .await;
    let mut full = open_sse_stream(hub.server.http_addr(), &hub.hub_id, &hub.token).await;
    let first = timeout(Duration::from_secs(5), read_next_sse_envelope(&mut full))
        .await
        .expect("seed event");
    let epoch = first.stream_epoch.clone();
    drop(full);

    let total = DEFAULT_HUB_REPLAY_CAPACITY + 5;
    // The node client keeps a bounded replay outbox, so pace the burst in
    // chunks smaller than its capacity and use a run_state marker as a
    // deterministic signal that the hub processed the whole chunk.
    const CHUNK: usize = 100;
    let markers = [HubRunState::Running, HubRunState::Idle];
    for i in 2..=total {
        let chunk_end = (i - 1).is_multiple_of(CHUNK) || i == total;
        let marker_state = if i == total {
            HubRunState::WaitingAsk
        } else {
            markers[((i - 1).div_ceil(CHUNK) - 1) % markers.len()]
        };
        // The final event flips run_state, giving the wait below an
        // unambiguous signal that all events (including the ones past the
        // saturated replay-ring count) were processed by the hub.
        let event = if chunk_end {
            HubEvent::StatusUpdate {
                run_state: marker_state,
                detail: None,
                queued: Vec::new(),
            }
        } else {
            // Notices, not deltas: a run of deltas would fold instead of
            // evict.
            HubEvent::Notice {
                message: format!("event-{i}"),
            }
        };
        hub.node.send_event(event);
        if chunk_end {
            wait_for_sessions(&hub.http, &hub.base_url, &hub.token, |list| {
                list.len() == 1 && list[0].run_state == marker_state
            })
            .await;
        }
    }
    wait_for_sessions(&hub.http, &hub.base_url, &hub.token, |list| {
        list.len() == 1
            && list[0].event_count == DEFAULT_HUB_REPLAY_CAPACITY
            && list[0].run_state == HubRunState::WaitingAsk
    })
    .await;

    let cursor = format!("{epoch}:2");
    let mut resumed = open_sse_stream_with_last_event_id(
        hub.server.http_addr(),
        &hub.hub_id,
        &hub.token,
        Some(&cursor),
    )
    .await;
    let control = timeout(Duration::from_secs(5), read_next_sse_frame(&mut resumed))
        .await
        .expect("gap control frame");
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
    let next = timeout(Duration::from_secs(5), read_next_sse_envelope(&mut resumed))
        .await
        .expect("first retained envelope");
    assert_eq!(next.seq, 6);
    assert_eq!(next.stream_epoch, epoch);
    assert_eq!(hub.server.metrics().sse_gap_notices, 1);
}

#[tokio::test]
async fn sse_last_event_id_wrong_epoch_or_ahead_cursor_sends_reset_then_full_replay() {
    let hub = start_hub_with_node("sess-sse-reset").await;
    for text in ["one", "two"] {
        hub.node.send_event(HubEvent::TextDelta {
            text: text.to_string(),
        });
    }
    wait_for_sessions(&hub.http, &hub.base_url, &hub.token, |list| {
        list.len() == 1 && list[0].event_count == 2
    })
    .await;
    let mut full = open_sse_stream(hub.server.http_addr(), &hub.hub_id, &hub.token).await;
    let first = timeout(Duration::from_secs(5), read_next_sse_envelope(&mut full))
        .await
        .expect("full replay");
    let epoch = first.stream_epoch.clone();
    drop(full);

    // Wrong epoch.
    let wrong_epoch = if epoch == "0".repeat(32) {
        "1".repeat(32)
    } else {
        "0".repeat(32)
    };
    for cursor in [format!("{wrong_epoch}:1"), format!("{epoch}:99")] {
        let mut resumed = open_sse_stream_with_last_event_id(
            hub.server.http_addr(),
            &hub.hub_id,
            &hub.token,
            Some(&cursor),
        )
        .await;
        let control = timeout(Duration::from_secs(5), read_next_sse_frame(&mut resumed))
            .await
            .expect("reset control frame");
        assert_eq!(
            control,
            SseFrame::Control(HubStreamControl::Reset {
                stream_epoch: epoch.clone(),
                oldest_seq: Some(1),
                latest_seq: Some(2),
            }),
            "cursor {cursor}"
        );
        let replayed = timeout(Duration::from_secs(5), read_next_sse_envelope(&mut resumed))
            .await
            .expect("replayed first event");
        assert_eq!(replayed.seq, 1);
        let replayed = timeout(Duration::from_secs(5), read_next_sse_envelope(&mut resumed))
            .await
            .expect("replayed second event");
        assert_eq!(replayed.seq, 2);
    }

    // Syntactically invalid cursor string is ignored (full replay, no control),
    // and the header name is matched case-insensitively.
    let mut malformed = open_sse_stream_with_extra_header(
        hub.server.http_addr(),
        &hub.hub_id,
        &hub.token,
        "last-event-id: not-a-cursor\r\n",
    )
    .await;
    let replayed = timeout(Duration::from_secs(5), read_next_sse_frame(&mut malformed))
        .await
        .expect("full replay on invalid cursor");
    let SseFrame::Message { envelope, .. } = replayed else {
        panic!("invalid cursor must not emit a control event");
    };
    assert_eq!(envelope.seq, 1);
    let metrics = hub.server.metrics();
    assert_eq!(metrics.sse_reset_notices, 2);
    assert_eq!(metrics.sse_gap_notices, 0);
}

#[tokio::test]
async fn sse_rejects_duplicate_and_invalid_length_last_event_id_headers() {
    let token = generate_hub_bearer_token();
    let server = HubServer::start(
        InstallKey::generate(),
        HubServerConfig::new(
            loopback_addr(),
            loopback_addr(),
            HubHttpAuth::Bearer(token.clone()),
        ),
    )
    .await
    .expect("start hub server");
    let addr = server.http_addr();
    let hub_id = "hs_unknown";
    let (status, response) = send_raw_http(
        addr,
        &format!(
            "GET /api/sessions/{hub_id}/stream HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\nLast-Event-ID: a:1\r\nLast-Event-ID: b:2\r\n\r\n"
        ),
    )
    .await;
    assert_eq!(status, 400);
    assert!(
        response.contains("duplicate Last-Event-ID header"),
        "unexpected response: {response}"
    );

    let oversized = format!("{}:1", "a".repeat(HUB_LAST_EVENT_ID_MAX_BYTES));
    for value in ["", oversized.as_str()] {
        let (status, response) = send_raw_http(
            addr,
            &format!(
                "GET /api/sessions/{hub_id}/stream HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\nLast-Event-ID: {value}\r\n\r\n"
            ),
        )
        .await;
        assert_eq!(status, 400, "value len {}", value.len());
        assert!(
            response.contains("invalid Last-Event-ID header length"),
            "unexpected response: {response}"
        );
    }
}

#[tokio::test]
async fn sse_lagged_recovery_resends_retained_or_gaps_evicted_prefix() {
    let state = Arc::new(test_hub_state());
    let (hub_id, _rx) = register_test_session(&state, "sess-seq");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let client = TcpStream::connect(addr).await.unwrap();
    let (server_sock, _) = listener.accept().await.unwrap();
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let serve_state = Arc::clone(&state);
    let serve_hub_id = hub_id.clone();
    let serve_task = tokio::spawn(async move {
        let mut server_sock = server_sock;
        let mut access = HttpAccessLog::new(None);
        let _ = serve_sse_stream(
            &mut server_sock,
            &mut access,
            &serve_state,
            &serve_hub_id,
            None,
            shutdown_rx,
        )
        .await;
    });
    let mut reader = tokio::io::BufReader::new(client);
    read_sse_response_headers(&mut reader).await;

    // Deliver five events live first.
    for seq in 1..=5 {
        state.record_event(
            upload(
                "epoch-lag",
                seq,
                HubEvent::TextDelta {
                    text: format!("event-{seq}"),
                },
            ),
            &hub_id,
            1,
        );
        let replayed = timeout(Duration::from_secs(5), read_next_sse_envelope(&mut reader))
            .await
            .expect("live event");
        assert_eq!(replayed.seq, seq);
    }
    let epoch = state
        .sessions
        .lock()
        .unwrap()
        .get(&hub_id)
        .expect("record")
        .stream_epoch
        .clone();

    // Record 800 events without yielding, overflowing the broadcast channel
    // and evicting the prefix from the 500-event replay ring. Notices, not
    // deltas: a run of deltas would fold instead of evict.
    for seq in 6..=805 {
        state.record_event(
            upload(
                "epoch-lag",
                seq,
                HubEvent::Notice {
                    message: format!("event-{seq}"),
                },
            ),
            &hub_id,
            1,
        );
    }
    let control = timeout(Duration::from_secs(5), read_next_sse_frame(&mut reader))
        .await
        .expect("gap control after lagged broadcast");
    assert_eq!(
        control,
        SseFrame::Control(HubStreamControl::Gap {
            stream_epoch: epoch.clone(),
            from_seq: 6,
            to_seq: 305,
            oldest_seq: Some(306),
            latest_seq: Some(805),
        })
    );
    let first_retained = timeout(Duration::from_secs(5), read_next_sse_envelope(&mut reader))
        .await
        .expect("retained event after gap");
    assert_eq!(first_retained.seq, 306);
    assert_eq!(state.snapshot_metrics().sse_gap_notices, 1);
    serve_task.abort();

    // Retained-only catch-up: no gap when the cursor is still inside the ring.
    let retained =
        catch_up_from_state(&state, &hub_id, &epoch, Some(803)).expect("record still present");
    assert_eq!(retained.control, None);
    assert_eq!(
        retained
            .events
            .iter()
            .map(|stored| stored.envelope.seq)
            .collect::<Vec<_>>(),
        vec![804, 805]
    );
    assert_eq!(retained.last_seq, Some(805));

    // Epoch change resets and replays the retained ring.
    let reset = catch_up_from_state(&state, &hub_id, &"0".repeat(32), Some(805))
        .expect("record still present");
    assert_eq!(
        reset.control,
        Some(HubStreamControl::Reset {
            stream_epoch: epoch.clone(),
            oldest_seq: Some(306),
            latest_seq: Some(805),
        })
    );
    assert_eq!(reset.events.len(), DEFAULT_HUB_REPLAY_CAPACITY);
    assert_eq!(reset.last_seq, Some(805));

    // Missing session breaks the SSE loop.
    assert!(catch_up_from_state(&state, "hs_missing", &epoch, Some(1)).is_none());
    let _ = shutdown_tx.send(true);
}
