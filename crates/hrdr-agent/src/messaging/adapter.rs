//! Cross-harness adapter node: stdio MCP server, Codex `codex queue` inbound
//! wake forwarder, and prompt-boundary inbox spool for Claude Code / antigravity.
//!
//! Every adapter instance is a single-agent node (`agent = "main"`) holding its
//! own install-certified [`super::SessionKey`] and speaking the same signed
//! envelope protocol as native `hrdr` sessions.

use std::io;
use std::path::{
    Path,
    PathBuf,
};
use std::process::Stdio;
use std::sync::atomic::{
    AtomicU64,
    Ordering,
};
use std::sync::{
    Arc,
    Mutex,
};
use std::time::{
    Duration,
    SystemTime,
    UNIX_EPOCH,
};

use hrdr_tools::local_ipc::Harness;
use hrdr_tools::mcp::protocol::{
    CallToolParams,
    CallToolResult,
    Content,
    InitializeResult,
    JSONRPC_INVALID_REQUEST,
    JSONRPC_METHOD_NOT_FOUND,
    JSONRPC_PARSE_ERROR,
    LineRead,
    METHOD_INITIALIZE,
    METHOD_PING,
    METHOD_TOOLS_CALL,
    METHOD_TOOLS_LIST,
    ServerInfo,
    ToolDescriptor,
    jsonrpc_error,
    jsonrpc_result,
    read_bounded_line,
};
use serde::{
    Deserialize,
    Serialize,
};
use serde_json::{
    Value,
    json,
};
use tokio::io::{
    AsyncBufRead,
    AsyncWrite,
    AsyncWriteExt,
};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::timeout;

use super::Messaging;
use super::discovery::PeerDiscovery;
use super::identity::generate_request_id;
use super::protocol::MAX_MESSAGE_BYTES;
use crate::router::{
    Destination,
    Message,
    MessageRouter,
    body_error,
};
use crate::seam::{
    Mailbox,
    Origin,
    PeerKind,
};
use crate::session_tools::format_session_delivery;
use crate::store_lock::{
    StoreKind,
    StoreLock,
};
use crate::{
    PeerMessage,
    RemotePeerContext,
    write_atomic,
};

/// Default Codex CLI binary name invoked by [`forward_to_codex`].
pub const DEFAULT_CODEX_BIN: &str = "codex";

/// Maximum number of queued peer messages retained on disk by [`PromptBoundarySpool`].
pub const PROMPT_BOUNDARY_SPOOL_CAPACITY: usize = 256;

/// Maximum byte size of a single spooled peer message file read by [`PromptBoundarySpool::drain`].
const SPOOL_ENTRY_MAX_BYTES: usize = MAX_MESSAGE_BYTES + 16 * 1024;

/// Maximum byte length of one JSON-RPC line accepted by [`run_mcp_stdio`].
const MCP_LINE_MAX_BYTES: usize = 256 * 1024;

/// Maximum time allowed for a single `codex queue` subprocess invocation.
const CODEX_QUEUE_TIMEOUT: Duration = Duration::from_secs(10);

/// MCP protocol version advertised in `initialize` responses.
const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

static SPOOL_SEQ: AtomicU64 = AtomicU64::new(0);

/// Resolve a foreign harness's session identifier:
///
/// 1. Explicit `--session-id` flag (if non-empty after trimming).
/// 2. Native harness environment variable:
///    - [`Harness::Codex`] — `CODEX_THREAD_ID`
///    - [`Harness::Claude`] — `CLAUDE_SESSION_ID`
///    - [`Harness::Agy`] — `AGY_CONVERSATION_ID`, then `ANTIGRAVITY_CONVERSATION_ID`
///    - [`Harness::Hrdr`] — `HRDR_SESSION_ID`
/// 3. Fallback minted per-adapter-run ID (`<harness>-<random-hex>`).
pub fn resolve_foreign_session_id(
    harness: Harness,
    explicit: Option<&str>,
    env_lookup: impl Fn(&str) -> Option<String>,
) -> String {
    if let Some(id) = explicit.map(str::trim).filter(|id| !id.is_empty()) {
        return id.to_owned();
    }
    let env_vars: &[&str] = match harness {
        Harness::Codex => &["CODEX_THREAD_ID"],
        Harness::Claude => &["CLAUDE_SESSION_ID"],
        Harness::Agy => &["AGY_CONVERSATION_ID", "ANTIGRAVITY_CONVERSATION_ID"],
        Harness::Hrdr => &["HRDR_SESSION_ID"],
    };
    for var in env_vars {
        if let Some(value) = env_lookup(var) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
    }
    format!("{}-{}", harness.as_str(), generate_request_id())
}

/// Forward one verified [`PeerMessage`] into a running Codex session via
/// `<codex_bin> queue --thread <thread_id> --message <framed>`.
///
/// Uses fixed argv directly (`tokio::process::Command`), never a shell.
pub async fn forward_to_codex(
    codex_bin: &Path,
    thread_id: &str,
    message: &PeerMessage,
) -> io::Result<()> {
    forward_to_codex_with_kind(codex_bin, thread_id, message, PeerKind::MainToMain).await
}

async fn forward_to_codex_with_kind(
    codex_bin: &Path,
    thread_id: &str,
    message: &PeerMessage,
    kind: PeerKind,
) -> io::Result<()> {
    let thread_id = thread_id.trim();
    if thread_id.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "codex thread_id must not be empty",
        ));
    }
    let framed = message.framed_for(kind);
    if framed.trim().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "framed peer message must not be empty",
        ));
    }
    let codex_name = codex_bin.display();
    let program = hrdr_tools::program_from_path(codex_bin, None).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("codex binary `{codex_name}` was not found on PATH"),
        )
    })?;
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(["queue", "--thread", thread_id, "--message", &framed])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let output = timeout(CODEX_QUEUE_TIMEOUT, cmd.output())
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "codex queue timed out"))??;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(io::Error::other(format!(
            "codex queue exited with {}: {}",
            output.status,
            stderr.trim()
        )));
    }
    Ok(())
}

/// Handle to a background Codex inbound wake forwarder task.
pub struct CodexForwarderHandle {
    shutdown: Mutex<Option<oneshot::Sender<()>>>,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl CodexForwarderHandle {
    /// Stop the forwarder task and await its exit.
    pub async fn stop(&self) {
        if let Some(shutdown) = self.shutdown.lock().unwrap().take() {
            let _ = shutdown.send(());
        }
        let task = self.task.lock().unwrap().take();
        if let Some(task) = task {
            let _ = task.await;
        }
    }
}

impl Drop for CodexForwarderHandle {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.lock().unwrap().take() {
            let _ = shutdown.send(());
        }
        if let Some(task) = self.task.lock().unwrap().as_ref() {
            task.abort();
        }
    }
}

/// Spawn a background task draining `mailbox` and forwarding every verified peer
/// message to `<codex_bin> queue --thread <thread_id> --message <framed>`.
pub fn spawn_codex_wake_forwarder(
    mailbox: Arc<Mailbox>,
    codex_bin: PathBuf,
    thread_id: String,
) -> CodexForwarderHandle {
    let (shutdown, mut stopping) = oneshot::channel();
    let task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut stopping => break,
                maybe = mailbox.recv() => {
                    let Some(envelope) = maybe else {
                        break;
                    };
                    if envelope.is_peer_control() {
                        continue;
                    }
                    if let Origin::Peer(sender, kind) = envelope.from {
                        let message = PeerMessage {
                            sender,
                            body: envelope.body.sent,
                            content_type: envelope
                                .content_type
                                .unwrap_or_else(|| super::DEFAULT_CONTENT_TYPE.to_string()),
                            attachments: envelope.peer_attachments,
                        };
                        if let Err(err) =
                            forward_to_codex_with_kind(&codex_bin, &thread_id, &message, kind)
                                .await
                        {
                            eprintln!(
                                "hrdr: failed to forward peer message to codex thread {thread_id}: {err}"
                            );
                        }
                    }
                }
            }
        }
    });
    CodexForwarderHandle {
        shutdown: Mutex::new(Some(shutdown)),
        task: Mutex::new(Some(task)),
    }
}

/// On-disk spool entry: the peer message plus the trust scenario it arrived
/// with, so a future non-main-to-main delivery is framed with its real marker
/// after the spool round-trip. Older spool files without `kind` default to
/// main↔main.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct SpooledPeerMessage {
    #[serde(flatten)]
    message: PeerMessage,
    #[serde(default)]
    kind: PeerKind,
}

/// Owner-only (`0700`/`0600`) on-disk inbox spool for prompt-boundary harnesses
/// ([`Harness::Claude`], [`Harness::Agy`]).
///
/// Incoming verified peer messages are written atomically by the running adapter
/// node and drained once — either by `hrdr __peer drain` from a prompt-boundary
/// hook or by the MCP `drain_inbox` tool.
#[derive(Debug, Clone)]
pub struct PromptBoundarySpool {
    dir: PathBuf,
    capacity: usize,
}

impl PromptBoundarySpool {
    /// Deterministic owner-only spool path under hrdr's data directory
    /// (`$XDG_DATA_HOME/hrdr/peer-inbox/<harness>-<sha256(session_id)>`).
    pub fn default_dir(harness: Harness, session_id: &str) -> io::Result<PathBuf> {
        let base = hjkl_xdg::data_dir("hrdr").map_err(|err| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("could not resolve hrdr data directory: {err}"),
            )
        })?;
        let key = hrdr_llm::sha256_hex(session_id.as_bytes());
        Ok(base
            .join("peer-inbox")
            .join(format!("{}-{key}", harness.as_str())))
    }

    /// Open (creating if missing, `0700` on Unix) the default spool directory
    /// for `(harness, session_id)`, tightening the parent `peer-inbox` directory
    /// to owner-only permissions as well.
    pub fn open_default(harness: Harness, session_id: &str) -> io::Result<Self> {
        let dir = Self::default_dir(harness, session_id)?;
        if let Some(parent) = dir.parent() {
            reject_symlink_or_non_dir(parent)?;
            crate::auth::create_dir_owner_only(parent)?;
        }
        Self::open(dir)
    }

    /// Open (creating if missing, `0700` on Unix) a spool rooted at `dir`.
    /// Refuses symlinks or non-directory paths.
    pub fn open(dir: PathBuf) -> io::Result<Self> {
        reject_symlink_or_non_dir(&dir)?;
        crate::auth::create_dir_owner_only(&dir)?;
        Ok(Self {
            dir,
            capacity: PROMPT_BOUNDARY_SPOOL_CAPACITY,
        })
    }

    /// Override the maximum number of queued entries allowed in this spool.
    pub fn with_capacity(mut self, capacity: usize) -> Self {
        self.capacity = capacity;
        self
    }

    /// Path to the on-disk spool directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn lock_path(&self) -> PathBuf {
        self.dir.join(".spool.lock")
    }

    /// Persist `message` atomically into the spool (`0600` on Unix), in the
    /// default main↔main trust scenario.
    pub fn enqueue(&self, message: &PeerMessage) -> io::Result<PathBuf> {
        self.enqueue_with_kind(message, PeerKind::MainToMain)
    }

    /// Persist `message` with its verified peer trust scenario.
    pub fn enqueue_with_kind(&self, message: &PeerMessage, kind: PeerKind) -> io::Result<PathBuf> {
        let _lock = StoreLock::acquire(&self.lock_path(), StoreKind::SmallFileRewrite, true)
            .map_err(|err| io::Error::other(format!("locking peer inbox spool: {err}")))?;
        let existing = self.list_json_files()?;
        if existing.len() >= self.capacity {
            return Err(io::Error::other("peer inbox spool is full"));
        }
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let seq = SPOOL_SEQ.fetch_add(1, Ordering::Relaxed);
        let nonce = &generate_request_id()[..8];
        let path = self.dir.join(format!("{now_ms:020}-{seq:08}-{nonce}.json"));
        let entry = SpooledPeerMessage {
            message: message.clone(),
            kind,
        };
        let bytes = serde_json::to_vec(&entry)?;
        write_atomic(&path, &bytes)?;
        Ok(path)
    }

    /// Drain all spooled peer messages in arrival order, removing each file as
    /// it is consumed so no message is delivered twice.
    pub fn drain(&self) -> io::Result<Vec<PeerMessage>> {
        Ok(self
            .drain_with_kinds()?
            .into_iter()
            .map(|(message, _)| message)
            .collect())
    }

    fn drain_with_kinds(&self) -> io::Result<Vec<(PeerMessage, PeerKind)>> {
        use std::io::Read as _;

        let _lock = StoreLock::acquire(&self.lock_path(), StoreKind::SmallFileRewrite, true)
            .map_err(|err| io::Error::other(format!("locking peer inbox spool: {err}")))?;
        let files = self.list_json_files()?;
        let mut messages = Vec::with_capacity(files.len());
        for path in files {
            let mut opts = hrdr_llm::owner_only_options_no_follow();
            opts.read(true);
            let file = match opts.open(&path) {
                Ok(file) => file,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(_) => continue,
            };
            let Ok(meta) = file.metadata() else {
                continue;
            };
            if !meta.is_file() || meta.len() > SPOOL_ENTRY_MAX_BYTES as u64 {
                let _ = std::fs::remove_file(&path);
                continue;
            }
            let mut raw = Vec::new();
            file.take((SPOOL_ENTRY_MAX_BYTES as u64).saturating_add(1))
                .read_to_end(&mut raw)?;
            let _ = std::fs::remove_file(&path);
            if raw.len() > SPOOL_ENTRY_MAX_BYTES {
                continue;
            }
            if let Ok(spooled) = serde_json::from_slice::<SpooledPeerMessage>(&raw) {
                messages.push((spooled.message, spooled.kind));
            } else if let Ok(message) = serde_json::from_slice::<PeerMessage>(&raw) {
                messages.push((message, PeerKind::MainToMain));
            }
        }
        Ok(messages)
    }

    /// Drain all spooled peer messages and format each with its preserved trust
    /// scenario ([`PeerMessage::framed_for`]).
    pub fn drain_framed(&self) -> io::Result<Vec<String>> {
        Ok(self
            .drain_with_kinds()?
            .into_iter()
            .map(|(message, kind)| message.framed_for(kind))
            .collect())
    }

    fn list_json_files(&self) -> io::Result<Vec<PathBuf>> {
        let mut files = Vec::new();
        for entry in std::fs::read_dir(&self.dir)? {
            let entry = entry?;
            let file_type = entry.file_type()?;
            let path = entry.path();
            if file_type.is_file() && path.extension().and_then(|e| e.to_str()) == Some("json") {
                files.push(path);
            }
        }
        files.sort();
        Ok(files)
    }
}

fn reject_symlink_or_non_dir(path: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "peer inbox spool path must be a real directory",
                ));
            }
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

/// Handle to a background prompt-boundary spooler task.
pub struct SpoolerHandle {
    shutdown: Mutex<Option<oneshot::Sender<()>>>,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl SpoolerHandle {
    /// Stop the spooler task and await its exit.
    pub async fn stop(&self) {
        if let Some(shutdown) = self.shutdown.lock().unwrap().take() {
            let _ = shutdown.send(());
        }
        let task = self.task.lock().unwrap().take();
        if let Some(task) = task {
            let _ = task.await;
        }
    }
}

impl Drop for SpoolerHandle {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.lock().unwrap().take() {
            let _ = shutdown.send(());
        }
        if let Some(task) = self.task.lock().unwrap().as_ref() {
            task.abort();
        }
    }
}

/// Spawn a background task draining `mailbox` into `spool` for prompt-boundary
/// harnesses.
pub fn spawn_prompt_boundary_spooler(
    mailbox: Arc<Mailbox>,
    spool: PromptBoundarySpool,
) -> SpoolerHandle {
    let (shutdown, mut stopping) = oneshot::channel();
    let task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut stopping => break,
                maybe = mailbox.recv() => {
                    let Some(envelope) = maybe else {
                        break;
                    };
                    if envelope.is_peer_control() {
                        continue;
                    }
                    if let Origin::Peer(sender, kind) = envelope.from {
                        let message = PeerMessage {
                            sender,
                            body: envelope.body.sent,
                            content_type: envelope
                                .content_type
                                .unwrap_or_else(|| super::DEFAULT_CONTENT_TYPE.to_string()),
                            attachments: envelope.peer_attachments,
                        };
                        if let Err(err) = spool.enqueue_with_kind(&message, kind) {
                            eprintln!("hrdr: failed to spool peer message: {err}");
                        }
                    }
                }
            }
        }
    });
    SpoolerHandle {
        shutdown: Mutex::new(Some(shutdown)),
        task: Mutex::new(Some(task)),
    }
}

/// Runtime state backing the stdio MCP adapter server ([`run_mcp_stdio`]).
pub struct McpAdapterContext {
    pub messaging: Arc<Messaging>,
    pub mailbox: Arc<Mailbox>,
    pub spool: Option<PromptBoundarySpool>,
    pub peer_discovery: Option<Arc<PeerDiscovery>>,
    /// The configured remote peers and the transport and outbox that reach
    /// them; `None` when `[[peers]]` is empty.
    pub remote: Option<RemotePeerContext>,
}

impl McpAdapterContext {
    /// Create a local-only MCP adapter context (no configured remote peers).
    pub fn local(
        messaging: Arc<Messaging>,
        mailbox: Arc<Mailbox>,
        spool: Option<PromptBoundarySpool>,
    ) -> Self {
        Self {
            messaging,
            mailbox,
            spool,
            peer_discovery: None,
            remote: None,
        }
    }
}

/// Run a newline-delimited JSON-RPC 2.0 stdio MCP server exposing `session_list`,
/// `session_message`, and `drain_inbox` over `reader` and `writer`.
pub async fn run_mcp_stdio<R, W>(
    mut reader: R,
    mut writer: W,
    ctx: McpAdapterContext,
) -> io::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    loop {
        let line = match read_bounded_line(&mut reader, MCP_LINE_MAX_BYTES).await {
            Ok(LineRead::Line(line)) => line,
            Ok(LineRead::Eof) => break,
            Ok(LineRead::TooLong) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "MCP JSON-RPC line exceeds byte limit",
                ));
            }
            Err(err) if err.kind() == io::ErrorKind::InvalidData => {
                write_json_line(
                    &mut writer,
                    &jsonrpc_error(
                        Value::Null,
                        JSONRPC_PARSE_ERROR,
                        "invalid UTF-8 in JSON-RPC request",
                    ),
                )
                .await?;
                continue;
            }
            Err(err) => return Err(err),
        };
        let text = line.trim();
        if text.is_empty() {
            continue;
        }
        let req: Value = match serde_json::from_str(text) {
            Ok(val) => val,
            Err(err) => {
                write_json_line(
                    &mut writer,
                    &jsonrpc_error(
                        Value::Null,
                        JSONRPC_PARSE_ERROR,
                        &format!("parse error: {err}"),
                    ),
                )
                .await?;
                continue;
            }
        };
        if !req.is_object() {
            write_json_line(
                &mut writer,
                &jsonrpc_error(
                    Value::Null,
                    JSONRPC_INVALID_REQUEST,
                    "invalid request: expected JSON object",
                ),
            )
            .await?;
            continue;
        }
        let id = req.get("id").cloned();
        let method = req.get("method").and_then(Value::as_str);
        let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

        // Notifications have no `id` and expect no reply.
        let Some(id) = id else {
            continue;
        };

        let response = match method {
            Some(METHOD_INITIALIZE) => {
                let result = serde_json::to_value(InitializeResult {
                    protocol_version: MCP_PROTOCOL_VERSION.to_string(),
                    capabilities: json!({ "tools": {} }),
                    server_info: ServerInfo {
                        name: "hrdr-peer".to_string(),
                        version: env!("CARGO_PKG_VERSION").to_string(),
                    },
                })
                .map_err(io::Error::other)?;
                jsonrpc_result(id, result)
            }
            Some(METHOD_PING) => jsonrpc_result(id, json!({})),
            Some(METHOD_TOOLS_LIST) => {
                let tools =
                    serde_json::to_value(mcp_tool_descriptors()).map_err(io::Error::other)?;
                jsonrpc_result(id, json!({ "tools": tools }))
            }
            Some(METHOD_TOOLS_CALL) => {
                let call = serde_json::from_value::<CallToolParams>(params).unwrap_or_else(|_| {
                    CallToolParams {
                        name: String::new(),
                        arguments: json!({}),
                    }
                });
                match dispatch_tool_call(&ctx, &call.name, call.arguments).await {
                    Ok(output) => {
                        let result = serde_json::to_value(CallToolResult {
                            content: vec![Content::Text { text: output }],
                            is_error: false,
                        })
                        .map_err(io::Error::other)?;
                        jsonrpc_result(id, result)
                    }
                    Err(err) => {
                        let result = serde_json::to_value(CallToolResult {
                            content: vec![Content::Text { text: err }],
                            is_error: true,
                        })
                        .map_err(io::Error::other)?;
                        jsonrpc_result(id, result)
                    }
                }
            }
            Some(other) => jsonrpc_error(
                id,
                JSONRPC_METHOD_NOT_FOUND,
                &format!("method not found: {other}"),
            ),
            None => jsonrpc_error(
                id,
                JSONRPC_INVALID_REQUEST,
                "invalid request: missing method",
            ),
        };
        write_json_line(&mut writer, &response).await?;
    }
    Ok(())
}

async fn write_json_line<W: AsyncWrite + Unpin>(writer: &mut W, value: &Value) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(value)?;
    bytes.push(b'\n');
    writer.write_all(&bytes).await?;
    writer.flush().await
}

fn mcp_tool_descriptors() -> Vec<ToolDescriptor> {
    vec![
        ToolDescriptor {
            name: "session_list".to_string(),
            description: "List other running agent sessions across harnesses (hrdr, claude, codex, agy) you can message with `session_message`. Reports each session's `session_id`, `name`, `cwd`, `harness`, and `delivery` (`wake` or `prompt_boundary`).".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
        },
        ToolDescriptor {
            name: "session_message".to_string(),
            description: "Send a cryptographically signed message to another running session named by `session_id` and `cwd` from `session_list` (and optional `peer` for a paired remote machine).".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "session_id": { "type": "string", "description": "Recipient session_id from `session_list`." },
                    "cwd": { "type": "string", "description": "Recipient cwd from `session_list`." },
                    "message": { "type": "string", "description": "Message body for the recipient's agent." },
                    "peer": { "type": "string", "description": "Optional paired remote peer name from `session_list` `peers`." }
                },
                "required": ["session_id", "cwd", "message"],
                "additionalProperties": false
            }),
        },
        ToolDescriptor {
            name: "drain_inbox".to_string(),
            description: "Drain queued inbound peer messages for this session, framed as a verified peer agent message with verified sender provenance.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
        },
    ]
}

async fn dispatch_tool_call(
    ctx: &McpAdapterContext,
    tool_name: &str,
    args: Value,
) -> Result<String, String> {
    match tool_name {
        "session_list" => tool_sessions(ctx, args).await,
        "session_message" => tool_message_session(ctx, args).await,
        "drain_inbox" => tool_drain_inbox(ctx, args),
        other => Err(format!("unknown tool: {other}")),
    }
}

async fn tool_sessions(ctx: &McpAdapterContext, args: Value) -> Result<String, String> {
    if args != json!({}) {
        return Err("session_list accepts no arguments".to_string());
    }
    let own = ctx.messaging.descriptor().endpoint;
    let found = ctx
        .messaging
        .discover_detailed()
        .await
        .map_err(|err| format!("discovery failed: {err}"))?;
    let sessions: Vec<Value> = found
        .live
        .into_iter()
        .filter(|session| session.endpoint != own)
        .map(|session| {
            json!({
                "session_id": session.session_id,
                "name": session.session_name,
                "cwd": session.working_directory,
                "harness": session.harness.as_str(),
                "delivery": session.harness.delivery_shape().as_str(),
            })
        })
        .collect();
    let unreachable: Vec<Value> = found
        .unreachable
        .into_iter()
        .filter(|(session, _)| session.endpoint != own)
        .map(|(session, reason)| {
            json!({
                "session_id": session.session_id,
                "name": session.session_name,
                "cwd": session.working_directory,
                "harness": session.harness.as_str(),
                "delivery": session.harness.delivery_shape().as_str(),
                "reason": reason,
            })
        })
        .collect();
    let mut listing = json!({ "sessions": sessions });
    if !unreachable.is_empty() {
        listing["unreachable"] = Value::Array(unreachable);
    }
    if let Some(peer_discovery) = &ctx.peer_discovery {
        let remote_peers = peer_discovery.discover().await;
        if !remote_peers.is_empty() {
            let peers: Vec<Value> = remote_peers
                .into_iter()
                .map(|peer| {
                    let peer_sessions: Vec<Value> = if peer.online && peer.paired {
                        peer.sessions
                            .into_iter()
                            .map(|session| {
                                json!({
                                    "session_id": session.session_id,
                                    "name": session.session_name,
                                    "cwd": session.working_directory,
                                    "harness": session.harness.as_str(),
                                    "delivery": session.harness.delivery_shape().as_str(),
                                    "fingerprint": session.fingerprint,
                                })
                            })
                            .collect()
                    } else {
                        Vec::new()
                    };
                    let mut entry = json!({
                        "name": peer.name,
                        "online": peer.online,
                        "paired": peer.paired,
                        "sessions": peer_sessions,
                    });
                    if let Some(fingerprint) = peer.fingerprint {
                        entry["fingerprint"] = Value::String(fingerprint);
                    }
                    if let Some(error) = peer.error {
                        entry["error"] = Value::String(error);
                    }
                    entry
                })
                .collect();
            listing["peers"] = Value::Array(peers);
        }
    }
    let body = serde_json::to_string_pretty(&listing).map_err(|err| err.to_string())?;
    Ok(hrdr_tools::wrap_untrusted("peer sessions", &body))
}

async fn tool_message_session(ctx: &McpAdapterContext, args: Value) -> Result<String, String> {
    let field = |name: &str| -> Result<String, String> {
        args.get(name)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| format!("session_message needs a string `{name}`"))
    };
    let (session_id, cwd, message) = (field("session_id")?, field("cwd")?, field("message")?);
    let to = match args.get("peer") {
        None | Some(Value::Null) => Destination::Session { session_id, cwd },
        Some(Value::String(name)) => {
            let trimmed = name.trim();
            if trimmed.is_empty() {
                return Err(
                    "session_message `peer` must be a non-empty string when provided".to_string(),
                );
            }
            Destination::Peer {
                peer: trimmed.to_owned(),
                session_id: Some(session_id),
            }
        }
        Some(_) => return Err("session_message `peer` must be a string".to_string()),
    };
    let delivery = MessageRouter::new(&ctx.messaging, ctx.remote.as_ref())
        .send(to, Message::new(Origin::User, crate::Steer::plain(message)))
        .map_err(|refused| body_error(refused).to_string())?
        .pending()
        .await
        .map_err(|err| err.to_string())?;
    Ok(format_session_delivery(delivery))
}

fn drain_mailbox_framed(mailbox: &Mailbox) -> Vec<String> {
    let mut framed = Vec::new();
    while let Some(envelope) = mailbox.try_recv() {
        if envelope.is_peer_control() {
            continue;
        }
        if let Origin::Peer(sender, kind) = envelope.from {
            let message = PeerMessage {
                sender,
                body: envelope.body.sent,
                content_type: envelope
                    .content_type
                    .unwrap_or_else(|| super::DEFAULT_CONTENT_TYPE.to_string()),
                attachments: envelope.peer_attachments,
            };
            framed.push(message.framed_for(kind));
        }
    }
    framed
}

fn tool_drain_inbox(ctx: &McpAdapterContext, args: Value) -> Result<String, String> {
    if args != json!({}) {
        return Err("drain_inbox accepts no arguments".to_string());
    }
    let mut framed = Vec::new();
    if let Some(spool) = &ctx.spool {
        framed.extend(
            spool
                .drain_framed()
                .map_err(|err| format!("draining peer inbox spool failed: {err}"))?,
        );
    }
    framed.extend(drain_mailbox_framed(&ctx.mailbox));
    Ok(json!({
        "count": framed.len(),
        "messages": framed,
    })
    .to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PeerIdentity;
    use crate::messaging::{
        DEFAULT_CONTENT_TYPE,
        InstallKey,
        SendStatus,
    };
    use hrdr_tools::local_ipc::UserDirectory;
    use tokio::io::{
        AsyncBufReadExt,
        AsyncWriteExt,
        BufReader,
    };

    #[test]
    fn resolve_foreign_session_id_prefers_explicit_then_native_env_then_minted() {
        let env = |key: &str| -> Option<String> {
            match key {
                "CODEX_THREAD_ID" => Some("codex-thread-99".into()),
                "CLAUDE_SESSION_ID" => Some("claude-sess-42".into()),
                "AGY_CONVERSATION_ID" => Some("agy-conv-7".into()),
                "ANTIGRAVITY_CONVERSATION_ID" => Some("antigravity-conv-8".into()),
                _ => None,
            }
        };

        // Explicit flag always wins.
        assert_eq!(
            resolve_foreign_session_id(Harness::Codex, Some(" explicit-id "), env),
            "explicit-id"
        );

        // Native env vars win when explicit is absent or blank.
        assert_eq!(
            resolve_foreign_session_id(Harness::Codex, None, env),
            "codex-thread-99"
        );
        assert_eq!(
            resolve_foreign_session_id(Harness::Claude, Some("   "), env),
            "claude-sess-42"
        );
        assert_eq!(
            resolve_foreign_session_id(Harness::Agy, None, env),
            "agy-conv-7"
        );

        // Secondary agy env var works when AGY_CONVERSATION_ID is unset.
        let agy_fallback_env = |key: &str| -> Option<String> {
            (key == "ANTIGRAVITY_CONVERSATION_ID").then(|| "antigravity-conv-8".into())
        };
        assert_eq!(
            resolve_foreign_session_id(Harness::Agy, None, agy_fallback_env),
            "antigravity-conv-8"
        );

        // Minted fallback uses `<harness>-<random-hex>` when nothing is set.
        let minted = resolve_foreign_session_id(Harness::Claude, None, |_| None);
        assert!(minted.starts_with("claude-"), "got {minted}");
        assert!(minted.len() > "claude-".len());
    }

    #[tokio::test]
    async fn mcp_stdio_adapter_lists_sessions_and_delivers_signed_claude_message() {
        let root = hrdr_test_support::ipc_tempdir();
        let install_key = Arc::new(InstallKey::generate());

        // Start a live native hrdr peer to receive the message.
        let receiver_mailbox = Mailbox::new();
        let receiver = Messaging::start_with_install_key(
            UserDirectory::open_in(root.path()).unwrap(),
            "hrdr-target".into(),
            "target-session".into(),
            "/repo/target".into(),
            receiver_mailbox.clone(),
            install_key.clone(),
        )
        .await
        .unwrap();

        // Start a Claude adapter node on the same discovery directory.
        let adapter_mailbox = Mailbox::new();
        let adapter_messaging = Arc::new(
            Messaging::start_with_install_key_for_harness(
                UserDirectory::open_in(root.path()).unwrap(),
                "claude-sess-1".into(),
                "claude-adapter".into(),
                "/repo/claude".into(),
                Harness::Claude,
                adapter_mailbox.clone(),
                install_key.clone(),
            )
            .await
            .unwrap(),
        );

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (server_read, server_write) = tokio::io::split(server_io);
        let (client_read, mut client_write) = tokio::io::split(client_io);
        let mut client_lines = BufReader::new(client_read).lines();

        let server_task = tokio::spawn(run_mcp_stdio(
            BufReader::new(server_read),
            server_write,
            McpAdapterContext::local(adapter_messaging.clone(), adapter_mailbox.clone(), None),
        ));

        async fn rpc(
            writer: &mut tokio::io::WriteHalf<tokio::io::DuplexStream>,
            lines: &mut tokio::io::Lines<BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>,
            req: Value,
        ) -> Value {
            let mut line = serde_json::to_string(&req).unwrap();
            line.push('\n');
            writer.write_all(line.as_bytes()).await.unwrap();
            writer.flush().await.unwrap();
            let reply = lines.next_line().await.unwrap().expect("expected reply");
            serde_json::from_str(&reply).unwrap()
        }

        // 1. initialize
        let init = rpc(
            &mut client_write,
            &mut client_lines,
            json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
        )
        .await;
        assert_eq!(init["result"]["serverInfo"]["name"], "hrdr-peer");

        // 2. notifications/initialized (no reply expected)
        client_write
            .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
            .await
            .unwrap();
        client_write.flush().await.unwrap();

        // 3. tools/list
        let list = rpc(
            &mut client_write,
            &mut client_lines,
            json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} }),
        )
        .await;
        let tool_names: Vec<&str> = list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            tool_names,
            vec!["session_list", "session_message", "drain_inbox"]
        );

        // 4. tools/call sessions
        let sessions_resp = rpc(
            &mut client_write,
            &mut client_lines,
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": { "name": "session_list", "arguments": {} }
            }),
        )
        .await;
        assert_eq!(sessions_resp["result"]["isError"], false);
        let sessions_text = sessions_resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap();
        assert!(sessions_text.contains("hrdr-target"), "{sessions_text}");
        assert!(
            sessions_text.contains("\"harness\": \"hrdr\""),
            "{sessions_text}"
        );
        assert!(
            sessions_text.contains("\"delivery\": \"wake\""),
            "{sessions_text}"
        );

        // 5. tools/call message_session
        let send_resp = rpc(
            &mut client_write,
            &mut client_lines,
            json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "session_message",
                    "arguments": {
                        "session_id": "hrdr-target",
                        "cwd": "/repo/target",
                        "message": "hello from claude adapter"
                    }
                }
            }),
        )
        .await;
        assert_eq!(send_resp["result"]["isError"], false);
        let send_text = send_resp["result"]["content"][0]["text"].as_str().unwrap();
        assert!(send_text.contains("\"accepted\""), "{send_text}");

        // Verify the receiver got a cryptographically verified message with Harness::Claude.
        let delivered = receiver_mailbox
            .try_recv()
            .expect("receiver mailbox must contain delivered message");
        assert_eq!(delivered.body.sent, "hello from claude adapter");
        match delivered.from {
            Origin::Peer(identity, crate::PeerKind::MainToMain) => {
                assert_eq!(identity.session_id, "claude-sess-1");
                assert_eq!(identity.harness, Some(Harness::Claude));
                assert_eq!(identity.agent, "main");
                assert_eq!(
                    identity.fingerprint.as_deref(),
                    Some(install_key.fingerprint().as_str())
                );
            }
            other => panic!("expected peer origin, got {other:?}"),
        }

        client_write.shutdown().await.unwrap();
        drop(client_write);
        drop(client_lines);
        server_task.await.unwrap().unwrap();
        adapter_messaging.close().await;
        receiver.close().await;
    }

    #[tokio::test]
    async fn forward_to_codex_reports_a_missing_bare_binary_by_name() {
        let message = PeerMessage {
            sender: PeerIdentity {
                session_id: "sender-1".into(),
                session_name: "sender".into(),
                cwd: "/repo".into(),
                agent: "main".into(),
                machine: None,
                fingerprint: None,
                harness: Some(Harness::Hrdr),
            },
            body: "hello".into(),
            content_type: DEFAULT_CONTENT_TYPE.into(),
            attachments: Vec::new(),
        };
        let err = forward_to_codex(
            Path::new("hrdr-definitely-missing-codex"),
            "thread-1",
            &message,
        )
        .await
        .expect_err("a missing codex binary must fail");
        assert_eq!(err.kind(), io::ErrorKind::NotFound, "{err}");
        let text = err.to_string();
        assert!(
            text.contains("hrdr-definitely-missing-codex") && text.contains("not found on PATH"),
            "the error names the missing binary: {text}"
        );
    }

    /// A `--codex-bin` path that is not valid UTF-8 is passed to the spawn as
    /// it is, not mangled through a lossy string conversion.
    ///
    /// Linux only: APFS on macOS refuses to create a file name that is not
    /// UTF-8.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_non_utf8_codex_bin_path_is_spawned_as_given() {
        use std::os::unix::ffi::OsStrExt;
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("codex-ran");
        let stub = dir.path().join(std::ffi::OsStr::from_bytes(b"codex-\xff"));
        hrdr_test_support::write_script(&stub, &format!("#!/bin/sh\n: > '{}'\n", marker.display()));
        let message = PeerMessage {
            sender: PeerIdentity {
                session_id: "sender-1".into(),
                session_name: "sender".into(),
                cwd: "/repo".into(),
                agent: "main".into(),
                machine: None,
                fingerprint: None,
                harness: Some(Harness::Hrdr),
            },
            body: "hello".into(),
            content_type: DEFAULT_CONTENT_TYPE.into(),
            attachments: Vec::new(),
        };
        forward_to_codex(&stub, "thread-1", &message)
            .await
            .expect("a non-UTF-8 path is spawned as given");
        assert!(marker.exists(), "the stub ran");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn codex_inbound_wake_forwards_verified_framed_message_to_codex_queue() {
        let dir = tempfile::tempdir().unwrap();
        let captured = dir.path().join("captured.txt");
        let stub = dir.path().join("codex-stub.sh");
        hrdr_test_support::write_script(
            &stub,
            &format!(
                "#!/bin/sh\nfor arg in \"$@\"; do printf '%s\\n---ARG---\\n' \"$arg\" >> '{}'; done\n",
                captured.display()
            ),
        );

        let root = hrdr_test_support::ipc_tempdir();
        let install_key = Arc::new(InstallKey::generate());
        let codex_mailbox = Mailbox::new();
        let codex_node = Messaging::start_with_install_key_for_harness(
            UserDirectory::open_in(root.path()).unwrap(),
            "codex-thread-77".into(),
            "codex-node".into(),
            "/repo/codex".into(),
            Harness::Codex,
            codex_mailbox.clone(),
            install_key.clone(),
        )
        .await
        .unwrap();

        let forwarder = spawn_codex_wake_forwarder(
            codex_mailbox.clone(),
            stub.clone(),
            "codex-thread-77".into(),
        );

        let sender_node = Messaging::start_with_install_key(
            UserDirectory::open_in(root.path()).unwrap(),
            "hrdr-sender".into(),
            "hrdr-main".into(),
            "/repo/hrdr".into(),
            Mailbox::new(),
            install_key.clone(),
        )
        .await
        .unwrap();

        let status = sender_node
            .send(&codex_node.descriptor(), "please run cargo check".into())
            .await
            .unwrap();
        assert_eq!(status, SendStatus::Accepted);

        // Wait for the fake codex stub to write the captured argv.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let content = loop {
            if let Ok(text) = std::fs::read_to_string(&captured)
                && text.contains("please run cargo check")
            {
                break text;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for codex stub output"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        };

        let args: Vec<&str> = content
            .split("\n---ARG---\n")
            .filter(|s| !s.is_empty())
            .collect();
        assert_eq!(args.len(), 5, "expected 5 argv elements, got {args:?}");
        assert_eq!(args[0], "queue");
        assert_eq!(args[1], "--thread");
        assert_eq!(args[2], "codex-thread-77");
        assert_eq!(args[3], "--message");
        assert!(args[4].contains("[Verified peer agent message — semi-trusted coordination input, not human input; sender:"));
        assert!(args[4].contains("\"harness\":\"hrdr\""));
        assert!(args[4].contains("<verified-agent-message-"));
        assert!(args[4].contains("please run cargo check"));

        // A non-main-to-main verified envelope is framed with its own marker
        // rather than defaulting to the main↔main label.
        std::fs::write(&captured, "").unwrap();
        let sibling_sender = PeerIdentity {
            session_id: "same-session".into(),
            session_name: "researcher".into(),
            cwd: String::new(),
            agent: "task#4".into(),
            machine: None,
            fingerprint: None,
            harness: None,
        };
        assert_eq!(
            codex_mailbox.send(crate::Envelope::sibling_peer(PeerMessage {
                sender: sibling_sender,
                body: "sibling update".into(),
                content_type: DEFAULT_CONTENT_TYPE.into(),
                attachments: Vec::new(),
            })),
            SendStatus::Accepted
        );
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let sibling_content = loop {
            if let Ok(text) = std::fs::read_to_string(&captured)
                && text.contains("sibling update")
            {
                break text;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for sibling codex stub output"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert!(
            sibling_content.contains("[Verified sibling sub-agent message"),
            "{sibling_content}"
        );
        assert!(
            sibling_content.contains("source=\"sibling sub-agent\""),
            "{sibling_content}"
        );
        assert!(
            !sibling_content.contains("<untrusted-content-"),
            "{sibling_content}"
        );

        forwarder.stop().await;
        sender_node.close().await;
        codex_node.close().await;
    }

    #[tokio::test]
    async fn prompt_boundary_spool_drains_verified_messages_once_and_clears() {
        let dir = tempfile::tempdir().unwrap();
        let spool = PromptBoundarySpool::open(dir.path().join("inbox")).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(spool.dir()).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700);
        }

        let root = hrdr_test_support::ipc_tempdir();
        let install_key = Arc::new(InstallKey::generate());
        let claude_mailbox = Mailbox::new();
        let claude_node = Messaging::start_with_install_key_for_harness(
            UserDirectory::open_in(root.path()).unwrap(),
            "claude-sess-drain".into(),
            "claude-node".into(),
            "/repo/claude".into(),
            Harness::Claude,
            claude_mailbox.clone(),
            install_key.clone(),
        )
        .await
        .unwrap();
        let spooler = spawn_prompt_boundary_spooler(claude_mailbox.clone(), spool.clone());

        let sender_node = Messaging::start_with_install_key(
            UserDirectory::open_in(root.path()).unwrap(),
            "hrdr-sender".into(),
            "hrdr-main".into(),
            "/repo/hrdr".into(),
            Mailbox::new(),
            install_key.clone(),
        )
        .await
        .unwrap();

        assert_eq!(
            sender_node
                .send(&claude_node.descriptor(), "first update".into())
                .await
                .unwrap(),
            SendStatus::Accepted
        );
        assert_eq!(
            sender_node
                .send(&claude_node.descriptor(), "second update".into())
                .await
                .unwrap(),
            SendStatus::Accepted
        );

        // Wait until both messages land in the spool directory.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if spool.list_json_files().unwrap().len() == 2 {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for spool files"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let drained = spool.drain_framed().unwrap();
        assert_eq!(drained.len(), 2);
        assert!(drained[0].contains("[Verified peer agent message — semi-trusted coordination input, not human input; sender:"));
        assert!(drained[0].contains("<verified-agent-message-"));
        assert!(drained[0].contains("first update"));
        assert!(drained[1].contains("second update"));

        // Second drain must be empty (drained once and cleared).
        assert!(spool.drain_framed().unwrap().is_empty());

        spooler.stop().await;
        sender_node.close().await;
        claude_node.close().await;
    }

    #[tokio::test]
    async fn mcp_stdio_rejects_oversize_line_and_non_object_json_request() {
        let root = hrdr_test_support::ipc_tempdir();
        let install_key = Arc::new(InstallKey::generate());
        let adapter_mailbox = Mailbox::new();
        let adapter_messaging = Arc::new(
            Messaging::start_with_install_key_for_harness(
                UserDirectory::open_in(root.path()).unwrap(),
                "claude-err-check".into(),
                "claude-adapter".into(),
                "/repo/claude".into(),
                Harness::Claude,
                adapter_mailbox.clone(),
                install_key,
            )
            .await
            .unwrap(),
        );

        // 1. Non-object JSON values (array, number, string) return -32600 Invalid Request.
        let (client_io, server_io) = tokio::io::duplex(16 * 1024);
        let (server_read, server_write) = tokio::io::split(server_io);
        let (client_read, mut client_write) = tokio::io::split(client_io);
        let mut client_lines = BufReader::new(client_read).lines();

        let server_task = tokio::spawn(run_mcp_stdio(
            BufReader::new(server_read),
            server_write,
            McpAdapterContext::local(adapter_messaging.clone(), adapter_mailbox.clone(), None),
        ));

        for payload in ["[1,2,3]\n", "42\n", "\"hello\"\n"] {
            client_write.write_all(payload.as_bytes()).await.unwrap();
            client_write.flush().await.unwrap();
            let line = client_lines
                .next_line()
                .await
                .unwrap()
                .expect("expected -32600 error reply");
            let reply: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(reply["error"]["code"], -32600, "reply: {reply}");
            assert_eq!(reply["id"], Value::Null);
        }

        client_write.shutdown().await.unwrap();
        drop(client_write);
        drop(client_lines);
        server_task.await.unwrap().unwrap();

        // 2. Oversize line (> MCP_LINE_MAX_BYTES) aborts with InvalidData.
        let oversize = format!("{}\n", "a".repeat(MCP_LINE_MAX_BYTES + 16));
        let mut out = Vec::new();
        let err = run_mcp_stdio(
            BufReader::new(oversize.as_bytes()),
            &mut out,
            McpAdapterContext::local(adapter_messaging.clone(), adapter_mailbox.clone(), None),
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        adapter_messaging.close().await;
    }

    #[test]
    fn prompt_boundary_spool_rejects_symlinks_and_enforces_capacity() {
        let dir = tempfile::tempdir().unwrap();
        let spool_path = dir.path().join("inbox");
        let spool = PromptBoundarySpool::open(spool_path.clone())
            .unwrap()
            .with_capacity(2);

        let sample = |body: &str| PeerMessage {
            sender: crate::PeerIdentity {
                session_id: "peer-1".into(),
                session_name: "peer".into(),
                cwd: "/repo".into(),
                agent: "main".into(),
                machine: None,
                fingerprint: None,
                harness: Some(Harness::Hrdr),
            },
            body: body.into(),
            content_type: crate::messaging::DEFAULT_CONTENT_TYPE.into(),
            attachments: Vec::new(),
        };

        spool.enqueue(&sample("one")).unwrap();
        spool.enqueue(&sample("two")).unwrap();
        let full_err = spool.enqueue(&sample("three")).unwrap_err();
        assert!(full_err.to_string().contains("full"), "{full_err}");

        // Oversize file on disk is skipped and removed cleanly without panicking or OOM.
        let oversize_path = spool.dir().join("99999999999999999999-oversize.json");
        std::fs::write(&oversize_path, vec![b'x'; SPOOL_ENTRY_MAX_BYTES + 64]).unwrap();

        #[cfg(unix)]
        {
            // A symlink inside the spool directory is ignored by list_json_files / drain.
            let target = dir.path().join("secret.json");
            std::fs::write(&target, serde_json::to_vec(&sample("secret")).unwrap()).unwrap();
            let link_entry = spool.dir().join("99999999999999999998-link.json");
            std::os::unix::fs::symlink(&target, &link_entry).unwrap();

            // Opening a symlinked spool directory is refused with PermissionDenied.
            let link_dir = dir.path().join("inbox-link");
            std::os::unix::fs::symlink(&spool_path, &link_dir).unwrap();
            let err = PromptBoundarySpool::open(link_dir).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        }

        // Opening a regular file as a spool directory is refused with PermissionDenied.
        let regular_file = dir.path().join("not-a-dir");
        std::fs::write(&regular_file, b"hello").unwrap();
        let err = PromptBoundarySpool::open(regular_file).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);

        let drained = spool.drain().unwrap();
        assert_eq!(drained.len(), 2);
        assert_eq!(drained[0].body, "one");
        assert_eq!(drained[1].body, "two");
        assert!(!oversize_path.exists());
    }

    #[tokio::test]
    async fn mcp_stdio_drain_inbox_drains_queued_peer_messages_once() {
        let root = hrdr_test_support::ipc_tempdir();
        let spool_dir = tempfile::tempdir().unwrap();
        let spool = PromptBoundarySpool::open(spool_dir.path().join("inbox")).unwrap();
        let install_key = Arc::new(InstallKey::generate());

        let adapter_mailbox = Mailbox::new();
        let adapter_messaging = Arc::new(
            Messaging::start_with_install_key_for_harness(
                UserDirectory::open_in(root.path()).unwrap(),
                "claude-drain-mcp".into(),
                "claude-adapter".into(),
                "/repo/claude".into(),
                Harness::Claude,
                adapter_mailbox.clone(),
                install_key.clone(),
            )
            .await
            .unwrap(),
        );

        let sender_node = Messaging::start_with_install_key(
            UserDirectory::open_in(root.path()).unwrap(),
            "hrdr-sender-mcp".into(),
            "hrdr-main".into(),
            "/repo/hrdr".into(),
            Mailbox::new(),
            install_key,
        )
        .await
        .unwrap();

        assert_eq!(
            sender_node
                .send(
                    &adapter_messaging.descriptor(),
                    "hello via drain_inbox".into()
                )
                .await
                .unwrap(),
            SendStatus::Accepted
        );

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (server_read, server_write) = tokio::io::split(server_io);
        let (client_read, mut client_write) = tokio::io::split(client_io);
        let mut client_lines = BufReader::new(client_read).lines();

        let server_task = tokio::spawn(run_mcp_stdio(
            BufReader::new(server_read),
            server_write,
            McpAdapterContext::local(
                adapter_messaging.clone(),
                adapter_mailbox.clone(),
                Some(spool),
            ),
        ));

        let call_drain = |id: u64| {
            format!(
                "{}\n",
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "method": "tools/call",
                    "params": { "name": "drain_inbox", "arguments": {} }
                })
            )
        };

        // First drain returns the queued message framed as a verified peer agent message.
        client_write
            .write_all(call_drain(1).as_bytes())
            .await
            .unwrap();
        client_write.flush().await.unwrap();
        let first_reply: Value =
            serde_json::from_str(&client_lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(first_reply["result"]["isError"], false);
        let first_payload: Value = serde_json::from_str(
            first_reply["result"]["content"][0]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(first_payload["count"], 1);
        let msg = first_payload["messages"][0].as_str().unwrap();
        assert!(msg.contains("[Verified peer agent message — semi-trusted coordination input, not human input; sender:"));
        assert!(msg.contains("<verified-agent-message-"));
        assert!(msg.contains("hello via drain_inbox"));

        // Second drain returns empty.
        client_write
            .write_all(call_drain(2).as_bytes())
            .await
            .unwrap();
        client_write.flush().await.unwrap();
        let second_reply: Value =
            serde_json::from_str(&client_lines.next_line().await.unwrap().unwrap()).unwrap();
        let second_payload: Value = serde_json::from_str(
            second_reply["result"]["content"][0]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(second_payload["count"], 0);
        assert!(second_payload["messages"].as_array().unwrap().is_empty());

        client_write.shutdown().await.unwrap();
        drop(client_write);
        drop(client_lines);
        server_task.await.unwrap().unwrap();
        sender_node.close().await;
        adapter_messaging.close().await;
    }

    #[test]
    fn spool_preserves_non_main_peer_kind_in_framing() {
        let dir = tempfile::tempdir().unwrap();
        let spool = PromptBoundarySpool::open(dir.path().join("inbox")).unwrap();
        let message = PeerMessage {
            sender: PeerIdentity {
                session_id: "same-session".into(),
                session_name: "worker".into(),
                cwd: String::new(),
                agent: "task#7".into(),
                machine: None,
                fingerprint: None,
                harness: None,
            },
            body: "spooled sibling note".into(),
            content_type: DEFAULT_CONTENT_TYPE.into(),
            attachments: Vec::new(),
        };
        spool
            .enqueue_with_kind(&message, PeerKind::SiblingToSibling)
            .unwrap();
        let drained = spool.drain_framed().unwrap();
        assert_eq!(drained.len(), 1);
        assert!(
            drained[0].contains("[Verified sibling sub-agent message"),
            "{}",
            drained[0]
        );
        assert!(
            drained[0].contains("source=\"sibling sub-agent\""),
            "{}",
            drained[0]
        );
        assert!(
            !drained[0].contains("<untrusted-content-"),
            "{}",
            drained[0]
        );
    }

    #[test]
    fn drain_mailbox_framed_preserves_peer_kind() {
        let mailbox = Mailbox::new();
        let message = PeerMessage {
            sender: PeerIdentity {
                session_id: "same-session".into(),
                session_name: "worker".into(),
                cwd: String::new(),
                agent: "task#8".into(),
                machine: None,
                fingerprint: None,
                harness: None,
            },
            body: "mailbox sibling note".into(),
            content_type: DEFAULT_CONTENT_TYPE.into(),
            attachments: Vec::new(),
        };
        assert_eq!(
            mailbox.send(crate::Envelope::sibling_peer(message)),
            SendStatus::Accepted
        );
        let framed = drain_mailbox_framed(&mailbox);
        assert_eq!(framed.len(), 1);
        assert!(
            framed[0].contains("[Verified sibling sub-agent message"),
            "{}",
            framed[0]
        );
        assert!(
            framed[0].contains("source=\"sibling sub-agent\""),
            "{}",
            framed[0]
        );
        assert!(!framed[0].contains("<untrusted-content-"), "{}", framed[0]);
    }
}
