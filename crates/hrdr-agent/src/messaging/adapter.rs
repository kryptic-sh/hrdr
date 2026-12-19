//! Cross-harness adapter node: stdio MCP server, Codex `codex queue` inbound
//! wake forwarder, and prompt-boundary inbox spool for Claude Code / antigravity.
//!
//! Every adapter instance is a single-agent node (`agent = "main"`) holding its
//! own install-certified [`super::SessionKey`] and speaking the same signed
//! envelope protocol as native `hrdr` sessions.

use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hrdr_tools::local_ipc::{EndpointId, Harness, SessionDescriptor};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::timeout;

use super::discovery::PeerDiscovery;
use super::identity::generate_request_id;
use super::network::NetworkTransport;
use super::outbox::{Outbox, OutboxDeliveryOutcome};
use super::peers::PeerConfig;
use super::protocol::{MAX_MESSAGE_BYTES, SendStatus};
use super::{Discovery, Messaging};
use crate::seam::{Mailbox, Origin, PeerKind};
use crate::store_lock::{StoreKind, StoreLock};
use crate::{PeerMessage, write_atomic};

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

/// DNS resolution budget when resolving a remote peer hostname before sending.
const REMOTE_RESOLVE_DEADLINE: Duration = Duration::from_secs(2);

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
    let mut cmd = tokio::process::Command::new(codex_bin);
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
    pub remote_transport: Option<Arc<NetworkTransport>>,
    pub remote_peers: Arc<Vec<PeerConfig>>,
    pub outbox: Option<Arc<Outbox>>,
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
            remote_transport: None,
            remote_peers: Arc::new(Vec::new()),
            outbox: None,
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
    let mut line = Vec::new();
    loop {
        line.clear();
        let bytes_read = read_bounded_line(&mut reader, &mut line, MCP_LINE_MAX_BYTES).await?;
        if bytes_read == 0 {
            break;
        }
        let text = match std::str::from_utf8(&line) {
            Ok(s) => s.trim(),
            Err(_) => {
                write_json_line(
                    &mut writer,
                    &jsonrpc_error(Value::Null, -32700, "invalid UTF-8 in JSON-RPC request"),
                )
                .await?;
                continue;
            }
        };
        if text.is_empty() {
            continue;
        }
        let req: Value = match serde_json::from_str(text) {
            Ok(val) => val,
            Err(err) => {
                write_json_line(
                    &mut writer,
                    &jsonrpc_error(Value::Null, -32700, &format!("parse error: {err}")),
                )
                .await?;
                continue;
            }
        };
        if !req.is_object() {
            write_json_line(
                &mut writer,
                &jsonrpc_error(Value::Null, -32600, "invalid request: expected JSON object"),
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
            Some("initialize") => jsonrpc_result(
                id,
                json!({
                    "protocolVersion": MCP_PROTOCOL_VERSION,
                    "capabilities": { "tools": {} },
                    "serverInfo": {
                        "name": "hrdr-peer",
                        "version": env!("CARGO_PKG_VERSION"),
                    },
                }),
            ),
            Some("ping") => jsonrpc_result(id, json!({})),
            Some("tools/list") => jsonrpc_result(id, json!({ "tools": mcp_tool_schemas() })),
            Some("tools/call") => {
                let tool_name = params.get("name").and_then(Value::as_str).unwrap_or("");
                let args = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                match dispatch_tool_call(&ctx, tool_name, args).await {
                    Ok(output) => jsonrpc_result(
                        id,
                        json!({
                            "content": [{ "type": "text", "text": output }],
                            "isError": false,
                        }),
                    ),
                    Err(err) => jsonrpc_result(
                        id,
                        json!({
                            "content": [{ "type": "text", "text": err }],
                            "isError": true,
                        }),
                    ),
                }
            }
            Some(other) => jsonrpc_error(id, -32601, &format!("method not found: {other}")),
            None => jsonrpc_error(id, -32600, "invalid request: missing method"),
        };
        write_json_line(&mut writer, &response).await?;
    }
    Ok(())
}

async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> io::Result<usize> {
    let mut total = 0usize;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(total);
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let chunk_len = pos + 1;
            if total + chunk_len > max_bytes {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "MCP JSON-RPC line exceeds byte limit",
                ));
            }
            buf.extend_from_slice(&available[..chunk_len]);
            reader.consume(chunk_len);
            total += chunk_len;
            return Ok(total);
        }
        let chunk_len = available.len();
        if total + chunk_len > max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "MCP JSON-RPC line exceeds byte limit",
            ));
        }
        buf.extend_from_slice(available);
        reader.consume(chunk_len);
        total += chunk_len;
    }
}

async fn write_json_line<W: AsyncWrite + Unpin>(writer: &mut W, value: &Value) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(value)?;
    bytes.push(b'\n');
    writer.write_all(&bytes).await?;
    writer.flush().await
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

fn mcp_tool_schemas() -> Value {
    json!([
        {
            "name": "session_list",
            "description": "List other running agent sessions across harnesses (hrdr, claude, codex, agy) you can message with `session_message`. Reports each session's `session_id`, `name`, `cwd`, `harness`, and `delivery` (`wake` or `prompt_boundary`).",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        },
        {
            "name": "session_message",
            "description": "Send a cryptographically signed message to another running session named by `session_id` and `cwd` from `session_list` (and optional `peer` for a paired remote machine).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": { "type": "string", "description": "Recipient session_id from `session_list`." },
                    "cwd": { "type": "string", "description": "Recipient cwd from `session_list`." },
                    "message": { "type": "string", "description": "Message body for the recipient's agent." },
                    "peer": { "type": "string", "description": "Optional paired remote peer name from `session_list` `peers`." }
                },
                "required": ["session_id", "cwd", "message"],
                "additionalProperties": false
            }
        },
        {
            "name": "drain_inbox",
            "description": "Drain queued inbound peer messages for this session, framed as a verified peer agent message with verified sender provenance.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        }
    ])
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

fn resolve_local_target(
    found: Discovery,
    own: &EndpointId,
    session_id: &str,
    cwd: &str,
) -> Result<SessionDescriptor, String> {
    let named = |session: &SessionDescriptor| {
        session.endpoint != *own
            && session.session_id == session_id
            && session.working_directory == cwd
    };
    let mut matches = found.live.into_iter().filter(named);
    match (matches.next(), matches.next()) {
        (Some(target), None) => Ok(target),
        (Some(_), Some(_)) => Err(format!(
            "more than one running session has session_id {session_id:?} in {cwd:?}"
        )),
        (None, _) => match found.unreachable.into_iter().find(|(s, _)| named(s)) {
            Some((_, reason)) => Err(format!(
                "the session with session_id {session_id:?} in {cwd:?} is registered but did not answer ({reason})"
            )),
            None => Err(format!(
                "no running session has session_id {session_id:?} in {cwd:?}; call `session_list` for the current list"
            )),
        },
    }
}

async fn tool_message_session(ctx: &McpAdapterContext, args: Value) -> Result<String, String> {
    let field = |name: &str| -> Result<String, String> {
        args.get(name)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| format!("session_message needs a string `{name}`"))
    };
    let (session_id, cwd, message) = (field("session_id")?, field("cwd")?, field("message")?);
    let peer = match args.get("peer") {
        None | Some(Value::Null) => None,
        Some(Value::String(name)) => {
            let trimmed = name.trim();
            if trimmed.is_empty() {
                return Err(
                    "session_message `peer` must be a non-empty string when provided".to_string(),
                );
            }
            Some(trimmed.to_owned())
        }
        Some(_) => return Err("session_message `peer` must be a string".to_string()),
    };
    if message.trim().is_empty() {
        return Err("session_message needs a non-empty `message`".to_string());
    }
    if message.len() > MAX_MESSAGE_BYTES {
        return Err(format!(
            "the message is over the {MAX_MESSAGE_BYTES}-byte limit"
        ));
    }

    if let Some(peer_name) = peer {
        let (Some(transport), Some(outbox)) = (&ctx.remote_transport, &ctx.outbox) else {
            return Err(
                "remote peer messaging is not configured (`[[peers]]` is empty)".to_string(),
            );
        };
        let Some(peer_cfg) = ctx.remote_peers.iter().find(|p| p.name == peer_name) else {
            return Err(format!(
                "unknown remote peer {peer_name:?}; call `session_list` for the configured peers"
            ));
        };
        if !peer_cfg.is_paired() {
            return Err(format!(
                "remote peer {peer_name:?} is not paired; pair it before sending messages"
            ));
        }
        let outcome = match peer_cfg.resolve_remote_peer(REMOTE_RESOLVE_DEADLINE).await {
            Ok(remote_peer) => outbox
                .send_and_wait(
                    transport,
                    &remote_peer,
                    &peer_cfg.name,
                    &session_id,
                    message,
                    None,
                )
                .await
                .map_err(|err| format!("remote outbox delivery failed: {err}"))?,
            Err(_) => {
                let entry = outbox
                    .enqueue_offline(&peer_cfg.name, &session_id, message, None)
                    .map_err(|err| format!("queuing message in remote outbox failed: {err}"))?;
                OutboxDeliveryOutcome::QueuedOffline {
                    request_id: entry.request_id,
                    peer_name: entry.peer_name,
                }
            }
        };
        return Ok(match outcome {
            OutboxDeliveryOutcome::Delivered => json!({
                "status": "accepted",
                "peer": peer_name,
                "meaning": "delivered to remote peer and queued for the recipient's agent",
            })
            .to_string(),
            OutboxDeliveryOutcome::QueuedOffline {
                request_id,
                peer_name,
            } => json!({
                "status": "queued_offline",
                "peer": peer_name,
                "request_id": request_id,
                "meaning": "peer offline — message queued in outbox for retry",
            })
            .to_string(),
            OutboxDeliveryOutcome::Rejected { status } => json!({
                "status": format!("{status:?}").to_ascii_lowercase(),
                "peer": peer_name,
                "meaning": "the remote peer refused the message; nothing was delivered",
            })
            .to_string(),
        });
    }

    let found = ctx
        .messaging
        .discover_detailed()
        .await
        .map_err(|err| format!("discovery failed: {err}"))?;
    let target = resolve_local_target(
        found,
        &ctx.messaging.descriptor().endpoint,
        &session_id,
        &cwd,
    )?;
    let status = ctx
        .messaging
        .send(&target, message)
        .await
        .map_err(|err| {
            format!(
                "delivery outcome unknown ({err}); the message may have arrived, so do not resend it automatically"
            )
        })?;
    let (status_str, meaning) = match status {
        SendStatus::Accepted => ("accepted", "queued for the recipient's agent"),
        SendStatus::AwaitingAttachments => (
            "awaiting_attachments",
            "the recipient is still awaiting attachment chunks; delivery did not complete",
        ),
        SendStatus::QueueFull => (
            "queue_full",
            "the recipient's mailbox is full; nothing was delivered",
        ),
        SendStatus::SessionChanged => (
            "session_changed",
            "that session was replaced before delivery; nothing was delivered",
        ),
        SendStatus::Unavailable => (
            "unavailable",
            "that session is no longer accepting messages; nothing was delivered",
        ),
        SendStatus::Unauthorized => (
            "unauthorized",
            "the recipient refused the message signature; nothing was delivered",
        ),
    };
    Ok(json!({ "status": status_str, "meaning": meaning }).to_string())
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
    use crate::messaging::{DEFAULT_CONTENT_TYPE, InstallKey};
    use hrdr_tools::local_ipc::UserDirectory;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    fn temp_root() -> tempfile::TempDir {
        #[cfg(unix)]
        let root = tempfile::tempdir_in("/tmp");
        #[cfg(windows)]
        let root = tempfile::tempdir();
        root.unwrap()
    }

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
        let root = temp_root();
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

    #[cfg(unix)]
    #[tokio::test]
    async fn codex_inbound_wake_forwards_verified_framed_message_to_codex_queue() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let captured = dir.path().join("captured.txt");
        let stub = dir.path().join("codex-stub.sh");
        std::fs::write(
            &stub,
            format!(
                "#!/bin/sh\nfor arg in \"$@\"; do printf '%s\\n---ARG---\\n' \"$arg\" >> '{}'; done\n",
                captured.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();

        let root = temp_root();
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

        let root = temp_root();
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
        let root = temp_root();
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
        let root = temp_root();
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
