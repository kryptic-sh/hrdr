//! What `chat_stream` puts on the wire, read back off a capturing server.

use super::*;

/// Serve one canned SSE body like [`serve_once`], but hand the **request**
/// back: the returned handle resolves to the raw request headers plus the
/// JSON hrdr actually put on the wire. `serve_once` reads the request only
/// to drain the socket and then discards it, and what the tests below are
/// about is a request field (or header).
async fn serve_once_capturing(
    body: &'static str,
) -> (String, tokio::task::JoinHandle<(serde_json::Value, String)>) {
    use tokio::io::{
        AsyncReadExt,
        AsyncWriteExt,
    };
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("the client connects");
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let headers_end = loop {
            let n = stream.read(&mut tmp).await.expect("reading the request");
            assert_ne!(n, 0, "the client closed before sending its headers");
            buf.extend_from_slice(&tmp[..n]);
            if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break p + 4;
            }
        };
        let content_len: usize = String::from_utf8_lossy(&buf[..headers_end])
            .lines()
            .find_map(|l| {
                l.to_ascii_lowercase()
                    .strip_prefix("content-length:")
                    .map(|v| v.trim().parse::<usize>().unwrap_or(0))
            })
            .expect("a POST body carries Content-Length");
        let mut request = buf[headers_end..].to_vec();
        while request.len() < content_len {
            let n = stream
                .read(&mut tmp)
                .await
                .expect("reading the request body");
            assert_ne!(n, 0, "the client closed mid-body");
            request.extend_from_slice(&tmp[..n]);
        }
        let resp = format!(
            "HTTP/1.1 200 OK\r\n\
                 Content-Type: text/event-stream\r\n\
                 Connection: close\r\n\
                 \r\n\
                 {body}"
        );
        let _ = stream.write_all(resp.as_bytes()).await;
        let headers = String::from_utf8_lossy(&buf[..headers_end]).into_owned();
        let body = serde_json::from_slice(&request).expect("the request body is JSON");
        (body, headers)
    });
    (format!("http://127.0.0.1:{port}/v1"), handle)
}

const MINIMAL_CODEX_STREAM: &str = "event: response.completed\n\
         data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n";

#[tokio::test]
async fn responses_lite_flag_sets_codex_header_and_wire_framing() {
    let (url, request) = serve_once_capturing(MINIMAL_CODEX_STREAM).await;
    let mut client = Client::new(url, Some("token".to_string()), "gpt-6-astra");
    client.set_backend_for_test(Backend::Responses);
    client.set_responses_lite(true);
    client.set_effort(Some("ultra".to_string()));
    client.set_ultra_effort_override(Some("xhigh".to_string()));
    client.set_params(crate::RequestParams {
        max_tokens: Some(4096),
        ..Default::default()
    });
    client.set_prompt_cache_key(Some("cache-key".to_string()));
    let tools = [ToolDef::function(
        "read",
        "read a file",
        serde_json::json!({"type": "object"}),
    )];
    let mut stream = client
        .chat_stream(
            &[ChatMessage::system("base"), ChatMessage::user("go")],
            &tools,
        )
        .await
        .unwrap();
    while let Some(item) = stream.next().await {
        item.unwrap();
    }

    let (body, headers) = request.await.expect("the server captured the request");
    assert!(
        headers
            .to_ascii_lowercase()
            .contains("x-openai-internal-codex-responses-lite: true\r\n")
    );
    assert_eq!(body["parallel_tool_calls"], false);
    assert_eq!(
        body["include"],
        serde_json::json!(["reasoning.encrypted_content"])
    );
    assert_eq!(body["reasoning"]["effort"], "xhigh");
    assert!(!body.to_string().contains("ultra"), "{body}");
    assert_eq!(client.effort(), Some("ultra"));
    assert!(body.get("instructions").is_none());
    assert!(body.get("tools").is_none());
    assert_eq!(body["input"][0]["type"], "additional_tools");
    assert_eq!(body["max_output_tokens"], 4096);
    assert_eq!(body["prompt_cache_key"], "cache-key");
}

/// The shortest Anthropic stream that ends cleanly — the two tests below
/// assert on the REQUEST, so the response only has to let `chat_stream` run
/// to completion without an error of its own.
const MINIMAL_ANTHROPIC_STREAM: &str = "event: message_start\n\
         data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":1}}}\n\n\
         event: message_stop\n\
         data: {\"type\":\"message_stop\"}\n\n";

/// [`Client::anthropic_max_tokens`] and its [`ANTHROPIC_MAX_TOKENS`]
/// fallback, asserted where it lands: the `max_tokens` the Messages API
/// requires on every request.
///
/// `max_output_cached` answers `None` in two situations that share this one
/// branch — no catalog on disk (a first run, or offline) and a catalog that
/// does not list the model. Naming a model no catalog can list is what
/// reaches that branch on *any* machine, a developer box with a warm cache
/// included, without setting `HRDR_MODELS_PATH` or redirecting the XDG cache
/// dir: both are process-global and would leak into every other test in this
/// binary. The warm path is therefore not asserted here at all; the
/// resolution rules it uses are covered purely by `catalog`'s
/// `lookup_max_output_prefers_provider_then_smallest`.
#[tokio::test]
async fn an_uncatalogued_model_sends_the_fallback_max_tokens() {
    let (url, request) = serve_once_capturing(MINIMAL_ANTHROPIC_STREAM).await;
    let mut client = Client::new(url, Some("test-key".to_string()), "no-such-model-8c1f");
    client.set_backend_for_test(Backend::Anthropic);
    assert_eq!(client.anthropic_max_tokens(), ANTHROPIC_MAX_TOKENS);

    let mut stream = client
        .chat_stream(&[ChatMessage::user("hi")], &[])
        .await
        .expect("the mock server answers 200");
    while stream.next().await.is_some() {}

    let (body, _headers) = request.await.expect("the server captured the request");
    // Spelled as a literal on purpose. Written as `ANTHROPIC_MAX_TOKENS`
    // this assertion would follow the constant anywhere it went, and the
    // constant's VALUE is the thing that hurts: every Anthropic reply capped
    // at 8192 against models that allow 64k-128k, with the manual thinking
    // budget scaled out of the same number, and no error to show for it.
    assert_eq!(body["max_tokens"], 8192, "{body}");
}

/// The other half of `params.max_tokens.unwrap_or_else(…)`: a configured cap
/// must reach the wire untouched. Without this, dropping the `unwrap_or_else`
/// and always calling [`Client::anthropic_max_tokens`] would keep the test
/// above green while silently overriding what the user asked for.
#[tokio::test]
async fn a_configured_max_tokens_wins_over_the_fallback() {
    let (url, request) = serve_once_capturing(MINIMAL_ANTHROPIC_STREAM).await;
    let mut client = Client::new(url, Some("test-key".to_string()), "no-such-model-8c1f");
    client.set_backend_for_test(Backend::Anthropic);
    client.set_params(crate::RequestParams {
        max_tokens: Some(4321),
        ..Default::default()
    });

    let mut stream = client
        .chat_stream(&[ChatMessage::user("hi")], &[])
        .await
        .expect("the mock server answers 200");
    while stream.next().await.is_some() {}

    let (body, _headers) = request.await.expect("the server captured the request");
    assert_eq!(body["max_tokens"], 4321, "{body}");
}

/// With no graft to apply — default cache mode, no `prompt_cache_key`, not
/// DeepSeek — the OpenAI request serializes straight from `ChatRequest` to
/// bytes (the fast path in `chat_stream`), so the wire body is the request
/// verbatim, with no intermediate `Value` tree. Asserted against a
/// re-built request, so a fast path that dropped a field or changed the
/// `include_usage` flag goes red. Also pins the `Content-Type` the request
/// carries: `.body(bytes)` sends no header of its own, and an
/// OpenAI-compatible endpoint answers a JSON body without
/// `Content-Type: application/json` with a 415 (the regression this test
/// guards).
#[tokio::test]
async fn the_no_graft_openai_request_is_the_request_serialized_verbatim() {
    let stream_body = "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n\
                           data: [DONE]\n\n";
    let (url, request) = serve_once_capturing(stream_body).await;
    let msgs = vec![ChatMessage::user("hi")];
    let client = Client::new(url, None, "fast-path-test");
    // Default client: CacheMode::Off, no prompt-cache key, not DeepSeek.

    let mut stream = client.chat_stream(&msgs, &[]).await.unwrap();
    while stream.next().await.is_some() {}

    let (body, headers) = request.await.expect("the server captured the request");
    let headers = headers.to_ascii_lowercase();
    assert!(
        headers.contains("content-type: application/json"),
        "the JSON chat request must carry Content-Type: application/json, or \
             OpenAI-compatible endpoints answer 415: {headers}"
    );
    let expected =
        serde_json::to_value(client.request(Some("fast-path-test".into()), &msgs, &[], true))
            .unwrap();
    assert_eq!(
        body, expected,
        "the wire body is the request serialized as-is"
    );
}

/// The graft path still routes through `body_json`: with a graft in force,
/// the fast path must not run, or the graft would be missing from the wire.
/// Ephemeral cache is used here because the other grafts are gated on the
/// endpoint (`prompt_cache_key` only goes to OpenAI's hosts; the
/// `reasoning_content` replay needs a DeepSeek model or host) — cache
/// breakpoints apply to every host.
#[tokio::test]
async fn a_graft_reaches_the_wire_through_body_json() {
    let stream_body = "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n\
                           data: [DONE]\n\n";
    let (url, request) = serve_once_capturing(stream_body).await;
    let mut client = Client::new(url, None, "fast-path-test");
    client.set_cache(CacheMode::Ephemeral);

    let mut stream = client
        .chat_stream(
            &[ChatMessage::system("be brief"), ChatMessage::user("hi")],
            &[],
        )
        .await
        .unwrap();
    while stream.next().await.is_some() {}

    let (body, _headers) = request.await.expect("the server captured the request");
    let messages = body["messages"].as_array().expect("messages on the wire");
    let blocks_carry_cache = messages
        .iter()
        .flat_map(|m| m["content"].as_array().into_iter().flatten())
        .any(|b| b.get("cache_control").is_some());
    assert!(
        blocks_carry_cache,
        "the cache breakpoint graft reached the wire: {body}"
    );
}

/// Body builders given `tools: &[]` over a tool-free (flattened) history omit
/// `tools` and `tool_choice` and emit no tool blocks. Codex Responses Lite is
/// the one documented exception to a bare body: it always carries an
/// `input[0]` `additional_tools` envelope whose `tools` array is empty here.
#[test]
fn body_builders_omit_tools_and_tool_choice_for_tool_free_requests() {
    let messages = vec![
        ChatMessage::system("instructions"),
        ChatMessage::user("read data.txt"),
        ChatMessage::assistant("Earlier I read a file."),
        ChatMessage::user("[tool result] file contents"),
        ChatMessage::user("summarize"),
    ];

    let openai = openai_body(&messages);
    assert!(openai.get("tools").is_none(), "{openai}");
    assert!(openai.get("tool_choice").is_none(), "{openai}");

    let anthropic = crate::anthropic::build_body(
        "claude-sonnet-4-6",
        1024,
        None,
        None,
        None,
        &[],
        CacheMode::Off,
        false,
        None,
        &messages,
        &[],
    );
    assert!(anthropic.get("tools").is_none(), "{anthropic}");
    assert!(anthropic.get("tool_choice").is_none(), "{anthropic}");

    let codex = crate::codex::build_body("gpt-5.5", None, None, None, None, None, &messages, &[]);
    assert!(codex.get("tools").is_none(), "{codex}");
    assert!(codex.get("tool_choice").is_none(), "{codex}");

    for (label, body) in [
        ("openai", &openai),
        ("anthropic", &anthropic),
        ("codex", &codex),
    ] {
        let text = body.to_string();
        for forbidden in ["tool_calls", "tool_use", "tool_result"] {
            assert!(
                !text.contains(forbidden),
                "{label} body must carry no {forbidden} with empty tools: {text}"
            );
        }
    }
}

#[tokio::test]
async fn codex_responses_lite_empty_tools_envelope_carries_no_functions() {
    let (base_url, request) = serve_once_capturing(MINIMAL_CODEX_STREAM).await;
    let mut client = Client::new(base_url, Some("key".to_string()), "gpt-5.5");
    client.set_backend_for_test(Backend::Responses);
    client.set_responses_lite(true);
    let mut stream = client
        .chat_stream(&[ChatMessage::user("summarize")], &[])
        .await
        .expect("the mock answers 200");
    while stream.next().await.is_some() {}

    let (body, headers) = request.await.expect("the server captured the request");
    assert!(
        headers
            .to_ascii_lowercase()
            .contains("x-openai-internal-codex-responses-lite: true\r\n")
    );
    assert!(body.get("tools").is_none(), "{body}");
    assert!(body.get("tool_choice").is_none(), "{body}");
    assert_eq!(body["input"][0]["type"], "additional_tools");
    assert_eq!(
        body["input"][0]["tools"],
        serde_json::json!([]),
        "Responses Lite always wraps tools in additional_tools; with none it is empty: {body}"
    );
    assert_eq!(body["parallel_tool_calls"], false);
}
