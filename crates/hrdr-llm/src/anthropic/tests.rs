use super::*;
use crate::types::{
    FunctionCall,
    MessageOrigin,
    ToolCall,
};
use futures_util::StreamExt;

fn sys(t: &str) -> ChatMessage {
    ChatMessage::system(t)
}
fn user(t: &str) -> ChatMessage {
    ChatMessage::user(t)
}

/// `build_body` with everything optional left off — the shape every
/// attachment test below needs.
fn body_of(messages: &[ChatMessage]) -> Value {
    build_body(
        "claude",
        1024,
        None,
        None,
        None,
        &[],
        CacheMode::Off,
        false,
        None,
        messages,
        &[],
    )
}

/// A user turn with attachments: `image`/`document` blocks first, text
/// last. The exact block shapes are asserted in [`crate::media`]; what this
/// pins is the ordering and that they land in the user message at all.
#[test]
fn attachments_render_before_the_text_block() {
    use crate::media::tests::{
        pdf_attachment,
        png_attachment,
    };
    let mut m = ChatMessage::user("what is in these");
    m.attachments = vec![png_attachment("a.png"), pdf_attachment("b.pdf")];
    let body = body_of(&[m]);
    let content = body["messages"][0]["content"].as_array().unwrap();
    assert_eq!(content.len(), 3);
    assert_eq!(content[0]["type"], "image");
    assert_eq!(content[0]["source"]["media_type"], "image/png");
    assert_eq!(content[0]["source"]["type"], "base64");
    assert_eq!(content[1]["type"], "document");
    assert_eq!(content[1]["source"]["media_type"], "application/pdf");
    assert_eq!(
        content[2],
        json!({ "type": "text", "text": "what is in these" }),
        "the text block comes last: {body}"
    );
}

/// Two images on one turn keep their order, and an attachment-only message
/// (no text at all) is still a message.
#[test]
fn two_images_keep_their_order_and_need_no_text() {
    use crate::media::tests::png_attachment;
    let mut m = ChatMessage::user("");
    m.content = None;
    m.attachments = vec![png_attachment("first.png"), png_attachment("second.png")];
    let body = body_of(&[m]);
    let content = body["messages"][0]["content"].as_array().unwrap();
    assert_eq!(content.len(), 2, "no text block was invented: {body}");
    assert!(content.iter().all(|b| b["type"] == "image"));
}

/// The regression that matters most: a history with no attachments
/// serializes byte-for-byte as it did before attachments existed.
#[test]
fn a_history_without_attachments_is_unchanged() {
    let msgs = vec![
        sys("you are hrdr"),
        user("hi"),
        ChatMessage::assistant("hello"),
        ChatMessage::tool_result("t1", "output"),
        user(""),
    ];
    let body = body_of(&msgs);
    // Written out rather than compared against a second `build_body` call,
    // which would pass even if both sides were wrong.
    assert_eq!(
        body["messages"],
        json!([
            { "role": "user", "content": [{ "type": "text", "text": "hi" }] },
            { "role": "assistant", "content": [{ "type": "text", "text": "hello" }] },
            { "role": "user", "content": [{
                "type": "tool_result", "tool_use_id": "t1", "content": "output",
            }]},
        ])
    );
    assert_eq!(
        body["system"],
        json!([{ "type": "text", "text": "you are hrdr" }])
    );
}

#[test]
fn system_is_hoisted_and_messages_alternate() {
    let msgs = vec![sys("you are hrdr"), user("hi"), user("still me")];
    let body = build_body(
        "claude",
        1024,
        None,
        None,
        None,
        &[],
        CacheMode::Off,
        false,
        None,
        &msgs,
        &[],
    );
    // System hoisted to a top-level block array.
    assert_eq!(body["system"][0]["text"], "you are hrdr");
    // Two consecutive user turns coalesce into one message.
    let m = body["messages"].as_array().unwrap();
    assert_eq!(m.len(), 1);
    assert_eq!(m[0]["role"], "user");
    assert_eq!(m[0]["content"].as_array().unwrap().len(), 2);
    assert_eq!(body["max_tokens"], 1024);
    assert_eq!(body["stream"], true);
}

#[test]
fn tool_calls_and_results_map_to_blocks() {
    let assistant = ChatMessage {
        role: Role::Assistant,
        content: Some("let me check".into()),
        reasoning_content: None,
        anthropic_thinking_blocks: vec![],
        responses_reasoning_items: vec![],
        attachments: vec![],
        origin: MessageOrigin::User,
        tool_calls: Some(vec![ToolCall {
            id: "toolu_1".into(),
            kind: "function".into(),
            function: FunctionCall {
                name: "read".into(),
                arguments: r#"{"path":"a.rs"}"#.into(),
                parsed_arguments: None,
            },
        }]),
        tool_call_id: None,
        name: None,
    };
    let result = ChatMessage::tool_result("toolu_1", "file body");
    let body = build_body(
        "claude",
        512,
        None,
        None,
        None,
        &[],
        CacheMode::Off,
        false,
        None,
        &[user("go"), assistant, result],
        &[],
    );
    let m = body["messages"].as_array().unwrap();
    // user, assistant(text+tool_use), user(tool_result)
    assert_eq!(m.len(), 3);
    assert_eq!(m[1]["role"], "assistant");
    assert_eq!(m[1]["content"][0]["type"], "text");
    assert_eq!(m[1]["content"][1]["type"], "tool_use");
    assert_eq!(m[1]["content"][1]["id"], "toolu_1");
    assert_eq!(m[1]["content"][1]["input"]["path"], "a.rs");
    assert_eq!(m[2]["role"], "user");
    assert_eq!(m[2]["content"][0]["type"], "tool_result");
    assert_eq!(m[2]["content"][0]["tool_use_id"], "toolu_1");
    assert_eq!(m[2]["content"][0]["content"], "file body");
}

#[test]
fn empty_tool_args_serialize_as_an_object_not_a_string() {
    // A zero-argument tool call streams no input_json_delta, so `arguments`
    // is "". Anthropic rejects `"input": ""` (string) — it must be `{}`.
    let assistant = ChatMessage {
        role: Role::Assistant,
        content: None,
        reasoning_content: None,
        anthropic_thinking_blocks: vec![],
        responses_reasoning_items: vec![],
        attachments: vec![],
        origin: MessageOrigin::User,
        tool_calls: Some(vec![ToolCall {
            id: "toolu_1".into(),
            kind: "function".into(),
            function: FunctionCall {
                name: "list_agents".into(),
                arguments: String::new(),
                parsed_arguments: None,
            },
        }]),
        tool_call_id: None,
        name: None,
    };
    let body = build_body(
        "claude",
        256,
        None,
        None,
        None,
        &[],
        CacheMode::Off,
        false,
        None,
        &[user("go"), assistant],
        &[],
    );
    let input = &body["messages"][1]["content"][0]["input"];
    assert!(
        input.is_object(),
        "empty args must be an object, got {input}"
    );
    assert_eq!(input.as_object().unwrap().len(), 0);
}

#[test]
fn consecutive_tool_results_coalesce_into_one_user_message() {
    let msgs = vec![
        ChatMessage::tool_result("t1", "one"),
        ChatMessage::tool_result("t2", "two"),
    ];
    let body = build_body(
        "claude",
        256,
        None,
        None,
        None,
        &[],
        CacheMode::Off,
        false,
        None,
        &msgs,
        &[],
    );
    let m = body["messages"].as_array().unwrap();
    assert_eq!(m.len(), 1);
    assert_eq!(m[0]["content"].as_array().unwrap().len(), 2);
}

#[test]
fn tools_carry_input_schema() {
    let tools = vec![ToolDef::function(
        "read",
        "read a file",
        json!({ "type": "object", "properties": { "path": { "type": "string" } } }),
    )];
    let body = build_body(
        "claude",
        256,
        None,
        None,
        None,
        &[],
        CacheMode::Off,
        false,
        None,
        &[user("go")],
        &tools,
    );
    assert_eq!(body["tools"][0]["name"], "read");
    assert_eq!(
        body["tools"][0]["input_schema"]["properties"]["path"]["type"],
        "string"
    );
}

#[test]
fn ephemeral_places_breakpoints_on_system_tools_and_last_message() {
    let tools = vec![ToolDef::function("read", "d", json!({ "type": "object" }))];
    let body = build_body(
        "claude",
        256,
        None,
        None,
        None,
        &[],
        CacheMode::Ephemeral,
        false,
        None,
        &[sys("s"), user("hi")],
        &tools,
    );
    assert_eq!(body["system"][0]["cache_control"]["type"], "ephemeral");
    assert_eq!(body["tools"][0]["cache_control"]["type"], "ephemeral");
    let m = body["messages"].as_array().unwrap();
    let last = m.last().unwrap();
    let blocks = last["content"].as_array().unwrap();
    assert_eq!(blocks.last().unwrap()["cache_control"]["type"], "ephemeral");
}

/// A caller-supplied boundary splits the system prompt into a cached stable
/// prefix and a volatile tail, and marks BOTH — the extra breakpoint is what
/// lets sibling write sub-agents (same persona, possibly different `cwd`)
/// stop re-sending everything above their environment block.
#[test]
fn a_system_cache_split_yields_two_marked_blocks() {
    let body = build_body(
        "claude",
        256,
        None,
        None,
        None,
        &[],
        CacheMode::Ephemeral,
        false,
        Some(6), // "STABLE" | "VOLATILE"
        &[sys("STABLEVOLATILE"), user("hi")],
        &[],
    );
    let system = body["system"].as_array().unwrap();
    assert_eq!(system.len(), 2, "prefix and tail are separate blocks");
    assert_eq!(system[0]["text"], "STABLE");
    assert_eq!(system[1]["text"], "VOLATILE");
    assert_eq!(system[0]["cache_control"]["type"], "ephemeral");
    assert_eq!(system[1]["cache_control"]["type"], "ephemeral");
}

/// Degenerate boundaries leave the prompt as one block rather than risking a
/// mis-placed breakpoint — or a panic on a non-char boundary.
#[test]
fn a_bad_system_cache_split_is_ignored() {
    let one_block = |at: Option<usize>| {
        let body = build_body(
            "claude",
            256,
            None,
            None,
            None,
            &[],
            CacheMode::Ephemeral,
            false,
            at,
            &[sys("héllo"), user("hi")],
            &[],
        );
        body["system"].as_array().unwrap().len()
    };
    assert_eq!(one_block(None), 1, "no boundary given");
    assert_eq!(one_block(Some(0)), 1, "empty prefix");
    assert_eq!(one_block(Some(999)), 1, "past the end");
    assert_eq!(
        one_block(Some(2)),
        1,
        "mid-codepoint: would panic if sliced"
    );
}

#[test]
fn off_places_no_breakpoints() {
    let body = build_body(
        "claude",
        256,
        None,
        None,
        None,
        &[],
        CacheMode::Off,
        false,
        None,
        &[sys("s"), user("hi")],
        &[],
    );
    assert!(body["system"][0].get("cache_control").is_none());
    assert!(
        body["messages"][0]["content"][0]
            .get("cache_control")
            .is_none()
    );
}

/// The adaptive body shape: the thinking object is sent even with no effort
/// configured (thinking is off by default on Opus 4.6–4.8 / Sonnet 4.6, and
/// this is what turns it on), `output_config` appears only when an effort
/// level maps to something, and `budget_tokens` never appears — it is a 400
/// on every model that speaks this dialect.
#[test]
fn adaptive_models_send_adaptive_thinking_and_output_config() {
    let plain = build_body(
        "claude-opus-5",
        8192,
        None,
        Some(0.3),
        None,
        &[],
        CacheMode::Off,
        false,
        None,
        &[user("hi")],
        &[],
    );
    assert_eq!(plain["thinking"]["type"], "adaptive");
    assert_eq!(plain["thinking"]["display"], "summarized");
    assert!(plain["thinking"].get("budget_tokens").is_none());
    assert!(
        plain.get("output_config").is_none(),
        "no effort configured → no output_config"
    );
    // A thinking config is being sent, so sampling params are withheld.
    assert!(plain.get("temperature").is_none());

    let think = build_body(
        "claude-opus-5",
        8192,
        Some("high"),
        Some(0.3),
        None,
        &[],
        CacheMode::Off,
        false,
        None,
        &[user("hi")],
        &[],
    );
    assert_eq!(think["thinking"]["type"], "adaptive");
    assert_eq!(think["output_config"]["effort"], "high");
    assert!(think["thinking"].get("budget_tokens").is_none());
    assert!(think.get("temperature").is_none());
}

/// The manual body shape, still the only one Claude 4.5-and-earlier accept:
/// a budget that fits inside `max_tokens`, no `output_config` (Sonnet 4.5
/// has no effort knob), no `display` (`"summarized"` is already the default
/// on every model that speaks this dialect), and temperature withheld.
#[test]
fn manual_models_send_a_thinking_budget() {
    let think = build_body(
        "claude-sonnet-4-5",
        8192,
        Some("high"),
        Some(0.3),
        None,
        &[],
        CacheMode::Off,
        false,
        None,
        &[user("hi")],
        &[],
    );
    assert_eq!(think["thinking"]["type"], "enabled");
    assert!(
        think["thinking"].get("display").is_none(),
        "manual thinking already defaults to summarized"
    );
    let budget = think["thinking"]["budget_tokens"].as_u64().unwrap() as u32;
    assert!((1024..8192).contains(&budget), "budget {budget}");
    assert!(think.get("output_config").is_none());
    assert!(think.get("temperature").is_none());

    // Opus 4.5 is the one model that takes both dialect and effort.
    let opus45 = build_body(
        "claude-opus-4-5",
        8192,
        Some("medium"),
        None,
        None,
        &[],
        CacheMode::Off,
        false,
        None,
        &[user("hi")],
        &[],
    );
    assert_eq!(opus45["thinking"]["type"], "enabled");
    assert_eq!(opus45["output_config"]["effort"], "medium");

    // No effort at all on a manual-only model → no thinking config, and
    // sampling params flow as before.
    let off = build_body(
        "claude-sonnet-4-5",
        8192,
        None,
        Some(0.3),
        None,
        &[],
        CacheMode::Off,
        false,
        None,
        &[user("hi")],
        &[],
    );
    assert!(off.get("thinking").is_none());
    let t = off["temperature"].as_f64().unwrap();
    assert!((t - 0.3).abs() < 1e-6, "temperature {t}");
}

/// An explicit "none" (or an unrecognized label) turns thinking off on every
/// model, including the ones that would otherwise think by default. Whether
/// sampling params then ride along is a separate, per-model question — see
/// `sampling_params_are_withheld_from_models_that_reject_them`.
#[test]
fn effort_none_sends_no_thinking_config_on_any_model() {
    for model in ["claude-opus-5", "claude-sonnet-4-6", "claude-sonnet-4-5"] {
        for effort in ["none", "off", "banana"] {
            let body = build_body(
                model,
                8192,
                Some(effort),
                Some(0.3),
                Some(0.5),
                &[],
                CacheMode::Off,
                false,
                None,
                &[user("hi")],
                &[],
            );
            assert!(
                body.get("thinking").is_none(),
                "{model} / {effort} must send no thinking config"
            );
            assert!(body.get("output_config").is_none());
        }
    }
}

/// `temperature`/`top_p` are a **400 on every request** — thinking or not —
/// on Fable/Mythos 5, Opus 5, Opus 4.8/4.7 and Sonnet 5, so they are dropped
/// there rather than failing the turn. On Opus 4.6 / Sonnet 4.6 and earlier
/// the restriction is only "while thinking is on", which the thinking-config
/// check already covers, so they still ride on the no-thinking path.
#[test]
fn sampling_params_are_withheld_from_models_that_reject_them() {
    // `effort: "none"` is the only way to reach the sampling path on a model
    // that would otherwise think by default.
    let body = |model: &str| {
        build_body(
            model,
            8192,
            Some("none"),
            Some(0.3),
            Some(0.5),
            &[],
            CacheMode::Off,
            false,
            None,
            &[user("hi")],
            &[],
        )
    };
    for model in [
        "claude-opus-5",
        "claude-sonnet-5",
        "claude-opus-4-8",
        "claude-opus-4-7",
        "claude-fable-5",
        "claude-mythos-5",
        "claude-mythos-preview",
        "anthropic/claude-opus-5",
        // Unknown / future ids are assumed locked: a dropped sampling param
        // is a nudge, a 400 is a dead turn.
        "claude-opus-9",
        "some-gateway-alias",
    ] {
        let b = body(model);
        assert!(
            b.get("temperature").is_none(),
            "{model} rejects temperature"
        );
        assert!(b.get("top_p").is_none(), "{model} rejects top_p");
    }
    for model in [
        "claude-sonnet-4-6",
        "claude-opus-4-6",
        "claude-sonnet-4-5",
        "claude-opus-4-5",
        "claude-haiku-4-5",
        "claude-opus-4-1",
        "claude-3-5-haiku-20241022",
    ] {
        let b = body(model);
        let t = b["temperature"].as_f64().unwrap_or_default();
        assert!((t - 0.3).abs() < 1e-6, "{model} takes temperature: {t}");
        assert!(b.get("top_p").is_some(), "{model} takes top_p");
    }
    // Sonnet 4.6 with thinking on still withholds them — the lock is
    // per-model, the thinking rule is per-request, and both apply.
    let thinking = build_body(
        "claude-sonnet-4-6",
        8192,
        None,
        Some(0.3),
        Some(0.5),
        &[],
        CacheMode::Off,
        false,
        None,
        &[user("hi")],
        &[],
    );
    assert!(thinking.get("temperature").is_none());
    assert!(thinking.get("top_p").is_none());
}

/// Model classification. The manual-only set is a closed list of shipped
/// models; anything else — including ids that do not exist yet and
/// provider-prefixed forms — must default to adaptive, because the new
/// models are the ones that 400 on `type:"enabled"`.
#[test]
fn model_classification_defaults_to_adaptive() {
    let adaptive = |m: &str| {
        matches!(
            thinking_config(m, Some("medium"), 8192),
            ThinkingShape::Adaptive { .. }
        )
    };
    for m in [
        "claude-opus-5",
        "claude-sonnet-5",
        "claude-fable-5",
        "claude-mythos-5",
        "claude-opus-4-6",
        "claude-opus-4-7",
        "claude-opus-4-8",
        "claude-sonnet-4-6",
        // Provider-prefixed and dated forms of the same models.
        "anthropic/claude-opus-5",
        "openrouter/anthropic/claude-opus-4-8",
        "Claude-Opus-4-7-20260101",
        // Unknown / future ids fall to the forward-compatible default.
        "claude-opus-9",
        "claude-quartz-5",
        "some-gateway-alias",
    ] {
        assert!(adaptive(m), "{m} must be adaptive");
    }
    for m in [
        "claude-3-opus-20240229",
        "claude-3-5-haiku-20241022",
        "claude-3-7-sonnet-latest",
        "claude-sonnet-4-5",
        "claude-sonnet-4-5-20250929",
        "claude-opus-4-5",
        "claude-haiku-4-5",
        "claude-opus-4-1",
        "claude-opus-4-0",
        "claude-sonnet-4-0",
        "claude-sonnet-4-2",
        // A dated Claude 4.0 snapshot: the trailing date must not read as a
        // minor version and promote it to adaptive.
        "claude-opus-4-20250514",
        "anthropic/claude-sonnet-4-5",
    ] {
        assert!(!adaptive(m), "{m} must use manual thinking");
    }
}

/// hrdr's effort ladder maps onto Anthropic's, and levels a model doesn't
/// know are clamped down instead of being sent (and 400'd).
#[test]
fn effort_maps_and_clamps_per_model() {
    let level = |model: &str, effort: &str| match thinking_config(model, Some(effort), 200_000) {
        ThinkingShape::Adaptive { effort } | ThinkingShape::Manual { effort, .. } => {
            effort.map(Effort::as_str)
        }
        ThinkingShape::Off => None,
    };
    // `minimal` has no Anthropic equivalent; the rest are one-to-one.
    assert_eq!(level("claude-opus-5", "minimal"), Some("low"));
    assert_eq!(level("claude-opus-5", "low"), Some("low"));
    assert_eq!(level("claude-opus-5", "medium"), Some("medium"));
    assert_eq!(level("claude-opus-5", "high"), Some("high"));
    assert_eq!(level("claude-opus-5", "xhigh"), Some("xhigh"));
    assert_eq!(level("claude-opus-5", "max"), Some("max"));
    // Opus/Sonnet 4.6 took `max` before `xhigh` existed.
    assert_eq!(level("claude-opus-4-6", "xhigh"), Some("high"));
    assert_eq!(level("claude-opus-4-6", "max"), Some("max"));
    assert_eq!(level("claude-sonnet-4-6", "xhigh"), Some("high"));
    // Opus 4.5's effort knob stops at `high`.
    assert_eq!(level("claude-opus-4-5", "xhigh"), Some("high"));
    assert_eq!(level("claude-opus-4-5", "max"), Some("high"));
    // Manual-only models with no effort knob send none at all.
    assert_eq!(level("claude-sonnet-4-5", "max"), None);
    assert_eq!(level("claude-haiku-4-5", "high"), None);
}

#[test]
fn top_p_and_stop_sequences_map_onto_messages_api() {
    // top_p is sent when no thinking config is (here: effort explicitly off)
    // on a model that still accepts sampling params at all.
    let body = build_body(
        "claude-sonnet-4-6",
        8192,
        Some("none"),
        None,
        Some(0.5),
        &["STOP".to_string(), "END".to_string()],
        CacheMode::Off,
        false,
        None,
        &[user("hi")],
        &[],
    );
    let p = body["top_p"].as_f64().unwrap();
    assert!((p - 0.5).abs() < 1e-6, "top_p {p}");
    assert_eq!(body["stop_sequences"], json!(["STOP", "END"]));

    // top_p is withheld whenever a thinking config is sent, on either
    // dialect (Anthropic forbids it alongside manual thinking, and hrdr
    // keeps the same conservative rule under adaptive).
    for model in ["claude-opus-5", "claude-sonnet-4-5"] {
        let thinking_body = build_body(
            model,
            8192,
            Some("high"),
            None,
            Some(0.5),
            &[],
            CacheMode::Off,
            false,
            None,
            &[user("hi")],
            &[],
        );
        assert!(thinking_body.get("top_p").is_none(), "{model}");
    }

    // No stop sequences configured → key omitted entirely.
    let no_stop = build_body(
        "claude",
        256,
        None,
        None,
        None,
        &[],
        CacheMode::Off,
        false,
        None,
        &[user("hi")],
        &[],
    );
    assert!(no_stop.get("stop_sequences").is_none());
}

#[test]
fn malformed_tool_call_arguments_preserved_as_string_not_emptied() {
    // A non-JSON `arguments` string must not be silently rewritten to `{}`
    // (which would erase the model's original intent from history); it is
    // preserved as a JSON string value instead.
    let assistant = ChatMessage {
        role: Role::Assistant,
        content: None,
        reasoning_content: None,
        anthropic_thinking_blocks: vec![],
        responses_reasoning_items: vec![],
        attachments: vec![],
        origin: MessageOrigin::User,
        tool_calls: Some(vec![ToolCall {
            id: "toolu_bad".into(),
            kind: "function".into(),
            function: FunctionCall {
                name: "read".into(),
                arguments: "not valid json".into(),
                parsed_arguments: None,
            },
        }]),
        tool_call_id: None,
        name: None,
    };
    let blocks = assistant_blocks(&assistant);
    assert_eq!(blocks[0]["type"], "tool_use");
    assert_eq!(blocks[0]["input"], json!("not valid json"));
}

#[test]
fn assistant_blocks_serve_the_memoized_parsed_arguments() {
    // A finalized call's cache is authoritative: the builder must not
    // re-parse `arguments` per request. The `arguments` string below is
    // deliberately stale/malformed — if the builder parsed it instead of
    // trusting the memo, this test goes red.
    let assistant = ChatMessage {
        role: Role::Assistant,
        content: None,
        reasoning_content: None,
        anthropic_thinking_blocks: vec![],
        responses_reasoning_items: vec![],
        attachments: vec![],
        origin: MessageOrigin::User,
        tool_calls: Some(vec![ToolCall {
            id: "toolu_cached".into(),
            kind: "function".into(),
            function: FunctionCall {
                name: "read".into(),
                arguments: "stale, would not parse".into(),
                parsed_arguments: Some(json!({ "path": "cached.rs" })),
            },
        }]),
        tool_call_id: None,
        name: None,
    };
    let blocks = assistant_blocks(&assistant);
    assert_eq!(blocks[0]["type"], "tool_use");
    assert_eq!(blocks[0]["input"], json!({ "path": "cached.rs" }));
}

#[test]
fn input_json_delta_for_unknown_block_index_is_ignored() {
    // A content_block_delta arriving for an index that never got a
    // content_block_start (so `tool_slot` has no entry) must be dropped,
    // not routed to tool slot 0 (which would corrupt an unrelated tool's
    // arguments with a stray fragment).
    let mut slot = std::collections::HashMap::new();
    let mut next = 0usize;
    let mut thinking: std::collections::HashMap<u64, (String, String)> =
        std::collections::HashMap::new();
    let mut redacted: Vec<(u64, Value)> = vec![];
    let mut stop_seen = false;

    // No content_block_start recorded for index 5.
    let ev = json!({"type":"content_block_delta","index":5,"delta":{"type":"input_json_delta","partial_json":"{\"x\""}});
    let out = map_event(
        &ev,
        &mut slot,
        &mut next,
        &mut thinking,
        &mut redacted,
        &mut 0usize,
        &mut stop_seen,
        None,
    )
    .unwrap();
    assert!(
        out.is_none(),
        "unknown block index must be dropped, not routed to slot 0"
    );
}

#[test]
fn thinking_budget_scales_and_guards_small_windows() {
    // Scales with max_tokens.
    let small = thinking_budget(Effort::High, 8192).unwrap();
    let big = thinking_budget(Effort::High, 32000).unwrap();
    assert!(big > small);
    // Budget always leaves ≥1024 for the answer and is ≥1024 itself.
    assert!((1024..=8192 - 1024).contains(&small));
    // A window too small to fit a budget + answer → thinking off.
    assert_eq!(thinking_budget(Effort::High, 1500), None);
    assert_eq!(
        thinking_config("claude-sonnet-4-5", Some("high"), 1500),
        ThinkingShape::Off
    );
}

/// With `max_tokens` now sized from the model's real output cap, the raw
/// fraction would ask for a ~120k-token budget on a single turn; the cap
/// keeps it inside what the docs consider a non-batch request, while the
/// `< max_tokens` and `≥ 1024` invariants still hold.
#[test]
fn manual_thinking_budget_is_capped() {
    for &max_tokens in &[64_000, 128_000] {
        for effort in [Effort::Low, Effort::High, Effort::Max] {
            let b = thinking_budget(effort, max_tokens).unwrap();
            assert!(b <= MAX_THINKING_BUDGET, "{effort:?}/{max_tokens}: {b}");
            assert!(
                (1024..max_tokens).contains(&b),
                "{effort:?}/{max_tokens}: {b}"
            );
        }
    }
    // Below the cap the fraction still governs, so effort still matters.
    assert!(thinking_budget(Effort::Low, 32_000).unwrap() < MAX_THINKING_BUDGET);
}

/// The interleaved-thinking beta rides on the manual dialect only.
#[test]
fn interleaved_thinking_beta_is_manual_only() {
    let tools = vec![ToolDef::function("read", "d", json!({ "type": "object" }))];
    let body = |model: &str| {
        build_body(
            model,
            8192,
            Some("high"),
            None,
            None,
            &[],
            CacheMode::Off,
            false,
            None,
            &[user("hi")],
            &tools,
        )
    };
    assert_eq!(
        beta_headers(&body("claude-sonnet-4-5"), true, CacheMode::Off, false),
        vec!["interleaved-thinking-2025-05-14"],
    );
    assert!(
        beta_headers(&body("claude-opus-5"), true, CacheMode::Off, false).is_empty(),
        "adaptive models interleave without the beta"
    );
    // Without tools there is nothing to interleave between.
    assert!(beta_headers(&body("claude-sonnet-4-5"), false, CacheMode::Off, false).is_empty());
    // The 1h-TTL beta is independent of the thinking dialect.
    assert_eq!(
        beta_headers(&body("claude-opus-5"), true, CacheMode::Ephemeral, true),
        vec!["extended-cache-ttl-2025-04-11"],
    );
}

/// Anthropic reports thinking spend as `usage.output_tokens_details
/// .thinking_tokens` on the final `message_delta`; it must land on the same
/// `completion_tokens_details.reasoning_tokens` the OpenAI/Codex paths fill,
/// which is what the UI's reasoning readout reads.
#[test]
fn message_delta_reports_thinking_tokens_as_reasoning_tokens() {
    let mut slot = std::collections::HashMap::new();
    let mut next = 0usize;
    let mut thinking: std::collections::HashMap<u64, (String, String)> =
        std::collections::HashMap::new();
    let mut redacted: Vec<(u64, Value)> = vec![];
    let mut stop_seen = false;
    let mut map = |ev: &Value| {
        map_event(
            ev,
            &mut slot,
            &mut next,
            &mut thinking,
            &mut redacted,
            &mut 0usize,
            &mut stop_seen,
            None,
        )
        .unwrap()
    };

    let ev = json!({
        "type": "message_delta",
        "delta": {"stop_reason": "end_turn"},
        "usage": {"output_tokens": 500, "output_tokens_details": {"thinking_tokens": 320}},
    });
    let usage = map(&ev).unwrap().usage.unwrap();
    assert_eq!(usage.completion_tokens, 500);
    assert_eq!(usage.reasoning_tokens(), Some(320));

    // A turn without thinking omits the nested object entirely.
    let plain = json!({"type": "message_delta", "usage": {"output_tokens": 7}});
    let usage = map(&plain).unwrap().usage.unwrap();
    assert_eq!(usage.completion_tokens, 7);
    assert_eq!(usage.reasoning_tokens(), None);
}

#[test]
fn thinking_blocks_captured_and_emitted_first_in_assistant_blocks() {
    // Simulate a streaming sequence: thinking_delta → signature_delta → tool_use
    // The accumulated thinking block must appear first in assistant_blocks.
    use crate::types::{
        FunctionCall,
        ToolCall,
    };

    let mut slot = std::collections::HashMap::new();
    let mut next = 0usize;
    let mut thinking: std::collections::HashMap<u64, (String, String)> =
        std::collections::HashMap::new();
    let mut redacted: Vec<(u64, Value)> = vec![];
    let mut stop_seen = false;

    // content_block_start: thinking block at index 0
    let ev = json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}});
    assert!(
        map_event(
            &ev,
            &mut slot,
            &mut next,
            &mut thinking,
            &mut redacted,
            &mut 0usize,
            &mut stop_seen,
            None,
        )
        .unwrap()
        .is_none()
    );

    // thinking_delta
    let ev = json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"I should call read"}});
    let chunk = map_event(
        &ev,
        &mut slot,
        &mut next,
        &mut thinking,
        &mut redacted,
        &mut 0usize,
        &mut stop_seen,
        None,
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        chunk.choices[0].delta.reasoning_content.as_deref(),
        Some("I should call read")
    );

    // signature_delta
    let ev = json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"SIG123"}});
    assert!(
        map_event(
            &ev,
            &mut slot,
            &mut next,
            &mut thinking,
            &mut redacted,
            &mut 0usize,
            &mut stop_seen,
            None,
        )
        .unwrap()
        .is_none()
    );

    // content_block_start: tool_use at index 1
    let ev = json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_x","name":"read"}});
    map_event(
        &ev,
        &mut slot,
        &mut next,
        &mut thinking,
        &mut redacted,
        &mut 0usize,
        &mut stop_seen,
        None,
    )
    .unwrap();

    // Verify the thinking block accumulated properly
    assert_eq!(thinking.get(&0).unwrap().0, "I should call read");
    assert_eq!(thinking.get(&0).unwrap().1, "SIG123");

    // Simulate assistant_blocks with a ChatMessage that has the thinking blocks stored
    let msg = crate::types::ChatMessage {
        role: crate::types::Role::Assistant,
        content: None,
        reasoning_content: Some("I should call read".into()),
        anthropic_thinking_blocks: vec![
            json!({"type":"thinking","thinking":"I should call read","signature":"SIG123"}),
        ],
        responses_reasoning_items: vec![],
        attachments: vec![],
        origin: crate::types::MessageOrigin::User,
        tool_calls: Some(vec![ToolCall {
            id: "toolu_x".into(),
            kind: "function".into(),
            function: FunctionCall {
                name: "read".into(),
                arguments: r#"{"path":"x"}"#.into(),
                parsed_arguments: None,
            },
        }]),
        tool_call_id: None,
        name: None,
    };
    let blocks = assistant_blocks(&msg);
    // Thinking block must be first
    assert_eq!(blocks[0]["type"], "thinking");
    assert_eq!(blocks[0]["thinking"], "I should call read");
    assert_eq!(blocks[0]["signature"], "SIG123");
    // tool_use comes after
    assert_eq!(blocks[1]["type"], "tool_use");
    assert_eq!(blocks[1]["id"], "toolu_x");
}

/// `message_start` surfaces the cache-**write** counter as its own number
/// **without** changing `prompt_tokens`, which stays the inclusive total
/// (input + cache read + cache write). The breakdown exists because the
/// three parts are priced differently — a write is 1.25x/2x plain input, a
/// read 0.1x — and folding writes into the plain bucket under-billed every
/// turn hrdr's rolling breakpoint wrote the cache on (i.e. nearly all).
#[test]
fn message_start_reports_cache_writes_without_changing_the_prompt_total() {
    let u = message_start_usage(Some(&json!({
        "input_tokens": 10,
        "cache_read_input_tokens": 5,
        "cache_creation_input_tokens": 300,
    })))
    .usage
    .unwrap();
    // Inclusive total, exactly as before this breakdown existed.
    assert_eq!(u.prompt_tokens, 315);
    assert_eq!(u.cached_tokens(), Some(5));
    assert_eq!(u.cache_creation_tokens(), Some(300));
    // The three parts partition the total with nothing left over.
    assert_eq!(
        u.prompt_tokens,
        10 + u.cached_tokens().unwrap() + u.cache_creation_tokens().unwrap()
    );

    // No cache activity: both counters stay `None` (not `Some(0)`), so
    // "wrote nothing" can't be confused with "reported nothing".
    let plain = message_start_usage(Some(&json!({ "input_tokens": 42 })))
        .usage
        .unwrap();
    assert_eq!(plain.prompt_tokens, 42);
    assert_eq!(plain.cached_tokens(), None);
    assert_eq!(plain.cache_creation_tokens(), None);
}

#[test]
fn maps_text_and_tool_stream_events() {
    let mut slot = std::collections::HashMap::new();
    let mut next = 0usize;
    let mut thinking: std::collections::HashMap<u64, (String, String)> =
        std::collections::HashMap::new();
    let mut redacted: Vec<(u64, Value)> = vec![];
    let mut stop_seen = false;
    // message_start → prompt usage (incl cache counters).
    let start = json!({"type":"message_start","message":{"usage":{"input_tokens":10,"cache_read_input_tokens":5}}});
    let c = map_event(
        &start,
        &mut slot,
        &mut next,
        &mut thinking,
        &mut redacted,
        &mut 0usize,
        &mut stop_seen,
        None,
    )
    .unwrap()
    .unwrap();
    assert_eq!(c.usage.unwrap().prompt_tokens, 15);
    // text delta.
    let td =
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}});
    let c = map_event(
        &td,
        &mut slot,
        &mut next,
        &mut thinking,
        &mut redacted,
        &mut 0usize,
        &mut stop_seen,
        None,
    )
    .unwrap()
    .unwrap();
    assert_eq!(c.choices[0].delta.content.as_deref(), Some("hi"));
    // tool_use start at anthropic block index 1 → flat tool index 0.
    let ts = json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_9","name":"read"}});
    let c = map_event(
        &ts,
        &mut slot,
        &mut next,
        &mut thinking,
        &mut redacted,
        &mut 0usize,
        &mut stop_seen,
        None,
    )
    .unwrap()
    .unwrap();
    let tc = &c.choices[0].delta.tool_calls.as_ref().unwrap()[0];
    assert_eq!(tc.index, 0);
    assert_eq!(tc.id.as_deref(), Some("toolu_9"));
    assert_eq!(tc.function.as_ref().unwrap().name.as_deref(), Some("read"));
    // input_json_delta on block index 1 routes to flat index 0.
    let jd = json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"path\""}});
    let c = map_event(
        &jd,
        &mut slot,
        &mut next,
        &mut thinking,
        &mut redacted,
        &mut 0usize,
        &mut stop_seen,
        None,
    )
    .unwrap()
    .unwrap();
    let tc = &c.choices[0].delta.tool_calls.as_ref().unwrap()[0];
    assert_eq!(tc.index, 0);
    assert_eq!(
        tc.function.as_ref().unwrap().arguments.as_deref(),
        Some("{\"path\"")
    );
    // message_delta → completion usage.
    let md = json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":42}});
    let c = map_event(
        &md,
        &mut slot,
        &mut next,
        &mut thinking,
        &mut redacted,
        &mut 0usize,
        &mut stop_seen,
        None,
    )
    .unwrap()
    .unwrap();
    assert_eq!(c.usage.unwrap().completion_tokens, 42);
    // ping → nothing.
    assert!(
        map_event(
            &json!({"type":"ping"}),
            &mut slot,
            &mut next,
            &mut thinking,
            &mut redacted,
            &mut 0usize,
            &mut stop_seen,
            None,
        )
        .unwrap()
        .is_none()
    );
    // error → Err.
    assert!(
        map_event(
            &json!({"type":"error","error":{"message":"boom"}}),
            &mut slot,
            &mut next,
            &mut thinking,
            &mut redacted,
            &mut 0usize,
            &mut stop_seen,
            None,
        )
        .is_err()
    );
}

/// A flooding endpoint can emit arbitrarily many `content_block_start`
/// thinking events, each inserting a fresh map entry even when its payload
/// is empty — the byte cap alone wouldn't bound that (an empty entry is
/// ~90 bytes of map overhead), so the distinct-entry count is capped.
#[test]
fn too_many_distinct_thinking_blocks_error_the_stream() {
    let mut slot = std::collections::HashMap::new();
    let mut next = 0usize;
    let mut thinking: std::collections::HashMap<u64, (String, String)> =
        std::collections::HashMap::new();
    let mut redacted: Vec<(u64, Value)> = vec![];
    let mut stop_seen = false;
    let mut captured = 0usize;
    for i in 0..crate::types::MAX_CAPTURED_ENTRIES {
        let ev =
            json!({"type":"content_block_start","index":i,"content_block":{"type":"thinking"}});
        map_event(
            &ev,
            &mut slot,
            &mut next,
            &mut thinking,
            &mut redacted,
            &mut captured,
            &mut stop_seen,
            None,
        )
        .unwrap();
    }
    assert_eq!(thinking.len(), crate::types::MAX_CAPTURED_ENTRIES);
    // The (MAX_CAPTURED_ENTRIES + 1)-th distinct block trips the cap.
    let ev = json!({"type":"content_block_start","index":crate::types::MAX_CAPTURED_ENTRIES,"content_block":{"type":"thinking"}});
    let err = map_event(
        &ev,
        &mut slot,
        &mut next,
        &mut thinking,
        &mut redacted,
        &mut captured,
        &mut stop_seen,
        None,
    )
    .unwrap_err();
    let chat_err = err.downcast_ref::<crate::client::ChatError>().unwrap();
    assert_eq!(chat_err.kind, crate::client::ChatErrorKind::Other);
    assert!(
        chat_err.message.contains("stream overflow"),
        "{}",
        chat_err.message
    );
    assert!(
        chat_err.message.contains("captured-for-replay"),
        "{}",
        chat_err.message
    );
}

/// The `redacted_thinking` blocks each store a full `data` string; a
/// flooding endpoint growing the `redacted_order` vec beyond any legitimate
/// turn trips the same entry cap (the byte accounting for the payloads is
/// covered by `MAX_ACCUMULATED_BYTES` in the same guard).
#[test]
fn too_many_redacted_thinking_blocks_error_the_stream() {
    let mut slot = std::collections::HashMap::new();
    let mut next = 0usize;
    let mut thinking: std::collections::HashMap<u64, (String, String)> =
        std::collections::HashMap::new();
    let mut redacted: Vec<(u64, Value)> = vec![];
    let mut stop_seen = false;
    let mut captured = 0usize;
    for i in 0..crate::types::MAX_CAPTURED_ENTRIES {
        let ev = json!({"type":"content_block_start","index":i,"content_block":{"type":"redacted_thinking","data":"d"}});
        map_event(
            &ev,
            &mut slot,
            &mut next,
            &mut thinking,
            &mut redacted,
            &mut captured,
            &mut stop_seen,
            None,
        )
        .unwrap();
    }
    assert_eq!(redacted.len(), crate::types::MAX_CAPTURED_ENTRIES);
    // The (MAX_CAPTURED_ENTRIES + 1)-th redacted block trips the entry cap.
    let ev = json!({"type":"content_block_start","index":crate::types::MAX_CAPTURED_ENTRIES,"content_block":{"type":"redacted_thinking","data":"d"}});
    let err = map_event(
        &ev,
        &mut slot,
        &mut next,
        &mut thinking,
        &mut redacted,
        &mut captured,
        &mut stop_seen,
        None,
    )
    .unwrap_err();
    let chat_err = err.downcast_ref::<crate::client::ChatError>().unwrap();
    assert_eq!(chat_err.kind, crate::client::ChatErrorKind::Other);
    assert!(
        chat_err.message.contains("stream overflow"),
        "{}",
        chat_err.message
    );
}

#[test]
fn thinking_block_signature_survives_full_build_body_round_trip() {
    // End-to-end regression for the Anthropic interleaved-thinking protocol.
    //
    // Anthropic requires that when an assistant turn contains both a `thinking`
    // block and a `tool_use` block, the thinking block (with its opaque
    // `signature`) appears **first** in the assistant message's `content`
    // array on the follow-up request. If `assistant_blocks` were to reorder or
    // drop the thinking block, the API would return a 400. This test drives
    // the full `build_body` → `split_system_and_messages` → `assistant_blocks`
    // path and asserts the final wire representation.
    //
    // Approach: construct a `ChatMessage` that already holds the accumulated
    // `anthropic_thinking_blocks` (as the `Accumulator::into_message` would
    // produce after a streaming turn), feed it through `build_body`, and check
    // the serialized JSON body rather than individual helper functions.
    use crate::types::{
        FunctionCall,
        ToolCall,
    };

    // Simulate the assistant message that the Accumulator produces after a
    // streaming turn that emitted thinking_delta + signature_delta + tool_use.
    let assistant_msg = crate::types::ChatMessage {
        role: crate::types::Role::Assistant,
        content: None,
        reasoning_content: Some("I should call read".into()),
        anthropic_thinking_blocks: vec![json!({
            "type": "thinking",
            "thinking": "I should call read",
            "signature": "SIG_ROUND_TRIP"
        })],
        responses_reasoning_items: vec![],
        attachments: vec![],
        origin: crate::types::MessageOrigin::User,
        tool_calls: Some(vec![ToolCall {
            id: "toolu_rt".into(),
            kind: "function".into(),
            function: FunctionCall {
                name: "read".into(),
                arguments: r#"{"path":"Cargo.toml"}"#.into(),
                parsed_arguments: None,
            },
        }]),
        tool_call_id: None,
        name: None,
    };
    let tool_result = crate::types::ChatMessage::tool_result("toolu_rt", "content");

    let history = vec![user("go"), assistant_msg, tool_result];
    let body = build_body(
        "claude-opus",
        4096,
        None,
        None,
        None,
        &[],
        CacheMode::Off,
        false,
        None,
        &history,
        &[],
    );

    let messages = body["messages"].as_array().expect("messages array");
    // History (no system): user, assistant, user(tool_result) → 3 messages.
    assert_eq!(messages.len(), 3);

    // The assistant message is at index 1.
    let asst = &messages[1];
    assert_eq!(asst["role"], "assistant");
    let blocks = asst["content"].as_array().expect("assistant content array");

    // First block must be the thinking block with the signature intact.
    assert_eq!(
        blocks[0]["type"], "thinking",
        "thinking block must be first; blocks: {blocks:?}"
    );
    assert_eq!(
        blocks[0]["thinking"], "I should call read",
        "thinking text must survive build_body"
    );
    assert_eq!(
        blocks[0]["signature"], "SIG_ROUND_TRIP",
        "signature must survive build_body unchanged"
    );

    // Second block must be the tool_use.
    assert_eq!(
        blocks[1]["type"], "tool_use",
        "tool_use must follow thinking; blocks: {blocks:?}"
    );
    assert_eq!(blocks[1]["id"], "toolu_rt");
    assert_eq!(blocks[1]["name"], "read");
    assert_eq!(blocks[1]["input"]["path"], "Cargo.toml");

    // anthropic_thinking_blocks must NOT appear as a top-level key in the
    // message object (it is an internal hrdr field, not an Anthropic wire key).
    assert!(
        asst.get("anthropic_thinking_blocks").is_none(),
        "anthropic_thinking_blocks must not be a top-level message key"
    );
}

#[test]
fn rate_limit_error_is_transient() {
    let mut slot = std::collections::HashMap::new();
    let mut next = 0usize;
    let mut thinking: std::collections::HashMap<u64, (String, String)> =
        std::collections::HashMap::new();
    let mut redacted: Vec<(u64, Value)> = vec![];
    let mut stop_seen = false;

    let ev = json!({"type":"error","error":{"type":"rate_limit_error","message":"Rate limited"}});
    let err = map_event(
        &ev,
        &mut slot,
        &mut next,
        &mut thinking,
        &mut redacted,
        &mut 0usize,
        &mut stop_seen,
        None,
    )
    .unwrap_err();
    let chat_err = err.downcast_ref::<crate::client::ChatError>().unwrap();
    assert_eq!(
        chat_err.kind,
        crate::client::ChatErrorKind::Transient,
        "rate_limit_error must be transient"
    );
    assert!(chat_err.message.contains("rate_limit_error"));
    assert!(chat_err.message.contains("Rate limited"));
}

/// A `rate_limit_error` whose message describes a spent billing cap is
/// terminal — the user is out of credit, not rate limited, so retrying for
/// six minutes is pointless.
#[test]
fn rate_limit_error_with_a_credit_message_is_terminal() {
    let mut slot = std::collections::HashMap::new();
    let mut next = 0usize;
    let mut thinking: std::collections::HashMap<u64, (String, String)> =
        std::collections::HashMap::new();
    let mut redacted: Vec<(u64, Value)> = vec![];
    let mut stop_seen = false;

    let ev = json!({"type":"error","error":{"type":"rate_limit_error","message":"Your credit balance is too low to access the API"}});
    let err = map_event(
        &ev,
        &mut slot,
        &mut next,
        &mut thinking,
        &mut redacted,
        &mut 0usize,
        &mut stop_seen,
        None,
    )
    .unwrap_err();
    let chat_err = err.downcast_ref::<crate::client::ChatError>().unwrap();
    assert_eq!(
        chat_err.kind,
        crate::client::ChatErrorKind::UsageLimit,
        "a rate_limit_error with a credit/quota message is a spent cap"
    );
    assert!(!crate::retry::is_transient(&err));
    assert!(chat_err.message.contains("rate_limit_error"));
    assert!(chat_err.message.contains("credit balance is too low"));
}

#[test]
fn overloaded_error_is_transient() {
    let mut slot = std::collections::HashMap::new();
    let mut next = 0usize;
    let mut thinking: std::collections::HashMap<u64, (String, String)> =
        std::collections::HashMap::new();
    let mut redacted: Vec<(u64, Value)> = vec![];
    let mut stop_seen = false;

    let ev =
        json!({"type":"error","error":{"type":"overloaded_error","message":"Server overloaded"}});
    let err = map_event(
        &ev,
        &mut slot,
        &mut next,
        &mut thinking,
        &mut redacted,
        &mut 0usize,
        &mut stop_seen,
        None,
    )
    .unwrap_err();
    let chat_err = err.downcast_ref::<crate::client::ChatError>().unwrap();
    assert_eq!(
        chat_err.kind,
        crate::client::ChatErrorKind::Transient,
        "overloaded_error must be transient"
    );
    assert!(chat_err.message.contains("overloaded_error"));
    assert!(chat_err.message.contains("Server overloaded"));
}

#[test]
fn api_error_is_transient() {
    let mut slot = std::collections::HashMap::new();
    let mut next = 0usize;
    let mut thinking: std::collections::HashMap<u64, (String, String)> =
        std::collections::HashMap::new();
    let mut redacted: Vec<(u64, Value)> = vec![];
    let mut stop_seen = false;

    // `api_error` is Anthropic's 500-equivalent — retryable, like overload.
    let ev = json!({"type":"error","error":{"type":"api_error","message":"Internal server error"}});
    let err = map_event(
        &ev,
        &mut slot,
        &mut next,
        &mut thinking,
        &mut redacted,
        &mut 0usize,
        &mut stop_seen,
        None,
    )
    .unwrap_err();
    let chat_err = err.downcast_ref::<crate::client::ChatError>().unwrap();
    assert_eq!(
        chat_err.kind,
        crate::client::ChatErrorKind::Transient,
        "api_error must be transient"
    );
    assert!(chat_err.message.contains("api_error"));
}

#[test]
fn other_anthropic_error_is_terminal() {
    let mut slot = std::collections::HashMap::new();
    let mut next = 0usize;
    let mut thinking: std::collections::HashMap<u64, (String, String)> =
        std::collections::HashMap::new();
    let mut redacted: Vec<(u64, Value)> = vec![];
    let mut stop_seen = false;

    // An `invalid_request_error` must be classified as terminal (Other).
    let ev =
        json!({"type":"error","error":{"type":"invalid_request_error","message":"bad request"}});
    let err = map_event(
        &ev,
        &mut slot,
        &mut next,
        &mut thinking,
        &mut redacted,
        &mut 0usize,
        &mut stop_seen,
        None,
    )
    .unwrap_err();
    let chat_err = err.downcast_ref::<crate::client::ChatError>().unwrap();
    assert_eq!(
        chat_err.kind,
        crate::client::ChatErrorKind::Other,
        "invalid_request_error must be terminal"
    );
    assert!(chat_err.message.contains("invalid_request_error"));
    assert!(chat_err.message.contains("bad request"));

    // An error with no type field must also be terminal.
    let ev = json!({"type":"error","error":{"message":"generic"}});
    let err = map_event(
        &ev,
        &mut slot,
        &mut next,
        &mut thinking,
        &mut redacted,
        &mut 0usize,
        &mut stop_seen,
        None,
    )
    .unwrap_err();
    let chat_err = err.downcast_ref::<crate::client::ChatError>().unwrap();
    assert_eq!(
        chat_err.kind,
        crate::client::ChatErrorKind::Other,
        "no-type error must be terminal"
    );
    assert!(chat_err.message.contains("generic"));
}

/// Command Code's `/messages` request carries its required conversation-id
/// header alongside the credential, and respects an operator-set header.
#[test]
fn command_code_messages_request_carries_the_session_id_header() {
    let http = crate::client_builder().build().unwrap();
    let body = json!({ "model": "claude-sonnet-4-5", "messages": [] });
    let cc = "https://api.commandcode.ai/provider/v1";

    let (url, req) = build_request(
        &http,
        cc,
        Some("cc-key"),
        &body,
        &[],
        Some("sess-123"),
        false,
        CacheMode::Off,
        false,
    );
    assert_eq!(url, "https://api.commandcode.ai/provider/v1/messages");
    let req = req.build().expect("request builds");
    assert_eq!(req.url().as_str(), format!("{cc}/messages"));
    let got: Vec<_> = req
        .headers()
        .get_all("CommandCode-Session-Id")
        .iter()
        .collect();
    assert_eq!(got.len(), 1, "exactly one CommandCode-Session-Id header");
    assert_eq!(got[0].to_str().unwrap(), "sess-123");
    assert_eq!(req.headers().get("x-api-key").unwrap(), "cc-key");

    // No session id -> no header.
    let (_, req) = build_request(
        &http,
        cc,
        Some("cc-key"),
        &body,
        &[],
        None,
        false,
        CacheMode::Off,
        false,
    );
    let req = req.build().expect("request builds");
    assert!(req.headers().get("CommandCode-Session-Id").is_none());

    // Another Anthropic host does not receive it.
    let (_, req) = build_request(
        &http,
        "https://api.anthropic.com/v1",
        Some("ant-key"),
        &body,
        &[],
        Some("sess-123"),
        false,
        CacheMode::Off,
        false,
    );
    let req = req.build().expect("request builds");
    assert!(req.headers().get("CommandCode-Session-Id").is_none());

    // Operator-set header (case-insensitive) wins without duplication.
    let extra = [("commandcode-session-id".to_string(), "operator".to_string())];
    let (_, req) = build_request(
        &http,
        cc,
        Some("cc-key"),
        &body,
        &extra,
        Some("sess-123"),
        false,
        CacheMode::Off,
        false,
    );
    let req = req.build().expect("request builds");
    let got: Vec<_> = req
        .headers()
        .get_all("CommandCode-Session-Id")
        .iter()
        .collect();
    assert_eq!(got.len(), 1, "exactly one CommandCode-Session-Id header");
    assert_eq!(got[0].to_str().unwrap(), "operator");
}

/// Drive a canned SSE body through the real [`chat_stream`] and collect what
/// came out: the chunks, then the error that terminated the stream (if any —
/// `try_stream` stops at the first `Err`, so there is at most one).
///
/// The forced backend is the whole point. [`crate::client::backend::detect_backend`]
/// keys on the HOST, so a mock bound to `127.0.0.1` is `Backend::OpenAi` and
/// `Client::chat_stream` would dispatch to the chat-completions path — none
/// of this module would run. Everything after the byte loop above (the
/// thinking-block flush, the missing-`message_stop` truncation error) is
/// reachable from a test only this way.
async fn anthropic_stream(body: impl Into<String>) -> (Vec<ChatChunk>, Option<anyhow::Error>) {
    let base_url = crate::client::serve_once(body).await;
    let mut client = crate::Client::new(base_url, Some("test-key".to_string()), "claude-test");
    client.set_backend_for_test(crate::client::Backend::Anthropic);
    let mut stream = client
        .chat_stream(&[user("hi")], &[])
        .await
        .expect("the mock server answers 200");
    let (mut chunks, mut err) = (Vec::new(), None);
    while let Some(item) = stream.next().await {
        match item {
            Ok(chunk) => chunks.push(chunk),
            Err(e) => err = Some(e),
        }
    }
    (chunks, err)
}

/// The typed error a stream ended with, or a panic naming what arrived
/// instead — an untyped `anyhow` here would sail past hrdr-agent's retry
/// classifier, so the type is part of the assertion.
fn chat_error(err: Option<anyhow::Error>) -> crate::client::ChatError {
    let err = err.expect("the stream must have terminated with an error");
    let typed = err
        .downcast_ref::<crate::client::ChatError>()
        .unwrap_or_else(|| panic!("error must be a typed ChatError, got: {err:#}"));
    crate::client::ChatError {
        status: typed.status,
        retry_after: typed.retry_after,
        kind: typed.kind,
        message: typed.message.clone(),
    }
}

/// The control for the truncation test below: a stream that DOES terminate
/// must come back clean, so a green truncation test cannot be explained by
/// "everything through this path errors".
#[tokio::test]
async fn a_complete_stream_yields_text_and_the_mapped_finish_reason() {
    let body = "event: message_start\n\
                    data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":7}}}\n\n\
                    event: content_block_delta\n\
                    data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hel\"}}\n\n\
                    event: content_block_delta\n\
                    data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"lo\"}}\n\n\
                    event: message_delta\n\
                    data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":5}}\n\n\
                    event: message_stop\n\
                    data: {\"type\":\"message_stop\"}\n\n";
    let (chunks, err) = anthropic_stream(body).await;
    assert!(
        err.is_none(),
        "a terminated stream must not error: {:#}",
        err.unwrap()
    );

    let text: String = chunks
        .iter()
        .flat_map(|c| &c.choices)
        .filter_map(|c| c.delta.content.clone())
        .collect();
    assert_eq!(text, "hello");

    let finish: Vec<&str> = chunks
        .iter()
        .flat_map(|c| &c.choices)
        .filter_map(|c| c.finish_reason.as_deref())
        .collect();
    assert_eq!(finish, ["stop"], "end_turn maps to the OpenAI `stop`");

    // `message_start` carries the prompt total, `message_delta` the output —
    // both have to survive the assembly, not just the text.
    let prompt: Vec<u32> = chunks
        .iter()
        .filter_map(|c| c.usage.as_ref())
        .map(|u| u.prompt_tokens)
        .collect();
    assert_eq!(prompt, [7, 0]);
    let completion: Vec<u32> = chunks
        .iter()
        .filter_map(|c| c.usage.as_ref())
        .map(|u| u.completion_tokens)
        .collect();
    assert_eq!(completion, [0, 5]);

    assert!(
        chunks
            .iter()
            .all(|c| c.anthropic_thinking_blocks.is_empty()),
        "no thinking blocks in the stream → no synthetic chunk"
    );
}

/// A stream cut before `message_stop` must be **Transient**, which is what
/// makes the agent re-request instead of accepting half a reply as final.
/// The OpenAI equivalent is covered end-to-end by hrdr-agent's
/// `agent_run_incomplete_stream_then_retry`.
#[tokio::test]
async fn a_stream_without_message_stop_is_a_transient_error() {
    let body = "event: message_start\n\
                    data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":7}}}\n\n\
                    event: content_block_delta\n\
                    data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"half a rep\"}}\n\n";
    let (chunks, err) = anthropic_stream(body).await;

    // The partial text still arrives — the error is about the *ending*, not
    // about the chunks that got through.
    let text: String = chunks
        .iter()
        .flat_map(|c| &c.choices)
        .filter_map(|c| c.delta.content.clone())
        .collect();
    assert_eq!(text, "half a rep");

    let err = chat_error(err);
    assert_eq!(
        err.kind,
        crate::client::ChatErrorKind::Transient,
        "a cut stream must be retryable, not terminal"
    );
    assert!(
        err.message.contains("message_stop"),
        "message must name the missing terminator: {}",
        err.message
    );
}

/// The post-loop flush: a thinking block streamed alongside a tool call is
/// re-emitted as one synthetic chunk so the [`crate::Accumulator`] can hang it
/// off the assistant message. Anthropic 400s the follow-up request if the
/// signed block does not come back with the `tool_use` turn, so the block's
/// CONTENT is the assertion, not merely that a chunk appeared.
#[tokio::test]
async fn a_thinking_block_is_flushed_after_the_loop_with_its_signature() {
    let body = "event: message_start\n\
                    data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":7}}}\n\n\
                    event: content_block_start\n\
                    data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n\
                    event: content_block_delta\n\
                    data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"weigh \"}}\n\n\
                    event: content_block_delta\n\
                    data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"the options\"}}\n\n\
                    event: content_block_delta\n\
                    data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig-abc\"}}\n\n\
                    event: content_block_stop\n\
                    data: {\"type\":\"content_block_stop\",\"index\":0}\n\n\
                    event: content_block_start\n\
                    data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"read\"}}\n\n\
                    event: content_block_delta\n\
                    data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{}\"}}\n\n\
                    event: message_delta\n\
                    data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":9}}\n\n\
                    event: message_stop\n\
                    data: {\"type\":\"message_stop\"}\n\n";
    let (chunks, err) = anthropic_stream(body).await;
    assert!(err.is_none(), "stream terminated cleanly");

    // The thinking text also streams live to the reasoning pane, which is a
    // different path from the flush and must not be traded for it.
    let reasoning: String = chunks
        .iter()
        .flat_map(|c| &c.choices)
        .filter_map(|c| c.delta.reasoning_content.clone())
        .collect();
    assert_eq!(reasoning, "weigh the options");

    // The tool call is what makes replaying the signed block mandatory.
    let tool_ids: Vec<String> = chunks
        .iter()
        .flat_map(|c| &c.choices)
        .flat_map(|c| c.delta.tool_calls.iter().flatten())
        .filter_map(|t| t.id.clone())
        .collect();
    assert_eq!(tool_ids, ["toolu_1"]);

    let blocks: Vec<&Vec<Value>> = chunks
        .iter()
        .map(|c| &c.anthropic_thinking_blocks)
        .filter(|b| !b.is_empty())
        .collect();
    assert_eq!(blocks.len(), 1, "exactly one synthetic flush chunk");
    assert_eq!(
        *blocks[0],
        vec![json!({
            "type": "thinking",
            "thinking": "weigh the options",
            "signature": "sig-abc",
        })],
        "the deltas must be reassembled verbatim, signature included"
    );
}

/// The flush filter keeps a block that carries EITHER text or a signature.
/// A signed block with empty text is the normal shape on the adaptive
/// dialect when `display` is omitted, and dropping it makes Anthropic 400 the
/// follow-up request — so both halves of the filter are asserted here: the
/// signed-but-empty block survives, the block that got neither is dropped.
#[tokio::test]
async fn a_signed_thinking_block_with_empty_text_survives_the_flush_filter() {
    let body = "event: message_start\n\
                    data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":7}}}\n\n\
                    event: content_block_start\n\
                    data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n\
                    event: content_block_delta\n\
                    data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig-only\"}}\n\n\
                    event: content_block_start\n\
                    data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n\
                    event: message_delta\n\
                    data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":4}}\n\n\
                    event: message_stop\n\
                    data: {\"type\":\"message_stop\"}\n\n";
    let (chunks, err) = anthropic_stream(body).await;
    assert!(err.is_none(), "stream terminated cleanly");

    let blocks: Vec<&Vec<Value>> = chunks
        .iter()
        .map(|c| &c.anthropic_thinking_blocks)
        .filter(|b| !b.is_empty())
        .collect();
    assert_eq!(blocks.len(), 1, "exactly one synthetic flush chunk");
    assert_eq!(
        *blocks[0],
        vec![json!({"type": "thinking", "thinking": "", "signature": "sig-only"})],
        "the signed block is kept; the one with neither text nor signature is not"
    );
}

/// Every arm of [`map_stop_reason`], fallthrough included.
///
/// The two `length` arms are the load-bearing ones:
/// [`crate::Accumulator::truncated`] matches only `"length" | "max_tokens"`,
/// so if either regressed, a reply cut off — at the output cap or at the
/// context window — would report a clean finish: no truncation notice, no
/// continuation, silently half an answer. The stream-path tests below pin
/// the plumbing; this pins the map.
#[test]
fn map_stop_reason_maps_every_arm_onto_the_openai_vocabulary() {
    for (stop, expected) in [
        ("max_tokens", Some("length")),
        ("model_context_window_exceeded", Some("length")),
        ("tool_use", Some("tool_calls")),
        ("end_turn", Some("stop")),
        ("stop_sequence", Some("stop")),
        // A refusal finished; it was not cut short. `content_filter` says
        // that in the OpenAI vocabulary, and leaves `truncated()` false.
        ("refusal", Some("content_filter")),
        // Unrecognized: no arm claims to know what these mean, so the caller
        // passes them through verbatim and warns rather than reporting a
        // clean finish for a reply that may be half an answer.
        ("pause_turn", None),
        ("nova_flare", None),
        ("", None),
    ] {
        assert_eq!(map_stop_reason(stop), expected, "stop_reason {stop:?}");
    }
}

/// The process-global one-shot warning slot ([`crate::take_client_warning`])
/// is shared state, so the tests that read it take this first rather than
/// racing each other's writes. It does not shut out the rest of the crate:
/// the only other writer reachable from this test binary is the one-shot
/// auth-header strip in `client::apply_extra_headers` (the wire-log warnings
/// need `HRDR_LOG_REQUESTS`, which only the separate integration-test binary
/// sets). That leaves one possible foreign write per process, which would
/// fail an assertion below rather than pass one.
///
/// Async-aware because the guard is held across the stream `await` that
/// produces the warning — the whole window that needs protecting.
static WARNING_SLOT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Empty the warning slot, and first burn the one foreign writer that can
/// still reach it from this test binary: `client::apply_extra_headers`
/// warns **once per process** when it drops an auth header, and that write
/// lands whenever those tests happen to run. Unburned it can sit in the slot
/// (it did — `a_recognized_stop_reason_raises_no_client_warning` failed on
/// exactly that) or clobber the warning under test mid-stream. Burning the
/// one-shot here means the only writer left during the stream below is the
/// code under test; the wire-log warnings need `HRDR_LOG_REQUESTS`, which
/// only the separate integration-test binary sets.
fn drain_warning_slot() {
    let _burn = crate::client::apply_extra_headers(
        crate::client_builder()
            .build()
            .unwrap()
            .get("http://127.0.0.1/"),
        &[("x-api-key".to_string(), "burn".to_string())],
    );
    let _ = crate::client::take_client_warning();
}

/// A one-event stream whose `message_delta` carries `stop_reason`.
fn stop_reason_stream(stop_reason: &str) -> String {
    format!(
        "event: message_start\n\
                 data: {{\"type\":\"message_start\",\"message\":{{\"usage\":{{\"input_tokens\":7}}}}}}\n\n\
                 event: content_block_delta\n\
                 data: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"text_delta\",\"text\":\"half an ans\"}}}}\n\n\
                 event: message_delta\n\
                 data: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"{stop_reason}\"}},\"usage\":{{\"output_tokens\":5}}}}\n\n\
                 event: message_stop\n\
                 data: {{\"type\":\"message_stop\"}}\n\n"
    )
}

/// Fold a stream the way the agent's turn loop does.
async fn accumulate(body: String) -> crate::Accumulator {
    let (chunks, err) = anthropic_stream(body).await;
    assert!(err.is_none(), "clean stream: {:#}", err.unwrap());
    let mut acc = crate::Accumulator::new();
    for chunk in &chunks {
        acc.push(chunk).unwrap();
    }
    acc
}

/// Anthropic's context-window stop has to land as truncation for the same
/// reason `max_tokens` does — the reply stopped early — and the whole way
/// down the real stream path, not just in the map.
#[tokio::test]
async fn a_context_window_stop_reason_reaches_the_accumulator_as_truncated() {
    let acc = accumulate(stop_reason_stream("model_context_window_exceeded")).await;
    assert_eq!(
        acc.finish_reason.as_deref(),
        Some("length"),
        "running out of context window must arrive as the OpenAI `length`"
    );
    assert!(
        acc.truncated(),
        "a reply cut off at the context window must report truncated"
    );
}

/// The loud half of the unknown case: the value rides through untranslated
/// *and* the user is told, by name, that hrdr did not recognize it. Without
/// the warning this is the original bug — an unknown reason is neither
/// `length` nor `tool_calls`, so the turn reads as a clean, complete finish
/// and a half answer is presented as whole.
#[tokio::test]
async fn an_unrecognized_stop_reason_rides_through_verbatim_and_warns_by_name() {
    let _slot = WARNING_SLOT.lock().await;
    drain_warning_slot();

    let acc = accumulate(stop_reason_stream("nova_flare")).await;
    assert_eq!(
        acc.finish_reason.as_deref(),
        Some("nova_flare"),
        "an unrecognized reason is passed through verbatim, not folded"
    );

    let warning = crate::client::take_client_warning()
        .expect("an unrecognized stop_reason must raise a client warning")
        .render(|_| panic!("stop-reason warning must not format a path"));
    assert!(
        warning.contains("nova_flare"),
        "the warning must name the reason hrdr did not recognize: {warning}"
    );
    assert!(
        warning.contains("may be incomplete"),
        "the warning must say what is at stake for the reply: {warning}"
    );
}

/// The negative half. Without it, a mapping that warned on *every* stop
/// reason — including the four that finish normally — would pass the test
/// above and bury the real signal under a warning on every single turn.
#[tokio::test]
async fn a_recognized_stop_reason_raises_no_client_warning() {
    let _slot = WARNING_SLOT.lock().await;
    drain_warning_slot();

    for stop in [
        "end_turn",
        "stop_sequence",
        "max_tokens",
        "tool_use",
        "refusal",
        "model_context_window_exceeded",
    ] {
        let acc = accumulate(stop_reason_stream(stop)).await;
        assert!(
            acc.finish_reason.is_some(),
            "stop_reason {stop:?} reached the accumulator"
        );
        // Scoped to *our* warning rather than `== None`: the burn above
        // closes the ordinary path for a foreign write, but a second belt
        // costs nothing here, and a mapping that warned on everything still
        // fails — its warning names the stop reason.
        if let Some(warning) = crate::client::take_client_warning() {
            let warning = warning.render(|path| path.display().to_string());
            assert!(
                !warning.contains("stop_reason"),
                "stop_reason {stop:?} is recognized and must not warn: {warning}"
            );
        }
    }
}

/// The user-visible half of the mapping above: a `message_delta` carrying
/// `stop_reason: "max_tokens"` has to travel the real stream path and land
/// in the [`crate::Accumulator`] as truncation. The table test alone would
/// stay green if the plumbing between `map_stop_reason` and the chunk's
/// `finish_reason` broke. The Codex equivalent is
/// `incomplete_max_output_tokens_maps_to_length`; on OpenAI `length` is
/// native, which leaves Anthropic the untested one of the three.
#[tokio::test]
async fn a_max_tokens_stop_reason_reaches_the_accumulator_as_truncated() {
    let body = "event: message_start\n\
                    data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":7}}}\n\n\
                    event: content_block_delta\n\
                    data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"half an ans\"}}\n\n\
                    event: message_delta\n\
                    data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"max_tokens\"},\"usage\":{\"output_tokens\":5}}\n\n\
                    event: message_stop\n\
                    data: {\"type\":\"message_stop\"}\n\n";
    let (chunks, err) = anthropic_stream(body).await;
    assert!(
        err.is_none(),
        "hitting the output cap is not a stream error: {:#}",
        err.unwrap()
    );

    // Fold exactly as the agent's turn loop does, then ask the question the
    // agent asks.
    let mut acc = crate::Accumulator::new();
    for chunk in &chunks {
        acc.push(chunk).unwrap();
    }
    assert_eq!(
        acc.finish_reason.as_deref(),
        Some("length"),
        "Anthropic's `max_tokens` must arrive as the OpenAI `length`"
    );
    assert!(
        acc.truncated(),
        "a reply cut off at the output cap must report truncated"
    );
}

/// A `redacted_thinking` block — what Anthropic emits in place of a thinking
/// block when its safety classifier trips — carries all of its payload in
/// the `data` field of `content_block_start` and receives no deltas at all.
/// It still has to reach the post-loop flush intact: the follow-up request
/// carrying `tool_use` is rejected if a thinking block from the turn is
/// missing.
#[tokio::test]
async fn a_redacted_thinking_block_is_flushed_with_its_data_intact() {
    let body = "event: message_start\n\
                    data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":7}}}\n\n\
                    event: content_block_start\n\
                    data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"redacted_thinking\",\"data\":\"EroBCkYIAxgCIkD\"}}\n\n\
                    event: content_block_stop\n\
                    data: {\"type\":\"content_block_stop\",\"index\":0}\n\n\
                    event: content_block_delta\n\
                    data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"done\"}}\n\n\
                    event: message_delta\n\
                    data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":4}}\n\n\
                    event: message_stop\n\
                    data: {\"type\":\"message_stop\"}\n\n";
    let (chunks, err) = anthropic_stream(body).await;
    assert!(err.is_none(), "stream terminated cleanly");

    let blocks: Vec<&Vec<Value>> = chunks
        .iter()
        .map(|c| &c.anthropic_thinking_blocks)
        .filter(|b| !b.is_empty())
        .collect();
    assert_eq!(blocks.len(), 1, "exactly one synthetic flush chunk");
    assert_eq!(
        *blocks[0],
        vec![json!({"type": "redacted_thinking", "data": "EroBCkYIAxgCIkD"})],
        "the opaque `data` must be replayed byte-for-byte"
    );

    // The block is opaque, so nothing of it is shown to the user — only the
    // ordinary text block streams to the reasoning/content channels.
    let reasoning: String = chunks
        .iter()
        .flat_map(|c| &c.choices)
        .filter_map(|c| c.delta.reasoning_content.clone())
        .collect();
    assert_eq!(reasoning, "", "a redacted block has no deltas to stream");
}

/// Redacted and normal thinking blocks are collected in two separate places
/// — a `Vec` and a `HashMap` — and merged before the flush, so only the sort
/// by stream index keeps them in the order Anthropic sent them. Replaying
/// them out of order makes Anthropic reject the follow-up `tool_use` turn.
///
/// The redacted block sits at the LOWER index on purpose: the merge appends
/// the redacted ones after the normal ones, so an implementation that
/// skipped the sort would emit thinking-then-redacted and fail here.
#[tokio::test]
async fn thinking_blocks_flush_in_stream_index_order_not_collection_order() {
    let body = "event: message_start\n\
                    data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":7}}}\n\n\
                    event: content_block_start\n\
                    data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"redacted_thinking\",\"data\":\"enc-first\"}}\n\n\
                    event: content_block_stop\n\
                    data: {\"type\":\"content_block_stop\",\"index\":0}\n\n\
                    event: content_block_start\n\
                    data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n\
                    event: content_block_delta\n\
                    data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"then plain\"}}\n\n\
                    event: content_block_delta\n\
                    data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig-second\"}}\n\n\
                    event: content_block_stop\n\
                    data: {\"type\":\"content_block_stop\",\"index\":1}\n\n\
                    event: content_block_start\n\
                    data: {\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"read\"}}\n\n\
                    event: content_block_delta\n\
                    data: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{}\"}}\n\n\
                    event: message_delta\n\
                    data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":9}}\n\n\
                    event: message_stop\n\
                    data: {\"type\":\"message_stop\"}\n\n";
    let (chunks, err) = anthropic_stream(body).await;
    assert!(err.is_none(), "stream terminated cleanly");

    let blocks: Vec<&Vec<Value>> = chunks
        .iter()
        .map(|c| &c.anthropic_thinking_blocks)
        .filter(|b| !b.is_empty())
        .collect();
    assert_eq!(blocks.len(), 1, "exactly one synthetic flush chunk");
    assert_eq!(
        *blocks[0],
        vec![
            json!({"type": "redacted_thinking", "data": "enc-first"}),
            json!({
                "type": "thinking",
                "thinking": "then plain",
                "signature": "sig-second",
            }),
        ],
        "index 0 (redacted) must precede index 1 (plain), as Anthropic sent them"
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

fn mutate_json_value(v: &mut Value, rng: &mut Rng, depth: usize) {
    if depth > 4 {
        return;
    }
    match rng.gen_range(8) {
        0 => *v = Value::Null,
        1 => *v = json!(rng.next_u64()),
        2 => *v = json!(-((rng.next_u64() >> 1) as i64)),
        3 => {
            const STRINGS: &[&str] = &[
                "",
                "end_turn",
                "max_tokens",
                "tool_use",
                "refusal",
                "pause_turn",
                "rate_limit_error",
                "overloaded_error",
                "api_error",
                "insufficient_quota credit balance",
                "🦀€\0\n",
            ];
            *v = json!(STRINGS[rng.gen_range(STRINGS.len())]);
        }
        4 => *v = json!([]),
        5 => *v = json!({}),
        _ => match v {
            Value::Object(map) => {
                let keys: Vec<String> = map.keys().cloned().collect();
                if !keys.is_empty() {
                    let k = &keys[rng.gen_range(keys.len())];
                    if rng.gen_range(3) == 0 {
                        map.remove(k);
                    } else if let Some(child) = map.get_mut(k) {
                        mutate_json_value(child, rng, depth + 1);
                    }
                }
            }
            Value::Array(arr) if !arr.is_empty() => {
                let idx = rng.gen_range(arr.len());
                mutate_json_value(&mut arr[idx], rng, depth + 1);
            }
            _ => {}
        },
    }
}

#[tokio::test]
async fn prop_anthropic_event_json_and_model_classifier_fuzz() {
    // `map_event` writes the process-global warning slot on unrecognized
    // `stop_reason`s; hold the slot lock and drain afterwards so this test
    // never races sibling stop-reason warning assertions.
    let _guard = WARNING_SLOT.lock().await;

    let seeds: Vec<Value> = vec![
        json!({"type":"message_start","message":{"usage":{"input_tokens":100,"cache_read_input_tokens":40,"cache_creation_input_tokens":20}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}),
        json!({"type":"content_block_start","index":1,"content_block":{"type":"redacted_thinking","data":"abc123"}}),
        json!({"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"toolu_1","name":"read"}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"plan"}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig"}}),
        json!({"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"a\"}"}}),
        json!({"type":"content_block_delta","index":3,"delta":{"type":"text_delta","text":"answer"}}),
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":50,"output_tokens_details":{"thinking_tokens":12}}}),
        json!({"type":"message_stop"}),
        json!({"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}),
        json!({"type":"error","error":{"type":"overloaded_error","message":"busy"}}),
        json!({"type":"ping"}),
    ];

    // Valid seed sequence still decodes into expected usage + tool call + text.
    {
        let mut tool_slot = std::collections::HashMap::new();
        let mut next_tool = 0;
        let mut thinking_slot = std::collections::HashMap::new();
        let mut redacted_order = Vec::new();
        let mut captured_bytes = 0;
        let mut message_stop_seen = false;
        let mut acc = crate::types::Accumulator::new();
        for ev in &seeds[..10] {
            if let Some(chunk) = map_event(
                ev,
                &mut tool_slot,
                &mut next_tool,
                &mut thinking_slot,
                &mut redacted_order,
                &mut captured_bytes,
                &mut message_stop_seen,
                None,
            )
            .unwrap()
            {
                acc.absorb(&chunk).unwrap();
            }
        }
        assert!(message_stop_seen);
        assert_eq!(acc.content, "answer");
        assert_eq!(acc.reasoning, "plan");
        let u = acc.usage.as_ref().unwrap();
        assert_eq!(u.prompt_tokens, 160);
        assert_eq!(u.completion_tokens, 50);
        assert_eq!(u.reasoning_tokens(), Some(12));
    }

    let mut rng = Rng(0xA47B_091C_0000_0003);

    // Mutated event streams fed into `map_event` + `Accumulator`.
    for _ in 0..300 {
        let mut tool_slot = std::collections::HashMap::new();
        let mut next_tool = 0;
        let mut thinking_slot = std::collections::HashMap::new();
        let mut redacted_order = Vec::new();
        let mut captured_bytes = 0;
        let mut message_stop_seen = false;
        let mut acc = crate::types::Accumulator::with_budget(64 * 1024);

        let count = 1 + rng.gen_range(10);
        for _ in 0..count {
            let mut ev = seeds[rng.gen_range(seeds.len())].clone();
            if rng.gen_range(4) != 0 {
                mutate_json_value(&mut ev, &mut rng, 0);
            }
            if let Ok(Some(chunk)) = map_event(
                &ev,
                &mut tool_slot,
                &mut next_tool,
                &mut thinking_slot,
                &mut redacted_order,
                &mut captured_bytes,
                &mut message_stop_seen,
                None,
            ) {
                let _ = acc.absorb(&chunk);
            }
        }
        assert!(tool_slot.len() <= crate::types::MAX_CAPTURED_ENTRIES);
        assert!(thinking_slot.len() <= crate::types::MAX_CAPTURED_ENTRIES);
        assert!(redacted_order.len() <= crate::types::MAX_CAPTURED_ENTRIES);
        let _ = acc.into_message();
    }

    // Model classifier & thinking budget properties under arbitrary model ids.
    const PARTS: &[&str] = &[
        "claude",
        "anthropic/",
        "opus",
        "sonnet",
        "haiku",
        "fable",
        "mythos",
        "3",
        "4",
        "5",
        "6",
        "7",
        "20250514",
        "99999999999999999999",
        "preview",
        "-",
        "/",
        "€",
    ];
    const EFFORTS: &[Option<&str>] = &[
        None,
        Some(""),
        Some("none"),
        Some("minimal"),
        Some("low"),
        Some("medium"),
        Some("high"),
        Some("xhigh"),
        Some("max"),
        Some("bogus"),
    ];
    const MAX_TOKENS: &[u32] = &[0, 1, 512, 1024, 2047, 2048, 8192, 65536, u32::MAX];

    for _ in 0..250 {
        let n = 1 + rng.gen_range(7);
        let mut id = String::new();
        for i in 0..n {
            if i > 0 && rng.gen_range(2) == 0 {
                id.push('-');
            }
            id.push_str(PARTS[rng.gen_range(PARTS.len())]);
        }
        let effort = EFFORTS[rng.gen_range(EFFORTS.len())];
        let max_tokens = MAX_TOKENS[rng.gen_range(MAX_TOKENS.len())];
        let shape = thinking_config(&id, effort, max_tokens);
        if let ThinkingShape::Manual { budget, .. } = shape {
            assert!(budget >= 1024);
            assert!(budget < max_tokens);
            assert!(budget <= MAX_THINKING_BUDGET);
        }
    }

    drain_warning_slot();
}
