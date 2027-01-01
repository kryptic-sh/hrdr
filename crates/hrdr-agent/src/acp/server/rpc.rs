//! Newline-delimited JSON-RPC 2.0 framing for the ACP server.

use std::io;
use std::sync::{
    Arc,
    PoisonError,
};

use serde_json::{
    Value,
    json,
};
use tokio::io::BufReader;

use super::capabilities;
use super::list;
use super::session::{
    self,
    SessionNewRequest,
    SessionRestoreRequest,
};
use super::{
    RpcError,
    ServerState,
};
use crate::acp::{
    AcpError,
    CancelRequestParams,
    METHOD_CANCEL_REQUEST,
    METHOD_INITIALIZE,
    METHOD_SESSION_CANCEL,
    METHOD_SESSION_CLOSE,
    METHOD_SESSION_LIST,
    METHOD_SESSION_LOAD,
    METHOD_SESSION_NEW,
    METHOD_SESSION_PROMPT,
    METHOD_SESSION_RESUME,
    SessionCancelParams,
    SessionCloseParams,
    SessionListParams,
    SessionPromptParams,
    read_acp_line,
};
use hrdr_tools::mcp::protocol::{
    JSONRPC_INTERNAL_ERROR,
    JSONRPC_INVALID_PARAMS,
    JSONRPC_INVALID_REQUEST,
    JSONRPC_METHOD_NOT_FOUND,
    JSONRPC_PARSE_ERROR,
    jsonrpc_error,
    jsonrpc_result,
    skip_line,
};

/// Read and serve ACP JSON-RPC frames until stdin closes.
pub(super) async fn serve(state: &Arc<ServerState>) -> Result<(), AcpError> {
    let mut reader = BufReader::new(tokio::io::stdin());
    loop {
        match read_acp_line(&mut reader).await {
            Ok(Some(line)) => {
                let text = line.trim();
                if !text.is_empty() {
                    handle_line(state, text).await;
                }
            }
            Ok(None) => break,
            Err(AcpError::LineTooLong { .. }) => {
                if let Err(error) = skip_line(&mut reader).await {
                    eprintln!("hrdr acp: stdin read error: {error}");
                    break;
                }
                state
                    .send(&jsonrpc_error(
                        Value::Null,
                        JSONRPC_PARSE_ERROR,
                        "message too large",
                    ))
                    .await;
            }
            Err(AcpError::Io(error)) if error.kind() == io::ErrorKind::InvalidData => {
                state
                    .send(&jsonrpc_error(
                        Value::Null,
                        JSONRPC_PARSE_ERROR,
                        "message is not valid UTF-8",
                    ))
                    .await;
            }
            Err(error) => {
                eprintln!("hrdr acp: stdin read error: {error}");
                return Err(error);
            }
        }
    }
    Ok(())
}

async fn handle_line(state: &Arc<ServerState>, text: &str) {
    let request: Value = match serde_json::from_str(text) {
        Ok(value) => value,
        Err(error) => {
            state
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
        state
            .send(&jsonrpc_error(
                Value::Null,
                JSONRPC_INVALID_REQUEST,
                "invalid request: expected a JSON object",
            ))
            .await;
        return;
    };
    let id = match object.get("id") {
        None => None,
        Some(value @ (Value::String(_) | Value::Number(_))) => Some(value.clone()),
        // `"id": null` is intentionally refused: JSON-RPC 2.0 reserves null for
        // unknown-id error responses, not request identifiers.
        Some(_) => {
            state
                .send(&jsonrpc_error(
                    Value::Null,
                    JSONRPC_INVALID_REQUEST,
                    "invalid request: id must be a string or number",
                ))
                .await;
            return;
        }
    };
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        state
            .send(&jsonrpc_error(
                id.unwrap_or(Value::Null),
                JSONRPC_INVALID_REQUEST,
                "invalid request: jsonrpc must be \"2.0\"",
            ))
            .await;
        return;
    }
    let Some(method) = object
        .get("method")
        .and_then(Value::as_str)
        .map(str::to_string)
    else {
        match &id {
            // A response to a request this server sent to the client.
            Some(id) if object.contains_key("result") || object.contains_key("error") => {
                super::permission::resolve_response(state, id, &request);
            }
            _ => {
                state
                    .send(&jsonrpc_error(
                        id.unwrap_or(Value::Null),
                        JSONRPC_INVALID_REQUEST,
                        "invalid request: missing method",
                    ))
                    .await;
            }
        }
        return;
    };
    let params = object.get("params").cloned().unwrap_or_else(|| json!({}));

    if method == METHOD_CANCEL_REQUEST {
        handle_cancel_request(state, &params).await;
        return;
    }
    if method == METHOD_SESSION_CANCEL {
        handle_session_cancel(state, id, params).await;
        return;
    }
    let Some(id) = id else {
        // Notifications other than the two cancellation methods need no reply.
        return;
    };
    // Everything but `session/prompt` is served inline on the stdin read loop,
    // `session/new`, `session/load` and `session/resume` included: while one of
    // those builds or reopens a host, no other frame is read — a `session/cancel`
    // or a permission answer for another session waits until it returns. That is
    // also why a `session/load` writes its replay before the session is
    // registered (setting up a session and opening it cannot interleave).
    match method.as_str() {
        METHOD_INITIALIZE => {
            capabilities::record_client_capabilities(state, &params);
            state
                .send(&jsonrpc_result(id, capabilities::initialize_result()))
                .await;
        }
        METHOD_SESSION_NEW => handle_session_new(state, id, params).await,
        METHOD_SESSION_LOAD => {
            handle_session_restore(state, id, params, METHOD_SESSION_LOAD, true).await;
        }
        METHOD_SESSION_RESUME => {
            handle_session_restore(state, id, params, METHOD_SESSION_RESUME, false).await;
        }
        METHOD_SESSION_LIST => handle_session_list(state, id, params).await,
        METHOD_SESSION_CLOSE => handle_session_close(state, id, params).await,
        METHOD_SESSION_PROMPT => handle_session_prompt(state, id, params).await,
        other => {
            state
                .send(&jsonrpc_error(
                    id,
                    JSONRPC_METHOD_NOT_FOUND,
                    &format!("method not found: {other}"),
                ))
                .await;
        }
    }
}

async fn handle_session_new(state: &Arc<ServerState>, id: Value, params: Value) {
    let request: SessionNewRequest = match serde_json::from_value(params) {
        Ok(request) => request,
        Err(error) => {
            state
                .send(&jsonrpc_error(
                    id,
                    JSONRPC_INVALID_PARAMS,
                    &format!("invalid params: {error}"),
                ))
                .await;
            return;
        }
    };
    match session::create_session(state, request).await {
        Ok(result) => state.send(&jsonrpc_result(id, result)).await,
        Err(error) => state.send(&error.into_response(id)).await,
    }
}

async fn handle_session_restore(
    state: &Arc<ServerState>,
    id: Value,
    params: Value,
    method: &str,
    replay: bool,
) {
    let request: SessionRestoreRequest = match serde_json::from_value(params) {
        Ok(request) => request,
        Err(error) => {
            state
                .send(&jsonrpc_error(
                    id,
                    JSONRPC_INVALID_PARAMS,
                    &format!("invalid params: {error}"),
                ))
                .await;
            return;
        }
    };
    match session::restore_session(state, method, request, replay).await {
        Ok(result) => state.send(&jsonrpc_result(id, result)).await,
        Err(error) => state.send(&error.into_response(id)).await,
    }
}

async fn handle_session_list(state: &Arc<ServerState>, id: Value, params: Value) {
    let params: SessionListParams = match serde_json::from_value(params) {
        Ok(params) => params,
        Err(error) => {
            state
                .send(&jsonrpc_error(
                    id,
                    JSONRPC_INVALID_PARAMS,
                    &format!("invalid params: {error}"),
                ))
                .await;
            return;
        }
    };
    match list::list_sessions(state, params) {
        Ok(result) => state.send(&jsonrpc_result(id, result)).await,
        Err(error) => state.send(&error.into_response(id)).await,
    }
}

async fn handle_session_close(state: &Arc<ServerState>, id: Value, params: Value) {
    let request: SessionCloseParams = match serde_json::from_value(params) {
        Ok(request) => request,
        Err(error) => {
            state
                .send(&jsonrpc_error(
                    id,
                    JSONRPC_INVALID_PARAMS,
                    &format!("invalid params: {error}"),
                ))
                .await;
            return;
        }
    };
    match session::close_session(state, &request.session_id).await {
        Ok(result) => state.send(&jsonrpc_result(id, result)).await,
        Err(error) => state.send(&error.into_response(id)).await,
    }
}

async fn handle_session_prompt(state: &Arc<ServerState>, id: Value, params: Value) {
    let request: SessionPromptParams = match serde_json::from_value(params) {
        Ok(request) => request,
        Err(error) => {
            state
                .send(&jsonrpc_error(
                    id,
                    JSONRPC_INVALID_PARAMS,
                    &format!("invalid params: {error}"),
                ))
                .await;
            return;
        }
    };
    let Some(acp_session) = state.sessions.get(&request.session_id) else {
        state
            .send(&jsonrpc_error(
                id,
                JSONRPC_INVALID_PARAMS,
                &format!("unknown sessionId {:?}", request.session_id),
            ))
            .await;
        return;
    };
    let Some(guard) = session::begin_prompt(&acp_session) else {
        state
            .send(&jsonrpc_error(
                id,
                JSONRPC_INTERNAL_ERROR,
                &format!(
                    "a prompt is already in flight for session {:?}",
                    request.session_id
                ),
            ))
            .await;
        return;
    };
    let Some(key) = request_id_key(&id) else {
        state
            .send(&jsonrpc_error(
                Value::Null,
                JSONRPC_INVALID_REQUEST,
                "invalid request: id must be a string or number",
            ))
            .await;
        return;
    };
    state
        .in_flight
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(key.clone(), request.session_id.clone());
    let in_flight = InFlightGuard {
        state: Arc::clone(state),
        key,
    };
    let state_for = Arc::clone(state);
    let task = tokio::spawn(async move {
        let _in_flight = in_flight;
        let result = session::run_prompt(&state_for, &acp_session, request).await;
        let response = match result {
            Ok(result) => jsonrpc_result(id, result),
            Err(error) => error.into_response(id),
        };
        state_for.send(&response).await;
        drop(guard);
    });
    let mut tasks = state.tasks.lock().unwrap_or_else(PoisonError::into_inner);
    tasks.retain(|task| !task.is_finished());
    tasks.push(task);
}

async fn handle_session_cancel(state: &Arc<ServerState>, id: Option<Value>, params: Value) {
    let result = match serde_json::from_value::<SessionCancelParams>(params) {
        Ok(params) => match session::begin_cancel(state, &params.session_id) {
            Ok(session) => {
                session::spawn_cancel_command(session);
                Ok(())
            }
            Err(error) => Err(error),
        },
        Err(error) => Err(RpcError::invalid_params(format!("invalid params: {error}"))),
    };
    match result {
        Ok(()) => {
            if let Some(id) = id {
                state.send(&jsonrpc_result(id, json!({}))).await;
            }
        }
        Err(error) => {
            if let Some(id) = id {
                state.send(&error.into_response(id)).await;
            }
        }
    }
}

async fn handle_cancel_request(state: &Arc<ServerState>, params: &Value) {
    let Ok(params) = serde_json::from_value::<CancelRequestParams>(params.clone()) else {
        return;
    };
    let Some(key) = request_id_key(&params.request_id) else {
        return;
    };
    let session_id = state
        .in_flight
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&key)
        .cloned();
    if let Some(session_id) = session_id
        && let Ok(session) = session::begin_cancel(state, &session_id)
    {
        session::spawn_cancel_command(session);
    }
}

pub(super) fn request_id_key(id: &Value) -> Option<String> {
    match id {
        Value::String(value) => Some(format!("s:{value}")),
        Value::Number(number) => {
            if let Some(value) = number.as_i64() {
                Some(format!("n:{value}"))
            } else if let Some(value) = number.as_u64() {
                Some(format!("n:{value}"))
            } else {
                let value = number.as_f64()?;
                if value.is_finite()
                    && value.fract() == 0.0
                    && value >= i64::MIN as f64
                    && value <= i64::MAX as f64
                {
                    Some(format!("n:{}", value as i64))
                } else {
                    Some(format!("f:{:016x}", value.to_bits()))
                }
            }
        }
        _ => None,
    }
}

/// Removes an in-flight request entry when its task ends, including by abort.
struct InFlightGuard {
    state: Arc<ServerState>,
    key: String,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.state
            .in_flight
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.key);
    }
}

impl RpcError {
    fn into_response(self, id: Value) -> Value {
        let mut error = json!({
            "code": self.code,
            "message": self.message,
        });
        if let Some(data) = self.data {
            error["data"] = data;
        }
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": error,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rpc_errors_serialize_as_jsonrpc_error_responses() {
        let response = RpcError::invalid_params("bad cwd").into_response(json!(7));
        assert_eq!(
            response,
            json!({
                "jsonrpc": "2.0",
                "id": 7,
                "error": { "code": -32602, "message": "bad cwd" }
            })
        );
    }

    #[test]
    fn request_id_keys_canonicalize_numbers_and_keep_strings_distinct() {
        assert_eq!(request_id_key(&json!(1)), Some("n:1".to_string()));
        assert_eq!(request_id_key(&json!(1.0)), Some("n:1".to_string()));
        assert_eq!(request_id_key(&json!(1)), request_id_key(&json!(1.0)));
        assert_ne!(request_id_key(&json!(1)), request_id_key(&json!("1")));
        assert_eq!(request_id_key(&Value::Null), None);
        assert_eq!(request_id_key(&json!(true)), None);
    }

    #[test]
    fn rpc_errors_with_data_serialize_the_data_field() {
        let response =
            RpcError::new(-32900, "cost budget exhausted").with_data(json!({ "spent_usd": 0.75 }));
        assert_eq!(
            response.into_response(json!(4)),
            json!({
                "jsonrpc": "2.0",
                "id": 4,
                "error": {
                    "code": -32900,
                    "message": "cost budget exhausted",
                    "data": { "spent_usd": 0.75 }
                }
            })
        );
    }
}
