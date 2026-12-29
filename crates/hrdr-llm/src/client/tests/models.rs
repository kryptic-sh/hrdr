//! The `/v1/models` listing and the context-window probe.

use super::*;

/// The context-window probe (`get_json`) must not buffer an oversized body
/// whole: anything past the 1 MiB structured cap comes back as `None`
/// (best-effort), never an unbounded allocation.
#[tokio::test]
async fn oversized_probe_body_is_dropped_not_buffered() {
    let payload = format!(
        "{{\"a\":\"{}\"}}",
        "x".repeat(MAX_STRUCTURED_JSON_BYTES + 64 * 1024)
    );
    let base_url = serve_once(payload).await;

    let client = Client::new(&base_url, None, "test-model");
    assert!(
        client
            .get_json(&format!("{base_url}/props"))
            .await
            .is_none(),
        "an oversized probe body must read as None, not a buffered Value"
    );
}

/// Serve one canned JSON body (with `Connection: close`, so the client reads
/// to EOF) — enough to drive the `/v1/models` context probe.
async fn serve_json_once(body: &'static str) -> String {
    use tokio::io::{
        AsyncReadExt,
        AsyncWriteExt,
    };
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let Ok((mut stream, _)) = listener.accept().await else {
            return;
        };
        let mut tmp = [0u8; 4096];
        let _ = stream.read(&mut tmp).await;
        let resp = format!(
            "HTTP/1.1 200 OK\r\n\
                 Content-Type: application/json\r\n\
                 Content-Length: {}\r\n\
                 Connection: close\r\n\
                 \r\n\
                 {body}",
            body.len()
        );
        let _ = stream.write_all(resp.as_bytes()).await;
    });
    format!("http://127.0.0.1:{port}/v1")
}

/// A multi-entry `/v1/models` with no id match must yield `None`, not the
/// first entry's window. Verified live: OpenRouter returns 364 entries whose
/// first is an unrelated 1M-context model, so the old `data.first()` fallback
/// gave any typo or alias a 1M window — and since this probe outranks the
/// models.dev catalog, the agent would never compact.
#[tokio::test]
async fn multi_entry_models_list_without_a_match_yields_none() {
    let body = r#"{"data":[
            {"id":"qwen/qwen3.7-flash","context_length":1000000},
            {"id":"anthropic/claude-opus-5","context_length":1000000}
        ]}"#;
    let base_url = serve_json_once(body).await;
    let client = Client::new(base_url, None, "anthropic/claude-opus-5-typo");
    assert_eq!(client.context_from_models().await, None);
}

/// The same list *with* a match still answers from the matching entry.
#[tokio::test]
async fn multi_entry_models_list_reads_the_matching_entry() {
    let body = r#"{"data":[
            {"id":"qwen/qwen3.7-flash","context_length":1000000},
            {"id":"anthropic/claude-haiku-4-5","context_length":200000}
        ]}"#;
    let base_url = serve_json_once(body).await;
    let client = Client::new(base_url, None, "anthropic/claude-haiku-4-5");
    assert_eq!(client.context_from_models().await, Some(200_000));
}

/// The single-entry fallback the rule was written for still works: a local
/// server (llama.cpp / vLLM) advertising one model under a name the config
/// may not spell the same way.
#[tokio::test]
async fn single_entry_models_list_still_falls_back() {
    let body = r#"{"data":[{"id":"/models/qwen3-30b.gguf","max_model_len":32768}]}"#;
    let base_url = serve_json_once(body).await;
    let client = Client::new(base_url, None, "qwen3-30b");
    assert_eq!(client.context_from_models().await, Some(32_768));
}

#[test]
fn reads_common_context_fields() {
    // vLLM
    assert_eq!(context_field(&json!({"max_model_len": 32768})), Some(32768));
    // LM Studio
    assert_eq!(
        context_field(&json!({"max_context_length": 8192})),
        Some(8192)
    );
    // llama.cpp /props
    assert_eq!(context_field(&json!({"n_ctx": 4096})), Some(4096));
    // numeric string
    assert_eq!(
        context_field(&json!({"context_window": "16384"})),
        Some(16384)
    );
    // nothing recognizable (e.g. OpenAI/infr)
    assert_eq!(context_field(&json!({"id": "m", "object": "model"})), None);
    // non-positive is ignored
    assert_eq!(context_field(&json!({"n_ctx": 0})), None);
}

/// Anthropic's own `/v1/models` publishes the window as `max_input_tokens`,
/// alongside a `max_tokens` that is the *output* cap — reading that as the
/// window would understate it ~8×, so only the former counts.
#[test]
fn reads_anthropic_max_input_tokens_not_max_tokens() {
    let entry = json!({
        "id": "claude-opus-5",
        "max_input_tokens": 1_000_000,
        "max_tokens": 128_000,
        "capabilities": { "image_input": { "supported": true } },
    });
    assert_eq!(context_field(&entry), Some(1_000_000));
    assert_eq!(context_field(&json!({"max_tokens": 128_000})), None);
}

/// OpenRouter nests a second copy of the window under `top_provider`; it is
/// the fallback when the top-level keys miss.
#[test]
fn reads_openrouter_top_provider_context_length() {
    assert_eq!(
        context_field(&json!({
            "id": "anthropic/claude-opus-5",
            "top_provider": { "context_length": 1_000_000, "max_completion_tokens": 128_000 },
        })),
        Some(1_000_000)
    );
    // A top-level value still wins over the nested copy.
    assert_eq!(
        context_field(&json!({
            "context_length": 200_000,
            "top_provider": { "context_length": 1_000_000 },
        })),
        Some(200_000)
    );
}

#[test]
fn json_u32_parses_numeric_string() {
    assert_eq!(json_u32(&json!("1234")), Some(1234u32));
    assert_eq!(json_u32(&json!("0")), Some(0u32));
}

#[test]
fn json_u32_negative_string_is_none() {
    // A negative numeric string must not parse to a valid u32.
    assert_eq!(json_u32(&json!("-1")), None);
}

#[test]
fn json_u32_u64_overflow_is_none() {
    // A JSON number > u32::MAX cannot be represented; must return None.
    let big = serde_json::Value::Number(serde_json::Number::from(u64::from(u32::MAX) + 1));
    assert_eq!(json_u32(&big), None);
}

#[test]
fn context_field_string_zero_is_filtered() {
    // "0" parses as u32 0 but is filtered out by the `> 0` guard.
    assert_eq!(context_field(&json!({"n_ctx": "0"})), None);
}

#[test]
fn context_field_empty_object_is_none() {
    assert_eq!(context_field(&json!({})), None);
}

/// A server claiming an implausibly large window is clamped to the sanity
/// ceiling; an ordinary window passes through untouched.
#[test]
fn context_field_clamps_absurd_advertisements() {
    assert_eq!(
        context_field(&json!({"max_model_len": 4_000_000_000u64})),
        Some(MAX_ADVERTISED_CONTEXT)
    );
    assert_eq!(
        context_field(&json!({"max_model_len": 128_000})),
        Some(128_000)
    );
}
