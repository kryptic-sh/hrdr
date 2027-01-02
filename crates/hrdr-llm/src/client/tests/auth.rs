//! Request headers: credentials, extra headers and gateway session ids.

use super::*;

#[test]
fn auth_header_names_match_case_insensitively() {
    for name in [
        "Authorization",
        "authorization",
        "AUTHORIZATION",
        "x-api-key",
        "X-API-Key",
        "api-key",
        "Api-Key",
    ] {
        assert!(is_auth_header_name(name), "{name} must count as auth");
    }
    // Headers that merely look adjacent are not auth and must pass through.
    for name in [
        "anthropic-version",
        "ChatGPT-Account-Id",
        "x-api-key-id",
        "proxy-authorization",
    ] {
        assert!(!is_auth_header_name(name), "{name} must not count as auth");
    }
}

#[test]
fn extra_headers_cannot_duplicate_or_forge_the_credential() {
    let mut client = Client::new(
        "https://api.openai.com/v1",
        Some("real-key".to_string()),
        "gpt-4o",
    );
    client.set_headers(vec![
        ("Authorization".to_string(), "Bearer forged".to_string()),
        (
            "authorization".to_string(),
            "Bearer forged-lower".to_string(),
        ),
        ("X-API-Key".to_string(), "forged".to_string()),
        ("api-key".to_string(), "forged".to_string()),
        ("ChatGPT-Account-Id".to_string(), "acct-1".to_string()),
    ]);
    let req = client
        .auth(client.http.post(client.url("chat/completions")))
        .build()
        .expect("request builds");

    // `header()` appends, so a leaked auth entry would show up as a second
    // value here — the real credential must be the only one.
    let auth: Vec<_> = req.headers().get_all("authorization").iter().collect();
    assert_eq!(auth.len(), 1, "exactly one Authorization header");
    assert_eq!(auth[0].to_str().unwrap(), "Bearer real-key");
    assert!(req.headers().get("x-api-key").is_none());
    assert!(req.headers().get("api-key").is_none());
    // A non-auth extra header still rides along untouched.
    assert_eq!(
        req.headers()
            .get("chatgpt-account-id")
            .unwrap()
            .to_str()
            .unwrap(),
        "acct-1"
    );
}

#[test]
fn opencode_requests_carry_the_session_id_header() {
    // The OpenCode gateway (Zen and Go, both on opencode.ai) requires
    // `x-opencode-session` on every request since 2026-09-06 — without it
    // requests may error, and the gateway cannot group a conversation for
    // session affinity and prompt caching.
    let mut client = Client::new(
        "https://opencode.ai/zen/go/v1",
        Some("sk-oc".to_string()),
        "deepseek-v4-flash",
    );
    // No session id installed → no header: a client that was never told
    // its conversation id must not invent one on the wire.
    let req = client
        .auth(client.http.post(client.url("chat/completions")))
        .build()
        .expect("request builds");
    assert!(
        req.headers().get("x-opencode-session").is_none(),
        "no session id set, no header sent"
    );

    client.set_session_id(Some("fix-login".to_string()));
    // Both OpenCode hosts carry it; a non-OpenCode endpoint never does.
    for base in [
        "https://opencode.ai/zen/v1",
        "https://opencode.ai/zen/go/v1",
    ] {
        client.set_base_url(base.to_string());
        let req = client
            .auth(client.http.post(client.url("chat/completions")))
            .build()
            .expect("request builds");
        assert_eq!(
            req.headers()
                .get("x-opencode-session")
                .expect("session header present")
                .to_str()
                .unwrap(),
            "fix-login",
            "x-opencode-session on {base}"
        );
    }
    client.set_base_url("https://api.openai.com/v1".to_string());
    let req = client
        .auth(client.http.post(client.url("chat/completions")))
        .build()
        .expect("request builds");
    assert!(
        req.headers().get("x-opencode-session").is_none(),
        "a non-OpenCode endpoint must not receive the conversation id"
    );
}

#[test]
fn a_configured_session_header_wins_over_the_clients() {
    // An operator-set `x-opencode-session` (provider config) is deliberate;
    // appending the client's own alongside it would be ambiguous — two
    // same-named headers and no way to know which a server honours.
    let mut client = Client::new(
        "https://opencode.ai/zen/v1",
        Some("sk-oc".to_string()),
        "grok-code",
    );
    client.set_headers(vec![(
        "x-opencode-session".to_string(),
        "operator".to_string(),
    )]);
    client.set_session_id(Some("client".to_string()));
    let req = client
        .auth(client.http.post(client.url("chat/completions")))
        .build()
        .expect("request builds");
    let got: Vec<_> = req.headers().get_all("x-opencode-session").iter().collect();
    assert_eq!(got.len(), 1, "exactly one x-opencode-session header");
    assert_eq!(got[0].to_str().unwrap(), "operator");
}

#[test]
fn command_code_requests_carry_the_session_id_header() {
    let cc = "https://api.commandcode.ai/provider/v1";
    let mut client = Client::new(cc, Some("cc-key".to_string()), "gpt-5");
    // No session id installed -> no header: the client never invents one.
    // `post_bytes` is the production chat-completions request builder.
    let req = client
        .post_bytes(b"{}".to_vec())
        .build()
        .expect("request builds");
    assert!(
        req.headers().get("CommandCode-Session-Id").is_none(),
        "no session id set, no CommandCode-Session-Id sent"
    );

    client.set_session_id(Some("sess-abc".to_string()));
    let req = client
        .post_bytes(b"{}".to_vec())
        .build()
        .expect("request builds");
    assert_eq!(req.url().path(), "/provider/v1/chat/completions");
    let got: Vec<_> = req
        .headers()
        .get_all("CommandCode-Session-Id")
        .iter()
        .collect();
    assert_eq!(got.len(), 1, "exactly one CommandCode-Session-Id header");
    assert_eq!(got[0].to_str().unwrap(), "sess-abc");

    // Other hosts (including a lookalike domain) never receive the header.
    for base in [
        "https://api.openai.com/v1",
        "https://api.anthropic.com/v1",
        "https://api.commandcode.ai.evil.example/provider/v1",
    ] {
        let mut c = Client::new(base, Some("k".to_string()), "gpt-5");
        c.set_session_id(Some("sess-abc".to_string()));
        let req = c
            .post_bytes(b"{}".to_vec())
            .build()
            .expect("request builds");
        assert!(
            req.headers().get("CommandCode-Session-Id").is_none(),
            "{base} must not receive CommandCode-Session-Id"
        );
    }

    // An operator-set header (any casing) wins; the client's own is not
    // appended alongside it.
    let mut client = Client::new(cc, Some("cc-key".to_string()), "gpt-5");
    client.set_session_id(Some("client-sid".to_string()));
    client.set_headers(vec![(
        "commandcode-session-id".to_string(),
        "operator-sid".to_string(),
    )]);
    let req = client
        .post_bytes(b"{}".to_vec())
        .build()
        .expect("request builds");
    let got: Vec<_> = req
        .headers()
        .get_all("CommandCode-Session-Id")
        .iter()
        .collect();
    assert_eq!(got.len(), 1, "exactly one CommandCode-Session-Id header");
    assert_eq!(got[0].to_str().unwrap(), "operator-sid");
}

#[test]
fn command_code_anthropic_backend_uses_bearer_auth_for_models() {
    let client = Client::new(
        "https://api.commandcode.ai/provider/v1",
        Some("cc-key".to_string()),
        "claude-sonnet-4-5",
    );
    assert_eq!(client.backend, Backend::Anthropic);
    // `/models` (and the `/props` probe) go through `Client::auth`; Command
    // Code accepts `x-api-key` only on `/messages`, so these need Bearer.
    let req = client
        .auth(client.http.get(client.url("models")))
        .build()
        .expect("request builds");
    let auth: Vec<_> = req.headers().get_all("authorization").iter().collect();
    assert_eq!(auth.len(), 1, "exactly one Authorization header");
    assert_eq!(auth[0].to_str().unwrap(), "Bearer cc-key");
    assert!(
        req.headers().get("x-api-key").is_none(),
        "/models must not send x-api-key on Command Code"
    );

    // Anthropic's own host keeps its native `x-api-key` auth.
    let ant = Client::new(
        "https://api.anthropic.com/v1",
        Some("ant-key".to_string()),
        "claude-sonnet-4-5",
    );
    let req = ant
        .auth(ant.http.get(ant.url("models")))
        .build()
        .expect("request builds");
    assert_eq!(req.headers().get("x-api-key").unwrap(), "ant-key");
    assert!(req.headers().get("authorization").is_none());
}

/// `Client::chat_stream` passes its session id through to the native
/// Anthropic request for a Command Code Claude model, so `/messages` on the
/// wire carries `CommandCode-Session-Id`. A local listener resolved under
/// the `api.commandcode.ai` hostname keeps the model-aware backend
/// selection intact while doing no real network I/O.
#[tokio::test]
async fn command_code_claude_chat_stream_sends_session_id_to_messages() {
    use tokio::io::{
        AsyncReadExt,
        AsyncWriteExt,
    };
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
    let addr = listener.local_addr().expect("mock addr");
    let captured = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("client connects");
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let headers_end = loop {
            let n = stream.read(&mut tmp).await.expect("read request");
            assert_ne!(n, 0, "client closed before sending headers");
            buf.extend_from_slice(&tmp[..n]);
            if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break p + 4;
            }
        };
        let headers = String::from_utf8_lossy(&buf[..headers_end]).into_owned();
        let content_len: usize = headers
            .lines()
            .find_map(|l| {
                l.to_ascii_lowercase()
                    .strip_prefix("content-length:")
                    .map(|v| v.trim().parse::<usize>().unwrap_or(0))
            })
            .unwrap_or(0);
        let mut body_read = buf.len() - headers_end;
        while body_read < content_len {
            let n = stream.read(&mut tmp).await.expect("read request body");
            assert_ne!(n, 0, "client closed mid-body");
            body_read += n;
        }
        let body = "event: message_start\n\
                        data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":7}}}\n\n\
                        event: content_block_delta\n\
                        data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n\
                        event: message_stop\n\
                        data: {\"type\":\"message_stop\"}\n\n";
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{body}"
        );
        let _ = stream.write_all(resp.as_bytes()).await;
        headers
    });

    let mut client = Client::new(
        "http://api.commandcode.ai/provider/v1",
        Some("cc-key".to_string()),
        "claude-sonnet-4-5",
    );
    assert_eq!(client.backend, Backend::Anthropic);
    client.http = crate::client_builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(10))
        .resolve("api.commandcode.ai", addr)
        .build()
        .expect("mock http client");
    client.set_session_id(Some("sess-wire".to_string()));

    let mut stream = client
        .chat_stream(&[ChatMessage::user("hi")], &[])
        .await
        .expect("mock answers 200");
    while let Some(item) = stream.next().await {
        item.expect("clean stream");
    }

    let headers = captured.await.expect("mock server task");
    let first_line = headers.lines().next().unwrap_or("");
    assert!(
        first_line.starts_with("POST /provider/v1/messages "),
        "Command Code Claude must post to /messages: {headers}"
    );
    let sid: Vec<_> = headers
        .lines()
        .filter(|l| {
            l.to_ascii_lowercase()
                .starts_with("commandcode-session-id:")
        })
        .collect();
    assert_eq!(sid.len(), 1, "exactly one session header: {headers}");
    assert_eq!(sid[0].split_once(':').unwrap().1.trim(), "sess-wire");
    assert!(
        headers
            .lines()
            .any(|l| l.eq_ignore_ascii_case("x-api-key: cc-key")),
        "native /messages keeps x-api-key auth: {headers}"
    );
    assert!(
        !headers
            .lines()
            .any(|l| l.to_ascii_lowercase().starts_with("authorization:")),
        "native /messages must not also send Bearer: {headers}"
    );
}

#[test]
fn anthropic_auth_keeps_a_single_x_api_key() {
    let mut client = Client::new(
        "https://api.anthropic.com/v1",
        Some("real-key".to_string()),
        "claude-sonnet-4-5",
    );
    client.set_headers(vec![("x-api-key".to_string(), "forged".to_string())]);
    let req = client
        .auth(client.http.post(client.url("messages")))
        .build()
        .expect("request builds");

    let keys: Vec<_> = req.headers().get_all("x-api-key").iter().collect();
    assert_eq!(keys.len(), 1, "exactly one x-api-key header");
    assert_eq!(keys[0].to_str().unwrap(), "real-key");
}

/// Azure OpenAI is the one auth arm whose *guard* can fail rather than just
/// its header: it is selected by `api_version.is_some()`, not by the
/// backend, so anything that disturbs that condition falls through to the
/// `Bearer` arm below it and every Azure request 401s while OpenAI,
/// Anthropic and Codex stay green. The two neighbours above cover their own
/// arms; this covers that one, with a key actually set.
#[test]
fn azure_auth_sends_api_key_and_never_a_bearer() {
    let mut client = Client::new(
        "https://my-org.openai.azure.com/openai/deployments/gpt-5",
        Some("real-key".to_string()),
        "gpt-5",
    );
    client.set_api_version(Some("2024-10-21".to_string()));
    client.set_headers(vec![
        ("api-key".to_string(), "forged".to_string()),
        ("Authorization".to_string(), "Bearer forged".to_string()),
    ]);
    let req = client
        .auth(client.http.post(client.url("chat/completions")))
        .build()
        .expect("request builds");

    let keys: Vec<_> = req.headers().get_all("api-key").iter().collect();
    assert_eq!(keys.len(), 1, "exactly one api-key header");
    assert_eq!(keys[0].to_str().unwrap(), "real-key");
    // The negative half is the point. "`api-key` carries the key" is equally
    // true of a client that sends `Authorization` alongside it — the likelier
    // bug, since Bearer is what every other OpenAI-shaped endpoint wants.
    assert!(
        req.headers().get("authorization").is_none(),
        "Azure authenticates with api-key alone, never Bearer too"
    );
    // Same request, so the URL half of the Azure shape is covered here too:
    // the `api-version` query the auth arm keys on is actually on the wire.
    assert_eq!(
        req.url().as_str(),
        "https://my-org.openai.azure.com/openai/deployments/gpt-5/chat/completions?api-version=2024-10-21"
    );
}

#[test]
fn apply_extra_headers_filters_auth_names_for_the_streaming_backends() {
    // The Anthropic/Codex streaming paths build their own requests and reach
    // the filter through this helper, so assert on it directly too.
    let http = crate::client_builder().build().unwrap();
    let req = apply_extra_headers(
        http.post("http://localhost/v1/messages")
            .header("x-api-key", "real-key"),
        &[
            ("Authorization".to_string(), "Bearer forged".to_string()),
            ("X-API-KEY".to_string(), "forged".to_string()),
            ("originator".to_string(), "hrdr".to_string()),
        ],
    )
    .build()
    .expect("request builds");

    assert!(req.headers().get("authorization").is_none());
    let keys: Vec<_> = req.headers().get_all("x-api-key").iter().collect();
    assert_eq!(keys.len(), 1);
    assert_eq!(keys[0].to_str().unwrap(), "real-key");
    assert_eq!(
        req.headers().get("originator").unwrap().to_str().unwrap(),
        "hrdr"
    );
}
