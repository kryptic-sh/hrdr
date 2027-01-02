//! The built-in `xai` provider (alias `grok`): its preset, and a real turn on
//! the Responses backend it resolves to — the wire xAI's API is implemented on.

use super::*;

/// One Responses function-call round asking for `todo_update`, the tool with no
/// filesystem side effect, so the turn can prove the stream's function call was
/// parsed and executed.
pub(super) fn todo_update_round() -> MockResp {
    let args = serde_json::to_string(&json!({
        "updates": [{
            "id": 1,
            "status": "completed",
            "evidence": "the Responses tool round ran",
        }]
    }))
    .unwrap();
    MockResp::RawSse(format!(
        "event: response.output_item.added\n\
         data: {}\n\n\
         event: response.function_call_arguments.delta\n\
         data: {}\n\n\
         event: response.completed\n\
         data: {}\n\n",
        json!({
            "type": "response.output_item.added",
            "item": {
                "id": "fc_1",
                "type": "function_call",
                "call_id": "call_1",
                "name": "todo_update",
            },
        }),
        json!({
            "type": "response.function_call_arguments.delta",
            "item_id": "fc_1",
            "delta": args,
        }),
        json!({
            "type": "response.completed",
            "response": {"usage": {"input_tokens": 11, "output_tokens": 2}},
        }),
    ))
}

/// One Responses round that answers with `text`.
pub(super) fn text_round(text: &str) -> MockResp {
    MockResp::RawSse(format!(
        "event: response.output_text.delta\n\
         data: {}\n\n\
         event: response.completed\n\
         data: {}\n\n",
        json!({"type": "response.output_text.delta", "delta": text}),
        json!({
            "type": "response.completed",
            "response": {"usage": {"input_tokens": 20, "output_tokens": 3}},
        }),
    ))
}

/// A turn on `xai://grok-4.7` against the mock server: the request goes to
/// `/v1/responses` with the provider's key as its bearer and one
/// `prompt_cache_key` across both rounds of the conversation, and the streamed
/// function call becomes a real tool round before the text answer lands.
#[tokio::test]
async fn an_xai_turn_posts_the_responses_request_with_one_prompt_cache_key() {
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let captured = Arc::clone(&requests);
    let server = MockServer::start_with_request_hook(
        vec![todo_update_round(), text_round("Started.")],
        move |_, headers, body| {
            captured.lock().unwrap().push((
                headers.to_string(),
                serde_json::from_str::<serde_json::Value>(body).unwrap(),
            ));
        },
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = test_cfg(server.base_url(), dir.path());
    // The loopback mock stands in for the endpoint and the key is a literal, so
    // the host-keyed detection is forced below; the provider preset and the
    // `XAI_API_KEY` resolution are pinned in `config::providers` and `resolve`.
    cfg.api_key = Some("xai-test-key".to_string());
    cfg.model = "xai://grok-4.7".parse().unwrap();
    let mut agent = Agent::new(cfg).unwrap();
    // Detection keys on the host, so the loopback mock is only on the Responses
    // backend when the backend is forced.
    agent
        .client
        .set_backend_for_test(hrdr_llm::Backend::Responses);
    let mut item = super::nudges::todo_item("write the fix", "pending", None);
    item.id = 1;
    *agent.todos().lock().unwrap() = vec![item];
    let cache_key = agent
        .client
        .prompt_cache_key()
        .expect("an agent always holds its prompt_cache_key")
        .to_string();

    let mut texts: Vec<String> = Vec::new();
    agent
        .run_input("hi", |ev| {
            if let AgentEvent::Text(text) = ev.event() {
                texts.push(text.clone());
            }
        })
        .await
        .expect("the turn completes");

    assert_eq!(texts.concat(), "Started.");
    let statuses: Vec<String> = agent
        .todos_owned()
        .iter()
        .map(|t| t.status.clone())
        .collect();
    assert_eq!(statuses, ["completed"], "the streamed call ran as a tool");

    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 2, "one tool round, then the answer");
    for (headers, body) in requests.iter() {
        let request_line = headers.lines().next().unwrap_or_default();
        assert!(
            request_line.starts_with("POST /v1/responses "),
            "the Responses backend posts to /responses: {request_line}"
        );
        assert!(
            headers
                .to_ascii_lowercase()
                .contains("authorization: bearer xai-test-key\r\n"),
            "the provider's key rides as the bearer: {headers}"
        );
        assert_eq!(body["model"], "grok-4.7");
        assert_eq!(body["stream"], true);
        assert_eq!(
            body["prompt_cache_key"], cache_key,
            "every round of the conversation carries the one key"
        );
    }
    let second = &requests[1].1;
    assert!(
        second.to_string().contains("call_1"),
        "the second round replays the tool call it was answered with: {second}"
    );
}
