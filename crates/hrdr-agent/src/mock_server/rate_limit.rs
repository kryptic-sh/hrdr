use super::*;

use std::time::Duration;

/// A request held by its provider's shared cool-down waits it out and then
/// succeeds on its first attempt: the wait is the admission gate's, not the
/// retry loop's, so it spends no retry attempt. Pinned with a budget of one
/// attempt, which any retry would exhaust.
#[tokio::test]
async fn a_shared_cool_down_holds_a_request_without_spending_a_retry_attempt() {
    let server = MockServer::start(vec![MockResp::Sse(vec![
        text_chunk("c1", "answered"),
        stop_chunk("c1"),
        "[DONE]".to_string(),
    ])])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = test_cfg(server.base_url(), dir.path());
    cfg.retry = hrdr_llm::RetryPolicy {
        max_attempts: 1,
        first_backoff: Duration::ZERO,
        max_backoff: Duration::ZERO,
    };
    let mut agent = Agent::new(cfg).unwrap();
    // Another request to this provider got a 429 a moment ago.
    let cool_down = Duration::from_millis(300);
    agent
        .client
        .provider_gate()
        .record_rate_limit(Some(cool_down));

    let start = std::time::Instant::now();
    let mut events: Vec<AgentEvent> = Vec::new();
    agent
        .run_input("hello", |ev| events.push(ev.into_event()))
        .await
        .unwrap();
    let waited = start.elapsed();

    assert!(
        waited >= cool_down,
        "the request must wait out the shared cool-down, waited {waited:?}"
    );
    let text: String = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::Text(text) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(text, "answered");
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::Notice(note) if note.contains("retrying"))),
        "a request waiting on the cool-down must not spend a retry attempt: {events:?}"
    );
}

/// One agent's 429 puts the shared gate in cool-down for the provider, so a
/// second agent on the same provider and credential sees the same block
/// before its next request.
#[tokio::test]
async fn a_429_records_the_cool_down_every_client_on_the_provider_shares() {
    let server = MockServer::start(vec![MockResp::HttpErrorWithHeaders(
        429,
        vec![("Retry-After".to_string(), "7".to_string())],
    )])
    .await;
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let agent_a = Agent::new(test_cfg(server.base_url(), dir_a.path())).unwrap();
    let agent_b = Agent::new(test_cfg(server.base_url(), dir_b.path())).unwrap();

    let error = agent_a
        .client
        .chat_stream(&[], &[])
        .await
        .err()
        .expect("the 429 surfaces as an error");
    assert!(hrdr_llm::is_transient(&error), "{error:#}");

    let held_by_a = agent_a
        .client
        .provider_gate()
        .blocked_for()
        .expect("the 429 records the cool-down");
    let held_by_b = agent_b
        .client
        .provider_gate()
        .blocked_for()
        .expect("the second agent sees the same shared cool-down");
    for held in [held_by_a, held_by_b] {
        assert!(
            held > Duration::from_secs(6) && held <= Duration::from_secs(7),
            "the Retry-After of 7s is the cool-down, got {held:?}"
        );
    }
}

/// A provider with no rate limit — the local mock server here — is never
/// throttled: its gate carries no policy limit and no cool-down.
#[tokio::test]
async fn a_local_provider_is_never_throttled() {
    let dir = tempfile::tempdir().unwrap();
    let agent = Agent::new(test_cfg("http://127.0.0.1:9/v1".to_string(), dir.path())).unwrap();
    let gate = agent.client.provider_gate();
    assert_eq!(gate.policy(), hrdr_llm::GatePolicy::UNLIMITED);
    assert!(!gate.has_limit());
    assert!(gate.blocked_for().is_none());
}

/// A hosted provider gets the default concurrency cap and a rising fan-out
/// stagger from construction, through the same client gate every request
/// reads. No request is made: `Agent::new` is network-free.
#[tokio::test]
async fn a_hosted_provider_gets_the_default_cap_and_a_fan_out_stagger() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = test_cfg("https://opencode.ai/zen/v1".to_string(), dir.path());
    cfg.model = "zen://test-model".parse().unwrap();
    let agent = Agent::new(cfg).unwrap();
    let gate = agent.client.provider_gate();
    assert_eq!(
        gate.policy().max_concurrent_requests,
        Some(hrdr_llm::DEFAULT_MAX_CONCURRENT_REQUESTS)
    );
    assert!(gate.has_limit());
    assert_eq!(
        gate.spawn_stagger(),
        Duration::ZERO,
        "the first spawn of a batch starts immediately"
    );
    let second = gate.spawn_stagger();
    assert!(
        (Duration::from_millis(500)..=Duration::from_millis(600)).contains(&second),
        "the next spawn in the same batch takes the next 500 ms slot, got {second:?}"
    );
}
