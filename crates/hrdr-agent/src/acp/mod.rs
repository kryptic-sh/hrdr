//! Agent Client Protocol (ACP) v1 stdio transport and protocol client.
//!
//! Speaks newline-delimited JSON-RPC 2.0 over stdio to any ACP-compatible agent
//! binary (`agy acp`, `opencode acp`, `gemini --acp`, `claude-agent-acp`,
//! `codex-acp`, or a custom command).

pub(crate) mod cost;
pub(crate) mod mcp_bridge;
pub mod protocol;
pub mod quota;
pub mod server;
pub(crate) mod session;
pub mod stdio;
pub(crate) mod tools;

pub use mcp_bridge::{
    ACP_BRIDGE_TOKEN_ENV,
    ACP_BRIDGE_URL_ENV,
};

use std::collections::{
    BTreeMap,
    HashMap,
    HashSet,
};
use std::ffi::OsStr;
use std::future::Future;
use std::io;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{
    AtomicBool,
    AtomicU64,
    Ordering,
};
use std::sync::{
    Arc,
    Mutex,
};
use std::time::Duration;

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{
    Value,
    json,
};
use tokio::io::{
    AsyncBufRead,
    AsyncWrite,
    AsyncWriteExt,
    BufReader,
};
use tokio::process::{
    Child,
    Command,
};
use tokio::sync::{
    Mutex as AsyncMutex,
    mpsc,
    oneshot,
};
use tokio::task::JoinHandle;
use tokio::time::timeout;

use hrdr_tools::SandboxMode;
use hrdr_tools::mcp::protocol::{
    JSONRPC_INVALID_PARAMS,
    JSONRPC_METHOD_NOT_FOUND,
    jsonrpc_error,
    jsonrpc_result,
};

pub use stdio::{
    BoxWriter,
    SharedWriter,
    read_acp_line,
    write_json_line_shared,
};

pub(crate) use protocol::acp_auth_required_error;
pub use protocol::{
    ACP_AUTH_REQUIRED_CODE,
    ACP_BUDGET_EXCEEDED_CODE,
    ACP_LINE_MAX_BYTES,
    ACP_PROTOCOL_VERSION,
    AcpAuthMethod,
    AcpBilling,
    AcpBillingSource,
    AcpCommandInfo,
    AcpCommandInput,
    AcpConfigOption,
    AcpConfigOptionValue,
    AcpCost,
    AcpError,
    AcpModeInfo,
    AcpModelInfo,
    AcpProbeResult,
    AcpServerSpec,
    AcpUsage,
    AgentCapabilities,
    AgentInfo,
    AuthenticateParams,
    CancelRequestParams,
    ClientCapabilities,
    ClientInfo,
    ClientSessionCapabilities,
    ContentBlock,
    DEFAULT_ACP_INIT_TIMEOUT,
    DEFAULT_ACP_PROBE_TIMEOUT,
    ElicitationCapabilities,
    ElicitationCreateParams,
    ElicitationCreateResult,
    ElicitationMode,
    FileSystemCapabilities,
    InitializeParams,
    InitializeResult,
    JsonRpcError,
    METHOD_AUTHENTICATE,
    METHOD_CANCEL_REQUEST,
    METHOD_ELICITATION_CREATE,
    METHOD_INITIALIZE,
    METHOD_SESSION_CANCEL,
    METHOD_SESSION_CLOSE,
    METHOD_SESSION_LIST,
    METHOD_SESSION_LOAD,
    METHOD_SESSION_NEW,
    METHOD_SESSION_PROMPT,
    METHOD_SESSION_REQUEST_PERMISSION,
    METHOD_SESSION_RESUME,
    METHOD_SESSION_SET_CONFIG_OPTION,
    METHOD_SESSION_UPDATE,
    McpCapabilities,
    PROVISIONAL_ACP_BILLING,
    PermissionOption,
    PermissionOptionKind,
    PermissionOutcome,
    PermissionRequestParams,
    PermissionResponse,
    PlanEntry,
    PlanUpdateContent,
    PromptCapabilities,
    SessionCancelParams,
    SessionCapabilities,
    SessionCloseParams,
    SessionCloseResult,
    SessionInfo,
    SessionListParams,
    SessionListResult,
    SessionLoadParams,
    SessionLoadResult,
    SessionModeState,
    SessionModelState,
    SessionNewParams,
    SessionNewResult,
    SessionPromptParams,
    SessionPromptResult,
    SessionResumeParams,
    SessionResumeResult,
    SessionSetConfigOptionParams,
    SessionSetConfigOptionResult,
    SessionSetModeParams,
    SessionSetModelParams,
    SessionUpdate,
    SessionUpdateNotification,
    StopReason,
    ToolCallContent,
    ToolCallLocation,
    config_option_id_by_category,
    config_options_mode_state,
    config_options_model_state,
};
pub use quota::{
    ACP_QUOTA_EXCEEDED_CODE,
    ACP_QUOTA_STATUS_TIMEOUT,
    AcpQuota,
    AcpQuotaMeter,
    AcpQuotaPool,
    AcpQuotaSnapshot,
    AcpQuotaStatus,
    QuotaExceededErrorData,
};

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
    /// Ids of in-flight `quota/status` requests, whose replies the reader
    /// stores in the quota slot itself, so replies and `quota/status_update`
    /// pushes replace the snapshot in the order they arrive.
    quota_requests: HashSet<u64>,
    /// Ids of in-flight `auth/status` requests, whose replies the reader
    /// stores in the detected-billing slot itself, so replies and later
    /// auth-status notifications replace it in the order they arrive.
    auth_status_requests: HashSet<u64>,
}

/// Which reply slot the reader fills when a tracked request's response
/// arrives, in wire order with the connection's update notifications.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReplySlot {
    /// Only the awaiting caller's channel.
    None,
    /// The connection's quota snapshot.
    Quota,
    /// The connection's detected billing.
    AuthStatus,
}

type SharedPending = Arc<Mutex<PendingState>>;
type SharedQuota = Arc<Mutex<Option<AcpQuotaStatus>>>;
type SharedDetectedBilling = Arc<Mutex<Option<AcpBilling>>>;
type SharedEventSink = Arc<Mutex<Option<mpsc::UnboundedSender<IncomingEvent>>>>;

/// How long the one `auth/status` call on session connect may take before
/// hrdr falls back to the preset default.
pub const ACP_AUTH_STATUS_TIMEOUT: Duration = Duration::from_secs(5);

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

/// The spawned agent with everything it started. Dropping it ends them all.
struct AgentProcess {
    child: Child,
    /// Declared after `child`, so it drops after it.
    group: hrdr_tools::GroupKill,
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
    process: Mutex<Option<AgentProcess>>,
    /// Whether `initialize` advertised the `quota` capability.
    quota_advertised: AtomicBool,
    /// The connection's quota snapshot (one per connection, per the RFD).
    quota: SharedQuota,
    /// Whether `initialize` advertised the `auth.status` capability.
    auth_status_advertised: AtomicBool,
    /// The billing the agent's auth status reports: the last mapped
    /// `_auth/status_update` / `auth/status_update` notification or the
    /// `auth/status` reply. `None` when nothing usable has been reported.
    detected_billing: SharedDetectedBilling,
}

/// The `cwd` an ACP `session/*` request carries: ACP spells paths with `/` and
/// agents compare the string against their own normalised cwd, so a Windows
/// host's separators are rendered unix-style as the server's
/// `tool_call.locations` are by default; off Windows a backslash is part of
/// the name and the path is unchanged.
fn session_cwd(cwd: &Path) -> String {
    hrdr_tools::wire_path(cwd, true)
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
    /// attach a client to its `stdin` and `stdout`. A jailed agent refuses
    /// before spawning: the ACP server runs its own agent binary and its own
    /// tools outside hrdr's in-process jail, so `jail` has no ACP route.
    ///
    /// `stderr` is redirected to null so a verbose child never blocks on a full
    /// pipe buffer. The subprocess gets a process group (a job on Windows) of
    /// its own, ended with everything it started when the client is shut down,
    /// killed or dropped.
    pub fn spawn(
        spec: &AcpServerSpec,
        cwd: &Path,
        sandbox_mode: SandboxMode,
    ) -> Result<Self, AcpError> {
        if sandbox_mode == SandboxMode::Jail {
            return Err(jail_refusal(&spec.name));
        }
        let path = hrdr_tools::env_path(spec.env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        let program = hrdr_tools::spawn_program(&spec.command, cwd, path.map(std::ffi::OsStr::new))
            .ok_or_else(|| {
                AcpError::Io(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!(
                        "ACP provider '{}' command '{}' was not found on PATH",
                        spec.name, spec.command
                    ),
                ))
            })?;
        let mut cmd = Command::new(program);
        cmd.args(&spec.args)
            .current_dir(cwd)
            .envs(&spec.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        // Best-effort as for an MCP server: an agent whose group cannot be made
        // (a Windows job) still runs.
        let (mut child, group) = hrdr_tools::spawn_group_best_effort(&mut cmd)?;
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
            Some(AgentProcess { child, group }),
        ))
    }

    fn from_io_inner<R, W>(reader: R, writer: W, process: Option<AgentProcess>) -> Self
    where
        R: AsyncBufRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let writer: SharedWriter = Arc::new(AsyncMutex::new(Box::new(writer)));
        let pending: SharedPending = Arc::new(Mutex::new(PendingState::default()));
        let event_sink: SharedEventSink = Arc::new(Mutex::new(None));
        let quota: SharedQuota = Arc::new(Mutex::new(None));
        let detected_billing: SharedDetectedBilling = Arc::new(Mutex::new(None));

        let reader_handle = tokio::spawn(reader_loop(
            reader,
            Arc::clone(&writer),
            Arc::clone(&pending),
            Arc::clone(&event_sink),
            Arc::clone(&quota),
            Arc::clone(&detected_billing),
        ));

        Self {
            writer,
            next_id: AtomicU64::new(1),
            pending,
            event_sink,
            prompt_lock: AsyncMutex::new(()),
            reader_task: Mutex::new(Some(reader_handle)),
            process: Mutex::new(process),
            quota_advertised: AtomicBool::new(false),
            quota,
            auth_status_advertised: AtomicBool::new(false),
            detected_billing,
        }
    }

    /// Perform the ACP `initialize` handshake.
    pub async fn initialize(&self) -> Result<InitializeResult, AcpError> {
        self.initialize_with_capabilities(&ClientCapabilities::default())
            .await
    }

    /// Perform the ACP `initialize` handshake advertising
    /// `client_capabilities` to the agent.
    pub async fn initialize_with_capabilities(
        &self,
        client_capabilities: &ClientCapabilities,
    ) -> Result<InitializeResult, AcpError> {
        let params = InitializeParams {
            protocol_version: ACP_PROTOCOL_VERSION,
            client_capabilities: serde_json::to_value(client_capabilities)?,
            client_info: ClientInfo {
                name: "hrdr".to_string(),
                version: env!("CARGO_PKG_VERSION").to_string(),
            },
        };
        let init: InitializeResult =
            timeout(DEFAULT_ACP_INIT_TIMEOUT, self.call("initialize", &params))
                .await
                .map_err(|_| AcpError::Timeout {
                    operation: "initialize",
                    duration: DEFAULT_ACP_INIT_TIMEOUT,
                })??;
        self.quota_advertised
            .store(init.supports_quota(), Ordering::Relaxed);
        self.auth_status_advertised
            .store(init.supports_auth_status(), Ordering::Relaxed);
        Ok(init)
    }

    /// Authenticate the connection with the auth method `method_id` the server
    /// advertised in `initialize` (`authMethods`), via the ACP `authenticate`
    /// request.
    ///
    /// The request carries a headless `_meta` (`{"headless": true}`): hrdr is a
    /// headless client with no interactive login to offer, and an agent that
    /// does not know the key ignores it.
    ///
    /// # Errors
    ///
    /// Returns [`AcpError::Rpc`] when the server refuses the method or the
    /// authentication, and the underlying request's transport errors (I/O,
    /// JSON encoding, a closed connection or an unexpected protocol frame).
    pub async fn authenticate(&self, method_id: &str) -> Result<(), AcpError> {
        let params = AuthenticateParams {
            method_id: method_id.to_string(),
            meta: Some(json!({ "headless": true })),
        };
        let _: Option<Value> = self.call("authenticate", &params).await?;
        Ok(())
    }

    /// Whether the agent advertised the `quota` capability in `initialize`.
    pub fn supports_quota(&self) -> bool {
        self.quota_advertised.load(Ordering::Relaxed)
    }

    /// Whether the agent advertised the `auth.status` capability in
    /// `initialize`.
    pub fn supports_auth_status(&self) -> bool {
        self.auth_status_advertised.load(Ordering::Relaxed)
    }

    /// The billing the agent's auth status currently reports, if any.
    pub fn detected_billing(&self) -> Option<AcpBilling> {
        *self
            .detected_billing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Ask the agent for its auth status with one `auth/status` call and record
    /// the billing it reports. Nothing is sent unless the agent advertised
    /// `agentCapabilities.auth.status`. The call is best-effort: a method not
    /// found (`-32601`), another refusal, a timeout or an auth kind hrdr does
    /// not map leaves the detected billing as it was (usually none).
    pub async fn request_auth_status(&self) -> Option<AcpBilling> {
        if !self.supports_auth_status() {
            return self.detected_billing();
        }
        // The reader stores a successful reply in wire order before this
        // wakes; a refusal, a malformed reply or a timeout leaves the slot as
        // it was.
        let _ = timeout(ACP_AUTH_STATUS_TIMEOUT, async {
            let rx = self
                .start_request_tracked("auth/status", &json!({}), ReplySlot::AuthStatus)
                .await?;
            rx.await
                .map_err(|_| AcpError::TransportClosed("ACP reader task exited".to_string()))?
        })
        .await;
        self.detected_billing()
    }

    /// The connection's last quota snapshot: the latest `quota/status` reply or
    /// `quota/status_update` push. `None` before the first, and after a
    /// `quota/status` that failed (the RFD has a client treat quota as unknown
    /// then).
    pub fn quota_snapshot(&self) -> Option<AcpQuotaStatus> {
        self.quota
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Ask the agent for its quota with `quota/status`, bounded by
    /// [`ACP_QUOTA_STATUS_TIMEOUT`], and return the connection's snapshot.
    /// `Ok(None)` without sending anything when the agent did not advertise
    /// `quota`: the RFD forbids the call then.
    pub async fn quota_status(&self) -> Result<Option<AcpQuotaStatus>, AcpError> {
        self.quota_status_within(ACP_QUOTA_STATUS_TIMEOUT).await
    }

    /// [`Self::quota_status`] bounded by `limit` (a test's short timeout).
    async fn quota_status_within(
        &self,
        limit: Duration,
    ) -> Result<Option<AcpQuotaStatus>, AcpError> {
        if !self.supports_quota() {
            return Ok(None);
        }
        let rx = self.start_quota_request().await?;
        let raw = timeout(limit, rx)
            .await
            .map_err(|_| AcpError::Timeout {
                operation: "quota/status",
                duration: limit,
            })?
            .map_err(|_| AcpError::TransportClosed("ACP reader task exited".to_string()))??;
        // The reader already stored the reply; this only reports a malformed one.
        let _: AcpQuotaSnapshot = serde_json::from_value(raw)?;
        Ok(self.quota_snapshot())
    }

    /// Send `quota/status` without waiting for the reply, which the reader
    /// stores in the connection's snapshot when it arrives. A no-op when the
    /// agent did not advertise `quota`.
    pub async fn request_quota_status(&self) -> Result<(), AcpError> {
        if self.supports_quota() {
            self.start_quota_request().await?;
        }
        Ok(())
    }

    async fn start_quota_request(
        &self,
    ) -> Result<oneshot::Receiver<Result<Value, AcpError>>, AcpError> {
        self.start_request_tracked("quota/status", &json!({}), ReplySlot::Quota)
            .await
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
            cwd: session_cwd(cwd),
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
        self.session_load_with_options(session_id, cwd, mcp_servers, None)
            .await
    }

    /// Load an existing ACP session rooted at `cwd` via `session/load`,
    /// attaching `mcp_servers` and optional protocol extension `_meta`.
    pub async fn session_load_with_options(
        &self,
        session_id: &str,
        cwd: &Path,
        mcp_servers: Vec<Value>,
        meta: Option<Value>,
    ) -> Result<SessionLoadResult, AcpError> {
        let params = SessionLoadParams {
            session_id: session_id.to_string(),
            cwd: session_cwd(cwd),
            mcp_servers,
            meta,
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
        self.session_resume_with_options(session_id, cwd, mcp_servers, None)
            .await
    }

    /// Resume an existing ACP session rooted at `cwd` via `session/resume`
    /// without replaying prior history, attaching `mcp_servers` and optional
    /// protocol extension `_meta`.
    pub async fn session_resume_with_options(
        &self,
        session_id: &str,
        cwd: &Path,
        mcp_servers: Vec<Value>,
        meta: Option<Value>,
    ) -> Result<SessionLoadResult, AcpError> {
        let params = SessionResumeParams {
            session_id: session_id.to_string(),
            cwd: session_cwd(cwd),
            mcp_servers,
            meta,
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

    /// Set a config option on an existing ACP session with
    /// `session/set_config_option`, returning the session's updated
    /// `configOptions` (empty when the agent's reply carries none).
    ///
    /// # Errors
    ///
    /// Returns [`AcpError::Rpc`] when the agent refuses the option or does not
    /// implement the method (`-32601`), and the underlying request's transport
    /// errors (I/O, JSON encoding, a closed connection or an unexpected protocol
    /// frame).
    pub async fn session_set_config_option(
        &self,
        session_id: &str,
        config_id: &str,
        value: &str,
    ) -> Result<Vec<AcpConfigOption>, AcpError> {
        let params = SessionSetConfigOptionParams {
            session_id: session_id.to_string(),
            config_id: config_id.to_string(),
            value: value.to_string(),
        };
        let result: Option<SessionSetConfigOptionResult> =
            self.call("session/set_config_option", &params).await?;
        Ok(result.map(|r| r.config_options).unwrap_or_default())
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

    /// Send an ACP request-cancel notification for `request_id`.
    pub async fn cancel_request(&self, request_id: Value) -> Result<(), AcpError> {
        let params = CancelRequestParams { request_id };
        let frame = json!({
            "jsonrpc": "2.0",
            "method": METHOD_CANCEL_REQUEST,
            "params": params,
        });
        write_json_line_shared(&self.writer, &frame).await
    }

    /// List the agent's sessions via `session/list`, optionally filtered to
    /// `cwd` and paged with the opaque `cursor` a previous page returned.
    pub async fn session_list(
        &self,
        cwd: Option<&Path>,
        cursor: Option<&str>,
    ) -> Result<SessionListResult, AcpError> {
        let params = SessionListParams {
            cwd: cwd.map(session_cwd),
            cursor: cursor.map(str::to_string),
        };
        self.call(METHOD_SESSION_LIST, &params).await
    }

    /// Close an existing ACP session via `session/close`.
    pub async fn session_close(&self, session_id: &str) -> Result<(), AcpError> {
        let params = SessionCloseParams {
            session_id: session_id.to_string(),
        };
        let _: SessionCloseResult = self.call(METHOD_SESSION_CLOSE, &params).await?;
        Ok(())
    }

    /// Stop the client for good without waiting: kill the spawned agent and
    /// what it started, and fail every pending and later request.
    pub(crate) fn kill(&self) {
        self.abort_reader();
        {
            let mut state = self
                .pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let reason = state
                .closed
                .get_or_insert_with(|| ClosedReason::Io("the ACP agent was stopped".to_string()))
                .clone();
            state.quota_requests.clear();
            state.auth_status_requests.clear();
            for (_, waiter) in state.waiters.drain() {
                let _ = waiter.send(Err(reason.to_error()));
            }
        }
        // A prompt in flight stops listening for updates.
        *self
            .event_sink
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        drop(self.end_process());
    }

    fn abort_reader(&self) {
        if let Some(handle) = self
            .reader_task
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            handle.abort();
        }
    }

    /// Kill the spawned agent's whole group and hand back the leader, for a
    /// caller that waits for it.
    fn end_process(&self) -> Option<Child> {
        let process = self
            .process
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        process.map(|AgentProcess { mut child, group }| {
            // Dropping the guard kills the group, once.
            drop(group);
            let _ = child.start_kill();
            child
        })
    }

    /// Shut down the client, closing the transport and terminating any spawned
    /// child process, with what it started, cleanly.
    pub async fn shutdown(self) {
        self.abort_reader();
        {
            let mut writer = self.writer.lock().await;
            let _ = writer.shutdown().await;
        }
        if let Some(mut child) = self.end_process() {
            let _ = child.wait().await;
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
        self.start_request_tracked(method, params, ReplySlot::None)
            .await
    }

    /// [`Self::start_request`], marking the reply for a slot the reader fills
    /// in wire order with the connection's notifications.
    async fn start_request_tracked<P: Serialize>(
        &self,
        method: &str,
        params: &P,
        slot: ReplySlot,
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
            match slot {
                ReplySlot::None => {}
                ReplySlot::Quota => {
                    state.quota_requests.insert(id);
                }
                ReplySlot::AuthStatus => {
                    state.auth_status_requests.insert(id);
                }
            }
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
            state.quota_requests.remove(&id);
            state.auth_status_requests.remove(&id);
            return Err(err);
        }
        Ok(rx)
    }
}

impl Drop for AcpClient {
    fn drop(&mut self) {
        self.abort_reader();
        drop(self.end_process());
    }
}

async fn reader_loop<R: AsyncBufRead + Unpin>(
    mut reader: R,
    writer: SharedWriter,
    pending: SharedPending,
    event_sink: SharedEventSink,
    quota: SharedQuota,
    detected_billing: SharedDetectedBilling,
) {
    let close_reason = loop {
        let line = match read_acp_line(&mut reader).await {
            Ok(Some(line)) => line,
            Ok(None) => break ClosedReason::Eof,
            Err(AcpError::LineTooLong { max_bytes }) => {
                break ClosedReason::LineTooLong { max_bytes };
            }
            Err(AcpError::Io(err)) if err.kind() == io::ErrorKind::InvalidData => continue,
            Err(AcpError::Io(err)) => break ClosedReason::Io(AcpError::Io(err).to_string()),
            Err(err) => break ClosedReason::Io(err.to_string()),
        };
        let text = line.trim();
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

                    let (waiter, is_quota, is_auth_status) = {
                        let mut state = pending
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        (
                            state.waiters.remove(&req_id),
                            state.quota_requests.remove(&req_id),
                            state.auth_status_requests.remove(&req_id),
                        )
                    };
                    if is_quota {
                        // A failed or malformed reply leaves quota unknown.
                        let status = outcome
                            .as_ref()
                            .ok()
                            .and_then(|v| AcpQuotaStatus::received(v.clone()));
                        store_quota(&quota, status);
                    }
                    if is_auth_status && let Ok(value) = outcome.as_ref() {
                        // A failed or malformed reply leaves detected billing as it was.
                        store_detected_billing(
                            &detected_billing,
                            AcpBilling::from_auth_status(value),
                        );
                    }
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
                        let reply = jsonrpc_error(
                            id_val,
                            JSONRPC_INVALID_PARAMS,
                            &format!("invalid params: {err}"),
                        );
                        let writer_clone = Arc::clone(&writer);
                        tokio::spawn(async move {
                            let _ = write_json_line_shared(&writer_clone, &reply).await;
                        });
                    }
                }
            }
            (Some(id_val), Some(other_method)) => {
                let reply = jsonrpc_error(
                    id_val,
                    JSONRPC_METHOD_NOT_FOUND,
                    &format!("method not found: {other_method}"),
                );
                let writer_clone = Arc::clone(&writer);
                tokio::spawn(async move {
                    let _ = write_json_line_shared(&writer_clone, &reply).await;
                });
            }
            // A full replacement of the connection's quota snapshot. It belongs
            // to the connection, not to a session, so it lands whether or not a
            // prompt is in flight. A malformed one leaves quota unknown.
            (None, Some("quota/status_update")) => {
                let status = obj
                    .get("params")
                    .cloned()
                    .and_then(AcpQuotaStatus::received);
                store_quota(&quota, status);
            }
            // The agent's auth status changed: the snapshot replaces the last
            // detected billing, so a switch between a plan account and an API
            // key re-applies the mapping at once. `_auth/status_update` is the
            // agent extension (`authStatus.kind`); `auth/status_update` is the
            // ACP RFD's (`accounts[]._meta.claudeCode.kind`).
            (None, Some("_auth/status_update" | "auth/status_update")) => {
                let detected = obj.get("params").and_then(AcpBilling::from_auth_status);
                store_detected_billing(&detected_billing, detected);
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

fn store_quota(slot: &SharedQuota, status: Option<AcpQuotaStatus>) {
    *slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = status;
}

fn store_detected_billing(slot: &SharedDetectedBilling, billing: Option<AcpBilling>) {
    *slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = billing;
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

/// The env `grok-acp` gets: Grok Build CLI's background updater must not run
/// inside an ACP session hrdr owns.
const GROK_ACP_ENV: &[(&str, &str)] = &[("GROK_DISABLE_AUTOUPDATER", "1")];

/// The auth methods the `grok-acp` preset may invoke non-interactively, in
/// preference order: the API key from the environment, then a cached login
/// token. hrdr never drives an interactive login; the design note read a
/// signed-in Grok Build as also advertising `grok.com` and `oidc`, but an
/// unsigned `grok 1.0.121` advertised only `grok.com`, so the full list of
/// advertised methods is not confirmed live (`docs/providers.md#grok-xai-support`).
const GROK_ACP_AUTH_METHODS: &[&str] = &["xai.api_key", "cached_token"];

/// The arguments the `claude-acp` preset passes its adapter,
/// `@agentclientprotocol/claude-agent-acp`. Anthropic asks products built on
/// its Agent SDK to use API keys, so this flag hides the claude.ai login and
/// refuses sessions and turns that a claude.ai plan other than Enterprise would
/// pay for (`docs/providers.md#claude-acp-policy`).
const CLAUDE_ACP_ARGS: &[&str] = &["--hide-claude-auth"];

/// Built-in ACP server presets supported out of the box, each with its
/// default billing ([`AcpBilling::default_for`]).
pub fn builtin_acp_presets() -> Vec<AcpServerSpec> {
    #[cfg(windows)]
    let command_code_bin = "cmdc";
    #[cfg(not(windows))]
    let command_code_bin = "cmd";

    let preset = |name: &str, command: &str, args: &[&str], reports_cost: bool| AcpServerSpec {
        name: name.to_string(),
        command: command.to_string(),
        args: args.iter().map(|a| (*a).to_string()).collect(),
        env: BTreeMap::new(),
        billing: AcpBilling::default_for(Some(name)),
        billing_configured: false,
        reports_cost,
        auth_methods: Vec::new(),
    };
    vec![
        preset("agy", "agy", &["acp"], false),
        preset("opencode-acp", "opencode", &["acp"], true),
        preset("gemini-acp", "gemini", &["--acp"], false),
        preset("claude-acp", "claude-agent-acp", CLAUDE_ACP_ARGS, true),
        preset("codex-acp", "codex-acp", &[], false),
        preset("command-code-acp", command_code_bin, &["acp"], true),
        AcpServerSpec {
            env: GROK_ACP_ENV
                .iter()
                .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
                .collect(),
            auth_methods: GROK_ACP_AUTH_METHODS
                .iter()
                .map(|method| (*method).to_string())
                .collect(),
            ..preset("grok-acp", "grok", &["agent", "stdio"], true)
        },
    ]
}

/// The built-in ACP preset named `name` (canonical, as
/// [`crate::ProviderName`] spells it), if there is one.
pub fn builtin_acp_preset(name: &str) -> Option<AcpServerSpec> {
    builtin_acp_presets().into_iter().find(|s| s.name == name)
}

/// Return the subset of [`builtin_acp_presets`] whose executables are found on
/// the current process `PATH`.
pub fn detect_installed_acp_presets() -> Vec<AcpServerSpec> {
    detect_installed_acp_presets_in_path(std::env::var_os("PATH").as_deref())
}

/// Return the subset of [`builtin_acp_presets`] whose executables are found in
/// the absolute entries of `path` alone — no system directory fallback and no
/// inherited `PATH` (pure helper testable with a custom `PATH`).
pub fn detect_installed_acp_presets_in_path(path: Option<&OsStr>) -> Vec<AcpServerSpec> {
    let Some(path) = path.filter(|p| !p.is_empty()) else {
        return Vec::new();
    };
    builtin_acp_presets()
        .into_iter()
        .filter(|spec| hrdr_tools::find_program_in_path(&spec.command, path).is_some())
        .collect()
}

/// Authenticate an ACP connection after its `initialize` handshake: try each
/// method in `spec.auth_methods` that `init` advertised in `authMethods`, in
/// allowlist order, until one succeeds.
///
/// A spec with an empty allowlist sends no `authenticate` request (every preset
/// but `grok-acp`, and any custom provider that configures none). An agent that
/// advertised none of the allowlisted methods fails with
/// [`AcpError::AuthMethodUnavailable`]: hrdr never falls back to a method it
/// was not allowed to invoke, such as a browser login it cannot drive. An
/// advertised method may still refuse here — an API-key method with no key in
/// the child's environment — so the next allowlisted one is tried, and a
/// `grok login` user whose `xai.api_key` refuses still authenticates with
/// `cached_token`; when every candidate fails, the last refusal is returned.
pub async fn authenticate_acp_client(
    client: &AcpClient,
    spec: &AcpServerSpec,
    init: &InitializeResult,
) -> Result<(), AcpError> {
    if spec.auth_methods.is_empty() {
        return Ok(());
    }
    let advertised = init.parsed_auth_methods();
    let mut candidates = spec
        .auth_methods
        .iter()
        .filter(|allowed| advertised.iter().any(|method| method.id == **allowed))
        .map(String::as_str);
    let Some(first) = candidates.next() else {
        return Err(AcpError::AuthMethodUnavailable {
            provider: spec.name.clone(),
            allowed: spec.auth_methods.clone(),
            advertised: advertised.into_iter().map(|method| method.id).collect(),
        });
    };
    let mut last_err = None;
    for method_id in std::iter::once(first).chain(candidates) {
        match client.authenticate(method_id).await {
            Ok(()) => return Ok(()),
            Err(err) => last_err = Some(err),
        }
    }
    Err(last_err.expect("every candidate was tried and each one failed"))
}

/// Probe an already-connected [`AcpClient`] by running `initialize`, the
/// provider's `authenticate` handshake ([`authenticate_acp_client`]) and
/// `session/new` within `timeout_duration`.
pub async fn probe_acp_client(
    client: &AcpClient,
    spec: &AcpServerSpec,
    cwd: &Path,
    timeout_duration: Duration,
) -> Result<AcpProbeResult, AcpError> {
    timeout(timeout_duration, async {
        let init = client.initialize().await?;
        authenticate_acp_client(client, spec, &init).await?;
        let session = client.session_new(cwd).await?;
        let models = session
            .models
            .or_else(|| config_options_model_state(&session.config_options));
        let modes = config_options_mode_state(&session.config_options).or(session.modes);
        let (current_model_id, available_models) = match models {
            Some(models) => (models.current_model_id, models.available_models),
            None => (None, Vec::new()),
        };
        let (current_mode_id, available_modes) = match modes {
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
/// Returns [`AcpError::JailRefused`] without spawning when `sandbox_mode` is
/// [`SandboxMode::Jail`].
pub async fn probe_acp_models(
    spec: &AcpServerSpec,
    cwd: &Path,
    sandbox_mode: SandboxMode,
    timeout_duration: Duration,
) -> Result<AcpProbeResult, AcpError> {
    let client = AcpClient::spawn(spec, cwd, sandbox_mode)?;
    let result = probe_acp_client(&client, spec, cwd, timeout_duration).await;
    client.shutdown().await;
    result
}

/// The refusal a jailed agent gets for an ACP provider. Shared with `hrdr run`'s
/// early check so every route names the same reason and the same way out.
pub fn jail_refusal(provider: &str) -> AcpError {
    AcpError::JailRefused(provider.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{
        AsyncBufReadExt,
        AsyncWriteExt,
        BufReader,
        DuplexStream,
        duplex,
    };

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

    /// A spec for a probe over a duplex pair: it is never spawned, so the
    /// command names nothing on `PATH`.
    fn probe_spec(name: &str) -> AcpServerSpec {
        AcpServerSpec {
            name: name.to_string(),
            command: "never-spawned".to_string(),
            args: Vec::new(),
            env: BTreeMap::new(),
            billing: AcpBilling::default_for(Some(name)),
            billing_configured: false,
            reports_cost: true,
            auth_methods: Vec::new(),
        }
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

    /// A jailed spawn is refused before the command is ever run; outside jail
    /// the same spec reaches the spawn and fails as I/O, which is what makes
    /// the refusal distinguishable from a missing binary.
    #[tokio::test]
    async fn a_jailed_spawn_is_refused_before_spawning_its_command() {
        let spec = AcpServerSpec {
            name: "probe".to_string(),
            command: "definitely-no-such-acp-agent-binary".to_string(),
            args: Vec::new(),
            env: BTreeMap::new(),
            billing: AcpBilling::Metered,
            billing_configured: true,
            reports_cost: true,
            auth_methods: Vec::new(),
        };
        let err = match AcpClient::spawn(&spec, Path::new("."), SandboxMode::Jail) {
            Ok(_) => panic!("a jailed spawn must be refused"),
            Err(err) => err,
        };
        assert!(matches!(err, AcpError::JailRefused(_)), "{err}");
        assert_eq!(
            err.to_string(),
            "ACP provider 'probe' runs its own agent outside hrdr's jail — pick another model."
        );
        let err = match AcpClient::spawn(&spec, Path::new("."), SandboxMode::Write) {
            Ok(_) => panic!("a missing binary cannot spawn"),
            Err(err) => err,
        };
        assert!(
            matches!(err, AcpError::Io(_)),
            "outside jail the same spec tries to spawn: {err}"
        );
    }

    /// A configured command given as a relative path with a separator is made
    /// absolute against the server's working directory before the spawn, as
    /// the LSP registry does: Windows resolves a relative `Command::new`
    /// program against hrdr's own working directory, not the child's.
    #[test]
    fn a_relative_command_path_is_absolute_against_the_working_directory() {
        let dir = tempfile::tempdir().unwrap();
        let relative = format!("bin{}acp-agent", std::path::MAIN_SEPARATOR);
        let resolved =
            hrdr_tools::spawn_program(&relative, dir.path(), None).expect("a path passes through");
        assert_eq!(
            std::path::PathBuf::from(&resolved),
            dir.path().join(&relative)
        );
        let absolute = dir.path().join("acp-agent");
        assert_eq!(
            hrdr_tools::spawn_program(&absolute.to_string_lossy(), dir.path(), None),
            Some(absolute.into_os_string())
        );
        assert_eq!(
            hrdr_tools::spawn_program("definitely-no-such-acp-agent-binary", dir.path(), None),
            None,
            "a bare name is left for find_program"
        );
    }

    /// The ACP server is found on the `PATH` its own `env` sets, and a relative
    /// entry in that `PATH` does not supply it: it would resolve against the
    /// open folder, which may be an untrusted checkout.
    #[tokio::test]
    async fn an_acp_command_is_found_on_the_path_its_env_sets() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let marker = dir.path().join("acp-ran");
        #[cfg(windows)]
        let launcher = bin.join("hrdr-env-acp.cmd");
        #[cfg(not(windows))]
        let launcher = bin.join("hrdr-env-acp");
        #[cfg(windows)]
        std::fs::write(&launcher, format!("@echo ran>\"{}\"\r\n", marker.display())).unwrap();
        #[cfg(not(windows))]
        {
            hrdr_test_support::write_script(
                &launcher,
                &format!("#!/bin/sh\necho ran > '{}'\n", marker.display()),
            );
        }

        let spec = AcpServerSpec {
            name: "env".to_string(),
            command: "hrdr-env-acp".to_string(),
            args: Vec::new(),
            env: BTreeMap::from([("PATH".to_string(), bin.to_string_lossy().into_owned())]),
            billing: AcpBilling::Metered,
            billing_configured: true,
            reports_cost: true,
            auth_methods: Vec::new(),
        };
        let client = AcpClient::spawn(&spec, dir.path(), SandboxMode::Write)
            .expect("the launcher is found on the env PATH");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while !marker.exists() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(marker.exists(), "the launcher started");
        drop(client);

        let relative = AcpServerSpec {
            env: BTreeMap::from([("PATH".to_string(), "bin".to_string())]),
            ..spec.clone()
        };
        let err = match AcpClient::spawn(&relative, dir.path(), SandboxMode::Write) {
            Ok(_) => panic!("a relative PATH entry must not find the ACP command"),
            Err(err) => err,
        };
        assert!(err.to_string().contains("was not found on PATH"), "{err}");
    }

    #[tokio::test]
    async fn a_killed_client_fails_its_pending_and_later_requests() {
        let limit = Duration::from_secs(30);
        let (client, mut server_in, _server_out) = make_duplex_pair();
        let pending = client.initialize();
        tokio::pin!(pending);
        tokio::select! {
            _ = &mut pending => panic!("nothing answers"),
            request = read_json_line(&mut server_in) => assert!(request.is_some()),
        }

        client.kill();

        let error = timeout(limit, pending)
            .await
            .expect("the pending request ends")
            .expect_err("it fails");
        assert!(matches!(error, AcpError::TransportClosed(_)), "{error}");
        let error = timeout(limit, client.initialize())
            .await
            .expect("a later request ends")
            .expect_err("it fails");
        assert!(matches!(error, AcpError::TransportClosed(_)), "{error}");
    }

    /// A model probe in jail returns the same refusal without attempting a
    /// spawn, so `/model`'s background discovery cannot start an ACP binary.
    #[tokio::test]
    async fn a_jailed_model_probe_is_refused_before_spawning() {
        let spec = AcpServerSpec {
            name: "probe".to_string(),
            command: "definitely-no-such-acp-agent-binary".to_string(),
            args: Vec::new(),
            env: BTreeMap::new(),
            billing: AcpBilling::Metered,
            billing_configured: true,
            reports_cost: true,
            auth_methods: Vec::new(),
        };
        let err = probe_acp_models(
            &spec,
            Path::new("."),
            SandboxMode::Jail,
            Duration::from_secs(1),
        )
        .await
        .expect_err("a jailed probe is refused");
        assert!(matches!(err, AcpError::JailRefused(_)), "{err}");
        assert_eq!(
            err.to_string(),
            "ACP provider 'probe' runs its own agent outside hrdr's jail — pick another model."
        );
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

        let probed = probe_acp_client(
            &client,
            &probe_spec("agy"),
            Path::new("/tmp"),
            Duration::from_secs(5),
        )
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

    #[tokio::test]
    async fn authenticate_sends_method_id_and_accepts_null_or_empty_results() {
        for result in [json!(null), json!({})] {
            let (client, mut server_in, mut server_out) = make_duplex_pair();
            let server = tokio::spawn(async move {
                let req = read_json_line(&mut server_in).await.expect("authenticate");
                assert_eq!(req["method"], "authenticate");
                assert_eq!(
                    req["params"],
                    json!({ "methodId": "oauth", "_meta": { "headless": true } }),
                    "the request marks hrdr as a headless client"
                );
                send_json_line(
                    &mut server_out,
                    &json!({ "jsonrpc": "2.0", "id": req["id"], "result": result }),
                )
                .await;
            });
            client
                .authenticate("oauth")
                .await
                .expect("authenticate succeeds");
            client.shutdown().await;
            server.await.expect("server task");
        }
    }

    #[tokio::test]
    async fn authenticate_surfaces_an_rpc_error() {
        let (client, mut server_in, mut server_out) = make_duplex_pair();
        let server = tokio::spawn(async move {
            let req = read_json_line(&mut server_in).await.expect("authenticate");
            assert_eq!(req["method"], "authenticate");
            send_json_line(
                &mut server_out,
                &json!({
                    "jsonrpc": "2.0",
                    "id": req["id"],
                    "error": { "code": -32602, "message": "unknown auth method" }
                }),
            )
            .await;
        });
        let err = client
            .authenticate("bogus")
            .await
            .expect_err("an rpc error fails authenticate");
        match err {
            AcpError::Rpc(rpc) => {
                assert_eq!(rpc.code, -32602);
                assert_eq!(rpc.message, "unknown auth method");
            }
            other => panic!("expected AcpError::Rpc, got: {other}"),
        }
        client.shutdown().await;
        server.await.expect("server task");
    }

    /// The shipped `claude-acp` preset keeps individual Claude plan logins out,
    /// adds nothing to the adapter's environment, and bills as pay per use
    /// until the adapter reports a plan login it accepts.
    #[test]
    fn claude_acp_preset_hides_the_claude_login_and_defaults_to_metered() {
        let spec = builtin_acp_preset("claude-acp").expect("claude-acp preset");
        assert_eq!(spec.command, "claude-agent-acp");
        assert_eq!(spec.args, ["--hide-claude-auth"]);
        assert!(spec.env.is_empty(), "{:?}", spec.env);
        assert_eq!(
            spec.effective_billing(None),
            (AcpBilling::Metered, AcpBillingSource::Default)
        );
        let account = AcpBilling::from_auth_status(&json!({
            "accounts": [{ "active": true, "_meta": { "claudeCode": { "kind": "account" } } }]
        }));
        assert_eq!(
            spec.effective_billing(account),
            (AcpBilling::Subscription, AcpBillingSource::Detected)
        );
    }

    /// A model probe offers the agent no terminal login, and a refused Claude
    /// plan login reaches the user with what to do instead.
    #[tokio::test]
    async fn a_probe_advertises_no_terminal_login_and_explains_a_refused_claude_plan() {
        let (client, mut server_in, mut server_out) = make_duplex_pair();
        let server = tokio::spawn(async move {
            let init = read_json_line(&mut server_in).await.expect("initialize");
            assert_eq!(init["method"], "initialize");
            send_json_line(
                &mut server_out,
                &json!({ "jsonrpc": "2.0", "id": init["id"], "result": { "protocolVersion": 1 } }),
            )
            .await;
            let new = read_json_line(&mut server_in).await.expect("session/new");
            assert_eq!(new["method"], "session/new");
            send_json_line(
                &mut server_out,
                &json!({
                    "jsonrpc": "2.0",
                    "id": new["id"],
                    "error": {
                        "code": ACP_AUTH_REQUIRED_CODE,
                        "message": "Authentication required: This integration does not support using claude.ai subscriptions.",
                        "data": { "reason": "claude_subscription_not_supported" }
                    }
                }),
            )
            .await;
            init
        });
        let err = probe_acp_client(
            &client,
            &probe_spec("claude-acp"),
            Path::new("/tmp"),
            Duration::from_secs(5),
        )
        .await
        .expect_err("the plan login is refused");
        assert!(err.to_string().contains("ANTHROPIC_API_KEY"), "{err}");

        let init = server.await.expect("server task");
        let capabilities = &init["params"]["clientCapabilities"];
        assert!(capabilities.is_object(), "{init}");
        assert!(capabilities.pointer("/auth/terminal").is_none(), "{init}");
        assert!(
            capabilities.pointer("/_meta/terminal-auth").is_none(),
            "{init}"
        );
    }

    /// The `grok-acp` preset runs Grok Build CLI's ACP server with its updater
    /// off and authenticates only with non-interactive methods; every other
    /// preset leaves the allowlist empty, so hrdr sends it no `authenticate`.
    #[test]
    fn grok_acp_preset_runs_grok_agent_stdio_headless() {
        let spec = builtin_acp_preset("grok-acp").expect("grok-acp preset");
        assert_eq!(spec.command, "grok");
        assert_eq!(spec.args, vec!["agent".to_string(), "stdio".to_string()]);
        assert_eq!(
            spec.env,
            BTreeMap::from([("GROK_DISABLE_AUTOUPDATER".to_string(), "1".to_string())])
        );
        assert_eq!(
            spec.auth_methods,
            vec!["xai.api_key".to_string(), "cached_token".to_string()]
        );
        assert_eq!(spec.billing, AcpBilling::Subscription);
        assert!(!spec.billing_configured);
        for other in builtin_acp_presets()
            .into_iter()
            .filter(|preset| preset.name != "grok-acp")
        {
            assert!(
                other.auth_methods.is_empty(),
                "{} must send no authenticate request",
                other.name
            );
        }
    }

    fn initialize_with_auth_methods(ids: &[&str]) -> InitializeResult {
        serde_json::from_value(json!({
            "protocolVersion": 1,
            "authMethods": ids
                .iter()
                .map(|id| json!({ "id": id, "name": id }))
                .collect::<Vec<_>>(),
        }))
        .expect("initialize result")
    }

    #[tokio::test]
    async fn authenticate_acp_client_invokes_the_first_allowlisted_method_advertised() {
        let (client, mut server_in, mut server_out) = make_duplex_pair();
        let server = tokio::spawn(async move {
            let req = read_json_line(&mut server_in).await.expect("authenticate");
            assert_eq!(req["method"], "authenticate");
            assert_eq!(
                req["params"],
                json!({ "methodId": "xai.api_key", "_meta": { "headless": true } }),
                "the allowlist order picks the method, not the advertised order"
            );
            send_json_line(
                &mut server_out,
                &json!({ "jsonrpc": "2.0", "id": req["id"], "result": null }),
            )
            .await;
        });
        let spec = builtin_acp_preset("grok-acp").expect("grok-acp preset");
        let init = initialize_with_auth_methods(&["grok.com", "cached_token", "xai.api_key"]);
        authenticate_acp_client(&client, &spec, &init)
            .await
            .expect("the allowlisted method authenticates");
        client.shutdown().await;
        server.await.expect("server task");
    }

    #[tokio::test]
    async fn authenticate_acp_client_refuses_when_no_allowlisted_method_is_advertised() {
        let (client, _server_in, _server_out) = make_duplex_pair();
        let spec = builtin_acp_preset("grok-acp").expect("grok-acp preset");
        let init = initialize_with_auth_methods(&["grok.com", "oidc"]);
        let err = authenticate_acp_client(&client, &spec, &init)
            .await
            .expect_err("no allowlisted method is advertised");
        match &err {
            AcpError::AuthMethodUnavailable {
                provider,
                allowed,
                advertised,
            } => {
                assert_eq!(provider, "grok-acp");
                assert_eq!(
                    allowed,
                    &vec!["xai.api_key".to_string(), "cached_token".to_string()]
                );
                assert_eq!(
                    advertised,
                    &vec!["grok.com".to_string(), "oidc".to_string()]
                );
            }
            other => panic!("expected AcpError::AuthMethodUnavailable, got: {other}"),
        }
        let rendered = err.to_string();
        assert!(rendered.contains("'grok-acp'"), "{rendered}");
        assert!(
            rendered.contains("(xai.api_key, cached_token)"),
            "{rendered}"
        );
        assert!(
            rendered.contains("it advertised: grok.com, oidc"),
            "{rendered}"
        );
        client.shutdown().await;
    }

    #[tokio::test]
    async fn authenticate_acp_client_falls_back_to_the_next_allowlisted_method() {
        let (client, mut server_in, mut server_out) = make_duplex_pair();
        let server = tokio::spawn(async move {
            let first = read_json_line(&mut server_in).await.expect("authenticate");
            assert_eq!(first["method"], "authenticate");
            assert_eq!(
                first["params"],
                json!({ "methodId": "xai.api_key", "_meta": { "headless": true } }),
                "the first allowlisted method is tried first"
            );
            send_json_line(
                &mut server_out,
                &json!({
                    "jsonrpc": "2.0",
                    "id": first["id"],
                    "error": {
                        "code": -32000,
                        "message": "Authentication required",
                        "data": "Set XAI_API_KEY or add api_key/env_key to config.toml."
                    }
                }),
            )
            .await;

            let second = read_json_line(&mut server_in).await.expect("authenticate");
            assert_eq!(second["method"], "authenticate");
            assert_eq!(
                second["params"],
                json!({ "methodId": "cached_token", "_meta": { "headless": true } }),
                "a refusal sends hrdr on to the next allowlisted method"
            );
            send_json_line(
                &mut server_out,
                &json!({ "jsonrpc": "2.0", "id": second["id"], "result": {} }),
            )
            .await;
        });
        let spec = builtin_acp_preset("grok-acp").expect("grok-acp preset");
        let init = initialize_with_auth_methods(&["xai.api_key", "cached_token"]);
        authenticate_acp_client(&client, &spec, &init)
            .await
            .expect("the second allowlisted method authenticates");
        client.shutdown().await;
        server.await.expect("server task");
    }

    #[tokio::test]
    async fn authenticate_acp_client_surfaces_the_last_refusal_when_every_candidate_fails() {
        let (client, mut server_in, mut server_out) = make_duplex_pair();
        let server = tokio::spawn(async move {
            for method_id in ["xai.api_key", "cached_token"] {
                let req = read_json_line(&mut server_in).await.expect("authenticate");
                assert_eq!(req["params"]["methodId"].as_str(), Some(method_id));
                send_json_line(
                    &mut server_out,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": req["id"],
                        "error": {
                            "code": -32000,
                            "message": format!("refused {method_id}")
                        }
                    }),
                )
                .await;
            }
        });
        let spec = builtin_acp_preset("grok-acp").expect("grok-acp preset");
        let init = initialize_with_auth_methods(&["xai.api_key", "cached_token"]);
        let err = authenticate_acp_client(&client, &spec, &init)
            .await
            .expect_err("every allowlisted method refused");
        match err {
            AcpError::Rpc(rpc) => {
                assert_eq!(rpc.code, -32000);
                assert_eq!(
                    rpc.message, "refused cached_token",
                    "the last refusal is what surfaces"
                );
            }
            other => panic!("expected AcpError::Rpc, got: {other}"),
        }
        client.shutdown().await;
        server.await.expect("server task");
    }

    #[tokio::test]
    async fn authenticate_acp_client_sends_nothing_without_an_allowlist() {
        let (client, mut server_in, _server_out) = make_duplex_pair();
        let init = initialize_with_auth_methods(&["oauth", "api-key"]);
        authenticate_acp_client(&client, &probe_spec("agy"), &init)
            .await
            .expect("an empty allowlist sends nothing");
        assert!(
            timeout(Duration::from_millis(150), read_json_line(&mut server_in))
                .await
                .is_err(),
            "an empty allowlist must not send an authenticate request"
        );
        client.shutdown().await;
    }

    #[tokio::test]
    async fn probe_acp_client_authenticates_after_initialize_and_before_session_new() {
        let (client, mut server_in, mut server_out) = make_duplex_pair();
        let server = tokio::spawn(async move {
            let init_req = read_json_line(&mut server_in).await.expect("init");
            assert_eq!(init_req["method"], "initialize");
            send_json_line(
                &mut server_out,
                &json!({
                    "jsonrpc": "2.0",
                    "id": init_req["id"],
                    "result": {
                        "protocolVersion": 1,
                        "agentInfo": { "name": "grok", "version": "1.0.0" },
                        "authMethods": [
                            { "id": "grok.com", "name": "Grok" },
                            { "id": "cached_token", "name": "Cached token" }
                        ]
                    }
                }),
            )
            .await;

            let auth_req = read_json_line(&mut server_in).await.expect("authenticate");
            assert_eq!(auth_req["method"], "authenticate");
            assert_eq!(
                auth_req["params"],
                json!({ "methodId": "cached_token", "_meta": { "headless": true } })
            );
            send_json_line(
                &mut server_out,
                &json!({ "jsonrpc": "2.0", "id": auth_req["id"], "result": {} }),
            )
            .await;

            let new_req = read_json_line(&mut server_in).await.expect("session/new");
            assert_eq!(new_req["method"], "session/new");
            send_json_line(
                &mut server_out,
                &json!({
                    "jsonrpc": "2.0",
                    "id": new_req["id"],
                    "result": {
                        "sessionId": "sess-grok",
                        "models": {
                            "currentModelId": "grok-4.6",
                            "availableModels": [
                                { "modelId": "grok-4.6", "name": "Grok 4.6" }
                            ]
                        }
                    }
                }),
            )
            .await;
        });
        let spec = builtin_acp_preset("grok-acp").expect("grok-acp preset");
        let probed = probe_acp_client(&client, &spec, Path::new("/tmp"), Duration::from_secs(5))
            .await
            .expect("the probe authenticates before creating the session");
        assert_eq!(probed.current_model_id.as_deref(), Some("grok-4.6"));
        client.shutdown().await;
        server.await.expect("server task");
    }

    #[tokio::test]
    async fn probe_acp_client_fails_when_the_agent_advertises_no_allowlisted_method() {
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
                        "authMethods": [{ "id": "grok.com", "name": "Grok" }]
                    }
                }),
            )
            .await;
        });
        let spec = builtin_acp_preset("grok-acp").expect("grok-acp preset");
        let err = probe_acp_client(&client, &spec, Path::new("/tmp"), Duration::from_secs(5))
            .await
            .expect_err("an agent with no allowlisted method fails the probe");
        assert!(
            matches!(err, AcpError::AuthMethodUnavailable { .. }),
            "{err}"
        );
        client.shutdown().await;
        server.await.expect("server task");
    }

    #[test]
    fn builtin_presets_record_which_agents_report_no_cost() {
        for spec in builtin_acp_presets() {
            let expected = !matches!(spec.name.as_str(), "gemini-acp" | "codex-acp" | "agy");
            assert_eq!(spec.reports_cost, expected, "{}", spec.name);
        }
    }

    #[test]
    fn a_spec_without_reports_cost_defaults_to_true() {
        let spec: AcpServerSpec = serde_json::from_value(json!({
            "name": "custom",
            "command": "custom-acp",
            "billing": "metered"
        }))
        .expect("a spec without reports_cost deserializes");
        assert!(spec.reports_cost);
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

        // The same directory reached through a relative PATH entry is not
        // searched: it would resolve against the open folder.
        let cwd = std::env::current_dir().unwrap();
        if let Some(relative) = hrdr_test_support::relative_path(&cwd, dir.path()) {
            assert!(
                detect_installed_acp_presets_in_path(Some(relative.as_os_str())).is_empty(),
                "a relative PATH entry must not supply an ACP preset"
            );
        } else {
            eprintln!(
                "skipping the relative PATH entry: the temp directory is on a different drive than the working directory"
            );
        }

        assert!(detect_installed_acp_presets_in_path(None).is_empty());
        assert!(detect_installed_acp_presets_in_path(Some(OsStr::new(""))).is_empty());
        let empty = tempfile::tempdir().expect("tempdir");
        assert!(
            detect_installed_acp_presets_in_path(Some(empty.path().as_os_str())).is_empty(),
            "an empty path finds no preset, even through a system directory or inherited PATH"
        );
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

    /// Every session request that carries a `cwd` sends the same unix-style
    /// rendering. `C:\repo\project` has separators on Windows only, so off
    /// Windows it is one name and is sent as it is.
    #[tokio::test]
    async fn session_requests_send_cwd_with_unix_style_separators() {
        let cwd = r"C:\repo\project";
        let expected = if cfg!(windows) {
            "C:/repo/project"
        } else {
            cwd
        };
        let (client, mut server_in, mut server_out) = make_duplex_pair();

        let server = tokio::spawn(async move {
            for (method, result) in [
                ("session/new", json!({ "sessionId": "sess-win" })),
                ("session/load", json!({})),
                ("session/resume", json!({})),
                ("session/list", json!({ "sessions": [] })),
            ] {
                let req = read_json_line(&mut server_in).await.expect("session req");
                assert_eq!(req["method"], method);
                assert_eq!(req["params"]["cwd"], expected, "{method}");
                send_json_line(
                    &mut server_out,
                    &json!({ "jsonrpc": "2.0", "id": req["id"], "result": result }),
                )
                .await;
            }
        });

        client
            .session_new(Path::new(cwd))
            .await
            .expect("session_new");
        client
            .session_load("sess-win", Path::new(cwd))
            .await
            .expect("session_load");
        client
            .session_resume("sess-win", Path::new(cwd))
            .await
            .expect("session_resume");
        client
            .session_list(Some(Path::new(cwd)), None)
            .await
            .expect("session_list");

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
                        input: None,
                    },
                    AcpCommandInfo {
                        name: "plan".to_string(),
                        description: String::new(),
                        input: None,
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

    async fn answer_initialize<R, W>(server_in: &mut R, server_out: &mut W, caps: Value)
    where
        R: AsyncBufRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let req = read_json_line(server_in).await.expect("init req");
        assert_eq!(req["method"], "initialize");
        send_json_line(
            server_out,
            &json!({
                "jsonrpc": "2.0",
                "id": req["id"],
                "result": { "protocolVersion": 1, "agentCapabilities": caps }
            }),
        )
        .await;
    }

    /// The RFD's Codex mapping example.
    fn rfd_codex_snapshot() -> Value {
        json!({
            "pools": [
                {
                    "poolId": "codex",
                    "state": "available",
                    "meters": [
                        {
                            "meterId": "primary",
                            "usedPercent": 42,
                            "window": "PT5H",
                            "resetsAt": "2026-10-06T18:00:00Z"
                        },
                        {
                            "meterId": "secondary",
                            "usedPercent": 17,
                            "window": "P7D",
                            "resetsAt": "2026-10-11T09:00:00Z"
                        }
                    ]
                },
                {
                    "poolId": "credits",
                    "label": "Credits",
                    "state": "available",
                    "meters": [
                        { "meterId": "balance", "remaining": 118.5, "unit": "credits" },
                        {
                            "meterId": "spend_cap",
                            "label": "Monthly spend limit",
                            "used": 31.5,
                            "limit": 150,
                            "unit": "credits",
                            "window": "P1M"
                        }
                    ]
                }
            ]
        })
    }

    #[test]
    fn initialize_result_detects_the_quota_capability() {
        let caps = |v: Value| InitializeResult {
            agent_capabilities: v,
            ..Default::default()
        };
        assert!(!InitializeResult::default().supports_quota());
        assert!(!caps(json!({ "quota": null })).supports_quota());
        assert!(caps(json!({ "quota": {} })).supports_quota());
    }

    /// Without `quota` in `initialize`, neither `quota/status` call sends a
    /// frame: the next thing the agent reads is the `session/new` that follows.
    #[tokio::test]
    async fn quota_status_is_never_sent_to_an_agent_without_the_capability() {
        let (client, mut server_in, mut server_out) = make_duplex_pair();
        let server = tokio::spawn(async move {
            answer_initialize(&mut server_in, &mut server_out, json!({})).await;
            let next = read_json_line(&mut server_in).await.expect("next frame");
            assert_eq!(next["method"], "session/new", "{next}");
            send_json_line(
                &mut server_out,
                &json!({ "jsonrpc": "2.0", "id": next["id"], "result": { "sessionId": "s" } }),
            )
            .await;
        });

        client.initialize().await.expect("initialize");
        assert!(!client.supports_quota());
        assert_eq!(client.quota_status().await.expect("no call"), None);
        client.request_quota_status().await.expect("no call");
        client
            .session_new(Path::new("/tmp"))
            .await
            .expect("session/new");
        assert_eq!(client.quota_snapshot(), None);
        server.await.expect("server task");
    }

    /// With `quota` advertised, `quota/status` returns the agent's snapshot
    /// (the RFD's Codex example) and the connection keeps it; a later failed
    /// `quota/status` leaves quota unknown.
    #[tokio::test]
    async fn quota_status_returns_and_keeps_the_agents_snapshot() {
        let (client, mut server_in, mut server_out) = make_duplex_pair();
        let server = tokio::spawn(async move {
            answer_initialize(&mut server_in, &mut server_out, json!({ "quota": {} })).await;
            let req = read_json_line(&mut server_in).await.expect("quota/status");
            assert_eq!(req["method"], "quota/status");
            assert_eq!(req["params"], json!({}));
            send_json_line(
                &mut server_out,
                &json!({ "jsonrpc": "2.0", "id": req["id"], "result": rfd_codex_snapshot() }),
            )
            .await;
            let req = read_json_line(&mut server_in)
                .await
                .expect("quota/status 2");
            assert_eq!(req["method"], "quota/status");
            send_json_line(
                &mut server_out,
                &json!({
                    "jsonrpc": "2.0",
                    "id": req["id"],
                    "error": { "code": -32603, "message": "usage endpoint down" }
                }),
            )
            .await;
        });

        client.initialize().await.expect("initialize");
        assert!(client.supports_quota());
        let status = client
            .quota_status()
            .await
            .expect("quota/status")
            .expect("a snapshot");
        let ids: Vec<&str> = status.pools.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, ["codex", "credits"]);
        let spend_cap = &status.pools[1].meters[1];
        assert_eq!(spend_cap.display_label(), "Monthly spend limit");
        assert!(
            spend_cap.window_secs.is_some_and(|w| w >= 28 * 86_400),
            "P1M is a month"
        );
        assert_eq!(client.quota_snapshot(), Some(status));

        let err = client.quota_status().await.expect_err("agent refused");
        assert!(matches!(err, AcpError::Rpc(_)), "{err}");
        assert_eq!(client.quota_snapshot(), None, "quota is unknown now");
        server.await.expect("server task");
    }

    /// A `quota/status_update` pushed while a prompt is in flight replaces the
    /// snapshot whole, and does not reach the prompt's update callback.
    #[tokio::test]
    async fn a_quota_status_update_mid_prompt_replaces_the_snapshot() {
        let (client, mut server_in, mut server_out) = make_duplex_pair();
        let client = Arc::new(client);
        let server = tokio::spawn(async move {
            answer_initialize(&mut server_in, &mut server_out, json!({ "quota": {} })).await;
            let req = read_json_line(&mut server_in).await.expect("quota/status");
            send_json_line(
                &mut server_out,
                &json!({ "jsonrpc": "2.0", "id": req["id"], "result": rfd_codex_snapshot() }),
            )
            .await;
            let prompt = read_json_line(&mut server_in).await.expect("prompt");
            assert_eq!(prompt["method"], "session/prompt");
            send_json_line(
                &mut server_out,
                &json!({
                    "jsonrpc": "2.0",
                    "method": "quota/status_update",
                    "params": { "pools": [{
                        "poolId": "plan",
                        "label": "Plan usage",
                        "state": "exhausted",
                        "meters": [{
                            "meterId": "five_hour",
                            "usedPercent": 100,
                            "window": "PT5H",
                            "resetsAt": "2026-10-06T18:00:00Z",
                            "status": "exceeded"
                        }]
                    }] }
                }),
            )
            .await;
            send_json_line(
                &mut server_out,
                &json!({
                    "jsonrpc": "2.0",
                    "id": prompt["id"],
                    "result": { "stopReason": "end_turn" }
                }),
            )
            .await;
        });

        client.initialize().await.expect("initialize");
        client.quota_status().await.expect("quota/status");
        let mut updates = 0;
        client
            .session_prompt(
                "s",
                vec![ContentBlock::text("go")],
                |_| updates += 1,
                |_| async { PermissionOutcome::Cancelled },
            )
            .await
            .expect("prompt");
        assert_eq!(updates, 0, "a quota push is not a session update");
        let status = client.quota_snapshot().expect("the pushed snapshot");
        let ids: Vec<&str> = status.pools.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, ["plan"], "codex and credits are gone");
        assert_eq!(
            status.pools[0].state,
            Some(crate::QuotaPoolState::Exhausted)
        );
        server.await.expect("server task");
    }

    /// A `-32003` reply keeps its `QuotaExceededErrorData`.
    #[tokio::test]
    async fn a_quota_exceeded_prompt_reply_carries_its_error_data() {
        let (client, mut server_in, mut server_out) = make_duplex_pair();
        let server = tokio::spawn(async move {
            let prompt = read_json_line(&mut server_in).await.expect("prompt");
            send_json_line(
                &mut server_out,
                &json!({
                    "jsonrpc": "2.0",
                    "id": prompt["id"],
                    "error": {
                        "code": -32003,
                        "message": "5-hour limit reached",
                        "data": {
                            "poolId": "plan",
                            "meterId": "five_hour",
                            "resetsAt": "2026-10-06T18:00:00Z"
                        }
                    }
                }),
            )
            .await;
        });
        let err = client
            .session_prompt(
                "s",
                vec![ContentBlock::text("go")],
                |_| {},
                |_| async { PermissionOutcome::Cancelled },
            )
            .await
            .expect_err("quota exceeded");
        let AcpError::Rpc(rpc) = err else {
            panic!("expected an RPC error, got {err}");
        };
        let data = quota::quota_exceeded(&rpc).expect("-32003");
        assert_eq!(
            data,
            QuotaExceededErrorData {
                pool_id: Some("plan".to_string()),
                meter_id: Some("five_hour".to_string()),
                resets_at: Some("2026-10-06T18:00:00Z".to_string()),
            }
        );
        server.await.expect("server task");
    }

    /// A `quota/status` the agent never answers gives up at its timeout and
    /// keeps the snapshot the connection already holds.
    #[tokio::test]
    async fn an_unanswered_quota_status_times_out_and_keeps_the_last_snapshot() {
        let (client, mut server_in, mut server_out) = make_duplex_pair();
        let (done_tx, done_rx) = oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            answer_initialize(&mut server_in, &mut server_out, json!({ "quota": {} })).await;
            let req = read_json_line(&mut server_in).await.expect("quota/status");
            send_json_line(
                &mut server_out,
                &json!({ "jsonrpc": "2.0", "id": req["id"], "result": rfd_codex_snapshot() }),
            )
            .await;
            let req = read_json_line(&mut server_in)
                .await
                .expect("quota/status 2");
            assert_eq!(req["method"], "quota/status");
            // Never answered; hold the transport open until the test is done.
            let _ = done_rx.await;
        });

        client.initialize().await.expect("initialize");
        let first = client
            .quota_status()
            .await
            .expect("first")
            .expect("a snapshot");
        let limit = Duration::from_millis(50);
        let err = client
            .quota_status_within(limit)
            .await
            .expect_err("no answer");
        assert!(
            matches!(
                err,
                AcpError::Timeout {
                    operation: "quota/status",
                    duration
                } if duration == limit
            ),
            "{err}"
        );
        assert_eq!(client.quota_snapshot(), Some(first));
        let _ = done_tx.send(());
        server.await.expect("server task");
    }

    /// A push after a reply replaces it, and a malformed push (`{}`, no
    /// `pools`) leaves quota unknown rather than empty.
    #[tokio::test]
    async fn a_push_after_a_reply_replaces_it_and_a_malformed_push_clears_it() {
        let (client, mut server_in, mut server_out) = make_duplex_pair();
        let (step_tx, mut step_rx) = mpsc::unbounded_channel::<()>();
        let server = tokio::spawn(async move {
            answer_initialize(&mut server_in, &mut server_out, json!({ "quota": {} })).await;
            let req = read_json_line(&mut server_in).await.expect("quota/status");
            send_json_line(
                &mut server_out,
                &json!({ "jsonrpc": "2.0", "id": req["id"], "result": rfd_codex_snapshot() }),
            )
            .await;
            step_rx.recv().await.expect("step 1");
            send_json_line(
                &mut server_out,
                &json!({
                    "jsonrpc": "2.0",
                    "method": "quota/status_update",
                    "params": { "pools": [{ "poolId": "plan", "meters": [] }] }
                }),
            )
            .await;
            step_rx.recv().await.expect("step 2");
            send_json_line(
                &mut server_out,
                &json!({ "jsonrpc": "2.0", "method": "quota/status_update", "params": {} }),
            )
            .await;
            step_rx.recv().await.expect("step 3");
        });

        async fn wait_for(client: &AcpClient, want: impl Fn(Option<AcpQuotaStatus>) -> bool) {
            timeout(Duration::from_secs(5), async {
                while !want(client.quota_snapshot()) {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("the snapshot changes");
        }

        client.initialize().await.expect("initialize");
        client.quota_status().await.expect("quota/status");
        step_tx.send(()).unwrap();
        wait_for(&client, |s| {
            s.is_some_and(|s| s.pools.len() == 1 && s.pools[0].id == "plan")
        })
        .await;
        step_tx.send(()).unwrap();
        wait_for(&client, |s| s.is_none()).await;
        step_tx.send(()).unwrap();
        server.await.expect("server task");
    }

    /// A refresh that fails keeps what the connection still holds next to the
    /// error: here the transport closed after a snapshot arrived.
    #[tokio::test]
    async fn a_failed_refresh_keeps_the_cached_pools_beside_its_error() {
        let (client, mut server_in, mut server_out) = make_duplex_pair();
        let server = tokio::spawn(async move {
            answer_initialize(&mut server_in, &mut server_out, json!({ "quota": {} })).await;
            let req = read_json_line(&mut server_in).await.expect("quota/status");
            send_json_line(
                &mut server_out,
                &json!({ "jsonrpc": "2.0", "id": req["id"], "result": rfd_codex_snapshot() }),
            )
            .await;
        });
        let client = Arc::new(client);
        client.initialize().await.expect("initialize");
        client.quota_status().await.expect("quota/status");
        server.await.expect("server task");

        let quota = AcpQuota::new(
            Some("Max".to_string()),
            Arc::clone(&client),
            AcpBilling::Subscription,
            true,
            Arc::new(Mutex::new(cost::AcpCostTracker::default())),
        );
        let live = quota.refresh().await;
        assert!(live.error.is_some(), "the closed transport is reported");
        assert_eq!(live.tier.as_deref(), Some("Max"));
        let ids: Vec<String> = live
            .pools
            .expect("the cached pools stay")
            .into_iter()
            .map(|p| p.id)
            .collect();
        assert_eq!(ids, ["codex", "credits"]);
    }

    /// A fake agent advertising `quota`: answers `initialize`, then each
    /// `quota/status` with the next of `snapshots`, first waiting on `gate`
    /// before the second reply and firing `on_second` when the second request
    /// arrives.
    async fn serve_quota<R, W>(
        mut server_in: R,
        mut server_out: W,
        snapshots: [Value; 2],
        gate: Option<oneshot::Receiver<()>>,
        on_second: Option<oneshot::Sender<()>>,
    ) where
        R: AsyncBufRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        answer_initialize(&mut server_in, &mut server_out, json!({ "quota": {} })).await;
        let (mut gate, mut on_second) = (gate, on_second);
        for (i, snapshot) in snapshots.into_iter().enumerate() {
            let req = read_json_line(&mut server_in).await.expect("quota/status");
            assert_eq!(req["method"], "quota/status");
            if i == 1 {
                if let Some(tx) = on_second.take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = gate.take() {
                    rx.await.expect("the other agent was asked");
                }
            }
            send_json_line(
                &mut server_out,
                &json!({ "jsonrpc": "2.0", "id": req["id"], "result": snapshot }),
            )
            .await;
        }
    }

    fn one_pool(id: &str) -> Value {
        json!({ "pools": [{ "poolId": id, "meters": [] }] })
    }

    /// Every agent is asked at once: A holds its answer until B has been asked,
    /// so asking one after the other never finishes. B's fresh answer, not its
    /// cached snapshot, then fills its card.
    #[tokio::test]
    async fn acp_quota_refreshes_run_at_once_and_fill_their_cards() {
        let (a, a_in, a_out) = make_duplex_pair();
        let (b, b_in, b_out) = make_duplex_pair();
        let (b_asked_tx, b_asked_rx) = oneshot::channel();
        let a_server = tokio::spawn(serve_quota(
            a_in,
            a_out,
            [one_pool("a_cached"), one_pool("a_fresh")],
            Some(b_asked_rx),
            None,
        ));
        let b_server = tokio::spawn(serve_quota(
            b_in,
            b_out,
            [one_pool("b_cached"), one_pool("b_fresh")],
            None,
            Some(b_asked_tx),
        ));
        let (a, b) = (Arc::new(a), Arc::new(b));
        for client in [&a, &b] {
            client.initialize().await.expect("initialize");
            client.quota_status().await.expect("cached snapshot");
        }

        let sources = BTreeMap::from([
            (
                "a".to_string(),
                AcpQuota::new(
                    None,
                    Arc::clone(&a),
                    AcpBilling::Metered,
                    true,
                    Arc::new(Mutex::new(cost::AcpCostTracker::default())),
                ),
            ),
            (
                "b".to_string(),
                AcpQuota::new(
                    None,
                    Arc::clone(&b),
                    AcpBilling::Metered,
                    true,
                    Arc::new(Mutex::new(cost::AcpCostTracker::default())),
                ),
            ),
        ]);
        let refreshed = timeout(Duration::from_secs(2), quota::refresh_acp_quota(sources))
            .await
            .expect("asked at once, not one after the other");

        let card = |provider: &str| crate::ProviderUsageSnapshot {
            provider: provider.to_string(),
            auth_kind: crate::ProviderAuthKind::Acp,
            billing: crate::ProviderBilling::Metered,
            weekly: crate::PeriodTotals::default(),
            monthly: crate::PeriodTotals::default(),
            source: crate::UsageSource::None,
            fetched_at: None,
            error: None,
            today_cost_usd: None,
            console_url: None,
            usage_route: None,
        };
        let mut snapshots = vec![card("a"), card("b")];
        quota::apply_acp_refresh(&mut snapshots, refreshed);
        let pool_ids = |snap: &crate::ProviderUsageSnapshot| match &snap.billing {
            crate::ProviderBilling::Acp { pools, .. } => {
                pools.iter().map(|p| p.id.clone()).collect::<Vec<_>>()
            }
            other => panic!("an ACP card, got {other:?}"),
        };
        assert_eq!(pool_ids(&snapshots[0]), ["a_fresh"]);
        assert_eq!(
            pool_ids(&snapshots[1]),
            ["b_fresh"],
            "the fresh answer, not the cached one"
        );
        assert_eq!(snapshots[1].source, crate::UsageSource::Acp);
        a_server.await.expect("server a");
        b_server.await.expect("server b");
    }

    async fn wait_for_billing(client: &AcpClient, want: Option<AcpBilling>) {
        timeout(Duration::from_secs(5), async {
            while client.detected_billing() != want {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the detected billing changes");
    }

    /// `_auth/status_update` maps `account` to subscription and `api_key`,
    /// `external` and `gateway` to metered, and every later update re-applies
    /// the mapping (including clearing it for `none`). The ACP RFD's
    /// `auth/status_update` reads the active account's kind too.
    #[tokio::test]
    async fn auth_status_updates_map_and_reapply_detected_billing() {
        let (client, _server_in, mut server_out) = make_duplex_pair();
        let (step_tx, mut step_rx) = mpsc::unbounded_channel::<()>();
        let server = tokio::spawn(async move {
            for kind in ["account", "api_key", "external", "gateway", "none"] {
                step_rx.recv().await.expect("step");
                send_json_line(
                    &mut server_out,
                    &json!({
                        "jsonrpc": "2.0",
                        "method": "_auth/status_update",
                        "params": { "authStatus": { "kind": kind } }
                    }),
                )
                .await;
            }
            step_rx.recv().await.expect("step");
            send_json_line(
                &mut server_out,
                &json!({
                    "jsonrpc": "2.0",
                    "method": "auth/status_update",
                    "params": {
                        "state": "authenticated",
                        "accounts": [{
                            "label": "Claude Max",
                            "active": true,
                            "_meta": { "claudeCode": { "kind": "account" } }
                        }]
                    }
                }),
            )
            .await;
        });
        for (kind, want) in [
            ("account", Some(AcpBilling::Subscription)),
            ("api_key", Some(AcpBilling::Metered)),
            ("external", Some(AcpBilling::Metered)),
            ("gateway", Some(AcpBilling::Metered)),
            ("none", None),
            ("rfd account", Some(AcpBilling::Subscription)),
        ] {
            step_tx.send(()).unwrap();
            wait_for_billing(&client, want).await;
            assert_eq!(client.detected_billing(), want, "{kind}");
        }
        drop(step_tx);
        server.await.expect("server task");
    }

    /// When the agent advertises `agentCapabilities.auth.status`, one
    /// `auth/status` request reads the active account's `_meta.claudeCode.kind`
    /// into the detected-billing slot.
    #[tokio::test]
    async fn auth_status_reply_reads_the_active_accounts_claude_code_kind() {
        let (client, mut server_in, mut server_out) = make_duplex_pair();
        let server = tokio::spawn(async move {
            answer_initialize(
                &mut server_in,
                &mut server_out,
                json!({ "auth": { "status": {} } }),
            )
            .await;
            let req = read_json_line(&mut server_in).await.expect("auth/status");
            assert_eq!(req["method"], "auth/status");
            assert_eq!(req["params"], json!({}));
            send_json_line(
                &mut server_out,
                &json!({
                    "jsonrpc": "2.0",
                    "id": req["id"],
                    "result": {
                        "state": "authenticated",
                        "accounts": [{
                            "label": "Claude Max",
                            "active": true,
                            "_meta": { "claudeCode": { "kind": "account" } }
                        }]
                    }
                }),
            )
            .await;
        });
        client.initialize().await.expect("initialize");
        assert!(client.supports_auth_status());
        assert_eq!(
            client.request_auth_status().await,
            Some(AcpBilling::Subscription)
        );
        assert_eq!(client.detected_billing(), Some(AcpBilling::Subscription));
        server.await.expect("server task");
    }

    /// A reply and a newer `_auth/status_update` arriving back to back leave
    /// the notification's billing in place: the reader stores both in wire
    /// order before the awaiting request returns.
    #[tokio::test]
    async fn a_back_to_back_auth_status_update_wins_over_the_older_reply() {
        let (client, mut server_in, mut server_out) = make_duplex_pair();
        let server = tokio::spawn(async move {
            answer_initialize(
                &mut server_in,
                &mut server_out,
                json!({ "auth": { "status": {} } }),
            )
            .await;
            let req = read_json_line(&mut server_in).await.expect("auth/status");
            assert_eq!(req["method"], "auth/status");
            let reply = json!({
                "jsonrpc": "2.0",
                "id": req["id"],
                "result": {
                    "state": "authenticated",
                    "accounts": [{
                        "label": "Claude Max",
                        "active": true,
                        "_meta": { "claudeCode": { "kind": "account" } }
                    }]
                }
            });
            let update = json!({
                "jsonrpc": "2.0",
                "method": "_auth/status_update",
                "params": { "authStatus": { "kind": "api_key" } }
            });
            let mut bytes = serde_json::to_vec(&reply).expect("reply");
            bytes.push(b'\n');
            bytes.extend(serde_json::to_vec(&update).expect("update"));
            bytes.push(b'\n');
            server_out.write_all(&bytes).await.expect("write frames");
            server_out.flush().await.expect("flush frames");
        });
        client.initialize().await.expect("initialize");
        let billing = client.request_auth_status().await;
        wait_for_billing(&client, Some(AcpBilling::Metered)).await;
        assert_eq!(
            client.detected_billing(),
            Some(AcpBilling::Metered),
            "the newer update wins over the older reply"
        );
        assert_eq!(
            billing,
            Some(AcpBilling::Metered),
            "the reply task reads the billing the reader already updated"
        );
        server.await.expect("server task");
    }

    /// A `-32601` reply to `auth/status` is not an error: detection just finds
    /// nothing and the preset default applies.
    #[tokio::test]
    async fn auth_status_method_not_found_is_no_detected_billing() {
        let (client, mut server_in, mut server_out) = make_duplex_pair();
        let server = tokio::spawn(async move {
            answer_initialize(
                &mut server_in,
                &mut server_out,
                json!({ "auth": { "status": {} } }),
            )
            .await;
            let req = read_json_line(&mut server_in).await.expect("auth/status");
            assert_eq!(req["method"], "auth/status");
            send_json_line(
                &mut server_out,
                &json!({
                    "jsonrpc": "2.0",
                    "id": req["id"],
                    "error": { "code": -32601, "message": "method not found: auth/status" }
                }),
            )
            .await;
        });
        client.initialize().await.expect("initialize");
        assert_eq!(client.request_auth_status().await, None);
        assert_eq!(client.detected_billing(), None);
        server.await.expect("server task");
    }

    /// Without `agentCapabilities.auth.status`, `auth/status` is never sent:
    /// the next frame the agent sees is the `session/new` that follows.
    #[tokio::test]
    async fn auth_status_is_never_sent_to_an_agent_without_the_capability() {
        let (client, mut server_in, mut server_out) = make_duplex_pair();
        let server = tokio::spawn(async move {
            answer_initialize(&mut server_in, &mut server_out, json!({})).await;
            let next = read_json_line(&mut server_in).await.expect("next frame");
            assert_eq!(next["method"], "session/new", "{next}");
            send_json_line(
                &mut server_out,
                &json!({ "jsonrpc": "2.0", "id": next["id"], "result": { "sessionId": "s" } }),
            )
            .await;
        });
        client.initialize().await.expect("initialize");
        assert!(!client.supports_auth_status());
        assert_eq!(client.request_auth_status().await, None);
        client
            .session_new(Path::new("/tmp"))
            .await
            .expect("session/new");
        assert_eq!(client.detected_billing(), None);
        server.await.expect("server task");
    }

    /// `AcpQuota::cached` reports the effective billing and its provenance: a
    /// configured billing always wins over the agent's detected kind, an unset
    /// one takes the detected kind, and otherwise the preset default.
    #[tokio::test]
    async fn cached_quota_reports_effective_billing_and_where_it_came_from() {
        let (client, _server_in, _server_out) = make_duplex_pair();
        let client = Arc::new(client);
        let empty_cost = || Arc::new(Mutex::new(cost::AcpCostTracker::default()));
        let configured = AcpQuota::new(
            None,
            Arc::clone(&client),
            AcpBilling::Subscription,
            true,
            empty_cost(),
        );
        let unset = AcpQuota::new(
            None,
            Arc::clone(&client),
            AcpBilling::Subscription,
            false,
            empty_cost(),
        );
        assert_eq!(unset.cached().billing, Some(AcpBilling::Subscription));
        assert_eq!(
            unset.cached().billing_source,
            Some(AcpBillingSource::Default),
            "no detected auth kind: the preset default applies"
        );
        store_detected_billing(&client.detected_billing, Some(AcpBilling::Metered));
        assert_eq!(unset.cached().billing, Some(AcpBilling::Metered));
        assert_eq!(
            unset.cached().billing_source,
            Some(AcpBillingSource::Detected)
        );
        assert_eq!(
            configured.cached().billing,
            Some(AcpBilling::Subscription),
            "configured billing wins over the detected kind"
        );
        assert_eq!(
            configured.cached().billing_source,
            Some(AcpBillingSource::Configured)
        );
    }

    #[tokio::test]
    async fn session_set_config_option_sends_camel_case_params_and_returns_config_options() {
        let (client, mut server_in, mut server_out) = make_duplex_pair();
        let server = tokio::spawn(async move {
            let req = read_json_line(&mut server_in)
                .await
                .expect("session/set_config_option");
            assert_eq!(req["method"], "session/set_config_option");
            assert_eq!(req["params"]["sessionId"], "sess-opt");
            assert_eq!(req["params"]["configId"], "model");
            assert_eq!(req["params"]["value"], "m-2");
            send_json_line(
                &mut server_out,
                &json!({
                    "jsonrpc": "2.0",
                    "id": req["id"],
                    "result": {
                        "configOptions": [{
                            "id": "model",
                            "name": "Model",
                            "category": "model",
                            "currentValue": "m-2",
                            "options": [
                                { "value": "m-1", "name": "Model 1" },
                                { "value": "m-2", "name": "Model 2" }
                            ]
                        }]
                    }
                }),
            )
            .await;
        });

        let options = client
            .session_set_config_option("sess-opt", "model", "m-2")
            .await
            .expect("session_set_config_option succeeds");
        assert_eq!(options.len(), 1);
        assert_eq!(options[0].current_value.as_deref(), Some("m-2"));
        assert_eq!(options[0].parsed_values().len(), 2);

        client.shutdown().await;
        server.await.expect("server task");
    }

    #[tokio::test]
    async fn probe_acp_client_synthesizes_models_and_modes_from_config_options() {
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
                        "agentInfo": { "name": "config-acp", "version": "0.1.0" }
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
                        "sessionId": "probe-conf",
                        "configOptions": [
                            {
                                "id": "model",
                                "name": "Model",
                                "category": "model",
                                "currentValue": "m-2",
                                "options": [
                                    { "value": "m-1", "name": "Model 1" },
                                    {
                                        "group": "Pro",
                                        "name": "Pro",
                                        "options": [
                                            {
                                                "value": "m-2",
                                                "name": "Model 2",
                                                "description": "Pro tier"
                                            }
                                        ]
                                    }
                                ]
                            },
                            {
                                "id": "mode",
                                "name": "Mode",
                                "category": "mode",
                                "currentValue": "plan",
                                "options": [
                                    { "value": "code", "name": "Code" },
                                    { "value": "plan", "name": "Plan" }
                                ]
                            }
                        ]
                    }
                }),
            )
            .await;
        });

        let probed = probe_acp_client(
            &client,
            &probe_spec("agy"),
            Path::new("/tmp"),
            Duration::from_secs(5),
        )
        .await
        .expect("probe");
        assert_eq!(probed.current_model_id.as_deref(), Some("m-2"));
        let model_ids: Vec<&str> = probed
            .available_models
            .iter()
            .map(|model| model.model_id.as_str())
            .collect();
        assert_eq!(model_ids, ["m-1", "m-2"]);
        assert_eq!(
            probed.available_models[1].description.as_deref(),
            Some("Pro tier")
        );
        assert_eq!(probed.current_mode_id.as_deref(), Some("plan"));
        let mode_ids: Vec<&str> = probed
            .available_modes
            .iter()
            .map(|mode| mode.id.as_str())
            .collect();
        assert_eq!(mode_ids, ["code", "plan"]);

        client.shutdown().await;
        server.await.expect("server task");
    }
}
