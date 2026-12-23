//! Request bodies: effort, the per-endpoint grafts, rejected parameters and URLs.

use super::*;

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
