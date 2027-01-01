use super::*;

/// Anthropic reports its own quota on the response headers, so the figures the
/// status line shows as `quota` come from here: the client stores the last
/// response's report, the round's `Usage` event carries it, and `AgentUsage`
/// folds it.
#[tokio::test]
async fn anthropic_rate_limit_headers_reach_the_usage_counters() {
    let server = MockServer::start(vec![MockResp::RawSseWithHeaders(
        vec![
            ("anthropic-ratelimit-requests-limit".into(), "50".into()),
            ("anthropic-ratelimit-requests-remaining".into(), "49".into()),
            (
                "anthropic-ratelimit-requests-reset".into(),
                "2100-01-01T00:00:00Z".into(),
            ),
            ("anthropic-ratelimit-tokens-limit".into(), "30000".into()),
            ("anthropic-ratelimit-tokens-remaining".into(), "12000".into()),
            (
                "anthropic-ratelimit-tokens-reset".into(),
                "2100-01-01T01:00:00Z".into(),
            ),
        ],
        "event: content_block_delta\n\
         data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n\
         event: message_delta\n\
         data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\n\
         event: message_stop\n\
         data: {\"type\":\"message_stop\"}\n\n"
            .to_string(),
    )])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    // Detection keys on the host, so a loopback mock is OpenAI-shaped unless the
    // backend is forced — the same trick the native-compaction test uses.
    agent
        .client
        .set_backend_for_test(hrdr_llm::Backend::Anthropic);

    let mut counters = crate::AgentUsage::default();
    agent
        .run_input("hi", |event| counters.record_event(event.event()))
        .await
        .expect("the turn completes");

    let limits = counters
        .rate_limits
        .expect("the response's headers reached the counters");
    let requests = limits.requests.expect("the requests bucket");
    assert_eq!((requests.limit, requests.remaining), (50, 49));
    assert!(
        requests.reset_in_seconds.is_some(),
        "the reset timestamp became a wait: {limits:?}"
    );
    let tokens = limits.tokens.expect("the tokens bucket");
    assert_eq!((tokens.limit, tokens.remaining), (30_000, 12_000));
    assert_eq!(
        (limits.input_tokens, limits.output_tokens),
        (None, None),
        "a bucket the provider did not report is absent, not zero"
    );
}

/// A response carrying no quota headers REPLACES the stored report instead of
/// leaving the previous turn's windows standing: the report describes the
/// response that just answered, and an endpoint that stops reporting quota must
/// stop showing it rather than repeat the last figure forever.
#[tokio::test]
async fn a_headerless_response_clears_the_rate_limit_report() {
    let body = "event: content_block_delta\n\
                data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n\
                event: message_delta\n\
                data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\n\
                event: message_stop\n\
                data: {\"type\":\"message_stop\"}\n\n"
        .to_string();
    let server = MockServer::start(vec![
        MockResp::RawSseWithHeaders(
            vec![
                ("anthropic-ratelimit-requests-limit".into(), "50".into()),
                ("anthropic-ratelimit-requests-remaining".into(), "49".into()),
            ],
            body.clone(),
        ),
        MockResp::RawSse(body),
    ])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    agent
        .client
        .set_backend_for_test(hrdr_llm::Backend::Anthropic);

    let mut counters = crate::AgentUsage::default();
    agent
        .run_input("hi", |event| counters.record_event(event.event()))
        .await
        .expect("the first turn completes");
    assert!(
        counters.rate_limits.is_some(),
        "the first response's headers reached the counters"
    );

    agent
        .run_input("again", |event| counters.record_event(event.event()))
        .await
        .expect("the second turn completes");
    assert_eq!(
        counters.rate_limits, None,
        "a headerless response replaces the report; it does not keep the last one"
    );
}

/// An OpenAI-compatible endpoint reports per-call usage and no account quota,
/// so the counters keep saying "no quota known" rather than showing an
/// exhausted one.
#[tokio::test]
async fn an_openai_compatible_response_reports_no_quota() {
    let server = MockServer::start(vec![MockResp::Sse(vec![
        text_chunk("c1", "hi back"),
        stop_chunk("c1"),
        "[DONE]".to_string(),
    ])])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();

    let mut counters = crate::AgentUsage::default();
    agent
        .run_input("hi", |event| counters.record_event(event.event()))
        .await
        .expect("the turn completes");

    assert_eq!(counters.rate_limits, None);
    assert!(
        counters.tokens_in > 0,
        "the turn really ran (its prompt was estimated)"
    );
}

/// A ChatGPT/Codex response carrying the account's quota both ways Codex sends
/// it: `x-codex-*` headers for the default limit (named `GPT-5.5`), a second
/// limit (`codex_other`) and the credits, and a `codex.rate_limits` event in
/// the stream that updates the default limit and names the plan.
pub(crate) fn codex_quota_response() -> MockResp {
    MockResp::RawSseWithHeaders(
        [
            ("x-codex-primary-used-percent", "25"),
            ("x-codex-primary-window-minutes", "300"),
            ("x-codex-primary-reset-at", "4102444800"),
            ("x-codex-secondary-used-percent", "60"),
            ("x-codex-secondary-window-minutes", "10080"),
            ("x-codex-limit-name", "GPT-5.5"),
            ("x-codex-other-primary-used-percent", "90"),
            ("x-codex-other-primary-window-minutes", "300"),
            ("x-codex-credits-has-credits", "true"),
            ("x-codex-credits-unlimited", "false"),
            ("x-codex-credits-balance", "12.5"),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect(),
        "event: codex.rate_limits\n\
         data: {\"type\":\"codex.rate_limits\",\"plan_type\":\"plus\",\"rate_limits\":{\"primary\":{\"used_percent\":30.0,\"window_minutes\":300,\"reset_at\":4102444800},\"secondary\":{\"used_percent\":60.0,\"window_minutes\":10080}}}\n\n\
         event: response.output_text.delta\n\
         data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\n\
         event: response.completed\n\
         data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":11,\"output_tokens\":1}}}\n\n"
            .to_string(),
    )
}

/// Run one turn against `resp` on the Codex backend and return the counters
/// its events left — what a frontend holds for the agent afterwards.
pub(crate) async fn codex_turn_counters(resp: MockResp) -> crate::AgentUsage {
    let server = MockServer::start(vec![resp]).await;
    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    // Detection keys on the host, so a loopback mock is OpenAI-shaped unless the
    // backend is forced.
    agent
        .client
        .set_backend_for_test(hrdr_llm::Backend::Responses);
    let mut counters = crate::AgentUsage::default();
    agent
        .run_input("hi", |event| counters.record_event(event.event()))
        .await
        .expect("the turn completes");
    counters
}

/// The ChatGPT/Codex response's quota reaches the agent's counters the way
/// Anthropic's rate limits do: the client stores it, the round's `Usage` event
/// carries it, and `AgentUsage` folds it — headers first, then the stream event
/// folded over them.
#[tokio::test]
async fn codex_quota_headers_and_event_reach_the_usage_counters() {
    let counters = codex_turn_counters(codex_quota_response()).await;

    assert_eq!(counters.rate_limits, None, "Codex sends no API rate limits");
    let quota = counters
        .quota
        .expect("the response's quota reached the counters");
    assert_eq!(quota.source, crate::UsageSource::StreamEvent);
    assert_eq!(quota.tier.as_deref(), Some("plus"));
    let ids: Vec<&str> = quota.pools.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(ids, ["codex", "codex_other", "credits"]);
    let codex = &quota.pools[0];
    assert_eq!(codex.label.as_deref(), Some("GPT-5.5"));
    let used: Vec<Option<f64>> = codex.meters.iter().map(|m| m.used_pct).collect();
    assert_eq!(used, [Some(30.0), Some(60.0)], "the event's reading wins");
    assert_eq!(codex.meters[0].window_secs, Some(18_000));
    assert_eq!(codex.meters[0].resets_at, Some(4_102_444_800));
    assert_eq!(quota.pools[1].meters[0].used_pct, Some(90.0));
    assert_eq!(quota.pools[2].meters[0].remaining, Some(12.5));
}

/// The control: a Codex response with no quota leaves the counters with none,
/// so the test above cannot pass on a report from anywhere else.
#[tokio::test]
async fn a_codex_response_without_quota_reports_none() {
    let counters = codex_turn_counters(native_summary_response(hrdr_llm::Backend::Responses)).await;
    assert_eq!(counters.quota, None);
    assert!(counters.tokens_in > 0, "the turn really ran");
}

/// An OpenCode Go 429 body naming the limit it spent.
fn go_usage_limit_body() -> String {
    serde_json::json!({
        "type": "error",
        "error": {"type": "GoUsageLimitError", "message": "Go usage limit exceeded"},
        "metadata": {"workspace": "wrk_go_limit", "limitName": "5 hour"},
    })
    .to_string()
}

/// A refused call emits no `Usage`, so an OpenCode Go 429's spent limit
/// reaches the counters on the `Quota` event the failed round sends — exhausted
/// until the `Retry-After`, an hour out — and the turn stops on the first
/// refusal instead of retrying a spent window.
#[tokio::test]
async fn a_go_usage_limit_refusal_reaches_the_usage_counters() {
    let server = MockServer::start(vec![MockResp::HttpErrorBodyWithHeaders(
        429,
        vec![("Retry-After".to_string(), "3600".to_string())],
        go_usage_limit_body(),
    )])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    // Detection keys on the host and path, so a loopback mock is never Go
    // unless forced.
    agent.client.set_opencode_go_for_test(true);
    let mut counters = crate::AgentUsage::default();
    let mut notices = Vec::new();
    let before = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let err = agent
        .run_input("hi", |event| {
            if let AgentEvent::Notice(n) = event.event() {
                notices.push(n.clone());
            }
            counters.record_event(event.event());
        })
        .await
        .expect_err("the call is refused");

    assert!(
        err.to_string()
            .contains("OpenCode Go 5 hour usage limit spent; resets in 1h"),
        "{err:#}"
    );
    assert!(
        !notices.iter().any(|n| n.contains("retrying")),
        "a spent limit is not retried: {notices:#?}"
    );
    let quota = counters
        .quota
        .expect("the refusal's limit reached the counters");
    assert_eq!(quota.source, crate::UsageSource::TooManyRequests);
    assert_eq!(quota.pools.len(), 1);
    let pool = &quota.pools[0];
    assert_eq!(pool.id, "5_hour");
    assert_eq!(pool.state, Some(crate::QuotaPoolState::Exhausted));
    let resets_at = pool.meters[0].resets_at.expect("a reset time");
    assert!(resets_at >= before + 3_600, "{resets_at} is an hour out");
    assert_eq!(counters.tokens_in, 0, "no call was counted");
}

/// The control: the same refusal from an endpoint that is not Go (Zen, on the
/// same host and credential) marks no limit, and stays a rate limit the turn
/// retries through.
#[tokio::test]
async fn a_go_refusal_from_another_endpoint_reaches_no_counters() {
    let server = MockServer::start(vec![
        MockResp::HttpErrorBody(429, go_usage_limit_body()),
        MockResp::Sse(vec![
            text_chunk("c1", "Hello from mock"),
            stop_chunk("c1"),
            "[DONE]".to_string(),
        ]),
    ])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    let mut counters = crate::AgentUsage::default();
    agent
        .run_input("hi", |event| counters.record_event(event.event()))
        .await
        .expect("the retry lands and the turn completes");
    assert_eq!(counters.quota, None);
    assert!(counters.tokens_in > 0, "the turn really ran");
}
