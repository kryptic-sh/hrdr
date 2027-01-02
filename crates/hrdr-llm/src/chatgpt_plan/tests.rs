use futures_util::StreamExt;
use serde_json::{
    Value,
    json,
};

use super::*;
use crate::{
    Client,
    is_transient,
};

fn todo_tool() -> ToolDef {
    ToolDef::function("todo", "track work", json!({"type": "object"}))
}

#[test]
fn a_plan_request_keeps_the_prompt_and_tools_in_input() {
    let mut assistant = ChatMessage::assistant("done");
    assistant.responses_reasoning_items = vec![json!({
        "type": "reasoning",
        "id": "rs_1",
        "status": "completed",
        "encrypted_content": "sealed",
    })];
    let body = build_body(
        "gpt-6.2-sol",
        Some("high"),
        Some("cache-key"),
        &[
            ChatMessage::system("you are hrdr"),
            ChatMessage::user("go"),
            assistant,
        ],
        &[todo_tool()],
    );
    assert_eq!(body["store"], false);
    assert_eq!(body["stream"], true);
    assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
    assert_eq!(body["prompt_cache_key"], "cache-key");
    for refused in [
        "instructions",
        "temperature",
        "top_p",
        "max_output_tokens",
        "tools",
    ] {
        assert!(body.get(refused).is_none(), "{refused}: {body}");
    }
    assert_eq!(body["input"][0]["type"], "additional_tools");
    assert_eq!(body["input"][0]["tools"][0]["type"], "namespace");
    assert_eq!(body["input"][1]["role"], "developer");
    assert_eq!(body["input"][1]["content"][0]["text"], "you are hrdr");
    assert_eq!(
        body["input"][3],
        json!({"type": "reasoning", "encrypted_content": "sealed"}),
        "replayed without its id and status"
    );
    assert_eq!(body["reasoning"], json!({"effort": "high"}));
    assert!(body.get("parallel_tool_calls").is_none(), "{body}");
}

#[test]
fn a_plan_request_without_tools_sends_no_empty_tool_item() {
    let body = build_body(
        "gpt-6.2-sol",
        None,
        None,
        &[ChatMessage::system("s"), ChatMessage::user("go")],
        &[],
    );
    assert_eq!(body["input"][0]["role"], "developer", "{body}");
    assert_eq!(body["input"].as_array().map(Vec::len), Some(2));
    assert!(body.get("reasoning").is_none(), "{body}");
}

/// The error a plan client gets from a server answering `status_line` with
/// `body`, on a loopback URL: the login, not the URL, picks the wire.
async fn plan_error(status_line: &'static str, body: &'static str) -> anyhow::Error {
    let base_url = crate::client::serve_response(status_line, body).await;
    let mut client = Client::new(base_url, Some("token".into()), "gpt-6.2-sol");
    client.set_chatgpt_plan(true);
    let mut stream = match client.chat_stream(&[ChatMessage::user("hi")], &[]).await {
        Ok(stream) => stream,
        Err(error) => return error,
    };
    while let Some(chunk) = stream.next().await {
        if let Err(error) = chunk {
            return error;
        }
    }
    panic!("the request succeeded");
}

fn kind(error: &anyhow::Error) -> ChatErrorKind {
    error
        .downcast_ref::<crate::ChatError>()
        .expect("a typed error")
        .kind
}

#[tokio::test]
async fn a_spent_plan_quota_is_not_retried_and_links_to_the_usage_page() {
    let error = plan_error(
        "HTTP/1.1 429 Too Many Requests",
        r#"{"error":{"code":"subscription_sharing_usage_limit_exceeded","message":"limit"}}"#,
    )
    .await;
    assert_eq!(kind(&error), ChatErrorKind::UsageLimit);
    assert!(!is_transient(&error));
    assert!(error.to_string().contains(CHATGPT_USAGE_URL), "{error}");
}

#[tokio::test]
async fn a_spent_plan_quota_mid_stream_is_not_retried_either() {
    let failed = json!({"type": "response.failed", "response": {"error": {
        "code": "subscription_sharing_usage_limit_exceeded", "message": "limit"}}});
    let body: &'static str = Box::leak(format!("data: {failed}\n\n").into_boxed_str());
    let error = plan_error("HTTP/1.1 200 OK", body).await;
    assert_eq!(kind(&error), ChatErrorKind::UsageLimit);
    assert!(error.to_string().contains(CHATGPT_USAGE_URL), "{error}");
}

#[tokio::test]
async fn an_unavailable_account_mid_stream_is_retried() {
    let failed = json!({"type": "response.failed", "response": {"error": {
        "code": "subscription_sharing_user_unavailable", "message": "busy"}}});
    let body: &'static str = Box::leak(format!("data: {failed}\n\n").into_boxed_str());
    let error = plan_error("HTTP/1.1 200 OK", body).await;
    assert!(is_transient(&error), "{error}");
}

#[tokio::test]
async fn an_ineligible_account_is_final() {
    let error = plan_error(
        "HTTP/1.1 403 Forbidden",
        r#"{"error":{"code":"subscription_sharing_user_not_eligible","message":"no"}}"#,
    )
    .await;
    assert_eq!(kind(&error), ChatErrorKind::Other);
    assert!(error.to_string().contains("API key"), "{error}");
}

#[tokio::test]
async fn a_detail_body_reads_as_its_text() {
    let error = plan_error(
        "HTTP/1.1 400 Bad Request",
        r#"{"detail":"Unsupported parameter: temperature"}"#,
    )
    .await;
    let text = error.to_string();
    assert!(
        text.ends_with(": Unsupported parameter: temperature"),
        "{text}"
    );
}

#[test]
fn a_code_that_is_not_a_plan_code_is_left_alone() {
    assert_eq!(error_kind("server_error"), None);
    let error: Value = json!({"param": "x"});
    assert_eq!(
        with_hint(Some("server_error"), Some(&error), "m".into()),
        "m"
    );
}
