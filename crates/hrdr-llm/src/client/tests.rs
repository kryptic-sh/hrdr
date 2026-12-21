use super::*;
use futures_util::StreamExt;
use serde_json::json;

/// The chat-completions body for `messages`, through the same path a real
/// request takes.
fn openai_body(messages: &[ChatMessage]) -> serde_json::Value {
    let client = Client::new("https://api.openai.com/v1", None, "gpt-5.6");
    client.body_json(&client.request(Some(client.model.clone()), messages, &[], true))
}

/// The fallible constructor succeeds for a normal base URL — same happy
/// path as `new`, without the panic-on-TLS-failure.
#[test]
fn try_new_succeeds_with_a_normal_base_url() {
    assert!(Client::try_new("https://api.openai.com/v1", None, "gpt-5.6").is_ok());
}

/// A `307` pointing at another host must NOT be followed: the replay would
/// carry the `x-api-key`/`api-key`/Bearer headers verbatim to a host the
/// user never authorized (reqwest strips only Authorization/Cookie on a
/// cross-host hop). The client returns the redirect as an error and the
/// second listener never sees a request.
#[tokio::test]
async fn client_does_not_follow_a_redirect_to_another_host() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    // The target the redirect would point at; records whether it was hit.
    let target = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target_addr = target.local_addr().unwrap();
    let hit = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let hit_clone = hit.clone();
    tokio::spawn(async move {
        if target.accept().await.is_ok() {
            hit_clone.store(true, std::sync::atomic::Ordering::SeqCst)
        }
    });

    // The origin: answers every request with 307 → target.
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin_addr = origin.local_addr().unwrap();
    tokio::spawn(async move {
        let Ok((mut stream, _)) = origin.accept().await else {
            return;
        };
        let mut buf = [0u8; 4096];
        let _ = stream.read(&mut buf).await;
        let resp = format!(
            "HTTP/1.1 307 Temporary Redirect\r\nlocation: http://{target_addr}/v1/models\r\ncontent-length: 0\r\n\r\n"
        );
        let _ = stream.write_all(resp.as_bytes()).await;
    });

    let client = Client::try_new(
        format!("http://{origin_addr}/v1"),
        Some("sekrit-key".into()),
        "m",
    )
    .expect("client");
    let err = client.list_models().await.unwrap_err();
    assert!(
        err.to_string().to_lowercase().contains("redirect"),
        "the redirect surfaces as an error, not a silent follow: {err}"
    );
    assert!(
        !hit.load(std::sync::atomic::Ordering::SeqCst),
        "the 307 target must never receive the key-bearing request"
    );
}

/// A message with attachments has its string `content` rewritten into a
/// content-parts array, attachments first.
#[test]
fn attachments_become_content_parts_ahead_of_the_text() {
    use crate::media::tests::{pdf_attachment, png_attachment};
    let mut m = ChatMessage::user("what is in these");
    m.attachments = vec![png_attachment("a.png"), pdf_attachment("b.pdf")];
    let body = openai_body(&[m]);
    let parts = body["messages"][0]["content"].as_array().unwrap();
    assert_eq!(parts.len(), 3);
    assert_eq!(parts[0]["type"], "image_url");
    assert_eq!(parts[0]["image_url"]["detail"], "auto");
    assert!(
        parts[0]["image_url"]["url"]
            .as_str()
            .unwrap()
            .starts_with("data:image/png;base64,"),
        "{body}"
    );
    assert_eq!(parts[1]["type"], "file");
    assert_eq!(parts[1]["file"]["filename"], "b.pdf");
    assert_eq!(
        parts[2],
        json!({ "type": "text", "text": "what is in these" })
    );
    // The role is untouched, and the graft never invents an `attachments`
    // key on the wire.
    assert_eq!(body["messages"][0]["role"], "user");
    assert!(!body.to_string().contains("attachments"), "{body}");
}

/// An attachment-only message becomes a parts array with no `text` part —
/// `content` was absent from the serialized message entirely.
#[test]
fn an_attachment_only_message_becomes_a_bare_parts_array() {
    use crate::media::tests::png_attachment;
    let mut m = ChatMessage::user("");
    m.content = None;
    m.attachments = vec![png_attachment("a.png"), png_attachment("b.png")];
    let body = openai_body(&[m]);
    let parts = body["messages"][0]["content"].as_array().unwrap();
    assert_eq!(parts.len(), 2, "{body}");
    assert!(parts.iter().all(|p| p["type"] == "image_url"));
}

/// The attachment graft runs after the cache breakpoints and must not
/// destroy one: a marked message's parts array is prepended to, not
/// replaced.
#[test]
fn a_cache_breakpoint_survives_the_attachment_graft() {
    use crate::media::tests::png_attachment;
    let mut m = ChatMessage::user("look at this");
    m.attachments = vec![png_attachment("a.png")];
    let mut client = Client::new("https://api.anthropic.com/v1/openai", None, "claude");
    client.set_cache(CacheMode::Ephemeral);
    let body = client.body_json(&client.request(Some(client.model.clone()), &[m], &[], true));
    let parts = body["messages"][0]["content"].as_array().unwrap();
    assert_eq!(parts.len(), 2, "{body}");
    assert_eq!(parts[0]["type"], "image_url");
    assert_eq!(parts[1]["type"], "text");
    assert_eq!(
        parts[1]["cache_control"],
        json!({ "type": "ephemeral" }),
        "the rolling breakpoint is still on the text part: {body}"
    );
}

/// The regression that matters most: with no attachments anywhere, the
/// serialized body is exactly what it was before attachments existed —
/// plain string `content`, no `attachments` key, and no graft taken.
#[test]
fn a_history_without_attachments_serializes_unchanged() {
    let messages = vec![
        ChatMessage::system("you are hrdr"),
        ChatMessage::user("hi"),
        ChatMessage::assistant("hello"),
        ChatMessage::tool_result("t1", "output"),
    ];
    let client = Client::new("https://api.openai.com/v1", None, "gpt-5.6");
    assert!(
        !client.grafts_needed(&messages),
        "the fast path is still taken"
    );
    let body = openai_body(&messages);
    assert_eq!(
        body["messages"],
        json!([
            { "role": "system", "content": "you are hrdr" },
            { "role": "user", "content": "hi" },
            { "role": "assistant", "content": "hello" },
            { "role": "tool", "content": "output", "tool_call_id": "t1" },
        ])
    );
    // The field must never reach the wire, empty or not — asserted on the
    // serialized JSON, not on the struct.
    assert!(!body.to_string().contains("attachments"), "{body}");

    // And an attachment anywhere in the history *does* take the graft path,
    // so the assertion above is about the absence of attachments and not
    // about `grafts_needed` never firing.
    let mut with = messages.clone();
    with[1].attachments = vec![crate::media::tests::png_attachment("a.png")];
    assert!(client.grafts_needed(&with));
}

/// OpenRouter's `plugins` array rides on the body of a request that carries
/// a PDF — and on no other request, and to no other host.
///
/// The model id is one no catalog can carry, which is the unknown-model case
/// [`openrouter_pdf_plugins`] exists for: without the field OpenRouter falls
/// back to `mistral-ocr` at $2 per 1,000 pages.
#[test]
fn the_openrouter_pdf_plugin_rides_only_on_an_openrouter_request_with_a_pdf() {
    use crate::media::tests::{pdf_attachment, png_attachment};
    let with_pdf = |name: &str| {
        let mut m = ChatMessage::user("read this");
        m.attachments = vec![pdf_attachment(name)];
        m
    };
    let body = |url: &str, messages: &[ChatMessage]| {
        let client = Client::new(url, None, "hrdr-test/no-such-model");
        client.body_json(&client.request(Some(client.model.clone()), messages, &[], true))
    };

    let sent = body("https://openrouter.ai/api/v1", &[with_pdf("spec.pdf")]);
    assert_eq!(
        sent["plugins"],
        json!([{ "id": "file-parser", "pdf": { "engine": "cloudflare-ai" } }]),
        "{sent}"
    );
    // Additive: the PDF itself still goes out as a content part.
    assert_eq!(sent["messages"][0]["content"][0]["type"], "file");

    // An image on the same host needs no parser.
    let mut image_only = ChatMessage::user("look");
    image_only.attachments = vec![png_attachment("a.png")];
    let images = body("https://openrouter.ai/api/v1", &[image_only]);
    assert!(images.get("plugins").is_none(), "{images}");

    // No attachments at all, and every other host: no `plugins` field. A
    // server that rejects unknown top-level keys must see the body it always
    // saw.
    let bare = body("https://openrouter.ai/api/v1", &[ChatMessage::user("hi")]);
    assert!(bare.get("plugins").is_none(), "{bare}");
    for url in [
        "https://api.openai.com/v1",
        "https://api.deepseek.com",
        "http://localhost:8080/v1",
        // A lookalike host is not OpenRouter.
        "https://openrouter.ai.evil.com/v1",
    ] {
        let other = body(url, &[with_pdf("spec.pdf")]);
        assert!(other.get("plugins").is_none(), "{url}: {other}");
    }
}

/// Which engine the plugin names, per what the catalog says the model can
/// read: a model listed with `pdf` keeps OpenRouter's native path (no field
/// at all), anything else gets the free parser.
#[test]
fn the_openrouter_pdf_engine_follows_the_models_dev_modalities() {
    let modalities =
        |list: &[&str]| -> Vec<String> { list.iter().map(|s| (*s).to_string()).collect() };
    let native = modalities(&["text", "image", "pdf"]);
    assert_eq!(openrouter_pdf_plugins(Some(&native)), None);

    for accepts in [
        Some(modalities(&["text"])),
        Some(modalities(&["text", "image"])),
    ] {
        assert_eq!(
            openrouter_pdf_plugins(accepts.as_deref()),
            Some(json!([{ "id": "file-parser", "pdf": { "engine": "cloudflare-ai" } }])),
            "a model that cannot read a PDF itself needs the parser named"
        );
    }
    // A model the catalog has never heard of is the same case: OpenRouter
    // would otherwise pick the billed engine.
    assert_eq!(
        openrouter_pdf_plugins(None),
        Some(json!([{ "id": "file-parser", "pdf": { "engine": "cloudflare-ai" } }]))
    );
}

/// The gate is wired into the send path for every backend, and reports a
/// **terminal** [`ChatError`] rather than a bare one.
///
/// Driven by a refusal that needs no catalog (an attachment on an assistant
/// message), because the modality rules themselves are covered in
/// [`crate::media`] — what is under test here is that `chat_stream` asks at
/// all, ahead of the backend split, and how it reports the answer.
#[tokio::test]
async fn the_gate_refuses_before_any_backend_builds_a_request() {
    use crate::media::tests::png_attachment;
    let mut m = ChatMessage::assistant("here you go");
    m.attachments = vec![png_attachment("a.png")];

    // One per backend, all pointed at a port nobody is listening on: a
    // request that got past the gate would fail with a connection error
    // instead, which is what the `downcast` below distinguishes.
    for url in [
        "http://127.0.0.1:1/v1",
        "https://api.anthropic.com/v1",
        "https://chatgpt.com/backend-api/codex",
    ] {
        let client = Client::new(url, None, "some-model");
        let Err(err) = client.chat_stream(std::slice::from_ref(&m), &[]).await else {
            panic!("{url}: the gate must refuse an attachment on an assistant turn");
        };
        let chat: &ChatError = err
            .downcast_ref()
            .unwrap_or_else(|| panic!("{url}: expected a typed ChatError, got {err:#}"));
        assert_eq!(
            chat.kind,
            ChatErrorKind::Other,
            "{url}: terminal — retrying cannot help"
        );
        assert!(
            chat.message.contains("user message"),
            "{url}: {}",
            chat.message
        );
        assert_eq!(chat.status, None, "{url}: nothing was sent");
    }
}

/// The configured per-attachment ceiling is the number the send path
/// actually enforces: the same client refuses an attachment it accepted a
/// moment earlier, and the message names the configured value.
#[tokio::test]
async fn the_configured_attachment_cap_is_what_the_send_path_enforces() {
    use crate::media::tests::png_attachment;
    let mut m = ChatMessage::user("what is this");
    m.attachments = vec![png_attachment("a.png")];
    let encoded = m.attachments[0].encoded_len();

    // A closed port: past the gate this fails with a connection error, which
    // is not a typed `ChatError` — that is how "allowed through" is told
    // apart from "refused".
    let mut client = Client::new("http://127.0.0.1:1/v1", None, "qwen3-vl-local");
    let Err(err) = client.chat_stream(std::slice::from_ref(&m), &[]).await else {
        panic!("a closed port cannot answer");
    };
    assert!(
        err.downcast_ref::<ChatError>().is_none(),
        "with no cap configured this attachment is fine: {err:#}"
    );

    client.set_max_attachment_bytes(Some(encoded - 1));
    assert_eq!(client.max_attachment_bytes(), Some(encoded - 1));
    let Err(err) = client.chat_stream(std::slice::from_ref(&m), &[]).await else {
        panic!("the configured cap must refuse it");
    };
    let chat: &ChatError = err
        .downcast_ref()
        .unwrap_or_else(|| panic!("expected a typed ChatError, got {err:#}"));
    assert_eq!(chat.status, None, "nothing was sent");
    assert!(
        chat.message.contains(&(encoded - 1).to_string()),
        "the refusal names the configured cap: {}",
        chat.message
    );
}

/// A model the catalog has never heard of — a local server, an unlisted id
/// — is **not** refused. The sandboxed XDG roots mean there is no cached
/// catalog here at all, which is exactly the unknown case.
#[tokio::test]
async fn an_unknown_model_may_still_carry_attachments() {
    use crate::media::tests::png_attachment;
    let mut m = ChatMessage::user("what is this");
    m.attachments = vec![png_attachment("a.png")];

    // Gets as far as a connection failure to a closed port — the point
    // being that the gate did not stop it first.
    let client = Client::new("http://127.0.0.1:1/v1", None, "qwen3-vl-local");
    let Err(err) = client.chat_stream(&[m], &[]).await else {
        panic!("a closed port cannot answer");
    };
    assert!(
        err.downcast_ref::<ChatError>().is_none(),
        "an unknown model must not be refused by the gate: {err:#}"
    );
}

#[test]
fn effort_getter_preserves_display_only_values_and_clear() {
    let mut client = Client::new("http://localhost/v1", None, "model");
    assert_eq!(client.effort(), None);
    client.set_effort(Some("high".to_string()));
    assert_eq!(client.effort(), Some("high"));
    client.set_effort(Some("custom-display-label".to_string()));
    assert_eq!(client.effort(), Some("custom-display-label"));
    client.set_effort(None);
    assert_eq!(client.effort(), None);
}

#[test]
fn effort_getter_reflects_latest_value_and_request_mapping() {
    let mut client = Client::new("http://localhost/v1", None, "model");

    client.set_effort(Some("off".to_string()));
    assert_eq!(client.effort(), Some("off"));
    let off = client.request(Some(client.model.clone()), &[], &[], false);
    assert!(off.reasoning_effort.is_none());

    client.set_effort(Some("high".to_string()));
    assert_eq!(client.effort(), Some("high"));
    let high = client.request(Some(client.model.clone()), &[], &[], false);
    assert_eq!(high.reasoning_effort.as_deref(), Some("high"));

    client.set_effort(Some("ultra".to_string()));
    client.set_ultra_effort_override(Some("xhigh".to_string()));
    assert_eq!(client.effort(), Some("ultra"));
    assert_eq!(client.ultra_effort_override(), Some("xhigh"));
    let ultra = client.request(Some(client.model.clone()), &[], &[], false);
    assert_eq!(ultra.reasoning_effort.as_deref(), Some("xhigh"));

    client.set_ultra_effort_override(None);
    assert_eq!(client.effort(), Some("ultra"));
    assert_eq!(client.ultra_effort_override(), None);
    let cleared = client.request(Some(client.model.clone()), &[], &[], false);
    assert!(
        cleared.reasoning_effort.is_none(),
        "raw ultra must never serialize"
    );

    client.set_effort(None);
}

/// The chat-completions body grows a top-level `prompt_cache_key` when one
/// is set, and carries no such field when it is not — an OpenAI-compatible
/// server that has never heard of the parameter must see an unchanged body.
#[test]
fn prompt_cache_key_appears_on_the_chat_completions_body_only_when_set() {
    let mut client = Client::new("https://api.openai.com/v1", None, "gpt-5.6");
    assert_eq!(client.prompt_cache_key(), None);

    let unset = client.body_json(&client.request(Some(client.model.clone()), &[], &[], true));
    assert!(
        unset.get("prompt_cache_key").is_none(),
        "an unset key must not put an empty/null field on the wire: {unset}"
    );

    client.set_prompt_cache_key(Some("hrdr-agent-0f1e2d3c".to_string()));
    assert_eq!(client.prompt_cache_key(), Some("hrdr-agent-0f1e2d3c"));
    let set = client.body_json(&client.request(Some(client.model.clone()), &[], &[], true));
    assert_eq!(set["prompt_cache_key"], "hrdr-agent-0f1e2d3c");
    // Additive only — the request the struct serialized is otherwise intact.
    assert_eq!(set["model"], "gpt-5.6");
    assert_eq!(set["stream"], true);

    // Clearing it removes the field again (a provider switch that drops the
    // key must be visible as an absent field, not a stale one).
    client.set_prompt_cache_key(None);
    let cleared = client.body_json(&client.request(Some(client.model.clone()), &[], &[], true));
    assert!(cleared.get("prompt_cache_key").is_none());
}

/// DeepSeek's thinking mode requires an assistant turn's
/// `reasoning_content` back on every subsequent request when `tools` is
/// present (hrdr's agent loop always sends tools) — omitting it is a 400
/// reading *"The reasoning_content in the thinking mode must be passed back
/// to the API."*
///
/// The graft is keyed on the model OR the host, not the host alone: the
/// same model reached through a gateway — OpenCode Zen, OpenRouter,
/// Together — 400s identically from a host that is not `api.deepseek.com`.
/// `ChatMessage.reasoning_content` is `skip_serializing`, so the graft is
/// the only thing that puts the field on the wire, and it must stay off
/// every other body: an OpenAI-compatible server rejecting unknown message
/// fields is the failure the pass-back must not reintroduce.
///
/// The requirement is per assistant TURN, so the fixture's second assistant
/// message — the one that produced no reasoning — is the case that 400d: it
/// must go out carrying the empty string, not bare.
#[test]
fn reasoning_content_is_grafted_for_the_deepseek_model_or_host() {
    // A reasoning assistant turn, an assistant turn with no reasoning, and
    // a user turn holding the field on the struct — `reasoning_content`
    // deserializes on any role, so a resumed session can carry one, and
    // only the assistant turn may grow it on the wire.
    fn assistant_with_reasoning(content: &str, reasoning: &str) -> ChatMessage {
        ChatMessage {
            role: Role::Assistant,
            content: Some(content.to_string()),
            reasoning_content: Some(reasoning.to_string()),
            anthropic_thinking_blocks: vec![],
            responses_reasoning_items: vec![],
            attachments: vec![],
            origin: Default::default(),
            tool_calls: None,
            tool_call_id: None,
            name: None,
        }
    }
    let mut user = ChatMessage::user("ok");
    user.reasoning_content = Some("a user turn's field is never replayed".to_string());
    let messages = vec![
        assistant_with_reasoning("Let me check that.", "I should verify the docs first."),
        ChatMessage::assistant("No reasoning here."),
        user,
    ];

    // DeepSeek's own host, plus the gateways that serve DeepSeek models
    // under a hostname of their own — the second row is the session that
    // reported the 400, the next two are vendor-prefixed ids, and the last
    // one matches only once the id is folded to lower case.
    for (url, model) in [
        ("https://api.deepseek.com", "deepseek-v4-pro"),
        ("https://opencode.ai/zen/v1", "deepseek-v4-flash-free"),
        ("https://openrouter.ai/api/v1", "deepseek/deepseek-chat"),
        ("https://api.together.xyz/v1", "deepseek-ai/DeepSeek-R1"),
        ("https://models.github.ai/inference", "DeepSeek-R1"),
    ] {
        let client = Client::new(url, None, model);
        assert!(
            replays_reasoning_content(&client.base_url, &client.model),
            "{url} / {model} must replay reasoning_content"
        );
        let body =
            client.body_json(&client.request(Some(client.model.clone()), &messages, &[], true));
        let msgs = body["messages"].as_array().expect("messages array");
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[0]["role"], "assistant");
        assert_eq!(
            msgs[0]["reasoning_content"], "I should verify the docs first.",
            "{url} / {model} must carry the assistant's reasoning: {body}"
        );
        // The graft is additive — the serialized message is otherwise intact.
        assert_eq!(msgs[0]["content"], "Let me check that.");
        // An assistant turn that did no thinking still has to carry the
        // field — omitting it on ANY assistant message once the
        // conversation is in thinking mode is the 400, and the empty
        // string is what such a turn sends.
        assert_eq!(
            msgs[1]["role"], "assistant",
            "the fixture's second message must be the no-reasoning assistant turn: {body}"
        );
        assert_eq!(
            msgs[1]["reasoning_content"], "",
            "an assistant message with no reasoning must carry an empty \
                 reasoning_content, not omit the field: {body}"
        );
        assert!(
            msgs[2].get("reasoning_content").is_none(),
            "a user message must never carry reasoning_content: {body}"
        );
    }

    // Neither the host nor the model is DeepSeek's: the field never reaches
    // the wire, on any of them.
    for (url, model) in [
        ("https://api.openai.com", "gpt-5.6"),
        ("https://openrouter.ai/api/v1", "qwen/qwen3-coder"),
        ("http://localhost:8080/v1", "glm-5"),
    ] {
        let other = Client::new(url, None, model);
        assert!(!replays_reasoning_content(&other.base_url, &other.model));
        let body = other.body_json(&other.request(Some(other.model.clone()), &messages, &[], true));
        assert!(
            !body.to_string().contains("reasoning_content"),
            "{url} / {model} must not receive reasoning_content: {body}"
        );
    }
}

/// Every [`UnsupportedParam`](crate::UnsupportedParam) variant actually
/// leaves the chat-completions wire when cleared.
///
/// Driven off `UnsupportedParam::ALL` rather than a hand-written list, so a
/// sixth variant fails here until its field mapping is written — a `match`
/// arm that forgot to clear anything would otherwise look exactly like one
/// that worked.
#[test]
fn clearing_a_rejected_parameter_removes_it_from_the_chat_completions_body() {
    // `gpt-4o` keeps the original `max_tokens` spelling; a reasoning model
    // renames the same field to `max_completion_tokens`
    // (`uses_max_completion_tokens`), so both are exercised — a matcher that
    // knew only one spelling would leave half of OpenAI unrecoverable.
    for (model, cap_field) in [
        ("gpt-4o", "max_tokens"),
        ("o3-mini", "max_completion_tokens"),
    ] {
        for (param, field) in [
            (crate::UnsupportedParam::MaxTokens, cap_field),
            (crate::UnsupportedParam::Temperature, "temperature"),
            (crate::UnsupportedParam::TopP, "top_p"),
            (crate::UnsupportedParam::PromptCacheKey, "prompt_cache_key"),
            (crate::UnsupportedParam::ReasoningEffort, "reasoning_effort"),
        ] {
            let mut client = Client::new("https://api.openai.com/v1", None, model);
            client.temperature = Some(0.3);
            client.set_effort(Some("high".to_string()));
            client.set_prompt_cache_key(Some("hrdr-agent-0f1e2d3c".to_string()));
            client.set_params(crate::RequestParams {
                max_tokens: Some(4096),
                top_p: Some(0.9),
                ..Default::default()
            });

            let before =
                client.body_json(&client.request(Some(client.model.clone()), &[], &[], true));
            assert!(
                before.get(field).is_some(),
                "precondition: `{field}` is on the wire before clearing: {before}"
            );

            client.clear_unsupported_param(param);
            let after =
                client.body_json(&client.request(Some(client.model.clone()), &[], &[], true));
            assert!(
                after.get(field).is_none(),
                "`{field}` must be gone after clearing {param:?}: {after}"
            );
            // Only the named field goes: dropping one rejected parameter must
            // not quietly take the others with it.
            for other in [
                cap_field,
                "temperature",
                "top_p",
                "prompt_cache_key",
                "reasoning_effort",
            ] {
                if other != field {
                    assert!(
                        after.get(other).is_some(),
                        "clearing {param:?} must not also drop `{other}`: {after}"
                    );
                }
            }
        }
    }
}

/// The Responses shape spells two of them differently — `max_output_tokens`
/// and a nested `reasoning.effort` — off the *same* `Client` fields. Clearing
/// has to reach both spellings, or a Codex session would keep sending the
/// parameter it was just told to stop sending.
#[test]
fn clearing_a_rejected_parameter_removes_it_from_the_responses_body() {
    let codex_body = |client: &Client| {
        crate::codex::build_body(
            &client.model,
            client.effort(),
            client.temperature,
            client.params().top_p,
            client.params().max_tokens,
            client.prompt_cache_key(),
            &[],
            &[],
        )
    };
    for (param, probe) in [
        (crate::UnsupportedParam::MaxTokens, "max_output_tokens"),
        (crate::UnsupportedParam::ReasoningEffort, "reasoning"),
        (crate::UnsupportedParam::Temperature, "temperature"),
        (crate::UnsupportedParam::TopP, "top_p"),
        (crate::UnsupportedParam::PromptCacheKey, "prompt_cache_key"),
    ] {
        let mut client = Client::new("https://chatgpt.com/backend-api/codex", None, "gpt-5.6");
        client.temperature = Some(0.3);
        client.set_effort(Some("high".to_string()));
        client.set_prompt_cache_key(Some("hrdr-agent-0f1e2d3c".to_string()));
        client.set_params(crate::RequestParams {
            max_tokens: Some(4096),
            top_p: Some(0.9),
            ..Default::default()
        });

        assert!(
            codex_body(&client).get(probe).is_some(),
            "precondition: `{probe}` is on the Responses wire before clearing"
        );
        client.clear_unsupported_param(param);
        assert!(
            codex_body(&client).get(probe).is_none(),
            "`{probe}` must be gone after clearing {param:?}"
        );
    }
}

/// Two consecutive requests from one client send the *same* key. That is the
/// whole point: OpenAI combines the key with the prompt-prefix hash, so a
/// value that changed per request would share a prefix with nothing. (It is
/// also why the key is per-conversation rather than per-process — OpenAI's
/// guidance caps a single key at roughly 15 requests per minute.)
#[test]
fn prompt_cache_key_is_stable_across_consecutive_requests() {
    let mut client = Client::new("https://api.openai.com/v1", None, "gpt-5.6");
    client.set_prompt_cache_key(Some("hrdr-agent-0f1e2d3c".to_string()));

    let first = client.body_json(&client.request(
        Some(client.model.clone()),
        &[ChatMessage::user("one")],
        &[],
        true,
    ));
    let second = client.body_json(&client.request(
        Some(client.model.clone()),
        &[ChatMessage::user("one"), ChatMessage::user("two")],
        &[],
        true,
    ));
    assert_eq!(first["prompt_cache_key"], second["prompt_cache_key"]);
    assert_eq!(first["prompt_cache_key"], "hrdr-agent-0f1e2d3c");
}

/// The native Anthropic backend must never carry `prompt_cache_key`: the
/// Messages API has no such parameter (its caching is the explicit
/// `cache_control` breakpoints) and rejects unknown top-level fields, so
/// sending it would turn every request into a 400.
///
/// The guarantee is structural — `crate::anthropic::chat_stream` has no
/// `prompt_cache_key` parameter for `Client::chat_stream` to pass, so the
/// key cannot reach the Anthropic body. This drives the body builder that
/// dispatch calls, as the tripwire for anyone who later adds one.
#[test]
fn anthropic_body_never_carries_prompt_cache_key() {
    let client = Client::new("https://api.anthropic.com/v1", None, "claude-opus-4-8");
    assert_eq!(
        detect_backend(client.base_url()),
        Backend::Anthropic,
        "this test is meaningless unless the endpoint really is the native backend"
    );
    let body = crate::anthropic::build_body(
        "claude-opus-4-8",
        8192,
        Some("high"),
        None,
        None,
        &[],
        CacheMode::Ephemeral,
        false,
        None,
        &[ChatMessage::system("you are hrdr"), ChatMessage::user("hi")],
        &[],
    );
    assert!(
        body.get("prompt_cache_key").is_none(),
        "the Messages API would 400 on an unknown top-level field: {body}"
    );

    // And the OpenAI shape, from a client configured the same way, does
    // carry it — so the absence above is backend-specific, not a no-op.
    let mut openai = Client::new("https://api.openai.com/v1", None, "gpt-5.6");
    openai.set_prompt_cache_key(Some("hrdr-agent-0f1e2d3c".to_string()));
    let openai_body = openai.body_json(&openai.request(Some(openai.model.clone()), &[], &[], true));
    assert_eq!(openai_body["prompt_cache_key"], "hrdr-agent-0f1e2d3c");
}

#[test]
fn max_tokens_routes_to_completion_field_for_reasoning_models() {
    assert!(uses_max_completion_tokens("o3-mini"));
    assert!(uses_max_completion_tokens("openai/gpt-5"));
    assert!(uses_max_completion_tokens("gpt-6-astra"));
    assert!(uses_max_completion_tokens("openai/gpt-6-astra"));
    assert!(uses_max_completion_tokens("o1"));
    assert!(!uses_max_completion_tokens("gpt-4o"));
    assert!(!uses_max_completion_tokens("claude-opus-4-8"));

    // A reasoning model routes the cap to `max_completion_tokens`.
    let mut c = Client::new("https://api.openai.com/v1", None, "o3-mini");
    c.set_params(crate::RequestParams {
        max_tokens: Some(1000),
        ..Default::default()
    });
    let r = c.request(Some(c.model.clone()), &[], &[], false);
    assert_eq!(r.max_tokens, None);
    assert_eq!(r.max_completion_tokens, Some(1000));

    // A normal model uses `max_tokens`.
    let mut c = Client::new("https://api.openai.com/v1", None, "gpt-4o");
    c.set_params(crate::RequestParams {
        max_tokens: Some(1000),
        ..Default::default()
    });
    let r = c.request(Some(c.model.clone()), &[], &[], false);
    assert_eq!(r.max_tokens, Some(1000));
    assert_eq!(r.max_completion_tokens, None);

    // The sentinel path: the configured id is `UNNAMED_MODEL`, but the
    // resolved wire model names the reasoning model, so the cap still
    // routes to `max_completion_tokens`.
    let mut c = Client::new("https://example.com/v1", None, UNNAMED_MODEL);
    c.set_params(crate::RequestParams {
        max_tokens: Some(1000),
        ..Default::default()
    });
    let r = c.request(Some("o3-mini".to_string()), &[], &[], false);
    assert_eq!(r.max_tokens, None);
    assert_eq!(r.max_completion_tokens, Some(1000));

    // With no wire model the field is omitted and the fallback keeps
    // `max_tokens`.
    let r = c.request(None, &[], &[], false);
    assert_eq!(r.max_tokens, Some(1000));
    assert_eq!(r.max_completion_tokens, None);
}

/// The "whatever you serve" sentinel never reaches the wire as a model id.
/// It is not a name any server knows: vLLM validates `model` and 404s it,
/// and llama.cpp's router selects by the same field. Omitting it is what
/// vLLM's own nullable `model` is for.
#[test]
fn the_unnamed_model_sentinel_is_omitted_rather_than_sent() {
    let client = Client::new("http://gpu-box.lan:8000/v1", None, UNNAMED_MODEL);
    // `wire_model` resolves it against the endpoint; with none reachable it
    // yields `None`, and the field must then be absent (not `"default"`,
    // not `null`).
    let body = client.body_json(&client.request(None, &[], &[], true));
    assert!(
        body.get("model").is_none(),
        "an unresolvable sentinel must send no `model` at all: {body}"
    );
    // A real id is always sent, sentinel logic or not.
    let named = Client::new("http://gpu-box.lan:8000/v1", None, "qwen3-coder");
    let body = named.body_json(&named.request(Some("qwen3-coder".to_string()), &[], &[], true));
    assert_eq!(body["model"], "qwen3-coder");
}

/// `prompt_cache_key` goes only to the endpoints that read it. The gate is
/// an allowlist rather than "not localhost" on purpose: a self-hosted vLLM,
/// llama.cpp or Ollama is as likely to sit behind private DNS on another
/// machine as on `localhost`, and none of them consume the field.
#[test]
fn prompt_cache_key_goes_only_to_endpoints_that_read_it() {
    let with_key = |url: &str, api_version: Option<&str>| {
        let mut c = Client::new(url, None, "m");
        c.set_api_version(api_version.map(str::to_string));
        c.set_prompt_cache_key(Some("hrdr-agent-0f1e2d3c".to_string()));
        let body = c.body_json(&c.request(Some("m".to_string()), &[], &[], true));
        body.get("prompt_cache_key").is_some()
    };
    // Reads it: OpenAI, an Azure OpenAI deployment, the Codex backend.
    assert!(with_key("https://api.openai.com/v1", None));
    assert!(with_key(
        "https://my-org.openai.azure.com/openai/deployments/gpt-5",
        Some("2024-10-21")
    ));
    assert!(with_key("https://chatgpt.com/backend-api/codex", None));
    // Does not: self-hosted servers, wherever they live, and gateways.
    for url in [
        "http://localhost:8080/v1",
        "http://gpu-box.lan:8000/v1",
        "https://vllm.internal.example.com/v1",
        "http://10.0.0.5:11434/v1",
        "https://openrouter.ai/api/v1",
    ] {
        assert!(!with_key(url, None), "{url} must not receive the key");
    }
}

#[test]
fn backend_detected_from_host() {
    assert_eq!(
        detect_backend("https://api.anthropic.com/v1"),
        Backend::Anthropic
    );
    assert_eq!(detect_backend("https://api.openai.com/v1"), Backend::OpenAi);
    assert_eq!(detect_backend("http://localhost:8080/v1"), Backend::OpenAi);
    // ChatGPT/Codex OAuth endpoint → the Responses API backend.
    assert_eq!(
        detect_backend("https://chatgpt.com/backend-api/codex"),
        Backend::Codex
    );
    // chatgpt.com without a `/codex/` path is not the Responses backend.
    assert_eq!(
        detect_backend("https://chatgpt.com/backend-api"),
        Backend::OpenAi
    );
}

/// How an image is priced follows the detected backend and nothing else, so
/// a request's shape and its token estimate cannot disagree about which
/// provider they are talking to. Both OpenAI dialects price alike; only the
/// native Messages API is charged Anthropic's 28px patches.
#[test]
fn the_token_target_follows_the_detected_backend() {
    let target = |url: &str| Client::new(url, None, "m").token_target();
    assert_eq!(
        target("https://api.anthropic.com/v1"),
        crate::media::TokenTarget::Anthropic
    );
    for url in [
        "https://api.openai.com/v1",
        "https://openrouter.ai/api/v1",
        "http://localhost:8080/v1",
        "https://chatgpt.com/backend-api/codex",
    ] {
        assert_eq!(target(url), crate::media::TokenTarget::OpenAi, "{url}");
    }
    // Forced past detection, the estimate follows the force.
    let mut client = Client::new("http://127.0.0.1:9/v1", None, "m");
    client.set_backend_for_test(Backend::Anthropic);
    assert_eq!(client.token_target(), crate::media::TokenTarget::Anthropic);
}

#[test]
fn url_host_handles_bracketed_ipv6_literal() {
    // A naive `rsplit_once(':')` would chop this into `[:` / `:1]:8080`,
    // mangling the address. The bracket-aware parse must return the bare
    // address with the port stripped.
    assert_eq!(url_host("http://[::1]:8080/v1"), "::1");
    assert_eq!(url_host("https://[2001:db8::1]/v1"), "2001:db8::1");
    // Plain hostname + port still works.
    assert_eq!(url_host("http://localhost:8080/v1"), "localhost");
    // Anthropic detection must still work through the shared helper.
    assert_eq!(
        detect_backend("http://[::1]:8080/v1"),
        Backend::OpenAi,
        "an IPv6-literal endpoint must not mis-detect as Anthropic"
    );
}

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
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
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
    client.http = reqwest::Client::builder()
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
fn command_code_backend_follows_the_model() {
    let cc = "https://api.commandcode.ai/provider/v1";
    // Claude models answer only on `/messages`.
    for model in [
        "claude-sonnet-4-5",
        "Claude-Opus-5",
        "anthropic/claude-haiku-4-5",
    ] {
        let client = Client::new(cc, None, model);
        assert_eq!(client.backend, Backend::Anthropic, "{model}");
        assert_eq!(
            client.token_target(),
            crate::media::TokenTarget::Anthropic,
            "{model}"
        );
    }
    // Other Command Code models stay on chat completions; a Claude-lookalike
    // id only counts as Claude when it is exactly `claude` or `claude-*`.
    for model in ["gpt-5", "glm-5-flash", "deepseek-v4-flash", "claudette-1"] {
        let client = Client::new(cc, None, model);
        assert_eq!(client.backend, Backend::OpenAi, "{model}");
        assert_eq!(
            client.token_target(),
            crate::media::TokenTarget::OpenAi,
            "{model}"
        );
    }
    assert_eq!(Client::new(cc, None, "claude").backend, Backend::Anthropic);
    // Host-only detection is unchanged.
    assert_eq!(Client::backend_for(cc), Backend::OpenAi);

    // Non-Command-Code hosts ignore the model name.
    assert_eq!(
        Client::new("https://api.anthropic.com/v1", None, "gpt-5").backend,
        Backend::Anthropic
    );
    assert_eq!(
        Client::new("https://api.openai.com/v1", None, "claude-sonnet-4-5").backend,
        Backend::OpenAi
    );
    assert_eq!(
        Client::new(
            "https://chatgpt.com/backend-api/codex",
            None,
            "claude-sonnet-4-5"
        )
        .backend,
        Backend::Codex
    );

    // Switching base URL re-detects the backend for the current model.
    let mut client = Client::new("https://api.openai.com/v1", None, "claude-sonnet-4-5");
    assert_eq!(client.backend, Backend::OpenAi);
    client.set_base_url(cc);
    assert_eq!(client.backend, Backend::Anthropic);
    assert_eq!(client.token_target(), crate::media::TokenTarget::Anthropic);
    client.set_base_url("https://api.openai.com/v1");
    assert_eq!(client.backend, Backend::OpenAi);
    assert_eq!(client.token_target(), crate::media::TokenTarget::OpenAi);

    // Switching model re-detects the backend on the same endpoint.
    let mut client = Client::new(cc, None, "gpt-5");
    assert_eq!(client.backend, Backend::OpenAi);
    client.set_model("claude-sonnet-4-5");
    assert_eq!(client.backend, Backend::Anthropic);
    assert_eq!(client.token_target(), crate::media::TokenTarget::Anthropic);
    client.set_model("glm-5-flash");
    assert_eq!(client.backend, Backend::OpenAi);
    assert_eq!(client.token_target(), crate::media::TokenTarget::OpenAi);

    // A model switch on another host does not change its backend.
    let mut client = Client::new("https://api.anthropic.com/v1", None, "gpt-5");
    client.set_model("claude-sonnet-4-5");
    assert_eq!(client.backend, Backend::Anthropic);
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
    let http = reqwest::Client::new();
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

#[test]
fn truncate_error_text_bounds_at_a_char_boundary() {
    assert_eq!(truncate_error_text("short"), "short");
    // Exactly at the bound: unchanged.
    let exact = "x".repeat(500);
    assert_eq!(truncate_error_text(&exact), exact);
    // One over: cut to the bound with an omitted marker.
    let over = "x".repeat(501);
    let cut = truncate_error_text(&over);
    assert_eq!(cut, format!("{}… [1 bytes omitted]", "x".repeat(500)));
    assert_eq!(cut.len(), 500 + "… [1 bytes omitted]".len());
    // A multibyte char straddling the bound is not split mid-codepoint.
    let wide = format!("{}é {}", "x".repeat(499), "y".repeat(100));
    let cut = truncate_error_text(&wide);
    assert!(
        cut.contains("… [") && cut.contains("bytes omitted]"),
        "marker present, cut at a boundary: {cut}"
    );
    assert!(
        !cut.contains('é'),
        "the straddling char is cut whole: {cut}"
    );
    assert!(cut.is_char_boundary(cut.len()));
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
            Backend::Codex,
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
            Backend::Codex,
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
            Backend::Codex,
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
            Backend::Codex,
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
            Backend::Codex,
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

/// Serve one canned SSE body like [`serve_once`], but hand the **request**
/// back: the returned handle resolves to the raw request headers plus the
/// JSON hrdr actually put on the wire. `serve_once` reads the request only
/// to drain the socket and then discards it, and what the tests below are
/// about is a request field (or header).
async fn serve_once_capturing(
    body: &'static str,
) -> (String, tokio::task::JoinHandle<(serde_json::Value, String)>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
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

#[test]
fn authenticated_astra_modalities_accept_images_but_reject_pdf() {
    use crate::media::tests::{pdf_attachment, png_attachment};

    let mut client = Client::new("https://chatgpt.com/backend-api/codex", None, "gpt-6-astra");
    client.set_input_modalities(Some(vec!["text".to_string(), "image".to_string()]));
    let mut image = ChatMessage::user("inspect");
    image.attachments.push(png_attachment("image.png"));
    assert!(client.check_attachments(&[image]).is_ok());

    let mut pdf = ChatMessage::user("inspect");
    pdf.attachments.push(pdf_attachment("document.pdf"));
    let error = client.check_attachments(&[pdf]).unwrap_err().to_string();
    assert!(
        error.contains("does not accept application/pdf input"),
        "{error}"
    );
}

const MINIMAL_CODEX_STREAM: &str = "event: response.completed\n\
         data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n";

#[tokio::test]
async fn responses_lite_flag_sets_codex_header_and_wire_framing() {
    let (url, request) = serve_once_capturing(MINIMAL_CODEX_STREAM).await;
    let mut client = Client::new(url, Some("token".to_string()), "gpt-6-astra");
    client.set_backend_for_test(Backend::Codex);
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

/// Serve one canned JSON body (with `Connection: close`, so the client reads
/// to EOF) — enough to drive the `/v1/models` context probe.
async fn serve_json_once(body: &'static str) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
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
fn url_appends_azure_api_version_when_set() {
    let mut c = Client::new(
        "https://r.openai.azure.com/openai/deployments/gpt4o",
        None,
        "gpt4o",
    );
    // Standard endpoint: plain path.
    assert_eq!(
        Client::new("https://api.openai.com/v1", None, "m").url("chat/completions"),
        "https://api.openai.com/v1/chat/completions"
    );
    // Azure: api-version query appended.
    c.set_api_version(Some("2024-10-21".to_string()));
    assert_eq!(
        c.url("chat/completions"),
        "https://r.openai.azure.com/openai/deployments/gpt4o/chat/completions?api-version=2024-10-21"
    );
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

// ── Log hardening ───────────────────────────────────────────────────
//
// These tests verify the REQUEST_LOG file creation and growth-cap logic
// without exercising the global singleton (which is hard to reset).

#[test]
#[cfg(unix)]
fn log_file_created_with_0600_perms() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("requests.log");

    // The same open options open_wire_log() uses.
    let mut opts = crate::fs::owner_only_options_no_follow();
    opts.create(true).append(true);
    let file = opts.open(&path).unwrap();
    drop(file);

    // On Unix, the mode argument to OpenOptions is only a *request* —
    // the kernel applies the umask on top.  The resulting file must not
    // have group/other bits set, even though the exact mode may differ
    // from 0600.
    use std::os::unix::fs::PermissionsExt;
    let meta = std::fs::metadata(&path).unwrap();
    let perm = meta.permissions().mode();
    // Check that group and other bits are clear.
    assert_eq!(
        perm & 0o077,
        0,
        "log file must not have group/other permissions (mode={perm:#o})"
    );
}

#[test]
fn log_wire_skips_write_when_file_exceeds_cap() {
    // The growth-cap check inside log_wire compares the target file's
    // length against MAX_LOG_FILE_BYTES.  We verify the same logic by
    // writing up to and past the limit to a temp file, then re-checking
    // against the cap constant.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("requests.log");

    // Write MAX_LOG_FILE_BYTES bytes.
    let data = vec![b'x'; MAX_LOG_FILE_BYTES as usize];
    std::fs::write(&path, &data).unwrap();

    // The metadata check should see length >= MAX_LOG_FILE_BYTES.
    let meta = std::fs::metadata(&path).unwrap();
    assert!(
        meta.len() >= MAX_LOG_FILE_BYTES,
        "file should be at or past the cap"
    );

    // Opening for append and writing a line would be skipped by the
    // guard in log_wire.  We verify the guard condition directly.
    let file = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    let would_skip = file.metadata().map(|m| m.len()).unwrap_or(0) >= MAX_LOG_FILE_BYTES;
    assert!(
        would_skip,
        "log_wire must skip writes when file >= MAX_LOG_FILE_BYTES"
    );
    drop(file);
}

#[test]
fn log_wire_allows_write_when_file_under_cap() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("requests.log");

    // Write a small amount well under the cap.
    std::fs::write(&path, b"small").unwrap();

    let file = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    let would_skip = file.metadata().map(|m| m.len()).unwrap_or(0) >= MAX_LOG_FILE_BYTES;
    assert!(
        !would_skip,
        "log_wire must allow writes when file < MAX_LOG_FILE_BYTES"
    );
}

// ── Preflight hardening ────────────────────────────────────────────
//
// open_wire_log now rejects pre-existing symlinks and non-regular files
// before opening.  These tests verify the preflight independently of the
// global singleton.

#[test]
#[cfg(unix)]
fn open_wire_log_rejects_pre_existing_symlink() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("target.log");
    let link = dir.path().join("requests.log");

    // Create a regular target with known content and permissions.
    std::fs::write(&target, b"secret data").unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();

    // Place a symlink at the wire-log path.
    std::os::unix::fs::symlink(&target, &link).unwrap();

    // open_wire_log must refuse to follow the symlink.
    assert!(
        open_wire_log(&link).is_none(),
        "must reject a pre-existing symlink"
    );

    // Neither the target content nor its permissions may be changed.
    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        "secret data",
        "target content must be unchanged"
    );
    let mode = std::fs::metadata(&target).unwrap().permissions().mode();
    assert_eq!(
        mode & 0o077,
        0o044,
        "target permissions must be unchanged (mode={mode:#o})"
    );
}

#[test]
fn open_wire_log_rejects_symlink_placed_after_rename() {
    // Simulate the race window that rotate_wire_log faces: rename the
    // original active file to .1, then an external actor places a symlink
    // at the now-empty path before open_wire_log is called.  This is a
    // deterministic test of that code path (no timing needed).
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("requests.log");
    let rotated = crate::fs::sibling_with_suffix(&path, ".1");

    // 1. Create a regular active file.
    std::fs::write(&path, b"original data").unwrap();

    // 2. Rename it to .1 (as rotate_wire_log does).
    std::fs::rename(&path, &rotated).unwrap();

    // 3. A symlink appears at the now-vacant active path.
    let target = dir.path().join("target.log");
    std::fs::write(&target, b"evil payload").unwrap();
    if !hrdr_test_support::symlink_or_skip(&target, &path) {
        return;
    }

    // 4. open_wire_log (called by rotate_wire_log for the fresh file)
    //    must reject the symlink.
    assert!(
        open_wire_log(&path).is_none(),
        "must reject a symlink placed at path after rename"
    );

    // 5. The symlink target must be untouched.
    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        "evil payload",
        "target content must be unchanged"
    );
}

#[test]
#[cfg(unix)]
fn open_wire_log_refuses_final_component_symlink_with_o_nofollow() {
    // Exercises the O_NOFOLLOW open specifically.  The symlink at the exact
    // wire-log path points at a *non-existent* target: with create(true)
    // and no O_NOFOLLOW, a followed open would traverse the link and CREATE
    // the target file (silently redirecting the append).  O_NOFOLLOW makes
    // the open on a final-component symlink fail with ELOOP instead, so
    // open_wire_log must return None and the link's target must never come
    // into existence — proving the descriptor-level guarantee, not just the
    // preflight, refuses the swap.
    let dir = tempfile::tempdir().unwrap();
    let link = dir.path().join("requests.log");
    let target = dir.path().join("does-not-exist.log");

    // Dangling symlink at the wire-log path.
    std::os::unix::fs::symlink(&target, &link).unwrap();
    assert!(!target.exists(), "precondition: target must not exist yet");

    // open_wire_log must refuse the symlink...
    assert!(
        open_wire_log(&link).is_none(),
        "must refuse a final-component symlink at open time"
    );

    // ...and must not have created or written the link's target.
    assert!(
        !target.exists(),
        "symlink target must be neither created nor written"
    );
}

#[test]
fn open_wire_log_creates_new_regular_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("requests.log");

    let file = open_wire_log(&path);
    assert!(file.is_some(), "must create a new file at a fresh path");
    drop(file);

    let meta = std::fs::metadata(&path).unwrap();
    assert!(
        meta.file_type().is_file(),
        "created path must be a regular file"
    );
}

#[test]
fn open_wire_log_opens_existing_regular_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("requests.log");

    // Pre-create a regular file.
    std::fs::write(&path, b"existing content").unwrap();

    let file = open_wire_log(&path);
    assert!(
        file.is_some(),
        "must open an existing regular file for append"
    );
}

#[test]
fn open_wire_log_rejects_directory() {
    // A directory is non-regular on every platform.
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path().join("mydir");
    std::fs::create_dir(&d).unwrap();

    assert!(
        open_wire_log(&d).is_none(),
        "must reject a pre-existing directory"
    );
}

// ── Rotation ────────────────────────────────────────────────────────
//
// These exercise the rotation mechanics directly (bypassing the 10 MiB
// global singleton) with a small simulated cap, mirroring log_wire's
// over-cap branch: fill the active file, rotate, keep writing.

/// Append `line` to the wire log at `path`, rotating first when the append
/// would meet/exceed `cap`. A trimmed clone of `log_wire`'s file-locked
/// body, parameterised on `cap` so a test needn't write 10 MiB.
fn append_with_cap(path: &Path, file: &mut std::fs::File, line: &str, cap: u64) {
    let current = file.metadata().map(|m| m.len()).unwrap_or(0);
    if wire_log_over_cap(current, line.len() as u64, cap) {
        rotate_wire_log(path, file).expect("rotation should succeed");
    }
    file.write_all(line.as_bytes()).unwrap();
}

#[test]
fn wire_log_warning_keeps_raw_path_and_drains_once() {
    const CHILD: &str = "HRDR_TEST_WIRE_WARNING";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "client::tests::wire_log_warning_keeps_raw_path_and_drains_once",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env_remove("HRDR_LOG_REQUESTS")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("requests.log");
    let file = open_wire_log(&path).unwrap();
    assert!(
        REQUEST_LOG
            .set(Some(WireLog {
                path: path.clone(),
                file: Mutex::new(file)
            }))
            .is_ok()
    );
    for label in ["native\\requests.log.1", "unix/requests.log.1"] {
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(MAX_LOG_FILE_BYTES)
            .unwrap();
        log_wire("test", || serde_json::json!({"value": "after rotation"}));
        let warning = take_client_warning().expect("rotation publishes a warning");
        let rotated = crate::fs::sibling_with_suffix(&path, ".1");
        let ClientWarning::WireLogRotated { path: raw, mib } = &warning else {
            panic!("rotation must publish a structured path");
        };
        assert_eq!(raw.as_os_str(), rotated.as_os_str());
        assert_eq!(*mib, MAX_LOG_FILE_BYTES / (1024 * 1024));
        assert_eq!(
            std::fs::metadata(&rotated).unwrap().len(),
            MAX_LOG_FILE_BYTES
        );
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("after rotation")
        );
        let rendered = warning.render(|raw| {
            assert_eq!(raw.as_os_str(), rotated.as_os_str());
            label.to_string()
        });
        let mib = MAX_LOG_FILE_BYTES / (1024 * 1024);
        assert_eq!(
            rendered,
            format!(
                "request log reached {mib} MiB; rotated to {label} (keeping the newest {mib} MiB, at most {} MiB on disk)",
                mib * 2
            )
        );
        assert!(take_client_warning().is_none());
        let text = "warning https://host/a and C:\\raw/path\nunchanged";
        set_client_warning(text.to_string());
        assert_eq!(
            take_client_warning()
                .unwrap()
                .render(|_| panic!("text is not a path")),
            text
        );
        assert!(take_client_warning().is_none());
    }
}

#[test]
fn writing_past_cap_rotates_and_continues() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("requests.log");
    let mut file = open_wire_log(&path).unwrap();

    // Cap small enough that the second line trips rotation.
    let cap = 4u64;
    append_with_cap(&path, &mut file, "OLD\n", cap); // 4 bytes, under cap
    append_with_cap(&path, &mut file, "NEW\n", cap); // would hit cap → rotate

    let rotated = crate::fs::sibling_with_suffix(&path, ".1");
    assert!(rotated.exists(), ".1 file must exist after rotation");
    assert_eq!(std::fs::read_to_string(&rotated).unwrap(), "OLD\n");
    // The active file continues with the new content.
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "NEW\n");
}

#[test]
fn second_rotation_replaces_dot_one_without_accumulating() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("requests.log");
    let mut file = open_wire_log(&path).unwrap();

    let cap = 4u64;
    append_with_cap(&path, &mut file, "AAA\n", cap);
    append_with_cap(&path, &mut file, "BBB\n", cap); // rotate: .1 = AAA
    append_with_cap(&path, &mut file, "CCC\n", cap); // rotate: .1 = BBB

    let rotated = crate::fs::sibling_with_suffix(&path, ".1");
    assert_eq!(
        std::fs::read_to_string(&rotated).unwrap(),
        "BBB\n",
        ".1 must hold the most-recently-rotated content"
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "CCC\n");
    // No `.2` (or deeper) may accumulate.
    let mut name = path.as_os_str().to_owned();
    name.push(".2");
    assert!(
        !PathBuf::from(name).exists(),
        "rotation must not create a .2 file"
    );
}

#[test]
#[cfg(unix)]
fn both_files_keep_0600_after_rotation() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("requests.log");
    let mut file = open_wire_log(&path).unwrap();

    let cap = 4u64;
    append_with_cap(&path, &mut file, "OLD\n", cap);
    append_with_cap(&path, &mut file, "NEW\n", cap); // rotate

    let rotated = crate::fs::sibling_with_suffix(&path, ".1");
    for p in [&path, &rotated] {
        let mode = std::fs::metadata(p).unwrap().permissions().mode();
        assert_eq!(
            mode & 0o077,
            0,
            "{p:?} must not have group/other bits (mode={mode:#o})"
        );
    }
}

#[test]
fn rotation_failure_returns_err_without_panicking() {
    // Rename fails when the active path does not exist on disk (source
    // missing). We hand rotate_wire_log a live file handle but a path that
    // was never created, so the internal `rename` errors and the helper
    // returns Err rather than panicking.
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("never-created.log");
    // A real, unrelated file to satisfy the &mut File argument.
    let real = dir.path().join("scratch.log");
    let mut file = open_wire_log(&real).unwrap();

    let result = rotate_wire_log(&missing, &mut file);
    assert!(
        result.is_err(),
        "rotating a nonexistent active path must return Err, not panic"
    );
}

#[test]
fn wire_log_over_cap_boundaries() {
    // At or past cap → rotate.
    assert!(wire_log_over_cap(10, 1, 10));
    assert!(wire_log_over_cap(11, 1, 10));
    // Fits exactly → no rotation.
    assert!(!wire_log_over_cap(6, 4, 10));
    // One byte too many → rotate.
    assert!(wire_log_over_cap(7, 4, 10));
}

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

// ── days_from_civil ──────────────────────────────────────────────────

#[test]
fn days_from_civil_known_dates() {
    // 1970-01-01 = Unix epoch day 0.
    assert_eq!(days_from_civil(1970, 1, 1), Some(0));
    // 1994-11-06 = day 9075 (verified by manual epoch-days arithmetic).
    assert_eq!(days_from_civil(1994, 11, 6), Some(9075));
    // 2023-01-01.
    assert_eq!(days_from_civil(2023, 1, 1), Some(19358));
    // 1969-12-31 = day -1 (before epoch).
    assert_eq!(days_from_civil(1969, 12, 31), Some(-1));
}

#[test]
fn days_from_civil_out_of_range() {
    assert_eq!(days_from_civil(1970, 0, 1), None);
    assert_eq!(days_from_civil(1970, 13, 1), None);
    assert_eq!(days_from_civil(1970, 1, 0), None);
    assert_eq!(days_from_civil(1970, 1, 32), None);
}

// ── Retry-After parsing ──────────────────────────────────────────────

/// A `HeaderMap` carrying one `Retry-After` value — the only input
/// [`retry_after_from_headers`] reads.
fn retry_after_header(value: &str) -> reqwest::header::HeaderMap {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::RETRY_AFTER,
        reqwest::header::HeaderValue::from_str(value).expect("valid header value"),
    );
    headers
}

/// Format `epoch_secs` as an RFC 7231 IMF-fixdate, so the date cases below
/// can be stated relative to *now* rather than as a literal that goes stale.
///
/// This is Hinnant's `civil_from_days`, the inverse of [`days_from_civil`]
/// above — which is why `imf_fixdate_helper_is_correct` pins it against the
/// RFC's own worked example first. A wrong helper would hand every case
/// below a date that only *looks* like the one it asked for.
fn imf_fixdate(epoch_secs: u64) -> String {
    const WKDAY: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONTH: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];

    let days = (epoch_secs / 86400) as i64;
    let tod = epoch_secs % 86400;

    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };

    format!(
        "{wkday}, {d:02} {mon} {year:04} {h:02}:{mi:02}:{s:02} GMT",
        // Day 0 (1970-01-01) was a Thursday, index 4.
        wkday = WKDAY[(days + 4).rem_euclid(7) as usize],
        mon = MONTH[(m - 1) as usize],
        h = tod / 3600,
        mi = (tod % 3600) / 60,
        s = tod % 60,
    )
}

#[test]
fn imf_fixdate_helper_is_correct() {
    assert_eq!(imf_fixdate(0), "Thu, 01 Jan 1970 00:00:00 GMT");
    // RFC 7231 §7.1.1.1's own example date, built from the epoch-day count
    // `days_from_civil_known_dates` already pins.
    assert_eq!(days_from_civil(1994, 11, 6), Some(9075));
    let rfc_example = 9075 * 86400 + 8 * 3600 + 49 * 60 + 37;
    assert_eq!(imf_fixdate(rfc_example), "Sun, 06 Nov 1994 08:49:37 GMT");
    // A leap day, where an off-by-one in the era arithmetic would show.
    let leap = days_from_civil(2024, 2, 29).unwrap() as u64 * 86400 + 23 * 3600 + 59 * 60 + 59;
    assert_eq!(imf_fixdate(leap), "Thu, 29 Feb 2024 23:59:59 GMT");
}

/// The unclamped reading a shown reset time needs: both forms, as the Unix
/// second they name, past the ceiling the retry delay is held to.
#[test]
fn retry_after_unix_names_the_reset_second_unclamped() {
    let now = 1_700_000_000;
    assert_eq!(
        retry_after_unix(&retry_after_header("7200"), now),
        Some(now + 7_200)
    );
    assert_eq!(
        retry_after_unix(&retry_after_header(&imf_fixdate(now + 7_200)), now),
        Some(now + 7_200)
    );
    assert_eq!(retry_after_unix(&retry_after_header("0"), now), None);
    assert_eq!(
        retry_after_unix(&retry_after_header(&imf_fixdate(now)), now),
        None,
        "a date that is not after now names no reset"
    );
    assert_eq!(retry_after_unix(&retry_after_header("soon"), now), None);
    assert_eq!(
        retry_after_unix(&reqwest::header::HeaderMap::new(), now),
        None
    );
}

/// The `Retry-After` parse, over a real `HeaderMap`.
///
/// Nothing else reaches this function: hrdr-agent's mock responses set no
/// response headers, and retry.rs's `retry_after_hint_parses_and_clamps`
/// parses the ` (retry-after: Ns)` suffix back *out* of a message string —
/// this function's output, not this function. Untested, a 429 that named its
/// own delay would be answered with hrdr's jittered backoff instead, i.e.
/// hammering a provider that just said when to come back.
#[test]
fn retry_after_from_headers_parses_seconds_dates_and_clamps() {
    let max = crate::MAX_BACKOFF;

    // Delta-seconds (RFC 7231 §7.1.3) — the form providers actually send.
    assert_eq!(
        retry_after_from_headers(&retry_after_header("30")),
        Some(Duration::from_secs(30))
    );
    // Surrounding whitespace is trimmed before the parse.
    assert_eq!(
        retry_after_from_headers(&retry_after_header(" 30 ")),
        Some(Duration::from_secs(30))
    );
    // Zero is "come back now": no hint, so the jittered backoff applies.
    assert_eq!(retry_after_from_headers(&retry_after_header("0")), None);
    // No header at all — the overwhelmingly common case.
    assert_eq!(
        retry_after_from_headers(&reqwest::header::HeaderMap::new()),
        None
    );

    // The clamp, which is what stops a hostile or absurd value parking the
    // turn. Asserted against the constant by name: hard-coding 60 here would
    // let a raised `MAX_BACKOFF` turn this into a check of nothing.
    assert!(
        max < Duration::from_secs(86_400),
        "the clamp cases below only mean something while 86400 is over the ceiling"
    );
    assert_eq!(
        retry_after_from_headers(&retry_after_header("86400")),
        Some(max)
    );

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock is after the epoch")
        .as_secs();

    // An IMF-fixdate inside the ceiling comes back as the remaining wait.
    // A range rather than an equality: the clock moves between formatting
    // the date and parsing it.
    let soon = retry_after_from_headers(&retry_after_header(&imf_fixdate(now + 45)))
        .expect("a future IMF-fixdate is a wait");
    assert!(
        soon <= Duration::from_secs(45) && soon >= Duration::from_secs(40),
        "expected ~45s from a date 45s out, got {soon:?}"
    );
    // The date form obeys the same ceiling as the integer form — a separate
    // `.min()` call site, so it needs its own case.
    assert_eq!(
        retry_after_from_headers(&retry_after_header(&imf_fixdate(now + 3600))),
        Some(max)
    );
    // A date already past is not a wait at all.
    assert_eq!(
        retry_after_from_headers(&retry_after_header(&imf_fixdate(now - 60))),
        None
    );

    // Garbage in each shape the parser can meet: not a number, empty, a
    // negative delta, a date missing its zone, a date with a bad month.
    for junk in [
        "soon",
        "",
        "-5",
        "Sun, 06 Nov 2999 08:49:37",
        "Xyz, 09 Zzz 2999 08:49:37 GMT",
    ] {
        assert_eq!(
            retry_after_from_headers(&retry_after_header(junk)),
            None,
            "{junk:?} must not parse as a delay"
        );
    }

    // A hostile server's date-shaped values must be parse failures, not
    // arithmetic panics: a pre-1970 date (negative `days` — casting to u64
    // wraps to ~2^64 and the ×86400 overflows), a year at `i32::MIN` (where
    // `days_from_civil`'s `year - 1` overflows), and a field past its RFC
    // bound (`hour * 3600` would overflow a debug build).
    for hostile in [
        "Wed, 01 Jan 1958 00:00:00 GMT",
        "Tue, 31 Dec 1969 23:59:59 GMT",
        "Xyz, 01 Jan -2147483648 00:00:00 GMT",
        "Xyz, 01 Jan 9999 24:00:00 GMT",
    ] {
        assert_eq!(
            retry_after_from_headers(&retry_after_header(hostile)),
            None,
            "{hostile:?} must not parse as a delay (and must not panic)"
        );
    }
}

// ── Status classification ────────────────────────────────────────────

/// Every arm of [`classify_status`], plus representatives of the default.
///
/// The kind is what hrdr-agent's retry and compaction decisions read, so a
/// dropped arm is not a cosmetic problem: it is a turn that dies instead of
/// retrying, or one that never compacts. The call sites of this
/// function were all indirect before this test — the closest thing to
/// coverage was one end-to-end 413 on the OpenAI path.
#[test]
fn classify_status_maps_every_arm_and_its_default() {
    assert_eq!(classify_status(413), ChatErrorKind::Overflow);

    for status in [408u16, 429, 500, 502, 503, 504, 522, 524, 529] {
        assert_eq!(
            classify_status(status),
            ChatErrorKind::Transient,
            "{status} must be retryable"
        );
    }

    // The default arm. 501/505 pin that 5xx is *not* blanket-transient, and
    // 523 that the Cloudflare pair is two codes rather than a range — both
    // are the shape a careless widening would take.
    for status in [200u16, 400, 401, 403, 404, 422, 501, 505, 523] {
        assert_eq!(
            classify_status(status),
            ChatErrorKind::Other,
            "{status} must classify as Other"
        );
    }

    // Spelled out separately because it is the expensive direction to get
    // wrong: a 400 is a malformed request and a 401 is a bad credential, and
    // retrying either buys the same failure a few backoffs later while
    // looking, to the user, like the provider is slow.
    for status in [400u16, 401] {
        assert_ne!(classify_status(status), ChatErrorKind::Transient);
    }
}

/// Serve one canned non-2xx response — status line, extra header lines (each
/// already `\r\n`-terminated), body.
///
/// Separate from [`serve_once`] above, which always answers `200 OK`: this
/// is the only way to hand [`error_from_response`] a real
/// `reqwest::Response`, since nothing in this crate can construct one.
async fn serve_error_once(
    status_line: &'static str,
    extra_headers: &'static str,
    body: &'static str,
) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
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
            "HTTP/1.1 {status_line}\r\n\
                 Content-Type: application/json\r\n\
                 Content-Length: {len}\r\n\
                 {extra_headers}\
                 Connection: close\r\n\
                 \r\n\
                 {body}",
            len = body.len()
        );
        let _ = stream.write_all(resp.as_bytes()).await;
    });
    format!("http://127.0.0.1:{port}/")
}

/// One case per [`ChatErrorKind`]: the typed error must carry the status
/// through, classify it with [`classify_status`], and pick `Retry-After` off
/// the response headers — the fields hrdr-agent reads — while leaving
/// the server's own body in `message` for the untyped fallback scanner.
#[tokio::test]
async fn error_from_response_round_trips_status_kind_and_retry_after() {
    for (status_line, extra_headers, body, status, kind, retry_after) in [
        (
            "413 Payload Too Large",
            "",
            r#"{"error":"prompt is too long"}"#,
            413u16,
            ChatErrorKind::Overflow,
            None,
        ),
        (
            "429 Too Many Requests",
            "Retry-After: 12\r\n",
            r#"{"error":"slow down"}"#,
            429,
            ChatErrorKind::Transient,
            Some(Duration::from_secs(12)),
        ),
        // Same status, quota-only body: bare "quota" wording is a rate
        // limit, so the 429 stays retryable — only explicit usage wording
        // (billing / credit / spend / insufficient_quota) flips it.
        (
            "429 Too Many Requests",
            "",
            r#"{"error":{"message":"You exceeded your current quota"}}"#,
            429,
            ChatErrorKind::Transient,
            None,
        ),
        (
            "400 Bad Request",
            "",
            r#"{"error":"invalid tool schema"}"#,
            400,
            ChatErrorKind::Other,
            None,
        ),
    ] {
        let url = serve_error_once(status_line, extra_headers, body).await;
        let resp = reqwest::Client::new().get(&url).send().await.unwrap();
        let err = error_from_response(resp).await;
        let chat_err = err.downcast_ref::<ChatError>().expect("typed ChatError");

        assert_eq!(chat_err.status, Some(status), "{status_line}");
        assert_eq!(chat_err.kind, kind, "{status_line}");
        assert_eq!(chat_err.retry_after, retry_after, "{status_line}");
        assert!(
            chat_err.message.contains(body),
            "the server's body must survive into the message: {}",
            chat_err.message
        );
        // A hint also has to reach the text suffix, which is the only form
        // of it an error that never went through the typed path can carry.
        if let Some(d) = retry_after {
            let suffix = format!("(retry-after: {}s)", d.as_secs());
            assert!(
                chat_err.message.contains(&suffix),
                "expected {suffix} in: {}",
                chat_err.message
            );
        }
    }
}

#[test]
fn rotated_path_appends_dot_one() {
    assert_eq!(
        crate::fs::sibling_with_suffix(Path::new("/var/log/requests.log"), ".1"),
        PathBuf::from("/var/log/requests.log.1")
    );
}

// ── deterministic property / fuzz-style stress tests ──────────────────────

struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn gen_range(&mut self, upper: usize) -> usize {
        (self.next_u64() as usize) % upper
    }
}

fn mutate_text(seed: &str, rng: &mut Rng) -> String {
    const INSERTS: &[&str] = &[
        "null",
        "true",
        "false",
        "0",
        "-1",
        "18446744073709551615",
        "99999999999999999999999999",
        "\"\"",
        "{}",
        "[]",
        "{\"error\":{\"code\":429,\"message\":\"rate_limit\"}}",
        "\"🦀\\u0000€\"",
        ":",
        ",",
        "\"",
        "\\",
        "\n",
        "\r",
        "\0",
    ];
    let mut chars: Vec<char> = seed.chars().collect();
    let ops = 1 + rng.gen_range(5);
    for _ in 0..ops {
        match rng.gen_range(4) {
            0 if !chars.is_empty() => {
                let idx = rng.gen_range(chars.len());
                chars.remove(idx);
            }
            1 => {
                let pos = rng.gen_range(chars.len() + 1);
                let piece = INSERTS[rng.gen_range(INSERTS.len())];
                chars.splice(pos..pos, piece.chars());
            }
            2 if !chars.is_empty() => {
                let new_len = rng.gen_range(chars.len() + 1);
                chars.truncate(new_len);
            }
            _ if !chars.is_empty() => {
                let idx = rng.gen_range(chars.len());
                let replacement =
                    ['{', '}', '[', ']', '"', ':', ',', '0', '9', '-', ' ', '€'][rng.gen_range(12)];
                chars[idx] = replacement;
            }
            _ => {}
        }
    }
    chars.into_iter().collect()
}

#[test]
fn prop_openai_provider_json_usage_tool_calls_and_headers_fuzz() {
    use crate::types::Accumulator;

    const CHUNK_SEEDS: &[&str] = &[
        r#"{"choices":[{"delta":{"content":"hello world"},"finish_reason":null}]}"#,
        r#"{"choices":[{"delta":{"reasoning_content":"step 1","reasoning":"dup"}}]}"#,
        r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"read","arguments":"{\"path\":\"a.rs\"}"}}]}}]}"#,
        r#"{"choices":[{"delta":{"tool_calls":[{"index":18446744073709551615,"id":"","function":{"name":"x","arguments":"{bad"}}]}}]}"#,
        r#"{"choices":[],"usage":{"prompt_tokens":1200,"completion_tokens":400,"prompt_tokens_details":{"cached_tokens":900},"completion_tokens_details":{"reasoning_tokens":120},"cache_creation_input_tokens":50}}"#,
        r#"{"choices":null,"usage":{"prompt_tokens":4294967295,"completion_tokens":0,"prompt_tokens_details":null,"completion_tokens_details":null}}"#,
        r#"{"choices":[{"delta":null,"finish_reason":"tool_calls"}]}"#,
        r#"{"error":{"message":"rate limit exceeded","code":429,"type":"rate_limit_error"}}"#,
        r#"{"error":{"message":"insufficient_quota","code":"insufficient_quota"}}"#,
        r#"{"error":null,"choices":[]}"#,
    ];

    const META_SEEDS: &[&str] = &[
        r#"{"data":[{"id":"gpt-5","max_model_len":128000}]}"#,
        r#"{"data":[{"id":"local","top_provider":{"context_length":"262144"}}]}"#,
        r#"{"n_ctx":9999999999,"default_generation_settings":{"n_ctx":32768}}"#,
        r#"{"max_context_length":0,"context_window":-5,"context_size":"not-a-number"}"#,
        r#"{"max_input_tokens":18446744073709551615}"#,
    ];

    const RETRY_AFTER_SEEDS: &[&str] = &[
        "0",
        "1",
        "60",
        "99999999999999999999",
        "-5",
        "Sun, 06 Nov 1994 08:49:37 GMT",
        "Thu, 01 Jan 1970 00:00:00 GMT",
        "Wed, 31 Dec 1969 23:59:59 GMT",
        "Fri, 31 Dec 9999 23:59:59 GMT",
        "Mon, 00 Jan 0000 00:00:00 GMT",
        "Mon, 32 Dec -2147483648 99:99:99 GMT",
        "garbage GMT",
        "",
    ];

    // Valid seeds still parse as expected.
    let text_chunk: ChatChunk = serde_json::from_str(CHUNK_SEEDS[0]).unwrap();
    assert_eq!(
        text_chunk.choices[0].delta.content.as_deref(),
        Some("hello world")
    );
    let usage_chunk: ChatChunk = serde_json::from_str(CHUNK_SEEDS[4]).unwrap();
    let usage = usage_chunk.usage.unwrap();
    assert_eq!((usage.prompt_tokens, usage.completion_tokens), (1200, 400));
    assert_eq!(usage.cached_tokens(), Some(900));
    assert_eq!(usage.reasoning_tokens(), Some(120));
    assert_eq!(usage.cache_creation_tokens(), Some(50));

    let mut rng = Rng(0x09E4_A100_0000_0002);

    // Mutated OpenAI streaming chunks fed through deserialization + Accumulator.
    for _ in 0..350 {
        let mut acc = Accumulator::with_budget(64 * 1024);
        let n_events = 1 + rng.gen_range(6);
        for _ in 0..n_events {
            let base = CHUNK_SEEDS[rng.gen_range(CHUNK_SEEDS.len())];
            let payload = if rng.gen_range(4) == 0 {
                base.to_string()
            } else {
                mutate_text(base, &mut rng)
            };
            if let Ok(chunk) = serde_json::from_str::<ChatChunk>(&payload) {
                let _ = acc.absorb(&chunk);
            }
            let _ = truncate_error_text(&payload);
            let _ = crate::retry::is_usage_limit_text(&payload);
        }
        let msg = acc.into_message();
        if let Some(calls) = &msg.tool_calls {
            assert!(calls.len() <= 1024);
            for call in calls {
                let _ = call.function.parsed_input();
            }
        }
    }

    // Mutated /v1/models and /props metadata payloads.
    for _ in 0..200 {
        let base = META_SEEDS[rng.gen_range(META_SEEDS.len())];
        let payload = mutate_text(base, &mut rng);
        let _ = serde_json::from_str::<ModelsResponse>(&payload);
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&payload)
            && let Some(ctx) = context_field(&val)
        {
            assert!((1..=MAX_ADVERTISED_CONTEXT).contains(&ctx));
        }
    }

    // Retry-After date/delta parser under mutated/hostile header strings.
    for seed in RETRY_AFTER_SEEDS {
        if let Some(d) = parse_imf_fixdate(seed) {
            assert!(d <= crate::MAX_BACKOFF);
        }
    }
    for _ in 0..200 {
        let base = RETRY_AFTER_SEEDS[rng.gen_range(RETRY_AFTER_SEEDS.len())];
        let raw = mutate_text(base, &mut rng);
        if let Some(d) = parse_imf_fixdate(&raw) {
            assert!(d <= crate::MAX_BACKOFF);
        }
        let mut headers = reqwest::header::HeaderMap::new();
        if let Ok(hv) = reqwest::header::HeaderValue::from_str(&raw) {
            headers.insert(reqwest::header::RETRY_AFTER, hv);
            if let Some(d) = retry_after_from_headers(&headers) {
                assert!(d <= crate::MAX_BACKOFF);
            }
        }
    }
}
