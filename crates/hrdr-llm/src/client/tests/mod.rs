//! Tests for the client, split by feature area; this module holds what they
//! share.

use super::*;
use futures_util::StreamExt;
use serde_json::json;
use std::io::Write;
use std::path::{
    Path,
    PathBuf,
};
use std::sync::Mutex;

use super::auth::is_auth_header_name;
use super::backend::is_opencode_go;
use super::models::{
    MAX_ADVERTISED_CONTEXT,
    ModelsResponse,
    context_field,
    json_u32,
};
use super::request::{
    ANTHROPIC_MAX_TOKENS,
    openrouter_pdf_plugins,
    replays_reasoning_content,
    uses_max_completion_tokens,
};
use super::retry_after::{
    parse_imf_fixdate,
    retry_after_unix,
};
use super::wire_log::{
    REQUEST_LOG,
    WireLog,
    open_wire_log,
    rotate_wire_log,
    wire_log_over_cap,
};
use crate::capped_read::{
    MAX_LOG_FILE_BYTES,
    MAX_STRUCTURED_JSON_BYTES,
};
use crate::types::{
    CacheMode,
    ChatChunk,
    ChatMessage,
    Role,
    ToolDef,
};

mod attachments;
mod auth;
mod backend;
mod construction;
mod errors;
mod fuzz;
mod models;
mod pacing;
mod quota;
mod request;
mod retry_after;
mod stream;
mod timeouts;
mod wire;
mod wire_log;

/// The chat-completions body for `messages`, through the same path a real
/// request takes.
fn openai_body(messages: &[ChatMessage]) -> serde_json::Value {
    let client = Client::new("https://api.openai.com/v1", None, "gpt-5.6");
    client.body_json(&client.request(Some(client.model.clone()), messages, &[], true))
}
