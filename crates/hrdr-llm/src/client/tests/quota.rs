//! The rate-limit slot and OpenCode Go usage limits.

use super::*;

// ── the rate-limit slot ──────────────────────────────────────────────

/// The report rides an `Arc<Mutex<_>>` shared by every clone: a client
/// cloned for a switch or a sub-agent must read the figure the live one
/// stored, not a fresh empty slot of its own.
#[test]
fn the_rate_limit_report_is_shared_across_clones() {
    let client = Client::new("https://api.anthropic.com/v1", None, "claude");
    let clone = client.clone();
    let report = crate::RateLimits {
        requests: Some(crate::RateLimitBucket {
            limit: 50,
            remaining: 49,
            reset_in_seconds: Some(30),
        }),
        ..Default::default()
    };
    *client.rate_limits.lock().unwrap_or_else(|p| p.into_inner()) = Some(report);
    assert_eq!(clone.rate_limits(), Some(report));
}

/// Repointing the client at another endpoint clears the report: quota is a
/// property of the endpoint that answered, so the previous one's windows
/// must not describe the new one's usage.
#[test]
fn set_base_url_clears_the_rate_limit_report() {
    let mut client = Client::new("https://api.anthropic.com/v1", None, "claude");
    *client.rate_limits.lock().unwrap_or_else(|p| p.into_inner()) = Some(crate::RateLimits {
        tokens: Some(crate::RateLimitBucket {
            limit: 30_000,
            remaining: 12_000,
            reset_in_seconds: Some(600),
        }),
        ..Default::default()
    });
    assert!(client.rate_limits().is_some());

    client.set_base_url("https://api.openai.com/v1");
    assert_eq!(
        client.rate_limits(),
        None,
        "a switched endpoint has no report of its own yet"
    );
}

// ── OpenCode Go usage limits ─────────────────────────────────────────

/// A Go refusal as OpenCode's gateway sends it, `limitName` swapped in.
fn go_refusal_body(limit_name: &str) -> String {
    json!({
        "type": "error",
        "error": {"type": "GoUsageLimitError", "message": "Go usage limit exceeded"},
        "metadata": {"workspace": "wrk_go_limit", "limitName": limit_name},
    })
    .to_string()
}

/// Serve one 429 with `retry_after` and `body` to a client that is (or is
/// not) an OpenCode Go endpoint and already holds `held` in its quota slot;
/// return the typed error and the client.
async fn refused_call(
    opencode_go: bool,
    held: Option<crate::QuotaReport>,
    retry_after: &'static str,
    body: String,
) -> (ChatError, Client) {
    let base_url =
        serve_response_with_headers("HTTP/1.1 429 Too Many Requests", retry_after, body).await;
    let mut client = Client::new(base_url, Some("test-key".to_string()), "glm-5");
    client.set_opencode_go_for_test(opencode_go);
    *client.quota.lock().unwrap_or_else(|p| p.into_inner()) = held;
    let err = match client.chat_stream(&[ChatMessage::user("hi")], &[]).await {
        Ok(_) => panic!("the mock refuses the call"),
        Err(err) => err,
    };
    let typed = err
        .downcast_ref::<ChatError>()
        .unwrap_or_else(|| panic!("a typed ChatError, got: {err:#}"));
    let error = ChatError {
        status: typed.status,
        retry_after: typed.retry_after,
        kind: typed.kind,
        message: typed.message.clone(),
    };
    (error, client)
}

#[test]
fn only_the_opencode_gateways_go_path_is_opencode_go() {
    for (url, go) in [
        ("https://opencode.ai/zen/go/v1", true),
        ("https://opencode.ai/inference/go/openai/v1", true),
        ("https://opencode.ai/zen/v1", false),
        ("https://opencode.ai/zen/golang/v1", false),
        ("https://example.com/zen/go/v1", false),
        ("https://opencode.ai.example.com/zen/go/v1", false),
    ] {
        assert_eq!(is_opencode_go(url), go, "{url}");
    }
    let mut client = Client::new("https://opencode.ai/zen/go/v1", None, "glm-5");
    assert!(client.opencode_go, "derived at construction");
    client.set_base_url("https://opencode.ai/zen/v1");
    assert!(!client.opencode_go, "and again on a switch, to Zen here");
}

/// A Go 429 `GoUsageLimitError` lands in the client's quota slot as the
/// limit it names, exhausted until the `Retry-After` — two hours away,
/// unclamped, where the retry delay is clamped — and the error is a usage
/// limit, so the turn stops instead of retrying a spent window.
#[tokio::test]
async fn a_go_usage_limit_refusal_fills_the_quota_slot_until_its_reset() {
    let before = now_unix();
    let (error, client) = refused_call(
        true,
        None,
        "Retry-After: 7200\r\n",
        go_refusal_body("5 hour"),
    )
    .await;
    let after = now_unix();

    assert_eq!(error.status, Some(429));
    assert_eq!(error.kind, ChatErrorKind::UsageLimit);
    assert!(
        error
            .message
            .contains("OpenCode Go 5 hour usage limit spent; resets in 2h"),
        "the message names the limit and the real wait: {}",
        error.message
    );
    assert!(
        !error.message.contains("retry-after"),
        "not the clamped retry delay: {}",
        error.message
    );
    assert!(
        error.message.ends_with(" — Go usage limit exceeded"),
        "OpenCode's own words close it: {}",
        error.message
    );
    let report = client.quota_report().expect("the refusal named its limit");
    assert_eq!(report.source, crate::UsageSource::TooManyRequests);
    assert!((before..=after).contains(&report.received_at));
    assert_eq!(report.pools.len(), 1);
    let pool = &report.pools[0];
    assert_eq!(pool.id, "5_hour");
    assert_eq!(pool.state, Some(crate::QuotaPoolState::Exhausted));
    let resets_at = pool.meters[0].resets_at.expect("a reset time");
    assert!(
        (before + 7_200..=after + 7_200).contains(&resets_at),
        "{resets_at} is the Retry-After from now, not the clamped retry delay"
    );
    assert!(!pool.lapsed(after), "spent until then");
    assert!(pool.lapsed(resets_at), "and clear from then on");
}

/// A limit that frees up within the retry ceiling (a rolling 5-hour window
/// about to roll) is still recorded, but stays a rate limit the retry loop
/// waits out, with the server's own delay.
#[tokio::test]
async fn a_go_limit_resetting_within_the_retry_ceiling_is_retried() {
    assert!(
        crate::MAX_BACKOFF >= Duration::from_secs(30),
        "the case below only means something while 30s is under the ceiling"
    );
    let (error, client) =
        refused_call(true, None, "Retry-After: 30\r\n", go_refusal_body("5 hour")).await;
    assert_eq!(error.kind, ChatErrorKind::Transient);
    assert_eq!(error.retry_after, Some(Duration::from_secs(30)));
    let report = client.quota_report().expect("the limit is still recorded");
    assert_eq!(report.pools[0].id, "5_hour");
}

/// A Go refusal with no reset time is a spent limit with nothing to wait
/// for: the turn stops, and the message says no reset.
#[tokio::test]
async fn a_go_limit_with_no_reset_time_stops_the_turn() {
    let (error, _) = refused_call(true, None, "", go_refusal_body("weekly")).await;
    assert_eq!(error.kind, ChatErrorKind::UsageLimit);
    assert!(
        error
            .message
            .ends_with("OpenCode Go weekly usage limit spent — Go usage limit exceeded"),
        "{}",
        error.message
    );
}

/// A limit spent while another is still held sits beside it: the refusal
/// names only its own limit, not that the earlier one has reset.
#[tokio::test]
async fn a_second_go_limit_refusal_keeps_the_limit_named_before() {
    let weekly = crate::go_quota::go_quota_from_refusal(&go_refusal_body("weekly"), None, 1)
        .expect("a Go refusal");
    let (_, client) = refused_call(
        true,
        Some(weekly),
        "Retry-After: 60\r\n",
        go_refusal_body("5 hour"),
    )
    .await;
    let ids: Vec<String> = client
        .quota_report()
        .expect("held")
        .pools
        .into_iter()
        .map(|p| p.id)
        .collect();
    assert_eq!(ids, ["weekly", "5_hour"]);
}

/// A 429 that is not a Go usage limit — an ordinary rate limit from the
/// same gateway — marks no limit and stays a retryable rate limit, even
/// when its metadata names a limit: the error type decides.
#[tokio::test]
async fn an_unrelated_429_from_go_marks_no_limit() {
    let body = json!({
        "type": "error",
        "error": {"type": "RateLimitError", "message": "Rate limit exceeded"},
        "metadata": {"limitName": "5 hour"},
    })
    .to_string();
    let held = crate::go_quota::go_quota_from_refusal(&go_refusal_body("weekly"), None, 1);
    let (error, client) = refused_call(true, held.clone(), "Retry-After: 30\r\n", body).await;
    assert_eq!(error.kind, ChatErrorKind::Transient);
    assert_eq!(client.quota_report(), held, "the slot is left as it was");
    let (_, client) = refused_call(
        true,
        None,
        "Retry-After: 30\r\n",
        "Too Many Requests".to_string(),
    )
    .await;
    assert_eq!(
        client.quota_report(),
        None,
        "a body that is not JSON marks nothing"
    );
}

/// The same refusal from any endpoint that is not Go — OpenCode Zen shares
/// Go's host and credential — is left to the ordinary classifier and marks
/// nothing: the report would describe the wrong account's windows.
#[tokio::test]
async fn a_go_refusal_from_an_endpoint_that_is_not_go_marks_no_limit() {
    let (error, client) = refused_call(
        false,
        None,
        "Retry-After: 7200\r\n",
        go_refusal_body("5 hour"),
    )
    .await;
    assert_eq!(error.kind, ChatErrorKind::Transient);
    assert_eq!(client.quota_report(), None);
}
