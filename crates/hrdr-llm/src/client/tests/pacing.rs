//! The per-provider admission gate as the client drives it: a 429 records the
//! provider's shared cool-down, and every other client on that provider sees
//! it before its next request.

use super::*;
use crate::pacing::DEFAULT_RATE_LIMIT_COOLDOWN;

/// What a client's 429 does to the provider's gate — a 429 returned over HTTP
/// records the cool-down its `Retry-After` named, for every client on that
/// provider, not only the one that was refused.
#[tokio::test]
async fn a_429_through_a_client_records_the_shared_cooldown_for_its_provider() {
    let base_url = serve_response_with_headers(
        "HTTP/1.1 429 Too Many Requests",
        "Retry-After: 7\r\n",
        "slow down",
    )
    .await;
    let refused = Client::new(base_url.clone(), None, "test-model");
    // Another agent on the same provider and credential: one gate, shared.
    let sibling = Client::new(base_url, None, "test-model");
    let gate = refused.provider_gate();
    assert!(gate.blocked_for().is_none());

    let error = refused
        .chat_stream(&[], &[])
        .await
        .err()
        .expect("the 429 surfaces as an error");
    assert!(crate::is_transient(&error), "{error:#}");

    let held = gate
        .blocked_for()
        .expect("the 429 must record the provider's cool-down");
    assert!(
        held > std::time::Duration::from_secs(6) && held <= std::time::Duration::from_secs(7),
        "the Retry-After of 7s is the cool-down, got {held:?}"
    );
    assert!(
        sibling.provider_gate().blocked_for().is_some(),
        "every request to that provider waits on the one shared cool-down"
    );
}

/// A 429 with no `Retry-After` still blocks the provider — for the default
/// cool-down — rather than leaving the next agent to discover the limit again.
#[tokio::test]
async fn a_429_without_retry_after_blocks_the_provider_for_the_default_cooldown() {
    let base_url = serve_response("HTTP/1.1 429 Too Many Requests", "slow down").await;
    let client = Client::new(base_url, None, "test-model");
    let gate = client.provider_gate();
    client
        .chat_stream(&[], &[])
        .await
        .err()
        .expect("the 429 surfaces as an error");
    let held = gate
        .blocked_for()
        .expect("a 429 with no Retry-After still blocks the provider");
    assert!(
        held > DEFAULT_RATE_LIMIT_COOLDOWN - std::time::Duration::from_millis(1)
            && held <= DEFAULT_RATE_LIMIT_COOLDOWN,
        "{held:?}"
    );
}

/// A rate limit delivered inside a 200 blocks the provider just like one
/// returned over HTTP — the stream wrapper records it at the seam every
/// backend's stream leaves through.
#[tokio::test]
async fn a_rate_limit_inside_the_stream_records_the_shared_cooldown() {
    let body = "data: {\"error\":{\"type\":\"rate_limit_error\",\"message\":\"slow down\"}}\n\n";
    let base_url = serve_response_with_headers("HTTP/1.1 200 OK", "Retry-After: 3\r\n", body).await;
    let client = Client::new(base_url, None, "test-model");
    let gate = client.provider_gate();
    let mut stream = client
        .chat_stream(&[], &[])
        .await
        .expect("a 200 opens the stream");
    let error = stream
        .next()
        .await
        .expect("the stream yields the error")
        .expect_err("the embedded error surfaces");
    assert!(crate::is_transient(&error), "{error:#}");
    let held = gate
        .blocked_for()
        .expect("a mid-stream rate limit records the provider's cool-down");
    assert!(
        held > std::time::Duration::from_secs(2) && held <= std::time::Duration::from_secs(3),
        "{held:?}"
    );
}

/// A spent account or a server error is not a rate limit: neither blocks the
/// provider for its neighbours.
#[tokio::test]
async fn a_spent_account_or_a_server_error_does_not_block_the_provider() {
    for (status, body) in [
        (
            "HTTP/1.1 429 Too Many Requests",
            r#"{"error":{"type":"insufficient_quota","message":"quota exceeded"}}"#,
        ),
        ("HTTP/1.1 500 Internal Server Error", "boom"),
    ] {
        let base_url = serve_response(status, body).await;
        let client = Client::new(base_url, None, "test-model");
        let gate = client.provider_gate();
        let error = client
            .chat_stream(&[], &[])
            .await
            .err()
            .expect("the refusal surfaces");
        assert!(!crate::is_context_overflow(&error), "{error:#}");
        assert!(
            gate.blocked_for().is_none(),
            "{status} must not block the provider: {error:#}"
        );
    }
}

/// A response whose headers report an exhausted window paces the provider's
/// gate, and only that provider's: a client on another endpoint is untouched.
#[tokio::test]
async fn the_response_headers_pace_only_the_reporting_providers_gate() {
    let body = "data: [DONE]\n\n";
    let reporting = serve_response_with_headers(
        "HTTP/1.1 200 OK",
        "x-ratelimit-remaining-requests: 0\r\nx-ratelimit-reset-requests: 20s\r\n",
        body,
    )
    .await;
    let client = Client::new(reporting, None, "test-model");
    let gate = client.provider_gate();
    let mut stream = client.chat_stream(&[], &[]).await.expect("opens");
    while stream.next().await.is_some() {}
    let held = gate
        .blocked_for()
        .expect("the reported exhausted window blocks the gate");
    assert!(
        held > std::time::Duration::from_secs(19) && held <= std::time::Duration::from_secs(20),
        "{held:?}"
    );

    let other = Client::new("http://127.0.0.1:9/v1", None, "test-model");
    assert!(other.provider_gate().blocked_for().is_none());
}

/// A rotating OAuth access token is refreshed into a new `api_key` mid-session.
/// Its provider's gate must survive that refresh: keyed by provider and
/// endpoint alone, so the new token keeps the cool-down, pacing and stagger the
/// old one had, and no fresh gate is left in the registry per token.
#[tokio::test]
async fn a_rotating_oauth_token_keeps_the_providers_gate_across_a_refresh() {
    let mut oauth = Client::new(
        "https://example.test/codex",
        Some("access-token-1".to_string()),
        "test-model",
    );
    oauth.set_provider_pacing(
        Some("rate-gate-oauth".to_string()),
        crate::GatePolicy::UNLIMITED,
    );
    oauth.set_oauth_key_rotates(true);
    let before = oauth.provider_gate();
    oauth.set_api_key(Some("access-token-2".to_string()));
    let after = oauth.provider_gate();
    assert!(
        std::sync::Arc::ptr_eq(&before, &after),
        "a token refresh must keep the provider's gate, not mint a new one"
    );

    // A stable (API-key) credential is the account: a different key is a
    // different gate.
    let mut stable = Client::new(
        "https://example.test/codex",
        Some("key-1".to_string()),
        "test-model",
    );
    stable.set_provider_pacing(
        Some("rate-gate-oauth".to_string()),
        crate::GatePolicy::UNLIMITED,
    );
    let first = stable.provider_gate();
    stable.set_api_key(Some("key-2".to_string()));
    assert!(
        !std::sync::Arc::ptr_eq(&first, &stable.provider_gate()),
        "a stable credential stays part of the gate key"
    );
}
