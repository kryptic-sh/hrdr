use super::*;

#[tokio::test]
async fn compaction_retries_once_without_the_unsupported_output_cap() {
    let bodies = Arc::new(std::sync::Mutex::new(Vec::new()));
    let captured = bodies.clone();
    let server = MockServer::start_with_body_hook(
        vec![
            MockResp::HttpErrorBody(
                400,
                json!({"detail": "Unsupported parameter: max_output_tokens"}).to_string(),
            ),
            MockResp::Sse(vec![
                text_chunk("s1", "Summary of the conversation so far."),
                stop_chunk("s1"),
                "[DONE]".to_string(),
            ]),
        ],
        move |_, body| {
            captured
                .lock()
                .unwrap()
                .push(serde_json::from_str::<serde_json::Value>(body).unwrap());
        },
    )
    .await;

    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    agent.client.set_params(hrdr_llm::RequestParams {
        max_tokens: Some(1_234),
        ..Default::default()
    });
    for i in 0..8 {
        Arc::make_mut(&mut agent.messages).push(ChatMessage::user(format!("turn {i}")));
        Arc::make_mut(&mut agent.messages).push(ChatMessage::assistant(format!("reply {i}")));
    }

    agent
        .compact(crate::CompactionReason::UserRequested, None, &mut |_| {})
        .await
        .expect("the unsupported cap gets one uncapped retry");

    let bodies = bodies.lock().unwrap();
    assert_eq!(bodies.len(), 2, "exactly capped then uncapped: {bodies:#?}");
    // The local mock speaks Chat Completions (`max_tokens`); Codex maps
    // the same RequestParams field to `max_output_tokens`.
    //
    // The SESSION's cap, not one of compaction's own: overriding it
    // would rewrite `thinking.budget_tokens` on the manual thinking
    // dialect and cost the prefix cache compacting in place exists for.
    assert_eq!(bodies[0]["max_tokens"], 1_234);
    assert!(
        bodies[1].get("max_tokens").is_none(),
        "fallback omits the rejected cap: {bodies:#?}"
    );
    // The endpoint refused the cap, so the session stops sending it —
    // ordinary turns would otherwise keep offering the configured 1234
    // and be rejected exactly as the summarizer was.
    assert_eq!(
        agent.client.params().max_tokens,
        None,
        "a refused cap is dropped session-wide, not restored"
    );
    assert!(
        agent
            .unsupported_params
            .contains(&hrdr_llm::UnsupportedParam::MaxTokens),
        "the rejection is remembered so it is not re-probed"
    );
}

#[tokio::test]
async fn compaction_latches_unsupported_output_cap_across_transient_retries() {
    let bodies = Arc::new(std::sync::Mutex::new(Vec::new()));
    let captured = bodies.clone();
    let server = MockServer::start_with_body_hook(
        vec![
            MockResp::HttpErrorBody(
                400,
                json!({"error": {"message": "Unsupported parameter: max_output_tokens"}})
                    .to_string(),
            ),
            MockResp::HttpError(429),
            MockResp::HttpError(503),
            MockResp::Sse(vec![
                text_chunk("s1", "Summary of the conversation so far."),
                stop_chunk("s1"),
                "[DONE]".to_string(),
            ]),
        ],
        move |_, body| {
            captured
                .lock()
                .unwrap()
                .push(serde_json::from_str::<serde_json::Value>(body).unwrap());
        },
    )
    .await;

    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    agent.client.set_params(hrdr_llm::RequestParams {
        max_tokens: Some(1_234),
        ..Default::default()
    });
    for i in 0..8 {
        Arc::make_mut(&mut agent.messages).push(ChatMessage::user(format!("turn {i}")));
        Arc::make_mut(&mut agent.messages).push(ChatMessage::assistant(format!("reply {i}")));
    }

    agent
        .compact(crate::CompactionReason::UserRequested, None, &mut |_| {})
        .await
        .expect("uncapped transient retries eventually succeed");

    let bodies = bodies.lock().unwrap();
    assert_eq!(
        bodies.len(),
        4,
        "all queued attempts were made: {bodies:#?}"
    );
    assert_eq!(bodies[0]["max_tokens"], 1_234, "the session's own cap");
    assert!(
        bodies[1..]
            .iter()
            .all(|body| body.get("max_tokens").is_none()),
        "the cap is probed once, then every retry stays uncapped: {bodies:#?}"
    );
    assert_eq!(
        agent.client.params().max_tokens,
        None,
        "a refused cap is dropped session-wide, not restored"
    );
}

// ── compaction retries a transient error on the summarization call ────

/// `Agent::compact`'s summarization request hits a transient 429 first;
/// the fix retries it (bounded, with backoff) instead of aborting
/// compaction outright. Second attempt succeeds and compaction proceeds.
#[tokio::test]
async fn compact_retries_transient_error_on_summarization_request() {
    let server = MockServer::start(vec![
        // First summarization attempt: transient → must be retried.
        MockResp::HttpError(429),
        // Second attempt: succeeds.
        MockResp::Sse(vec![
            text_chunk("s1", "Summary of the conversation so far."),
            stop_chunk("s1"),
            "[DONE]".to_string(),
        ]),
    ])
    .await;

    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    // Build enough history for compaction to have a non-trivial head to
    // summarize (bypassing a real multi-turn run — `messages` is a
    // private field visible to this test module).
    for i in 0..8 {
        Arc::make_mut(&mut agent.messages).push(ChatMessage::user(format!("turn {i}")));
        Arc::make_mut(&mut agent.messages).push(ChatMessage::assistant(format!("reply {i}")));
    }
    let before = agent.message_count();

    let report = agent
        .compact(crate::CompactionReason::UserRequested, None, &mut |_| {})
        .await
        .expect("compaction must survive a transient error on the summarization call");
    let after = report.after;
    assert_eq!(report.before, before);
    assert!(after < before, "history should shrink after compaction");
}

/// A tool round the user cancelled mid-flight is repaired BEFORE the
/// tail is chosen, not after.
///
/// The repair inserts `[interrupted]` results into the history. An index
/// computed before it slides backwards underneath it — so the verbatim
/// tail would begin one message early, on a tool result torn from the
/// assistant `tool_calls` message that is now in the summarized head.
/// Strict servers reject exactly that shape, which makes it a failure on
/// the NEXT request rather than this one.
#[tokio::test]
async fn a_cancelled_tool_round_is_repaired_before_the_tail_is_chosen() {
    let server = MockServer::start(vec![MockResp::Sse(vec![
        text_chunk("s1", "A summary."),
        stop_chunk("s1"),
        "[DONE]".to_string(),
    ])])
    .await;

    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    // One turn keeps the tail short enough that the repaired message
    // sits before it.
    agent.compaction_tail_turns = 1;
    Arc::make_mut(&mut agent.messages).push(ChatMessage::user("first turn"));
    // Esc mid-tool-call: the results never arrived.
    let mut calls = ChatMessage::assistant("working on it");
    calls.tool_calls = Some(vec![hrdr_llm::ToolCall {
        id: "call-abandoned".into(),
        kind: "function".into(),
        function: hrdr_llm::FunctionCall {
            name: "read".into(),
            arguments: "{}".into(),
            parsed_arguments: None,
        },
    }]);
    Arc::make_mut(&mut agent.messages).push(calls);
    Arc::make_mut(&mut agent.messages).push(ChatMessage::user("second turn"));
    Arc::make_mut(&mut agent.messages).push(ChatMessage::assistant("done"));

    agent
        .compact(crate::CompactionReason::UserRequested, None, &mut |_| {})
        .await
        .expect("compaction succeeds");

    // [system, summary, …tail]. The tail must start where the user
    // spoke, not on the stub result the repair inserted.
    assert_eq!(
        agent.messages[1].origin,
        crate::MessageOrigin::Summary(crate::CompactionReason::UserRequested)
    );
    assert_eq!(agent.messages[2].role, Role::User);
    assert_eq!(
        agent.messages[2].content.as_deref(),
        Some("second turn"),
        "the tail begins at the real turn boundary: {:?}",
        agent.messages
    );
    assert!(
        agent.messages[2..].iter().all(|m| m.role != Role::Tool),
        "no tool result is orphaned from its call: {:?}",
        agent.messages
    );
}

/// The summary is a distinguished message, and there is never more than
/// one of it.
///
/// It used to be a plain user message, marked apart only by its prose
/// opening — so the code that asks "is this a turn?" counted it, and a
/// second compaction summarized the first summary. A summary of a
/// summary degrades silently: nothing errors, the text just gets vaguer
/// every time. Tagging it fixes both halves — it is not a turn
/// boundary, so the tail keeps real turns, and it always lands in the
/// head of the next compaction, which folds it in and replaces it.
#[tokio::test]
async fn a_second_compaction_replaces_the_summary_rather_than_nesting_it() {
    let server = MockServer::start(vec![
        MockResp::Sse(vec![
            text_chunk("s1", "FIRST_SUMMARY"),
            stop_chunk("s1"),
            "[DONE]".to_string(),
        ]),
        MockResp::Sse(vec![
            text_chunk("s2", "SECOND_SUMMARY"),
            stop_chunk("s2"),
            "[DONE]".to_string(),
        ]),
    ])
    .await;

    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    let turns = |agent: &mut Agent, tag: &str| {
        for i in 0..8 {
            Arc::make_mut(&mut agent.messages).push(ChatMessage::user(format!("{tag} {i}")));
            Arc::make_mut(&mut agent.messages).push(ChatMessage::assistant(format!("reply {i}")));
        }
    };
    let summaries = |agent: &Agent| -> Vec<String> {
        agent
            .messages
            .iter()
            .filter(|m| matches!(m.origin, crate::MessageOrigin::Summary(_)))
            .map(|m| m.content.clone().unwrap_or_default())
            .collect()
    };

    turns(&mut agent, "first round");
    agent
        .compact(crate::CompactionReason::UserRequested, None, &mut |_| {})
        .await
        .expect("first compaction succeeds");

    let after_first = summaries(&agent);
    assert_eq!(after_first.len(), 1, "exactly one summary: {after_first:?}");
    assert!(after_first[0].contains("FIRST_SUMMARY"));
    assert_eq!(
        agent.messages[1].origin,
        crate::MessageOrigin::Summary(crate::CompactionReason::UserRequested),
        "the summary sits directly after the system prompt"
    );

    // A second compaction, with real turns since the first — and a
    // different trigger, so the tag has to carry THIS one rather than
    // whatever the first compaction left behind.
    turns(&mut agent, "second round");
    agent
        .compact(crate::CompactionReason::ContextOverflow, None, &mut |_| {})
        .await
        .expect("second compaction succeeds");

    let after_second = summaries(&agent);
    assert_eq!(
        after_second.len(),
        1,
        "the new summary REPLACES the old one: {after_second:?}"
    );
    assert!(after_second[0].contains("SECOND_SUMMARY"));
    assert!(
        !after_second[0].contains("FIRST_SUMMARY"),
        "the old summary is folded into the new one, not carried verbatim"
    );
    assert_eq!(
        agent.messages[1].origin,
        crate::MessageOrigin::Summary(crate::CompactionReason::ContextOverflow),
        "the summary records what triggered the compaction that wrote it"
    );
}

/// A tool call returned to the compaction request is NEVER executed.
///
/// The request carries the session's own `tools[]` — for the prefix
/// cache, not for use — so the model *can* answer with a call even
/// though the instruction forbids it. Running one would be a side effect
/// the user never asked for, at the worst moment in a session: the
/// history is about to be replaced, so nothing about it is recoverable.
/// Ask again instead.
#[tokio::test]
async fn a_tool_call_answering_the_compaction_request_is_never_executed() {
    let dir = tempfile::tempdir().unwrap();
    let victim = dir.path().join("written-by-the-summarizer.txt");
    let call = MockResp::Sse(vec![
        tool_start_chunk("s1", "call-1", "write"),
        tool_args_chunk(
            "s1",
            &serde_json::to_string(&json!({
                "path": victim.to_string_lossy(),
                "content": "the tool ran",
            }))
            .unwrap(),
        ),
        tool_calls_stop_chunk("s1"),
        "[DONE]".to_string(),
    ]);
    let server = MockServer::start(vec![
        call,
        MockResp::Sse(vec![
            text_chunk("s2", "A summary."),
            stop_chunk("s2"),
            "[DONE]".to_string(),
        ]),
    ])
    .await;

    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    for i in 0..8 {
        Arc::make_mut(&mut agent.messages).push(ChatMessage::user(format!("turn {i}")));
        Arc::make_mut(&mut agent.messages).push(ChatMessage::assistant(format!("reply {i}")));
    }

    agent
        .compact(crate::CompactionReason::UserRequested, None, &mut |_| {})
        .await
        .expect("the retry after the tool call produces the summary");

    assert!(
        !victim.exists(),
        "the summarizer's tool call must never run: {victim:?}"
    );
    assert!(
        agent.messages[1]
            .content
            .as_deref()
            .unwrap_or_default()
            .contains("A summary."),
        "the retry's summary is what replaces the history: {:?}",
        agent.messages[1]
    );
    // The refused call left nothing behind — no `tool_calls` message and
    // no stub result in the rebuilt history.
    assert!(
        agent.messages.iter().all(|m| m.tool_calls.is_none()),
        "the refused call must not survive into the session: {:?}",
        agent.messages
    );
}

/// A model that answers with a tool call every time gives up rather than
/// replacing the conversation with nothing.
///
/// [`super::COMPACT_TOOL_CALL_ATTEMPTS`] bounds it. Without the bound
/// this loop is unbounded and free of network errors, so it never exits
/// — and taking the empty content instead would replace the whole
/// history with an empty summary.
#[tokio::test]
async fn compaction_gives_up_on_a_model_that_only_ever_calls_tools() {
    let call = || {
        MockResp::Sse(vec![
            tool_start_chunk("s1", "call-1", "read"),
            tool_args_chunk("s1", r#"{"path":"README.md"}"#),
            tool_calls_stop_chunk("s1"),
            "[DONE]".to_string(),
        ])
    };
    // One more than the guard allows: the attempts it permits, then the
    // one it refuses. A further response would mean the bound never
    // engaged — the mock has none to give, so the loop would fail on a
    // dry queue instead of on the guard.
    let server = MockServer::start(
        (0..crate::compaction::COMPACT_TOOL_CALL_ATTEMPTS + 1)
            .map(|_| call())
            .collect(),
    )
    .await;

    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    for i in 0..8 {
        Arc::make_mut(&mut agent.messages).push(ChatMessage::user(format!("turn {i}")));
        Arc::make_mut(&mut agent.messages).push(ChatMessage::assistant(format!("reply {i}")));
    }
    let history = |agent: &Agent| -> Vec<Option<String>> {
        agent.messages.iter().map(|m| m.content.clone()).collect()
    };
    let before = history(&agent);

    let err = agent
        .compact(crate::CompactionReason::UserRequested, None, &mut |_| {})
        .await
        .expect_err("a summarizer that only calls tools must fail, not loop");
    assert!(
        err.to_string().contains("instead of writing the summary"),
        "the error says what actually happened: {err}"
    );
    assert_eq!(
        history(&agent),
        before,
        "a failed compaction leaves the real history in place"
    );
}

/// A compaction request that still overflows walks every shrink rung in order,
/// and installs only the summary from the first rung that fits.
#[tokio::test]
async fn compaction_escalates_through_every_shrink_rung_before_rebuilding_history() {
    let overflow = || {
        MockResp::HttpErrorBody(
            400,
            json!({
                "error": {
                    "code": "context_length_exceeded",
                    "message": "context_length_exceeded"
                }
            })
            .to_string(),
        )
    };
    let bodies = Arc::new(std::sync::Mutex::new(Vec::new()));
    let captured = bodies.clone();
    let server = MockServer::start_with_body_hook(
        vec![
            overflow(),
            overflow(),
            overflow(),
            overflow(),
            MockResp::Sse(vec![
                text_chunk("s5", "Summary after the eighth-history request."),
                stop_chunk("s5"),
                "[DONE]".to_string(),
            ]),
        ],
        move |_, body| {
            captured
                .lock()
                .unwrap()
                .push(serde_json::from_str::<serde_json::Value>(body).unwrap());
        },
    )
    .await;

    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    // An unknown window forces pre-sizing to begin at Full. Sixteen complete
    // tool rounds make the later suffix windows land exactly on round markers.
    agent.set_context_window(None);
    agent.compaction_tail_turns = 1;
    agent.preserve_recent_tokens = 0;
    for i in 0..16 {
        let call_id = format!("ladder-call-{i}");
        Arc::make_mut(&mut agent.messages).push(ChatMessage::user(format!("LADDER_USER_{i}")));
        Arc::make_mut(&mut agent.messages).push(assistant_with_calls(&[&call_id]));
        Arc::make_mut(&mut agent.messages).push(ChatMessage::tool_result(
            &call_id,
            format!(
                "LADDER_TOOL_{i}_START:{}:LADDER_TOOL_{i}_END",
                "x".repeat(1_000)
            ),
        ));
    }
    let expected_tail: Vec<ChatMessage> = Vec::new();

    let report = agent
        .compact(crate::CompactionReason::ContextOverflow, None, &mut |_| {})
        .await
        .expect("the eighth-history request succeeds");

    assert_eq!(report.attempts, 5);
    assert_eq!(report.stage, crate::ShrinkStage::Eighth);
    let bodies = bodies.lock().unwrap();
    assert_eq!(bodies.len(), 5, "one captured request per ladder rung");
    let histories: Vec<&[serde_json::Value]> = bodies
        .iter()
        .map(|body| {
            let messages = body["messages"].as_array().unwrap();
            // Exclude the system prompt and transient compaction trigger.
            &messages[1..messages.len() - 1]
        })
        .collect();
    assert_eq!(
        histories
            .iter()
            .map(|history| history.len())
            .collect::<Vec<_>>(),
        vec![48, 48, 24, 12, 6],
        "Full, Elided, Half, Quarter, Eighth must be attempted in order"
    );
    let has = |history: &[serde_json::Value], marker: &str| {
        history.iter().any(|message| {
            message["content"]
                .as_str()
                .is_some_and(|content| content.contains(marker))
        })
    };
    assert!(has(histories[0], "LADDER_USER_0"));
    assert!(has(histories[0], "LADDER_TOOL_0_END"));
    assert!(!has(histories[0], "tool output elided for compaction"));
    assert!(has(histories[1], "LADDER_USER_0"));
    assert!(!has(histories[1], "LADDER_TOOL_0_END"));
    assert!(has(histories[1], "tool output elided for compaction"));
    for (history, first_retained, first_dropped) in [
        (histories[2], "LADDER_USER_8", "LADDER_USER_7"),
        (histories[3], "LADDER_USER_12", "LADDER_USER_11"),
        (histories[4], "LADDER_USER_14", "LADDER_USER_13"),
    ] {
        assert!(has(history, first_retained), "missing {first_retained}");
        assert!(!has(history, first_dropped), "retained {first_dropped}");
        assert!(has(history, "tool output elided for compaction"));
    }

    assert_eq!(agent.messages.len(), 2 + expected_tail.len());
    assert_eq!(
        agent.messages[1].origin,
        MessageOrigin::Summary(crate::CompactionReason::ContextOverflow)
    );
    for (actual, expected) in agent.messages[2..].iter().zip(&expected_tail) {
        assert_eq!(actual.role, expected.role);
        assert_eq!(actual.content, expected.content);
        assert_eq!(actual.tool_call_id, expected.tool_call_id);
        assert_eq!(
            serde_json::to_value(&actual.tool_calls).unwrap(),
            serde_json::to_value(&expected.tool_calls).unwrap()
        );
    }
    if !expected_tail.is_empty() {
        assert_ne!(agent.messages[2].role, Role::Tool);
    }
}

/// A rejected summary must leave the complete session untouched, including
/// state that is not represented by message text.
#[tokio::test]
async fn failed_summaries_preserve_rich_history_and_non_usage_state() {
    for (label, response, diagnostic) in [
        (
            "empty",
            MockResp::Sse(vec![stop_chunk("empty"), "[DONE]".to_string()]),
            "compaction produced an empty summary",
        ),
        (
            "truncated",
            MockResp::Sse(vec![
                text_chunk("truncated", "A partial summary that must not be installed."),
                length_stop_chunk("truncated"),
                "[DONE]".to_string(),
            ]),
            "the summary was cut off at the output limit (77 tokens)",
        ),
    ] {
        let server = MockServer::start(vec![response]).await;
        let dir = tempfile::tempdir().unwrap();
        let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
        agent.client.set_params(hrdr_llm::RequestParams {
            max_tokens: Some(77),
            ..Default::default()
        });
        agent.auto_compact = false;
        agent.compaction_reserved = 12_345;
        agent.set_context_window(Some(123_456));
        agent.compaction_tail_turns = 3;
        agent.preserve_recent_tokens = 6_789;
        agent.self_compact_failed_at = Some(54_321);
        agent.last_prompt_tokens = Some(111_111);

        let mut rich_user = ChatMessage::user("RICH_USER_CONTENT");
        rich_user.origin = MessageOrigin::Tool;
        rich_user.attachments.push(
            hrdr_llm::media::Attachment::new(
                b"\x89PNG\r\n\x1a\n\0\0\0\0".to_vec(),
                hrdr_llm::media::MediaType::Png,
                "state.png",
            )
            .unwrap(),
        );
        Arc::make_mut(&mut agent.messages).push(rich_user);
        let mut rich_assistant = assistant_with_calls(&["rich-call"]);
        rich_assistant.content = Some("RICH_ASSISTANT_CONTENT".to_string());
        rich_assistant.reasoning_content = Some("private reasoning".to_string());
        rich_assistant.anthropic_thinking_blocks =
            vec![json!({"type": "thinking", "thinking": "native", "signature": "sig"})];
        rich_assistant.responses_reasoning_items =
            vec![json!({"type": "reasoning", "id": "reasoning-item"})];
        rich_assistant.tool_calls.as_mut().unwrap()[0]
            .function
            .parsed_arguments = Some(json!({"parsed": true}));
        Arc::make_mut(&mut agent.messages).push(rich_assistant);
        Arc::make_mut(&mut agent.messages)
            .push(ChatMessage::tool_result("rich-call", "RICH_TOOL_RESULT"));
        for i in 0..8 {
            Arc::make_mut(&mut agent.messages).push(ChatMessage::user(format!("turn {i}")));
            let mut reply = ChatMessage::assistant(format!("reply {i}"));
            if i == 2 {
                reply.origin = MessageOrigin::Nudge;
                reply.name = Some("named-message".to_string());
            }
            Arc::make_mut(&mut agent.messages).push(reply);
        }

        let before_messages = agent.messages.as_ref().clone();
        let before_state = (
            agent.auto_compact,
            agent.compaction_reserved,
            agent.context_window,
            agent.context_window_probed,
            agent.compaction_tail_turns,
            agent.preserve_recent_tokens,
            agent.self_compact_failed_at,
        );
        let err = agent
            .compact(crate::CompactionReason::UserRequested, None, &mut |_| {})
            .await
            .expect_err("an unusable summary must fail compaction");
        assert!(
            err.to_string().contains(diagnostic),
            "{label} summary diagnostic was {err:#}"
        );
        assert_eq!(
            agent.messages.len(),
            before_messages.len(),
            "{label}: no partial summary or rebuilt history may be installed"
        );
        for (index, (actual, expected)) in agent.messages.iter().zip(&before_messages).enumerate() {
            assert_eq!(actual.role, expected.role, "{label}: role at {index}");
            assert_eq!(
                actual.content, expected.content,
                "{label}: content at {index}"
            );
            assert_eq!(
                actual.reasoning_content, expected.reasoning_content,
                "{label}: reasoning at {index}"
            );
            assert_eq!(
                actual.anthropic_thinking_blocks, expected.anthropic_thinking_blocks,
                "{label}: Anthropic blocks at {index}"
            );
            assert_eq!(
                actual.responses_reasoning_items, expected.responses_reasoning_items,
                "{label}: Responses items at {index}"
            );
            assert_eq!(
                actual.attachments, expected.attachments,
                "{label}: attachments at {index}"
            );
            assert_eq!(actual.origin, expected.origin, "{label}: origin at {index}");
            assert_eq!(
                serde_json::to_value(&actual.tool_calls).unwrap(),
                serde_json::to_value(&expected.tool_calls).unwrap(),
                "{label}: tool calls at {index}"
            );
            let actual_parsed = actual.tool_calls.as_ref().map(|calls| {
                calls
                    .iter()
                    .map(|call| call.function.parsed_arguments.clone())
                    .collect::<Vec<_>>()
            });
            let expected_parsed = expected.tool_calls.as_ref().map(|calls| {
                calls
                    .iter()
                    .map(|call| call.function.parsed_arguments.clone())
                    .collect::<Vec<_>>()
            });
            assert_eq!(
                actual_parsed, expected_parsed,
                "{label}: parsed args at {index}"
            );
            assert_eq!(
                actual.tool_call_id, expected.tool_call_id,
                "{label}: tool result id at {index}"
            );
            assert_eq!(actual.name, expected.name, "{label}: name at {index}");
        }
        assert_eq!(
            (
                agent.auto_compact,
                agent.compaction_reserved,
                agent.context_window,
                agent.context_window_probed,
                agent.compaction_tail_turns,
                agent.preserve_recent_tokens,
                agent.self_compact_failed_at,
            ),
            before_state,
            "{label}: failed compaction must preserve non-usage state"
        );
        assert_eq!(
            agent.last_prompt_tokens, None,
            "{label}: compact deliberately consumes the stale prompt reading"
        );
        assert!(
            agent.messages.iter().all(|message| !matches!(
                message.origin,
                MessageOrigin::Summary(crate::CompactionReason::UserRequested)
            )),
            "{label}: no failed summary may enter history"
        );
    }
}

// ── overflow recovery for a single oversized turn (Part A) ────────────

/// REGRESSION: a sub-agent-shaped history — exactly one `role:"user"`
/// message overall, followed by many tool round-trips — used to make
/// `compact()` a silent no-op: `compaction_tail_start` always returns 1
/// here (there is no earlier turn boundary to summarize), and the old
/// code treated `tail_start <= 2` as "nothing to do" unconditionally.
/// Every delegated sub-agent's history has exactly this shape, so
/// context-overflow recovery was dead for all of them. The fix splits
/// *inside* the single turn when there's no earlier one to fall back to
/// — this asserts `compact()` actually shrinks such a history end to
/// end (through the real summarization call, not just the pure
/// `mega_turn_tail_start` helper).
#[tokio::test]
async fn compact_shrinks_a_single_oversized_turn_subagent_shaped_history() {
    let server = MockServer::start(vec![MockResp::Sse(vec![
        text_chunk("s1", "Summary of the tool work so far."),
        stop_chunk("s1"),
        "[DONE]".to_string(),
    ])])
    .await;

    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    // agent.messages starts as [system]. Build the sub-agent shape: one
    // user turn, then many tool round-trips with bulky results — never a
    // second `role:"user"` message.
    Arc::make_mut(&mut agent.messages).push(ChatMessage::user("do the big task"));
    let big = "x".repeat(20_000); // ~5000 tokens each (len/4)
    for i in 0..6 {
        let id = format!("call{i}");
        Arc::make_mut(&mut agent.messages).push(assistant_with_calls(&[&id]));
        Arc::make_mut(&mut agent.messages).push(ChatMessage::tool_result(&id, big.clone()));
    }
    let before = agent.message_count();

    // Confirm this is exactly the previously-broken shape: only one user
    // turn, so `compaction_tail_start` can't find an earlier boundary.
    assert_eq!(
        super::compaction_tail_start(
            agent.messages(),
            super::DEFAULT_TAIL_TURNS,
            super::DEFAULT_PRESERVE_RECENT_TOKENS,
            agent.client.token_target(),
        ),
        1
    );

    let report = agent
        .compact(crate::CompactionReason::UserRequested, None, &mut |_| {})
        .await
        .expect("compacting a single oversized turn must succeed");
    let after = report.after;
    assert_eq!(report.before, before);
    assert!(
        after < before,
        "a single oversized turn must actually shrink, not no-op \
                 (before={before}, after={after})"
    );
    // The system prompt must survive, and the tail (if any) must never
    // start on an orphaned tool result.
    assert_eq!(agent.messages()[0].role, super::Role::System);
    if agent.message_count() > 2 {
        assert_ne!(agent.messages()[2].role, super::Role::Tool);
    }
}

/// A delegated agent's compaction keeps EXACTLY the tail
/// [`super::mega_turn_tail_start`] chose — not merely *a* smaller
/// history.
///
/// Every sub-agent's history is one user turn followed by tool
/// round-trips, so the mega-turn split is the only thing that can
/// choose its tail, and "it shrank" is satisfied by a tail that is one
/// message or the whole turn alike. What matters to the sub-agent that
/// resumes is which messages survived: the boundary the split picked,
/// with nothing before it and nothing after it dropped.
#[tokio::test]
async fn a_delegated_agents_compaction_keeps_exactly_the_intended_tail() {
    let server = MockServer::start(vec![MockResp::Sse(vec![
        text_chunk("s1", "Summary of the tool work so far."),
        stop_chunk("s1"),
        "[DONE]".to_string(),
    ])])
    .await;

    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(AgentConfig {
        delegated: true,
        ..test_cfg(server.base_url(), dir.path())
    })
    .unwrap();
    Arc::make_mut(&mut agent.messages).push(ChatMessage::user("do the big task"));
    let big = "x".repeat(20_000); // ~5000 tokens each (len/4)
    for i in 0..6 {
        let id = format!("call{i}");
        Arc::make_mut(&mut agent.messages).push(assistant_with_calls(&[&id]));
        Arc::make_mut(&mut agent.messages).push(ChatMessage::tool_result(&id, big.clone()));
    }

    // The tail the split picks, computed against the same history the
    // compaction is about to read.
    let tail_start = super::mega_turn_tail_start(
        agent.messages(),
        1,
        agent.preserve_recent_tokens,
        agent.client.token_target(),
    );
    assert!(
        tail_start > 1 && tail_start < agent.messages.len(),
        "precondition: the split found a boundary inside the turn, got {tail_start}"
    );
    let expected: Vec<Option<String>> = agent.messages[tail_start..]
        .iter()
        .map(|m| m.content.clone())
        .collect();

    agent
        .compact(crate::CompactionReason::ContextOverflow, None, &mut |_| {})
        .await
        .expect("compacting a delegated agent's history must succeed");

    // [system, summary, …exactly that tail].
    assert_eq!(agent.messages[0].role, Role::System);
    assert_eq!(
        agent.messages[1].origin,
        crate::MessageOrigin::Summary(crate::CompactionReason::ContextOverflow)
    );
    let kept: Vec<Option<String>> = agent.messages[2..]
        .iter()
        .map(|m| m.content.clone())
        .collect();
    assert_eq!(
        kept, expected,
        "the tail must be the one the split chose, message for message"
    );
    assert_ne!(
        agent.messages[2].role,
        Role::Tool,
        "the tail must not open on a result torn from its call"
    );
}

#[tokio::test]
async fn compact_splits_an_oversized_newest_turn_in_a_multi_turn_session() {
    let server = MockServer::start(vec![MockResp::Sse(vec![
        text_chunk("s1", "Summary of the prior work."),
        stop_chunk("s1"),
        "[DONE]".to_string(),
    ])])
    .await;

    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    Arc::make_mut(&mut agent.messages).push(ChatMessage::user("first turn"));
    Arc::make_mut(&mut agent.messages).push(ChatMessage::assistant("first reply"));
    Arc::make_mut(&mut agent.messages).push(ChatMessage::user("new huge turn"));
    let big = "x".repeat(20_000); // ~5000 tokens each (len/4)
    for i in 0..6 {
        let id = format!("call{i}");
        Arc::make_mut(&mut agent.messages).push(assistant_with_calls(&[&id]));
        Arc::make_mut(&mut agent.messages).push(ChatMessage::tool_result(&id, big.clone()));
    }
    Arc::make_mut(&mut agent.messages).push(ChatMessage::assistant("final answer"));

    let turn_start = super::compaction_tail_start(
        agent.messages(),
        super::DEFAULT_TAIL_TURNS,
        super::DEFAULT_PRESERVE_RECENT_TOKENS,
        agent.client.token_target(),
    );
    assert_eq!(
        turn_start, 3,
        "precondition: newest turn is the initial tail"
    );
    assert!(
        super::estimate_tokens_in_messages(
            &agent.messages()[turn_start..],
            agent.client.token_target()
        ) > super::DEFAULT_PRESERVE_RECENT_TOKENS,
        "precondition: newest turn exceeds the verbatim-tail budget"
    );
    let expected_start = super::mega_turn_tail_start(
        agent.messages(),
        turn_start,
        agent.preserve_recent_tokens,
        agent.client.token_target(),
    );
    assert!(
        expected_start > turn_start,
        "precondition: the oversized newest turn should split"
    );
    let expected: Vec<Option<String>> = agent.messages[expected_start..]
        .iter()
        .map(|m| m.content.clone())
        .collect();

    let report = agent
        .compact(crate::CompactionReason::UserRequested, None, &mut |_| {})
        .await
        .expect("compaction succeeds");

    assert_eq!(agent.messages[0].role, Role::System);
    assert_eq!(
        agent.messages[1].origin,
        crate::MessageOrigin::Summary(crate::CompactionReason::UserRequested)
    );
    let kept: Vec<Option<String>> = agent.messages[2..]
        .iter()
        .map(|m| m.content.clone())
        .collect();
    assert_eq!(
        kept, expected,
        "compaction must keep the message-level suffix"
    );
    if agent.message_count() > 2 {
        assert_ne!(
            agent.messages[2].role,
            Role::Tool,
            "tail must not start on a tool result"
        );
    }
    assert!(
        super::estimate_tokens_in_messages(&agent.messages[2..], agent.client.token_target())
            <= super::DEFAULT_PRESERVE_RECENT_TOKENS,
        "verbatim tail should be bounded after compaction"
    );
    assert!(
        report.context_after < 100_000,
        "context_after stayed huge: {report:?}"
    );
}

/// A delegated agent compacts through the SAME code path as the main
/// agent.
///
/// Context management is the agent's own business, not a feature of
/// whatever is watching it, and the whole sub-agent design rests on a
/// sub-agent being an agent. Nothing structural stops someone adding a
/// `if self.delegated` branch to `compact` — this is what would go red
/// if they did: identical histories through identical responses have to
/// come out identical.
#[tokio::test]
async fn a_delegated_agent_and_a_main_agent_compact_identically() {
    let responses = || {
        vec![MockResp::Sse(vec![
            text_chunk("s1", "A summary."),
            stop_chunk("s1"),
            "[DONE]".to_string(),
        ])]
    };
    let compacted = async |delegated: bool| -> Vec<(Role, Option<String>)> {
        let server = MockServer::start(responses()).await;
        let dir = tempfile::tempdir().unwrap();
        let mut agent = Agent::new(AgentConfig {
            delegated,
            ..test_cfg(server.base_url(), dir.path())
        })
        .unwrap();
        for i in 0..8 {
            Arc::make_mut(&mut agent.messages).push(ChatMessage::user(format!("turn {i}")));
            Arc::make_mut(&mut agent.messages).push(ChatMessage::assistant(format!("reply {i}")));
        }
        agent
            .compact(crate::CompactionReason::ContextFilling, None, &mut |_| {})
            .await
            .expect("compaction succeeds");
        // Everything compaction WROTE — the summary and the tail. The
        // system prompt is excluded because it legitimately differs:
        // a delegated agent is told it is one. What must not differ is
        // what compaction does with the history.
        agent.messages[1..]
            .iter()
            .map(|m| (m.role, m.content.clone()))
            .collect()
    };

    let main = compacted(false).await;
    let sub = compacted(true).await;
    assert!(
        main.len() > 1,
        "precondition: a tail was kept, not just a summary"
    );
    assert_eq!(
        main, sub,
        "a sub-agent must compact exactly as the main agent does"
    );
}

// ── overflow retry fails clearly instead of looping (Part B) ──────────

/// REGRESSION: when compaction cannot shrink the history at all (nothing
/// left to compact — the whole turn already fits the tail budget, so
/// even the Part-A mega-turn split is a no-op), the old code retried the
/// identical request anyway, burning the turn's one overflow-retry
/// allowance on a request that was certain to fail the same way again —
/// surfacing only as a generic "(background task failed: …)" once the
/// caller gave up. The fix detects the no-op (`compact`'s `before ==
/// after`) and fails immediately with an honest, specific error instead.
#[tokio::test]
async fn overflow_retry_fails_clearly_when_compaction_cannot_shrink() {
    // Only ONE response queued: the fix must not issue a second request
    // (no summarization call, no repeated chat_stream call) once it
    // sees compaction couldn't help.
    let server = MockServer::start(vec![MockResp::HttpError(413)]).await;

    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    // A small tool round-trip — comfortably inside the default 8k-token
    // tail budget, so compaction has nothing to gain from splitting it.
    // The server reports overflow anyway (413), simulating a real
    // context window smaller than this — still — modest history, or any
    // other case where nothing is left to shrink.
    Arc::make_mut(&mut agent.messages).push(ChatMessage::user("go"));
    Arc::make_mut(&mut agent.messages).push(assistant_with_calls(&["a"]));
    Arc::make_mut(&mut agent.messages).push(ChatMessage::tool_result("a", "ok"));

    // Opener-less: nothing enqueued — the turn runs on the history already
    // present (an interrupted tool round), which is what overflows.
    let err = agent
        .run(Mailbox::new(), |_| {})
        .await
        .expect_err("must fail, not silently loop on an unshrinkable overflow");
    let msg = err.to_string();
    assert!(
        msg.contains("too large to compact"),
        "expected a clear compaction-exhausted message, got: {msg}"
    );
}

// ── a recorded self-compaction failure is cleared by a later success ──

/// `maybe_self_compact` records the reading at which a summarizer failed
/// so it doesn't retry (and pay for) a broken summarizer every round.
/// Before this fix, only a model switch (`invalidate_context_window`)
/// ever cleared it back — a later successful `compact()` (e.g. a manual
/// `/compact` once the transient issue passed) left proactive compaction
/// silently disabled for the rest of the session. It must clear on
/// success.
#[tokio::test]
async fn a_successful_compact_clears_the_self_compact_failure_record() {
    let server = MockServer::start(vec![MockResp::Sse(vec![
        text_chunk("s1", "Summary of the conversation so far."),
        stop_chunk("s1"),
        "[DONE]".to_string(),
    ])])
    .await;

    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    for i in 0..8 {
        Arc::make_mut(&mut agent.messages).push(ChatMessage::user(format!("turn {i}")));
        Arc::make_mut(&mut agent.messages).push(ChatMessage::assistant(format!("reply {i}")));
    }
    // Simulate an earlier self-compaction failure that was recorded.
    agent.self_compact_failed_at = Some(100_000);

    agent
        .compact(crate::CompactionReason::UserRequested, None, &mut |_| {})
        .await
        .expect("this compaction succeeds");
    assert_eq!(
        agent.self_compact_failed_at, None,
        "a successful compact() must clear the recorded failure"
    );
}
