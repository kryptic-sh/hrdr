//! Agent Client Protocol (ACP) v1 stdio transport and protocol client.
//!
//! Speaks newline-delimited JSON-RPC 2.0 over stdio to any ACP-compatible agent
//! binary (`agy acp`, `opencode acp`, `gemini --acp`, `claude-agent-acp`,
//! `codex-acp`, or a custom command).

pub(crate) mod mcp_bridge;
pub mod protocol;
pub(crate) mod session;

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsStr;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex as AsyncMutex, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::timeout;

pub use protocol::{
    ACP_LINE_MAX_BYTES, ACP_PROTOCOL_VERSION, AcpCommandInfo, AcpError, AcpModeInfo, AcpModelInfo,
    AcpProbeResult, AcpServerSpec, AcpUsage, AgentInfo, ClientInfo, ContentBlock,
    DEFAULT_ACP_INIT_TIMEOUT, DEFAULT_ACP_PROBE_TIMEOUT, InitializeParams, InitializeResult,
    JsonRpcError, PermissionOption, PermissionOptionKind, PermissionOutcome,
    PermissionRequestParams, PermissionResponse, SessionCancelParams, SessionLoadParams,
    SessionLoadResult, SessionModeState, SessionModelState, SessionNewParams, SessionNewResult,
    SessionPromptParams, SessionPromptResult, SessionResumeParams, SessionSetModeParams,
    SessionSetModelParams, SessionUpdate, SessionUpdateNotification,
};

type BoxWriter = Box<dyn AsyncWrite + Unpin + Send>;
type SharedWriter = Arc<AsyncMutex<BoxWriter>>;

enum IncomingEvent {
    Update(SessionUpdateNotification),
    PermissionRequest {
        id: Value,
        params: PermissionRequestParams,
    },
}

#[derive(Clone)]
enum ClosedReason {
    LineTooLong { max_bytes: usize },
    Eof,
    Io(String),
}

impl ClosedReason {
    fn to_error(&self) -> AcpError {
        match self {
            Self::LineTooLong { max_bytes } => AcpError::LineTooLong {
                max_bytes: *max_bytes,
            },
            Self::Eof => AcpError::TransportClosed("EOF from ACP server".to_string()),
            Self::Io(msg) => AcpError::TransportClosed(msg.clone()),
        }
    }
}

#[derive(Default)]
struct PendingState {
    closed: Option<ClosedReason>,
    waiters: HashMap<u64, oneshot::Sender<Result<Value, AcpError>>>,
}

type SharedPending = Arc<Mutex<PendingState>>;
type SharedEventSink = Arc<Mutex<Option<mpsc::UnboundedSender<IncomingEvent>>>>;

/// Guard that clears the active prompt event sink on drop (including early
/// returns or task cancellation).
struct EventSinkGuard {
    sink: SharedEventSink,
}

impl Drop for EventSinkGuard {
    fn drop(&mut self) {
        let mut guard = self
            .sink
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = None;
    }
}

/// Asynchronous ACP v1 JSON-RPC 2.0 client over stdio (or any `AsyncBufRead` /
/// `AsyncWrite` transport).
///
/// All RPC methods take `&self`, so callers can share an `Arc<AcpClient>` and
/// send [`AcpClient::session_cancel`] concurrently while
/// [`AcpClient::session_prompt`] is in flight.
pub struct AcpClient {
    writer: SharedWriter,
    next_id: AtomicU64,
    pending: SharedPending,
    event_sink: SharedEventSink,
    prompt_lock: AsyncMutex<()>,
    reader_task: Mutex<Option<JoinHandle<()>>>,
    child: Mutex<Option<Child>>,
}

impl AcpClient {
    /// Create an ACP client over an arbitrary buffered reader and writer pair
    /// (useful for in-memory tests over `tokio::io::duplex`).
    pub fn from_io<R, W>(reader: R, writer: W) -> Self
    where
        R: AsyncBufRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        Self::from_io_inner(reader, writer, None)
    }

    /// Spawn an ACP server subprocess directly (no shell interpolation) and
    /// attach a client to its `stdin` and `stdout`.
    ///
    /// `stderr` is redirected to null so a verbose child never blocks on a full
    /// pipe buffer, and `kill_on_drop(true)` ensures the subprocess is cleaned
    /// up if the client is dropped.
    pub fn spawn(spec: &AcpServerSpec, cwd: &Path) -> io::Result<Self> {
        let mut cmd = Command::new(&spec.command);
        cmd.args(&spec.args)
            .current_dir(cwd)
            .envs(&spec.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut child = cmd.spawn()?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("ACP child process missing piped stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("ACP child process missing piped stdout"))?;
        Ok(Self::from_io_inner(
            BufReader::new(stdout),
            stdin,
            Some(child),
        ))
    }

    fn from_io_inner<R, W>(reader: R, writer: W, child: Option<Child>) -> Self
    where
        R: AsyncBufRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let writer: SharedWriter = Arc::new(AsyncMutex::new(Box::new(writer)));
        let pending: SharedPending = Arc::new(Mutex::new(PendingState::default()));
        let event_sink: SharedEventSink = Arc::new(Mutex::new(None));

        let reader_handle = tokio::spawn(reader_loop(
            reader,
            Arc::clone(&writer),
            Arc::clone(&pending),
            Arc::clone(&event_sink),
        ));

        Self {
            writer,
            next_id: AtomicU64::new(1),
            pending,
            event_sink,
            prompt_lock: AsyncMutex::new(()),
            reader_task: Mutex::new(Some(reader_handle)),
            child: Mutex::new(child),
        }
    }

    /// Perform the ACP `initialize` handshake.
    pub async fn initialize(&self) -> Result<InitializeResult, AcpError> {
        let params = InitializeParams {
            protocol_version: ACP_PROTOCOL_VERSION,
            client_capabilities: json!({}),
            client_info: ClientInfo {
                name: "hrdr".to_string(),
                version: env!("CARGO_PKG_VERSION").to_string(),
            },
        };
        timeout(DEFAULT_ACP_INIT_TIMEOUT, self.call("initialize", &params))
            .await
            .map_err(|_| AcpError::Timeout {
                operation: "initialize",
                duration: DEFAULT_ACP_INIT_TIMEOUT,
            })?
    }

    /// Create a new ACP session rooted at `cwd`.
    pub async fn session_new(&self, cwd: &Path) -> Result<SessionNewResult, AcpError> {
        self.session_new_with_options(cwd, Vec::new(), None).await
    }

    /// Create a new ACP session rooted at `cwd`, attaching `mcp_servers` and
    /// optional protocol extension `_meta`.
    pub async fn session_new_with_options(
        &self,
        cwd: &Path,
        mcp_servers: Vec<Value>,
        meta: Option<Value>,
    ) -> Result<SessionNewResult, AcpError> {
        let params = SessionNewParams {
            cwd: cwd.to_string_lossy().into_owned(),
            mcp_servers,
            meta,
        };
        self.call("session/new", &params).await
    }

    /// Load an existing ACP session rooted at `cwd` via `session/load`.
    ///
    /// Per the ACP specification, servers may replay prior history as
    /// `session/update` notifications while `session/load` is in flight.
    /// Because no `session/prompt` event sink is attached during this call,
    /// `reader_loop` drops those replay notifications cleanly so `hrdr`'s
    /// already-loaded local transcript is not duplicated.
    pub async fn session_load(
        &self,
        session_id: &str,
        cwd: &Path,
    ) -> Result<SessionLoadResult, AcpError> {
        self.session_load_with_mcp(session_id, cwd, Vec::new())
            .await
    }

    /// Load an existing ACP session rooted at `cwd` via `session/load`,
    /// attaching `mcp_servers`.
    pub async fn session_load_with_mcp(
        &self,
        session_id: &str,
        cwd: &Path,
        mcp_servers: Vec<Value>,
    ) -> Result<SessionLoadResult, AcpError> {
        let params = SessionLoadParams {
            session_id: session_id.to_string(),
            cwd: cwd.to_string_lossy().into_owned(),
            mcp_servers,
        };
        let result: Option<SessionLoadResult> = self.call("session/load", &params).await?;
        Ok(result.unwrap_or_default())
    }

    /// Resume an existing ACP session rooted at `cwd` via `session/resume`
    /// without replaying prior history.
    pub async fn session_resume(
        &self,
        session_id: &str,
        cwd: &Path,
    ) -> Result<SessionLoadResult, AcpError> {
        self.session_resume_with_mcp(session_id, cwd, Vec::new())
            .await
    }

    /// Resume an existing ACP session rooted at `cwd` via `session/resume`
    /// without replaying prior history, attaching `mcp_servers`.
    pub async fn session_resume_with_mcp(
        &self,
        session_id: &str,
        cwd: &Path,
        mcp_servers: Vec<Value>,
    ) -> Result<SessionLoadResult, AcpError> {
        let params = SessionResumeParams {
            session_id: session_id.to_string(),
            cwd: cwd.to_string_lossy().into_owned(),
            mcp_servers,
        };
        let result: Option<SessionLoadResult> = self.call("session/resume", &params).await?;
        Ok(result.unwrap_or_default())
    }

    /// Select the active model for an existing ACP session.
    pub async fn session_set_model(
        &self,
        session_id: &str,
        model_id: &str,
    ) -> Result<(), AcpError> {
        let params = SessionSetModelParams {
            session_id: session_id.to_string(),
            model_id: model_id.to_string(),
        };
        let _: Value = self.call("session/set_model", &params).await?;
        Ok(())
    }

    /// Select the active mode for an existing ACP session.
    pub async fn session_set_mode(&self, session_id: &str, mode_id: &str) -> Result<(), AcpError> {
        let params = SessionSetModeParams {
            session_id: session_id.to_string(),
            mode_id: mode_id.to_string(),
        };
        let _: Value = self.call("session/set_mode", &params).await?;
        Ok(())
    }

    /// Send a `session/prompt` request and stream incoming `session/update`
    /// notifications and bidirectional `session/request_permission` requests
    /// until the agent completes the turn.
    ///
    /// While `session_prompt` is in flight, another task may call
    /// [`AcpClient::session_cancel`] on the same client to request cancellation.
    pub async fn session_prompt<F, P, PFut>(
        &self,
        session_id: &str,
        prompt: Vec<ContentBlock>,
        mut on_update: F,
        mut on_permission: P,
    ) -> Result<SessionPromptResult, AcpError>
    where
        F: FnMut(SessionUpdateNotification),
        P: FnMut(PermissionRequestParams) -> PFut,
        PFut: Future<Output = PermissionOutcome>,
    {
        let _prompt_guard = self.prompt_lock.lock().await;
        let (tx, mut rx) = mpsc::unbounded_channel();
        {
            let mut sink = self
                .event_sink
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *sink = Some(tx);
        }
        let _sink_guard = EventSinkGuard {
            sink: Arc::clone(&self.event_sink),
        };

        let params = SessionPromptParams {
            session_id: session_id.to_string(),
            prompt,
        };
        let mut response_rx = self.start_request("session/prompt", &params).await?;

        let raw_result = loop {
            tokio::select! {
                biased;
                maybe_event = rx.recv() => {
                    match maybe_event {
                        Some(IncomingEvent::Update(notification)) => {
                            on_update(notification);
                        }
                        Some(IncomingEvent::PermissionRequest { id, params }) => {
                            let perm_fut = on_permission(params);
                            tokio::pin!(perm_fut);
                            let outcome = tokio::select! {
                                outcome = &mut perm_fut => outcome,
                                resp = &mut response_rx => {
                                    drain_trailing_updates(&mut rx, &self.writer, &mut on_update).await;
                                    break resp.map_err(|_| {
                                        AcpError::TransportClosed("ACP reader task exited".to_string())
                                    })??;
                                }
                            };
                            let reply = jsonrpc_result(id, serde_json::to_value(PermissionResponse { outcome })?);
                            write_json_line_shared(&self.writer, &reply).await?;
                        }
                        None => {
                            // Reader exited; await the oneshot to retrieve the exact terminal error.
                            break response_rx.await.map_err(|_| {
                                AcpError::TransportClosed("ACP reader task exited".to_string())
                            })??;
                        }
                    }
                }
                resp = &mut response_rx => {
                    // Drain any updates already queued before the prompt response arrived.
                    drain_trailing_updates(&mut rx, &self.writer, &mut on_update).await;
                    break resp.map_err(|_| {
                        AcpError::TransportClosed("ACP reader task exited".to_string())
                    })??;
                }
            }
        };

        let result: SessionPromptResult = serde_json::from_value(raw_result)?;
        Ok(result)
    }

    /// Send a `session/cancel` JSON-RPC notification (no `id` field) to cancel
    /// an in-flight turn.
    pub async fn session_cancel(&self, session_id: &str) -> Result<(), AcpError> {
        let params = SessionCancelParams {
            session_id: session_id.to_string(),
        };
        let frame = json!({
            "jsonrpc": "2.0",
            "method": "session/cancel",
            "params": params,
        });
        write_json_line_shared(&self.writer, &frame).await
    }

    /// Shut down the client, closing the transport and terminating any spawned
    /// child process cleanly.
    pub async fn shutdown(self) {
        if let Some(handle) = self
            .reader_task
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            handle.abort();
        }
        {
            let mut writer = self.writer.lock().await;
            let _ = writer.shutdown().await;
        }
        let child = self
            .child
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(mut child) = child {
            let _ = child.kill().await;
        }
    }

    async fn call<P: Serialize, R: DeserializeOwned>(
        &self,
        method: &str,
        params: &P,
    ) -> Result<R, AcpError> {
        let rx = self.start_request(method, params).await?;
        let raw = rx
            .await
            .map_err(|_| AcpError::TransportClosed("ACP reader task exited".to_string()))??;
        let parsed: R = serde_json::from_value(raw)?;
        Ok(parsed)
    }

    async fn start_request<P: Serialize>(
        &self,
        method: &str,
        params: &P,
    ) -> Result<oneshot::Receiver<Result<Value, AcpError>>, AcpError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            let mut state = self
                .pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(reason) = &state.closed {
                return Err(reason.to_error());
            }
            state.waiters.insert(id, tx);
        }

        let frame = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        if let Err(err) = write_json_line_shared(&self.writer, &frame).await {
            let mut state = self
                .pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.waiters.remove(&id);
            return Err(err);
        }
        Ok(rx)
    }
}

impl Drop for AcpClient {
    fn drop(&mut self) {
        if let Some(handle) = self
            .reader_task
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            handle.abort();
        }
        if let Some(mut child) = self
            .child
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            let _ = child.start_kill();
        }
    }
}

async fn reader_loop<R: AsyncBufRead + Unpin>(
    mut reader: R,
    writer: SharedWriter,
    pending: SharedPending,
    event_sink: SharedEventSink,
) {
    let mut line = Vec::new();
    let close_reason = loop {
        line.clear();
        match read_bounded_line(&mut reader, &mut line, ACP_LINE_MAX_BYTES).await {
            Ok(0) => break ClosedReason::Eof,
            Ok(_) => {}
            Err(AcpError::LineTooLong { max_bytes }) => {
                break ClosedReason::LineTooLong { max_bytes };
            }
            Err(err) => break ClosedReason::Io(err.to_string()),
        }

        let Ok(text) = std::str::from_utf8(&line) else {
            continue;
        };
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(text) else {
            continue;
        };
        let Some(obj) = msg.as_object() else {
            continue;
        };

        let id = obj.get("id").filter(|v| !v.is_null()).cloned();
        let method = obj.get("method").and_then(Value::as_str);

        match (id, method) {
            // Response to a client -> agent request.
            (Some(id_val), None) => {
                if let Some(req_id) = id_val.as_u64() {
                    let outcome = if let Some(err_val) = obj.get("error") {
                        match serde_json::from_value::<JsonRpcError>(err_val.clone()) {
                            Ok(rpc_err) => Err(AcpError::Rpc(rpc_err)),
                            Err(parse_err) => Err(AcpError::Protocol(format!(
                                "malformed JSON-RPC error object: {parse_err}"
                            ))),
                        }
                    } else if let Some(result_val) = obj.get("result") {
                        Ok(result_val.clone())
                    } else {
                        Err(AcpError::Protocol(
                            "JSON-RPC response missing both `result` and `error`".to_string(),
                        ))
                    };

                    let waiter = {
                        let mut state = pending
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        state.waiters.remove(&req_id)
                    };
                    if let Some(tx) = waiter {
                        let _ = tx.send(outcome);
                    }
                }
            }
            // Incoming agent -> client request (has both `id` and `method`).
            (Some(id_val), Some("session/request_permission")) => {
                let params_val = obj.get("params").cloned().unwrap_or_else(|| json!({}));
                match serde_json::from_value::<PermissionRequestParams>(params_val) {
                    Ok(params) => {
                        let sent = {
                            let guard = event_sink
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            guard
                                .as_ref()
                                .and_then(|tx| {
                                    tx.send(IncomingEvent::PermissionRequest {
                                        id: id_val.clone(),
                                        params,
                                    })
                                    .ok()
                                })
                                .is_some()
                        };
                        if !sent {
                            let reply = jsonrpc_result(
                                id_val,
                                json!({ "outcome": { "outcome": "cancelled" } }),
                            );
                            let writer_clone = Arc::clone(&writer);
                            tokio::spawn(async move {
                                let _ = write_json_line_shared(&writer_clone, &reply).await;
                            });
                        }
                    }
                    Err(err) => {
                        let reply =
                            jsonrpc_error(id_val, -32602, &format!("invalid params: {err}"));
                        let writer_clone = Arc::clone(&writer);
                        tokio::spawn(async move {
                            let _ = write_json_line_shared(&writer_clone, &reply).await;
                        });
                    }
                }
            }
            (Some(id_val), Some(other_method)) => {
                let reply =
                    jsonrpc_error(id_val, -32601, &format!("method not found: {other_method}"));
                let writer_clone = Arc::clone(&writer);
                tokio::spawn(async move {
                    let _ = write_json_line_shared(&writer_clone, &reply).await;
                });
            }
            // Incoming agent -> client notification (no `id`).
            (None, Some("session/update")) => {
                if let Some(params_val) = obj.get("params").cloned()
                    && let Ok(notification) =
                        serde_json::from_value::<SessionUpdateNotification>(params_val)
                {
                    let guard = event_sink
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if let Some(tx) = guard.as_ref() {
                        let _ = tx.send(IncomingEvent::Update(notification));
                    }
                }
            }
            _ => {}
        }
    };

    // Fail all in-flight requests with the terminal reason and mark closed.
    let waiters: Vec<_> = {
        let mut state = pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.closed = Some(close_reason.clone());
        state.waiters.drain().map(|(_, tx)| tx).collect()
    };
    for tx in waiters {
        let _ = tx.send(Err(close_reason.to_error()));
    }
    // Drop any active event sink sender so an awaiting `session_prompt` wakes up.
    {
        let mut sink = event_sink
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *sink = None;
    }
}

async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> Result<usize, AcpError> {
    let mut total = 0usize;
    loop {
        let available = reader.fill_buf().await.map_err(AcpError::Io)?;
        if available.is_empty() {
            return Ok(total);
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let chunk_len = pos + 1;
            if total.saturating_add(chunk_len) > max_bytes {
                return Err(AcpError::LineTooLong { max_bytes });
            }
            buf.extend_from_slice(&available[..chunk_len]);
            reader.consume(chunk_len);
            total += chunk_len;
            return Ok(total);
        }
        let chunk_len = available.len();
        if total.saturating_add(chunk_len) > max_bytes {
            return Err(AcpError::LineTooLong { max_bytes });
        }
        buf.extend_from_slice(available);
        reader.consume(chunk_len);
        total += chunk_len;
    }
}

async fn drain_trailing_updates<F>(
    rx: &mut mpsc::UnboundedReceiver<IncomingEvent>,
    writer: &SharedWriter,
    on_update: &mut F,
) where
    F: FnMut(SessionUpdateNotification),
{
    while let Ok(event) = rx.try_recv() {
        match event {
            IncomingEvent::Update(notification) => on_update(notification),
            IncomingEvent::PermissionRequest { id, .. } => {
                let reply = jsonrpc_result(id, json!({ "outcome": { "outcome": "cancelled" } }));
                let _ = write_json_line_shared(writer, &reply).await;
            }
        }
    }
}

async fn write_json_line_shared(writer: &SharedWriter, value: &Value) -> Result<(), AcpError> {
    let mut bytes = serde_json::to_vec(value)?;
    bytes.push(b'\n');
    let mut guard = writer.lock().await;
    guard.write_all(&bytes).await?;
    guard.flush().await?;
    Ok(())
}

fn jsonrpc_result(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn jsonrpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message,
        },
    })
}

/// Built-in ACP server presets supported out of the box.
pub fn builtin_acp_presets() -> Vec<AcpServerSpec> {
    #[cfg(windows)]
    let command_code_bin = "cmdc";
    #[cfg(not(windows))]
    let command_code_bin = "cmd";

    vec![
        AcpServerSpec {
            name: "agy".to_string(),
            command: "agy".to_string(),
            args: vec!["acp".to_string()],
            env: BTreeMap::new(),
        },
        AcpServerSpec {
            name: "opencode-acp".to_string(),
            command: "opencode".to_string(),
            args: vec!["acp".to_string()],
            env: BTreeMap::new(),
        },
        AcpServerSpec {
            name: "gemini-acp".to_string(),
            command: "gemini".to_string(),
            args: vec!["--acp".to_string()],
            env: BTreeMap::new(),
        },
        AcpServerSpec {
            name: "claude-acp".to_string(),
            command: "claude-agent-acp".to_string(),
            args: Vec::new(),
            env: BTreeMap::new(),
        },
        AcpServerSpec {
            name: "codex-acp".to_string(),
            command: "codex-acp".to_string(),
            args: Vec::new(),
            env: BTreeMap::new(),
        },
        AcpServerSpec {
            name: "command-code-acp".to_string(),
            command: command_code_bin.to_string(),
            args: vec!["acp".to_string()],
            env: BTreeMap::new(),
        },
    ]
}

/// Return the subset of [`builtin_acp_presets`] whose executables are found on
/// the current process `PATH`.
pub fn detect_installed_acp_presets() -> Vec<AcpServerSpec> {
    detect_installed_acp_presets_in_path(std::env::var_os("PATH").as_deref())
}

/// Return the subset of [`builtin_acp_presets`] whose executables are found in
/// `path` (pure helper testable with a custom `PATH`).
pub fn detect_installed_acp_presets_in_path(path: Option<&OsStr>) -> Vec<AcpServerSpec> {
    let Some(path) = path.filter(|p| !p.is_empty()) else {
        return Vec::new();
    };
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    builtin_acp_presets()
        .into_iter()
        .filter(|spec| which::which_in(&spec.command, Some(path), &cwd).is_ok())
        .collect()
}

/// Probe an already-connected [`AcpClient`] by running `initialize` and
/// `session/new` within `timeout_duration`.
pub async fn probe_acp_client(
    client: &AcpClient,
    cwd: &Path,
    timeout_duration: Duration,
) -> Result<AcpProbeResult, AcpError> {
    timeout(timeout_duration, async {
        let init = client.initialize().await?;
        let session = client.session_new(cwd).await?;
        let (current_model_id, available_models) = match session.models {
            Some(models) => (models.current_model_id, models.available_models),
            None => (None, Vec::new()),
        };
        let (current_mode_id, available_modes) = match session.modes {
            Some(modes) => (modes.current_mode_id, modes.available_modes),
            None => (None, Vec::new()),
        };
        Ok(AcpProbeResult {
            agent_info: init.agent_info,
            current_model_id,
            available_models,
            current_mode_id,
            available_modes,
        })
    })
    .await
    .map_err(|_| AcpError::Timeout {
        operation: "probe",
        duration: timeout_duration,
    })?
}

/// Spawn an ACP server, run `initialize` + `session/new` to discover its
/// advertised models and modes, and shut down cleanly within `timeout_duration`.
pub async fn probe_acp_models(
    spec: &AcpServerSpec,
    cwd: &Path,
    timeout_duration: Duration,
) -> Result<AcpProbeResult, AcpError> {
    let client = AcpClient::spawn(spec, cwd)?;
    let result = probe_acp_client(&client, cwd, timeout_duration).await;
    client.shutdown().await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, duplex};

    fn make_duplex_pair() -> (
        AcpClient,
        BufReader<tokio::io::ReadHalf<DuplexStream>>,
        tokio::io::WriteHalf<DuplexStream>,
    ) {
        // Two duplex channels: client->server and server->client.
        let (c2s_client, c2s_server) = duplex(64 * 1024);
        let (s2c_server, s2c_client) = duplex(64 * 1024);
        let client = AcpClient::from_io(BufReader::new(s2c_client), c2s_client);
        let (server_read, _) = tokio::io::split(c2s_server);
        let (_, server_write) = tokio::io::split(s2c_server);
        (client, BufReader::new(server_read), server_write)
    }

    async fn read_json_line<R: AsyncBufRead + Unpin>(reader: &mut R) -> Option<Value> {
        let mut line = String::new();
        let n = reader.read_line(&mut line).await.expect("read line");
        if n == 0 {
            return None;
        }
        Some(serde_json::from_str(line.trim()).expect("valid json"))
    }

    async fn send_json_line<W: AsyncWrite + Unpin>(writer: &mut W, value: &Value) {
        let mut bytes = serde_json::to_vec(value).expect("serialize json");
        bytes.push(b'\n');
        writer.write_all(&bytes).await.expect("write line");
        writer.flush().await.expect("flush");
    }

    #[tokio::test]
    async fn initialize_session_new_and_set_model_round_trip() {
        let (client, mut server_in, mut server_out) = make_duplex_pair();

        let server = tokio::spawn(async move {
            // 1. initialize
            let req = read_json_line(&mut server_in).await.expect("init req");
            assert_eq!(req["method"], "initialize");
            assert_eq!(req["params"]["protocolVersion"], ACP_PROTOCOL_VERSION);
            assert_eq!(req["params"]["clientInfo"]["name"], "hrdr");
            send_json_line(
                &mut server_out,
                &json!({
                    "jsonrpc": "2.0",
                    "id": req["id"],
                    "result": {
                        "protocolVersion": 1,
                        "agentCapabilities": { "loadSession": true },
                        "agentInfo": { "name": "fake-acp", "version": "0.1.0" },
                        "authMethods": [],
                        "_meta": { "vendorExtension": true }
                    }
                }),
            )
            .await;

            // 2. session/new
            let req = read_json_line(&mut server_in).await.expect("session/new");
            assert_eq!(req["method"], "session/new");
            assert_eq!(req["params"]["cwd"], "/tmp/project");
            assert_eq!(req["params"]["mcpServers"], json!([]));
            send_json_line(
                &mut server_out,
                &json!({
                    "jsonrpc": "2.0",
                    "id": req["id"],
                    "result": {
                        "sessionId": "sess-42",
                        "models": {
                            "currentModelId": "gemini-4-neon-high",
                            "availableModels": [
                                {
                                    "modelId": "gemini-4-neon-high",
                                    "name": "Gemini 4 Neon High",
                                    "description": "High reasoning"
                                },
                                {
                                    "modelId": "gemini-4-hydrogen",
                                    "name": "Gemini 4 Hydrogen"
                                }
                            ]
                        },
                        "modes": {
                            "currentModeId": "default",
                            "availableModes": [
                                { "id": "default", "name": "Default" }
                            ]
                        }
                    }
                }),
            )
            .await;

            // 3. session/set_model
            let req = read_json_line(&mut server_in)
                .await
                .expect("session/set_model");
            assert_eq!(req["method"], "session/set_model");
            assert_eq!(req["params"]["sessionId"], "sess-42");
            assert_eq!(req["params"]["modelId"], "gemini-4-hydrogen");
            send_json_line(
                &mut server_out,
                &json!({
                    "jsonrpc": "2.0",
                    "id": req["id"],
                    "result": {}
                }),
            )
            .await;
        });

        let init = client.initialize().await.expect("initialize");
        assert_eq!(init.protocol_version, 1);
        assert_eq!(
            init.agent_info.as_ref().map(|a| a.name.as_str()),
            Some("fake-acp")
        );

        let session = client
            .session_new(Path::new("/tmp/project"))
            .await
            .expect("session_new");
        assert_eq!(session.session_id, "sess-42");
        let models = session.models.expect("models present");
        assert_eq!(
            models.current_model_id.as_deref(),
            Some("gemini-4-neon-high")
        );
        assert_eq!(models.available_models.len(), 2);
        assert_eq!(models.available_models[1].model_id, "gemini-4-hydrogen");

        client
            .session_set_model("sess-42", "gemini-4-hydrogen")
            .await
            .expect("session_set_model");

        client.shutdown().await;
        server.await.expect("server task");
    }

    #[tokio::test]
    async fn probe_acp_client_extracts_agent_info_models_and_modes() {
        let (client, mut server_in, mut server_out) = make_duplex_pair();

        let server = tokio::spawn(async move {
            let init_req = read_json_line(&mut server_in).await.expect("init");
            send_json_line(
                &mut server_out,
                &json!({
                    "jsonrpc": "2.0",
                    "id": init_req["id"],
                    "result": {
                        "protocolVersion": 1,
                        "agentInfo": { "name": "agy", "version": "1.2.3" }
                    }
                }),
            )
            .await;

            let new_req = read_json_line(&mut server_in).await.expect("session/new");
            send_json_line(
                &mut server_out,
                &json!({
                    "jsonrpc": "2.0",
                    "id": new_req["id"],
                    "result": {
                        "sessionId": "probe-1",
                        "models": {
                            "currentModelId": "m-1",
                            "availableModels": [{ "modelId": "m-1", "name": "Model 1" }]
                        }
                    }
                }),
            )
            .await;
        });

        let probed = probe_acp_client(&client, Path::new("/tmp"), Duration::from_secs(5))
            .await
            .expect("probe");
        assert_eq!(
            probed.agent_info.as_ref().map(|a| a.name.as_str()),
            Some("agy")
        );
        assert_eq!(probed.current_model_id.as_deref(), Some("m-1"));
        assert_eq!(probed.available_models.len(), 1);
        assert!(probed.available_modes.is_empty());

        client.shutdown().await;
        server.await.expect("server task");
    }

    #[tokio::test]
    async fn session_prompt_streams_updates_and_ignores_unknown_variants() {
        let (client, mut server_in, mut server_out) = make_duplex_pair();

        let server = tokio::spawn(async move {
            let req = read_json_line(&mut server_in).await.expect("prompt req");
            assert_eq!(req["method"], "session/prompt");
            assert_eq!(req["params"]["sessionId"], "sess-1");
            assert_eq!(req["params"]["prompt"][0]["type"], "text");
            assert_eq!(req["params"]["prompt"][0]["text"], "hello");
            assert_eq!(req["params"]["prompt"][1]["type"], "image");
            assert_eq!(req["params"]["prompt"][1]["mimeType"], "image/png");

            let updates = vec![
                json!({
                    "sessionId": "sess-1",
                    "update": {
                        "sessionUpdate": "agent_thought_chunk",
                        "content": { "type": "text", "text": "thinking..." }
                    }
                }),
                json!({
                    "sessionId": "sess-1",
                    "update": {
                        "sessionUpdate": "tool_call",
                        "toolCallId": "tc-1",
                        "title": "Read file",
                        "kind": "read",
                        "status": "in_progress",
                        "rawInput": { "path": "Cargo.toml" }
                    }
                }),
                json!({
                    "sessionId": "sess-1",
                    "update": {
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": "tc-1",
                        "status": "completed",
                        "rawOutput": { "lines": 42 }
                    }
                }),
                json!({
                    "sessionId": "sess-1",
                    "update": {
                        "sessionUpdate": "future_vendor_event",
                        "arbitrary": [1, 2, 3]
                    }
                }),
                json!({
                    "sessionId": "sess-1",
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "All done!" }
                    }
                }),
            ];

            for params in updates {
                send_json_line(
                    &mut server_out,
                    &json!({
                        "jsonrpc": "2.0",
                        "method": "session/update",
                        "params": params
                    }),
                )
                .await;
            }

            send_json_line(
                &mut server_out,
                &json!({
                    "jsonrpc": "2.0",
                    "id": req["id"],
                    "result": {
                        "stopReason": "end_turn",
                        "_meta": { "tokens": 123 }
                    }
                }),
            )
            .await;
        });

        let mut received = Vec::new();
        let result = client
            .session_prompt(
                "sess-1",
                vec![
                    ContentBlock::text("hello"),
                    ContentBlock::image("AAAA", "image/png"),
                ],
                |notif| received.push(notif.update),
                |_| async { PermissionOutcome::Cancelled },
            )
            .await
            .expect("session_prompt");

        assert_eq!(result.stop_reason, "end_turn");
        assert_eq!(received.len(), 5);
        assert!(matches!(
            &received[0],
            SessionUpdate::AgentThoughtChunk {
                content: ContentBlock::Text { text }
            } if text == "thinking..."
        ));
        assert!(matches!(
            &received[1],
            SessionUpdate::ToolCall { tool_call_id, .. } if tool_call_id == "tc-1"
        ));
        assert!(matches!(
            &received[2],
            SessionUpdate::ToolCallUpdate { tool_call_id, status, .. }
                if tool_call_id == "tc-1" && status.as_deref() == Some("completed")
        ));
        assert!(matches!(&received[3], SessionUpdate::Unknown));
        assert!(matches!(
            &received[4],
            SessionUpdate::AgentMessageChunk {
                content: ContentBlock::Text { text }
            } if text == "All done!"
        ));

        client.shutdown().await;
        server.await.expect("server task");
    }

    #[tokio::test]
    async fn session_prompt_handles_bidirectional_permission_selection() {
        let (client, mut server_in, mut server_out) = make_duplex_pair();

        let server = tokio::spawn(async move {
            let prompt_req = read_json_line(&mut server_in).await.expect("prompt");
            // Server sends a permission request mid-prompt with its own id.
            send_json_line(
                &mut server_out,
                &json!({
                    "jsonrpc": "2.0",
                    "id": "perm-99",
                    "method": "session/request_permission",
                    "params": {
                        "sessionId": "sess-p",
                        "toolCall": { "toolCallId": "tc-bash", "title": "Run tests" },
                        "options": [
                            { "optionId": "allow-1", "name": "Allow once", "kind": "allow_once" },
                            { "optionId": "reject-1", "name": "Reject", "kind": "reject_once" }
                        ]
                    }
                }),
            )
            .await;

            // Server waits for the client's JSON-RPC response to perm-99.
            let perm_resp = read_json_line(&mut server_in).await.expect("perm resp");
            assert_eq!(perm_resp["id"], "perm-99");
            assert_eq!(
                perm_resp["result"],
                json!({
                    "outcome": {
                        "outcome": "selected",
                        "optionId": "allow-1"
                    }
                })
            );

            // Now server finishes the prompt turn.
            send_json_line(
                &mut server_out,
                &json!({
                    "jsonrpc": "2.0",
                    "id": prompt_req["id"],
                    "result": { "stopReason": "end_turn" }
                }),
            )
            .await;
        });

        let result = client
            .session_prompt(
                "sess-p",
                vec![ContentBlock::text("run cargo test")],
                |_| {},
                |req| async move {
                    let allow = req
                        .options
                        .into_iter()
                        .find(|opt| opt.kind == PermissionOptionKind::AllowOnce)
                        .expect("allow_once option");
                    PermissionOutcome::Selected {
                        option_id: allow.option_id,
                    }
                },
            )
            .await
            .expect("session_prompt");

        assert_eq!(result.stop_reason, "end_turn");
        client.shutdown().await;
        server.await.expect("server task");
    }

    #[tokio::test]
    async fn session_prompt_handles_bidirectional_permission_cancellation() {
        let (client, mut server_in, mut server_out) = make_duplex_pair();

        let server = tokio::spawn(async move {
            let prompt_req = read_json_line(&mut server_in).await.expect("prompt");
            send_json_line(
                &mut server_out,
                &json!({
                    "jsonrpc": "2.0",
                    "id": 7,
                    "method": "session/request_permission",
                    "params": {
                        "sessionId": "sess-p2",
                        "toolCall": { "toolCallId": "tc-rm" },
                        "options": [
                            { "optionId": "allow-1", "name": "Allow", "kind": "allow_once" }
                        ]
                    }
                }),
            )
            .await;

            let perm_resp = read_json_line(&mut server_in).await.expect("perm resp");
            assert_eq!(perm_resp["id"], 7);
            assert_eq!(
                perm_resp["result"],
                json!({ "outcome": { "outcome": "cancelled" } })
            );

            send_json_line(
                &mut server_out,
                &json!({
                    "jsonrpc": "2.0",
                    "id": prompt_req["id"],
                    "result": { "stopReason": "end_turn" }
                }),
            )
            .await;
        });

        let result = client
            .session_prompt(
                "sess-p2",
                vec![ContentBlock::text("dangerous command")],
                |_| {},
                |_| async { PermissionOutcome::Cancelled },
            )
            .await
            .expect("session_prompt");

        assert_eq!(result.stop_reason, "end_turn");
        client.shutdown().await;
        server.await.expect("server task");
    }

    #[tokio::test]
    async fn session_cancel_concurrent_with_in_flight_prompt_cancels_turn() {
        let (client, mut server_in, mut server_out) = make_duplex_pair();
        let client = Arc::new(client);
        let (prompt_received_tx, prompt_received_rx) = oneshot::channel();

        let server = tokio::spawn(async move {
            let prompt_req = read_json_line(&mut server_in).await.expect("prompt");
            let _ = prompt_received_tx.send(());

            // Wait for the concurrent session/cancel notification.
            let cancel_notif = read_json_line(&mut server_in).await.expect("cancel");
            assert_eq!(cancel_notif["method"], "session/cancel");
            assert!(
                cancel_notif.get("id").is_none(),
                "session/cancel must be a notification with no id"
            );
            assert_eq!(cancel_notif["params"]["sessionId"], "sess-cancel");

            send_json_line(
                &mut server_out,
                &json!({
                    "jsonrpc": "2.0",
                    "id": prompt_req["id"],
                    "result": { "stopReason": "cancelled" }
                }),
            )
            .await;
        });

        let cancel_client = Arc::clone(&client);
        let canceller = tokio::spawn(async move {
            prompt_received_rx.await.expect("prompt received");
            cancel_client
                .session_cancel("sess-cancel")
                .await
                .expect("session_cancel");
        });

        let result = client
            .session_prompt(
                "sess-cancel",
                vec![ContentBlock::text("long running task")],
                |_| {},
                |_| async { PermissionOutcome::Cancelled },
            )
            .await
            .expect("cancelled prompt");

        assert_eq!(result.stop_reason, "cancelled");
        canceller.await.expect("canceller");
        server.await.expect("server task");
    }

    #[tokio::test]
    async fn oversize_jsonrpc_line_is_rejected_without_oom() {
        let (client, mut server_in, mut server_out) = make_duplex_pair();

        let server = tokio::spawn(async move {
            let _req = read_json_line(&mut server_in).await.expect("req");
            // Stream ACP_LINE_MAX_BYTES + 1 bytes with no newline.
            let chunk = vec![b'a'; 64 * 1024];
            let mut written = 0usize;
            while written <= ACP_LINE_MAX_BYTES {
                if server_out.write_all(&chunk).await.is_err() {
                    break;
                }
                written += chunk.len();
            }
            let _ = server_out.flush().await;
        });

        let err = client
            .initialize()
            .await
            .expect_err("oversize line must fail");
        assert!(
            matches!(
                err,
                AcpError::LineTooLong {
                    max_bytes: ACP_LINE_MAX_BYTES
                }
            ),
            "expected LineTooLong, got: {err}"
        );

        client.shutdown().await;
        server.await.expect("server task");
    }

    #[tokio::test]
    async fn jsonrpc_error_response_surfaces_as_structured_rpc_error() {
        let (client, mut server_in, mut server_out) = make_duplex_pair();

        let server = tokio::spawn(async move {
            let req = read_json_line(&mut server_in).await.expect("req");
            send_json_line(
                &mut server_out,
                &json!({
                    "jsonrpc": "2.0",
                    "id": req["id"],
                    "error": {
                        "code": -32001,
                        "message": "model unavailable",
                        "data": { "model": "bad-model" }
                    }
                }),
            )
            .await;
        });

        let err = client
            .session_set_model("sess-1", "bad-model")
            .await
            .expect_err("rpc error expected");
        match err {
            AcpError::Rpc(rpc) => {
                assert_eq!(rpc.code, -32001);
                assert_eq!(rpc.message, "model unavailable");
                assert_eq!(rpc.data, Some(json!({ "model": "bad-model" })));
            }
            other => panic!("expected AcpError::Rpc, got: {other}"),
        }

        client.shutdown().await;
        server.await.expect("server task");
    }

    #[test]
    fn detect_installed_acp_presets_finds_only_executables_in_path() {
        let dir = tempfile::tempdir().expect("tempdir");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            for bin in ["agy", "codex-acp"] {
                let path = dir.path().join(bin);
                std::fs::write(&path, "#!/bin/sh\n").expect("write script");
                let mut perms = std::fs::metadata(&path).expect("meta").permissions();
                perms.set_mode(0o755);
                std::fs::set_permissions(&path, perms).expect("chmod");
            }
            // Non-executable file with a preset command name must not be detected.
            let non_exec = dir.path().join("gemini");
            std::fs::write(&non_exec, "not executable").expect("write non-exec");
            let mut perms = std::fs::metadata(&non_exec).expect("meta").permissions();
            perms.set_mode(0o644);
            std::fs::set_permissions(&non_exec, perms).expect("chmod");
        }

        #[cfg(windows)]
        {
            for bin in ["agy.exe", "codex-acp.exe"] {
                let path = dir.path().join(bin);
                std::fs::write(&path, b"").expect("write dummy exe");
            }
        }

        let detected = detect_installed_acp_presets_in_path(Some(dir.path().as_os_str()));
        let names: Vec<&str> = detected.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["agy", "codex-acp"]);

        assert!(detect_installed_acp_presets_in_path(None).is_empty());
        assert!(detect_installed_acp_presets_in_path(Some(OsStr::new(""))).is_empty());
    }

    #[tokio::test]
    async fn unexpected_server_eof_mid_prompt_and_subsequent_calls_fail_with_transport_closed() {
        let (client, mut server_in, server_out) = make_duplex_pair();

        let server = tokio::spawn(async move {
            let _prompt_req = read_json_line(&mut server_in).await.expect("prompt");
            // Drop server_out immediately to simulate a crashed ACP subprocess.
            drop(server_out);
        });

        let err = client
            .session_prompt(
                "sess-eof",
                vec![ContentBlock::text("hello")],
                |_| {},
                |_| async { PermissionOutcome::Cancelled },
            )
            .await
            .expect_err("EOF mid-prompt must fail");
        assert!(
            matches!(err, AcpError::TransportClosed(_)),
            "expected TransportClosed, got: {err}"
        );

        // Subsequent RPC calls on the closed client must fail immediately.
        let followup = client
            .session_new(Path::new("/tmp"))
            .await
            .expect_err("closed client must fail");
        assert!(
            matches!(followup, AcpError::TransportClosed(_)),
            "expected TransportClosed on follow-up call, got: {followup}"
        );

        client.shutdown().await;
        server.await.expect("server task");
    }

    #[tokio::test]
    async fn unexpected_server_eof_while_permission_handler_pending_unblocks_prompt() {
        let (client, mut server_in, mut server_out) = make_duplex_pair();
        let (perm_entered_tx, perm_entered_rx) = oneshot::channel();
        let perm_entered_tx = Arc::new(Mutex::new(Some(perm_entered_tx)));

        let server = tokio::spawn(async move {
            let _prompt_req = read_json_line(&mut server_in).await.expect("prompt");
            send_json_line(
                &mut server_out,
                &json!({
                    "jsonrpc": "2.0",
                    "id": "perm-hang",
                    "method": "session/request_permission",
                    "params": {
                        "sessionId": "sess-hang",
                        "toolCall": { "toolCallId": "tc-1" },
                        "options": [
                            { "optionId": "allow-1", "name": "Allow", "kind": "allow_once" }
                        ]
                    }
                }),
            )
            .await;
            // Wait until the client is blocked inside on_permission, then crash.
            perm_entered_rx.await.expect("perm entered");
            drop(server_out);
        });

        let err = timeout(
            Duration::from_secs(5),
            client.session_prompt(
                "sess-hang",
                vec![ContentBlock::text("trigger perm")],
                |_| {},
                |_| {
                    let tx = perm_entered_tx.lock().unwrap().take();
                    async move {
                        if let Some(tx) = tx {
                            let _ = tx.send(());
                        }
                        std::future::pending::<PermissionOutcome>().await
                    }
                },
            ),
        )
        .await
        .expect("session_prompt must not hang on EOF during pending permission")
        .expect_err("EOF must return error");

        assert!(
            matches!(err, AcpError::TransportClosed(_)),
            "expected TransportClosed, got: {err}"
        );

        client.shutdown().await;
        server.await.expect("server task");
    }

    #[tokio::test]
    async fn session_cancel_while_permission_handler_pending_unblocks_prompt() {
        let (client, mut server_in, mut server_out) = make_duplex_pair();
        let client = Arc::new(client);
        let (perm_entered_tx, perm_entered_rx) = oneshot::channel();
        let perm_entered_tx = Arc::new(Mutex::new(Some(perm_entered_tx)));

        let server = tokio::spawn(async move {
            let prompt_req = read_json_line(&mut server_in).await.expect("prompt");
            send_json_line(
                &mut server_out,
                &json!({
                    "jsonrpc": "2.0",
                    "id": "perm-cancel",
                    "method": "session/request_permission",
                    "params": {
                        "sessionId": "sess-pc",
                        "toolCall": { "toolCallId": "tc-1" },
                        "options": [
                            { "optionId": "allow-1", "name": "Allow", "kind": "allow_once" }
                        ]
                    }
                }),
            )
            .await;

            // Wait for session/cancel notification, then finish prompt with cancelled.
            let cancel_notif = read_json_line(&mut server_in).await.expect("cancel");
            assert_eq!(cancel_notif["method"], "session/cancel");
            assert!(cancel_notif.get("id").is_none());

            send_json_line(
                &mut server_out,
                &json!({
                    "jsonrpc": "2.0",
                    "id": prompt_req["id"],
                    "result": { "stopReason": "cancelled" }
                }),
            )
            .await;
        });

        let cancel_client = Arc::clone(&client);
        let canceller = tokio::spawn(async move {
            perm_entered_rx.await.expect("perm entered");
            cancel_client
                .session_cancel("sess-pc")
                .await
                .expect("session_cancel");
        });

        let result = timeout(
            Duration::from_secs(5),
            client.session_prompt(
                "sess-pc",
                vec![ContentBlock::text("trigger perm")],
                |_| {},
                |_| {
                    let tx = perm_entered_tx.lock().unwrap().take();
                    async move {
                        if let Some(tx) = tx {
                            let _ = tx.send(());
                        }
                        std::future::pending::<PermissionOutcome>().await
                    }
                },
            ),
        )
        .await
        .expect("session_prompt must unblock on cancel during pending permission")
        .expect("cancelled prompt result");

        assert_eq!(result.stop_reason, "cancelled");
        canceller.await.expect("canceller");
        server.await.expect("server task");
    }

    #[test]
    fn usage_update_and_prompt_usage_parse_antigravity_schema() {
        let raw_update = json!({
            "sessionUpdate": "usage_update",
            "used": 17760,
            "size": 1048576,
            "_meta": {
                "antigravity": {
                    "turnUsage": {
                        "inputTokens": 12000,
                        "outputTokens": 500,
                        "cachedReadTokens": 5000,
                        "cachedWriteTokens": 100,
                        "thoughtTokens": 160,
                        "totalTokens": 17760
                    }
                }
            }
        });
        let update: SessionUpdate = serde_json::from_value(raw_update).expect("parse usage_update");
        assert!(matches!(
            update,
            SessionUpdate::UsageUpdate {
                used: Some(17760),
                size: Some(1048576),
                ..
            }
        ));
        let turn_usage = update
            .usage_update_turn_usage()
            .expect("turnUsage extracted");
        assert_eq!(
            turn_usage,
            AcpUsage {
                input_tokens: 12000,
                output_tokens: 500,
                cached_read_tokens: 5000,
                cached_write_tokens: 100,
                thought_tokens: 160,
                total_tokens: 17760,
            }
        );

        let raw_result = json!({
            "stopReason": "end_turn",
            "usage": {
                "inputTokens": 100,
                "outputTokens": 25,
                "totalTokens": 125
            }
        });
        let result: SessionPromptResult =
            serde_json::from_value(raw_result).expect("parse prompt result");
        assert_eq!(result.stop_reason, "end_turn");
        assert_eq!(
            result.usage,
            Some(AcpUsage {
                input_tokens: 100,
                output_tokens: 25,
                cached_read_tokens: 0,
                cached_write_tokens: 0,
                thought_tokens: 0,
                total_tokens: 125,
            })
        );
    }

    #[test]
    fn initialize_result_capability_helpers_detect_load_and_resume_support() {
        let empty = InitializeResult::default();
        assert!(!empty.supports_load_session());
        assert!(!empty.supports_resume_session());

        let load_only = InitializeResult {
            agent_capabilities: json!({
                "loadSession": true,
                "sessionCapabilities": { "resume": false }
            }),
            ..Default::default()
        };
        assert!(load_only.supports_load_session());
        assert!(!load_only.supports_resume_session());

        let resume_null = InitializeResult {
            agent_capabilities: json!({
                "loadSession": false,
                "sessionCapabilities": { "resume": null }
            }),
            ..Default::default()
        };
        assert!(!resume_null.supports_load_session());
        assert!(!resume_null.supports_resume_session());

        let resume_object = InitializeResult {
            agent_capabilities: json!({
                "loadSession": true,
                "sessionCapabilities": { "resume": {} }
            }),
            ..Default::default()
        };
        assert!(resume_object.supports_load_session());
        assert!(resume_object.supports_resume_session());

        let resume_bool = InitializeResult {
            agent_capabilities: json!({
                "sessionCapabilities": { "resume": true }
            }),
            ..Default::default()
        };
        assert!(!resume_bool.supports_load_session());
        assert!(resume_bool.supports_resume_session());
    }

    #[test]
    fn initialize_result_capability_helpers_detect_mcp_and_antigravity_append() {
        let empty = InitializeResult::default();
        assert!(!empty.supports_http_mcp());
        assert!(!empty.supports_sse_mcp());
        assert!(!empty.supports_antigravity_system_prompt_append());

        let caps_meta: InitializeResult = serde_json::from_value(json!({
            "protocolVersion": 1,
            "agentCapabilities": {
                "mcpCapabilities": { "http": true, "sse": false },
                "_meta": {
                    "antigravity": {
                        "systemPrompt": { "append": true }
                    }
                }
            }
        }))
        .expect("deserialize initialize result");
        assert!(caps_meta.supports_http_mcp());
        assert!(!caps_meta.supports_sse_mcp());
        assert!(caps_meta.supports_antigravity_system_prompt_append());

        let top_meta: InitializeResult = serde_json::from_value(json!({
            "protocolVersion": 1,
            "agentCapabilities": {
                "mcpCapabilities": { "sse": true }
            },
            "_meta": {
                "antigravity": {
                    "systemPrompt": { "append": true }
                }
            }
        }))
        .expect("deserialize initialize result with top-level _meta");
        assert!(!top_meta.supports_http_mcp());
        assert!(top_meta.supports_sse_mcp());
        assert!(top_meta.supports_antigravity_system_prompt_append());
    }

    #[tokio::test]
    async fn session_load_sends_params_drops_replay_updates_and_returns_models() {
        let (client, mut server_in, mut server_out) = make_duplex_pair();

        let server = tokio::spawn(async move {
            let req = read_json_line(&mut server_in).await.expect("load req");
            assert_eq!(req["method"], "session/load");
            assert_eq!(req["params"]["sessionId"], "sess-saved");
            assert_eq!(req["params"]["cwd"], "/tmp/project");
            assert_eq!(req["params"]["mcpServers"], json!([]));

            // Replay notification sent during session/load must be dropped cleanly.
            send_json_line(
                &mut server_out,
                &json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {
                        "sessionId": "sess-saved",
                        "update": {
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": "replayed history" }
                        }
                    }
                }),
            )
            .await;

            send_json_line(
                &mut server_out,
                &json!({
                    "jsonrpc": "2.0",
                    "id": req["id"],
                    "result": {
                        "models": {
                            "currentModelId": "model-a",
                            "availableModels": [
                                { "modelId": "model-a", "name": "Model A" }
                            ]
                        }
                    }
                }),
            )
            .await;
        });

        let loaded = client
            .session_load("sess-saved", Path::new("/tmp/project"))
            .await
            .expect("session_load succeeds");
        assert_eq!(
            loaded
                .models
                .as_ref()
                .and_then(|m| m.current_model_id.as_deref()),
            Some("model-a")
        );

        client.shutdown().await;
        server.await.expect("server task");
    }

    #[tokio::test]
    async fn session_resume_sends_params_and_accepts_empty_or_null_result() {
        let (client, mut server_in, mut server_out) = make_duplex_pair();

        let server = tokio::spawn(async move {
            let req1 = read_json_line(&mut server_in).await.expect("resume req 1");
            assert_eq!(req1["method"], "session/resume");
            assert_eq!(req1["params"]["sessionId"], "sess-r1");
            assert_eq!(req1["params"]["cwd"], "/tmp/ws");
            assert_eq!(req1["params"]["mcpServers"], json!([]));
            send_json_line(
                &mut server_out,
                &json!({
                    "jsonrpc": "2.0",
                    "id": req1["id"],
                    "result": {
                        "modes": {
                            "currentModeId": "code",
                            "availableModes": [
                                { "id": "code", "name": "Code" }
                            ]
                        }
                    }
                }),
            )
            .await;

            let req2 = read_json_line(&mut server_in).await.expect("resume req 2");
            assert_eq!(req2["method"], "session/resume");
            assert_eq!(req2["params"]["sessionId"], "sess-r2");
            send_json_line(
                &mut server_out,
                &json!({
                    "jsonrpc": "2.0",
                    "id": req2["id"],
                    "result": null
                }),
            )
            .await;
        });

        let resumed1 = client
            .session_resume("sess-r1", Path::new("/tmp/ws"))
            .await
            .expect("session_resume with modes succeeds");
        assert_eq!(
            resumed1
                .modes
                .as_ref()
                .and_then(|m| m.current_mode_id.as_deref()),
            Some("code")
        );
        assert!(resumed1.models.is_none());

        let resumed2 = client
            .session_resume("sess-r2", Path::new("/tmp/ws"))
            .await
            .expect("session_resume with null result succeeds");
        assert!(resumed2.models.is_none());
        assert!(resumed2.modes.is_none());

        client.shutdown().await;
        server.await.expect("server task");
    }

    #[tokio::test]
    async fn session_set_mode_sends_camel_case_params_and_succeeds() {
        let (client, mut server_in, mut server_out) = make_duplex_pair();

        let server = tokio::spawn(async move {
            let req = read_json_line(&mut server_in).await.expect("set_mode req");
            assert_eq!(req["method"], "session/set_mode");
            assert_eq!(req["params"]["sessionId"], "sess-mode");
            assert_eq!(req["params"]["modeId"], "plan");
            send_json_line(
                &mut server_out,
                &json!({
                    "jsonrpc": "2.0",
                    "id": req["id"],
                    "result": {}
                }),
            )
            .await;
        });

        client
            .session_set_mode("sess-mode", "plan")
            .await
            .expect("session_set_mode succeeds");

        client.shutdown().await;
        server.await.expect("server task");
    }

    #[test]
    fn available_commands_update_deserializes_commands_and_locations() {
        let note: SessionUpdateNotification = serde_json::from_value(json!({
            "sessionId": "sess-1",
            "update": {
                "sessionUpdate": "available_commands_update",
                "availableCommands": [
                    { "name": "compact", "description": "Compact context" },
                    { "name": "plan" }
                ]
            }
        }))
        .expect("deserialize available_commands_update");
        assert_eq!(
            note.update,
            SessionUpdate::AvailableCommandsUpdate {
                available_commands: vec![
                    AcpCommandInfo {
                        name: "compact".to_string(),
                        description: "Compact context".to_string(),
                    },
                    AcpCommandInfo {
                        name: "plan".to_string(),
                        description: String::new(),
                    },
                ],
            }
        );

        let tool_note: SessionUpdateNotification = serde_json::from_value(json!({
            "sessionId": "sess-1",
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "tc-loc",
                "title": "Edit file",
                "locations": [{ "path": "src/main.rs", "line": 42 }]
            }
        }))
        .expect("deserialize tool_call with locations");
        assert!(matches!(
            tool_note.update,
            SessionUpdate::ToolCall { ref locations, .. } if locations.len() == 1
        ));
    }
}
