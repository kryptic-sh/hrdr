//! ChatGPT plan use of the public Responses API: how its request differs from
//! the other Responses endpoints', and what its refusals mean.
//!
//! The wire is [`crate::codex`]'s. A client speaks this way only when told to
//! ([`crate::Client::set_chatgpt_plan`]).

use serde_json::Value;

use crate::client::{
    CHAT_ENDPOINT_PHRASE,
    ChatError,
    ChatErrorKind,
};
use crate::types::{
    ChatMessage,
    ToolDef,
};

/// Where a person sees and manages their plan's usage.
pub const CHATGPT_USAGE_URL: &str = "https://chatgpt.com/settings/usage";

/// The request body: Responses Lite framing (the prompt in a `developer`
/// message, tools in `additional_tools`, never `instructions`), with no
/// temperature, `top_p` or output cap, and replayed reasoning without its `id`
/// and `status`.
pub(crate) fn build_body(
    model: &str,
    effort: Option<&str>,
    prompt_cache_key: Option<&str>,
    messages: &[ChatMessage],
    tools: &[ToolDef],
) -> Value {
    let mut body = crate::codex::build_body_with_mode(
        model,
        effort,
        None,
        None,
        None,
        prompt_cache_key,
        messages,
        tools,
        true,
    );
    if let Some(input) = body["input"].as_array_mut() {
        input.retain(|item| {
            item["type"] != "additional_tools"
                || item["tools"]
                    .as_array()
                    .is_some_and(|tools| !tools.is_empty())
        });
        for item in input {
            if item["type"] == "reasoning"
                && let Some(reasoning) = item.as_object_mut()
            {
                reasoning.remove("id");
                reasoning.remove("status");
            }
        }
    }
    // Send only what the route is known to take. `reasoning.context` and
    // `parallel_tool_calls: false` are the full Lite framing's; parallel calls are
    // the API's default, and hrdr runs them.
    if let Some(fields) = body.as_object_mut() {
        fields.remove("parallel_tool_calls");
        if let Some(reasoning) = fields.get_mut("reasoning").and_then(Value::as_object_mut) {
            reasoning.remove("context");
            if reasoning.is_empty() {
                fields.remove("reasoning");
            }
        }
    }
    body
}

/// Whether `error` refuses replayed reasoning the server cannot decrypt, as it
/// does an item another account or login made.
pub fn is_unreadable_reasoning(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<ChatError>()
        .is_some_and(|e| e.message.contains("invalid_encrypted_content"))
}

/// The class of a plan error code, or `None` for a code that is not one.
pub(crate) fn error_kind(code: &str) -> Option<ChatErrorKind> {
    match code {
        // No reset time is known, and an app-specific limit can apply too.
        "subscription_sharing_usage_limit_exceeded" => Some(ChatErrorKind::UsageLimit),
        "subscription_sharing_usage_unavailable" | "subscription_sharing_user_unavailable" => {
            Some(ChatErrorKind::Transient)
        }
        "subscription_sharing_user_not_eligible"
        | "subscription_sharing_unsupported_capability"
        | "subscription_sharing_route_not_supported"
        | "subscription_sharing_invalid_user"
        | "chatpass_v2_scope_not_authorized"
        | "chatpass_v2_invalid_authorization_context" => Some(ChatErrorKind::Other),
        _ => None,
    }
}

/// What to tell the person about a plan error code.
fn hint(code: &str) -> Option<String> {
    let advice = match code {
        "subscription_sharing_usage_limit_exceeded" => {
            return Some(format!(
                "your ChatGPT plan's usage limit is reached — Manage usage: {CHATGPT_USAGE_URL}"
            ));
        }
        "subscription_sharing_user_not_eligible" => {
            "ChatGPT plan use is not available to this account, workspace or policy; use an \
             OpenAI API key instead"
        }
        "subscription_sharing_usage_unavailable" => "ChatGPT could not check the plan's usage",
        "subscription_sharing_user_unavailable" => {
            "ChatGPT's account information is temporarily unavailable"
        }
        "subscription_sharing_unsupported_capability" => {
            "the request used something ChatGPT plan use does not support"
        }
        "subscription_sharing_route_not_supported" => {
            "ChatGPT plan use does not allow this endpoint"
        }
        "subscription_sharing_invalid_user" => "sign in with ChatGPT again",
        "chatpass_v2_scope_not_authorized" | "chatpass_v2_invalid_authorization_context" => {
            "the ChatGPT sign-in does not permit this; check the account and what it was granted"
        }
        _ => return None,
    };
    Some(advice.to_string())
}

/// `message`, followed by the `param` the error names and the advice for its
/// code. A code that is not a plan code leaves `message` as it was.
pub(crate) fn with_hint(code: Option<&str>, error: Option<&Value>, message: String) -> String {
    let Some(hint) = code.and_then(hint) else {
        return message;
    };
    let param = error
        .and_then(|error| error["param"].as_str())
        .map(|param| format!(" (param: {param})"))
        .unwrap_or_default();
    format!("{message}{param} — {hint}")
}

/// The typed error for a refused plan request. The body is either the API's
/// `{"error": {…}}` or, before a request is admitted, `{"detail": "…"}`.
pub(crate) async fn error_from_response(resp: reqwest::Response, base_url: &str) -> anyhow::Error {
    let status = resp.status();
    let request_id = resp
        .headers()
        .get("x-request-id")
        .and_then(|id| id.to_str().ok())
        .map(str::to_string);
    let (mut error, body) = crate::client::error_and_body_from_response(resp, base_url).await;
    let body: Value = serde_json::from_str(&body).unwrap_or_default();
    if let Some(detail) = body["detail"].as_str() {
        error.message = format!("{CHAT_ENDPOINT_PHRASE}{status}: {detail}");
    }
    let code = body["error"]["code"].as_str();
    if let Some(kind) = code.and_then(error_kind) {
        error.kind = kind;
    }
    error.message = with_hint(code, body.get("error"), error.message);
    if let Some(id) = request_id {
        error.message = format!("{} (request id: {id})", error.message);
    }
    anyhow::Error::new(error)
}

#[cfg(test)]
mod tests;
