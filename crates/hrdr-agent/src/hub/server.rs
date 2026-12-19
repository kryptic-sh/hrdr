//! Central remote-control hub server (`hrdr hub`): Noise IK node listener,
//! multi-machine session registry with bounded replay ring buffers, and
//! HTTP/1.1 + SSE client API.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rand::RngExt as _;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::{interval, timeout};

use super::client::HUB_IO_DEADLINE;
use super::protocol::{
    HubCapabilities, HubCommand, HubEvent, HubEventEnvelope, HubFrame, HubRunState,
    HubSessionRegistration, SignedHubCommand, noise_accept_node, read_hub_frame_unbounded,
    write_hub_frame,
};
use crate::messaging::identity::{InstallKey, NoiseKeypair, fingerprint_from_bytes, unix_now_secs};
use crate::messaging::peers::{PeerConfig, decode_noise_public_key};

/// Default TCP address for inbound Noise IK node connections.
pub const DEFAULT_HUB_LISTEN_ADDR: &str = "127.0.0.1:45850";

/// Default TCP address for the hub HTTP/1.1 + SSE client API.
pub const DEFAULT_HUB_HTTP_LISTEN_ADDR: &str = "127.0.0.1:45851";

/// Maximum number of recent [`HubEventEnvelope`]s retained per session for SSE
/// catch-up replay.
pub const HUB_SERVER_REPLAY_CAPACITY: usize = 500;

/// Maximum number of disconnected (`offline`) sessions retained in the registry
/// before evicting the oldest offline entry.
pub const HUB_MAX_OFFLINE_SESSIONS: usize = 128;

/// Capacity of each session's live [`broadcast`] channel for SSE subscribers.
pub const HUB_BROADCAST_CAPACITY: usize = 256;

/// Interval between SSE keepalive comments (`: keepalive\n\n`).
pub const HUB_SSE_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);

/// Maximum time an HTTP command endpoint waits for a node's `CommandAck`.
pub const HUB_COMMAND_ACK_TIMEOUT: Duration = Duration::from_secs(10);

/// Maximum HTTP request header block size in bytes.
const HUB_HTTP_HEADER_MAX_BYTES: usize = 16 * 1024;

/// Maximum HTTP request body size in bytes.
const HUB_HTTP_BODY_MAX_BYTES: usize = 1024 * 1024;

/// Maximum time to wait for an HTTP client to finish sending request headers or body.
const HUB_HTTP_READ_TIMEOUT: Duration = Duration::from_secs(10);

/// Maximum time allowed for a connecting node to finish the Noise IK handshake.
const HUB_NODE_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Embedded single-file Web / Mobile PWA shell served at `GET /` and `GET /index.html`.
const HUB_PWA_HTML: &str = include_str!("pwa.html");

/// Embedded PWA web app manifest served at `GET /manifest.webmanifest`.
const HUB_WEBMANIFEST_JSON: &str = include_str!("manifest.webmanifest");

/// Strict Content-Security-Policy for the embedded PWA (zero external origins).
const HUB_PWA_CSP: &str =
    "default-src 'self'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; connect-src 'self'";

/// Client authentication mode for the hub's HTTP/SSE API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HubHttpAuth {
    /// Require `Authorization: Bearer <token>` (verified in constant time).
    /// Query-string token auth is not supported.
    Bearer(String),
    /// Trust Tailscale's reverse-proxy identity header (`Tailscale-User-Login`)
    /// when it matches an exact non-empty login, compared in constant time.
    /// Intended for a loopback listener behind trusted `tailscale serve`; local
    /// processes can forge `Tailscale-User-Login`.
    Tailscale { allowed_user: String },
    /// Trust any non-empty `Tailscale-User-Login` (explicit opt-in). Intended
    /// for a loopback listener behind trusted `tailscale serve`; local
    /// processes can forge `Tailscale-User-Login`, and every tailnet login can
    /// control sessions.
    TailscaleAnyUser,
}

/// Configuration for starting a [`HubServer`].
#[derive(Debug, Clone)]
pub struct HubServerConfig {
    /// TCP address for inbound Noise IK node connections.
    pub node_listen_addr: SocketAddr,
    /// TCP address for the HTTP/1.1 + SSE client API.
    pub http_listen_addr: SocketAddr,
    /// Client authentication mode for the HTTP/SSE API.
    pub http_auth: HubHttpAuth,
    /// Allowlist of remote node Noise static key fingerprints
    /// (`sha256:<hex>` of the node's 32-byte X25519 Noise static public key).
    /// Nodes not in this set are refused during the Noise IK handshake; an
    /// empty set rejects every node (fail-closed).
    pub allowed_node_fingerprints: HashSet<String>,
    /// Explicit opt-in to serve bearer-authenticated HTTP in cleartext on a
    /// non-loopback `http_listen_addr` (the token is shell-equivalent local
    /// control and can be observed on the network path). Rejected when combined
    /// with Tailscale auth.
    pub allow_insecure_http: bool,
}

impl HubServerConfig {
    /// Build a [`HubServerConfig`] with an empty node allowlist (which rejects
    /// every node handshake until nodes are pinned) and cleartext non-loopback
    /// bearer HTTP disallowed.
    pub fn new(
        node_listen_addr: SocketAddr,
        http_listen_addr: SocketAddr,
        http_auth: HubHttpAuth,
    ) -> Self {
        Self {
            node_listen_addr,
            http_listen_addr,
            http_auth,
            allowed_node_fingerprints: HashSet::new(),
            allow_insecure_http: false,
        }
    }

    /// Add the Noise static-key fingerprints of paired `[[peers]]` entries
    /// whose Ed25519 and X25519 keys both decode cleanly.
    pub fn allow_peers(&mut self, peers: &[PeerConfig]) {
        for peer in peers {
            if !peer.is_paired() {
                continue;
            }
            if let Ok(Some(noise_pk)) = peer.decode_noise_public_key() {
                self.allowed_node_fingerprints
                    .insert(fingerprint_from_bytes(&noise_pk));
            }
        }
    }
}

/// Parse a node allowlist entry given as either a `sha256:<64-hex>` Noise key
/// fingerprint or a base64-encoded 32-byte X25519 Noise static public key.
pub fn parse_node_allow_entry(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if let Some(hex) = trimmed.strip_prefix("sha256:") {
        if hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(format!("sha256:{}", hex.to_ascii_lowercase()));
        }
        return Err(format!(
            "invalid sha256 fingerprint {trimmed:?}: expected 64 hex characters after sha256:"
        ));
    }
    let noise_pk = decode_noise_public_key(trimmed)?;
    Ok(fingerprint_from_bytes(&noise_pk))
}

/// Generate a cryptographically random 32-byte hex bearer token (64 hex chars).
pub fn generate_hub_bearer_token() -> String {
    let mut bytes = [0u8; 32];
    rand::rng().fill(&mut bytes);
    let mut hex = String::with_capacity(64);
    for byte in bytes {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

fn generate_request_id() -> String {
    let mut bytes = [0u8; 16];
    rand::rng().fill(&mut bytes);
    let mut hex = String::with_capacity(32);
    for byte in bytes {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

/// Domain separation prefix for [`derive_hub_session_id`].
const HUB_SESSION_ID_DOMAIN: &[u8] = b"hrdr-hub-session-id-v1\0";

/// Derive the collision-free hub session identifier (`hs_<64 lowercase hex>`)
/// from a node's authenticated Noise static-key fingerprint and its node-local
/// session id.
///
/// Both inputs are length-prefixed so `("ab", "c")` and `("a", "bc")` hash
/// differently; the domain prefix separates this digest from every other
/// SHA-256 use in the protocol.
pub fn derive_hub_session_id(node_fingerprint: &str, local_session_id: &str) -> String {
    let fp_len =
        u32::try_from(node_fingerprint.len()).expect("node fingerprint length fits in u32");
    let sid_len =
        u32::try_from(local_session_id.len()).expect("local session id length fits in u32");
    let mut input = Vec::with_capacity(
        HUB_SESSION_ID_DOMAIN.len() + 8 + node_fingerprint.len() + local_session_id.len(),
    );
    input.extend_from_slice(HUB_SESSION_ID_DOMAIN);
    input.extend_from_slice(&fp_len.to_be_bytes());
    input.extend_from_slice(node_fingerprint.as_bytes());
    input.extend_from_slice(&sid_len.to_be_bytes());
    input.extend_from_slice(local_session_id.as_bytes());
    format!("hs_{}", hrdr_llm::sha256_hex(&input))
}

/// Public session snapshot returned by `GET /api/sessions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubSessionSummary {
    /// Collision-free hub identifier (`hs_<64 hex>`) used by every
    /// `/api/sessions/:hub_session_id/...` route.
    pub hub_session_id: String,
    /// Node-local session slug (not a routing identifier).
    pub session_id: String,
    /// Authenticated Noise static-key fingerprint (`sha256:<hex>`) of the node.
    pub node_fingerprint: String,
    pub session_name: String,
    pub machine: String,
    pub cwd: String,
    pub provider: String,
    pub model: String,
    pub run_state: HubRunState,
    pub connected: bool,
    pub last_seen_ts: u64,
    pub capabilities: HubCapabilities,
    pub event_count: usize,
}

/// Response returned by command dispatch endpoints (`POST /api/sessions/:hub_session_id/...`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubCommandAckResponse {
    pub request_id: String,
    pub ok: bool,
    pub error: Option<String>,
}

struct HubSessionRecord {
    hub_session_id: String,
    node_fingerprint: String,
    registration: HubSessionRegistration,
    connected: bool,
    last_seen_ts: u64,
    connection_id: u64,
    replay: VecDeque<HubEventEnvelope>,
    events_tx: broadcast::Sender<HubEventEnvelope>,
    command_tx: Option<mpsc::UnboundedSender<SignedHubCommand>>,
}

impl HubSessionRecord {
    fn summary(&self) -> HubSessionSummary {
        HubSessionSummary {
            hub_session_id: self.hub_session_id.clone(),
            session_id: self.registration.session_id.clone(),
            node_fingerprint: self.node_fingerprint.clone(),
            session_name: self.registration.session_name.clone(),
            machine: self.registration.machine.clone(),
            cwd: self.registration.cwd.clone(),
            provider: self.registration.provider.clone(),
            model: self.registration.model.clone(),
            run_state: self.registration.run_state,
            connected: self.connected,
            last_seen_ts: self.last_seen_ts,
            capabilities: self.registration.capabilities,
            event_count: self.replay.len(),
        }
    }
}

struct PendingAck {
    connection_id: u64,
    tx: oneshot::Sender<HubCommandAckResponse>,
}

struct HubServerState {
    install_key: InstallKey,
    hub_noise_keypair: NoiseKeypair,
    http_auth: HubHttpAuth,
    allowed_node_fingerprints: HashSet<String>,
    sessions: Mutex<HashMap<String, HubSessionRecord>>,
    pending_acks: Mutex<HashMap<String, PendingAck>>,
    next_connection_id: AtomicU64,
}

impl HubServerState {
    fn register_session(
        &self,
        reg: HubSessionRegistration,
        node_fingerprint: &str,
        connection_id: u64,
        command_tx: mpsc::UnboundedSender<SignedHubCommand>,
    ) -> Option<String> {
        let now = unix_now_secs();
        let hub_session_id = derive_hub_session_id(node_fingerprint, &reg.session_id);
        let mut sessions = self.sessions.lock().unwrap();
        if let Some(existing) = sessions.get_mut(&hub_session_id) {
            // `connection_id` is monotonic: a superseded connection must not
            // reclaim a record from the connection that replaced it.
            if connection_id < existing.connection_id {
                return None;
            }
            existing.registration = reg;
            existing.node_fingerprint = node_fingerprint.to_string();
            existing.connected = true;
            existing.last_seen_ts = now;
            existing.connection_id = connection_id;
            existing.command_tx = Some(command_tx);
        } else {
            let (events_tx, _) = broadcast::channel(HUB_BROADCAST_CAPACITY);
            sessions.insert(
                hub_session_id.clone(),
                HubSessionRecord {
                    hub_session_id: hub_session_id.clone(),
                    node_fingerprint: node_fingerprint.to_string(),
                    registration: reg,
                    connected: true,
                    last_seen_ts: now,
                    connection_id,
                    replay: VecDeque::with_capacity(HUB_SERVER_REPLAY_CAPACITY),
                    events_tx,
                    command_tx: Some(command_tx),
                },
            );
        }
        Some(hub_session_id)
    }

    fn record_heartbeat(&self, hub_session_id: &str, run_state: HubRunState, connection_id: u64) {
        let mut sessions = self.sessions.lock().unwrap();
        if let Some(record) = sessions.get_mut(hub_session_id)
            && record.connection_id == connection_id
        {
            record.registration.run_state = run_state;
            record.last_seen_ts = unix_now_secs();
        }
    }

    fn record_event(&self, env: HubEventEnvelope, hub_session_id: &str, connection_id: u64) {
        let mut sessions = self.sessions.lock().unwrap();
        if let Some(record) = sessions.get_mut(hub_session_id)
            && record.connection_id == connection_id
            && record.registration.session_id == env.session_id
        {
            record.last_seen_ts = unix_now_secs();
            if let HubEvent::StatusUpdate { run_state, .. } = &env.event {
                record.registration.run_state = *run_state;
            }
            // Deduplicate replayed events if the node reconnects and resends its buffer.
            if record
                .replay
                .iter()
                .any(|existing| existing.seq == env.seq && existing.ts == env.ts)
            {
                return;
            }
            if record.replay.len() >= HUB_SERVER_REPLAY_CAPACITY {
                record.replay.pop_front();
            }
            record.replay.push_back(env.clone());
            let _ = record.events_tx.send(env);
        }
    }

    fn resolve_ack(&self, request_id: String, ok: bool, error: Option<String>, connection_id: u64) {
        let pending = {
            let mut map = self.pending_acks.lock().unwrap();
            if map
                .get(&request_id)
                .is_some_and(|entry| entry.connection_id == connection_id)
            {
                map.remove(&request_id)
            } else {
                None
            }
        };
        if let Some(entry) = pending {
            let _ = entry.tx.send(HubCommandAckResponse {
                request_id,
                ok,
                error,
            });
        }
    }

    fn mark_connection_offline(&self, hub_session_id: &str, connection_id: u64) {
        {
            let mut sessions = self.sessions.lock().unwrap();
            if let Some(record) = sessions.get_mut(hub_session_id)
                && record.connection_id == connection_id
            {
                record.connected = false;
                record.registration.run_state = HubRunState::Offline;
                record.command_tx = None;
                record.last_seen_ts = unix_now_secs();
            }
            evict_excess_offline_sessions(&mut sessions);
        }

        // Fail any in-flight command acks awaiting this disconnected link immediately.
        let mut pending = self.pending_acks.lock().unwrap();
        pending.retain(|_, entry| entry.connection_id != connection_id);
    }

    fn list_sessions(&self) -> Vec<HubSessionSummary> {
        let sessions = self.sessions.lock().unwrap();
        let mut summaries: Vec<HubSessionSummary> =
            sessions.values().map(HubSessionRecord::summary).collect();
        summaries.sort_by(|a, b| {
            b.connected
                .cmp(&a.connected)
                .then_with(|| b.last_seen_ts.cmp(&a.last_seen_ts))
                .then_with(|| a.hub_session_id.cmp(&b.hub_session_id))
        });
        summaries
    }
}

fn evict_excess_offline_sessions(sessions: &mut HashMap<String, HubSessionRecord>) {
    loop {
        let offline_count = sessions.values().filter(|r| !r.connected).count();
        if offline_count <= HUB_MAX_OFFLINE_SESSIONS {
            break;
        }
        let oldest_key = sessions
            .iter()
            .filter(|(_, r)| !r.connected)
            .min_by(|(id_a, a), (id_b, b)| {
                a.last_seen_ts
                    .cmp(&b.last_seen_ts)
                    .then_with(|| id_a.cmp(id_b))
            })
            .map(|(id, _)| id.clone());
        match oldest_key {
            Some(key) => {
                sessions.remove(&key);
            }
            None => break,
        }
    }
}

struct AbortTaskOnDrop(Option<JoinHandle<()>>);

impl Drop for AbortTaskOnDrop {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

/// Factory namespace for starting a [`HubServerHandle`].
pub struct HubServer;

impl HubServer {
    /// Bind the Noise IK node listener and HTTP/1.1 + SSE client API listener
    /// and spawn their accept loops.
    pub async fn start(
        install_key: InstallKey,
        mut config: HubServerConfig,
    ) -> io::Result<HubServerHandle> {
        config.http_auth = match config.http_auth {
            HubHttpAuth::Bearer(token) => HubHttpAuth::Bearer(token.trim().to_string()),
            HubHttpAuth::Tailscale { allowed_user } => HubHttpAuth::Tailscale {
                allowed_user: allowed_user.trim().to_string(),
            },
            HubHttpAuth::TailscaleAnyUser => HubHttpAuth::TailscaleAnyUser,
        };
        match &config.http_auth {
            HubHttpAuth::Bearer(tok) if tok.trim().is_empty() => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "hub bearer token must not be empty",
                ));
            }
            HubHttpAuth::Tailscale { allowed_user } if allowed_user.trim().is_empty() => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "hub tailscale allowed_user must not be empty",
                ));
            }
            HubHttpAuth::Tailscale { .. } | HubHttpAuth::TailscaleAnyUser
                if !config.http_listen_addr.ip().is_loopback() =>
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "tailscale auth requires a loopback http_listen_addr",
                ));
            }
            HubHttpAuth::Tailscale { .. } | HubHttpAuth::TailscaleAnyUser
                if config.allow_insecure_http =>
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "--allow-insecure-http cannot be combined with tailscale auth",
                ));
            }
            HubHttpAuth::Bearer(_)
                if !config.http_listen_addr.ip().is_loopback() && !config.allow_insecure_http =>
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "bearer auth over cleartext HTTP requires a loopback http_listen_addr behind a TLS reverse proxy, or explicit --allow-insecure-http",
                ));
            }
            _ => {}
        }

        let node_listener = TcpListener::bind(config.node_listen_addr).await?;
        let node_addr = node_listener.local_addr()?;

        let http_listener = TcpListener::bind(config.http_listen_addr).await?;
        let http_addr = http_listener.local_addr()?;

        let hub_fingerprint = install_key.fingerprint();
        let hub_public_key_b64 = install_key.public_key_b64();
        let hub_noise_keypair = install_key.noise_keypair();
        let hub_noise_public_key_b64 = hub_noise_keypair.public_key_b64();

        let state = Arc::new(HubServerState {
            install_key,
            hub_noise_keypair,
            http_auth: config.http_auth,
            allowed_node_fingerprints: config.allowed_node_fingerprints,
            sessions: Mutex::new(HashMap::new()),
            pending_acks: Mutex::new(HashMap::new()),
            next_connection_id: AtomicU64::new(1),
        });

        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let node_state = Arc::clone(&state);
        let node_shutdown = shutdown_rx.clone();
        let node_accept_task = AbortTaskOnDrop(Some(tokio::spawn(async move {
            node_accept_loop(node_listener, node_state, node_shutdown).await;
        })));

        let http_state = Arc::clone(&state);
        let http_shutdown = shutdown_rx;
        let http_accept_task = AbortTaskOnDrop(Some(tokio::spawn(async move {
            http_accept_loop(http_listener, http_state, http_shutdown).await;
        })));

        Ok(HubServerHandle {
            node_addr,
            http_addr,
            hub_fingerprint,
            hub_public_key_b64,
            hub_noise_public_key_b64,
            shutdown_tx,
            _node_accept_task: node_accept_task,
            _http_accept_task: http_accept_task,
        })
    }
}

/// Handle to a running [`HubServer`].
///
/// Dropping this handle signals shutdown to all active node and HTTP/SSE
/// connections and aborts both listener accept loops.
pub struct HubServerHandle {
    node_addr: SocketAddr,
    http_addr: SocketAddr,
    hub_fingerprint: String,
    hub_public_key_b64: String,
    hub_noise_public_key_b64: String,
    shutdown_tx: watch::Sender<bool>,
    _node_accept_task: AbortTaskOnDrop,
    _http_accept_task: AbortTaskOnDrop,
}

impl HubServerHandle {
    /// Bound socket address of the Noise IK node listener.
    pub fn node_addr(&self) -> SocketAddr {
        self.node_addr
    }

    /// Bound socket address of the HTTP/1.1 + SSE client API listener.
    pub fn http_addr(&self) -> SocketAddr {
        self.http_addr
    }

    /// SHA-256 fingerprint (`sha256:<hex>`) of the hub's Ed25519 [`InstallKey`].
    pub fn hub_fingerprint(&self) -> &str {
        &self.hub_fingerprint
    }

    /// Base64-encoded 32-byte Ed25519 public key of the hub.
    pub fn hub_public_key_b64(&self) -> &str {
        &self.hub_public_key_b64
    }

    /// Base64-encoded 32-byte X25519 Noise static public key of the hub.
    pub fn hub_noise_public_key_b64(&self) -> &str {
        &self.hub_noise_public_key_b64
    }
}

impl Drop for HubServerHandle {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
    }
}

// ---------------------------------------------------------------------------
// Noise IK node listener
// ---------------------------------------------------------------------------

async fn node_accept_loop(
    listener: TcpListener,
    state: Arc<HubServerState>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
            accepted = listener.accept() => {
                let Ok((stream, _peer)) = accepted else {
                    continue;
                };
                let _ = stream.set_nodelay(true);
                let conn_state = Arc::clone(&state);
                let conn_shutdown = shutdown_rx.clone();
                tokio::spawn(async move {
                    handle_node_connection(stream, conn_state, conn_shutdown).await;
                });
            }
        }
    }
}

async fn handle_node_connection(
    stream: TcpStream,
    state: Arc<HubServerState>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let allowed = &state.allowed_node_fingerprints;
    let Ok((noise_stream, remote_static)) = noise_accept_node(
        stream,
        &state.hub_noise_keypair,
        |remote_pk| allowed.contains(&fingerprint_from_bytes(remote_pk)),
        HUB_NODE_HANDSHAKE_TIMEOUT,
    )
    .await
    else {
        return;
    };

    let node_fingerprint = fingerprint_from_bytes(&remote_static);
    let connection_id = state.next_connection_id.fetch_add(1, Ordering::Relaxed);
    let (mut reader, mut writer) = noise_stream.into_split();
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<SignedHubCommand>();

    // Dedicated writer task so outbound commands never cancel in-flight reads.
    let mut writer_shutdown = shutdown_rx.clone();
    let writer_guard = AbortTaskOnDrop(Some(tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = writer_shutdown.changed() => {
                    if *writer_shutdown.borrow() {
                        break;
                    }
                }
                maybe_cmd = cmd_rx.recv() => {
                    let Some(cmd) = maybe_cmd else {
                        break;
                    };
                    if write_hub_frame(&mut writer, &HubFrame::Command(cmd), HUB_IO_DEADLINE)
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            }
        }
    })));

    let mut active_session: Option<(String, String)> = None; // (hub_session_id, local_session_id)

    loop {
        let frame = tokio::select! {
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
                continue;
            }
            res = read_hub_frame_unbounded(&mut reader) => match res {
                Ok(frame) => frame,
                Err(_) => break,
            },
        };

        match frame {
            HubFrame::Register(reg) => {
                if reg.session_id.trim().is_empty() {
                    continue;
                }
                let local_session_id = reg.session_id.clone();
                if let Some(registered_hub_id) =
                    state.register_session(reg, &node_fingerprint, connection_id, cmd_tx.clone())
                {
                    if let Some((prev_hub_id, _)) = active_session.as_ref()
                        && prev_hub_id != &registered_hub_id
                    {
                        state.mark_connection_offline(prev_hub_id, connection_id);
                    }
                    active_session = Some((registered_hub_id, local_session_id));
                }
            }
            HubFrame::Heartbeat {
                session_id,
                run_state,
                ts: _,
            } => {
                if let Some((hub_session_id, local_session_id)) = active_session.as_ref()
                    && local_session_id == &session_id
                {
                    state.record_heartbeat(hub_session_id, run_state, connection_id);
                }
            }
            HubFrame::Event(env) => {
                if let Some((hub_session_id, local_session_id)) = active_session.as_ref()
                    && local_session_id == &env.session_id
                {
                    state.record_event(env, hub_session_id, connection_id);
                }
            }
            HubFrame::CommandAck {
                request_id,
                ok,
                error,
            } => {
                state.resolve_ack(request_id, ok, error, connection_id);
            }
            HubFrame::Command(_) => {
                // Nodes do not issue hub commands; ignore defensively.
            }
        }
    }

    drop(writer_guard);
    if let Some((hub_session_id, _)) = active_session {
        state.mark_connection_offline(&hub_session_id, connection_id);
    }
}

// ---------------------------------------------------------------------------
// HTTP/1.1 + SSE API listener
// ---------------------------------------------------------------------------

async fn http_accept_loop(
    listener: TcpListener,
    state: Arc<HubServerState>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
            accepted = listener.accept() => {
                let Ok((stream, _peer)) = accepted else {
                    continue;
                };
                let _ = stream.set_nodelay(true);
                let conn_state = Arc::clone(&state);
                let conn_shutdown = shutdown_rx.clone();
                tokio::spawn(async move {
                    let _ = handle_http_connection(stream, conn_state, conn_shutdown).await;
                });
            }
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PromptRequest {
    text: String,
    #[serde(default)]
    steer: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AskReplyRequest {
    #[serde(default)]
    option: Option<usize>,
    #[serde(default)]
    chat_about_it: bool,
}

enum Route {
    PwaIndex,
    PwaManifest,
    Health,
    Sessions,
    SessionStream {
        hub_session_id: String,
    },
    SessionPrompt {
        hub_session_id: String,
    },
    SessionCancel {
        hub_session_id: String,
    },
    SessionAsk {
        hub_session_id: String,
        request_id: String,
    },
}

fn match_route(path: &str) -> Result<Option<Route>, ()> {
    if path == "/" || path == "/index.html" {
        return Ok(Some(Route::PwaIndex));
    }
    if path == "/manifest.webmanifest" {
        return Ok(Some(Route::PwaManifest));
    }
    if path == "/api/health" {
        return Ok(Some(Route::Health));
    }
    if path == "/api/sessions" {
        return Ok(Some(Route::Sessions));
    }
    let Some(rest) = path.strip_prefix("/api/sessions/") else {
        return Ok(None);
    };
    let segments: Vec<&str> = rest.split('/').collect();
    match segments.as_slice() {
        [raw_id, "stream"] if !raw_id.is_empty() => Ok(Some(Route::SessionStream {
            hub_session_id: percent_decode(raw_id)?,
        })),
        [raw_id, "prompt"] if !raw_id.is_empty() => Ok(Some(Route::SessionPrompt {
            hub_session_id: percent_decode(raw_id)?,
        })),
        [raw_id, "cancel"] if !raw_id.is_empty() => Ok(Some(Route::SessionCancel {
            hub_session_id: percent_decode(raw_id)?,
        })),
        [raw_id, "ask", raw_req] if !raw_id.is_empty() && !raw_req.is_empty() => {
            Ok(Some(Route::SessionAsk {
                hub_session_id: percent_decode(raw_id)?,
                request_id: percent_decode(raw_req)?,
            }))
        }
        _ => Ok(None),
    }
}

async fn handle_http_connection(
    mut stream: TcpStream,
    state: Arc<HubServerState>,
    shutdown_rx: watch::Receiver<bool>,
) -> io::Result<()> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 4096];

    let header_end = match timeout(HUB_HTTP_READ_TIMEOUT, async {
        loop {
            if let Some(pos) = find_header_end(&buf) {
                if pos + 4 > HUB_HTTP_HEADER_MAX_BYTES {
                    return Ok(None);
                }
                return Ok(Some(pos));
            }
            if buf.len() > HUB_HTTP_HEADER_MAX_BYTES {
                return Ok(None);
            }
            let n = stream.read(&mut chunk).await?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "eof before headers",
                ));
            }
            buf.extend_from_slice(&chunk[..n]);
        }
    })
    .await
    {
        Ok(Ok(Some(pos))) => pos,
        Ok(Ok(None)) => {
            send_json_error(
                &mut stream,
                431,
                "Request Header Fields Too Large",
                "request headers exceed size limit",
            )
            .await?;
            return Ok(());
        }
        Ok(Err(_)) | Err(_) => return Ok(()),
    };

    let Ok(header_text) = std::str::from_utf8(&buf[..header_end]) else {
        send_json_error(&mut stream, 400, "Bad Request", "invalid utf-8 headers").await?;
        return Ok(());
    };

    let mut lines = header_text.split("\r\n");
    let Some(request_line) = lines.next() else {
        send_json_error(&mut stream, 400, "Bad Request", "missing request line").await?;
        return Ok(());
    };
    let mut req_parts = request_line.split_whitespace();
    let (Some(method), Some(raw_target), Some(_version)) =
        (req_parts.next(), req_parts.next(), req_parts.next())
    else {
        send_json_error(&mut stream, 400, "Bad Request", "malformed request line").await?;
        return Ok(());
    };

    let (path, query) = match raw_target.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (raw_target, None),
    };

    let mut authorization: Option<&str> = None;
    let mut tailscale_user_login: Option<&str> = None;
    let mut content_length: Option<usize> = None;
    let mut has_transfer_encoding = false;
    for line in lines {
        if line.starts_with(' ') || line.starts_with('\t') {
            send_json_error(
                &mut stream,
                400,
                "Bad Request",
                "obs-fold header continuation is not supported",
            )
            .await?;
            return Ok(());
        }
        let Some((name, raw_value)) = line.split_once(':') else {
            send_json_error(&mut stream, 400, "Bad Request", "malformed header line").await?;
            return Ok(());
        };
        if name.is_empty() || !name.bytes().all(is_http_token_byte) {
            send_json_error(&mut stream, 400, "Bad Request", "invalid header name").await?;
            return Ok(());
        }
        let value = raw_value.trim();
        if name.eq_ignore_ascii_case("authorization") {
            if authorization.is_some() {
                send_json_error(
                    &mut stream,
                    400,
                    "Bad Request",
                    "duplicate Authorization header",
                )
                .await?;
                return Ok(());
            }
            authorization = Some(value);
        } else if name.eq_ignore_ascii_case("tailscale-user-login") {
            if tailscale_user_login.is_some() {
                send_json_error(
                    &mut stream,
                    400,
                    "Bad Request",
                    "duplicate Tailscale-User-Login header",
                )
                .await?;
                return Ok(());
            }
            tailscale_user_login = Some(value);
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            has_transfer_encoding = true;
        } else if name.eq_ignore_ascii_case("content-length") {
            let Ok(len) = value.parse::<usize>() else {
                send_json_error(&mut stream, 400, "Bad Request", "invalid Content-Length").await?;
                return Ok(());
            };
            if let Some(prev) = content_length
                && prev != len
            {
                send_json_error(
                    &mut stream,
                    400,
                    "Bad Request",
                    "conflicting Content-Length headers",
                )
                .await?;
                return Ok(());
            }
            content_length = Some(len);
        }
    }

    if has_transfer_encoding {
        send_json_error(
            &mut stream,
            501,
            "Not Implemented",
            "Transfer-Encoding is not supported",
        )
        .await?;
        return Ok(());
    }

    if (path == "/api" || path.starts_with("/api/"))
        && query.is_some_and(|q| query_has_param(q, "token"))
    {
        let message = match &state.http_auth {
            HubHttpAuth::Bearer(_) => {
                "query-string token authentication is not supported; use the Authorization: Bearer <token> header"
            }
            HubHttpAuth::Tailscale { .. } | HubHttpAuth::TailscaleAnyUser => {
                "query-string token authentication is not supported; Tailscale auth uses the Tailscale-User-Login header"
            }
        };
        send_json_error(&mut stream, 400, "Bad Request", message).await?;
        return Ok(());
    }

    let route = match match_route(path) {
        Ok(Some(r)) => r,
        Ok(None) => {
            send_json_error(&mut stream, 404, "Not Found", "not found").await?;
            return Ok(());
        }
        Err(()) => {
            send_json_error(&mut stream, 400, "Bad Request", "invalid percent-encoding").await?;
            return Ok(());
        }
    };

    // Static PWA shell, webmanifest, and `/api/health` are intentionally
    // unauthenticated (no secrets or session data); all `/api/*` data endpoints
    // remain strictly authenticated below.
    match route {
        Route::PwaIndex => {
            if method != "GET" {
                send_json_error(&mut stream, 405, "Method Not Allowed", "method not allowed")
                    .await?;
                return Ok(());
            }
            send_static_response(
                &mut stream,
                "text/html; charset=utf-8",
                &[
                    ("Content-Security-Policy", HUB_PWA_CSP),
                    ("X-Content-Type-Options", "nosniff"),
                    ("Cache-Control", "no-cache"),
                ],
                HUB_PWA_HTML.as_bytes(),
            )
            .await?;
            return Ok(());
        }
        Route::PwaManifest => {
            if method != "GET" {
                send_json_error(&mut stream, 405, "Method Not Allowed", "method not allowed")
                    .await?;
                return Ok(());
            }
            send_static_response(
                &mut stream,
                "application/manifest+json; charset=utf-8",
                &[
                    ("X-Content-Type-Options", "nosniff"),
                    ("Cache-Control", "no-cache"),
                ],
                HUB_WEBMANIFEST_JSON.as_bytes(),
            )
            .await?;
            return Ok(());
        }
        Route::Health => {
            if method != "GET" {
                send_json_error(&mut stream, 405, "Method Not Allowed", "method not allowed")
                    .await?;
                return Ok(());
            }
            send_json_response(&mut stream, 200, "OK", &json!({ "ok": true })).await?;
            return Ok(());
        }
        _ => {}
    }

    if !is_http_authorized(&state.http_auth, authorization, tailscale_user_login) {
        send_json_error(&mut stream, 401, "Unauthorized", "unauthorized").await?;
        return Ok(());
    }

    let expected_method = match route {
        Route::PwaIndex
        | Route::PwaManifest
        | Route::Health
        | Route::Sessions
        | Route::SessionStream { .. } => "GET",
        Route::SessionPrompt { .. } | Route::SessionCancel { .. } | Route::SessionAsk { .. } => {
            "POST"
        }
    };
    if method != expected_method {
        send_json_error(&mut stream, 405, "Method Not Allowed", "method not allowed").await?;
        return Ok(());
    }

    let body = if method == "POST" {
        let content_len = content_length.unwrap_or(0);
        if content_len > HUB_HTTP_BODY_MAX_BYTES {
            send_json_error(
                &mut stream,
                413,
                "Payload Too Large",
                "request body exceeds size limit",
            )
            .await?;
            return Ok(());
        }
        let body_start = header_end + 4;
        let mut body = buf[body_start..].to_vec();
        if body.len() > content_len {
            body.truncate(content_len);
        }
        let read_res = timeout(HUB_HTTP_READ_TIMEOUT, async {
            while body.len() < content_len {
                let remaining = content_len - body.len();
                let to_read = remaining.min(chunk.len());
                let n = stream.read(&mut chunk[..to_read]).await?;
                if n == 0 {
                    return Ok(false);
                }
                body.extend_from_slice(&chunk[..n]);
            }
            Ok::<bool, io::Error>(true)
        })
        .await;
        match read_res {
            Ok(Ok(true)) => body,
            _ => {
                send_json_error(&mut stream, 400, "Bad Request", "incomplete request body").await?;
                return Ok(());
            }
        }
    } else {
        Vec::new()
    };

    match route {
        Route::PwaIndex | Route::PwaManifest | Route::Health => unreachable!("handled above"),
        Route::Sessions => {
            let summaries = state.list_sessions();
            let value = serde_json::to_value(&summaries)
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
            send_json_response(&mut stream, 200, "OK", &value).await
        }
        Route::SessionStream { hub_session_id } => {
            serve_sse_stream(&mut stream, &state, &hub_session_id, shutdown_rx).await
        }
        Route::SessionPrompt { hub_session_id } => {
            let req: PromptRequest = match serde_json::from_slice(&body) {
                Ok(r) => r,
                Err(err) => {
                    return send_json_error(
                        &mut stream,
                        400,
                        "Bad Request",
                        &format!("invalid prompt body: {err}"),
                    )
                    .await;
                }
            };
            if req.text.trim().is_empty() {
                return send_json_error(&mut stream, 400, "Bad Request", "text must not be empty")
                    .await;
            }
            let cmd = if req.steer {
                HubCommand::Steer { text: req.text }
            } else {
                HubCommand::Prompt { text: req.text }
            };
            dispatch_http_command(&mut stream, &state, &hub_session_id, cmd).await
        }
        Route::SessionCancel { hub_session_id } => {
            dispatch_http_command(&mut stream, &state, &hub_session_id, HubCommand::Cancel).await
        }
        Route::SessionAsk {
            hub_session_id,
            request_id,
        } => {
            let req: AskReplyRequest = match serde_json::from_slice(&body) {
                Ok(r) => r,
                Err(err) => {
                    return send_json_error(
                        &mut stream,
                        400,
                        "Bad Request",
                        &format!("invalid ask reply body: {err}"),
                    )
                    .await;
                }
            };
            if req.option.is_some() && req.chat_about_it {
                return send_json_error(
                    &mut stream,
                    400,
                    "Bad Request",
                    "ask reply must specify either option or chat_about_it, not both",
                )
                .await;
            }
            let cmd = HubCommand::AskReply {
                request_id,
                option: req.option,
                chat_about_it: req.chat_about_it,
            };
            dispatch_http_command(&mut stream, &state, &hub_session_id, cmd).await
        }
    }
}

async fn serve_sse_stream(
    stream: &mut TcpStream,
    state: &HubServerState,
    hub_session_id: &str,
    mut shutdown_rx: watch::Receiver<bool>,
) -> io::Result<()> {
    // Subscribe BEFORE snapshotting the replay ring buffer so no live event is
    // missed in the gap between replay and broadcast streaming.
    let snapshot_and_rx = {
        let sessions = state.sessions.lock().unwrap();
        sessions.get(hub_session_id).map(|record| {
            let rx = record.events_tx.subscribe();
            let snapshot: Vec<HubEventEnvelope> = record.replay.iter().cloned().collect();
            (snapshot, rx)
        })
    };
    let Some((replay_snapshot, mut events_rx)) = snapshot_and_rx else {
        send_json_error(stream, 404, "Not Found", "session not found").await?;
        return Ok(());
    };

    let head = concat!(
        "HTTP/1.1 200 OK\r\n",
        "Content-Type: text/event-stream\r\n",
        "Cache-Control: no-cache\r\n",
        "Connection: close\r\n",
        "X-Accel-Buffering: no\r\n",
        "\r\n",
    );
    stream.write_all(head.as_bytes()).await?;
    stream.flush().await?;

    let mut last_sent_seq: Option<u64> = None;
    for env in replay_snapshot {
        write_sse_event(stream, &env).await?;
        last_sent_seq = Some(env.seq);
    }

    let mut keepalive = interval(HUB_SSE_KEEPALIVE_INTERVAL);
    keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Skip immediate first tick.
    keepalive.tick().await;

    loop {
        tokio::select! {
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
            _ = keepalive.tick() => {
                stream.write_all(b": keepalive\n\n").await?;
                stream.flush().await?;
            }
            received = events_rx.recv() => match received {
                Ok(env) => {
                    if last_sent_seq.is_some_and(|seq| env.seq <= seq) {
                        continue;
                    }
                    write_sse_event(stream, &env).await?;
                    last_sent_seq = Some(env.seq);
                }
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    let note = format!(": lagged {skipped}\n\n");
                    stream.write_all(note.as_bytes()).await?;
                    stream.flush().await?;
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    }

    Ok(())
}

async fn write_sse_event(stream: &mut TcpStream, env: &HubEventEnvelope) -> io::Result<()> {
    let data = serde_json::to_string(env)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    let frame = format!("id: {}\nevent: message\ndata: {data}\n\n", env.seq);
    stream.write_all(frame.as_bytes()).await?;
    stream.flush().await
}

fn command_capability_error(
    command: &HubCommand,
    capabilities: &HubCapabilities,
) -> Option<&'static str> {
    match command {
        HubCommand::Cancel if !capabilities.interrupt => {
            Some("session does not support interrupt/cancel")
        }
        HubCommand::AskReply { .. } if !capabilities.ask => Some("session does not support ask"),
        _ => None,
    }
}

async fn dispatch_http_command(
    stream: &mut TcpStream,
    state: &HubServerState,
    hub_session_id: &str,
    command: HubCommand,
) -> io::Result<()> {
    let target = {
        let sessions = state.sessions.lock().unwrap();
        match sessions.get(hub_session_id) {
            None => Err((404, "Not Found", "session not found")),
            Some(record) if !record.connected => Err((409, "Conflict", "session is offline")),
            Some(record) => match record.command_tx.clone() {
                None => Err((409, "Conflict", "session is offline")),
                Some(tx) => {
                    if let Some(message) =
                        command_capability_error(&command, &record.registration.capabilities)
                    {
                        Err((409, "Conflict", message))
                    } else {
                        Ok((
                            tx,
                            record.connection_id,
                            record.registration.session_id.clone(),
                        ))
                    }
                }
            },
        }
    };
    let (cmd_tx, connection_id, local_session_id) = match target {
        Ok(triple) => triple,
        Err((status, reason, message)) => {
            return send_json_error(stream, status, reason, message).await;
        }
    };

    let request_id = generate_request_id();
    // Nodes verify `SignedHubCommand::session_id` against their own local slug.
    let signed = SignedHubCommand::new_signed(
        &state.install_key,
        request_id.clone(),
        unix_now_secs(),
        local_session_id,
        command,
    );

    let (ack_tx, ack_rx) = oneshot::channel();
    state.pending_acks.lock().unwrap().insert(
        request_id.clone(),
        PendingAck {
            connection_id,
            tx: ack_tx,
        },
    );

    if cmd_tx.send(signed).is_err() {
        state.pending_acks.lock().unwrap().remove(&request_id);
        return send_json_error(stream, 409, "Conflict", "session is offline").await;
    }

    match timeout(HUB_COMMAND_ACK_TIMEOUT, ack_rx).await {
        Ok(Ok(ack)) if ack.ok => {
            let body = serde_json::to_value(&ack)
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
            send_json_response(stream, 200, "OK", &body).await
        }
        Ok(Ok(ack)) => {
            let message = ack
                .error
                .unwrap_or_else(|| "session rejected command".to_string());
            send_json_error(stream, 409, "Conflict", &message).await
        }
        Ok(Err(_)) => {
            state.pending_acks.lock().unwrap().remove(&request_id);
            send_json_error(
                stream,
                409,
                "Conflict",
                "session disconnected before acknowledging command",
            )
            .await
        }
        Err(_) => {
            state.pending_acks.lock().unwrap().remove(&request_id);
            send_json_error(
                stream,
                504,
                "Gateway Timeout",
                "timed out waiting for session command acknowledgement",
            )
            .await
        }
    }
}

// ---------------------------------------------------------------------------
// Auth & HTTP helpers
// ---------------------------------------------------------------------------

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn is_http_authorized(
    auth: &HubHttpAuth,
    authorization_header: Option<&str>,
    tailscale_user_login: Option<&str>,
) -> bool {
    match auth {
        HubHttpAuth::Bearer(expected) => {
            if expected.trim().is_empty() {
                return false;
            }
            let Some(value) = authorization_header else {
                return false;
            };
            let Some((scheme, provided)) = value.trim().split_once(' ') else {
                return false;
            };
            if !scheme.eq_ignore_ascii_case("bearer") {
                return false;
            }
            let provided = provided.trim();
            !provided.is_empty() && constant_time_eq(provided.as_bytes(), expected.as_bytes())
        }
        HubHttpAuth::Tailscale { allowed_user } => {
            if allowed_user.trim().is_empty() {
                return false;
            }
            let Some(login) = tailscale_user_login
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return false;
            };
            constant_time_eq(login.as_bytes(), allowed_user.as_bytes())
        }
        HubHttpAuth::TailscaleAnyUser => tailscale_user_login
            .map(str::trim)
            .is_some_and(|s| !s.is_empty()),
    }
}

fn is_http_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(
            byte,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn query_has_param(query: &str, key: &str) -> bool {
    query.split('&').any(|pair| {
        let raw_key = pair.split_once('=').map_or(pair, |(k, _)| k);
        raw_key == key || percent_decode(raw_key).is_ok_and(|decoded| decoded == key)
    })
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode(input: &str) -> Result<String, ()> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(());
            }
            let hi = hex_nibble(bytes[i + 1]).ok_or(())?;
            let lo = hex_nibble(bytes[i + 2]).ok_or(())?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| ())
}

async fn send_static_response(
    stream: &mut TcpStream,
    content_type: &str,
    extra_headers: &[(&str, &str)],
    body: &[u8],
) -> io::Result<()> {
    let mut head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (name, value) in extra_headers {
        let _ = write!(&mut head, "{name}: {value}\r\n");
    }
    head.push_str("Connection: close\r\n\r\n");
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.flush().await
}

async fn send_json_error(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    message: &str,
) -> io::Result<()> {
    send_json_response(stream, status, reason, &json!({ "error": message })).await
}

async fn send_json_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    body: &Value,
) -> io::Result<()> {
    let bytes =
        serde_json::to_vec(body).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        bytes.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(&bytes).await?;
    stream.flush().await
}

#[cfg(test)]
mod tests {
    use tokio::io::AsyncBufReadExt;
    use tokio::time::sleep;

    use std::process::Command;

    use super::*;
    use crate::hub::client::{HubClient, HubClientConfig, HubClientHandle, HubConnectionStatus};
    use crate::hub::protocol::{HubNoiseStream, noise_connect_to_hub};

    fn http_client() -> reqwest::Client {
        reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build reqwest client")
    }

    fn loopback_addr() -> SocketAddr {
        "127.0.0.1:0".parse().unwrap()
    }

    fn node_fingerprint(key: &InstallKey) -> String {
        fingerprint_from_bytes(&key.noise_keypair().public)
    }

    async fn wait_until_connected(node: &HubClientHandle) {
        timeout(Duration::from_secs(5), async {
            loop {
                if node.status() == HubConnectionStatus::Connected {
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("node should connect to hub");
    }

    async fn fetch_sessions(
        http: &reqwest::Client,
        base_url: &str,
        token: &str,
    ) -> Vec<HubSessionSummary> {
        let resp = http
            .get(format!("{base_url}/api/sessions"))
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await
            .expect("GET /api/sessions");
        assert_eq!(resp.status().as_u16(), 200);
        resp.json().await.expect("sessions json")
    }

    async fn wait_for_sessions<F>(
        http: &reqwest::Client,
        base_url: &str,
        token: &str,
        mut ready: F,
    ) -> Vec<HubSessionSummary>
    where
        F: FnMut(&[HubSessionSummary]) -> bool,
    {
        timeout(Duration::from_secs(5), async {
            loop {
                let list = fetch_sessions(http, base_url, token).await;
                if ready(&list) {
                    break list;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("session list did not reach expected state")
    }

    async fn open_sse_stream(
        addr: SocketAddr,
        hub_session_id: &str,
        token: &str,
    ) -> tokio::io::BufReader<TcpStream> {
        let mut sse_stream = TcpStream::connect(addr).await.expect("connect sse");
        let sse_req = format!(
            "GET /api/sessions/{hub_session_id}/stream HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\n\r\n"
        );
        sse_stream
            .write_all(sse_req.as_bytes())
            .await
            .expect("write sse request");
        sse_stream.flush().await.expect("flush sse request");

        let mut sse_reader = tokio::io::BufReader::new(sse_stream);
        let mut status_line = String::new();
        sse_reader
            .read_line(&mut status_line)
            .await
            .expect("read status line");
        assert!(status_line.starts_with("HTTP/1.1 200 OK"), "{status_line}");
        let mut content_type = String::new();
        loop {
            let mut line = String::new();
            sse_reader.read_line(&mut line).await.expect("read header");
            if line == "\r\n" || line == "\n" || line.is_empty() {
                break;
            }
            if line.to_ascii_lowercase().starts_with("content-type:") {
                content_type = line;
            }
        }
        assert!(
            content_type.contains("text/event-stream"),
            "expected text/event-stream, got {content_type:?}"
        );
        sse_reader
    }

    async fn read_next_sse_envelope(
        reader: &mut tokio::io::BufReader<TcpStream>,
    ) -> HubEventEnvelope {
        let mut data_line = None;
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line).await.expect("read sse line");
            assert!(n > 0, "unexpected EOF on SSE stream");
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if let Some(json_str) = trimmed.strip_prefix("data: ") {
                data_line = Some(json_str.to_string());
            } else if trimmed.is_empty()
                && let Some(raw) = data_line.take()
            {
                return serde_json::from_str(&raw).expect("valid HubEventEnvelope JSON");
            }
        }
    }

    async fn connect_raw_node(server: &HubServerHandle, key: &InstallKey) -> HubNoiseStream {
        let stream = TcpStream::connect(server.node_addr())
            .await
            .expect("connect raw node");
        let hub_noise_pk =
            crate::messaging::peers::decode_noise_public_key(server.hub_noise_public_key_b64())
                .expect("decode hub noise public key");
        noise_connect_to_hub(
            stream,
            &key.noise_keypair(),
            &hub_noise_pk,
            Duration::from_secs(5),
        )
        .await
        .expect("open raw node noise stream")
    }

    async fn write_frame(stream: &mut HubNoiseStream, frame: &HubFrame) {
        stream
            .write_frame(frame, Duration::from_secs(5))
            .await
            .expect("write hub frame");
    }

    fn sample_registration(session_id: &str) -> HubSessionRegistration {
        HubSessionRegistration {
            session_id: session_id.to_string(),
            session_name: "demo-session".to_string(),
            machine: "devbox".to_string(),
            cwd: "/tmp/demo".to_string(),
            provider: "openai".to_string(),
            model: "gpt-5".to_string(),
            run_state: HubRunState::Idle,
            capabilities: HubCapabilities::default(),
        }
    }

    fn config_allowing_nodes(
        auth: HubHttpAuth,
        node_fingerprints: impl IntoIterator<Item = String>,
    ) -> HubServerConfig {
        let mut cfg = HubServerConfig::new(loopback_addr(), loopback_addr(), auth);
        cfg.allowed_node_fingerprints = node_fingerprints.into_iter().collect();
        cfg
    }

    async fn send_raw_http(addr: SocketAddr, request: &str) -> (u16, String) {
        let mut stream = TcpStream::connect(addr).await.expect("connect raw http");
        stream
            .write_all(request.as_bytes())
            .await
            .expect("write raw http request");
        stream.flush().await.expect("flush raw http request");
        let mut response = String::new();
        stream
            .read_to_string(&mut response)
            .await
            .expect("read raw http response");
        let status = response
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|code| code.parse::<u16>().ok())
            .expect("parse raw http status");
        (status, response)
    }

    fn spawn_post_command(
        http: &reqwest::Client,
        url: String,
        token: &str,
        body: Option<Value>,
    ) -> tokio::task::JoinHandle<reqwest::Response> {
        let http = http.clone();
        let token = token.to_string();
        tokio::spawn(async move {
            let mut req = http
                .post(url)
                .header("Authorization", format!("Bearer {token}"));
            if let Some(body) = body {
                req = req.json(&body);
            }
            req.send().await.expect("POST command")
        })
    }

    #[tokio::test]
    async fn hub_server_registers_node_streams_sse_replay_and_dispatches_signed_prompt_and_cancel()
    {
        let hub_key = InstallKey::generate();
        let node_key = InstallKey::generate();
        let expected_node_fp = node_fingerprint(&node_key);
        let expected_hub_id = derive_hub_session_id(&expected_node_fp, "sess-e2e");
        let token = generate_hub_bearer_token();

        let server = HubServer::start(
            hub_key,
            config_allowing_nodes(
                HubHttpAuth::Bearer(token.clone()),
                [expected_node_fp.clone()],
            ),
        )
        .await
        .expect("start hub server");

        let client_cfg = HubClientConfig {
            addr: server.node_addr().to_string(),
            hub_fingerprint: server.hub_fingerprint().to_string(),
            hub_public_key: server.hub_public_key_b64().to_string(),
            hub_noise_public_key: server.hub_noise_public_key_b64().to_string(),
        };
        let mut node = HubClient::start(node_key, client_cfg, sample_registration("sess-e2e"));

        // Wait until the outbound Noise IK client connects and registers.
        timeout(Duration::from_secs(5), async {
            loop {
                if node.status() == HubConnectionStatus::Connected {
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("node should connect to hub");

        // Emit one event BEFORE opening SSE so it must arrive via replay.
        node.send_event(HubEvent::TextDelta {
            text: "replayed chunk".to_string(),
        });

        let http = http_client();
        let base_url = format!("http://{}", server.http_addr());

        // Poll GET /api/sessions until the session and its replayed event are visible.
        let sessions = timeout(Duration::from_secs(5), async {
            loop {
                let resp = http
                    .get(format!("{base_url}/api/sessions"))
                    .header("Authorization", format!("Bearer {token}"))
                    .send()
                    .await
                    .expect("GET /api/sessions");
                assert_eq!(resp.status().as_u16(), 200);
                let list: Vec<HubSessionSummary> = resp.json().await.expect("sessions json");
                if let Some(first) = list.first()
                    && first.session_id == "sess-e2e"
                    && first.connected
                    && first.event_count >= 1
                {
                    break list;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("registered session should appear in /api/sessions");

        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].session_id, "sess-e2e");
        assert_eq!(sessions[0].hub_session_id, expected_hub_id);
        assert_eq!(sessions[0].node_fingerprint, expected_node_fp);
        assert_eq!(sessions[0].machine, "devbox");
        assert_eq!(sessions[0].run_state, HubRunState::Idle);
        assert_eq!(sessions[0].event_count, 1);
        let hub_session_id = sessions[0].hub_session_id.clone();

        // Open raw TCP SSE stream with header auth (no query-string token).
        let mut sse_reader = open_sse_stream(server.http_addr(), &hub_session_id, &token).await;

        // Read first SSE event (replayed seq 1).
        let replayed = timeout(
            Duration::from_secs(5),
            read_next_sse_envelope(&mut sse_reader),
        )
        .await
        .expect("receive replayed SSE event");
        assert_eq!(replayed.seq, 1);
        assert_eq!(replayed.session_id, "sess-e2e");
        assert_eq!(
            replayed.event,
            HubEvent::TextDelta {
                text: "replayed chunk".to_string()
            }
        );

        // Emit a second live event while SSE is open and verify it streams live.
        node.send_event(HubEvent::TextDelta {
            text: "live chunk".to_string(),
        });
        let live = timeout(
            Duration::from_secs(5),
            read_next_sse_envelope(&mut sse_reader),
        )
        .await
        .expect("receive live SSE event");
        assert_eq!(live.seq, 2);
        assert_eq!(
            live.event,
            HubEvent::TextDelta {
                text: "live chunk".to_string()
            }
        );

        // Dispatch POST /api/sessions/:hub_session_id/prompt -> verified command + 200 OK ack.
        let prompt_task = spawn_post_command(
            &http,
            format!("{base_url}/api/sessions/{hub_session_id}/prompt"),
            &token,
            Some(json!({ "text": "run cargo test", "steer": false })),
        );
        let received_prompt = timeout(Duration::from_secs(5), node.recv_command())
            .await
            .expect("node receives prompt command")
            .expect("command channel open");
        assert_eq!(received_prompt.session_id, "sess-e2e");
        assert_eq!(
            received_prompt.command,
            HubCommand::Prompt {
                text: "run cargo test".to_string()
            }
        );
        received_prompt.ack(true, None);

        let prompt_resp = prompt_task.await.expect("prompt task");
        assert_eq!(prompt_resp.status().as_u16(), 200);
        let prompt_ack: HubCommandAckResponse = prompt_resp.json().await.expect("prompt ack json");
        assert!(prompt_ack.ok);
        assert_eq!(prompt_ack.error, None);

        // Dispatch POST /api/sessions/:hub_session_id/cancel -> verified command + 200 OK ack.
        let cancel_task = spawn_post_command(
            &http,
            format!("{base_url}/api/sessions/{hub_session_id}/cancel"),
            &token,
            None,
        );
        let received_cancel = timeout(Duration::from_secs(5), node.recv_command())
            .await
            .expect("node receives cancel command")
            .expect("command channel open");
        assert_eq!(received_cancel.session_id, "sess-e2e");
        assert_eq!(received_cancel.command, HubCommand::Cancel);
        received_cancel.ack(true, None);

        let cancel_resp = cancel_task.await.expect("cancel task");
        assert_eq!(cancel_resp.status().as_u16(), 200);
        let cancel_ack: HubCommandAckResponse = cancel_resp.json().await.expect("cancel ack json");
        assert!(cancel_ack.ok);

        // Disconnect the node and verify the session stays visible as `offline`
        // with its last replay snapshot intact, and prompt returns 409 Conflict.
        drop(node);

        let offline_sessions = timeout(Duration::from_secs(5), async {
            loop {
                let resp = http
                    .get(format!("{base_url}/api/sessions"))
                    .header("Authorization", format!("Bearer {token}"))
                    .send()
                    .await
                    .expect("GET /api/sessions after disconnect");
                let list: Vec<HubSessionSummary> = resp.json().await.expect("sessions json");
                if let Some(first) = list.first()
                    && !first.connected
                    && first.run_state == HubRunState::Offline
                {
                    break list;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("disconnected session should remain visible as offline");

        assert_eq!(offline_sessions.len(), 1);
        assert_eq!(offline_sessions[0].session_id, "sess-e2e");
        assert_eq!(offline_sessions[0].hub_session_id, expected_hub_id);
        assert_eq!(offline_sessions[0].node_fingerprint, expected_node_fp);
        assert!(!offline_sessions[0].connected);
        assert_eq!(offline_sessions[0].run_state, HubRunState::Offline);
        assert_eq!(offline_sessions[0].event_count, 2);

        let conflict_resp = http
            .post(format!("{base_url}/api/sessions/{hub_session_id}/prompt"))
            .header("Authorization", format!("Bearer {token}"))
            .json(&json!({ "text": "still there?", "steer": false }))
            .send()
            .await
            .expect("POST prompt to offline session");
        assert_eq!(conflict_resp.status().as_u16(), 409);

        // The node-local slug is not a routing identifier anymore.
        let local_id_resp = http
            .post(format!("{base_url}/api/sessions/sess-e2e/cancel"))
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await
            .expect("POST cancel to local session id");
        assert_eq!(local_id_resp.status().as_u16(), 404);

        let missing_resp = http
            .post(format!("{base_url}/api/sessions/unknown-session/cancel"))
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await
            .expect("POST cancel to unknown session");
        assert_eq!(missing_resp.status().as_u16(), 404);
    }

    #[tokio::test]
    async fn hub_http_api_enforces_bearer_and_tailscale_auth() {
        let http = http_client();

        // 1. Bearer token mode.
        let token = generate_hub_bearer_token();
        let bearer_hub = HubServer::start(
            InstallKey::generate(),
            HubServerConfig::new(
                loopback_addr(),
                loopback_addr(),
                HubHttpAuth::Bearer(token.clone()),
            ),
        )
        .await
        .expect("start bearer hub");
        let bearer_base = format!("http://{}", bearer_hub.http_addr());

        // /api/health is lightweight and unauthenticated.
        let health = http
            .get(format!("{bearer_base}/api/health"))
            .send()
            .await
            .expect("GET /api/health");
        assert_eq!(health.status().as_u16(), 200);
        let health_json: Value = health.json().await.expect("health json");
        assert_eq!(health_json, json!({ "ok": true }));

        // Missing token -> 401.
        let missing = http
            .get(format!("{bearer_base}/api/sessions"))
            .send()
            .await
            .expect("missing bearer");
        assert_eq!(missing.status().as_u16(), 401);

        // Wrong token -> 401.
        let wrong = http
            .get(format!("{bearer_base}/api/sessions"))
            .header("Authorization", "Bearer deadbeef")
            .send()
            .await
            .expect("wrong bearer");
        assert_eq!(wrong.status().as_u16(), 401);

        // Valid Authorization header -> 200.
        let ok_header = http
            .get(format!("{bearer_base}/api/sessions"))
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await
            .expect("valid bearer header");
        assert_eq!(ok_header.status().as_u16(), 200);

        // Query-string token auth -> 400 pointing at Authorization header.
        let ok_query = http
            .get(format!("{bearer_base}/api/sessions?token={token}"))
            .send()
            .await
            .expect("bearer query token");
        assert_eq!(ok_query.status().as_u16(), 400);
        let query_body = ok_query.text().await.expect("query token response body");
        assert!(
            query_body.contains("Authorization: Bearer"),
            "unexpected query-token error body: {query_body}"
        );

        // Bearer mode ignores Tailscale-User-Login.
        let bearer_ts = http
            .get(format!("{bearer_base}/api/sessions"))
            .header("Tailscale-User-Login", "alice@example.com")
            .send()
            .await
            .expect("bearer with tailscale header");
        assert_eq!(bearer_ts.status().as_u16(), 401);

        drop(bearer_hub);

        // 2. Tailscale identity header mode with an exact allowed_user.
        let ts_hub = HubServer::start(
            InstallKey::generate(),
            HubServerConfig::new(
                loopback_addr(),
                loopback_addr(),
                HubHttpAuth::Tailscale {
                    allowed_user: "alice@example.com".to_string(),
                },
            ),
        )
        .await
        .expect("start tailscale hub");
        let ts_base = format!("http://{}", ts_hub.http_addr());

        // Missing Tailscale-User-Login -> 401.
        let ts_missing = http
            .get(format!("{ts_base}/api/sessions"))
            .send()
            .await
            .expect("missing tailscale header");
        assert_eq!(ts_missing.status().as_u16(), 401);

        // Wrong Tailscale-User-Login -> 401.
        let ts_wrong = http
            .get(format!("{ts_base}/api/sessions"))
            .header("Tailscale-User-Login", "mallory@example.com")
            .send()
            .await
            .expect("wrong tailscale user");
        assert_eq!(ts_wrong.status().as_u16(), 401);

        // Whitespace-only Tailscale-User-Login -> 401.
        let (ts_blank_status, _) = send_raw_http(
            ts_hub.http_addr(),
            "GET /api/sessions HTTP/1.1\r\nHost: 127.0.0.1\r\nTailscale-User-Login:    \r\nConnection: close\r\n\r\n",
        )
        .await;
        assert_eq!(ts_blank_status, 401);

        // Matching Tailscale-User-Login -> 200.
        let ts_ok = http
            .get(format!("{ts_base}/api/sessions"))
            .header("Tailscale-User-Login", "alice@example.com")
            .send()
            .await
            .expect("valid tailscale user");
        assert_eq!(ts_ok.status().as_u16(), 200);

        // 3. Tailscale any-user mode accepts any non-empty login.
        let ts_any_hub = HubServer::start(
            InstallKey::generate(),
            HubServerConfig::new(
                loopback_addr(),
                loopback_addr(),
                HubHttpAuth::TailscaleAnyUser,
            ),
        )
        .await
        .expect("start tailscale any-user hub");
        let ts_any_base = format!("http://{}", ts_any_hub.http_addr());

        let ts_any_missing = http
            .get(format!("{ts_any_base}/api/sessions"))
            .send()
            .await
            .expect("missing any-user tailscale header");
        assert_eq!(ts_any_missing.status().as_u16(), 401);

        let (ts_any_blank_status, _) = send_raw_http(
            ts_any_hub.http_addr(),
            "GET /api/sessions HTTP/1.1\r\nHost: 127.0.0.1\r\nTailscale-User-Login:    \r\nConnection: close\r\n\r\n",
        )
        .await;
        assert_eq!(ts_any_blank_status, 401);

        let ts_any_ok = http
            .get(format!("{ts_any_base}/api/sessions"))
            .header("Tailscale-User-Login", "bob@example.com")
            .send()
            .await
            .expect("valid any-user tailscale header");
        assert_eq!(ts_any_ok.status().as_u16(), 200);
    }

    #[tokio::test]
    async fn hub_server_rejects_empty_bearer_token_and_non_loopback_tailscale_auth() {
        assert!(!is_http_authorized(
            &HubHttpAuth::Bearer(String::new()),
            Some("Bearer "),
            None
        ));
        assert!(is_http_authorized(
            &HubHttpAuth::Bearer("tok".to_string()),
            Some("Bearer tok"),
            None
        ));
        assert!(!is_http_authorized(
            &HubHttpAuth::Bearer(String::new()),
            Some("Bearer "),
            Some("alice@example.com")
        ));
        assert!(!is_http_authorized(
            &HubHttpAuth::Tailscale {
                allowed_user: "   ".to_string(),
            },
            None,
            Some("alice@example.com")
        ));
        assert!(!is_http_authorized(
            &HubHttpAuth::TailscaleAnyUser,
            None,
            Some("   ")
        ));
        assert!(is_http_authorized(
            &HubHttpAuth::TailscaleAnyUser,
            None,
            Some("bob@example.com")
        ));

        let empty_err = match HubServer::start(
            InstallKey::generate(),
            HubServerConfig::new(
                loopback_addr(),
                loopback_addr(),
                HubHttpAuth::Bearer("   ".to_string()),
            ),
        )
        .await
        {
            Ok(_) => panic!("empty bearer token must be rejected"),
            Err(err) => err,
        };
        assert_eq!(empty_err.kind(), io::ErrorKind::InvalidInput);

        let empty_ts_user_err = match HubServer::start(
            InstallKey::generate(),
            HubServerConfig::new(
                loopback_addr(),
                loopback_addr(),
                HubHttpAuth::Tailscale {
                    allowed_user: "  ".to_string(),
                },
            ),
        )
        .await
        {
            Ok(_) => panic!("empty tailscale allowed_user must be rejected"),
            Err(err) => err,
        };
        assert_eq!(empty_ts_user_err.kind(), io::ErrorKind::InvalidInput);

        let non_loopback: SocketAddr = "0.0.0.0:0".parse().unwrap();
        for auth in [
            HubHttpAuth::Tailscale {
                allowed_user: "alice@example.com".to_string(),
            },
            HubHttpAuth::TailscaleAnyUser,
        ] {
            let ts_err = match HubServer::start(
                InstallKey::generate(),
                HubServerConfig::new(loopback_addr(), non_loopback, auth),
            )
            .await
            {
                Ok(_) => panic!("non-loopback tailscale auth must be rejected"),
                Err(err) => err,
            };
            assert_eq!(ts_err.kind(), io::ErrorKind::InvalidInput);
            assert!(ts_err.to_string().contains("loopback"), "{ts_err}");
        }

        let conflict_err = match HubServer::start(InstallKey::generate(), {
            let mut cfg = HubServerConfig::new(
                loopback_addr(),
                loopback_addr(),
                HubHttpAuth::TailscaleAnyUser,
            );
            cfg.allow_insecure_http = true;
            cfg
        })
        .await
        {
            Ok(_) => panic!("allow_insecure_http with tailscale auth must be rejected"),
            Err(err) => err,
        };
        assert_eq!(conflict_err.kind(), io::ErrorKind::InvalidInput);
        assert!(
            conflict_err.to_string().contains("--allow-insecure-http"),
            "{conflict_err}"
        );

        // Validation runs before binding any listener: reusing a bound node
        // address must still report InvalidInput, not AddrInUse.
        let held_listener = TcpListener::bind(loopback_addr())
            .await
            .expect("bind held listener");
        let non_loopback_err = match HubServer::start(
            InstallKey::generate(),
            HubServerConfig::new(
                held_listener.local_addr().expect("held listener addr"),
                non_loopback,
                HubHttpAuth::Bearer("secret-token".to_string()),
            ),
        )
        .await
        {
            Ok(_) => panic!("non-loopback cleartext bearer must be rejected"),
            Err(err) => err,
        };
        assert_eq!(non_loopback_err.kind(), io::ErrorKind::InvalidInput);
        let message = non_loopback_err.to_string();
        assert!(message.contains("loopback"), "{message}");
        assert!(message.contains("TLS reverse proxy"), "{message}");
        assert!(message.contains("--allow-insecure-http"), "{message}");

        // Explicit opt-in allows cleartext bearer on a non-loopback address.
        let mut insecure_cfg = HubServerConfig::new(
            loopback_addr(),
            non_loopback,
            HubHttpAuth::Bearer("secret-token".to_string()),
        );
        insecure_cfg.allow_insecure_http = true;
        let insecure_hub = HubServer::start(InstallKey::generate(), insecure_cfg)
            .await
            .expect("opt-in non-loopback bearer hub should start");
        assert!(
            !insecure_hub.http_addr().ip().is_loopback(),
            "opt-in hub should bind non-loopback, got {}",
            insecure_hub.http_addr()
        );
        let resp = http_client()
            .get(format!(
                "http://127.0.0.1:{}/api/sessions",
                insecure_hub.http_addr().port()
            ))
            .header("Authorization", "Bearer secret-token")
            .send()
            .await
            .expect("GET sessions on opt-in hub");
        assert_eq!(resp.status().as_u16(), 200);
    }

    #[tokio::test]
    async fn hub_server_enforces_allowed_node_fingerprints_allowlist() {
        let hub_key = InstallKey::generate();
        let allowed_node_key = InstallKey::generate();
        let unpinned_node_key = InstallKey::generate();
        let allowed_fp = fingerprint_from_bytes(&allowed_node_key.noise_keypair().public);
        let token = generate_hub_bearer_token();

        let mut cfg = HubServerConfig::new(
            loopback_addr(),
            loopback_addr(),
            HubHttpAuth::Bearer(token.clone()),
        );
        cfg.allowed_node_fingerprints = HashSet::from([allowed_fp.clone()]);

        let server = HubServer::start(hub_key, cfg)
            .await
            .expect("start allowlisted hub server");

        let client_cfg = HubClientConfig {
            addr: server.node_addr().to_string(),
            hub_fingerprint: server.hub_fingerprint().to_string(),
            hub_public_key: server.hub_public_key_b64().to_string(),
            hub_noise_public_key: server.hub_noise_public_key_b64().to_string(),
        };

        // Pinned node connects cleanly.
        let allowed_client = HubClient::start(
            allowed_node_key,
            client_cfg.clone(),
            sample_registration("sess-allowed"),
        );
        timeout(Duration::from_secs(5), async {
            loop {
                if allowed_client.status() == HubConnectionStatus::Connected {
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("pinned node should connect");

        // Unpinned node is refused during Noise IK handshake.
        let unpinned_client = HubClient::start(
            unpinned_node_key,
            client_cfg,
            sample_registration("sess-unpinned"),
        );
        timeout(Duration::from_secs(5), async {
            loop {
                match unpinned_client.status() {
                    HubConnectionStatus::Reconnecting { attempt, .. } if attempt >= 1 => break,
                    HubConnectionStatus::Connected => {
                        panic!("unpinned node must never connect to allowlisted hub")
                    }
                    _ => sleep(Duration::from_millis(10)).await,
                }
            }
        })
        .await
        .expect("unpinned node should be rejected and enter reconnecting");

        let http = http_client();
        let resp = http
            .get(format!("http://{}/api/sessions", server.http_addr()))
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await
            .expect("GET /api/sessions");
        assert_eq!(resp.status().as_u16(), 200);
        let sessions: Vec<HubSessionSummary> = resp.json().await.expect("sessions json");
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].session_id, "sess-allowed");
        assert_eq!(sessions[0].node_fingerprint, allowed_fp);
        assert_eq!(
            sessions[0].hub_session_id,
            derive_hub_session_id(&allowed_fp, "sess-allowed")
        );
    }

    #[test]
    fn allow_peers_accepts_only_paired_peers() {
        let paired_key = InstallKey::generate();
        let other_key = InstallKey::generate();
        let paired_fp = node_fingerprint(&paired_key);
        let peer =
            |name: &str, public_key: Option<String>, noise_public_key: Option<String>| PeerConfig {
                name: name.to_string(),
                host: "127.0.0.1".to_string(),
                port: 45850,
                public_key,
                noise_public_key,
                transport: crate::messaging::peers::PeerTransport::default(),
            };
        let peers = vec![
            peer(
                "paired",
                Some(paired_key.public_key_b64()),
                Some(paired_key.noise_keypair().public_key_b64()),
            ),
            peer(
                "noise-only",
                None,
                Some(other_key.noise_keypair().public_key_b64()),
            ),
            peer("install-only", Some(other_key.public_key_b64()), None),
            peer(
                "invalid-noise",
                Some(other_key.public_key_b64()),
                Some("not-a-key".to_string()),
            ),
            peer(
                "invalid-install",
                Some("not-a-key".to_string()),
                Some(other_key.noise_keypair().public_key_b64()),
            ),
        ];
        let mut cfg = HubServerConfig::new(
            loopback_addr(),
            loopback_addr(),
            HubHttpAuth::Bearer("tok".to_string()),
        );
        assert!(cfg.allowed_node_fingerprints.is_empty());
        cfg.allow_peers(&peers);
        assert_eq!(cfg.allowed_node_fingerprints, HashSet::from([paired_fp]));
    }

    #[tokio::test]
    async fn default_hub_config_rejects_all_nodes() {
        let token = generate_hub_bearer_token();
        let server = HubServer::start(
            InstallKey::generate(),
            HubServerConfig::new(
                loopback_addr(),
                loopback_addr(),
                HubHttpAuth::Bearer(token.clone()),
            ),
        )
        .await
        .expect("empty-allowlist hub still starts for HTTP-only use");

        let node_key = InstallKey::generate();
        let client_cfg = HubClientConfig {
            addr: server.node_addr().to_string(),
            hub_fingerprint: server.hub_fingerprint().to_string(),
            hub_public_key: server.hub_public_key_b64().to_string(),
            hub_noise_public_key: server.hub_noise_public_key_b64().to_string(),
        };
        let client = HubClient::start(
            node_key,
            client_cfg,
            sample_registration("sess-default-rejected"),
        );
        timeout(Duration::from_secs(5), async {
            loop {
                match client.status() {
                    HubConnectionStatus::Reconnecting { attempt, .. } if attempt >= 1 => break,
                    HubConnectionStatus::Connected => {
                        panic!("node must not connect to a default fail-closed hub")
                    }
                    _ => sleep(Duration::from_millis(10)).await,
                }
            }
        })
        .await
        .expect("default hub must reject node and drive client to reconnecting");

        let resp = http_client()
            .get(format!("http://{}/api/sessions", server.http_addr()))
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await
            .expect("GET /api/sessions");
        assert_eq!(resp.status().as_u16(), 200);
        let sessions: Vec<HubSessionSummary> = resp.json().await.expect("sessions json");
        assert!(sessions.is_empty());
    }

    #[tokio::test]
    async fn hub_http_rejects_duplicate_identity_headers_and_query_tokens() {
        let token = generate_hub_bearer_token();
        let bearer_hub = HubServer::start(
            InstallKey::generate(),
            HubServerConfig::new(
                loopback_addr(),
                loopback_addr(),
                HubHttpAuth::Bearer(token.clone()),
            ),
        )
        .await
        .expect("start bearer hub");
        let bearer_addr = bearer_hub.http_addr();

        let duplicate_auth = format!(
            "GET /api/sessions HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\nauthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
        );
        let (status, body) = send_raw_http(bearer_addr, &duplicate_auth).await;
        assert_eq!(status, 400);
        assert!(
            body.contains("duplicate Authorization header"),
            "unexpected duplicate-auth body: {body}"
        );

        for (request, needle) in [
            (
                "GET /api/sessions HTTP/1.1\r\nHost: 127.0.0.1\r\nHeader : value\r\nConnection: close\r\n\r\n",
                "invalid header name",
            ),
            (
                "GET /api/sessions HTTP/1.1\r\nHost: 127.0.0.1\r\n Authorization: Bearer tok\r\nConnection: close\r\n\r\n",
                "obs-fold header continuation",
            ),
            (
                "GET /api/sessions HTTP/1.1\r\nHost: 127.0.0.1\r\n\tAuthorization: Bearer tok\r\nConnection: close\r\n\r\n",
                "obs-fold header continuation",
            ),
        ] {
            let (status, body) = send_raw_http(bearer_addr, request).await;
            assert_eq!(status, 400, "request={request:?}");
            assert!(
                body.contains(needle),
                "unexpected strict-header body for {request:?}: {body}"
            );
        }

        for path in [
            format!("/api/health?token={token}"),
            format!("/api/sessions?foo=bar&token={token}"),
            format!("/api/sessions?%74oken={token}"),
            format!("/api/sessions/hs_fake/stream?token={token}"),
        ] {
            let request = format!(
                "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
            );
            let (status, body) = send_raw_http(bearer_addr, &request).await;
            assert_eq!(status, 400, "path={path}");
            assert!(
                body.contains("Authorization: Bearer"),
                "unexpected query-token body for {path}: {body}"
            );
        }

        let ts_hub = HubServer::start(
            InstallKey::generate(),
            HubServerConfig::new(
                loopback_addr(),
                loopback_addr(),
                HubHttpAuth::Tailscale {
                    allowed_user: "alice@example.com".to_string(),
                },
            ),
        )
        .await
        .expect("start tailscale hub");
        let duplicate_ts = "GET /api/sessions HTTP/1.1\r\nHost: 127.0.0.1\r\nTailscale-User-Login: alice@example.com\r\ntailscale-user-login: alice@example.com\r\nConnection: close\r\n\r\n";
        let (status, body) = send_raw_http(ts_hub.http_addr(), duplicate_ts).await;
        assert_eq!(status, 400);
        assert!(
            body.contains("duplicate Tailscale-User-Login header"),
            "unexpected duplicate-ts body: {body}"
        );

        let ts_query = format!(
            "GET /api/sessions?token={token} HTTP/1.1\r\nHost: 127.0.0.1\r\nTailscale-User-Login: alice@example.com\r\nConnection: close\r\n\r\n"
        );
        let (status, body) = send_raw_http(ts_hub.http_addr(), &ts_query).await;
        assert_eq!(status, 400);
        assert!(
            body.contains("Tailscale-User-Login"),
            "tailscale query-token error should name its auth mode: {body}"
        );
        assert!(
            !body.contains("Authorization: Bearer"),
            "tailscale query-token error must not suggest bearer auth: {body}"
        );
    }

    #[tokio::test]
    async fn hub_server_trims_padded_bearer_and_tailscale_config() {
        let bearer_hub = HubServer::start(
            InstallKey::generate(),
            HubServerConfig::new(
                loopback_addr(),
                loopback_addr(),
                HubHttpAuth::Bearer("  padded-token  ".to_string()),
            ),
        )
        .await
        .expect("start padded bearer hub");
        let resp = http_client()
            .get(format!("http://{}/api/sessions", bearer_hub.http_addr()))
            .header("Authorization", "Bearer padded-token")
            .send()
            .await
            .expect("GET sessions with trimmed bearer");
        assert_eq!(resp.status().as_u16(), 200);

        let ts_hub = HubServer::start(
            InstallKey::generate(),
            HubServerConfig::new(
                loopback_addr(),
                loopback_addr(),
                HubHttpAuth::Tailscale {
                    allowed_user: "  alice@example.com  ".to_string(),
                },
            ),
        )
        .await
        .expect("start padded tailscale hub");
        let resp = http_client()
            .get(format!("http://{}/api/sessions", ts_hub.http_addr()))
            .header("Tailscale-User-Login", "alice@example.com")
            .send()
            .await
            .expect("GET sessions with trimmed tailscale user");
        assert_eq!(resp.status().as_u16(), 200);
    }

    #[tokio::test]
    async fn hub_serves_embedded_pwa_and_webmanifest_with_security_headers() {
        let token = generate_hub_bearer_token();
        let hub = HubServer::start(
            InstallKey::generate(),
            HubServerConfig::new(loopback_addr(), loopback_addr(), HubHttpAuth::Bearer(token)),
        )
        .await
        .expect("start hub server");

        let http = http_client();
        let base_url = format!("http://{}", hub.http_addr());

        for path in ["/", "/index.html"] {
            let resp = http
                .get(format!("{base_url}{path}"))
                .send()
                .await
                .expect("GET PWA shell");
            assert_eq!(resp.status().as_u16(), 200, "path={path}");
            let ct = resp
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            assert!(
                ct.starts_with("text/html"),
                "expected text/html for {path}, got {ct:?}"
            );
            let csp = resp
                .headers()
                .get("content-security-policy")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            assert_eq!(csp, HUB_PWA_CSP);
            let nosniff = resp
                .headers()
                .get("x-content-type-options")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            assert_eq!(nosniff, "nosniff");

            let body = resp.text().await.expect("PWA html body");
            assert!(body.contains("hrdr hub"), "missing title in {path}");
            assert!(
                body.contains("/api/sessions"),
                "missing /api/sessions call in {path}"
            );
            assert!(
                body.contains("id=\"hrdr-stream-core\""),
                "PWA must embed the testable stream core"
            );
            assert!(
                body.contains("createSseParser"),
                "PWA must use the extracted SSE parser"
            );
            assert!(
                body.contains("applyStreamEnvelope"),
                "PWA must apply stream envelopes through the testable core"
            );
            assert!(
                body.contains("text/event-stream"),
                "PWA must request text/event-stream"
            );
            assert!(
                body.contains("getReader"),
                "PWA must read the SSE response body incrementally"
            );
            assert!(
                body.contains("AbortController"),
                "PWA must abort stale streams"
            );
            assert!(
                !body.contains("new EventSource"),
                "PWA must not use EventSource"
            );
            assert!(
                !body.contains("?token="),
                "PWA must keep tokens out of URLs"
            );
            assert!(
                !body.contains("tokenQuery"),
                "PWA must not build a query-string token"
            );
            for forbidden in [
                "approval-bar",
                "submitApprovalReply",
                "waiting_approval",
                "Approval pending",
                "approval-req-input",
                "approve actions",
            ] {
                assert!(
                    !body.contains(forbidden),
                    "PWA must not contain removed approval identifier {forbidden:?}"
                );
            }
        }

        let manifest_resp = http
            .get(format!("{base_url}/manifest.webmanifest"))
            .send()
            .await
            .expect("GET /manifest.webmanifest");
        assert_eq!(manifest_resp.status().as_u16(), 200);
        let manifest_ct = manifest_resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(
            manifest_ct.starts_with("application/manifest+json"),
            "expected application/manifest+json, got {manifest_ct:?}"
        );
        let manifest_json: Value = manifest_resp
            .json()
            .await
            .expect("valid manifest.webmanifest JSON");
        assert_eq!(manifest_json["display"], "standalone");
        assert_eq!(manifest_json["name"], "hrdr hub");

        // Non-GET methods on static PWA routes are rejected with 405.
        let post_root = http
            .post(format!("{base_url}/"))
            .send()
            .await
            .expect("POST /");
        assert_eq!(post_root.status().as_u16(), 405);
    }

    fn extract_pwa_script(html: &str, id: &str) -> String {
        let open = format!("<script id=\"{id}\">");
        let start = html
            .find(&open)
            .unwrap_or_else(|| panic!("missing {open} in pwa.html"))
            + open.len();
        let rest = &html[start..];
        let end = rest.find("</script>").expect("unterminated script block");
        rest[..end].to_string()
    }

    #[test]
    fn pwa_stream_core_parser_and_envelope_filter_execute_under_node() {
        let core_script = extract_pwa_script(HUB_PWA_HTML, "hrdr-stream-core");
        let harness = r##"
const assert = require("assert");
const core = globalThis.__hrdrHubStreamCore;
assert.ok(core, "hrdr stream core global missing");
const encoder = new TextEncoder();

function collect(chunks) {
  const out = [];
  const parser = core.createSseParser((raw) => out.push(raw));
  for (const chunk of chunks) {
    parser.push(chunk);
  }
  parser.finish();
  return out;
}
function bytes(text) {
  return encoder.encode(text);
}

// Partial chunks split a line and multiple events arrive in one byte stream.
const twoEvents = bytes('data: {"seq":1}\n\ndata: {"seq":2}\n\n');
const smallChunks = [];
for (let i = 0; i < twoEvents.length; i += 3) {
  smallChunks.push(twoEvents.slice(i, i + 3));
}
assert.deepStrictEqual(collect(smallChunks), ['{"seq":1}', '{"seq":2}']);

// Multibyte UTF-8 split across byte chunks decodes correctly.
const utf8Chunks = [];
const utf8Bytes = bytes('data: {"seq":1,"text":"café 🚀"}\n\n');
for (let i = 0; i < utf8Bytes.length; i += 1) {
  utf8Chunks.push(utf8Bytes.slice(i, i + 1));
}
assert.deepStrictEqual(collect(utf8Chunks), ['{"seq":1,"text":"café 🚀"}']);

// CRLF delimiters are accepted.
assert.deepStrictEqual(collect([bytes('data: {"seq":1}\r\n\r\n')]), ['{"seq":1}']);

// Multi-line data is joined with newlines; comments/id/event are ignored.
assert.deepStrictEqual(
  collect([bytes(': keepalive\nid: 7\nevent: message\ndata: line1\ndata: line2\n\n')]),
  ["line1\nline2"]
);

// EOF flush emits a trailing event without a final blank line.
assert.deepStrictEqual(collect([bytes('data: tail')]), ["tail"]);
assert.deepStrictEqual(collect([bytes('data: tail\n')]), ["tail"]);

// Malformed JSON is ignored.
const state = { lastSeq: 0 };
const rendered = [];
assert.strictEqual(
  core.applyStreamEnvelope("{not json", state, (ev) => rendered.push(ev)),
  false
);
assert.strictEqual(state.lastSeq, 0);
assert.deepStrictEqual(rendered, []);

// Non-object and structurally invalid envelopes are ignored without throwing.
for (const raw of ["null", "42", '"text"', "true", "[]", "{}"]) {
  assert.strictEqual(
    core.applyStreamEnvelope(raw, state, (ev) => rendered.push(ev)),
    false,
    `non-object/malformed envelope accepted: ${raw}`
  );
}
assert.strictEqual(state.lastSeq, 0);
assert.deepStrictEqual(rendered, []);

// Duplicate and out-of-order sequence numbers are filtered; newer ones render.
assert.strictEqual(
  core.applyStreamEnvelope('{"seq":2,"event":{"kind":"two"}}', state, (ev) => rendered.push(ev)),
  true
);
assert.strictEqual(state.lastSeq, 2);
assert.strictEqual(
  core.applyStreamEnvelope('{"seq":2,"event":{"kind":"dup"}}', state, (ev) => rendered.push(ev)),
  false
);
assert.strictEqual(
  core.applyStreamEnvelope('{"seq":1,"event":{"kind":"old"}}', state, (ev) => rendered.push(ev)),
  false
);
assert.strictEqual(
  core.applyStreamEnvelope('{"seq":3,"event":{"kind":"three"}}', state, (ev) => rendered.push(ev)),
  true
);
assert.strictEqual(state.lastSeq, 3);
assert.deepStrictEqual(
  rendered.map((ev) => ev.kind),
  ["two", "three"]
);

// Reconnect backoff is bounded and only resets after a stable live stream.
assert.deepStrictEqual(core.nextRetryState(0, false), {
  delay_ms: 1000,
  next_attempt: 1
});
assert.deepStrictEqual(core.nextRetryState(1, false), {
  delay_ms: 2000,
  next_attempt: 2
});
assert.deepStrictEqual(core.nextRetryState(5, false), {
  delay_ms: 30000,
  next_attempt: 6
});
assert.deepStrictEqual(core.nextRetryState(10, false), {
  delay_ms: 30000,
  next_attempt: 11
});
assert.deepStrictEqual(core.nextRetryState(7, true), {
  delay_ms: 1000,
  next_attempt: 1
});
console.log("hrdr-stream-core-tests: passed");
"##;
        let script = format!("{core_script}\n{harness}");
        let output = Command::new("node")
            .arg("-e")
            .arg(&script)
            .output()
            .unwrap_or_else(|err| panic!("PWA stream core tests require `node` on PATH: {err}"));
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "node PWA stream core test failed (status {:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
            output.status.code()
        );
        assert!(
            stdout.contains("hrdr-stream-core-tests: passed"),
            "node PWA stream core test did not reach completion\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
    }

    #[test]
    fn derive_hub_session_id_is_deterministic_and_domain_separated() {
        let fp = format!("sha256:{}", "a".repeat(64));
        let id = derive_hub_session_id(&fp, "sess-e2e");
        assert_eq!(
            id,
            "hs_4a12498335a4bc2572f9b647f510214d46b2dbb1300d0436e66b726f052e1dce"
        );
        assert_eq!(id.len(), 67);
        assert!(
            id.strip_prefix("hs_").is_some_and(|hex| hex.len() == 64
                && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
        );
        assert_eq!(id, derive_hub_session_id(&fp, "sess-e2e"));
        // Length prefixes keep concatenated inputs unambiguous.
        assert_ne!(
            derive_hub_session_id("ab", "c"),
            derive_hub_session_id("a", "bc")
        );
        assert_ne!(
            derive_hub_session_id(&fp, "sess-e2e"),
            derive_hub_session_id(&fp, "sess-e2f")
        );
        assert_ne!(
            derive_hub_session_id(&fp, "sess-e2e"),
            derive_hub_session_id(&format!("sha256:{}", "b".repeat(64)), "sess-e2e")
        );
    }

    #[tokio::test]
    async fn hub_server_keeps_same_local_slug_sessions_from_two_nodes_distinct() {
        let hub_key = InstallKey::generate();
        let token = generate_hub_bearer_token();
        let node_a_key = InstallKey::generate();
        let node_b_key = InstallKey::generate();
        let fp_a = node_fingerprint(&node_a_key);
        let fp_b = node_fingerprint(&node_b_key);
        assert_ne!(fp_a, fp_b);
        let server = HubServer::start(
            hub_key,
            config_allowing_nodes(
                HubHttpAuth::Bearer(token.clone()),
                [fp_a.clone(), fp_b.clone()],
            ),
        )
        .await
        .expect("start hub server");
        let client_cfg = HubClientConfig {
            addr: server.node_addr().to_string(),
            hub_fingerprint: server.hub_fingerprint().to_string(),
            hub_public_key: server.hub_public_key_b64().to_string(),
            hub_noise_public_key: server.hub_noise_public_key_b64().to_string(),
        };

        let hub_a = derive_hub_session_id(&fp_a, "same-slug");
        let hub_b = derive_hub_session_id(&fp_b, "same-slug");
        assert_ne!(hub_a, hub_b);

        let mut node_a = HubClient::start(
            node_a_key,
            client_cfg.clone(),
            sample_registration("same-slug"),
        );
        let mut node_b = HubClient::start(node_b_key, client_cfg, sample_registration("same-slug"));
        wait_until_connected(&node_a).await;
        wait_until_connected(&node_b).await;

        node_a.send_event(HubEvent::TextDelta {
            text: "from node a".to_string(),
        });
        node_b.send_event(HubEvent::TextDelta {
            text: "from node b".to_string(),
        });

        let http = http_client();
        let base_url = format!("http://{}", server.http_addr());
        let sessions = wait_for_sessions(&http, &base_url, &token, |list| {
            list.len() == 2 && list.iter().all(|s| s.connected && s.event_count == 1)
        })
        .await;
        let session_a = sessions
            .iter()
            .find(|s| s.hub_session_id == hub_a)
            .expect("node a session present");
        let session_b = sessions
            .iter()
            .find(|s| s.hub_session_id == hub_b)
            .expect("node b session present");
        assert_eq!(session_a.session_id, "same-slug");
        assert_eq!(session_b.session_id, "same-slug");
        assert_eq!(session_a.node_fingerprint, fp_a);
        assert_eq!(session_b.node_fingerprint, fp_b);
        assert_eq!(session_a.event_count, 1);
        assert_eq!(session_b.event_count, 1);

        // SSE on node A's hub id replays only node A's event.
        let mut sse_a = open_sse_stream(server.http_addr(), &hub_a, &token).await;
        let replayed = timeout(Duration::from_secs(5), read_next_sse_envelope(&mut sse_a))
            .await
            .expect("receive node a replay");
        assert_eq!(replayed.seq, 1);
        assert_eq!(replayed.session_id, "same-slug");
        assert_eq!(
            replayed.event,
            HubEvent::TextDelta {
                text: "from node a".to_string()
            }
        );
        drop(sse_a);

        // Prompt routed by hub id reaches only node A.
        let prompt_task = spawn_post_command(
            &http,
            format!("{base_url}/api/sessions/{hub_a}/prompt"),
            &token,
            Some(json!({ "text": "for node a", "steer": false })),
        );
        let cmd_a = timeout(Duration::from_secs(5), node_a.recv_command())
            .await
            .expect("node a receives command")
            .expect("node a command channel open");
        assert_eq!(cmd_a.session_id, "same-slug");
        assert_eq!(
            cmd_a.command,
            HubCommand::Prompt {
                text: "for node a".to_string()
            }
        );
        assert!(
            timeout(Duration::from_millis(200), node_b.recv_command())
                .await
                .is_err(),
            "node b must not receive node a's command"
        );
        cmd_a.ack(true, None);
        let prompt_resp = prompt_task.await.expect("prompt task");
        assert_eq!(prompt_resp.status().as_u16(), 200);

        // Cancel routed by hub id reaches only node B.
        let cancel_task = spawn_post_command(
            &http,
            format!("{base_url}/api/sessions/{hub_b}/cancel"),
            &token,
            None,
        );
        let cmd_b = timeout(Duration::from_secs(5), node_b.recv_command())
            .await
            .expect("node b receives command")
            .expect("node b command channel open");
        assert_eq!(cmd_b.session_id, "same-slug");
        assert_eq!(cmd_b.command, HubCommand::Cancel);
        assert!(
            timeout(Duration::from_millis(200), node_a.recv_command())
                .await
                .is_err(),
            "node a must not receive node b's command"
        );
        cmd_b.ack(true, None);
        let cancel_resp = cancel_task.await.expect("cancel task");
        assert_eq!(cancel_resp.status().as_u16(), 200);

        // The node-local slug is rejected as a route identifier.
        let local_resp = http
            .post(format!("{base_url}/api/sessions/same-slug/cancel"))
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await
            .expect("POST cancel to local slug");
        assert_eq!(local_resp.status().as_u16(), 404);

        // Disconnecting node A keeps both collision-free records distinct.
        drop(node_a);
        let after = wait_for_sessions(&http, &base_url, &token, |list| {
            list.len() == 2
                && list
                    .iter()
                    .any(|s| s.hub_session_id == hub_a && !s.connected)
                && list
                    .iter()
                    .any(|s| s.hub_session_id == hub_b && s.connected)
        })
        .await;
        let offline_a = after
            .iter()
            .find(|s| s.hub_session_id == hub_a)
            .expect("node a record remains offline");
        let online_b = after
            .iter()
            .find(|s| s.hub_session_id == hub_b)
            .expect("node b record remains online");
        assert_eq!(offline_a.session_id, "same-slug");
        assert_eq!(offline_a.node_fingerprint, fp_a);
        assert_eq!(offline_a.run_state, HubRunState::Offline);
        assert_eq!(offline_a.event_count, 1);
        assert_eq!(online_b.session_id, "same-slug");
        assert_eq!(online_b.node_fingerprint, fp_b);
        assert_eq!(online_b.run_state, HubRunState::Idle);
        assert_eq!(online_b.event_count, 1);
        let _ = node_b;
    }

    #[tokio::test]
    async fn hub_server_keeps_hub_session_id_stable_across_reconnect_and_takeover() {
        let hub_key = InstallKey::generate();
        let token = generate_hub_bearer_token();
        let seed = [0x5a; 32];
        let expected_fp = node_fingerprint(&InstallKey::from_bytes(&seed));
        let expected_hub_id = derive_hub_session_id(&expected_fp, "sess-stable");
        let server = HubServer::start(
            hub_key,
            config_allowing_nodes(HubHttpAuth::Bearer(token.clone()), [expected_fp.clone()]),
        )
        .await
        .expect("start hub server");
        let client_cfg = HubClientConfig {
            addr: server.node_addr().to_string(),
            hub_fingerprint: server.hub_fingerprint().to_string(),
            hub_public_key: server.hub_public_key_b64().to_string(),
            hub_noise_public_key: server.hub_noise_public_key_b64().to_string(),
        };

        let first = HubClient::start(
            InstallKey::from_bytes(&seed),
            client_cfg.clone(),
            sample_registration("sess-stable"),
        );
        wait_until_connected(&first).await;
        let http = http_client();
        let base_url = format!("http://{}", server.http_addr());
        let sessions = wait_for_sessions(&http, &base_url, &token, |list| {
            list.len() == 1 && list[0].connected && list[0].hub_session_id == expected_hub_id
        })
        .await;
        assert_eq!(sessions[0].session_id, "sess-stable");
        assert_eq!(sessions[0].node_fingerprint, expected_fp);

        // A reconnect with the same key and slug reuses the same hub identity.
        drop(first);
        wait_for_sessions(&http, &base_url, &token, |list| {
            list.len() == 1 && !list[0].connected && list[0].hub_session_id == expected_hub_id
        })
        .await;
        let mut reconnected = HubClient::start(
            InstallKey::from_bytes(&seed),
            client_cfg.clone(),
            sample_registration("sess-stable"),
        );
        wait_until_connected(&reconnected).await;
        let sessions = wait_for_sessions(&http, &base_url, &token, |list| {
            list.len() == 1 && list[0].connected && list[0].hub_session_id == expected_hub_id
        })
        .await;
        assert_eq!(sessions[0].session_id, "sess-stable");

        let prompt_task = spawn_post_command(
            &http,
            format!("{base_url}/api/sessions/{expected_hub_id}/prompt"),
            &token,
            Some(json!({ "text": "after reconnect", "steer": false })),
        );
        let cmd = timeout(Duration::from_secs(5), reconnected.recv_command())
            .await
            .expect("reconnected node receives command")
            .expect("command channel open");
        assert_eq!(cmd.session_id, "sess-stable");
        assert_eq!(
            cmd.command,
            HubCommand::Prompt {
                text: "after reconnect".to_string()
            }
        );
        cmd.ack(true, None);
        let prompt_resp = prompt_task.await.expect("prompt task");
        assert_eq!(prompt_resp.status().as_u16(), 200);

        // A replacement connection with the same key and slug takes over the hub record.
        let mut replacement = HubClient::start(
            InstallKey::from_bytes(&seed),
            client_cfg,
            sample_registration("sess-stable"),
        );
        wait_until_connected(&replacement).await;
        let mut got_takeover = false;
        for _ in 0..50 {
            let prompt_task = spawn_post_command(
                &http,
                format!("{base_url}/api/sessions/{expected_hub_id}/prompt"),
                &token,
                Some(json!({ "text": "takeover", "steer": false })),
            );
            let mut on_replacement = false;
            tokio::select! {
                res = timeout(Duration::from_secs(5), replacement.recv_command()) => {
                    if let Ok(Some(cmd)) = res {
                        assert_eq!(cmd.session_id, "sess-stable");
                        if matches!(&cmd.command, HubCommand::Prompt { text } if text == "takeover") {
                            cmd.ack(true, None);
                            on_replacement = true;
                        } else {
                            cmd.ack(false, Some("unexpected prompt".to_string()));
                        }
                    }
                }
                res = timeout(Duration::from_secs(5), reconnected.recv_command()) => {
                    if let Ok(Some(cmd)) = res {
                        cmd.ack(false, Some("superseded connection owns the route".to_string()));
                    }
                }
            }
            let resp = prompt_task.await.expect("takeover prompt task");
            if on_replacement {
                assert_eq!(resp.status().as_u16(), 200);
                got_takeover = true;
                break;
            }
            assert_eq!(resp.status().as_u16(), 409);
            sleep(Duration::from_millis(20)).await;
        }
        assert!(
            got_takeover,
            "replacement connection should receive commands"
        );

        // Dropping the older connection must not mark the replacement's record offline.
        drop(reconnected);
        sleep(Duration::from_millis(150)).await;
        let sessions = wait_for_sessions(&http, &base_url, &token, |list| {
            list.len() == 1 && list[0].connected && list[0].hub_session_id == expected_hub_id
        })
        .await;
        assert_eq!(sessions[0].session_id, "sess-stable");
        assert_eq!(sessions[0].node_fingerprint, expected_fp);

        let prompt_task = spawn_post_command(
            &http,
            format!("{base_url}/api/sessions/{expected_hub_id}/prompt"),
            &token,
            Some(json!({ "text": "after old drop", "steer": false })),
        );
        let cmd = timeout(Duration::from_secs(5), replacement.recv_command())
            .await
            .expect("replacement node receives command")
            .expect("command channel open");
        assert_eq!(cmd.session_id, "sess-stable");
        assert_eq!(
            cmd.command,
            HubCommand::Prompt {
                text: "after old drop".to_string()
            }
        );
        cmd.ack(true, None);
        let prompt_resp = prompt_task.await.expect("prompt task");
        assert_eq!(prompt_resp.status().as_u16(), 200);
    }

    #[test]
    fn superseded_connection_cannot_take_over_a_record_or_mutate_it() {
        let key = InstallKey::generate();
        let fp = fingerprint_from_bytes(&key.noise_keypair().public);
        let noise_keypair = key.noise_keypair();
        let state = HubServerState {
            install_key: key,
            hub_noise_keypair: noise_keypair,
            http_auth: HubHttpAuth::Bearer("tok".to_string()),
            allowed_node_fingerprints: HashSet::new(),
            sessions: Mutex::new(HashMap::new()),
            pending_acks: Mutex::new(HashMap::new()),
            next_connection_id: AtomicU64::new(1),
        };
        let hub_id = derive_hub_session_id(&fp, "same-slug");
        let (tx_newer, mut rx_newer) = mpsc::unbounded_channel::<SignedHubCommand>();
        let (tx_older, mut rx_older) = mpsc::unbounded_channel::<SignedHubCommand>();

        assert_eq!(
            state.register_session(sample_registration("same-slug"), &fp, 2, tx_newer),
            Some(hub_id.clone())
        );
        // A superseded connection's delayed Register is ignored outright.
        assert_eq!(
            state.register_session(sample_registration("same-slug"), &fp, 1, tx_older),
            None
        );

        // Equal connection_id (re-registration/update) is allowed.
        let (tx_updated, mut rx_updated) = mpsc::unbounded_channel::<SignedHubCommand>();
        let mut updated = sample_registration("same-slug");
        updated.session_name = "renamed".to_string();
        assert_eq!(
            state.register_session(updated, &fp, 2, tx_updated),
            Some(hub_id.clone())
        );

        // Stale connection heartbeat, event, and disconnect are all ignored.
        state.record_heartbeat(&hub_id, HubRunState::Running, 1);
        state.record_event(
            HubEventEnvelope {
                seq: 1,
                ts: unix_now_secs(),
                session_id: "same-slug".to_string(),
                event: HubEvent::TextDelta {
                    text: "stale".to_string(),
                },
            },
            &hub_id,
            1,
        );
        state.mark_connection_offline(&hub_id, 1);

        {
            let sessions = state.sessions.lock().unwrap();
            let record = sessions.get(&hub_id).expect("record exists");
            assert_eq!(record.connection_id, 2);
            assert!(record.connected);
            assert_eq!(record.registration.session_name, "renamed");
            assert_eq!(record.registration.run_state, HubRunState::Idle);
            assert_eq!(record.replay.len(), 0);
            record
                .command_tx
                .as_ref()
                .expect("command channel")
                .send(SignedHubCommand::new_signed(
                    &state.install_key,
                    "req-1",
                    unix_now_secs(),
                    "same-slug",
                    HubCommand::Cancel,
                ))
                .expect("send command to active connection");
        }
        assert!(rx_updated.try_recv().is_ok());
        assert!(rx_newer.try_recv().is_err());
        assert!(rx_older.try_recv().is_err());
    }

    #[tokio::test]
    async fn hub_server_ignores_frames_for_a_stale_local_session_after_switching() {
        let hub_key = InstallKey::generate();
        let node_key = InstallKey::generate();
        let fp = node_fingerprint(&node_key);
        let hub_a = derive_hub_session_id(&fp, "sess-a");
        let hub_b = derive_hub_session_id(&fp, "sess-b");
        let token = generate_hub_bearer_token();
        let server = HubServer::start(
            hub_key,
            config_allowing_nodes(HubHttpAuth::Bearer(token.clone()), [fp.clone()]),
        )
        .await
        .expect("start hub server");
        let http = http_client();
        let base_url = format!("http://{}", server.http_addr());

        let mut raw = connect_raw_node(&server, &node_key).await;
        write_frame(&mut raw, &HubFrame::Register(sample_registration("sess-a"))).await;
        wait_for_sessions(&http, &base_url, &token, |list| {
            list.len() == 1 && list[0].connected && list[0].hub_session_id == hub_a
        })
        .await;

        // Switch the connection's active session to B; A becomes an offline
        // record whose connection_id still equals this connection's id.
        write_frame(&mut raw, &HubFrame::Register(sample_registration("sess-b"))).await;
        wait_for_sessions(&http, &base_url, &token, |list| {
            list.len() == 2
                && list
                    .iter()
                    .any(|s| s.hub_session_id == hub_a && !s.connected)
                && list
                    .iter()
                    .any(|s| s.hub_session_id == hub_b && s.connected)
        })
        .await;

        let ts = unix_now_secs();
        for stale_session in ["sess-a", "nonexistent"] {
            write_frame(
                &mut raw,
                &HubFrame::Heartbeat {
                    session_id: stale_session.to_string(),
                    run_state: HubRunState::WaitingAsk,
                    ts,
                },
            )
            .await;
            write_frame(
                &mut raw,
                &HubFrame::Event(HubEventEnvelope {
                    seq: 1,
                    ts,
                    session_id: stale_session.to_string(),
                    event: HubEvent::TextDelta {
                        text: "stale".to_string(),
                    },
                }),
            )
            .await;
        }
        // Ordered after the stale frames on the same connection, so observing
        // it proves they were processed and ignored.
        write_frame(
            &mut raw,
            &HubFrame::Event(HubEventEnvelope {
                seq: 1,
                ts,
                session_id: "sess-b".to_string(),
                event: HubEvent::TextDelta {
                    text: "matching".to_string(),
                },
            }),
        )
        .await;

        let sessions = wait_for_sessions(&http, &base_url, &token, |list| {
            list.iter()
                .any(|s| s.hub_session_id == hub_b && s.event_count == 1)
        })
        .await;
        let session_a = sessions
            .iter()
            .find(|s| s.hub_session_id == hub_a)
            .expect("stale session A remains offline");
        assert!(!session_a.connected);
        assert_eq!(session_a.run_state, HubRunState::Offline);
        assert_eq!(session_a.event_count, 0);
        let session_b = sessions
            .iter()
            .find(|s| s.hub_session_id == hub_b)
            .expect("active session B present");
        assert!(session_b.connected);
        assert_eq!(session_b.run_state, HubRunState::Idle);
        assert_eq!(session_b.event_count, 1);

        let mut sse_b = open_sse_stream(server.http_addr(), &hub_b, &token).await;
        let replayed = timeout(Duration::from_secs(5), read_next_sse_envelope(&mut sse_b))
            .await
            .expect("receive replay");
        assert_eq!(replayed.seq, 1);
        assert_eq!(replayed.session_id, "sess-b");
        assert_eq!(
            replayed.event,
            HubEvent::TextDelta {
                text: "matching".to_string()
            }
        );
    }

    #[tokio::test]
    async fn hub_server_rejected_register_leaves_owning_connection_session_online() {
        let hub_key = InstallKey::generate();
        let node_key = InstallKey::generate();
        let fp = node_fingerprint(&node_key);
        let hub_a = derive_hub_session_id(&fp, "sess-a");
        let hub_b = derive_hub_session_id(&fp, "sess-b");
        let token = generate_hub_bearer_token();
        let server = HubServer::start(
            hub_key,
            config_allowing_nodes(HubHttpAuth::Bearer(token.clone()), [fp.clone()]),
        )
        .await
        .expect("start hub server");
        let http = http_client();
        let base_url = format!("http://{}", server.http_addr());

        // C1 owns session A; newer C2 owns session B (same node key).
        let mut c1 = connect_raw_node(&server, &node_key).await;
        write_frame(&mut c1, &HubFrame::Register(sample_registration("sess-a"))).await;
        wait_for_sessions(&http, &base_url, &token, |list| {
            list.len() == 1 && list[0].connected && list[0].hub_session_id == hub_a
        })
        .await;
        let mut c2 = connect_raw_node(&server, &node_key).await;
        write_frame(&mut c2, &HubFrame::Register(sample_registration("sess-b"))).await;
        wait_for_sessions(&http, &base_url, &token, |list| {
            list.len() == 2
                && list
                    .iter()
                    .any(|s| s.hub_session_id == hub_b && s.connected)
        })
        .await;

        // C1 tries to register B, which belongs to the newer C2 and is rejected.
        // Frames sent after it on C1's connection stay ordered behind it.
        write_frame(&mut c1, &HubFrame::Register(sample_registration("sess-b"))).await;
        write_frame(
            &mut c1,
            &HubFrame::Heartbeat {
                session_id: "sess-a".to_string(),
                run_state: HubRunState::Running,
                ts: unix_now_secs(),
            },
        )
        .await;
        write_frame(
            &mut c1,
            &HubFrame::Event(HubEventEnvelope {
                seq: 1,
                ts: unix_now_secs(),
                session_id: "sess-a".to_string(),
                event: HubEvent::TextDelta {
                    text: "from c1 on a".to_string(),
                },
            }),
        )
        .await;

        let sessions = wait_for_sessions(&http, &base_url, &token, |list| {
            list.iter()
                .any(|s| s.hub_session_id == hub_a && s.event_count == 1)
        })
        .await;
        let session_a = sessions
            .iter()
            .find(|s| s.hub_session_id == hub_a)
            .expect("session A present");
        assert!(
            session_a.connected,
            "rejected register for B must not mark A offline"
        );
        assert_eq!(session_a.run_state, HubRunState::Running);
        assert_eq!(session_a.event_count, 1);
        let session_b = sessions
            .iter()
            .find(|s| s.hub_session_id == hub_b)
            .expect("session B present");
        assert!(session_b.connected);
        assert_eq!(session_b.run_state, HubRunState::Idle);
        assert_eq!(session_b.event_count, 0);
    }

    #[tokio::test]
    async fn hub_server_ignores_superseded_connection_register_events_and_heartbeats() {
        let hub_key = InstallKey::generate();
        let node_key = InstallKey::generate();
        let fp = node_fingerprint(&node_key);
        let hub_id = derive_hub_session_id(&fp, "sess-takeover");
        let token = generate_hub_bearer_token();
        let server = HubServer::start(
            hub_key,
            config_allowing_nodes(HubHttpAuth::Bearer(token.clone()), [fp.clone()]),
        )
        .await
        .expect("start hub server");
        let http = http_client();
        let base_url = format!("http://{}", server.http_addr());

        // Older connection C1 registers the session.
        let mut c1 = connect_raw_node(&server, &node_key).await;
        write_frame(
            &mut c1,
            &HubFrame::Register(sample_registration("sess-takeover")),
        )
        .await;
        wait_for_sessions(&http, &base_url, &token, |list| {
            list.len() == 1 && list[0].connected && list[0].hub_session_id == hub_id
        })
        .await;

        // Newer connection C2 with the same node key and slug takes over.
        let mut c2 = connect_raw_node(&server, &node_key).await;
        write_frame(
            &mut c2,
            &HubFrame::Register(sample_registration("sess-takeover")),
        )
        .await;
        let ts = unix_now_secs();
        write_frame(
            &mut c2,
            &HubFrame::Event(HubEventEnvelope {
                seq: 1,
                ts,
                session_id: "sess-takeover".to_string(),
                event: HubEvent::TextDelta {
                    text: "replacement".to_string(),
                },
            }),
        )
        .await;
        wait_for_sessions(&http, &base_url, &token, |list| {
            list.len() == 1 && list[0].event_count == 1
        })
        .await;

        // C1's delayed Register, Heartbeat, and Event must all be ignored.
        let mut stale_reg = sample_registration("sess-takeover");
        stale_reg.session_name = "stale-name".to_string();
        stale_reg.run_state = HubRunState::WaitingAsk;
        write_frame(&mut c1, &HubFrame::Register(stale_reg)).await;
        write_frame(
            &mut c1,
            &HubFrame::Heartbeat {
                session_id: "sess-takeover".to_string(),
                run_state: HubRunState::WaitingAsk,
                ts: unix_now_secs(),
            },
        )
        .await;
        write_frame(
            &mut c1,
            &HubFrame::Event(HubEventEnvelope {
                seq: 1,
                ts: unix_now_secs(),
                session_id: "sess-takeover".to_string(),
                event: HubEvent::TextDelta {
                    text: "stale".to_string(),
                },
            }),
        )
        .await;

        // Bounded observation window: the stale frames must leave state alone.
        let deadline = tokio::time::Instant::now() + Duration::from_millis(200);
        loop {
            let list = fetch_sessions(&http, &base_url, &token).await;
            assert_eq!(list.len(), 1);
            assert_eq!(list[0].hub_session_id, hub_id);
            assert!(list[0].connected);
            assert_eq!(list[0].event_count, 1, "stale event must be dropped");
            assert_eq!(
                list[0].session_name, "demo-session",
                "stale register must be ignored"
            );
            assert_eq!(
                list[0].run_state,
                HubRunState::Idle,
                "stale heartbeat/register must be ignored"
            );
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }

        // Commands still route to C2 rather than C1.
        let prompt_http = http.clone();
        let prompt_url = format!("{base_url}/api/sessions/{hub_id}/prompt");
        let prompt_token = token.clone();
        let prompt_task = tokio::spawn(async move {
            prompt_http
                .post(prompt_url)
                .header("Authorization", format!("Bearer {prompt_token}"))
                .json(&json!({ "text": "still replacement", "steer": false }))
                .send()
                .await
                .expect("POST prompt after stale frames")
        });
        let frame = timeout(
            Duration::from_secs(2),
            c2.read_frame(Duration::from_secs(2)),
        )
        .await
        .expect("replacement still receives commands")
        .expect("read command frame");
        let HubFrame::Command(cmd) = frame else {
            panic!("expected command frame");
        };
        assert_eq!(cmd.session_id, "sess-takeover");
        assert_eq!(
            cmd.command,
            HubCommand::Prompt {
                text: "still replacement".to_string()
            }
        );
        write_frame(
            &mut c2,
            &HubFrame::CommandAck {
                request_id: cmd.request_id,
                ok: true,
                error: None,
            },
        )
        .await;
        let resp = prompt_task.await.expect("prompt task");
        assert_eq!(resp.status().as_u16(), 200);

        assert!(
            timeout(
                Duration::from_millis(100),
                c1.read_frame(Duration::from_secs(1))
            )
            .await
            .is_err(),
            "superseded connection must not receive commands"
        );
    }

    #[tokio::test]
    async fn hub_server_enforces_capabilities_and_rejects_malformed_approval_and_ask_paths() {
        let hub_key = InstallKey::generate();
        let node_key = InstallKey::generate();
        let fp = node_fingerprint(&node_key);
        let hub_id = derive_hub_session_id(&fp, "sess-caps");
        let token = generate_hub_bearer_token();
        let server = HubServer::start(
            hub_key,
            config_allowing_nodes(HubHttpAuth::Bearer(token.clone()), [fp.clone()]),
        )
        .await
        .expect("start hub server");
        let client_cfg = HubClientConfig {
            addr: server.node_addr().to_string(),
            hub_fingerprint: server.hub_fingerprint().to_string(),
            hub_public_key: server.hub_public_key_b64().to_string(),
            hub_noise_public_key: server.hub_noise_public_key_b64().to_string(),
        };
        let mut reg = sample_registration("sess-caps");
        reg.capabilities.interrupt = false;
        reg.capabilities.ask = false;
        let mut node = HubClient::start(node_key, client_cfg, reg);
        wait_until_connected(&node).await;

        let http = http_client();
        let base_url = format!("http://{}", server.http_addr());
        wait_for_sessions(&http, &base_url, &token, |list| {
            list.len() == 1 && list[0].connected && list[0].hub_session_id == hub_id
        })
        .await;

        // Cancel is rejected with 409 when interrupt capability is off; no command is sent.
        let cancel_resp = http
            .post(format!("{base_url}/api/sessions/{hub_id}/cancel"))
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await
            .expect("POST cancel");
        assert_eq!(cancel_resp.status().as_u16(), 409);
        assert!(
            timeout(Duration::from_millis(200), node.recv_command())
                .await
                .is_err(),
            "capability-rejected cancel must not reach the node"
        );

        // AskReply is rejected with 409 when ask capability is off; no command is sent.
        let ask_resp = http
            .post(format!("{base_url}/api/sessions/{hub_id}/ask/ask-req-1"))
            .header("Authorization", format!("Bearer {token}"))
            .json(&json!({ "option": 0 }))
            .send()
            .await
            .expect("POST ask");
        assert_eq!(ask_resp.status().as_u16(), 409);
        assert!(
            timeout(Duration::from_millis(200), node.recv_command())
                .await
                .is_err(),
            "capability-rejected ask reply must not reach the node"
        );

        // Both option and chat_about_it are rejected with 400 before dispatch.
        let both_resp = http
            .post(format!("{base_url}/api/sessions/{hub_id}/ask/ask-req-1"))
            .header("Authorization", format!("Bearer {token}"))
            .json(&json!({ "option": 1, "chat_about_it": true }))
            .send()
            .await
            .expect("POST ask both");
        assert_eq!(both_resp.status().as_u16(), 400);
        assert!(
            timeout(Duration::from_millis(200), node.recv_command())
                .await
                .is_err(),
            "malformed ask reply must not reach the node"
        );

        // The removed approval route is gone: unknown route returns 404.
        let approval_resp = http
            .post(format!("{base_url}/api/sessions/{hub_id}/approval/req-1"))
            .header("Authorization", format!("Bearer {token}"))
            .json(&json!({ "approved": true }))
            .send()
            .await
            .expect("POST approval");
        assert_eq!(approval_resp.status().as_u16(), 404);

        // Prompt and Steer are baseline: still delivered and acknowledged.
        let prompt_task = spawn_post_command(
            &http,
            format!("{base_url}/api/sessions/{hub_id}/prompt"),
            &token,
            Some(json!({ "text": "baseline prompt", "steer": false })),
        );
        let prompt_cmd = timeout(Duration::from_secs(5), node.recv_command())
            .await
            .expect("prompt delivered")
            .expect("command channel open");
        assert_eq!(
            prompt_cmd.command,
            HubCommand::Prompt {
                text: "baseline prompt".to_string()
            }
        );
        prompt_cmd.ack(true, None);
        assert_eq!(
            prompt_task.await.expect("prompt task").status().as_u16(),
            200
        );

        let steer_task = spawn_post_command(
            &http,
            format!("{base_url}/api/sessions/{hub_id}/prompt"),
            &token,
            Some(json!({ "text": "baseline steer", "steer": true })),
        );
        let steer_cmd = timeout(Duration::from_secs(5), node.recv_command())
            .await
            .expect("steer delivered")
            .expect("command channel open");
        assert_eq!(
            steer_cmd.command,
            HubCommand::Steer {
                text: "baseline steer".to_string()
            }
        );
        steer_cmd.ack(true, None);
        assert_eq!(steer_task.await.expect("steer task").status().as_u16(), 200);
    }

    #[tokio::test]
    async fn hub_http_command_failure_ack_returns_conflict_with_error_json() {
        let hub_key = InstallKey::generate();
        let node_key = InstallKey::generate();
        let fp = node_fingerprint(&node_key);
        let hub_id = derive_hub_session_id(&fp, "sess-reject");
        let token = generate_hub_bearer_token();
        let server = HubServer::start(
            hub_key,
            config_allowing_nodes(HubHttpAuth::Bearer(token.clone()), [fp.clone()]),
        )
        .await
        .expect("start hub server");
        let client_cfg = HubClientConfig {
            addr: server.node_addr().to_string(),
            hub_fingerprint: server.hub_fingerprint().to_string(),
            hub_public_key: server.hub_public_key_b64().to_string(),
            hub_noise_public_key: server.hub_noise_public_key_b64().to_string(),
        };
        let mut node = HubClient::start(node_key, client_cfg, sample_registration("sess-reject"));
        wait_until_connected(&node).await;

        let http = http_client();
        let base_url = format!("http://{}", server.http_addr());
        wait_for_sessions(&http, &base_url, &token, |list| {
            list.len() == 1 && list[0].connected && list[0].hub_session_id == hub_id
        })
        .await;

        let prompt_task = spawn_post_command(
            &http,
            format!("{base_url}/api/sessions/{hub_id}/prompt"),
            &token,
            Some(json!({ "text": "will fail", "steer": false })),
        );
        let cmd = timeout(Duration::from_secs(5), node.recv_command())
            .await
            .expect("prompt delivered")
            .expect("command channel open");
        cmd.ack(false, Some("rejected by test".to_string()));
        let resp = prompt_task.await.expect("prompt task");
        assert_eq!(resp.status().as_u16(), 409);
        let body: Value = resp.json().await.expect("error json");
        assert_eq!(body["error"], "rejected by test");
    }
}
