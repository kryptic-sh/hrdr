//! Mid-stream errors and their classification across the backends.

use super::*;

#[tokio::test]
async fn mid_stream_error_object_without_a_type_is_terminal() {
    // A server that sends a well-formed error object mid-stream, with no
    // [DONE] sentinel. Before the fix this deserialized as an empty
    // `ChatChunk` (every field `#[serde(default)]`) and the stream fell
    // through to the generic "incomplete stream" transient error,
    // swallowing the real message. An untyped error stays terminal.
    let body = "data: {\"error\":{\"message\":\"something broke\"}}\n\n";
    let base_url = serve_once(body).await;

    let client = Client::new(base_url, None, "test-model");
    let mut stream = client.chat_stream(&[], &[]).await.unwrap();
    let first = stream
        .next()
        .await
        .expect("stream must yield the error, not end silently");
    let err = first.expect_err("mid-stream error object must surface as Err");
    let chat_err = err
        .downcast_ref::<ChatError>()
        .expect("error must be a typed ChatError");
    assert_eq!(
        chat_err.kind,
        ChatErrorKind::Other,
        "an untyped mid-stream error must not be classified transient"
    );
    assert!(
        chat_err.message.contains("something broke"),
        "message must carry the server's text: {}",
        chat_err.message
    );
}

#[tokio::test]
async fn mid_stream_rate_limit_error_is_transient() {
    // Gateways (OpenRouter, LiteLLM) deliver overload as a typed mid-stream
    // error object. It must retry, matching the native Anthropic path.
    let body = "data: {\"error\":{\"type\":\"rate_limit_error\",\"message\":\"slow down\"}}\n\n";
    let base_url = serve_once(body).await;

    let client = Client::new(base_url, None, "test-model");
    let mut stream = client.chat_stream(&[], &[]).await.unwrap();
    let err = stream
        .next()
        .await
        .expect("stream must yield the error")
        .expect_err("typed error must surface as Err");
    let chat_err = err.downcast_ref::<ChatError>().expect("typed ChatError");
    assert_eq!(chat_err.kind, ChatErrorKind::Transient);
}

/// A gateway reports a refusal inside a 200. Its number says what the refusal was
/// as a response's status would; a vendor's own number does not.
#[tokio::test]
async fn a_mid_stream_error_http_code_is_its_status() {
    for (error, status, kind) in [
        (
            r#"{"code":402,"message":"add credits"}"#,
            Some(402),
            ChatErrorKind::Other,
        ),
        (
            r#"{"status":401,"message":"no key"}"#,
            Some(401),
            ChatErrorKind::Other,
        ),
        (
            r#"{"code":503,"message":"busy"}"#,
            Some(503),
            ChatErrorKind::Transient,
        ),
        (
            r#"{"code":1302,"message":"busy"}"#,
            None,
            ChatErrorKind::Other,
        ),
        (
            r#"{"code":1302,"status":402,"message":"add credits"}"#,
            Some(402),
            ChatErrorKind::Other,
        ),
        (
            r#"{"code":400,"message":"Invalid schema for function 'billing_report'"}"#,
            Some(400),
            ChatErrorKind::Other,
        ),
        (
            r#"{"type":"invalid_request_error","message":"Invalid schema for function 'billing_report'"}"#,
            None,
            ChatErrorKind::Other,
        ),
        (
            r#"{"code":400,"message":"Your credit balance is too low to access the API"}"#,
            Some(400),
            ChatErrorKind::UsageLimit,
        ),
        (
            r#"{"message":"You have insufficient credits to make this request","type":"invalid_request_error","code":"BAD_REQUEST"}"#,
            None,
            ChatErrorKind::UsageLimit,
        ),
        (
            r#"{"code":"400","message":"Invalid schema for function 'billing_report'"}"#,
            Some(400),
            ChatErrorKind::Other,
        ),
        (
            r#"{"code":403,"message":"Invalid schema for function 'billing_report'"}"#,
            Some(403),
            ChatErrorKind::Other,
        ),
        (
            r#"{"code":422,"message":"Invalid schema for function 'billing_report'"}"#,
            Some(422),
            ChatErrorKind::Other,
        ),
        (
            r#"{"code":429,"message":"Check your billing details"}"#,
            Some(429),
            ChatErrorKind::UsageLimit,
        ),
        (
            r#"{"code":"503","message":"busy"}"#,
            Some(503),
            ChatErrorKind::Transient,
        ),
        // 65536 + 402: cut to 16 bits it would read as a 402.
        (
            r#"{"code":65938,"message":"odd"}"#,
            None,
            ChatErrorKind::Other,
        ),
    ] {
        let base_url = serve_once(format!("data: {{\"error\":{error}}}\n\n")).await;
        let client = Client::new(base_url, None, "test-model");
        let mut stream = client.chat_stream(&[], &[]).await.unwrap();
        let failure = stream
            .next()
            .await
            .expect("stream must yield the error")
            .expect_err("an error object must surface as Err");
        let failure = failure.downcast_ref::<ChatError>().expect("typed");
        assert_eq!((failure.status, failure.kind), (status, kind), "{error}");
    }
}

#[tokio::test]
async fn explicit_null_error_field_does_not_abort_the_stream() {
    // Some proxies emit `"error": null` on healthy chunks. That must not be
    // read as an error.
    let body = "data: {\"error\":null,\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n\
                    data: [DONE]\n\n";
    let base_url = serve_once(body).await;

    let client = Client::new(base_url, None, "test-model");
    let mut stream = client.chat_stream(&[], &[]).await.unwrap();
    let chunk = stream
        .next()
        .await
        .expect("stream must yield the content chunk")
        .expect("null error field must not be treated as an error");
    assert_eq!(chunk.choices[0].delta.content.as_deref(), Some("hi"));
}

/// A hostile `data:` payload that fails to decode (up to 32 MiB by the SSE
/// cap) must not ride the error text whole: it is bounded to the same
/// 500-byte head truncation MCP's transport uses, tail omitted.
#[tokio::test]
async fn stream_decode_error_truncates_a_hostile_payload() {
    let payload = "data: {\"choices\":[{\"delta\":{\"content\":\"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAATAIL_SENTINEL_PAYLOAD_END";
    let base_url = serve_once(format!("{payload}\n\n")).await;

    let client = Client::new(base_url, None, "test-model");
    let mut stream = client.chat_stream(&[], &[]).await.unwrap();
    let err = stream
        .next()
        .await
        .expect("stream must yield the error")
        .expect_err("the unterminated delta must fail to decode");
    let msg = err.to_string();
    assert!(
        msg.contains("… [") && msg.contains("bytes omitted]"),
        "the error names the omission: {msg}"
    );
    assert!(
        !msg.contains("TAIL_SENTINEL_PAYLOAD_END"),
        "the payload's tail must be cut out of the error: {msg}"
    );
    assert!(
        msg.len() < 600,
        "the error stays bounded: {} bytes",
        msg.len()
    );
}

/// The `Retry-After` every [`stream_error`] mock answers with, in the two
/// forms the test needs it — the raw header line, and the delay the errors
/// it produces must carry. `stream_error` asserts they agree.
const MOCK_RETRY_AFTER_HEADER: &str = "Retry-After: 30\r\n";
const MOCK_RETRY_AFTER: std::time::Duration = std::time::Duration::from_secs(30);

/// Drive a canned SSE body through the real [`Client::chat_stream`] on a
/// forced backend and return the typed error the stream ended with.
///
/// The forced backend is what makes one helper serve all three: a mock bound
/// to `127.0.0.1` is `Backend::OpenAi` to [`detect_backend`], so the native
/// paths are unreachable from a test without it.
///
/// The response is a **200** carrying [`MOCK_RETRY_AFTER`] — the shape a
/// mid-stream rate limit arrives in, where the status never says "429" and
/// the header is the only place the server's requested delay can be read
/// from before the body is consumed.
async fn stream_error(backend: Backend, body: &'static str) -> ChatError {
    assert_eq!(
        MOCK_RETRY_AFTER_HEADER,
        format!("Retry-After: {}\r\n", MOCK_RETRY_AFTER.as_secs()),
        "the header the mock serves and the delay the assertions expect must be the same value"
    );
    let base_url =
        serve_response_with_headers("HTTP/1.1 200 OK", MOCK_RETRY_AFTER_HEADER, body).await;
    let mut client = Client::new(base_url, Some("test-key".to_string()), "test-model");
    client.set_backend_for_test(backend);
    let mut stream = client
        .chat_stream(&[ChatMessage::user("hi")], &[])
        .await
        .expect("the mock server answers 200");
    let mut last = None;
    while let Some(item) = stream.next().await {
        if let Err(e) = item {
            last = Some(e);
        }
    }
    let err = last.expect("the stream must have terminated with an error");
    let typed = err
        .downcast_ref::<ChatError>()
        .unwrap_or_else(|| panic!("error must be a typed ChatError, got: {err:#}"));
    ChatError {
        status: typed.status,
        retry_after: typed.retry_after,
        kind: typed.kind,
        message: typed.message.clone(),
    }
}

/// The same failure, delivered mid-stream by each backend,
/// must reach hrdr-agent's retry loop as the same [`ChatErrorKind`] — that
/// kind is the entire difference between backing off and abandoning the
/// turn, and a user switching providers should not get a different answer to
/// "is this worth retrying".
///
/// Every backend is tested against this alone elsewhere; nothing compares
/// them, and the classifiers have nothing in common but their output.
/// The OpenAI one (in `Client::chat_stream` above) substring-matches
/// `type`/`code` *and* runs a numeric `code`/`status` through
/// [`classify_status`]; `anthropic::map_event` matches three exact type
/// names; `codex::classify_codex_error` matches a four-code allowlist. Three
/// shapes agreeing today is a coincidence a table has to hold in place.
///
/// The last situation is a **divergence**, kept in the table rather than
/// dropped: a rate limit that names itself only by numeric HTTP status
/// inside the error object is retryable on OpenAI and terminal on the other
/// two, because only the OpenAI classifier reads a number there. The
/// gateways that emit that shape (OpenRouter, LiteLLM) are OpenAI-shaped, so
/// nothing is known to hit it on the native paths — but the asymmetry is
/// real and this is where it is recorded.
///
/// Also asserted, and the reason `retry_after` is in the loop below: every
/// mid-stream error carries the streaming response's own `Retry-After`
/// ([`MOCK_RETRY_AFTER`], which the mock serves on the 200 the body arrives
/// in). Each backend reads that header once, before the body is consumed,
/// and hands it to every `ChatError` its stream can end with — the literals
/// in `Client::chat_stream`, `anthropic::map_event`'s `"error"` arm, and
/// `codex::map_event`'s two. This used to be hardcoded `None` on all three,
/// so a rate limit delivered mid-stream was retried on hrdr's own backoff
/// instead of the delay the server asked for; the header is only half the
/// fix, since a gateway that names its delay in the message text alone is
/// caught by `retry::retry_after_hint`'s text scan instead.
#[tokio::test]
async fn one_failure_classifies_the_same_on_all_three_backends() {
    for (situation, backend, body, expected) in [
        (
            "rate limit",
            Backend::OpenAi,
            "data: {\"error\":{\"type\":\"rate_limit_exceeded\",\"message\":\"rate limit reached\"}}\n\n",
            ChatErrorKind::Transient,
        ),
        (
            "rate limit",
            Backend::Anthropic,
            "event: error\n\
                 data: {\"type\":\"error\",\"error\":{\"type\":\"rate_limit_error\",\"message\":\"rate limit reached\"}}\n\n",
            ChatErrorKind::Transient,
        ),
        (
            "rate limit",
            Backend::Responses,
            "event: error\n\
                 data: {\"type\":\"error\",\"code\":\"rate_limit_exceeded\",\"message\":\"rate limit reached\"}\n\n",
            ChatErrorKind::Transient,
        ),
        (
            "server overload",
            Backend::OpenAi,
            "data: {\"error\":{\"type\":\"server_error\",\"message\":\"upstream overloaded\"}}\n\n",
            ChatErrorKind::Transient,
        ),
        (
            "server overload",
            Backend::Anthropic,
            "event: error\n\
                 data: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"upstream overloaded\"}}\n\n",
            ChatErrorKind::Transient,
        ),
        (
            "server overload",
            Backend::Responses,
            "event: error\n\
                 data: {\"type\":\"error\",\"code\":\"server_is_overloaded\",\"message\":\"upstream overloaded\"}\n\n",
            ChatErrorKind::Transient,
        ),
        (
            "bad credential",
            Backend::OpenAi,
            "data: {\"error\":{\"type\":\"invalid_request_error\",\"code\":\"invalid_api_key\",\"message\":\"Incorrect API key\"}}\n\n",
            ChatErrorKind::Other,
        ),
        (
            "bad credential",
            Backend::Anthropic,
            "event: error\n\
                 data: {\"type\":\"error\",\"error\":{\"type\":\"authentication_error\",\"message\":\"Incorrect API key\"}}\n\n",
            ChatErrorKind::Other,
        ),
        (
            "bad credential",
            Backend::Responses,
            "event: error\n\
                 data: {\"type\":\"error\",\"code\":\"invalid_api_key\",\"message\":\"Incorrect API key\"}\n\n",
            ChatErrorKind::Other,
        ),
        // The divergence. Identical situation to the first three rows, said
        // with a number instead of a name.
        (
            "rate limit named only by HTTP status",
            Backend::OpenAi,
            "data: {\"error\":{\"code\":429,\"message\":\"rate limit reached\"}}\n\n",
            ChatErrorKind::Transient,
        ),
        (
            "rate limit named only by HTTP status",
            Backend::Anthropic,
            // Terminal, not Transient: `map_event` reads `error.type` and
            // nothing else, so a bare 429 is an unrecognized error.
            "event: error\n\
                 data: {\"type\":\"error\",\"error\":{\"status\":429,\"message\":\"rate limit reached\"}}\n\n",
            ChatErrorKind::Other,
        ),
        (
            "rate limit named only by HTTP status",
            Backend::Responses,
            // Terminal for a second, different reason: the code is read with
            // `as_str`, so a JSON *number* is not a code at all.
            "event: error\n\
                 data: {\"type\":\"error\",\"code\":429,\"message\":\"rate limit reached\"}\n\n",
            ChatErrorKind::Other,
        ),
        // Spent quota/billing: terminal, whatever the code says — even
        // `rate_limit_exceeded`/`rate_limit_error`, whose type alone would
        // have made them retryable. Only explicit usage wording counts
        // (`insufficient_quota`, billing, credit/spend caps); the Codex row
        // below shows a bare "usage quota" message no longer does.
        (
            "usage limit",
            Backend::OpenAi,
            "data: {\"error\":{\"type\":\"insufficient_quota\",\"message\":\"You exceeded your current quota\"}}\n\n",
            ChatErrorKind::UsageLimit,
        ),
        (
            "usage limit",
            Backend::Anthropic,
            "event: error\n\
                 data: {\"type\":\"error\",\"error\":{\"type\":\"rate_limit_error\",\"message\":\"Your credit balance is too low to access the API\"}}\n\n",
            ChatErrorKind::UsageLimit,
        ),
        // The mirror image: a `rate_limit_exceeded` whose message only
        // names "usage quota" (no billing / credit / spend /
        // insufficient_quota marker) is a rate limit, not a spent cap.
        (
            "rate limit with quota wording",
            Backend::Responses,
            "event: error\n\
                 data: {\"type\":\"error\",\"code\":\"rate_limit_exceeded\",\"message\":\"you have reached your usage quota\"}\n\n",
            ChatErrorKind::Transient,
        ),
    ] {
        // The server's own message text for this situation; every payload in
        // the table above carries one of them verbatim. A situation whose
        // rows carry different messages (the usage-limit rows) lists all of
        // them and matches any.
        let needle: &[&str] = match situation {
            "rate limit" | "rate limit named only by HTTP status" => &["rate limit reached"],
            "rate limit with quota wording" => &["you have reached your usage quota"],
            "server overload" => &["upstream overloaded"],
            "bad credential" => &["Incorrect API key"],
            "usage limit" => &[
                "You exceeded your current quota",
                "Your credit balance is too low",
            ],
            other => panic!("no expected message text for {other:?}"),
        };
        let err = stream_error(backend, body).await;
        // Checked before the kind, because it is what stops half this table
        // passing for the wrong reason: a body whose error object went
        // unrecognized runs off the end of the stream, and every backend's
        // missing-terminator error is *also* Transient with no
        // `retry_after`. Every row's payload carries the server's message,
        // so the message is what proves the error came from the classifier.
        assert!(
            !err.message.contains("incomplete stream"),
            "{situation} on {backend:?} fell through to the truncation error \
                 instead of being classified: {}",
            err.message
        );
        assert!(
            needle.iter().any(|n| err.message.contains(n)),
            "{situation} on {backend:?} lost the server's message ({needle:?}): {}",
            err.message
        );
        assert_eq!(
            err.kind, expected,
            "{situation} on {backend:?} classified {:?}, expected {expected:?}: {}",
            err.kind, err.message
        );
        assert_eq!(
            err.retry_after,
            Some(MOCK_RETRY_AFTER),
            "{situation} on {backend:?} dropped the response's Retry-After, so the \
                 retry loop falls back to hrdr's own backoff instead of the delay the \
                 server asked for: {}",
            err.message
        );
    }
}
