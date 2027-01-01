//! ACP v1 server: a stdio translator over the session seam.
//!
//! Exposes `initialize`, `session/new`, `session/load`, `session/resume`,
//! `session/list`, `session/close`, `session/prompt`, `session/cancel` and
//! `$/cancel_request`. Stdout carries newline-delimited JSON-RPC 2.0 frames;
//! diagnostics stay on stderr.

mod capabilities;
mod list;
mod permission;
mod replay;
mod rpc;
mod session;
mod translate;

use std::collections::HashMap;
use std::sync::atomic::AtomicU64;
use std::sync::{
    Arc,
    Mutex,
    PoisonError,
};

use serde_json::Value;
use tokio::sync::Mutex as AsyncMutex;
use tokio::task::JoinHandle;

use crate::acp::{
    AcpError,
    ClientCapabilities,
    SharedWriter,
    write_json_line_shared,
};
use crate::{
    AgentConfig,
    AskPolicy,
    SessionService,
    SessionServiceConfig,
    TrustMode,
};

/// What `hrdr acp` passes to [`run`].
pub struct ServerOptions {
    /// The base agent configuration every session inherits.
    pub config: AgentConfig,
    /// Whether the launch asked for `--sandbox jail` (or a jailed config).
    pub explicit_jail: bool,
}

/// Shared ACP server state: the session service, live sessions, the serialized
/// stdout writer and in-flight prompt requests.
pub(super) struct ServerState {
    pub(in crate::acp::server) service: Arc<SessionService>,
    pub(in crate::acp::server) confined_launch: bool,
    /// Whether tool display labels use Unix-style path separators.
    pub(in crate::acp::server) unix_style_paths: bool,
    pub(in crate::acp::server) writer: SharedWriter,
    pub(in crate::acp::server) sessions: session::SessionStore,
    pub(in crate::acp::server) in_flight: Mutex<HashMap<String, String>>,
    /// The capabilities the client advertised in `initialize`. What it
    /// advertises decides which capability-gated updates and client requests
    /// this server may send; nothing advertised means none of them.
    pub(in crate::acp::server) client_capabilities: Mutex<ClientCapabilities>,
    pub(in crate::acp::server) tasks: Mutex<Vec<JoinHandle<()>>>,
    /// Agent-to-client requests awaiting a client response, keyed by the
    /// canonical request id key: `session/request_permission` offers and
    /// `elicitation/create` forms alike.
    pub(in crate::acp::server) pending_requests: Mutex<HashMap<String, permission::PendingRequest>>,
    /// The next id for an agent-to-client JSON-RPC request.
    pub(in crate::acp::server) next_request_id: AtomicU64,
}

/// A JSON-RPC error reply the server is about to send.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct RpcError {
    pub(super) code: i64,
    pub(super) message: String,
    /// Structured error data (for example the budget cap's amounts).
    pub(super) data: Option<Value>,
}

impl RpcError {
    /// Build an error reply.
    pub(super) fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    /// Attach structured `error.data` to this reply.
    pub(super) fn with_data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }

    /// An invalid-params (`-32602`) refusal.
    pub(super) fn invalid_params(message: impl Into<String>) -> Self {
        Self::new(hrdr_tools::mcp::protocol::JSONRPC_INVALID_PARAMS, message)
    }

    /// An internal-error (`-32603`) refusal.
    pub(super) fn internal(message: impl Into<String>) -> Self {
        Self::new(hrdr_tools::mcp::protocol::JSONRPC_INTERNAL_ERROR, message)
    }
}

impl ServerState {
    /// Write one JSON-RPC frame to stdout, logging a write failure to stderr.
    pub(super) async fn send(&self, value: &Value) {
        if let Err(error) = write_json_line_shared(&self.writer, value).await {
            eprintln!("hrdr acp: stdout write failed: {error}");
        }
    }

    /// Write one JSON-RPC frame to stdout, propagating a write failure.
    pub(super) async fn send_checked(&self, value: &Value) -> Result<(), AcpError> {
        write_json_line_shared(&self.writer, value).await
    }

    /// The capabilities the client advertised in `initialize`.
    pub(super) fn client_capabilities(&self) -> ClientCapabilities {
        self.client_capabilities
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Record the capabilities the client advertised in `initialize`.
    pub(super) fn set_client_capabilities(&self, capabilities: ClientCapabilities) {
        *self
            .client_capabilities
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = capabilities;
    }
}

/// Run the ACP server on stdin/stdout until stdin closes.
///
/// # Errors
///
/// Returns the transport error that ended the server.
pub async fn run(options: ServerOptions) -> Result<(), AcpError> {
    let confined_launch =
        options.explicit_jail || options.config.is_jailed() || options.config.is_read_only();
    let unix_style_paths = options.config.unix_style_paths;
    let service = Arc::new(SessionService::new(SessionServiceConfig {
        config: options.config,
        trust: TrustMode::Trusted,
        ask_policy: AskPolicy::Interactive,
    }));
    let writer: SharedWriter = Arc::new(AsyncMutex::new(Box::new(tokio::io::stdout())));
    let state = Arc::new(ServerState {
        service: Arc::clone(&service),
        confined_launch,
        unix_style_paths,
        writer,
        sessions: session::SessionStore::default(),
        in_flight: Mutex::new(HashMap::new()),
        client_capabilities: Mutex::new(ClientCapabilities::default()),
        tasks: Mutex::new(Vec::new()),
        pending_requests: Mutex::new(HashMap::new()),
        next_request_id: AtomicU64::new(1),
    });
    let served = rpc::serve(&state).await;
    let tasks: Vec<JoinHandle<()>> = state
        .tasks
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .drain(..)
        .collect();
    for task in tasks {
        task.abort();
    }
    let notes = service.shutdown().await;
    for note in notes {
        eprintln!("hrdr acp: {note}");
    }
    served
}
