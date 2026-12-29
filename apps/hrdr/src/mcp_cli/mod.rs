//! `hrdr mcp`: a stdio MCP server translating MCP session tools onto the
//! in-process [`hrdr_agent::SessionService`] seam.
//!
//! Stdout carries newline-delimited JSON-RPC 2.0 only; every diagnostic stays
//! on stderr. Requests run concurrently with stdin reading so `session_wait`
//! can be cancelled (returning its current state) without stopping the turn,
//! and `ping`/`session_status`/`session_cancel` are never blocked behind it.

mod json;
mod sessions;
mod tools;
mod wait;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use hrdr_agent::{
    AgentConfig, AskPolicy, Narrowing, SessionHandle, SessionService, SessionServiceConfig,
    TrustMode,
};
use hrdr_tools::mcp::protocol::{
    CallToolParams, CallToolResult, Content, InitializeParams, InitializeResult,
    JSONRPC_INTERNAL_ERROR, JSONRPC_INVALID_PARAMS, JSONRPC_INVALID_REQUEST,
    JSONRPC_METHOD_NOT_FOUND, JSONRPC_PARSE_ERROR, LineRead, MAX_MCP_MESSAGE_BYTES,
    METHOD_CANCELLED, METHOD_INITIALIZE, METHOD_INITIALIZED, METHOD_PING, METHOD_TOOLS_CALL,
    METHOD_TOOLS_LIST, ServerInfo, jsonrpc_error, jsonrpc_result, negotiate_protocol_version,
    read_bounded_line, skip_line,
};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;

/// Options the CLI hands to [`run`].
pub(crate) struct McpOptions {
    pub(crate) config: AgentConfig,
    pub(crate) max_cost: Option<f64>,
    pub(crate) explicit_jail: bool,
}

/// Shared server state: the session service, the live handles this MCP server
/// exposed, the serialized stdout writer and the in-flight `session_wait`
/// cancellation senders.
pub(crate) struct ServerState {
    pub(crate) service: Arc<SessionService>,
    pub(crate) sessions: Mutex<HashMap<(PathBuf, String), SessionHandle>>,
    pub(crate) stdout: tokio::sync::Mutex<tokio::io::Stdout>,
    pub(crate) base_model: hrdr_agent::ModelRef,
    pub(crate) explicit_jail: bool,
    in_flight: Mutex<HashMap<String, tokio::sync::watch::Sender<bool>>>,
}

impl ServerState {
    /// Write one JSON-RPC line to stdout, serialized across all tasks.
    pub(crate) async fn send(&self, value: &Value) -> std::io::Result<()> {
        let mut out = self.stdout.lock().await;
        let mut bytes = serde_json::to_vec(value).map_err(std::io::Error::other)?;
        bytes.push(b'\n');
        out.write_all(&bytes).await?;
        out.flush().await
    }
}

/// Run the MCP stdio server until stdin closes, then cleanly shut down every
/// live session it owns.
pub(crate) async fn run(options: McpOptions) -> anyhow::Result<()> {
    let McpOptions {
        mut config,
        max_cost,
        explicit_jail,
    } = options;
    if let Some(cost) = max_cost {
        config.max_cost = Some(cost);
    }
    let base_model = config.model.clone();
    // MCP sessions never get the cross-session messaging side door.
    config.narrowing = config.narrowing.merge(Narrowing {
        no_messaging: true,
        ..Default::default()
    });
    let service = Arc::new(SessionService::new(SessionServiceConfig {
        config,
        trust: TrustMode::Trusted,
        ask_policy: AskPolicy::FailClosed,
    }));
    let state = Arc::new(ServerState {
        service: Arc::clone(&service),
        sessions: Mutex::new(HashMap::new()),
        stdout: tokio::sync::Mutex::new(tokio::io::stdout()),
        base_model,
        explicit_jail,
        in_flight: Mutex::new(HashMap::new()),
    });

    let result = serve(&state).await;
    let notes = service.shutdown().await;
    for note in notes {
        eprintln!("hrdr mcp: {note}");
    }
    result
}

async fn serve(state: &Arc<ServerState>) -> anyhow::Result<()> {
    let mut reader = tokio::io::BufReader::new(tokio::io::stdin());
    loop {
        match read_bounded_line(&mut reader, MAX_MCP_MESSAGE_BYTES).await {
            Ok(LineRead::Eof) => break,
            Ok(LineRead::TooLong) => {
                if let Err(error) = skip_line(&mut reader).await {
                    eprintln!("hrdr mcp: stdin read error: {error}");
                    break;
                }
                let _ = state
                    .send(&jsonrpc_error(
                        Value::Null,
                        JSONRPC_PARSE_ERROR,
                        "message too large",
                    ))
                    .await;
            }
            Ok(LineRead::Line(line)) => {
                let text = line.trim();
                if !text.is_empty() {
                    handle_line(state, text).await;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::InvalidData => {
                let _ = state
                    .send(&jsonrpc_error(
                        Value::Null,
                        JSONRPC_PARSE_ERROR,
                        "message is not valid UTF-8",
                    ))
                    .await;
            }
            Err(error) => {
                eprintln!("hrdr mcp: stdin read error: {error}");
                break;
            }
        }
    }
    Ok(())
}

async fn handle_line(state: &Arc<ServerState>, text: &str) {
    let request: Value = match serde_json::from_str(text) {
        Ok(value) => value,
        Err(error) => {
            let _ = state
                .send(&jsonrpc_error(
                    Value::Null,
                    JSONRPC_PARSE_ERROR,
                    &format!("parse error: {error}"),
                ))
                .await;
            return;
        }
    };
    let Some(object) = request.as_object() else {
        let _ = state
            .send(&jsonrpc_error(
                Value::Null,
                JSONRPC_INVALID_REQUEST,
                "invalid request: expected a JSON object",
            ))
            .await;
        return;
    };
    let id = object.get("id").cloned();
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        let _ = state
            .send(&jsonrpc_error(
                id.unwrap_or(Value::Null),
                JSONRPC_INVALID_REQUEST,
                "invalid request: jsonrpc must be \"2.0\"",
            ))
            .await;
        return;
    }
    let method = object
        .get("method")
        .and_then(Value::as_str)
        .map(str::to_string);
    let raw_params = object.get("params").cloned();

    // Cancellation has no reply; it only signals the in-flight wait.
    if method.as_deref() == Some(METHOD_CANCELLED) {
        cancel_request(state, &raw_params.unwrap_or_else(|| json!({})));
        return;
    }
    let Some(method) = method.as_deref() else {
        let _ = state
            .send(&jsonrpc_error(
                id.unwrap_or(Value::Null),
                JSONRPC_INVALID_REQUEST,
                "invalid request: missing method",
            ))
            .await;
        return;
    };
    let Some(id) = id else {
        // `notifications/initialized` and any other notification need no reply.
        return;
    };
    let params = raw_params.clone().unwrap_or_else(|| json!({}));
    match method {
        METHOD_INITIALIZE => {
            let init: InitializeParams = match serde_json::from_value(params) {
                Ok(init) => init,
                Err(error) => {
                    let _ = state
                        .send(&jsonrpc_error(
                            id,
                            JSONRPC_INVALID_PARAMS,
                            &format!("invalid params: {error}"),
                        ))
                        .await;
                    return;
                }
            };
            let result = InitializeResult {
                protocol_version: negotiate_protocol_version(Some(&init.protocol_version))
                    .to_string(),
                capabilities: json!({ "tools": {} }),
                server_info: ServerInfo {
                    name: "hrdr".to_string(),
                    version: env!("CARGO_PKG_VERSION").to_string(),
                },
            };
            match serde_json::to_value(result) {
                Ok(result) => {
                    let _ = state.send(&jsonrpc_result(id, result)).await;
                }
                Err(error) => {
                    let _ = state
                        .send(&jsonrpc_error(
                            id,
                            JSONRPC_INTERNAL_ERROR,
                            &format!("internal error: {error}"),
                        ))
                        .await;
                }
            }
        }
        METHOD_PING => {
            if !params_allows_empty_object(raw_params.as_ref()) {
                let _ = state
                    .send(&jsonrpc_error(
                        id,
                        JSONRPC_INVALID_PARAMS,
                        "invalid params: expected an object",
                    ))
                    .await;
                return;
            }
            let _ = state.send(&jsonrpc_result(id, json!({}))).await;
        }
        METHOD_TOOLS_LIST => {
            if !params_allows_empty_object(raw_params.as_ref()) {
                let _ = state
                    .send(&jsonrpc_error(
                        id,
                        JSONRPC_INVALID_PARAMS,
                        "invalid params: expected an object",
                    ))
                    .await;
                return;
            }
            let response = jsonrpc_result(id, json!({ "tools": tools::descriptors() }));
            let _ = state.send(&response).await;
        }
        METHOD_TOOLS_CALL => handle_tool_call(state, id, params).await,
        METHOD_INITIALIZED => {}
        other => {
            let _ = state
                .send(&jsonrpc_error(
                    id,
                    JSONRPC_METHOD_NOT_FOUND,
                    &format!("method not found: {other}"),
                ))
                .await;
        }
    }
}

fn cancel_request(state: &Arc<ServerState>, params: &Value) {
    let Some(request_id) = params.get("requestId") else {
        return;
    };
    let key = value_key(request_id);
    let sender = state
        .in_flight
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&key);
    if let Some(sender) = sender {
        let _ = sender.send(true);
    }
}

fn params_allows_empty_object(params: Option<&Value>) -> bool {
    match params {
        None | Some(Value::Null) => true,
        Some(Value::Object(_)) => true,
        Some(_) => false,
    }
}

async fn handle_tool_call(state: &Arc<ServerState>, id: Value, params: Value) {
    if !params.is_object() {
        let _ = state
            .send(&jsonrpc_error(
                id,
                JSONRPC_INVALID_PARAMS,
                "invalid params: expected an object",
            ))
            .await;
        return;
    }
    let call: CallToolParams = match serde_json::from_value(params.clone()) {
        Ok(call) => call,
        Err(error) => {
            let _ = state
                .send(&jsonrpc_error(
                    id,
                    JSONRPC_INVALID_PARAMS,
                    &format!("invalid params: {error}"),
                ))
                .await;
            return;
        }
    };
    if !call.arguments.is_object() {
        let _ = state
            .send(&jsonrpc_error(
                id,
                JSONRPC_INVALID_PARAMS,
                "invalid params: `arguments` must be an object",
            ))
            .await;
        return;
    }
    let progress_token = params
        .get("_meta")
        .and_then(|meta| meta.get("progressToken"))
        .cloned();
    let cancel = if call.name == "session_wait" {
        let key = value_key(&id);
        let (sender, receiver) = tokio::sync::watch::channel(false);
        state
            .in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key.clone(), sender);
        Some((key, receiver))
    } else {
        None
    };
    let state_for_task = Arc::clone(state);
    tokio::spawn(async move {
        let (key, receiver) = match cancel {
            Some((key, receiver)) => (Some(key), Some(receiver)),
            None => (None, None),
        };
        let outcome = sessions::dispatch_tool(
            &state_for_task,
            &call.name,
            call.arguments,
            progress_token,
            receiver,
        )
        .await;
        if let Some(key) = &key {
            state_for_task
                .in_flight
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(key);
        }
        let result = match outcome {
            Ok(text) => CallToolResult {
                content: vec![Content::Text { text }],
                is_error: false,
            },
            Err(text) => CallToolResult {
                content: vec![Content::Text { text }],
                is_error: true,
            },
        };
        let response = match serde_json::to_value(result) {
            Ok(result) => jsonrpc_result(id.clone(), result),
            Err(error) => jsonrpc_error(
                id,
                JSONRPC_INTERNAL_ERROR,
                &format!("internal error: {error}"),
            ),
        };
        let _ = state_for_task.send(&response).await;
    });
}

fn value_key(value: &Value) -> String {
    value.to_string()
}
