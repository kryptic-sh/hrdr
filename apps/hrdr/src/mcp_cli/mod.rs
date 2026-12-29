//! `hrdr mcp`: a stdio MCP server translating MCP session tools onto the
//! session seam, with each session in a detached `hrdr __session serve` owner
//! (or an in-process [`hrdr_agent::SessionService`] host when Windows job
//! breakaway is refused).
//!
//! Stdout carries newline-delimited JSON-RPC 2.0 only; every diagnostic stays
//! on stderr. Requests run concurrently with stdin reading so `session_wait`
//! can be cancelled (returning its current state) without stopping the turn,
//! and `ping`/`session_status`/`session_cancel` are never blocked behind it.

mod json;
mod owners;
mod sessions;
mod tools;
mod wait;

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::{
    Arc,
    Mutex,
};
use std::time::Duration;

use hrdr_agent::session_host::{
    OwnerClient,
    SessionClient,
};
use hrdr_agent::{
    AgentConfig,
    AskPolicy,
    CommandAck,
    DEFAULT_MCP_LINGER_SECS,
    EventCursor,
    MAX_MCP_LINGER_SECS,
    MCP_SESSION_ENV,
    Narrowing,
    SessionCommand,
    SessionError,
    SessionHandle,
    SessionReport,
    SessionService,
    SessionServiceConfig,
    SessionSnapshot,
    TrustMode,
    WaitOutcome,
};
use hrdr_tools::mcp::protocol::{
    CallToolParams,
    CallToolResult,
    Content,
    InitializeParams,
    InitializeResult,
    JSONRPC_INTERNAL_ERROR,
    JSONRPC_INVALID_PARAMS,
    JSONRPC_INVALID_REQUEST,
    JSONRPC_METHOD_NOT_FOUND,
    JSONRPC_PARSE_ERROR,
    LineRead,
    MAX_MCP_MESSAGE_BYTES,
    METHOD_CANCELLED,
    METHOD_INITIALIZE,
    METHOD_INITIALIZED,
    METHOD_PING,
    METHOD_TOOLS_CALL,
    METHOD_TOOLS_LIST,
    ServerInfo,
    jsonrpc_error,
    jsonrpc_result,
    negotiate_protocol_version,
    read_bounded_line,
    skip_line,
};
use serde_json::{
    Value,
    json,
};
use tokio::io::AsyncWriteExt;

/// Refuse to start `hrdr mcp` when this process already belongs to an MCP
/// session; the inherited marker prevents unbounded recursive MCP servers.
pub(crate) fn nested_mcp_refusal(value: Option<OsString>) -> Option<anyhow::Error> {
    let value = value?;
    let text = value.to_string_lossy();
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed == "0" {
        return None;
    }
    Some(anyhow::anyhow!(
        "refusing to start `hrdr mcp` inside an MCP session ({MCP_SESSION_ENV}={trimmed}); \
         nested MCP servers are disabled"
    ))
}

/// Resolve the owner linger window, keeping `HRDR_SESSION_LINGER_SECS` as the
/// fallback for an MCP launch that left `mcp_linger_secs` at its default.
fn effective_linger_secs(configured: u64) -> u64 {
    if configured != DEFAULT_MCP_LINGER_SECS {
        return configured;
    }
    std::env::var("HRDR_SESSION_LINGER_SECS")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map(|secs| secs.min(MAX_MCP_LINGER_SECS))
        .unwrap_or(configured)
}

/// Options the CLI hands to [`run`].
pub(crate) struct McpOptions {
    pub(crate) config: AgentConfig,
    pub(crate) max_cost: Option<f64>,
    pub(crate) explicit_jail: bool,
    pub(crate) global_args: Vec<OsString>,
}

/// One session behind the MCP tools: either a detached owner reached over its
/// local IPC endpoint, or an in-process host used as the Windows fallback.
#[derive(Clone)]
pub(crate) enum SessionTarget {
    Local(SessionHandle),
    Owner(OwnerClient),
}

impl SessionTarget {
    pub(crate) async fn command(
        &self,
        command: SessionCommand,
    ) -> Result<CommandAck, SessionError> {
        match self {
            Self::Local(handle) => handle.command(command).await,
            Self::Owner(client) => SessionClient::command(client, command).await,
        }
    }

    pub(crate) async fn snapshot(&self) -> Result<SessionSnapshot, SessionError> {
        match self {
            Self::Local(handle) => Ok(handle.snapshot()),
            Self::Owner(client) => client.refresh_snapshot().await,
        }
    }

    pub(crate) async fn wait(
        &self,
        from: EventCursor,
        timeout: Duration,
    ) -> Result<WaitOutcome, SessionError> {
        match self {
            Self::Local(handle) => handle.wait(from, timeout).await,
            Self::Owner(client) => SessionClient::wait(client, from, timeout).await,
        }
    }

    pub(crate) async fn report(
        &self,
        from: Option<EventCursor>,
    ) -> Result<SessionReport, SessionError> {
        match self {
            Self::Local(handle) => Ok(handle.report(from)),
            Self::Owner(client) => client.report(from).await,
        }
    }

    pub(crate) async fn close(&self) -> Result<Vec<String>, SessionError> {
        match self {
            Self::Local(handle) => handle.close().await,
            Self::Owner(client) => SessionClient::close(client).await,
        }
    }
}

/// Shared server state: the session service, the targets this MCP server
/// exposed, the serialized stdout writer, the in-flight `session_wait`
/// cancellation senders and the per-session resume locks.
pub(crate) struct ServerState {
    pub(crate) service: Arc<SessionService>,
    pub(crate) sessions: Mutex<HashMap<SessionKey, SessionTarget>>,
    pub(crate) stdout: tokio::sync::Mutex<tokio::io::Stdout>,
    pub(crate) base_model: hrdr_agent::ModelRef,
    pub(crate) explicit_jail: bool,
    pub(crate) max_cost: Option<f64>,
    pub(crate) mcp_max_cost_total: Option<f64>,
    pub(crate) mcp_max_sessions: Option<usize>,
    pub(crate) linger_secs: u64,
    pub(crate) secrets: Vec<String>,
    pub(crate) global_args: Vec<OsString>,
    pub(crate) resume_locks: SessionResumeLocks,
    pub(crate) control: tokio::sync::Mutex<()>,
    in_flight: Mutex<HashMap<String, tokio::sync::watch::Sender<bool>>>,
}

/// Key for one live session: canonical working directory and session id.
type SessionKey = (PathBuf, String);
/// Shared map of per-session resume mutexes.
type ResumeLockMap = Arc<Mutex<HashMap<SessionKey, Arc<tokio::sync::Mutex<()>>>>>;

/// Per-session mutexes serializing concurrent `session_resume` calls.
#[derive(Clone, Default)]
pub(crate) struct SessionResumeLocks {
    locks: ResumeLockMap,
}

impl SessionResumeLocks {
    /// Take the resume lock for `key`, waiting until any earlier resume ends.
    pub(crate) async fn lock(&self, key: SessionKey) -> SessionResumeGuard {
        let mutex = {
            let mut locks = self
                .locks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            Arc::clone(
                locks
                    .entry(key.clone())
                    .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
            )
        };
        let guard = Arc::clone(&mutex).lock_owned().await;
        SessionResumeGuard {
            key,
            locks: Arc::clone(&self.locks),
            mutex,
            guard: Some(guard),
        }
    }
}

/// Held while one `session_resume` runs for a session key.
pub(crate) struct SessionResumeGuard {
    key: SessionKey,
    locks: ResumeLockMap,
    mutex: Arc<tokio::sync::Mutex<()>>,
    guard: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl Drop for SessionResumeGuard {
    fn drop(&mut self) {
        drop(self.guard.take());
        let mut locks = self
            .locks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Keep the entry while another caller has already cloned its handle;
        // removing it then would let a later caller create a second mutex.
        if locks
            .get(&self.key)
            .is_some_and(|current| Arc::ptr_eq(current, &self.mutex))
            && Arc::strong_count(&self.mutex) == 2
        {
            locks.remove(&self.key);
        }
    }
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

/// Run the MCP stdio server until stdin closes. Detached session owners keep
/// running (a later `hrdr mcp` reattaches with `session_resume`); only
/// in-process fallback sessions are shut down.
pub(crate) async fn run(options: McpOptions) -> anyhow::Result<()> {
    let McpOptions {
        mut config,
        max_cost,
        explicit_jail,
        global_args,
    } = options;
    if let Some(cost) = max_cost {
        config.max_cost = Some(cost);
    }
    let effective_max_cost = config.max_cost;
    let base_model = config.model.clone();
    // MCP sessions never get the cross-session messaging side door.
    config.narrowing = config.narrowing.merge(Narrowing {
        no_messaging: true,
        ..Default::default()
    });
    let linger_secs = effective_linger_secs(config.mcp_linger_secs);
    let mcp_max_cost_total = config.mcp_max_cost_total;
    let mcp_max_sessions = config.mcp_max_sessions;
    let secrets = hrdr_agent::secrets_from_config(&config);
    // SAFETY: this runs before any session owner or task is spawned and no
    // other thread reads the process environment concurrently. Descendants
    // (owners, shells, sub-agents, spawned MCP servers) inherit this marker.
    unsafe { std::env::set_var(MCP_SESSION_ENV, "1") };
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
        max_cost: effective_max_cost,
        mcp_max_cost_total,
        mcp_max_sessions,
        linger_secs,
        secrets,
        global_args,
        resume_locks: SessionResumeLocks::default(),
        control: tokio::sync::Mutex::new(()),
        in_flight: Mutex::new(HashMap::new()),
    });

    let result = serve(&state).await;
    // On stdin EOF detach from live owners without stopping them; the owner
    // keeps running (and lingering) for the next `hrdr mcp` to reattach.
    let targets: Vec<SessionTarget> = state
        .sessions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .drain()
        .map(|(_, target)| target)
        .collect();
    drop(targets);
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
        let outcome = outcome
            .map(|text| hrdr_agent::redact_secrets(&text, &state_for_task.secrets))
            .map_err(|text| hrdr_agent::redact_secrets(&text, &state_for_task.secrets));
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

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use super::*;

    struct LingerEnv(Option<OsString>);

    impl LingerEnv {
        fn set(value: &str) -> Self {
            let previous = std::env::var_os("HRDR_SESSION_LINGER_SECS");
            // SAFETY: callers hold the hrdr-test-support ENV_LOCK through
            // `with_test_env`, and the guard restores the value before release.
            unsafe { std::env::set_var("HRDR_SESSION_LINGER_SECS", value) };
            Self(previous)
        }
    }

    impl Drop for LingerEnv {
        fn drop(&mut self) {
            // SAFETY: see `LingerEnv::set`.
            unsafe {
                match &self.0 {
                    Some(value) => std::env::set_var("HRDR_SESSION_LINGER_SECS", value),
                    None => std::env::remove_var("HRDR_SESSION_LINGER_SECS"),
                }
            }
        }
    }

    #[test]
    fn nested_mcp_refusal_allows_empty_and_zero_and_refuses_other_values() {
        assert!(nested_mcp_refusal(None).is_none());
        for allowed in ["", "   ", "0", " 0 "] {
            assert!(
                nested_mcp_refusal(Some(OsString::from(allowed))).is_none(),
                "{allowed:?} must allow launch"
            );
        }
        for refused in ["1", " 1 ", "true", "yes"] {
            let error = nested_mcp_refusal(Some(OsString::from(refused)))
                .unwrap_or_else(|| panic!("{refused:?} must refuse launch"))
                .to_string();
            assert!(error.contains("HRDR_MCP_SESSION"), "{error}");
        }
    }

    #[test]
    fn effective_linger_secs_clamps_the_env_fallback() {
        hrdr_test_support::with_test_env(|_| {
            let guard = LingerEnv::set(&(MAX_MCP_LINGER_SECS + 100).to_string());
            let clamped = effective_linger_secs(DEFAULT_MCP_LINGER_SECS);
            drop(guard);
            assert_eq!(clamped, MAX_MCP_LINGER_SECS);

            let guard = LingerEnv::set("999999");
            let explicit = effective_linger_secs(30);
            drop(guard);
            assert_eq!(
                explicit, 30,
                "an explicit configured linger is not overridden"
            );
        });
    }
}
