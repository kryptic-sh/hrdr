use super::*;

/// A steering message pushed while the model is calling tools is drained
/// into the conversation on the next request — i.e. **after** that
/// round's tool result — so the model sees the result and the correction
/// together. A `Steered` event marks the delivery point.
#[tokio::test]
async fn steering_lands_after_the_tool_result() {
    let dir = tempfile::tempdir().unwrap();
    let test_file = dir.path().join("data.txt");
    std::fs::write(&test_file, "file content").unwrap();
    let args_json = serde_json::to_string(&json!({"path": test_file.to_string_lossy()})).unwrap();

    let server = MockServer::start(vec![
        MockResp::Sse(vec![
            tool_start_chunk("c1", "call_abc", "read"),
            tool_args_chunk("c1", &args_json),
            tool_calls_stop_chunk("c1"),
            "[DONE]".to_string(),
        ]),
        MockResp::Sse(vec![
            text_chunk("c2", "ok"),
            stop_chunk("c2"),
            "[DONE]".to_string(),
        ]),
    ])
    .await;

    let mailbox = Mailbox::new();
    // The opener rides the same queue as a steer — enqueued before the run.
    mailbox.send(Envelope::user(crate::Steer::plain("read the file")));
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    // Queued "while the tool runs": the first request is already in
    // flight by the time `run` drains again, before request 2.
    // Submitted *while the tool runs*: the drain before request 1 has
    // already happened, so the next request is what carries it.
    let mut events: Vec<AgentEvent> = Vec::new();
    {
        let q = mailbox.clone();
        agent
            .run(mailbox.clone(), |ev| {
                let ev = ev.into_event();
                if matches!(&ev, AgentEvent::ToolStart { .. }) {
                    q.send(Envelope::user(crate::Steer::plain("use ripgrep")));
                }
                events.push(ev);
            })
            .await
            .unwrap();
    }

    // Both the opener and the mid-turn steer are announced via `Steered`,
    // in order — the opener as it enters, the correction once delivered.
    let steered: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::Steered(s) => Some(s.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(steered, ["read the file", "use ripgrep"], "delivered once");
    assert!(mailbox.is_empty(), "drained");

    // In the conversation it sits after the tool result, not before it.
    let msgs = agent.messages();
    let tool_at = msgs
        .iter()
        .position(|m| m.role == hrdr_llm::Role::Tool)
        .unwrap();
    let steer_at = msgs
        .iter()
        .position(|m| {
            // Steering turns are timestamp-stamped like every user turn,
            // so match on the trailing text rather than an exact string.
            m.role == hrdr_llm::Role::User
                && m.content
                    .as_deref()
                    .is_some_and(|c| c.ends_with("use ripgrep"))
        })
        .unwrap();
    assert!(
        steer_at > tool_at,
        "the correction rides in with the tool result, not ahead of it"
    );
}

/// The mailbox is the only queue, so every peer message waiting when a tool
/// round ends is delivered at the run loop's next drain: two peers that arrive
/// while the tool runs both reach the follow-up request, each as its own
/// message. The old one-at-a-time stagger was the second inbox's rule, not a
/// delivery rule.
#[tokio::test]
async fn two_peer_messages_queued_while_tools_run_both_reach_the_next_request() {
    let dir = tempfile::tempdir().unwrap();
    let test_file = dir.path().join("data.txt");
    std::fs::write(&test_file, "file content").unwrap();
    let args_json = serde_json::to_string(&json!({"path": test_file.to_string_lossy()})).unwrap();

    let mailbox = Mailbox::new();
    let queued = mailbox.clone();
    let bodies = Arc::new(std::sync::Mutex::new(Vec::new()));
    let captured = bodies.clone();
    let server = MockServer::start_with_request_hook(
        vec![
            MockResp::Sse(vec![
                tool_start_chunk("c1", "call_abc", "read"),
                tool_args_chunk("c1", &args_json),
                tool_calls_stop_chunk("c1"),
                "[DONE]".to_string(),
            ]),
            MockResp::Sse(vec![
                text_chunk("c2", "both noted"),
                stop_chunk("c2"),
                "[DONE]".to_string(),
            ]),
        ],
        move |idx, _, body| {
            captured.lock().unwrap().push(body.to_string());
            if idx == 0 {
                // Queued while round 1 is still in flight: the drain before
                // request 2 is the next one, and it takes the whole batch.
                for text in ["first peer", "second peer"] {
                    let status = queued.send(Envelope::peer(crate::PeerMessage {
                        sender: crate::PeerIdentity {
                            session_id: "sender-session".into(),
                            session_name: "sender".into(),
                            cwd: "/sender".into(),
                            agent: "main".into(),
                            machine: None,
                            fingerprint: None,
                            harness: None,
                        },
                        body: text.into(),
                        content_type: crate::messaging::DEFAULT_CONTENT_TYPE.into(),
                        attachments: Vec::new(),
                    }));
                    assert_eq!(status, crate::messaging::SendStatus::Accepted);
                }
            }
        },
    )
    .await;

    mailbox.send(Envelope::user(crate::Steer::plain("read the file")));
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    let mut peer_deliveries = 0;
    agent
        .run(mailbox.clone(), |event| {
            let event = event.into_event();
            if matches!(event, AgentEvent::PeerDelivered { .. }) {
                peer_deliveries += 1;
            }
        })
        .await
        .unwrap();

    assert_eq!(peer_deliveries, 2, "one delivery event per peer envelope");
    assert!(mailbox.is_empty(), "the batch is drained");
    let peer_messages: Vec<&str> = agent
        .messages()
        .iter()
        .filter(|message| message.origin == MessageOrigin::Peer)
        .filter_map(|message| message.content.as_deref())
        .collect();
    assert_eq!(peer_messages.len(), 2, "peers never merge into one message");
    assert!(
        peer_messages[0].contains("first peer"),
        "{:?}",
        peer_messages
    );
    assert!(
        peer_messages[1].contains("second peer"),
        "{:?}",
        peer_messages
    );

    let bodies = bodies.lock().unwrap();
    assert_eq!(bodies.len(), 2, "one tool round, one follow-up request");
    assert!(
        bodies[1].contains("first peer") && bodies[1].contains("second peer"),
        "both peers reach the follow-up request: {}",
        bodies[1]
    );
}

/// A steer is the user piling on more work, so it resets the tool-round
/// budget: the model gets a fresh `max_steps` of rounds from the steer
/// on. `max_steps = 2` with a steer landing during the first round lets
/// the model run a THIRD tool round; without the reset, round 2 would
/// have been the budget's last and the tools would have been stripped
/// for the wrap-up.
#[tokio::test]
async fn a_steer_resets_the_tool_round_budget() {
    let dir = tempfile::tempdir().unwrap();
    let test_file = dir.path().join("data.txt");
    std::fs::write(&test_file, "content").unwrap();
    let args_json = serde_json::to_string(&json!({"path": test_file.to_string_lossy()})).unwrap();

    let server = MockServer::start(vec![
        // Rounds 1-3: one read call each — the third is reachable only
        // because the steer after round 1 reset the budget.
        MockResp::Sse(vec![
            tool_start_chunk("c1", "call_1", "read"),
            tool_args_chunk("c1", &args_json),
            tool_calls_stop_chunk("c1"),
            "[DONE]".to_string(),
        ]),
        MockResp::Sse(vec![
            tool_start_chunk("c2", "call_2", "read"),
            tool_args_chunk("c2", &args_json),
            tool_calls_stop_chunk("c2"),
            "[DONE]".to_string(),
        ]),
        MockResp::Sse(vec![
            tool_start_chunk("c3", "call_3", "read"),
            tool_args_chunk("c3", &args_json),
            tool_calls_stop_chunk("c3"),
            "[DONE]".to_string(),
        ]),
        // The wrap-up round once the (reset) budget is exhausted.
        MockResp::Sse(vec![
            text_chunk("c4", "Ran out of rounds."),
            stop_chunk("c4"),
            "[DONE]".to_string(),
        ]),
    ])
    .await;

    let mut cfg = test_cfg(server.base_url(), dir.path());
    cfg.max_steps = 2;
    let mut agent = Agent::new(cfg).unwrap();
    let mailbox = Mailbox::new();
    mailbox.send(Envelope::user(crate::Steer::plain("read the file")));

    let mut events: Vec<AgentEvent> = Vec::new();
    let pushed = std::cell::Cell::new(false);
    {
        let q = mailbox.clone();
        agent
            .run(mailbox.clone(), |ev| {
                let ev = ev.into_event();
                // Submitted *while the first tool runs* — after round
                // 1's drain, so the reset applies to the rounds after.
                if matches!(&ev, AgentEvent::ToolStart { .. }) && !pushed.replace(true) {
                    q.send(Envelope::user(crate::Steer::plain("and pile on more work")));
                }
                events.push(ev);
            })
            .await
            .unwrap();
    }

    let tool_rounds = events
        .iter()
        .filter(|e| matches!(e, AgentEvent::ToolStart { .. }))
        .count();
    assert_eq!(
        tool_rounds, 3,
        "the steer reset the 2-round budget, so a third tool round ran: {events:?}"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::Steered(s) if s == "and pile on more work")),
        "the steer was delivered: {events:?}"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::Notice(n) if n.contains("tool-round limit reached"))),
        "the fresh budget was exhausted too: {events:?}"
    );
    assert!(events.iter().any(|e| matches!(e, AgentEvent::TurnDone)));
}

/// A steering message pending when the model answers **without** calling a
/// tool is not delivered: the turn ends and the frontend re-sends it as a
/// turn of its own.
///
/// Regression: `run` saw the pending steer and continued the finished
/// turn to deliver it, so the message was folded into a turn the model
/// had already completed.
#[tokio::test]
async fn a_text_only_answer_ends_the_turn_with_steering_pending() {
    let dir = tempfile::tempdir().unwrap();
    let server = MockServer::start(vec![MockResp::Sse(vec![
        text_chunk("c1", "here you go"),
        stop_chunk("c1"),
        "[DONE]".to_string(),
    ])])
    .await;

    let mailbox = Mailbox::new();
    // The opener rides the same queue as a steer — enqueued before the run.
    mailbox.send(Envelope::user(crate::Steer::plain("a question")));
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    // Submitted while the answer streams: the only drain point left is a
    // request that never comes, because the model called no tool.
    let mut events: Vec<AgentEvent> = Vec::new();
    {
        let q = mailbox.clone();
        let mut submitted = false;
        agent
            .run(mailbox.clone(), |ev| {
                let ev = ev.into_event();
                // Once, on the first streamed chunk — the answer may
                // arrive as several.
                if matches!(&ev, AgentEvent::Text(_)) && !submitted {
                    submitted = true;
                    q.send(Envelope::user(crate::Steer::plain("and also this")));
                }
                events.push(ev);
            })
            .await
            .unwrap();
    }

    assert!(
        events.iter().any(|e| matches!(e, AgentEvent::TurnDone)),
        "the turn ended"
    );
    // Only the opener was announced; the pending steer was never delivered
    // (the turn ended on a text answer, with no request to carry it).
    let steered: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::Steered(s) => Some(s.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(steered, ["a question"], "only the opener was delivered");
    assert_eq!(
        mailbox.len(),
        1,
        "still pending, for the frontend to re-send as its own turn"
    );
    assert!(
        !agent
            .messages()
            .iter()
            .any(|m| m.content.as_deref() == Some("and also this")),
        "it never entered the conversation"
    );
}

/// A message queued on a busy agent through its `InputQueue` reaches the model
/// at the next round boundary: one queued while a tool round is being decided
/// rides in the request after that round, inside the same turn; one queued
/// while the turn's last answer is being written stays queued, and opens the
/// next turn once this one has settled.
#[tokio::test]
async fn a_queued_message_reaches_the_model_at_the_next_round_boundary() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("data.txt");
    std::fs::write(&file, "file content").unwrap();
    let args_json =
        serde_json::to_string(&json!({"path": file.to_string_lossy().to_string()})).unwrap();

    let live = crate::AgentRegistry::new();
    let bodies = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let admitted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let server = {
        let live = live.clone();
        let bodies = Arc::clone(&bodies);
        let admitted = Arc::clone(&admitted);
        MockServer::start_with_body_hook(
            vec![
                // Turn 1, round 1: a tool call.
                MockResp::Sse(vec![
                    tool_start_chunk("c1", "call_abc", "read"),
                    tool_args_chunk("c1", &args_json),
                    tool_calls_stop_chunk("c1"),
                    "[DONE]".to_string(),
                ]),
                // Turn 1, round 2: the answer that ends the turn.
                MockResp::Sse(vec![
                    text_chunk("c2", "first answer"),
                    stop_chunk("c2"),
                    "[DONE]".to_string(),
                ]),
                // Turn 2, opened by what was still queued.
                MockResp::Sse(vec![
                    text_chunk("c3", "second answer"),
                    stop_chunk("c3"),
                    "[DONE]".to_string(),
                ]),
            ],
            move |idx, body| {
                bodies.lock().unwrap().push(body.to_string());
                let text = match idx {
                    0 => "steer during the tool round",
                    1 => "queued during the last answer",
                    _ => return,
                };
                let status = live
                    .input_queue(crate::MAIN_KEY)
                    .submit(crate::Steer::plain(text));
                admitted.lock().unwrap().push(status);
            },
        )
        .await
    };
    live.register_session(
        AgentHandle::new(Agent::new(test_cfg(server.base_url(), dir.path())).unwrap()),
        Mailbox::new(),
        "m".to_string(),
        None,
        server.base_url(),
        crate::AgentUsage::default(),
    );
    let queue = live.input_queue(crate::MAIN_KEY);
    assert_eq!(
        queue.submit(crate::Steer::plain("open the turn")),
        Ok(crate::Admitted::StartTurn),
        "an idle agent starts a turn"
    );
    live.start_turn(crate::MAIN_KEY, |_| {}, |_| async {})
        .expect("the session agent can be driven")
        .await
        .unwrap();

    assert_eq!(
        *admitted.lock().unwrap(),
        vec![Ok(crate::Admitted::Waiting), Ok(crate::Admitted::Waiting)],
        "both arrived while the agent was busy"
    );
    {
        let bodies = bodies.lock().unwrap();
        assert_eq!(bodies.len(), 2, "turn 1 made two requests: {bodies:?}");
        assert!(bodies[0].contains("open the turn"));
        assert!(
            bodies[1].contains("steer during the tool round"),
            "the steer rides in the request after the tool round"
        );
    }
    assert_eq!(
        queue.take_due(),
        Some(crate::Due::Turn),
        "what arrived during the last answer opens the next turn"
    );
    live.start_turn(crate::MAIN_KEY, |_| {}, |_| async {})
        .expect("the session agent can be driven")
        .await
        .unwrap();
    let bodies = bodies.lock().unwrap();
    assert_eq!(bodies.len(), 3);
    assert!(
        bodies[2].contains("queued during the last answer"),
        "and reaches the model as its opener"
    );
    assert_eq!(queue.take_due(), None, "nothing is left queued");
}

/// A queued message's attachments reach the user turn they belong to.
///
/// The whole point of an `@shot.png` mention is bytes on the wire, and
/// [`Steer`] is the only road a user message travels — so the delivery
/// step has to carry them onto the [`ChatMessage`], not just the text.
#[tokio::test]
async fn a_steers_attachments_land_on_the_user_message() {
    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg("http://127.0.0.1:1".to_string(), dir.path())).unwrap();
    let png = hrdr_llm::media::Attachment::new(
        b"\x89PNG\r\n\x1a\n\0\0\0\0".to_vec(),
        hrdr_llm::media::MediaType::Png,
        "shot.png",
    )
    .unwrap();

    agent
        .deliver_user_message(
            crate::Envelope::user(
                crate::Steer::new("what is this", "what is @shot.png")
                    .with_attachments(vec![png.clone()]),
            ),
            /*opening*/ false,
            &mut |_| {},
        )
        .await
        .unwrap();

    let last = agent.messages.last().expect("a user message");
    assert_eq!(last.role, hrdr_llm::Role::User);
    assert_eq!(last.attachments, vec![png]);

    // A text-only message still carries none — the field is not a place
    // stray state can accumulate.
    agent
        .deliver_user_message(
            crate::Envelope::user(crate::Steer::plain("and now?")),
            false,
            &mut |_| {},
        )
        .await
        .unwrap();
    assert!(agent.messages.last().unwrap().attachments.is_empty());
}
