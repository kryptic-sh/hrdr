use super::*;

/// A successful compaction reports the context that remains — the
/// estimated next-turn prompt (system + summary + tail + tools) — so a
/// frontend can show the real post-compaction gauge. Clearing the gauge
/// to zero claimed the history was empty; keeping the pre-compaction
/// reading claimed it was still full. The report's figure is the only
/// one that is neither.
#[tokio::test]
async fn compacting_reports_the_context_that_remains() {
    let server = MockServer::start(vec![MockResp::Sse(vec![
        text_chunk("s1", "Summary of the conversation so far."),
        stop_chunk("s1"),
        "[DONE]".to_string(),
    ])])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    for i in 0..8 {
        Arc::make_mut(&mut agent.messages)
            .push(ChatMessage::user(format!("turn {i} {}", "x".repeat(400))));
        Arc::make_mut(&mut agent.messages).push(ChatMessage::assistant(format!(
            "reply {i} {}",
            "x".repeat(400)
        )));
    }
    let before = crate::compaction::estimate_tokens_in_messages(
        &agent.messages,
        agent.client.token_target(),
    )
    .saturating_add(crate::compaction::estimate_tokens_in_tools(
        &agent.tools.defs(),
    ));
    // Keep the tail budget out of the way so the pass really shrinks:
    // only the last turn stays verbatim, the other seven summarize.
    agent.compaction_tail_turns = 1;
    agent.preserve_recent_tokens = 0;

    let report = agent
        .compact(crate::CompactionReason::UserRequested, None, &mut |_| {})
        .await
        .expect("the summarizer succeeds");
    assert!(report.shrank());

    // The figure is the post-compaction request — system + summary +
    // tail plus the tools block — not the pre-compaction history.
    let after = crate::compaction::estimate_tokens_in_messages(
        &agent.messages,
        agent.client.token_target(),
    );
    let tools = crate::compaction::estimate_tokens_in_tools(&agent.tools.defs());
    assert_eq!(report.context_after, after.saturating_add(tools));
    assert!(
        report.context_after < before,
        "the summary bought real room: {} → {}",
        before,
        report.context_after
    );
}

/// The gate that decides whether a proactive compaction is worth a model call
/// charges the continuation for the lists it will carry, or a long todo list
/// would make a pass look cheaper than it is.
#[tokio::test]
async fn the_proactive_projection_is_charged_for_the_carried_lists() {
    let dir = tempfile::tempdir().unwrap();
    let agent = agent_with_history_to_compact("http://127.0.0.1:9".to_string(), dir.path());
    let tail_start = agent.messages.len() - 2;
    let bare = agent.projected_prompt_tokens(crate::CompactionReason::ContextFilling, tail_start);
    *agent.todos().lock().unwrap() = (1..=20)
        .map(|id| TodoItem {
            content: format!("open item {id} {}", "y".repeat(200)),
            id,
            status: "pending".to_string(),
            evidence: None,
            waits_on: None,
        })
        .collect();
    let with_lists =
        agent.projected_prompt_tokens(crate::CompactionReason::ContextFilling, tail_start);
    assert!(
        with_lists > bare + 500,
        "twenty 200-char todos are charged: {bare} → {with_lists}"
    );
}

#[tokio::test]
async fn a_drain_time_context_overflow_compacts_once_and_retries() {
    use std::sync::atomic::{
        AtomicUsize,
        Ordering,
    };

    let requests = Arc::new(AtomicUsize::new(0));
    let counter = requests.clone();
    let server = MockServer::start_with_hook(
        vec![
            MockResp::Sse(vec![
                json!({
                    "error": {
                        "code": "context_length_exceeded",
                        "message": "context_length_exceeded"
                    }
                })
                .to_string(),
            ]),
            MockResp::Sse(vec![
                text_chunk("s1", "Summary of the conversation so far."),
                stop_chunk("s1"),
                "[DONE]".to_string(),
            ]),
            MockResp::Sse(vec![
                text_chunk("c1", "Recovered after compaction"),
                stop_chunk("c1"),
                "[DONE]".to_string(),
            ]),
        ],
        move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
        },
    )
    .await;

    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    for i in 0..8 {
        Arc::make_mut(&mut agent.messages).push(ChatMessage::user(format!("turn {i}")));
        Arc::make_mut(&mut agent.messages).push(ChatMessage::assistant(format!("reply {i}")));
    }
    let mut events = Vec::new();
    agent
        .run(Mailbox::new(), |event| events.push(event.into_event()))
        .await
        .expect("drain-time overflow should compact and retry");

    assert_eq!(
        requests.load(Ordering::SeqCst),
        3,
        "one failed stream + one summary + one successful retry"
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(
                event,
                AgentEvent::Notice(message)
                    if message.contains("compacting and retrying")
            ))
            .count(),
        1,
        "at most one automatic compaction per turn: {events:#?}"
    );
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::Text(text) if text.contains("Recovered after compaction")
    )));
}

/// The preflight shrink rung prices image history for the pinned backend. The
/// boundary admits OpenAI's full history but only Anthropic's recent half.
#[tokio::test]
async fn compaction_presizing_uses_the_clients_provider_specific_token_target() {
    fn sized_png(width: u32, height: u32) -> hrdr_llm::media::Attachment {
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        bytes.extend_from_slice(&13u32.to_be_bytes());
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
        hrdr_llm::media::Attachment::new(bytes, hrdr_llm::media::MediaType::Png, "sizing.png")
            .unwrap()
    }

    let image = sized_png(1_024, 1_024);
    let mut history = Vec::new();
    for i in 0..8 {
        let mut user = ChatMessage::user(format!("image-turn-{i}"));
        user.attachments.push(image.clone());
        history.push(user);
        history.push(ChatMessage::assistant(format!("image-reply-{i}")));
    }
    let openai_full =
        crate::compaction::estimate_tokens_in_messages(&history, hrdr_llm::TokenTarget::OpenAi);
    let anthropic_full =
        crate::compaction::estimate_tokens_in_messages(&history, hrdr_llm::TokenTarget::Anthropic);
    let anthropic_half_history = crate::compaction::tail_window(&history, 2);
    let anthropic_half = crate::compaction::estimate_tokens_in_messages(
        &anthropic_half_history,
        hrdr_llm::TokenTarget::Anthropic,
    );
    let history_budget = openai_full.max(anthropic_half);
    assert!(
        history_budget < anthropic_full,
        "the selected boundary must distinguish the providers: OpenAI full {openai_full}, Anthropic half {anthropic_half}, Anthropic full {anthropic_full}"
    );

    for (backend, expected_stage) in [
        (hrdr_llm::Backend::OpenAi, crate::ShrinkStage::Full),
        (hrdr_llm::Backend::Anthropic, crate::ShrinkStage::Half),
    ] {
        let server = MockServer::start(vec![native_summary_response(backend)]).await;
        let dir = tempfile::tempdir().unwrap();
        let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
        agent.client.set_backend_for_test(backend);
        agent.client.set_params(hrdr_llm::RequestParams {
            max_tokens: Some(1_024),
            ..Default::default()
        });
        agent.compaction_tail_turns = 1;
        agent.preserve_recent_tokens = 0;
        Arc::make_mut(&mut agent.messages).extend(history.clone());
        let target = agent.client.token_target();
        let fixed = crate::compaction::estimate_tokens_in_messages(&agent.messages[..1], target)
            .saturating_add(crate::compaction::estimate_tokens_in_tools(
                &agent.tools.defs(),
            ))
            .saturating_add(crate::compaction::estimate_tokens_in_messages(
                std::slice::from_ref(&ChatMessage::user(crate::compaction::COMPACT_TRIGGER)),
                target,
            ));
        agent.set_context_window(Some(
            fixed
                .saturating_add(1_024)
                .saturating_add(8_192)
                .saturating_add(history_budget),
        ));

        let report = agent
            .compact(crate::CompactionReason::UserRequested, None, &mut |_| {})
            .await
            .unwrap_or_else(|error| panic!("{backend:?} compaction failed: {error:#}"));
        assert_eq!(report.stage, expected_stage, "{backend:?} token pricing");
        assert_eq!(report.attempts, 1);
    }
}

/// Long optional instructions are part of the fixed compaction request, so they
/// can make a full-history request nonviable before anything is uploaded.
#[tokio::test]
async fn compaction_presizing_charges_the_complete_trigger_before_the_first_request() {
    let bodies = Arc::new(std::sync::Mutex::new(Vec::new()));
    let captured = bodies.clone();
    let server = MockServer::start_with_body_hook(
        vec![MockResp::Sse(vec![
            text_chunk("s1", "A summary."),
            stop_chunk("s1"),
            "[DONE]".to_string(),
        ])],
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
        max_tokens: Some(1_024),
        ..Default::default()
    });
    for i in 0..12 {
        Arc::make_mut(&mut agent.messages)
            .push(ChatMessage::user(format!("turn-{i} {}", "u".repeat(5_000))));
        Arc::make_mut(&mut agent.messages).push(ChatMessage::assistant(format!(
            "reply-{i} {}",
            "a".repeat(5_000)
        )));
    }
    let target = agent.client.token_target();
    let full_tokens = crate::compaction::estimate_tokens_in_messages(&agent.messages[1..], target);
    let fixed_without_trigger =
        crate::compaction::estimate_tokens_in_messages(&agent.messages[..1], target)
            .saturating_add(crate::compaction::estimate_tokens_in_tools(
                &agent.tools.defs(),
            ));
    // Without charging the trigger, this window fits Full exactly after the
    // output allowance and fixed estimator slack. The long extra instructions
    // make Full and Elided nonviable while Half still fits.
    agent.set_context_window(Some(
        fixed_without_trigger
            .saturating_add(1_024)
            .saturating_add(8_192)
            .saturating_add(full_tokens),
    ));
    let instructions = "focus".repeat(6_667);

    let report = agent
        .compact(
            crate::CompactionReason::UserRequested,
            Some(&instructions),
            &mut |_| {},
        )
        .await
        .expect("the first viable request succeeds");

    assert_eq!(report.attempts, 1, "no avoidable overflow attempt was sent");
    assert_eq!(report.stage, crate::ShrinkStage::Half);
    let bodies = bodies.lock().unwrap();
    assert_eq!(bodies.len(), 1);
    let messages = bodies[0]["messages"].as_array().unwrap();
    assert!(
        !messages.iter().any(|message| message["content"]
            .as_str()
            .is_some_and(|content| content.contains("turn-0 "))),
        "the first request must already use the half-history stage: {}",
        bodies[0]
    );
    assert!(
        messages.iter().any(|message| message["content"]
            .as_str()
            .is_some_and(|content| content.contains("turn-6 "))),
        "the viable half-history tail must be retained: {}",
        bodies[0]
    );
}

/// Proactive compaction is a no-op when its conservative replacement estimate
/// cannot buy the retry-growth headroom; no summarizer request is spent.
#[tokio::test]
async fn proactive_compaction_skips_a_no_benefit_large_tail() {
    use std::sync::atomic::{
        AtomicUsize,
        Ordering,
    };

    let requests = Arc::new(AtomicUsize::new(0));
    let seen = requests.clone();
    let server = MockServer::start_with_hook(
        vec![MockResp::Sse(vec![
            text_chunk("s1", "must not be requested"),
            stop_chunk("s1"),
            "[DONE]".to_string(),
        ])],
        move |_| {
            seen.fetch_add(1, Ordering::SeqCst);
        },
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    let window = 16_000;
    agent.set_context_window(Some(window));
    agent.client.set_params(hrdr_llm::RequestParams {
        max_tokens: Some(8_000),
        ..Default::default()
    });
    agent.compaction_tail_turns = 7;
    agent.preserve_recent_tokens = u32::MAX;
    agent.last_prompt_tokens = Some(window);
    for i in 0..8 {
        Arc::make_mut(&mut agent.messages).push(ChatMessage::user(format!("turn {i}")));
        Arc::make_mut(&mut agent.messages).push(ChatMessage::assistant(format!("reply {i}")));
    }
    assert!(crate::compaction::should_auto_compact(
        agent.last_prompt_tokens,
        &crate::CompactionPolicy {
            enabled: true,
            size: None,
            window: agent.context_window,
            reserved: agent.compaction_reserved,
            floor: crate::auto_compact_floor(agent.preserve_recent_tokens),
        },
    ));
    let before: Vec<(Role, Option<String>)> = agent
        .messages
        .iter()
        .map(|message| (message.role, message.content.clone()))
        .collect();

    let report = agent
        .compact(crate::CompactionReason::ContextFilling, None, &mut |_| {})
        .await
        .expect("a no-benefit proactive pass is a clean no-op");

    assert!(!report.shrank());
    assert_eq!(requests.load(Ordering::SeqCst), 0);
    let after: Vec<(Role, Option<String>)> = agent
        .messages
        .iter()
        .map(|message| (message.role, message.content.clone()))
        .collect();
    assert_eq!(after, before, "a no-op must preserve the original history");
}

/// A proactive pass with substantial old history still summarizes, while the
/// no-benefit gate never suppresses manual or overflow recovery attempts.
#[tokio::test]
async fn compaction_no_benefit_gate_is_proactive_only() {
    for reason in [
        crate::CompactionReason::ContextFilling,
        crate::CompactionReason::UserRequested,
        crate::CompactionReason::ContextOverflow,
    ] {
        let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = requests.clone();
        let server = MockServer::start_with_hook(
            vec![MockResp::Sse(vec![
                text_chunk("s1", "A summary."),
                stop_chunk("s1"),
                "[DONE]".to_string(),
            ])],
            move |_| {
                seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            },
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
        agent.set_context_window(Some(30_000));
        agent.client.set_params(hrdr_llm::RequestParams {
            max_tokens: Some(1_024),
            ..Default::default()
        });
        agent.compaction_tail_turns = 1;
        agent.preserve_recent_tokens = 0;
        for i in 0..8 {
            Arc::make_mut(&mut agent.messages)
                .push(ChatMessage::user(format!("turn {i} {}", "x".repeat(8_000))));
            Arc::make_mut(&mut agent.messages).push(ChatMessage::assistant(format!(
                "reply {i} {}",
                "y".repeat(8_000)
            )));
        }

        let report = agent
            .compact(reason, None, &mut |_| {})
            .await
            .expect("meaningful reclaim must still compact");
        assert!(report.shrank(), "{reason:?} must not be suppressed");
        assert_eq!(
            requests.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "{reason:?} must issue one summarizer request"
        );
    }

    for reason in [
        crate::CompactionReason::UserRequested,
        crate::CompactionReason::ContextOverflow,
    ] {
        let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = requests.clone();
        let server = MockServer::start_with_hook(
            vec![MockResp::Sse(vec![
                text_chunk("s1", "A summary."),
                stop_chunk("s1"),
                "[DONE]".to_string(),
            ])],
            move |_| {
                seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            },
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
        agent.set_context_window(Some(16_000));
        agent.client.set_params(hrdr_llm::RequestParams {
            max_tokens: Some(8_000),
            ..Default::default()
        });
        agent.compaction_tail_turns = 7;
        agent.preserve_recent_tokens = u32::MAX;
        for i in 0..8 {
            Arc::make_mut(&mut agent.messages).push(ChatMessage::user(format!("turn {i}")));
            Arc::make_mut(&mut agent.messages).push(ChatMessage::assistant(format!("reply {i}")));
        }

        agent
            .compact(reason, None, &mut |_| {})
            .await
            .expect("explicit compaction reasons must attempt the model request");
        assert_eq!(
            requests.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "{reason:?} must bypass the proactive-only gate"
        );
    }
}

/// The idle cache-expiry trigger compacts once while the prompt cache is warm
/// and the context is large enough, and never twice for the same request. A
/// provider with no exposed TTL never fires (the unit test covers that boundary;
/// here the TTL is pinned because the mock endpoint is OpenAI-shaped).
#[tokio::test]
async fn cache_expiry_compaction_fires_once_inside_the_window() {
    use std::sync::atomic::AtomicUsize;
    use std::time::{
        Duration,
        Instant,
    };

    let requests = Arc::new(AtomicUsize::new(0));
    let counter = requests.clone();
    let server = MockServer::start_with_hook(
        vec![MockResp::Sse(vec![
            text_chunk("s1", "Summary of the conversation so far."),
            stop_chunk("s1"),
            "[DONE]".to_string(),
        ])],
        move |_| {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        },
    )
    .await;

    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    let big = "x".repeat(120_000);
    for i in 0..3 {
        Arc::make_mut(&mut agent.messages).push(ChatMessage::user(format!("{big} turn {i}")));
        Arc::make_mut(&mut agent.messages).push(ChatMessage::assistant(format!("reply {i}")));
    }
    agent.context_window = Some(100_000);
    agent.context_window_probed = true;
    let last_request = Instant::now() - Duration::from_secs(250);
    agent.set_cache_expiry_for_test(Some(Duration::from_secs(300)), Some(last_request), None);
    assert!(
        agent.cache_expiry_compaction_due(),
        "50s of a 5-minute window remain with a large context"
    );

    let mut notices = Vec::new();
    let report = agent
        .maybe_compact_expiring_cache(&mut |event| {
            if let crate::AgentEvent::Notice(notice) = event {
                notices.push(notice);
            }
        })
        .await;
    assert!(report.is_some(), "it compacts inside the window");
    assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(
        notices[0].contains("prompt cache about to expire"),
        "{notices:?}"
    );

    // No new request has replaced the warm prefix: the same window is done.
    agent.set_cache_expiry_for_test(
        Some(Duration::from_secs(300)),
        Some(last_request),
        Some(last_request),
    );
    assert!(!agent.cache_expiry_compaction_due());
    assert!(
        agent
            .maybe_compact_expiring_cache(&mut |_| {})
            .await
            .is_none()
    );
    assert_eq!(
        requests.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the same cache window is summarized once"
    );
}

/// REGRESSION: a failed proactive compaction used to disable proactive
/// compaction for the whole session, and only a *successful* `compact`
/// could re-enable it — which nothing would call, because the caller that
/// would have was the one just disabled. The suppression is now measured
/// against the reading the failure happened at, so growth re-probes it.
///
/// Drives `maybe_self_compact` directly (rather than a whole turn) so the
/// prompt-token readings either side of the growth threshold are exact.
#[tokio::test]
async fn a_failed_self_compaction_is_re_probed_once_the_context_grows() {
    let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = requests.clone();
    let server = MockServer::start_with_hook(
        vec![
            // The first attempt fails for a reason retrying won't fix.
            MockResp::HttpError(401),
            // The re-probe after enough growth succeeds.
            MockResp::Sse(vec![
                text_chunk("s1", "Summary of the conversation so far."),
                stop_chunk("s1"),
                "[DONE]".to_string(),
            ]),
        ],
        move |_| {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        },
    )
    .await;

    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    for i in 0..8 {
        Arc::make_mut(&mut agent.messages).push(ChatMessage::user(format!("turn {i}")));
        Arc::make_mut(&mut agent.messages).push(ChatMessage::assistant(format!("reply {i}")));
    }
    // A window with a trigger well below it, so every reading below is
    // over the trigger and only the growth rule decides.
    let window = 100_000;
    agent.context_window = Some(window);
    agent.context_window_probed = true;
    agent.compaction_reserved = 1_000;
    let growth = window / 16;
    let failed_at = window - 500;

    let tool_tokens = crate::compaction::estimate_tokens_in_tools(&agent.tools.defs());

    agent.last_prompt_tokens = Some(failed_at);
    agent.maybe_self_compact(tool_tokens, &mut |_| {}).await;
    assert_eq!(
        requests.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the first attempt is made"
    );
    assert_eq!(
        agent.self_compact_failed_at,
        Some(failed_at),
        "the failure is recorded against the reading it happened at"
    );

    // Still inside the growth window: no request, and no notice.
    agent.last_prompt_tokens = Some(failed_at + growth - 1);
    agent.maybe_self_compact(tool_tokens, &mut |_| {}).await;
    assert_eq!(
        requests.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "a failing summarizer is not re-tried every round"
    );

    // Grown past it: re-probed, and this time it works.
    agent.last_prompt_tokens = Some(failed_at + growth);
    agent.maybe_self_compact(tool_tokens, &mut |_| {}).await;
    assert_eq!(
        requests.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "growth earns another attempt — the old latch allowed none"
    );
    assert_eq!(
        agent.self_compact_failed_at, None,
        "and the success clears the record"
    );
}

/// The default share compacts an agent that configured no `auto_compact_size`,
/// and reports it the way a turn with nothing set always has: the summary's own
/// notice, never "auto_compact_size = 70% …" — a setting the user never made,
/// whose threshold on a small window is not even the one compaction fired at.
#[tokio::test]
async fn the_default_share_compacts_without_naming_a_setting() {
    let server = MockServer::start(vec![
        MockResp::Sse(vec![
            text_chunk("s1", "Summary of the conversation so far."),
            stop_chunk("s1"),
            "[DONE]".to_string(),
        ]),
        MockResp::Sse(vec![
            text_chunk("s2", "Summary of the conversation so far."),
            stop_chunk("s2"),
            "[DONE]".to_string(),
        ]),
    ])
    .await;

    // One window below the default share's minimum and one at it: the notice
    // must not name a setting in either.
    for window in [128_000, 200_000] {
        let dir = tempfile::tempdir().unwrap();
        let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
        assert_eq!(agent.auto_compact_size, None, "nothing is configured");
        agent.client.set_params(hrdr_llm::RequestParams {
            max_tokens: Some(1_024),
            ..Default::default()
        });
        agent.context_window = Some(window);
        agent.context_window_probed = true;
        agent.compaction_tail_turns = 1;
        agent.preserve_recent_tokens = 0;
        for i in 0..8 {
            Arc::make_mut(&mut agent.messages)
                .push(ChatMessage::user(format!("turn {i} {}", "x".repeat(8_000))));
            Arc::make_mut(&mut agent.messages).push(ChatMessage::assistant(format!(
                "reply {i} {}",
                "y".repeat(8_000)
            )));
        }
        let fire_at = crate::CompactionPolicy {
            enabled: true,
            size: agent.auto_compact_size,
            window: agent.context_window,
            reserved: agent.compaction_reserved,
            floor: crate::auto_compact_floor(agent.preserve_recent_tokens),
        }
        .fire_at()
        .expect("the default resolves against the window");
        agent.last_prompt_tokens = Some(fire_at);

        let tool_tokens = crate::compaction::estimate_tokens_in_tools(&agent.tools.defs());
        let mut notices = Vec::new();
        agent
            .maybe_self_compact(tool_tokens, &mut |event| {
                if let AgentEvent::Notice(notice) = event {
                    notices.push(notice);
                }
            })
            .await;

        assert_eq!(
            notices.len(),
            1,
            "window {window}: one summary notice: {notices:?}"
        );
        assert!(
            notices[0].starts_with("context was filling up"),
            "window {window}: the summary's own notice: {notices:?}"
        );
        assert!(
            !notices
                .iter()
                .any(|notice| notice.contains("auto_compact_size")),
            "window {window}: the user configured nothing to be told about: {notices:?}"
        );
    }
}

async fn assert_proactive_compaction_precedes_request(last_prompt_tokens: Option<u32>) {
    let bodies = Arc::new(std::sync::Mutex::new(Vec::new()));
    let captured = bodies.clone();
    let server = MockServer::start_with_body_hook(
        vec![
            MockResp::Sse(vec![
                text_chunk("s1", "Summary of the conversation so far."),
                stop_chunk("s1"),
                "[DONE]".to_string(),
            ]),
            MockResp::Sse(vec![
                text_chunk("c1", "Continued after proactive compaction."),
                stop_chunk("c1"),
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
        max_tokens: Some(1_024),
        ..Default::default()
    });
    agent.context_window = Some(30_000);
    agent.context_window_probed = true;
    agent.compaction_reserved = 1_000;
    agent.compaction_tail_turns = 1;
    agent.preserve_recent_tokens = 0;
    agent.last_prompt_tokens = last_prompt_tokens;
    // This history landed after the previous server reading, or was restored
    // with the session. It alone is large enough to cross the next-request
    // trigger and has enough old turns for compaction to shrink it.
    for i in 0..8 {
        Arc::make_mut(&mut agent.messages)
            .push(ChatMessage::user(format!("turn {i} {}", "x".repeat(8_000))));
        Arc::make_mut(&mut agent.messages).push(ChatMessage::assistant(format!(
            "reply {i} {}",
            "y".repeat(8_000)
        )));
    }

    agent
        .run(Mailbox::new(), |_| {})
        .await
        .expect("proactive compaction and the ordinary request succeed");

    let bodies = bodies.lock().unwrap();
    assert_eq!(
        bodies.len(),
        2,
        "one proactive summary must precede one ordinary request: {bodies:#?}"
    );
    let first_messages = bodies[0]["messages"].as_array().unwrap();
    assert!(
        first_messages
            .last()
            .is_some_and(|message| message["role"] == "user"
                && message["content"]
                    .as_str()
                    .is_some_and(|content| content.contains("Summarize the conversation so far"))),
        "the first request must be the proactive summary call: {}",
        bodies[0]
    );
    let second_messages = bodies[1]["messages"].as_array().unwrap();
    assert!(
        second_messages.iter().any(|message| {
            message["content"]
                .as_str()
                .is_some_and(|content| content.contains("Summary of the conversation so far."))
        }),
        "the ordinary request must use the summary returned by request one: {}",
        bodies[1]
    );
    assert!(
        !second_messages.iter().any(|message| message["content"]
            .as_str()
            .is_some_and(|content| content.contains("Summarize the conversation so far"))),
        "the transient compaction instruction must not enter ordinary history: {}",
        bodies[1]
    );
}

/// A server reading below the trigger describes only its preceding request.
/// Large history appended afterwards must trigger compaction before the next
/// ordinary model request, without waiting for that request to overflow.
#[tokio::test]
async fn newly_appended_history_drives_proactive_compaction() {
    assert_proactive_compaction_precedes_request(Some(10_000)).await;
}

/// Resumed messages have no server usage reading in a fresh `Agent`, but they
/// still form the first post-resume request and must be eligible for proactive
/// compaction before it is sent.
#[tokio::test]
async fn restored_history_drives_first_request_proactive_compaction() {
    assert_proactive_compaction_precedes_request(None).await;
}

/// A tool whose result alone pushes the next round's prompt past a configured
/// `auto_compact_size` — the growth a round boundary has to notice.
struct GrowTool;

#[async_trait::async_trait]
impl hrdr_tools::Tool for GrowTool {
    fn name(&self) -> &'static str {
        "grow"
    }
    fn description(&self) -> &'static str {
        "returns a large body"
    }
    fn parameters(&self) -> serde_json::Value {
        json!({"type": "object", "properties": {}})
    }
    fn read_only(&self) -> bool {
        true
    }
    async fn execute(
        &self,
        _args: serde_json::Value,
        _ctx: &hrdr_tools::ToolContext,
    ) -> anyhow::Result<String> {
        Ok("z".repeat(500_000))
    }
}

/// A configured `auto_compact_size` is judged at the round boundary: the round
/// that is still under it sends an ordinary request, and only the round that
/// has grown past it summarises first. Three requests therefore say the whole
/// story — ordinary, summarizer, tail carrying the summary.
#[tokio::test]
async fn a_configured_size_compacts_at_the_round_boundary_not_before_it() {
    let bodies = Arc::new(std::sync::Mutex::new(Vec::new()));
    let captured = bodies.clone();
    let server = MockServer::start_with_body_hook(
        vec![
            // Round 1: an ordinary request, answered with the growing tool.
            MockResp::Sse(vec![
                tool_start_chunk("c1", "call_grow", "grow"),
                tool_args_chunk("c1", "{}"),
                tool_calls_stop_chunk("c1"),
                "[DONE]".to_string(),
            ]),
            // Round 2: the proactive summarizer.
            MockResp::Sse(vec![
                text_chunk("c2", "Summary of the conversation so far."),
                stop_chunk("c2"),
                "[DONE]".to_string(),
            ]),
            // Round 3: the ordinary tail, carrying the summary.
            MockResp::Sse(vec![
                text_chunk("c3", "Continued after the configured compaction."),
                stop_chunk("c3"),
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
    agent.tools.register(Arc::new(GrowTool));
    agent.context_window = Some(200_000);
    agent.context_window_probed = true;
    agent.compaction_tail_turns = 0;
    agent.preserve_recent_tokens = 0;
    agent.set_auto_compact_size(Some(crate::AutoCompactSize::Tokens(100_000)));
    // The round about to start is just under the configured size.
    agent.last_prompt_tokens = Some(99_999);

    let mut notices = Vec::new();
    agent
        .run_input("go", |ev| {
            if let AgentEvent::Notice(notice) = ev.into_event() {
                notices.push(notice);
            }
        })
        .await
        .expect("the ordinary round, the summary and the tail all succeed");

    let bodies = bodies.lock().unwrap();
    assert_eq!(
        bodies.len(),
        3,
        "one ordinary request, one summarizer, one tail: {bodies:#?}"
    );

    let first = bodies[0]["messages"].as_array().unwrap();
    assert!(
        !first.iter().any(|message| message["content"]
            .as_str()
            .is_some_and(|content| content.contains("Summarize the conversation so far"))),
        "the first request is ordinary — the configured size was not reached yet: {}",
        bodies[0]
    );

    let second = bodies[1]["messages"].as_array().unwrap();
    assert!(
        second
            .last()
            .is_some_and(|message| message["role"] == "user"
                && message["content"]
                    .as_str()
                    .is_some_and(|content| content.contains("Summarize the conversation so far"))),
        "the second request is the proactive summarizer: {}",
        bodies[1]
    );

    let third = bodies[2]["messages"].as_array().unwrap();
    assert!(
        third.iter().any(|message| message["content"]
            .as_str()
            .is_some_and(|content| content.contains("Summary of the conversation so far."))),
        "the tail carries the summary returned by the summarizer: {}",
        bodies[2]
    );
    assert!(
        !third.iter().any(|message| message["content"]
            .as_str()
            .is_some_and(|content| content.contains("Summarize the conversation so far"))),
        "the transient compaction instruction must not enter ordinary history: {}",
        bodies[2]
    );

    assert!(
        notices.iter().any(
            |notice| notice.starts_with("auto_compact_size = 100000 reached (100000 tokens)\n")
        ),
        "the fired notice names the configured size and threshold: {notices:?}"
    );
}

/// A size above the model's context-full trigger is clamped to it, and the one
/// explanation is reported once per window — a model switch that changes the
/// window reports again.
#[tokio::test]
async fn a_clamped_size_reports_one_notice_per_window() {
    let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = requests.clone();
    let server = MockServer::start_with_hook(Vec::new(), move |_| {
        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    })
    .await;

    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    agent.set_auto_compact_size(Some(crate::AutoCompactSize::Tokens(1_000_000)));
    agent.context_window = Some(200_000);
    agent.context_window_probed = true;
    agent.preserve_recent_tokens = 0;
    // Below the clamped threshold (200_000 − 16_384), so nothing fires.
    agent.last_prompt_tokens = Some(100_000);

    let mut notices = Vec::new();
    agent
        .maybe_self_compact(0, &mut |event| {
            if let AgentEvent::Notice(notice) = event {
                notices.push(notice);
            }
        })
        .await;
    agent
        .maybe_self_compact(0, &mut |event| {
            if let AgentEvent::Notice(notice) = event {
                notices.push(notice);
            }
        })
        .await;
    assert_eq!(
        notices.len(),
        1,
        "the same window reports once, not every round: {notices:?}"
    );
    assert!(
        notices[0].contains("compacting at 183616 of 200000 tokens instead"),
        "{}",
        notices[0]
    );

    // A different window gives a different clamp, so it is worth saying again.
    agent.context_window = Some(100_000);
    agent.last_prompt_tokens = Some(50_000);
    agent
        .maybe_self_compact(0, &mut |event| {
            if let AgentEvent::Notice(notice) = event {
                notices.push(notice);
            }
        })
        .await;
    assert_eq!(notices.len(), 2, "{notices:?}");
    assert!(
        notices[1].contains("compacting at 83616 of 100000 tokens instead"),
        "{}",
        notices[1]
    );

    assert_eq!(
        requests.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "a clamped size still exempts the rounds below the clamp"
    );
}

/// A share that resolves below the floor is ignored — one notice, never repeated —
/// and compaction falls back to the context-full trigger, exactly as the notice
/// says. Disabling proactive compaction instead would lose the safety net.
#[tokio::test]
async fn a_share_below_the_floor_falls_back_to_the_context_full_trigger() {
    let bodies = Arc::new(std::sync::Mutex::new(Vec::new()));
    let captured = bodies.clone();
    let server = MockServer::start_with_body_hook(
        vec![
            MockResp::Sse(vec![
                tool_start_chunk("c1", "call_grow", "grow"),
                tool_args_chunk("c1", "{}"),
                tool_calls_stop_chunk("c1"),
                "[DONE]".to_string(),
            ]),
            MockResp::Sse(vec![
                text_chunk("c2", "Summary of the conversation so far."),
                stop_chunk("c2"),
                "[DONE]".to_string(),
            ]),
            MockResp::Sse(vec![
                text_chunk("c3", "Continued after the fallback compaction."),
                stop_chunk("c3"),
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
    agent.tools.register(Arc::new(GrowTool));
    agent.context_window = Some(64_000);
    agent.context_window_probed = true;
    agent.compaction_tail_turns = 0;
    agent.preserve_recent_tokens = 0;
    agent.set_auto_compact_size(Some(crate::AutoCompactSize::Percent(1)));
    // Precondition: 1% of this window is far below the floor, and the usage the
    // round starts at is below the trigger the fallback would use.
    let trigger = crate::compaction::compaction_trigger(64_000, agent.compaction_reserved);
    assert!(
        trigger > 16_384,
        "the fallback trigger is above the floor: {trigger}"
    );
    agent.last_prompt_tokens = Some(trigger - 1);

    let mut notices = Vec::new();
    agent
        .run_input("go", |ev| {
            if let AgentEvent::Notice(notice) = ev.into_event() {
                notices.push(notice);
            }
        })
        .await
        .expect("the ordinary round, the fallback summary and the tail all succeed");

    let floor_notices = notices
        .iter()
        .filter(|notice| notice.contains("below the 16384-token minimum"))
        .count();
    assert_eq!(floor_notices, 1, "one notice, never repeated: {notices:?}");

    let bodies = bodies.lock().unwrap();
    assert_eq!(
        bodies.len(),
        3,
        "one ordinary request, one summarizer, one tail: {bodies:#?}"
    );
    let second = bodies[1]["messages"].as_array().unwrap();
    assert!(
        second
            .last()
            .is_some_and(|message| message["role"] == "user"
                && message["content"]
                    .as_str()
                    .is_some_and(|content| content.contains("Summarize the conversation so far"))),
        "the second request is the summarizer the fallback trigger called for: {}",
        bodies[1]
    );
}

/// An unusable size is reported even when the window is unknown, once per
/// decision — a new window is a new answer and reports again.
#[tokio::test]
async fn an_unusable_size_is_reported_once_per_decision() {
    let server = MockServer::start(Vec::new()).await;
    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    agent.context_window = None;
    agent.context_window_probed = true;
    agent.preserve_recent_tokens = 0;
    agent.set_auto_compact_size(Some(crate::AutoCompactSize::Tokens(1_000)));
    agent.last_prompt_tokens = Some(2_000);

    let mut notices = Vec::new();
    agent
        .maybe_self_compact(0, &mut |event| {
            if let AgentEvent::Notice(notice) = event {
                notices.push(notice);
            }
        })
        .await;
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(
        notices[0].contains("below the 16384-token minimum"),
        "{notices:?}"
    );
    assert!(
        notices[0].ends_with("once the window is known"),
        "with no window there is no trigger to fall back to yet: {notices:?}"
    );

    // Same decision: nothing new to say.
    agent
        .maybe_self_compact(0, &mut |event| {
            if let AgentEvent::Notice(notice) = event {
                notices.push(notice);
            }
        })
        .await;
    assert_eq!(notices.len(), 1, "{notices:?}");

    // A known window is a different decision, even though the size is still
    // below the floor: report it once more.
    agent.context_window = Some(64_000);
    agent
        .maybe_self_compact(0, &mut |event| {
            if let AgentEvent::Notice(notice) = event {
                notices.push(notice);
            }
        })
        .await;
    assert_eq!(notices.len(), 2, "{notices:?}");
    assert!(
        !notices[1].contains("once the window is known"),
        "the trigger is in force now, so the notice says so plainly: {notices:?}"
    );
}

/// The notice latch is the whole decision: re-setting the same size says
/// nothing new, a different size does, and so does a different reserve or
/// floor — the clamp's target moved even though the window did not.
#[tokio::test]
async fn a_repeated_setting_is_silent_but_a_changed_decision_reports() {
    let server = MockServer::start(Vec::new()).await;
    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    agent.context_window = Some(200_000);
    agent.context_window_probed = true;
    agent.preserve_recent_tokens = 0;
    agent.set_auto_compact_size(Some(crate::AutoCompactSize::Tokens(1_000_000)));
    agent.last_prompt_tokens = Some(1_000);

    let mut notices = Vec::new();
    agent
        .maybe_self_compact(0, &mut |event| {
            if let AgentEvent::Notice(notice) = event {
                notices.push(notice);
            }
        })
        .await;
    assert_eq!(notices.len(), 1, "{notices:?}");

    // The same value arriving again (a config reload of an unrelated key).
    agent.set_auto_compact_size(Some(crate::AutoCompactSize::Tokens(1_000_000)));
    agent
        .maybe_self_compact(0, &mut |event| {
            if let AgentEvent::Notice(notice) = event {
                notices.push(notice);
            }
        })
        .await;
    assert_eq!(
        notices.len(),
        1,
        "an unchanged setting says nothing new: {notices:?}"
    );

    // A different reserve moves the clamp point.
    agent.set_compaction_reserved(32_768);
    agent
        .maybe_self_compact(0, &mut |event| {
            if let AgentEvent::Notice(notice) = event {
                notices.push(notice);
            }
        })
        .await;
    assert_eq!(notices.len(), 2, "the clamp point moved: {notices:?}");

    // A different floor is part of the decision too.
    agent.preserve_recent_tokens = 32_768;
    agent
        .maybe_self_compact(0, &mut |event| {
            if let AgentEvent::Notice(notice) = event {
                notices.push(notice);
            }
        })
        .await;
    assert_eq!(notices.len(), 3, "the floor moved: {notices:?}");

    // A different size re-judges from scratch.
    agent.set_auto_compact_size(Some(crate::AutoCompactSize::Tokens(500_000)));
    agent
        .maybe_self_compact(0, &mut |event| {
            if let AgentEvent::Notice(notice) = event {
                notices.push(notice);
            }
        })
        .await;
    assert_eq!(
        notices.len(),
        4,
        "a new size is a new decision: {notices:?}"
    );
}

/// The pre-compaction memory reminder's exact wording, pinned here the way the
/// goal-reminder tests pin theirs: a hard deadline worded as the harness.
const PRE_COMPACTION_NUDGE: &str = "[Harness: this conversation is about to be \
compacted, which summarizes this history away. This reply: call `memory_write` \
before any other tool call to save anything durable you learned — user \
preferences, corrections, decisions, gotchas — and nothing the repo, git \
history or AGENTS.md already records. If there is nothing to save, reply with \
no tool call. Compaction runs on the next round once you have answered, and \
regardless after a few reminders.]";

/// The history a filling-context test starts from: eight full turns that alone
/// cross a 30k window's trigger, with the tail budget out of the way so a
/// compaction really shrinks.
fn fill_history_over_the_trigger(agent: &mut Agent) {
    agent.client.set_params(hrdr_llm::RequestParams {
        max_tokens: Some(1_024),
        ..Default::default()
    });
    agent.context_window = Some(30_000);
    agent.context_window_probed = true;
    agent.compaction_reserved = 1_000;
    agent.compaction_tail_turns = 1;
    agent.preserve_recent_tokens = 0;
    for i in 0..8 {
        Arc::make_mut(&mut agent.messages)
            .push(ChatMessage::user(format!("turn {i} {}", "x".repeat(8_000))));
        Arc::make_mut(&mut agent.messages).push(ChatMessage::assistant(format!(
            "reply {i} {}",
            "y".repeat(8_000)
        )));
    }
}

fn nudge_messages(agent: &Agent) -> Vec<&ChatMessage> {
    agent
        .messages()
        .iter()
        .filter(|message| message.origin == MessageOrigin::Nudge)
        .collect()
}

fn nudge_texts(agent: &Agent) -> Vec<&str> {
    nudge_messages(agent)
        .into_iter()
        .filter_map(|message| message.content.as_deref().map(crate::strip_user_timestamp))
        .collect()
}

/// The model answers the nudge with a plain reply — nothing to save, no tool
/// call — the way the turn loop records a model's reply.
fn answer_the_nudge(agent: &mut Agent) {
    Arc::make_mut(&mut agent.messages).push(ChatMessage::assistant("Nothing to save."));
}

/// The model ignores the nudge and calls an ordinary tool instead: a reply
/// carrying a tool call, which is not an answer to the nudge.
fn ignore_the_nudge_with_a_tool_call(agent: &mut Agent) {
    Arc::make_mut(&mut agent.messages).push(assistant_with_calls(&["call_1"]));
}

/// Before an automatic compaction the model gets the hard-deadline nudge: the
/// ordinary request carries a `MessageOrigin::Nudge` message with the exact
/// pre-compaction text, the model answers it with a `memory_write` call, and
/// the summarizer runs on the next round — with the nudge dropped from both
/// the summary input and the rebuilt history.
#[tokio::test]
async fn a_filling_context_nudges_the_model_to_save_memories_before_compacting() {
    let bodies = Arc::new(std::sync::Mutex::new(Vec::new()));
    let captured = bodies.clone();
    let server = MockServer::start_with_body_hook(
        vec![
            // Round 1: the ordinary request carrying the nudge, answered with
            // the memory write the nudge asks for so the turn has a round two
            // and the nudge counts as answered.
            MockResp::Sse(vec![
                tool_start_chunk("c1", "call_1", "memory_write"),
                tool_args_chunk(
                    "c1",
                    r#"{"name":"nudge-test","description":"a saved fact","body":"saved","type":"project","scope":"project"}"#,
                ),
                tool_calls_stop_chunk("c1"),
                "[DONE]".to_string(),
            ]),
            // Round 2: the proactive summarizer, after the nudge round.
            MockResp::Sse(vec![
                text_chunk("c2", "Summary of the conversation so far."),
                stop_chunk("c2"),
                "[DONE]".to_string(),
            ]),
            // Round 3: the ordinary tail, carrying the summary.
            MockResp::Sse(vec![
                text_chunk("c3", "Continued after compaction."),
                stop_chunk("c3"),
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
    let mut agent = Agent::new(memory_test_cfg(server.base_url(), dir.path())).unwrap();
    assert!(
        agent.has_memory_write(),
        "control: this agent holds memory_write"
    );
    fill_history_over_the_trigger(&mut agent);

    let mut events = Vec::new();
    agent
        .run_input("go", |ev| events.push(ev.into_event()))
        .await
        .expect("the nudge round, the summary and the tail all succeed");

    let notices: Vec<&str> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::Notice(notice) => Some(notice.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        notices
            .iter()
            .filter(|notice| **notice
                == "pre-compaction memory reminder sent — saving durable \
                                                  facts before the history is summarized")
            .count(),
        1,
        "exactly one pre-compaction notice: {notices:?}"
    );

    let bodies = bodies.lock().unwrap();
    assert_eq!(
        bodies.len(),
        3,
        "the nudge round, the summarizer and the tail: {bodies:#?}"
    );

    // Round 1 is ordinary — compaction is held off — and its last message is
    // the nudge, so the model reads it before its next reply.
    let first = bodies[0]["messages"].as_array().unwrap();
    assert!(
        !first.iter().any(|message| message["content"]
            .as_str()
            .is_some_and(|content| content.contains("Summarize the conversation so far"))),
        "compaction must not run on the nudge round: {}",
        bodies[0]
    );
    let last = first.last().expect("a request has messages");
    assert_eq!(last["role"], "user");
    assert_eq!(
        crate::strip_user_timestamp(last["content"].as_str().unwrap()),
        PRE_COMPACTION_NUDGE,
        "the next request carries the exact pre-compaction nudge"
    );

    // Round 2 is the summarizer. The answer released the compaction, and the
    // nudge about the history being replaced is not part of the summary input.
    let second = bodies[1]["messages"].as_array().unwrap();
    assert!(
        second
            .last()
            .is_some_and(|message| message["role"] == "user"
                && message["content"]
                    .as_str()
                    .is_some_and(|content| content.contains("Summarize the conversation so far"))),
        "the round after the nudge compacts: {}",
        bodies[1]
    );
    let nudge_mentions = second
        .iter()
        .filter_map(|message| message["content"].as_str())
        .filter(|content| content.contains(PRE_COMPACTION_NUDGE))
        .count();
    assert_eq!(
        nudge_mentions, 0,
        "the nudge is dropped from the summary input: {}",
        bodies[1]
    );

    // Round 3 carries the summary the compaction produced, and no copy of the
    // nudge survives in the rebuilt history.
    let third = bodies[2]["messages"].as_array().unwrap();
    assert!(
        third.iter().any(|message| message["content"]
            .as_str()
            .is_some_and(|content| content.contains("Summary of the conversation so far."))),
        "the tail request carries the summary: {}",
        bodies[2]
    );
    assert!(
        third
            .iter()
            .filter_map(|message| message["content"].as_str())
            .all(|content| !content.contains(PRE_COMPACTION_NUDGE)),
        "the nudge does not outlive the history it was about: {}",
        bodies[2]
    );
}

/// An agent with no `memory_write` is never told to call it: the same filling
/// context compacts immediately, with no nudge message and no reminder notice.
#[tokio::test]
async fn a_filling_context_without_memory_write_compacts_without_a_nudge() {
    use std::sync::atomic::{
        AtomicUsize,
        Ordering,
    };

    let requests = Arc::new(AtomicUsize::new(0));
    let counter = requests.clone();
    let server = MockServer::start_with_hook(
        vec![MockResp::Sse(vec![
            text_chunk("s1", "Summary of the conversation so far."),
            stop_chunk("s1"),
            "[DONE]".to_string(),
        ])],
        move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
        },
    )
    .await;

    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    assert!(
        !agent.has_memory_write(),
        "control: memory is off, so there is no memory_write"
    );
    fill_history_over_the_trigger(&mut agent);

    let tool_tokens = crate::compaction::estimate_tokens_in_tools(&agent.tools.defs());
    let mut notices = Vec::new();
    let nudged = agent
        .maybe_self_compact(tool_tokens, &mut |event| {
            if let AgentEvent::Notice(notice) = event {
                notices.push(notice);
            }
        })
        .await;

    assert!(!nudged, "no memory_write, no nudge");
    assert!(
        nudge_messages(&agent).is_empty(),
        "no nudge message is pushed: {:?}",
        nudge_messages(&agent)
    );
    assert!(
        !notices
            .iter()
            .any(|notice| notice.contains("memory reminder")),
        "{notices:?}"
    );
    assert_eq!(
        requests.load(Ordering::SeqCst),
        1,
        "compaction runs in that same call instead of being held off"
    );
    assert_eq!(
        agent.messages()[1].origin,
        MessageOrigin::Summary(crate::CompactionReason::ContextFilling),
        "the history was replaced"
    );
}

/// With `auto_compact` off there is no compaction to warn about and no nudge.
#[tokio::test]
async fn a_filling_context_with_auto_compact_off_never_nudges() {
    use std::sync::atomic::{
        AtomicUsize,
        Ordering,
    };

    let requests = Arc::new(AtomicUsize::new(0));
    let counter = requests.clone();
    let server = MockServer::start_with_hook(Vec::new(), move |_| {
        counter.fetch_add(1, Ordering::SeqCst);
    })
    .await;

    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(memory_test_cfg(server.base_url(), dir.path())).unwrap();
    fill_history_over_the_trigger(&mut agent);
    agent.set_auto_compact(false);

    let tool_tokens = crate::compaction::estimate_tokens_in_tools(&agent.tools.defs());
    let nudged = agent.maybe_self_compact(tool_tokens, &mut |_| {}).await;

    assert!(!nudged, "an agent that does not auto-compact is not nudged");
    assert!(nudge_messages(&agent).is_empty());
    assert_eq!(
        requests.load(Ordering::SeqCst),
        0,
        "and nothing is requested"
    );
}

/// The nudge is one cycle per compaction, and the cycle ends when a compaction
/// actually replaces the history: the next threshold crossing nudges again.
#[tokio::test]
async fn a_later_threshold_crossing_nudges_again_after_a_compaction() {
    use std::sync::atomic::{
        AtomicUsize,
        Ordering,
    };

    let requests = Arc::new(AtomicUsize::new(0));
    let counter = requests.clone();
    let server = MockServer::start_with_hook(
        vec![MockResp::Sse(vec![
            text_chunk("s1", "Summary of the conversation so far."),
            stop_chunk("s1"),
            "[DONE]".to_string(),
        ])],
        move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
        },
    )
    .await;

    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(memory_test_cfg(server.base_url(), dir.path())).unwrap();
    fill_history_over_the_trigger(&mut agent);
    let tool_tokens = crate::compaction::estimate_tokens_in_tools(&agent.tools.defs());

    // First crossing: the nudge, and nothing else.
    assert!(
        agent.maybe_self_compact(tool_tokens, &mut |_| {}).await,
        "the first crossing nudges"
    );
    assert_eq!(requests.load(Ordering::SeqCst), 0, "compaction is held off");
    assert_eq!(nudge_messages(&agent).len(), 1);
    assert_eq!(
        crate::strip_user_timestamp(nudge_messages(&agent)[0].content.as_deref().unwrap()),
        PRE_COMPACTION_NUDGE
    );

    // The model answers the nudge with a plain reply: nothing to save.
    answer_the_nudge(&mut agent);
    assert!(
        !agent.maybe_self_compact(tool_tokens, &mut |_| {}).await,
        "the compaction round does not nudge again"
    );
    assert_eq!(requests.load(Ordering::SeqCst), 1, "compaction ran");
    assert_eq!(
        agent.messages()[1].origin,
        MessageOrigin::Summary(crate::CompactionReason::ContextFilling),
        "the history was replaced"
    );
    assert!(
        agent.compaction_memory_nudge.is_none(),
        "the cycle's state is cleared with the history"
    );
    assert!(
        nudge_texts(&agent).is_empty(),
        "the answered nudge is gone with the history it was about: {:?}",
        nudge_texts(&agent)
    );

    // A later crossing is a fresh cycle and gets its own nudge round. Fill the
    // compacted history back over the trigger first: the summary and the
    // carried tail are mostly the fixed system prompt and tools block, so a
    // compaction of them alone buys no headroom and would return
    // `nothing_to_do` — the nudge is rightly withheld for that crossing.
    fill_history_over_the_trigger(&mut agent);
    agent.last_prompt_tokens = Some(30_000);
    assert!(
        agent.maybe_self_compact(tool_tokens, &mut |_| {}).await,
        "a fresh cycle nudges again"
    );
    assert_eq!(
        nudge_texts(&agent),
        vec![PRE_COMPACTION_NUDGE],
        "one nudge in the fresh cycle's history"
    );
    assert_eq!(
        requests.load(Ordering::SeqCst),
        1,
        "the fresh nudge round holds compaction off again"
    );
}

/// The model ignoring the nudge — calling another tool instead of a memory
/// tool — repeats the reminder and holds compaction off, and the round cap
/// then lets compaction run: it can never be delayed forever.
#[tokio::test]
async fn an_unanswered_nudge_repeats_to_a_bounded_cap_then_compacts() {
    use std::sync::atomic::{
        AtomicUsize,
        Ordering,
    };

    let requests = Arc::new(AtomicUsize::new(0));
    let counter = requests.clone();
    let server = MockServer::start_with_hook(
        vec![MockResp::Sse(vec![
            text_chunk("s1", "Summary of the conversation so far."),
            stop_chunk("s1"),
            "[DONE]".to_string(),
        ])],
        move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
        },
    )
    .await;

    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(memory_test_cfg(server.base_url(), dir.path())).unwrap();
    fill_history_over_the_trigger(&mut agent);
    let tool_tokens = crate::compaction::estimate_tokens_in_tools(&agent.tools.defs());
    let mut notices = Vec::new();

    for round in 1..=crate::compaction::PRE_COMPACTION_NUDGE_MAX_ROUNDS {
        assert!(
            agent
                .maybe_self_compact(tool_tokens, &mut |event| {
                    if let AgentEvent::Notice(notice) = event {
                        notices.push(notice);
                    }
                })
                .await,
            "round {round} holds compaction off and nudges"
        );
        assert_eq!(
            requests.load(Ordering::SeqCst),
            0,
            "round {round}: compaction is still held off"
        );
        assert_eq!(
            nudge_texts(&agent),
            vec![PRE_COMPACTION_NUDGE; round as usize],
            "round {round}: every unanswered round adds one reminder"
        );
        ignore_the_nudge_with_a_tool_call(&mut agent);
    }
    assert_eq!(
        notices
            .iter()
            .filter(|notice| *notice == crate::compaction::MEMORY_PRE_COMPACTION_NOTICE)
            .count(),
        crate::compaction::PRE_COMPACTION_NUDGE_MAX_ROUNDS as usize,
        "each reminder round has its own notice: {notices:?}"
    );

    assert!(
        !agent.maybe_self_compact(tool_tokens, &mut |_| {}).await,
        "the cap lets compaction run"
    );
    assert_eq!(requests.load(Ordering::SeqCst), 1, "compaction ran");
    assert_eq!(
        agent.messages()[1].origin,
        MessageOrigin::Summary(crate::CompactionReason::ContextFilling),
        "the history was replaced"
    );
    assert!(agent.compaction_memory_nudge.is_none());
    assert!(
        nudge_texts(&agent).is_empty(),
        "none of the reminders outlives the history: {:?}",
        nudge_texts(&agent)
    );
}

/// The model answering the nudge with a plain reply — no tool call — releases
/// the compaction on the next round, with no repeat.
#[tokio::test]
async fn a_nudge_answered_by_a_plain_reply_compacts_on_the_next_round() {
    use std::sync::atomic::{
        AtomicUsize,
        Ordering,
    };

    let requests = Arc::new(AtomicUsize::new(0));
    let counter = requests.clone();
    let server = MockServer::start_with_hook(
        vec![MockResp::Sse(vec![
            text_chunk("s1", "Summary of the conversation so far."),
            stop_chunk("s1"),
            "[DONE]".to_string(),
        ])],
        move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
        },
    )
    .await;

    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(memory_test_cfg(server.base_url(), dir.path())).unwrap();
    fill_history_over_the_trigger(&mut agent);
    let tool_tokens = crate::compaction::estimate_tokens_in_tools(&agent.tools.defs());

    assert!(
        agent.maybe_self_compact(tool_tokens, &mut |_| {}).await,
        "the crossing nudges"
    );
    answer_the_nudge(&mut agent);
    assert!(
        !agent.maybe_self_compact(tool_tokens, &mut |_| {}).await,
        "the answer releases the compaction"
    );
    assert_eq!(requests.load(Ordering::SeqCst), 1, "compaction ran");
    assert_eq!(nudge_texts(&agent).len(), 0, "and the nudge is gone");
}

/// The pre-compaction nudge is dropped from the compaction summary input and
/// from the kept tail: the reminder is about the history being replaced, so it
/// must not be summarized into the new history or carried past it verbatim.
#[tokio::test]
async fn compaction_drops_the_nudge_from_the_summary_input_and_the_kept_tail() {
    let bodies = Arc::new(std::sync::Mutex::new(Vec::new()));
    let captured = bodies.clone();
    let server = MockServer::start_with_body_hook(
        vec![MockResp::Sse(vec![
            text_chunk("s1", "Summary of the conversation so far."),
            stop_chunk("s1"),
            "[DONE]".to_string(),
        ])],
        move |_, body| {
            captured
                .lock()
                .unwrap()
                .push(serde_json::from_str::<serde_json::Value>(body).unwrap());
        },
    )
    .await;

    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(memory_test_cfg(server.base_url(), dir.path())).unwrap();
    fill_history_over_the_trigger(&mut agent);
    // A generous tail budget, so the tail begins at the newest user turn — the
    // turn the nudge was pushed into — and would carry the nudge verbatim.
    agent.preserve_recent_tokens = 100_000;
    let tool_tokens = crate::compaction::estimate_tokens_in_tools(&agent.tools.defs());

    assert!(
        agent.maybe_self_compact(tool_tokens, &mut |_| {}).await,
        "the crossing nudges"
    );
    answer_the_nudge(&mut agent);
    assert!(
        !agent.maybe_self_compact(tool_tokens, &mut |_| {}).await,
        "the answer releases the compaction"
    );

    let bodies = bodies.lock().unwrap();
    assert_eq!(bodies.len(), 1, "one summarization request: {bodies:#?}");
    assert!(
        !bodies[0]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|message| message["content"].as_str())
            .any(|content| content.contains(PRE_COMPACTION_NUDGE)),
        "the summarizer never sees the reminder: {}",
        bodies[0]
    );

    // The tail survived — the newest turn is still there — but its reminder is
    // not a part of it any more.
    assert_eq!(
        agent.messages()[1].origin,
        MessageOrigin::Summary(crate::CompactionReason::ContextFilling)
    );
    assert!(
        agent
            .messages()
            .iter()
            .any(|message| message.content.as_deref() == Some("Nothing to save.")),
        "the kept tail still holds the newest turn's messages: {:?}",
        agent.messages()
    );
    assert!(
        nudge_texts(&agent).is_empty(),
        "the reminder does not survive the compaction it warned about: {:?}",
        nudge_texts(&agent)
    );
}

/// `/new` clears the conversation, and the fresh conversation's first
/// compaction cycle gets its own heads-up round — a latch left set for the old
/// history must not silence it.
#[tokio::test]
async fn clearing_the_conversation_clears_the_pre_compaction_nudge_latch() {
    use std::sync::atomic::{
        AtomicUsize,
        Ordering,
    };

    let requests = Arc::new(AtomicUsize::new(0));
    let counter = requests.clone();
    let server = MockServer::start_with_hook(Vec::new(), move |_| {
        counter.fetch_add(1, Ordering::SeqCst);
    })
    .await;

    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(memory_test_cfg(server.base_url(), dir.path())).unwrap();
    fill_history_over_the_trigger(&mut agent);
    let tool_tokens = crate::compaction::estimate_tokens_in_tools(&agent.tools.defs());

    assert!(
        agent.maybe_self_compact(tool_tokens, &mut |_| {}).await,
        "the first conversation nudges"
    );
    assert!(agent.compaction_memory_nudge.is_some());

    agent.clear();
    assert!(
        agent.compaction_memory_nudge.is_none(),
        "clearing forgets the old cycle's nudge"
    );
    fill_history_over_the_trigger(&mut agent);

    assert!(
        agent.maybe_self_compact(tool_tokens, &mut |_| {}).await,
        "the new conversation's first crossing nudges again"
    );
    let nudges = nudge_messages(&agent);
    assert_eq!(nudges.len(), 1, "exactly the fresh nudge: {nudges:?}");
    assert_eq!(
        crate::strip_user_timestamp(nudges[0].content.as_deref().unwrap()),
        PRE_COMPACTION_NUDGE
    );
    assert_eq!(
        requests.load(Ordering::SeqCst),
        0,
        "the fresh nudge round holds compaction off"
    );
}

/// A resume applied to a live agent replaces the history, and the new history's
/// first compaction cycle gets its own heads-up round.
#[tokio::test]
async fn replacing_the_history_clears_the_pre_compaction_nudge_latch() {
    use std::sync::atomic::{
        AtomicUsize,
        Ordering,
    };

    let requests = Arc::new(AtomicUsize::new(0));
    let counter = requests.clone();
    let server = MockServer::start_with_hook(Vec::new(), move |_| {
        counter.fetch_add(1, Ordering::SeqCst);
    })
    .await;

    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(memory_test_cfg(server.base_url(), dir.path())).unwrap();
    fill_history_over_the_trigger(&mut agent);
    let tool_tokens = crate::compaction::estimate_tokens_in_tools(&agent.tools.defs());

    assert!(
        agent.maybe_self_compact(tool_tokens, &mut |_| {}).await,
        "the outgoing history nudges"
    );
    assert!(agent.compaction_memory_nudge.is_some());

    let mut resumed = vec![ChatMessage::system("stale system prompt")];
    for i in 0..8 {
        resumed.push(ChatMessage::user(format!(
            "resumed {i} {}",
            "x".repeat(8_000)
        )));
        resumed.push(ChatMessage::assistant(format!(
            "reply {i} {}",
            "y".repeat(8_000)
        )));
    }
    agent.set_messages(resumed);
    assert!(
        agent.compaction_memory_nudge.is_none(),
        "replacing the history forgets the old cycle's nudge"
    );

    assert!(
        agent.maybe_self_compact(tool_tokens, &mut |_| {}).await,
        "the replaced history's first crossing nudges again"
    );
    let nudges = nudge_messages(&agent);
    assert_eq!(nudges.len(), 1, "exactly the fresh nudge: {nudges:?}");
    assert_eq!(
        crate::strip_user_timestamp(nudges[0].content.as_deref().unwrap()),
        PRE_COMPACTION_NUDGE
    );
    assert_eq!(
        requests.load(Ordering::SeqCst),
        0,
        "the fresh nudge round holds compaction off"
    );
}

/// The pre-compaction nudge is a heads-up that the history is about to be
/// summarized away — so it is withheld when `Agent::compact` would do nothing.
/// A fresh history (the system prompt and one user message) holds no head to
/// summarize; a 1k window puts it over the trigger on every round, and the
/// model must not be told a summary is coming.
#[tokio::test]
async fn a_filling_context_with_nothing_to_compact_is_not_nudged() {
    use std::sync::atomic::{
        AtomicUsize,
        Ordering,
    };

    let requests = Arc::new(AtomicUsize::new(0));
    let counter = requests.clone();
    let server = MockServer::start_with_hook(Vec::new(), move |_| {
        counter.fetch_add(1, Ordering::SeqCst);
    })
    .await;

    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(memory_test_cfg(server.base_url(), dir.path())).unwrap();
    assert!(
        agent.has_memory_write(),
        "control: this agent holds memory_write"
    );
    agent.context_window = Some(1_000);
    agent.context_window_probed = true;
    agent.last_prompt_tokens = Some(2_000);
    Arc::make_mut(&mut agent.messages).push(ChatMessage::user("hi"));
    assert_eq!(
        agent.messages.len(),
        2,
        "the system prompt and one user message"
    );

    let tool_tokens = crate::compaction::estimate_tokens_in_tools(&agent.tools.defs());
    let mut notices = Vec::new();
    let nudged = agent
        .maybe_self_compact(tool_tokens, &mut |event| {
            if let AgentEvent::Notice(notice) = event {
                notices.push(notice);
            }
        })
        .await;

    assert!(
        !nudged,
        "a compaction with nothing to summarize is not nudged"
    );
    assert!(
        nudge_messages(&agent).is_empty(),
        "no nudge message is pushed: {:?}",
        nudge_messages(&agent)
    );
    assert!(
        !notices
            .iter()
            .any(|notice| notice.contains("memory reminder")),
        "no pre-compaction notice is emitted: {notices:?}"
    );
    assert_eq!(
        requests.load(Ordering::SeqCst),
        0,
        "and no model call is made"
    );
}

/// A history holding a head to summarize can still be one `Agent::compact`
/// refuses: the summary it would write is charged at the session's output
/// allowance, and when that dwarfs the window the projected gain is below the
/// retry-growth headroom, so the pass returns `nothing_to_do`. The nudge that
/// would promise that summary is withheld too — and the latch stays free for
/// the crossing where a compaction really runs.
#[tokio::test]
async fn a_filling_context_whose_compaction_would_not_shrink_is_not_nudged() {
    use std::sync::atomic::{
        AtomicUsize,
        Ordering,
    };

    let requests = Arc::new(AtomicUsize::new(0));
    let counter = requests.clone();
    let server = MockServer::start_with_hook(Vec::new(), move |_| {
        counter.fetch_add(1, Ordering::SeqCst);
    })
    .await;

    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(memory_test_cfg(server.base_url(), dir.path())).unwrap();
    assert!(
        agent.has_memory_write(),
        "control: this agent holds memory_write"
    );
    agent.context_window = Some(1_000);
    agent.context_window_probed = true;
    agent.compaction_tail_turns = 1;
    agent.preserve_recent_tokens = 0;
    for i in 0..3 {
        Arc::make_mut(&mut agent.messages).push(ChatMessage::user(format!("turn {i}")));
        Arc::make_mut(&mut agent.messages).push(ChatMessage::assistant(format!("reply {i}")));
    }
    agent.last_prompt_tokens = Some(2_000);
    assert!(
        crate::compaction::compaction_cut(
            &agent.messages,
            agent.compaction_tail_turns,
            agent.preserve_recent_tokens,
            agent.client.token_target(),
        )
        .is_some(),
        "control: this history holds a head compaction would summarize"
    );

    let tool_tokens = crate::compaction::estimate_tokens_in_tools(&agent.tools.defs());
    let mut notices = Vec::new();
    let nudged = agent
        .maybe_self_compact(tool_tokens, &mut |event| {
            if let AgentEvent::Notice(notice) = event {
                notices.push(notice);
            }
        })
        .await;

    assert!(
        !nudged,
        "a compaction whose projected gain is below the retry-growth headroom is not nudged"
    );
    assert!(
        nudge_messages(&agent).is_empty(),
        "no nudge message is pushed: {:?}",
        nudge_messages(&agent)
    );
    assert!(
        !notices
            .iter()
            .any(|notice| notice.contains("memory reminder")),
        "no pre-compaction notice is emitted: {notices:?}"
    );
    assert!(
        agent.compaction_memory_nudge.is_none(),
        "the cycle stays free for the crossing where compaction runs"
    );
    assert_eq!(
        requests.load(Ordering::SeqCst),
        0,
        "and no model call is made"
    );
}
