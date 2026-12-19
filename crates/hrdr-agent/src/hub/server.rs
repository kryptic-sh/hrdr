//! Central remote-control hub server (`hrdr hub`): Noise IK node listener,
//! multi-machine session registry with bounded replay ring buffers, and
//! HTTP/1.1 + SSE client API.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rand::RngExt as _;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, broadcast, mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::{interval, timeout};

use super::client::HUB_IO_DEADLINE;
use super::protocol::{
    HUB_EVENT_MAX_BYTES, HubCapabilities, HubCommand, HubEvent, HubEventEnvelope, HubEventUpload,
    HubFrame, HubRunState, HubSessionRegistration, HubStreamControl, HubStreamCursor,
    SignedHubCommand, bound_hub_event, generate_hub_epoch, noise_accept_node, read_hub_frame,
    validate_hub_event_upload, validate_hub_registration, write_hub_frame,
};
use crate::messaging::identity::{InstallKey, NoiseKeypair, fingerprint_from_bytes, unix_now_secs};
use crate::messaging::peers::{PeerConfig, decode_noise_public_key};

/// Default TCP address for inbound Noise IK node connections.
pub const DEFAULT_HUB_LISTEN_ADDR: &str = "127.0.0.1:45850";

/// Default TCP address for the hub HTTP/1.1 + SSE client API.
pub const DEFAULT_HUB_HTTP_LISTEN_ADDR: &str = "127.0.0.1:45851";

/// Default maximum number of recent [`HubEventEnvelope`]s retained per session
/// for SSE catch-up replay.
pub const DEFAULT_HUB_REPLAY_CAPACITY: usize = 500;

/// Default maximum serialized bytes retained per session for SSE catch-up
/// replay (evicting oldest events first on either cap).
pub const DEFAULT_HUB_REPLAY_MAX_BYTES: usize = 8 * 1024 * 1024;

/// Default maximum number of simultaneously connected sessions held by the hub.
pub const DEFAULT_HUB_MAX_CONNECTED_SESSIONS: usize = 256;

/// Maximum number of in-flight HTTP command acknowledgements awaiting a node.
pub const HUB_MAX_PENDING_ACKS: usize = 256;

/// Capacity of a node connection's outbound command channel.
pub const HUB_NODE_COMMAND_QUEUE_CAPACITY: usize = 32;

/// Maximum number of disconnected (`offline`) sessions retained in the registry
/// before evicting the oldest offline entry.
pub const HUB_MAX_OFFLINE_SESSIONS: usize = 128;

/// Capacity of each session's live [`broadcast`] channel for SSE subscribers.
pub const HUB_BROADCAST_CAPACITY: usize = 256;

/// Interval between SSE keepalive comments (`: keepalive\n\n`).
pub const HUB_SSE_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);

/// Maximum time an HTTP command endpoint waits for a node's `CommandAck`.
pub const HUB_COMMAND_ACK_TIMEOUT: Duration = Duration::from_secs(10);

/// Default maximum silence between node frames before the hub marks the node
/// offline and fails its pending command acknowledgements.
pub const DEFAULT_HUB_NODE_IDLE_TIMEOUT: Duration = Duration::from_secs(45);

/// Default maximum time hub shutdown waits for active connections to finish.
pub const DEFAULT_HUB_SHUTDOWN_GRACE: Duration = Duration::from_secs(10);

/// Maximum characters of a sanitized HTTP request path kept in access logs.
const HUB_ACCESS_LOG_PATH_MAX_CHARS: usize = 256;

/// Maximum HTTP request header block size in bytes.
const HUB_HTTP_HEADER_MAX_BYTES: usize = 16 * 1024;

/// Maximum HTTP request body size in bytes.
const HUB_HTTP_BODY_MAX_BYTES: usize = 1024 * 1024;

/// Maximum time to wait for an HTTP client to finish sending request headers or body.
const HUB_HTTP_READ_TIMEOUT: Duration = Duration::from_secs(10);

/// Maximum time allowed for a connecting node to finish the Noise IK handshake.
const HUB_NODE_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Maximum time a single SSE write/flush may block before the stream is closed.
const HUB_SSE_WRITE_TIMEOUT: Duration = Duration::from_secs(10);

/// Maximum number of producer epochs tracked per session for gap detection.
const HUB_PRODUCER_EPOCH_MAX: usize = 8;

/// Maximum accepted length of the `Last-Event-ID` request header in bytes.
const HUB_LAST_EVENT_ID_MAX_BYTES: usize = 128;

/// Embedded single-file Web / Mobile PWA shell served at `GET /` and `GET /index.html`.
const HUB_PWA_HTML: &str = include_str!("pwa.html");

/// Embedded PWA web app manifest served at `GET /manifest.webmanifest`.
const HUB_WEBMANIFEST_JSON: &str = include_str!("manifest.webmanifest");

/// Embedded 192x192 PWA maskable icon served at `GET /icon-192.png`.
const HUB_ICON_192_PNG: &[u8] = include_bytes!("icons/icon-192.png");

/// Embedded 512x512 PWA maskable icon served at `GET /icon-512.png`.
const HUB_ICON_512_PNG: &[u8] = include_bytes!("icons/icon-512.png");

/// Embedded static-shell service worker served at `GET /sw.js`.
const HUB_SW_JS: &str = include_str!("sw.js");

/// Strict Content-Security-Policy for the embedded PWA (zero external origins).
const HUB_PWA_CSP: &str = "default-src 'self'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; connect-src 'self'; img-src 'self'; manifest-src 'self'; worker-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'";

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

impl HubHttpAuth {
    fn mode_name(&self) -> &'static str {
        match self {
            HubHttpAuth::Bearer(_) => "bearer",
            HubHttpAuth::Tailscale { .. } | HubHttpAuth::TailscaleAnyUser => "tailscale",
        }
    }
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
    /// Per-frame read idle timeout for node Noise connections. Heartbeats and
    /// any other node frame reset the deadline; exceeding it marks the session
    /// offline and fails pending command acknowledgements. Must be greater than
    /// zero.
    pub node_idle_timeout: Duration,
    /// Maximum number of simultaneously connected sessions. New or reconnecting
    /// sessions beyond this cap are rejected (connected records are never
    /// evicted to admit one). Must be greater than zero.
    pub max_connected_sessions: usize,
    /// Maximum number of recent events retained per session for SSE replay.
    /// Must be greater than zero.
    pub replay_capacity: usize,
    /// Maximum serialized bytes retained per session for SSE replay. Must be at
    /// least `HUB_EVENT_MAX_BYTES`.
    pub replay_max_bytes: usize,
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
            node_idle_timeout: DEFAULT_HUB_NODE_IDLE_TIMEOUT,
            max_connected_sessions: DEFAULT_HUB_MAX_CONNECTED_SESSIONS,
            replay_capacity: DEFAULT_HUB_REPLAY_CAPACITY,
            replay_max_bytes: DEFAULT_HUB_REPLAY_MAX_BYTES,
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

#[derive(Debug, Clone)]
struct ProducerCursor {
    epoch: String,
    max_seq: u64,
}

/// One hub event serialized once and shared by replay and SSE subscribers.
struct StoredHubEvent {
    envelope: HubEventEnvelope,
    /// Cached JSON serialization of `envelope` (one copy for every subscriber).
    json: String,
    bytes: usize,
}

/// Snapshot of hub server counters exposed by [`HubServerHandle::metrics`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HubServerMetrics {
    pub events_accepted: u64,
    pub events_duplicate: u64,
    pub events_truncated: u64,
    pub events_missing_from_producer: u64,
    pub replay_evicted: u64,
    pub sse_gap_notices: u64,
    pub sse_reset_notices: u64,
    pub node_idle_timeouts: u64,
    pub registrations_rejected: u64,
    pub command_queue_rejections: u64,
    pub pending_ack_rejections: u64,
}

#[derive(Debug, Default)]
struct HubServerMetricCounters {
    events_accepted: AtomicU64,
    events_duplicate: AtomicU64,
    events_truncated: AtomicU64,
    events_missing_from_producer: AtomicU64,
    replay_evicted: AtomicU64,
    sse_gap_notices: AtomicU64,
    sse_reset_notices: AtomicU64,
    node_idle_timeouts: AtomicU64,
    registrations_rejected: AtomicU64,
    command_queue_rejections: AtomicU64,
    pending_ack_rejections: AtomicU64,
}

impl HubServerMetricCounters {
    fn snapshot(&self) -> HubServerMetrics {
        HubServerMetrics {
            events_accepted: self.events_accepted.load(Ordering::Relaxed),
            events_duplicate: self.events_duplicate.load(Ordering::Relaxed),
            events_truncated: self.events_truncated.load(Ordering::Relaxed),
            events_missing_from_producer: self.events_missing_from_producer.load(Ordering::Relaxed),
            replay_evicted: self.replay_evicted.load(Ordering::Relaxed),
            sse_gap_notices: self.sse_gap_notices.load(Ordering::Relaxed),
            sse_reset_notices: self.sse_reset_notices.load(Ordering::Relaxed),
            node_idle_timeouts: self.node_idle_timeouts.load(Ordering::Relaxed),
            registrations_rejected: self.registrations_rejected.load(Ordering::Relaxed),
            command_queue_rejections: self.command_queue_rejections.load(Ordering::Relaxed),
            pending_ack_rejections: self.pending_ack_rejections.load(Ordering::Relaxed),
        }
    }
}

#[derive(Debug)]
enum RegisterSessionError {
    /// An older connection tried to reclaim a record it no longer owns.
    Superseded,
    /// Invalid metadata or the connected-session cap was reached.
    Rejected(String),
    /// The connection writer is gone, so acceptance could not be enqueued.
    WriterClosed,
}

struct HubSessionRecord {
    hub_session_id: String,
    node_fingerprint: String,
    registration: HubSessionRegistration,
    connected: bool,
    last_seen_ts: u64,
    connection_id: u64,
    stream_epoch: String,
    next_seq: u64,
    producer_cursors: VecDeque<ProducerCursor>,
    replay: VecDeque<Arc<StoredHubEvent>>,
    replay_bytes: usize,
    replay_capacity: usize,
    replay_max_bytes: usize,
    events_tx: broadcast::Sender<Arc<StoredHubEvent>>,
    command_tx: Option<mpsc::Sender<SignedHubCommand>>,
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

    fn push_event(
        &mut self,
        event: HubEvent,
        truncated: bool,
        ts: u64,
        metrics: &HubServerMetricCounters,
    ) -> bool {
        let seq = self.next_seq;
        let envelope = HubEventEnvelope {
            seq,
            stream_epoch: self.stream_epoch.clone(),
            ts,
            session_id: self.registration.session_id.clone(),
            event,
            truncated,
        };
        let Ok(json) = serde_json::to_string(&envelope) else {
            return false;
        };
        let bytes = json.len();
        if self.replay_capacity == 0 || bytes > self.replay_max_bytes {
            return false;
        }
        while self.replay.len() >= self.replay_capacity
            || self.replay_bytes.saturating_add(bytes) > self.replay_max_bytes
        {
            let Some(evicted) = self.replay.pop_front() else {
                break;
            };
            self.replay_bytes = self.replay_bytes.saturating_sub(evicted.bytes);
            metrics.replay_evicted.fetch_add(1, Ordering::Relaxed);
        }
        let stored = Arc::new(StoredHubEvent {
            envelope,
            json,
            bytes,
        });
        self.next_seq = self.next_seq.saturating_add(1);
        self.replay.push_back(Arc::clone(&stored));
        self.replay_bytes = self.replay_bytes.saturating_add(bytes);
        let _ = self.events_tx.send(stored);
        true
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
    node_idle_timeout: Duration,
    max_connected_sessions: usize,
    replay_capacity: usize,
    replay_max_bytes: usize,
    metrics: HubServerMetricCounters,
    active_connections: AtomicUsize,
    connections_drained: Notify,
    sessions: Mutex<HashMap<String, HubSessionRecord>>,
    pending_acks: Mutex<HashMap<String, PendingAck>>,
    next_connection_id: AtomicU64,
}

struct ConnectionGuard {
    state: Arc<HubServerState>,
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        if self.state.active_connections.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.state.connections_drained.notify_waiters();
        }
    }
}

impl HubServerState {
    fn begin_connection(self: &Arc<Self>) -> ConnectionGuard {
        self.active_connections.fetch_add(1, Ordering::AcqRel);
        ConnectionGuard {
            state: Arc::clone(self),
        }
    }

    async fn wait_for_connections(&self) {
        loop {
            if self.active_connections.load(Ordering::Acquire) == 0 {
                return;
            }
            let notified = self.connections_drained.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.active_connections.load(Ordering::Acquire) == 0 {
                return;
            }
            notified.await;
        }
    }

    fn snapshot_metrics(&self) -> HubServerMetrics {
        self.metrics.snapshot()
    }

    #[cfg(test)]
    fn register_session(
        &self,
        reg: HubSessionRegistration,
        node_fingerprint: &str,
        connection_id: u64,
        command_tx: mpsc::Sender<SignedHubCommand>,
    ) -> Result<String, RegisterSessionError> {
        self.register_session_with_acceptance(
            reg,
            node_fingerprint,
            connection_id,
            command_tx,
            None,
        )
    }

    fn register_session_with_acceptance(
        &self,
        reg: HubSessionRegistration,
        node_fingerprint: &str,
        connection_id: u64,
        command_tx: mpsc::Sender<SignedHubCommand>,
        accept_tx: Option<&mpsc::Sender<NodeWriterControl>>,
    ) -> Result<String, RegisterSessionError> {
        if let Err(err) = validate_hub_registration(&reg) {
            self.metrics
                .registrations_rejected
                .fetch_add(1, Ordering::Relaxed);
            return Err(RegisterSessionError::Rejected(format!(
                "invalid registration: {err}"
            )));
        }
        let now = unix_now_secs();
        let hub_session_id = derive_hub_session_id(node_fingerprint, &reg.session_id);
        let mut sessions = self.sessions.lock().unwrap();
        evict_excess_offline_sessions(&mut sessions);
        match sessions.get(&hub_session_id) {
            Some(existing) => {
                if connection_id < existing.connection_id {
                    return Err(RegisterSessionError::Superseded);
                }
                if !existing.connected {
                    let other_connected = sessions
                        .values()
                        .filter(|record| {
                            record.connected && record.hub_session_id != hub_session_id
                        })
                        .count();
                    if other_connected >= self.max_connected_sessions {
                        self.metrics
                            .registrations_rejected
                            .fetch_add(1, Ordering::Relaxed);
                        return Err(RegisterSessionError::Rejected(session_cap_reason(
                            self.max_connected_sessions,
                        )));
                    }
                }
                let existing = sessions
                    .get_mut(&hub_session_id)
                    .expect("record checked above");
                if let Some(control_tx) = accept_tx
                    && control_tx
                        .try_send(NodeWriterControl::Send(HubFrame::RegisterAccepted))
                        .is_err()
                {
                    return Err(RegisterSessionError::WriterClosed);
                }
                existing.registration = reg;
                existing.node_fingerprint = node_fingerprint.to_string();
                existing.connected = true;
                existing.last_seen_ts = now;
                existing.connection_id = connection_id;
                existing.command_tx = Some(command_tx);
            }
            None => {
                let connected = sessions.values().filter(|record| record.connected).count();
                if connected >= self.max_connected_sessions {
                    self.metrics
                        .registrations_rejected
                        .fetch_add(1, Ordering::Relaxed);
                    return Err(RegisterSessionError::Rejected(session_cap_reason(
                        self.max_connected_sessions,
                    )));
                }
                if let Some(control_tx) = accept_tx
                    && control_tx
                        .try_send(NodeWriterControl::Send(HubFrame::RegisterAccepted))
                        .is_err()
                {
                    return Err(RegisterSessionError::WriterClosed);
                }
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
                        stream_epoch: generate_hub_epoch(),
                        next_seq: 1,
                        producer_cursors: VecDeque::with_capacity(HUB_PRODUCER_EPOCH_MAX),
                        replay: VecDeque::new(),
                        replay_bytes: 0,
                        replay_capacity: self.replay_capacity,
                        replay_max_bytes: self.replay_max_bytes,
                        events_tx,
                        command_tx: Some(command_tx),
                    },
                );
            }
        }
        Ok(hub_session_id)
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

    fn record_event(&self, upload: HubEventUpload, hub_session_id: &str, connection_id: u64) {
        if validate_hub_event_upload(&upload).is_err() {
            return;
        }
        let mut sessions = self.sessions.lock().unwrap();
        let Some(record) = sessions.get_mut(hub_session_id) else {
            return;
        };
        if record.connection_id != connection_id
            || record.registration.session_id != upload.session_id
        {
            return;
        }
        record.last_seen_ts = unix_now_secs();

        let HubEventUpload {
            seq,
            ts,
            session_id: _,
            producer_epoch,
            event,
            truncated,
        } = upload;

        let missing = match record
            .producer_cursors
            .iter_mut()
            .find(|cursor| cursor.epoch == producer_epoch)
        {
            Some(cursor) => {
                if seq <= cursor.max_seq {
                    // Replayed upload from a reconnected node whose event the
                    // hub already recorded.
                    self.metrics
                        .events_duplicate
                        .fetch_add(1, Ordering::Relaxed);
                    return;
                }
                let missing = seq - cursor.max_seq - 1;
                cursor.max_seq = seq;
                missing
            }
            None => {
                let missing = seq.saturating_sub(1);
                if record.producer_cursors.len() >= HUB_PRODUCER_EPOCH_MAX {
                    record.producer_cursors.pop_front();
                }
                record.producer_cursors.push_back(ProducerCursor {
                    epoch: producer_epoch,
                    max_seq: seq,
                });
                missing
            }
        };

        if missing > 0 {
            self.metrics
                .events_missing_from_producer
                .fetch_add(missing, Ordering::Relaxed);
            let notice = format!("{missing} event(s) did not reach the hub");
            let _ = record.push_event(
                HubEvent::Notice { message: notice },
                false,
                unix_now_secs(),
                &self.metrics,
            );
        }

        let (event, event_truncated) = bound_hub_event(event);
        let truncated = truncated || event_truncated;
        let updated_run_state = match &event {
            HubEvent::StatusUpdate { run_state, .. } => Some(*run_state),
            _ => None,
        };
        if record.push_event(event, truncated, ts, &self.metrics) {
            if let Some(run_state) = updated_run_state {
                record.registration.run_state = run_state;
            }
            if truncated {
                self.metrics
                    .events_truncated
                    .fetch_add(1, Ordering::Relaxed);
            }
            self.metrics.events_accepted.fetch_add(1, Ordering::Relaxed);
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
        let mut transitioned = false;
        {
            let mut sessions = self.sessions.lock().unwrap();
            if let Some(record) = sessions.get_mut(hub_session_id)
                && record.connection_id == connection_id
            {
                transitioned = record.connected;
                record.connected = false;
                record.registration.run_state = HubRunState::Offline;
                record.command_tx = None;
                record.last_seen_ts = unix_now_secs();
            }
            evict_excess_offline_sessions(&mut sessions);
        }
        if transitioned {
            tracing::info!(
                hub_session_id = %hub_session_id,
                connection_id,
                "hub session transitioned offline"
            );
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

fn session_cap_reason(max_connected_sessions: usize) -> String {
    format!("hub connected session cap reached (max {max_connected_sessions})")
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

/// Resolves when hub shutdown is signaled (or the shutdown channel closes).
async fn wait_for_shutdown(shutdown_rx: &mut watch::Receiver<bool>) {
    loop {
        if *shutdown_rx.borrow() {
            return;
        }
        if shutdown_rx.changed().await.is_err() {
            return;
        }
    }
}

struct HttpAccessLog {
    peer: Option<SocketAddr>,
    method: String,
    path: String,
    status: Option<u16>,
    started: Instant,
}

impl HttpAccessLog {
    fn new(peer: Option<SocketAddr>) -> Self {
        Self {
            peer,
            method: "-".to_string(),
            path: "-".to_string(),
            status: None,
            started: Instant::now(),
        }
    }

    fn set_request_line(&mut self, method: &str, path: &str) {
        self.method = sanitize_access_log_field(method, HUB_ACCESS_LOG_PATH_MAX_CHARS);
        self.path = sanitize_access_log_field(path, HUB_ACCESS_LOG_PATH_MAX_CHARS);
    }

    fn set_status(&mut self, status: u16) {
        self.status = Some(status);
    }

    fn warn_early_failure(&self) {
        match self.status {
            Some(status) => tracing::warn!(
                peer = ?self.peer,
                status,
                "hub http request failed before request line"
            ),
            None => tracing::warn!(
                peer = ?self.peer,
                "hub http request failed before request line with no response"
            ),
        }
    }
}

impl Drop for HttpAccessLog {
    fn drop(&mut self) {
        if let Some(status) = self.status {
            tracing::info!(
                peer = ?self.peer,
                method = %self.method,
                path = %self.path,
                status,
                duration_ms = self.started.elapsed().as_millis() as u64,
                "hub http request"
            );
        }
    }
}

fn sanitize_access_log_field(raw: &str, max_chars: usize) -> String {
    raw.chars()
        .map(|ch| if ch.is_control() { '?' } else { ch })
        .take(max_chars)
        .collect()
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
        if config.node_idle_timeout.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "hub node_idle_timeout must be greater than zero",
            ));
        }
        if config.max_connected_sessions == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "hub max_connected_sessions must be greater than zero",
            ));
        }
        if config.replay_capacity == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "hub replay_capacity must be greater than zero",
            ));
        }
        if config.replay_max_bytes < HUB_EVENT_MAX_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("hub replay_max_bytes must be at least {HUB_EVENT_MAX_BYTES}"),
            ));
        }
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
            node_idle_timeout: config.node_idle_timeout,
            max_connected_sessions: config.max_connected_sessions,
            replay_capacity: config.replay_capacity,
            replay_max_bytes: config.replay_max_bytes,
            metrics: HubServerMetricCounters::default(),
            active_connections: AtomicUsize::new(0),
            connections_drained: Notify::new(),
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
            state,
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
    state: Arc<HubServerState>,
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

    /// Snapshot of hub server counters (replay, registration, SSE controls,
    /// idle timeouts, and command queue/pending-ack rejections).
    pub fn metrics(&self) -> HubServerMetrics {
        self.state.snapshot_metrics()
    }

    /// Stop accepting new connections, signal active connections to close, and
    /// wait up to `grace` for them to finish before returning.
    pub async fn shutdown(mut self, grace: Duration) {
        let _ = self.shutdown_tx.send(true);
        let node_accept_task = self._node_accept_task.0.take();
        let http_accept_task = self._http_accept_task.0.take();
        if let Some(task) = node_accept_task {
            let _ = task.await;
        }
        if let Some(task) = http_accept_task {
            let _ = task.await;
        }
        if timeout(grace, self.state.wait_for_connections())
            .await
            .is_err()
        {
            let remaining_connections = self.state.active_connections.load(Ordering::Acquire);
            tracing::warn!(
                remaining_connections,
                "hub shutdown grace period elapsed with connections still active"
            );
        }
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
            biased;
            _ = wait_for_shutdown(&mut shutdown_rx) => break,
            accepted = listener.accept() => {
                let (stream, _peer) = match accepted {
                    Ok(conn) => conn,
                    Err(err) => {
                        tracing::warn!(listener = "node", error = %err, "hub listener accept failed");
                        continue;
                    }
                };
                let _ = stream.set_nodelay(true);
                let conn_state = Arc::clone(&state);
                let conn_shutdown = shutdown_rx.clone();
                let guard = state.begin_connection();
                tokio::spawn(async move {
                    let _guard = guard;
                    handle_node_connection(stream, conn_state, conn_shutdown).await;
                });
            }
        }
    }
}

enum NodeWriterControl {
    Send(HubFrame),
    RejectAndClose {
        reason: String,
        done: oneshot::Sender<()>,
    },
}

/// Duration of silence while draining a rejected node link before closing it.
const HUB_NODE_REJECT_DRAIN_IDLE_TIMEOUT: Duration = Duration::from_millis(100);

/// Maximum time spent draining incoming frames from a rejected node link so
/// the rejection frame is not lost to a TCP reset from unread peer data.
const HUB_NODE_REJECT_DRAIN_MAX_DURATION: Duration = Duration::from_secs(1);

async fn handle_node_connection(
    stream: TcpStream,
    state: Arc<HubServerState>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let peer = stream.peer_addr().ok();
    let allowed = &state.allowed_node_fingerprints;
    let handshake_result = {
        let handshake = noise_accept_node(
            stream,
            &state.hub_noise_keypair,
            |remote_pk| allowed.contains(&fingerprint_from_bytes(remote_pk)),
            HUB_NODE_HANDSHAKE_TIMEOUT,
        );
        tokio::pin!(handshake);
        tokio::select! {
            biased;
            _ = wait_for_shutdown(&mut shutdown_rx) => return,
            result = &mut handshake => result,
        }
    };
    let Ok((noise_stream, remote_static)) = handshake_result else {
        tracing::warn!(peer = ?peer, "hub node noise handshake failed");
        return;
    };

    let node_fingerprint = fingerprint_from_bytes(&remote_static);
    let connection_id = state.next_connection_id.fetch_add(1, Ordering::Relaxed);
    tracing::info!(
        connection_id,
        node_fingerprint = %node_fingerprint,
        peer = ?peer,
        "hub node connected"
    );
    let idle_timeout = state.node_idle_timeout;
    let (mut reader, mut writer) = noise_stream.into_split();
    let (cmd_tx, mut cmd_rx) = mpsc::channel::<SignedHubCommand>(HUB_NODE_COMMAND_QUEUE_CAPACITY);
    let (control_tx, mut control_rx) = mpsc::channel::<NodeWriterControl>(4);

    // Dedicated writer task so outbound commands, registration acceptance, and
    // rejections never cancel in-flight reads. A write failure signals the read
    // loop so a dead link breaks promptly instead of waiting for the idle
    // timeout.
    let (writer_failed_tx, mut writer_failed_rx) = oneshot::channel::<()>();
    let mut writer_shutdown = shutdown_rx.clone();
    let writer_guard = AbortTaskOnDrop(Some(tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                _ = wait_for_shutdown(&mut writer_shutdown) => break,
                maybe_control = control_rx.recv() => match maybe_control {
                    Some(NodeWriterControl::Send(frame)) => {
                        if write_hub_frame(&mut writer, &frame, HUB_IO_DEADLINE)
                            .await
                            .is_err()
                        {
                            let _ = writer_failed_tx.send(());
                            break;
                        }
                    }
                    Some(NodeWriterControl::RejectAndClose { reason, done }) => {
                        let _ = write_hub_frame(
                            &mut writer,
                            &HubFrame::RegisterRejected { reason },
                            HUB_IO_DEADLINE,
                        )
                        .await;
                        let _ = done.send(());
                        break;
                    }
                    None => break,
                },
                maybe_cmd = cmd_rx.recv() => {
                    let Some(cmd) = maybe_cmd else {
                        break;
                    };
                    if write_hub_frame(&mut writer, &HubFrame::Command(cmd), HUB_IO_DEADLINE)
                        .await
                        .is_err()
                    {
                        let _ = writer_failed_tx.send(());
                        break;
                    }
                }
            }
        }
    })));

    let mut active_session: Option<(String, String)> = None; // (hub_session_id, local_session_id)
    let mut registration_accepted = false;

    loop {
        let frame = tokio::select! {
            biased;
            _ = wait_for_shutdown(&mut shutdown_rx) => break,
            _ = &mut writer_failed_rx => break,
            res = read_hub_frame(&mut reader, idle_timeout) => match res {
                Ok(frame) => frame,
                Err(err) => {
                    if err.kind() == io::ErrorKind::TimedOut {
                        state
                            .metrics
                            .node_idle_timeouts
                            .fetch_add(1, Ordering::Relaxed);
                        tracing::warn!(
                            connection_id,
                            hub_session_id = %active_session_trace_id(&active_session),
                            "hub node connection idle timeout"
                        );
                    }
                    break;
                }
            },
        };

        match frame {
            HubFrame::Register(reg) => {
                let local_session_id = reg.session_id.clone();
                let accept_tx = (!registration_accepted).then_some(&control_tx);
                match state.register_session_with_acceptance(
                    reg,
                    &node_fingerprint,
                    connection_id,
                    cmd_tx.clone(),
                    accept_tx,
                ) {
                    Ok(registered_hub_id) => {
                        registration_accepted = true;
                        tracing::info!(
                            connection_id,
                            hub_session_id = %registered_hub_id,
                            local_session_id = %local_session_id,
                            "hub node registration accepted"
                        );
                        if let Some((prev_hub_id, _)) = active_session.as_ref()
                            && prev_hub_id != &registered_hub_id
                        {
                            state.mark_connection_offline(prev_hub_id, connection_id);
                        }
                        active_session = Some((registered_hub_id, local_session_id));
                    }
                    Err(RegisterSessionError::Superseded) => {
                        // An older connection must not reclaim a record owned by
                        // a newer connection; ignore without disturbing the link.
                    }
                    Err(RegisterSessionError::Rejected(reason)) => {
                        tracing::warn!(
                            connection_id,
                            reason = %reason,
                            "hub node registration rejected"
                        );
                        reject_node_registration(&control_tx, reason).await;
                        drain_node_after_rejection(&mut reader).await;
                        break;
                    }
                    Err(RegisterSessionError::WriterClosed) => break,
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
            HubFrame::Event(upload) => {
                if let Some((hub_session_id, local_session_id)) = active_session.as_ref()
                    && local_session_id == &upload.session_id
                {
                    state.record_event(upload, hub_session_id, connection_id);
                }
            }
            HubFrame::CommandAck {
                request_id,
                ok,
                error,
            } => {
                state.resolve_ack(request_id, ok, error, connection_id);
            }
            HubFrame::Command(_)
            | HubFrame::RegisterAccepted
            | HubFrame::RegisterRejected { .. } => {
                // Nodes do not issue hub control frames; ignore defensively.
            }
        }
    }

    drop(writer_guard);
    if let Some((hub_session_id, _)) = active_session.as_ref() {
        state.mark_connection_offline(hub_session_id, connection_id);
    }
    tracing::info!(
        connection_id,
        node_fingerprint = %node_fingerprint,
        hub_session_id = %active_session_trace_id(&active_session),
        "hub node connection closed"
    );
}

fn active_session_trace_id(active_session: &Option<(String, String)>) -> &str {
    active_session
        .as_ref()
        .map_or("-", |(hub_session_id, _)| hub_session_id.as_str())
}

/// Send a registration rejection frame through the connection writer task and
/// wait for it to be written before the read loop closes the link.
async fn reject_node_registration(control_tx: &mpsc::Sender<NodeWriterControl>, reason: String) {
    let (done_tx, done_rx) = oneshot::channel();
    if control_tx
        .send(NodeWriterControl::RejectAndClose {
            reason,
            done: done_tx,
        })
        .await
        .is_ok()
    {
        let _ = timeout(HUB_IO_DEADLINE, done_rx).await;
    }
}

/// Drain incoming frames from a rejected node before closing its read half so
/// unread peer data cannot turn the close into a TCP reset that discards the
/// already-written `RegisterRejected` frame.
async fn drain_node_after_rejection(reader: &mut super::protocol::HubNoiseReader) {
    let deadline = tokio::time::Instant::now() + HUB_NODE_REJECT_DRAIN_MAX_DURATION;
    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            break;
        }
        let wait = (deadline - now).min(HUB_NODE_REJECT_DRAIN_IDLE_TIMEOUT);
        match timeout(wait, read_hub_frame(reader, HUB_IO_DEADLINE)).await {
            Ok(Ok(_)) => {}
            Ok(Err(_)) | Err(_) => break,
        }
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
            biased;
            _ = wait_for_shutdown(&mut shutdown_rx) => break,
            accepted = listener.accept() => {
                let (stream, _peer) = match accepted {
                    Ok(conn) => conn,
                    Err(err) => {
                        tracing::warn!(listener = "http", error = %err, "hub listener accept failed");
                        continue;
                    }
                };
                let _ = stream.set_nodelay(true);
                let conn_state = Arc::clone(&state);
                let conn_shutdown = shutdown_rx.clone();
                let guard = state.begin_connection();
                tokio::spawn(async move {
                    let _guard = guard;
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
    Auth,
    PwaIndex,
    PwaManifest,
    PwaIcon192,
    PwaIcon512,
    ServiceWorker,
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
    if path == "/icon-192.png" {
        return Ok(Some(Route::PwaIcon192));
    }
    if path == "/icon-512.png" {
        return Ok(Some(Route::PwaIcon512));
    }
    if path == "/sw.js" {
        return Ok(Some(Route::ServiceWorker));
    }
    if path == "/api/auth" {
        return Ok(Some(Route::Auth));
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
    mut shutdown_rx: watch::Receiver<bool>,
) -> io::Result<()> {
    let mut access = HttpAccessLog::new(stream.peer_addr().ok());
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 4096];

    let header_end = tokio::select! {
        biased;
        _ = wait_for_shutdown(&mut shutdown_rx) => return Ok(()),
        read = timeout(HUB_HTTP_READ_TIMEOUT, async {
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
        }) => match read {
            Ok(Ok(Some(pos))) => pos,
            Ok(Ok(None)) => {
                send_json_error(&mut stream, &mut access,431,
                    "Request Header Fields Too Large",
                    "request headers exceed size limit",
                )
                .await?;
                access.warn_early_failure();
                return Ok(());
            }
            Ok(Err(_)) | Err(_) => {
                access.warn_early_failure();
                return Ok(());
            }
        },
    };

    let Ok(header_text) = std::str::from_utf8(&buf[..header_end]) else {
        send_json_error(
            &mut stream,
            &mut access,
            400,
            "Bad Request",
            "invalid utf-8 headers",
        )
        .await?;
        access.warn_early_failure();
        return Ok(());
    };

    let mut lines = header_text.split("\r\n");
    let Some(request_line) = lines.next() else {
        send_json_error(
            &mut stream,
            &mut access,
            400,
            "Bad Request",
            "missing request line",
        )
        .await?;
        access.warn_early_failure();
        return Ok(());
    };
    let mut req_parts = request_line.split_whitespace();
    let (Some(method), Some(raw_target), Some(_version)) =
        (req_parts.next(), req_parts.next(), req_parts.next())
    else {
        send_json_error(
            &mut stream,
            &mut access,
            400,
            "Bad Request",
            "malformed request line",
        )
        .await?;
        access.warn_early_failure();
        return Ok(());
    };

    let (path, query) = match raw_target.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (raw_target, None),
    };
    access.set_request_line(method, path);

    let mut authorization: Option<&str> = None;
    let mut tailscale_user_login: Option<&str> = None;
    let mut last_event_id: Option<&str> = None;
    let mut content_length: Option<usize> = None;
    let mut has_transfer_encoding = false;
    for line in lines {
        if line.starts_with(' ') || line.starts_with('\t') {
            send_json_error(
                &mut stream,
                &mut access,
                400,
                "Bad Request",
                "obs-fold header continuation is not supported",
            )
            .await?;
            return Ok(());
        }
        let Some((name, raw_value)) = line.split_once(':') else {
            send_json_error(
                &mut stream,
                &mut access,
                400,
                "Bad Request",
                "malformed header line",
            )
            .await?;
            return Ok(());
        };
        if name.is_empty() || !name.bytes().all(is_http_token_byte) {
            send_json_error(
                &mut stream,
                &mut access,
                400,
                "Bad Request",
                "invalid header name",
            )
            .await?;
            return Ok(());
        }
        let value = raw_value.trim();
        if name.eq_ignore_ascii_case("authorization") {
            if authorization.is_some() {
                send_json_error(
                    &mut stream,
                    &mut access,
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
                    &mut access,
                    400,
                    "Bad Request",
                    "duplicate Tailscale-User-Login header",
                )
                .await?;
                return Ok(());
            }
            tailscale_user_login = Some(value);
        } else if name.eq_ignore_ascii_case("last-event-id") {
            if last_event_id.is_some() {
                send_json_error(
                    &mut stream,
                    &mut access,
                    400,
                    "Bad Request",
                    "duplicate Last-Event-ID header",
                )
                .await?;
                return Ok(());
            }
            if value.is_empty() || value.len() > HUB_LAST_EVENT_ID_MAX_BYTES {
                send_json_error(
                    &mut stream,
                    &mut access,
                    400,
                    "Bad Request",
                    "invalid Last-Event-ID header length",
                )
                .await?;
                return Ok(());
            }
            last_event_id = Some(value);
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            has_transfer_encoding = true;
        } else if name.eq_ignore_ascii_case("content-length") {
            let Ok(len) = value.parse::<usize>() else {
                send_json_error(
                    &mut stream,
                    &mut access,
                    400,
                    "Bad Request",
                    "invalid Content-Length",
                )
                .await?;
                return Ok(());
            };
            if let Some(prev) = content_length
                && prev != len
            {
                send_json_error(
                    &mut stream,
                    &mut access,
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
            &mut access,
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
        send_json_error(&mut stream, &mut access, 400, "Bad Request", message).await?;
        return Ok(());
    }

    let route = match match_route(path) {
        Ok(Some(r)) => r,
        Ok(None) => {
            send_json_error(&mut stream, &mut access, 404, "Not Found", "not found").await?;
            return Ok(());
        }
        Err(()) => {
            send_json_error(
                &mut stream,
                &mut access,
                400,
                "Bad Request",
                "invalid percent-encoding",
            )
            .await?;
            return Ok(());
        }
    };

    // Static PWA shell, icons, service worker, webmanifest, public auth-mode
    // metadata, and `/api/health` are intentionally unauthenticated (no secrets
    // or session data); all `/api/*` data endpoints remain strictly
    // authenticated below.
    match route {
        Route::Auth => {
            if method != "GET" {
                send_json_error(
                    &mut stream,
                    &mut access,
                    405,
                    "Method Not Allowed",
                    "method not allowed",
                )
                .await?;
                return Ok(());
            }
            let body = json!({ "mode": state.http_auth.mode_name() }).to_string();
            send_static_response(
                &mut stream,
                &mut access,
                "application/json",
                &[
                    ("Cache-Control", "no-store"),
                    ("X-Content-Type-Options", "nosniff"),
                ],
                body.as_bytes(),
            )
            .await?;
            return Ok(());
        }
        Route::PwaIndex => {
            if method != "GET" {
                send_json_error(
                    &mut stream,
                    &mut access,
                    405,
                    "Method Not Allowed",
                    "method not allowed",
                )
                .await?;
                return Ok(());
            }
            send_static_response(
                &mut stream,
                &mut access,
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
                send_json_error(
                    &mut stream,
                    &mut access,
                    405,
                    "Method Not Allowed",
                    "method not allowed",
                )
                .await?;
                return Ok(());
            }
            send_static_response(
                &mut stream,
                &mut access,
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
        Route::PwaIcon192 | Route::PwaIcon512 => {
            if method != "GET" {
                send_json_error(
                    &mut stream,
                    &mut access,
                    405,
                    "Method Not Allowed",
                    "method not allowed",
                )
                .await?;
                return Ok(());
            }
            let body = if matches!(route, Route::PwaIcon192) {
                HUB_ICON_192_PNG
            } else {
                HUB_ICON_512_PNG
            };
            send_static_response(
                &mut stream,
                &mut access,
                "image/png",
                &[
                    ("X-Content-Type-Options", "nosniff"),
                    ("Cache-Control", "no-cache"),
                ],
                body,
            )
            .await?;
            return Ok(());
        }
        Route::ServiceWorker => {
            if method != "GET" {
                send_json_error(
                    &mut stream,
                    &mut access,
                    405,
                    "Method Not Allowed",
                    "method not allowed",
                )
                .await?;
                return Ok(());
            }
            send_static_response(
                &mut stream,
                &mut access,
                "text/javascript; charset=utf-8",
                &[
                    ("Cache-Control", "no-cache"),
                    ("X-Content-Type-Options", "nosniff"),
                    ("Service-Worker-Allowed", "/"),
                ],
                HUB_SW_JS.as_bytes(),
            )
            .await?;
            return Ok(());
        }
        Route::Health => {
            if method != "GET" {
                send_json_error(
                    &mut stream,
                    &mut access,
                    405,
                    "Method Not Allowed",
                    "method not allowed",
                )
                .await?;
                return Ok(());
            }
            send_json_response(&mut stream, &mut access, 200, "OK", &json!({ "ok": true })).await?;
            return Ok(());
        }
        _ => {}
    }

    if !is_http_authorized(&state.http_auth, authorization, tailscale_user_login) {
        send_json_error(
            &mut stream,
            &mut access,
            401,
            "Unauthorized",
            "unauthorized",
        )
        .await?;
        return Ok(());
    }

    let expected_method = match route {
        Route::Auth
        | Route::PwaIndex
        | Route::PwaManifest
        | Route::PwaIcon192
        | Route::PwaIcon512
        | Route::ServiceWorker
        | Route::Health
        | Route::Sessions
        | Route::SessionStream { .. } => "GET",
        Route::SessionPrompt { .. } | Route::SessionCancel { .. } | Route::SessionAsk { .. } => {
            "POST"
        }
    };
    if method != expected_method {
        send_json_error(
            &mut stream,
            &mut access,
            405,
            "Method Not Allowed",
            "method not allowed",
        )
        .await?;
        return Ok(());
    }

    let body = if method == "POST" {
        let content_len = content_length.unwrap_or(0);
        if content_len > HUB_HTTP_BODY_MAX_BYTES {
            send_json_error(
                &mut stream,
                &mut access,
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
        let read_res = tokio::select! {
            biased;
            _ = wait_for_shutdown(&mut shutdown_rx) => return Ok(()),
            res = timeout(HUB_HTTP_READ_TIMEOUT, async {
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
            }) => res,
        };
        match read_res {
            Ok(Ok(true)) => body,
            _ => {
                send_json_error(
                    &mut stream,
                    &mut access,
                    400,
                    "Bad Request",
                    "incomplete request body",
                )
                .await?;
                return Ok(());
            }
        }
    } else {
        Vec::new()
    };

    match route {
        Route::Auth
        | Route::PwaIndex
        | Route::PwaManifest
        | Route::PwaIcon192
        | Route::PwaIcon512
        | Route::ServiceWorker
        | Route::Health => unreachable!("handled above"),
        Route::Sessions => {
            let summaries = state.list_sessions();
            let value = serde_json::to_value(&summaries)
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
            send_json_response(&mut stream, &mut access, 200, "OK", &value).await
        }
        Route::SessionStream { hub_session_id } => {
            serve_sse_stream(
                &mut stream,
                &mut access,
                &state,
                &hub_session_id,
                last_event_id,
                shutdown_rx,
            )
            .await
        }
        Route::SessionPrompt { hub_session_id } => {
            let req: PromptRequest = match serde_json::from_slice(&body) {
                Ok(r) => r,
                Err(err) => {
                    return send_json_error(
                        &mut stream,
                        &mut access,
                        400,
                        "Bad Request",
                        &format!("invalid prompt body: {err}"),
                    )
                    .await;
                }
            };
            if req.text.trim().is_empty() {
                return send_json_error(
                    &mut stream,
                    &mut access,
                    400,
                    "Bad Request",
                    "text must not be empty",
                )
                .await;
            }
            let cmd = if req.steer {
                HubCommand::Steer { text: req.text }
            } else {
                HubCommand::Prompt { text: req.text }
            };
            dispatch_http_command(
                &mut stream,
                &mut access,
                &state,
                &hub_session_id,
                cmd,
                shutdown_rx,
            )
            .await
        }
        Route::SessionCancel { hub_session_id } => {
            dispatch_http_command(
                &mut stream,
                &mut access,
                &state,
                &hub_session_id,
                HubCommand::Cancel,
                shutdown_rx,
            )
            .await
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
                        &mut access,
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
                    &mut access,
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
            dispatch_http_command(
                &mut stream,
                &mut access,
                &state,
                &hub_session_id,
                cmd,
                shutdown_rx,
            )
            .await
        }
    }
}

struct StreamCatchUp {
    stream_epoch: String,
    control: Option<HubStreamControl>,
    events: Vec<Arc<StoredHubEvent>>,
    last_seq: Option<u64>,
}

/// Plan what an SSE subscriber missing everything after `cursor` should
/// receive from `replay` under `stream_epoch`.
fn plan_stream_catch_up(
    stream_epoch: &str,
    replay: &VecDeque<Arc<StoredHubEvent>>,
    cursor: Option<&HubStreamCursor>,
) -> StreamCatchUp {
    let oldest_seq = replay.front().map(|stored| stored.envelope.seq);
    let latest_seq = replay.back().map(|stored| stored.envelope.seq);
    let Some(cursor) = cursor else {
        return StreamCatchUp {
            stream_epoch: stream_epoch.to_string(),
            control: None,
            events: replay.iter().cloned().collect(),
            last_seq: latest_seq,
        };
    };
    if cursor.stream_epoch != stream_epoch || cursor.seq > latest_seq.unwrap_or(0) {
        return StreamCatchUp {
            stream_epoch: stream_epoch.to_string(),
            control: Some(HubStreamControl::Reset {
                stream_epoch: stream_epoch.to_string(),
                oldest_seq,
                latest_seq,
            }),
            events: replay.iter().cloned().collect(),
            last_seq: latest_seq,
        };
    }
    let control = match oldest_seq {
        Some(oldest) if cursor.seq + 1 < oldest => Some(HubStreamControl::Gap {
            stream_epoch: stream_epoch.to_string(),
            from_seq: cursor.seq + 1,
            to_seq: oldest - 1,
            oldest_seq,
            latest_seq,
        }),
        _ => None,
    };
    let events: Vec<Arc<StoredHubEvent>> = replay
        .iter()
        .filter(|stored| stored.envelope.seq > cursor.seq)
        .cloned()
        .collect();
    let last_seq = events
        .last()
        .map(|stored| stored.envelope.seq)
        .or(Some(cursor.seq));
    StreamCatchUp {
        stream_epoch: stream_epoch.to_string(),
        control,
        events,
        last_seq,
    }
}

/// Shared catch-up path for a live subscriber whose cursor is `last_sent_seq`
/// under `stream_epoch`: reads the replay ring and reports retained missing
/// events, an evicted-prefix `Gap`, or a `Reset` when the epoch changed.
fn catch_up_from_state(
    state: &HubServerState,
    hub_session_id: &str,
    stream_epoch: &str,
    last_sent_seq: Option<u64>,
) -> Option<StreamCatchUp> {
    let sessions = state.sessions.lock().unwrap();
    let record = sessions.get(hub_session_id)?;
    let cursor = HubStreamCursor {
        stream_epoch: stream_epoch.to_string(),
        seq: last_sent_seq.unwrap_or(0),
    };
    Some(plan_stream_catch_up(
        &record.stream_epoch,
        &record.replay,
        Some(&cursor),
    ))
}

async fn serve_sse_stream(
    stream: &mut TcpStream,
    access: &mut HttpAccessLog,
    state: &HubServerState,
    hub_session_id: &str,
    last_event_id: Option<&str>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> io::Result<()> {
    let cursor = last_event_id.and_then(HubStreamCursor::parse);
    // Subscribe BEFORE snapshotting the replay ring buffer so no live event is
    // missed in the gap between replay and broadcast streaming.
    let snapshot = {
        let sessions = state.sessions.lock().unwrap();
        sessions.get(hub_session_id).map(|record| {
            let rx = record.events_tx.subscribe();
            let catch_up =
                plan_stream_catch_up(&record.stream_epoch, &record.replay, cursor.as_ref());
            (catch_up, rx)
        })
    };
    let Some((catch_up, mut events_rx)) = snapshot else {
        send_json_error(stream, access, 404, "Not Found", "session not found").await?;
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
    access.set_status(200);
    sse_write_all(stream, head.as_bytes()).await?;

    let started = Instant::now();
    tracing::info!(hub_session_id = %hub_session_id, "hub sse stream opened");
    let result: io::Result<()> = async {
        let mut last_epoch = String::new();
        let mut last_sent_seq = None;
        apply_stream_catch_up(
            stream,
            &mut last_epoch,
            &mut last_sent_seq,
            catch_up,
            &state.metrics,
        )
        .await?;

        let mut keepalive = interval(HUB_SSE_KEEPALIVE_INTERVAL);
        keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Skip immediate first tick.
        keepalive.tick().await;

        loop {
            tokio::select! {
                biased;
                _ = wait_for_shutdown(&mut shutdown_rx) => break,
                _ = keepalive.tick() => {
                    sse_write_all(stream, b": keepalive\n\n").await?;
                }
                received = events_rx.recv() => match received {
                    Ok(stored) => {
                        let env = &stored.envelope;
                        let next_seq = last_sent_seq.map_or(1, |seq| seq.saturating_add(1));
                        if env.stream_epoch == last_epoch && env.seq < next_seq {
                            continue;
                        }
                        if env.stream_epoch != last_epoch || env.seq > next_seq {
                            match catch_up_from_state(state, hub_session_id, &last_epoch, last_sent_seq) {
                                Some(plan) => {
                                    apply_stream_catch_up(
                                        stream,
                                        &mut last_epoch,
                                        &mut last_sent_seq,
                                        plan,
                                        &state.metrics,
                                    )
                                    .await?;
                                }
                                None => break,
                            }
                            continue;
                        }
                        write_sse_event(stream, &stored).await?;
                        last_sent_seq = Some(env.seq);
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        match catch_up_from_state(state, hub_session_id, &last_epoch, last_sent_seq) {
                            Some(plan) => {
                                apply_stream_catch_up(
                                    stream,
                                    &mut last_epoch,
                                    &mut last_sent_seq,
                                    plan,
                                    &state.metrics,
                                )
                                .await?;
                            }
                            None => break,
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
        Ok(())
    }
    .await;
    tracing::info!(
        hub_session_id = %hub_session_id,
        duration_ms = started.elapsed().as_millis() as u64,
        "hub sse stream closed"
    );
    result
}

async fn apply_stream_catch_up(
    stream: &mut TcpStream,
    last_epoch: &mut String,
    last_sent_seq: &mut Option<u64>,
    plan: StreamCatchUp,
    metrics: &HubServerMetricCounters,
) -> io::Result<()> {
    *last_epoch = plan.stream_epoch;
    *last_sent_seq = plan.last_seq;
    if let Some(control) = &plan.control {
        write_sse_control(stream, control).await?;
        match control {
            HubStreamControl::Gap { .. } => {
                metrics.sse_gap_notices.fetch_add(1, Ordering::Relaxed);
            }
            HubStreamControl::Reset { .. } => {
                metrics.sse_reset_notices.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    for stored in &plan.events {
        write_sse_event(stream, stored).await?;
    }
    Ok(())
}

async fn sse_write_all(stream: &mut TcpStream, bytes: &[u8]) -> io::Result<()> {
    timeout(HUB_SSE_WRITE_TIMEOUT, async {
        stream.write_all(bytes).await?;
        stream.flush().await
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "timed out writing SSE stream"))?
}

async fn write_sse_event(stream: &mut TcpStream, stored: &StoredHubEvent) -> io::Result<()> {
    let env = &stored.envelope;
    let cursor = HubStreamCursor {
        stream_epoch: env.stream_epoch.clone(),
        seq: env.seq,
    }
    .encode();
    let frame = format!("id: {cursor}\nevent: message\ndata: {}\n\n", stored.json);
    sse_write_all(stream, frame.as_bytes()).await
}

async fn write_sse_control(stream: &mut TcpStream, control: &HubStreamControl) -> io::Result<()> {
    let data = serde_json::to_string(control)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    let frame = format!("event: hrdr-control\ndata: {data}\n\n");
    sse_write_all(stream, frame.as_bytes()).await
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

fn hub_command_kind(command: &HubCommand) -> &'static str {
    match command {
        HubCommand::Prompt { .. } => "prompt",
        HubCommand::Steer { .. } => "steer",
        HubCommand::Cancel => "cancel",
        HubCommand::AskReply { .. } => "ask_reply",
    }
}

async fn dispatch_http_command(
    stream: &mut TcpStream,
    access: &mut HttpAccessLog,
    state: &HubServerState,
    hub_session_id: &str,
    command: HubCommand,
    mut shutdown_rx: watch::Receiver<bool>,
) -> io::Result<()> {
    let request_id = generate_request_id();
    let command_kind = hub_command_kind(&command);
    let (ack_tx, ack_rx) = oneshot::channel();
    // Session lookup, pending-ack admission, insertion, and the non-blocking
    // command send are atomic under the sessions -> pending_acks lock order, so
    // a concurrent `mark_connection_offline` either rejects before insertion or
    // removes the pending entry and fails the ack immediately instead of
    // leaving the HTTP request to time out with 504.
    let dispatch: Result<
        oneshot::Receiver<HubCommandAckResponse>,
        (u16, &'static str, &'static str),
    > = {
        let sessions = state.sessions.lock().unwrap();
        match sessions.get(hub_session_id) {
            None => Err((404, "Not Found", "session not found")),
            Some(record) if !record.connected => Err((409, "Conflict", "session is offline")),
            Some(record) => match record.command_tx.as_ref() {
                None => Err((409, "Conflict", "session is offline")),
                Some(tx) => {
                    if let Some(message) =
                        command_capability_error(&command, &record.registration.capabilities)
                    {
                        Err((409, "Conflict", message))
                    } else {
                        // Nodes verify `SignedHubCommand::session_id` against
                        // their own local slug.
                        let signed = SignedHubCommand::new_signed(
                            &state.install_key,
                            request_id.clone(),
                            unix_now_secs(),
                            record.registration.session_id.clone(),
                            command,
                        );
                        let mut pending = state.pending_acks.lock().unwrap();
                        if pending.len() >= HUB_MAX_PENDING_ACKS {
                            state
                                .metrics
                                .pending_ack_rejections
                                .fetch_add(1, Ordering::Relaxed);
                            Err((503, "Service Unavailable", "too many pending commands"))
                        } else {
                            pending.insert(
                                request_id.clone(),
                                PendingAck {
                                    connection_id: record.connection_id,
                                    tx: ack_tx,
                                },
                            );
                            match tx.try_send(signed) {
                                Ok(()) => Ok(ack_rx),
                                Err(mpsc::error::TrySendError::Full(_)) => {
                                    pending.remove(&request_id);
                                    state
                                        .metrics
                                        .command_queue_rejections
                                        .fetch_add(1, Ordering::Relaxed);
                                    Err((503, "Service Unavailable", "session command queue full"))
                                }
                                Err(mpsc::error::TrySendError::Closed(_)) => {
                                    pending.remove(&request_id);
                                    Err((409, "Conflict", "session is offline"))
                                }
                            }
                        }
                    }
                }
            },
        }
    };
    let ack_rx = match dispatch {
        Ok(rx) => rx,
        Err((status, reason, message)) => {
            tracing::info!(
                command = %command_kind,
                hub_session_id = %hub_session_id,
                request_id = %request_id,
                status,
                "hub command dispatch"
            );
            return send_json_error(stream, access, status, reason, message).await;
        }
    };

    let ack_outcome = tokio::select! {
        biased;
        _ = wait_for_shutdown(&mut shutdown_rx) => {
            state.pending_acks.lock().unwrap().remove(&request_id);
            tracing::info!(
                command = %command_kind,
                hub_session_id = %hub_session_id,
                request_id = %request_id,
                status = 503,
                "hub command dispatch"
            );
            return send_json_error(
                stream,
                access,
                503,
                "Service Unavailable",
                "hub is shutting down",
            )
            .await;
        }
        res = timeout(HUB_COMMAND_ACK_TIMEOUT, ack_rx) => res,
    };

    match ack_outcome {
        Ok(Ok(ack)) if ack.ok => {
            tracing::info!(
                command = %command_kind,
                hub_session_id = %hub_session_id,
                request_id = %request_id,
                status = 200,
                "hub command dispatch"
            );
            let body = serde_json::to_value(&ack)
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
            send_json_response(stream, access, 200, "OK", &body).await
        }
        Ok(Ok(ack)) => {
            tracing::info!(
                command = %command_kind,
                hub_session_id = %hub_session_id,
                request_id = %request_id,
                status = 409,
                "hub command dispatch"
            );
            let message = ack
                .error
                .unwrap_or_else(|| "session rejected command".to_string());
            send_json_error(stream, access, 409, "Conflict", &message).await
        }
        Ok(Err(_)) => {
            state.pending_acks.lock().unwrap().remove(&request_id);
            tracing::info!(
                command = %command_kind,
                hub_session_id = %hub_session_id,
                request_id = %request_id,
                status = 409,
                "hub command dispatch"
            );
            send_json_error(
                stream,
                access,
                409,
                "Conflict",
                "session disconnected before acknowledging command",
            )
            .await
        }
        Err(_) => {
            state.pending_acks.lock().unwrap().remove(&request_id);
            tracing::info!(
                command = %command_kind,
                hub_session_id = %hub_session_id,
                request_id = %request_id,
                status = 504,
                "hub command dispatch"
            );
            send_json_error(
                stream,
                access,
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
    access: &mut HttpAccessLog,
    content_type: &str,
    extra_headers: &[(&str, &str)],
    body: &[u8],
) -> io::Result<()> {
    access.set_status(200);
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
    access: &mut HttpAccessLog,
    status: u16,
    reason: &str,
    message: &str,
) -> io::Result<()> {
    send_json_response(stream, access, status, reason, &json!({ "error": message })).await
}

async fn send_json_response(
    stream: &mut TcpStream,
    access: &mut HttpAccessLog,
    status: u16,
    reason: &str,
    body: &Value,
) -> io::Result<()> {
    access.set_status(status);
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
    use crate::hub::protocol::{
        HUB_FRAME_MAX_BYTES, HUB_PRODUCER_EPOCH_MAX_BYTES, HUB_PRODUCER_SEQ_MAX,
        HUB_REGISTRATION_CWD_MAX_BYTES, HUB_REGISTRATION_SESSION_ID_MAX_BYTES,
        HUB_REGISTRATION_SESSION_NAME_MAX_BYTES, HubNoiseStream, noise_connect_to_hub,
    };

    #[derive(Clone, Default)]
    struct CaptureLogs(Arc<Mutex<Vec<u8>>>);

    impl CaptureLogs {
        fn contents(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
        }
    }

    impl std::io::Write for CaptureLogs {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CaptureLogs {
        type Writer = CaptureLogs;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    fn install_capture_subscriber(logs: &CaptureLogs) -> tracing::subscriber::DefaultGuard {
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .with_writer(logs.clone())
            .finish();
        tracing::subscriber::set_default(subscriber)
    }

    async fn wait_for_log(logs: &CaptureLogs, predicate: impl Fn(&str) -> bool) -> String {
        timeout(Duration::from_secs(5), async {
            loop {
                let text = logs.contents();
                if predicate(&text) {
                    return text;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("expected log line was not emitted")
    }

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
        open_sse_stream_with_last_event_id(addr, hub_session_id, token, None).await
    }

    async fn open_sse_stream_with_last_event_id(
        addr: SocketAddr,
        hub_session_id: &str,
        token: &str,
        last_event_id: Option<&str>,
    ) -> tokio::io::BufReader<TcpStream> {
        match last_event_id {
            Some(cursor) => {
                open_sse_stream_with_extra_header(
                    addr,
                    hub_session_id,
                    token,
                    &format!("Last-Event-ID: {cursor}\r\n"),
                )
                .await
            }
            None => open_sse_stream_with_extra_header(addr, hub_session_id, token, "").await,
        }
    }

    async fn open_sse_stream_with_extra_header(
        addr: SocketAddr,
        hub_session_id: &str,
        token: &str,
        extra_header: &str,
    ) -> tokio::io::BufReader<TcpStream> {
        let mut sse_stream = TcpStream::connect(addr).await.expect("connect sse");
        let sse_req = format!(
            "GET /api/sessions/{hub_session_id}/stream HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\n{extra_header}\r\n"
        );
        sse_stream
            .write_all(sse_req.as_bytes())
            .await
            .expect("write sse request");
        sse_stream.flush().await.expect("flush sse request");

        let mut sse_reader = tokio::io::BufReader::new(sse_stream);
        read_sse_response_headers(&mut sse_reader).await;
        sse_reader
    }

    async fn read_sse_response_headers(reader: &mut tokio::io::BufReader<TcpStream>) {
        let mut status_line = String::new();
        reader
            .read_line(&mut status_line)
            .await
            .expect("read status line");
        assert!(status_line.starts_with("HTTP/1.1 200 OK"), "{status_line}");
        let mut content_type = String::new();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).await.expect("read header");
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
    }

    #[derive(Debug, PartialEq)]
    enum SseFrame {
        Message {
            id: Option<String>,
            envelope: HubEventEnvelope,
        },
        Control(HubStreamControl),
    }

    async fn read_next_sse_frame(reader: &mut tokio::io::BufReader<TcpStream>) -> SseFrame {
        let mut id_line = None;
        let mut event_line = None;
        let mut data_lines: Vec<String> = Vec::new();
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line).await.expect("read sse line");
            assert!(n > 0, "unexpected EOF on SSE stream");
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                if data_lines.is_empty() {
                    id_line = None;
                    event_line = None;
                    continue;
                }
                let data = data_lines.join("\n");
                let event = event_line.take().unwrap_or_else(|| "message".to_string());
                let id = id_line.take();
                data_lines.clear();
                if event == "hrdr-control" {
                    assert!(id.is_none(), "control event must not carry an SSE id");
                    let control: HubStreamControl =
                        serde_json::from_str(&data).expect("valid hrdr-control JSON");
                    return SseFrame::Control(control);
                }
                assert_eq!(event, "message", "unexpected SSE event type {event}");
                let id = id.expect("message event must carry an SSE id");
                let envelope: HubEventEnvelope =
                    serde_json::from_str(&data).expect("valid HubEventEnvelope JSON");
                assert_eq!(id, format!("{}:{}", envelope.stream_epoch, envelope.seq));
                return SseFrame::Message {
                    id: Some(id),
                    envelope,
                };
            }
            if trimmed.starts_with(':') {
                continue;
            }
            if let Some(value) = trimmed.strip_prefix("id:") {
                id_line = Some(value.trim().to_string());
            } else if let Some(value) = trimmed.strip_prefix("event:") {
                event_line = Some(value.trim().to_string());
            } else if let Some(value) = trimmed.strip_prefix("data:") {
                data_lines.push(value.trim_start().to_string());
            }
        }
    }

    async fn read_next_sse_envelope(
        reader: &mut tokio::io::BufReader<TcpStream>,
    ) -> HubEventEnvelope {
        match read_next_sse_frame(reader).await {
            SseFrame::Message { envelope, .. } => envelope,
            SseFrame::Control(control) => {
                panic!("expected message event, got control {control:?}")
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

    async fn expect_register_accepted(stream: &mut HubNoiseStream) {
        let frame = timeout(
            Duration::from_secs(5),
            stream.read_frame(Duration::from_secs(5)),
        )
        .await
        .expect("hub should send RegisterAccepted")
        .expect("read RegisterAccepted frame");
        assert!(
            matches!(frame, HubFrame::RegisterAccepted),
            "expected RegisterAccepted, got {frame:?}"
        );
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

    fn test_hub_state() -> HubServerState {
        let key = InstallKey::generate();
        let noise_keypair = key.noise_keypair();
        HubServerState {
            install_key: key,
            hub_noise_keypair: noise_keypair,
            http_auth: HubHttpAuth::Bearer("tok".to_string()),
            allowed_node_fingerprints: HashSet::new(),
            node_idle_timeout: DEFAULT_HUB_NODE_IDLE_TIMEOUT,
            max_connected_sessions: DEFAULT_HUB_MAX_CONNECTED_SESSIONS,
            replay_capacity: DEFAULT_HUB_REPLAY_CAPACITY,
            replay_max_bytes: DEFAULT_HUB_REPLAY_MAX_BYTES,
            metrics: HubServerMetricCounters::default(),
            active_connections: AtomicUsize::new(0),
            connections_drained: Notify::new(),
            sessions: Mutex::new(HashMap::new()),
            pending_acks: Mutex::new(HashMap::new()),
            next_connection_id: AtomicU64::new(1),
        }
    }

    fn register_test_session(
        state: &HubServerState,
        session_id: &str,
    ) -> (String, mpsc::Receiver<SignedHubCommand>) {
        let fp = node_fingerprint(&state.install_key);
        let (tx, rx) = mpsc::channel(HUB_NODE_COMMAND_QUEUE_CAPACITY);
        let hub_id = state
            .register_session(sample_registration(session_id), &fp, 1, tx)
            .expect("register test session");
        (hub_id, rx)
    }

    fn upload(epoch: &str, seq: u64, event: HubEvent) -> HubEventUpload {
        HubEventUpload {
            seq,
            ts: unix_now_secs(),
            session_id: "sess-seq".to_string(),
            producer_epoch: epoch.to_string(),
            event,
            truncated: false,
        }
    }

    struct TestNodeHub {
        server: HubServerHandle,
        http: reqwest::Client,
        base_url: String,
        token: String,
        hub_id: String,
        node: HubClientHandle,
    }

    async fn start_hub_with_node(session_id: &str) -> TestNodeHub {
        let hub_key = InstallKey::generate();
        let node_key = InstallKey::generate();
        let fp = node_fingerprint(&node_key);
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
        let node = HubClient::start(node_key, client_cfg, sample_registration(session_id));
        wait_until_connected(&node).await;
        let hub_id = derive_hub_session_id(&fp, session_id);
        let http = http_client();
        let base_url = format!("http://{}", server.http_addr());
        wait_for_sessions(&http, &base_url, &token, |list| {
            list.len() == 1 && list[0].connected && list[0].hub_session_id == hub_id
        })
        .await;
        TestNodeHub {
            server,
            http,
            base_url,
            token,
            hub_id,
            node,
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

    async fn dispatch_command_response(
        state: &HubServerState,
        hub_id: &str,
        command: HubCommand,
    ) -> (u16, String) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind dispatch listener");
        let addr = listener.local_addr().expect("dispatch addr");
        let mut client = TcpStream::connect(addr).await.expect("connect dispatch");
        let (mut server_sock, _) = listener.accept().await.expect("accept dispatch");
        let mut access = HttpAccessLog::new(None);
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        dispatch_http_command(
            &mut server_sock,
            &mut access,
            state,
            hub_id,
            command,
            shutdown_rx,
        )
        .await
        .expect("dispatch command");
        drop(server_sock);
        let mut response = String::new();
        client
            .read_to_string(&mut response)
            .await
            .expect("read dispatch response");
        let status = response
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|code| code.parse::<u16>().ok())
            .expect("parse dispatch status");
        (status, response)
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
                body.contains("hrdr-control"),
                "PWA must handle hub stream control events"
            );
            assert!(
                body.contains("applyStreamControl"),
                "PWA must apply stream control events through the testable core"
            );
            assert!(
                body.contains("Last-Event-ID"),
                "PWA must resume streams with Last-Event-ID"
            );
            assert!(
                body.contains("buildStreamHeaders"),
                "PWA must build reconnect headers through the testable core"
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

    #[tokio::test]
    async fn hub_http_auth_exposes_mode_metadata_without_secrets() {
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
        let http = http_client();

        let bearer_base = format!("http://{}", bearer_hub.http_addr());
        let resp = http
            .get(format!("{bearer_base}/api/auth"))
            .send()
            .await
            .expect("GET bearer /api/auth");
        assert_eq!(resp.status().as_u16(), 200);
        assert!(
            resp.headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|ct| ct.starts_with("application/json")),
            "expected JSON content-type"
        );
        assert_eq!(
            resp.headers()
                .get("cache-control")
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        assert_eq!(
            resp.headers()
                .get("x-content-type-options")
                .and_then(|v| v.to_str().ok()),
            Some("nosniff")
        );
        let body = resp.text().await.expect("bearer /api/auth body");
        assert!(!body.contains(&token), "auth metadata must not leak token");
        let json: Value = serde_json::from_str(&body).expect("auth metadata JSON");
        assert_eq!(json, json!({ "mode": "bearer" }));

        let sessions_without_auth = http
            .get(format!("{bearer_base}/api/sessions"))
            .send()
            .await
            .expect("GET /api/sessions without auth");
        assert_eq!(sessions_without_auth.status().as_u16(), 401);

        let query_auth = http
            .get(format!("{bearer_base}/api/auth?token={token}"))
            .send()
            .await
            .expect("GET /api/auth?token=");
        assert_eq!(query_auth.status().as_u16(), 400);
        let query_body = query_auth.text().await.expect("query auth body");
        assert!(
            query_body.contains("Authorization: Bearer"),
            "bearer query-token error must name its auth mode: {query_body}"
        );

        let post_auth = http
            .post(format!("{bearer_base}/api/auth"))
            .send()
            .await
            .expect("POST /api/auth");
        assert_eq!(post_auth.status().as_u16(), 405);

        let allowed_user = "alice-secret@example.com".to_string();
        let tailscale_hub = HubServer::start(
            InstallKey::generate(),
            HubServerConfig::new(
                loopback_addr(),
                loopback_addr(),
                HubHttpAuth::Tailscale {
                    allowed_user: allowed_user.clone(),
                },
            ),
        )
        .await
        .expect("start tailscale hub");
        let tailscale_base = format!("http://{}", tailscale_hub.http_addr());
        let resp = http
            .get(format!("{tailscale_base}/api/auth"))
            .send()
            .await
            .expect("GET tailscale /api/auth");
        assert_eq!(resp.status().as_u16(), 200);
        assert_eq!(
            resp.headers()
                .get("cache-control")
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        assert_eq!(
            resp.headers()
                .get("x-content-type-options")
                .and_then(|v| v.to_str().ok()),
            Some("nosniff")
        );
        let body = resp.text().await.expect("tailscale /api/auth body");
        assert!(
            !body.contains(&allowed_user) && !body.contains("alice-secret"),
            "auth metadata must not leak allowed_user"
        );
        let json: Value = serde_json::from_str(&body).expect("tailscale auth metadata JSON");
        assert_eq!(json, json!({ "mode": "tailscale" }));

        let tailscale_sessions = http
            .get(format!("{tailscale_base}/api/sessions"))
            .send()
            .await
            .expect("GET tailscale /api/sessions without header");
        assert_eq!(tailscale_sessions.status().as_u16(), 401);

        let tailscale_query = http
            .get(format!("{tailscale_base}/api/auth?token={token}"))
            .send()
            .await
            .expect("GET tailscale /api/auth?token=");
        assert_eq!(tailscale_query.status().as_u16(), 400);
        let tailscale_query_body = tailscale_query.text().await.expect("tailscale query body");
        assert!(
            tailscale_query_body.contains("Tailscale-User-Login"),
            "tailscale query-token error must name its auth mode: {tailscale_query_body}"
        );
        assert!(
            !tailscale_query_body.contains("Authorization: Bearer"),
            "tailscale query-token error must not suggest bearer auth: {tailscale_query_body}"
        );

        let tailscale_post = http
            .post(format!("{tailscale_base}/api/auth"))
            .send()
            .await
            .expect("POST tailscale /api/auth");
        assert_eq!(tailscale_post.status().as_u16(), 405);

        let tailscale_any_hub = HubServer::start(
            InstallKey::generate(),
            HubServerConfig::new(
                loopback_addr(),
                loopback_addr(),
                HubHttpAuth::TailscaleAnyUser,
            ),
        )
        .await
        .expect("start tailscale any-user hub");
        let tailscale_any_base = format!("http://{}", tailscale_any_hub.http_addr());
        let resp = http
            .get(format!("{tailscale_any_base}/api/auth"))
            .send()
            .await
            .expect("GET tailscale-any /api/auth");
        assert_eq!(resp.status().as_u16(), 200);
        assert_eq!(
            resp.headers()
                .get("cache-control")
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        let body = resp.text().await.expect("tailscale-any /api/auth body");
        let json: Value = serde_json::from_str(&body).expect("tailscale-any auth metadata JSON");
        assert_eq!(json, json!({ "mode": "tailscale" }));
    }

    #[tokio::test]
    async fn hub_serves_pwa_icons_and_service_worker_with_security_headers() {
        let token = generate_hub_bearer_token();
        let hub = HubServer::start(
            InstallKey::generate(),
            HubServerConfig::new(loopback_addr(), loopback_addr(), HubHttpAuth::Bearer(token)),
        )
        .await
        .expect("start hub server");
        let http = http_client();
        let base_url = format!("http://{}", hub.http_addr());

        let expected_csp = "default-src 'self'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; connect-src 'self'; img-src 'self'; manifest-src 'self'; worker-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'";
        assert_eq!(HUB_PWA_CSP, expected_csp);
        assert!(expected_csp.contains("worker-src 'self'"));
        let index = http
            .get(format!("{base_url}/"))
            .send()
            .await
            .expect("GET /");
        assert_eq!(index.status().as_u16(), 200);
        assert_eq!(
            index
                .headers()
                .get("content-security-policy")
                .and_then(|v| v.to_str().ok()),
            Some(expected_csp)
        );

        let manifest_resp = http
            .get(format!("{base_url}/manifest.webmanifest"))
            .send()
            .await
            .expect("GET manifest");
        assert_eq!(manifest_resp.status().as_u16(), 200);
        let manifest: Value = manifest_resp.json().await.expect("manifest JSON");
        let icons = manifest["icons"].as_array().expect("manifest icons array");
        assert_eq!(icons.len(), 2);
        assert_eq!(icons[0]["src"], "/icon-192.png");
        assert_eq!(icons[0]["sizes"], "192x192");
        assert_eq!(icons[0]["type"], "image/png");
        assert_eq!(icons[0]["purpose"], "any maskable");
        assert_eq!(icons[1]["src"], "/icon-512.png");
        assert_eq!(icons[1]["sizes"], "512x512");
        assert_eq!(icons[1]["type"], "image/png");
        assert_eq!(icons[1]["purpose"], "any maskable");

        for (path, size) in [("/icon-192.png", 192u32), ("/icon-512.png", 512u32)] {
            let resp = http
                .get(format!("{base_url}{path}"))
                .send()
                .await
                .expect("GET icon");
            assert_eq!(resp.status().as_u16(), 200, "path={path}");
            assert_eq!(
                resp.headers()
                    .get("content-type")
                    .and_then(|v| v.to_str().ok()),
                Some("image/png"),
                "path={path}"
            );
            assert_eq!(
                resp.headers()
                    .get("x-content-type-options")
                    .and_then(|v| v.to_str().ok()),
                Some("nosniff")
            );
            assert_eq!(
                resp.headers()
                    .get("cache-control")
                    .and_then(|v| v.to_str().ok()),
                Some("no-cache")
            );
            let bytes = resp.bytes().await.expect("icon bytes");
            assert!(
                bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
                "icon {path} must carry the PNG signature"
            );
            assert_eq!(&bytes[12..16], b"IHDR", "icon {path} must start with IHDR");
            let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
            let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
            assert_eq!((width, height), (size, size), "icon {path} dimensions");

            let post_icon = http
                .post(format!("{base_url}{path}"))
                .send()
                .await
                .expect("POST icon");
            assert_eq!(post_icon.status().as_u16(), 405, "POST {path}");
        }

        let sw_resp = http
            .get(format!("{base_url}/sw.js"))
            .send()
            .await
            .expect("GET /sw.js");
        assert_eq!(sw_resp.status().as_u16(), 200);
        assert_eq!(
            sw_resp
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok()),
            Some("text/javascript; charset=utf-8")
        );
        assert_eq!(
            sw_resp
                .headers()
                .get("cache-control")
                .and_then(|v| v.to_str().ok()),
            Some("no-cache")
        );
        assert_eq!(
            sw_resp
                .headers()
                .get("x-content-type-options")
                .and_then(|v| v.to_str().ok()),
            Some("nosniff")
        );
        assert_eq!(
            sw_resp
                .headers()
                .get("service-worker-allowed")
                .and_then(|v| v.to_str().ok()),
            Some("/")
        );
        let sw_body = sw_resp.text().await.expect("sw.js body");
        assert_eq!(sw_body, HUB_SW_JS);
        assert!(sw_body.contains("hrdr-hub-shell-v1"));

        let post_sw = http
            .post(format!("{base_url}/sw.js"))
            .send()
            .await
            .expect("POST /sw.js");
        assert_eq!(post_sw.status().as_u16(), 405);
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

    fn extract_pwa_main_script(html: &str) -> &str {
        let start = html.rfind("<script>").expect("missing main PWA script") + "<script>".len();
        let rest = &html[start..];
        let end = rest
            .find("</script>")
            .expect("unterminated main PWA script");
        &rest[..end]
    }

    fn run_node_script(script: &str, marker: &str, label: &str) {
        use std::io::Write as _;
        use std::process::Stdio;

        let script_bytes = script.len();
        let mut child = match Command::new("node")
            .arg("-")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(child) => child,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                panic!(
                    "{label} tests require `node` on PATH, but spawning `node` failed with {err:?} (script {script_bytes} bytes)"
                );
            }
            Err(err) => {
                panic!(
                    "failed to spawn `node` for {label} tests: {err:?} (script {script_bytes} bytes)"
                );
            }
        };
        let mut stdin = child
            .stdin
            .take()
            .expect("node child stdin must be piped when requested");
        let script_owned = script.to_owned();
        let writer = std::thread::spawn(move || -> std::io::Result<()> {
            stdin.write_all(script_owned.as_bytes())?;
            stdin.flush()
        });
        let output = child
            .wait_with_output()
            .unwrap_or_else(|err| panic!("failed to wait for `node` in {label} tests: {err:?}"));
        let write_result = writer
            .join()
            .unwrap_or_else(|_| panic!("node stdin writer thread panicked for {label} tests"));
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdin_failure = write_result.as_ref().err();
        if !output.status.success() {
            let stdin_note = stdin_failure
                .map(|err| format!("\nstdin write error: {err:?}"))
                .unwrap_or_default();
            panic!(
                "node {label} test failed (status {:?}, script {script_bytes} bytes){stdin_note}\nstdout:\n{stdout}\nstderr:\n{stderr}",
                output.status.code(),
            );
        }
        if let Some(err) = stdin_failure {
            panic!(
                "node {label} test stdin write failed ({err:?}, script {script_bytes} bytes)\nstdout:\n{stdout}\nstderr:\n{stderr}",
            );
        }
        assert!(
            stdout.contains(marker),
            "node {label} test did not reach completion (script {script_bytes} bytes)\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
    }

    #[test]
    fn pwa_local_state_sync_markers_are_present() {
        let core = extract_pwa_script(HUB_PWA_HTML, "hrdr-stream-core");
        assert!(
            core.contains("function applySessionEvent"),
            "stream core must define applySessionEvent"
        );
        assert!(
            core.contains("applySessionEvent,"),
            "stream core must export applySessionEvent"
        );
        assert!(
            core.contains("function applyAskReplyResult")
                && core.contains("function createSessionRefreshController"),
            "stream core must define the PWA reply and refresh helpers"
        );
        assert!(
            core.contains("applyAskReplyResult,")
                && core.contains("createSessionRefreshController,"),
            "stream core must export the PWA reply and refresh helpers"
        );
        for needle in [
            "function parseAuthMode",
            "parseAuthMode,",
            "function authUiState",
            "authUiState,",
            "function buildAuthHeaders",
            "buildAuthHeaders,",
            "function isSessionOnline",
            "isSessionOnline,",
            "function planSelection",
            "planSelection,",
            "function streamHttpAction",
            "streamHttpAction,",
            "function clearStreamCursor",
            "clearStreamCursor,",
        ] {
            assert!(
                core.contains(needle),
                "stream core must define and export the PWA helper marker {needle:?}"
            );
        }

        let script = extract_pwa_main_script(HUB_PWA_HTML);
        assert!(
            script.contains("applySessionEvent"),
            "PWA events must use the shared session-state helper"
        );
        let status_start = script
            .find("case \"status_update\":")
            .expect("status_update arm");
        let ask_start = script.find("case \"ask_prompt\":").expect("ask_prompt arm");
        assert!(
            status_start < ask_start,
            "status_update precedes ask_prompt"
        );
        let status_arm = &script[status_start..ask_start];
        assert!(
            status_arm.contains("applySessionEvent(sess, ev)"),
            "status_update must update local session state through applySessionEvent"
        );
        assert!(
            status_arm.contains("refreshController.invalidate()"),
            "status_update must invalidate in-flight refreshes before refreshing"
        );
        assert!(
            status_arm.contains("syncSelectedSession()"),
            "status_update must re-sync selection and stream lifecycle"
        );
        assert!(
            status_arm.contains("void refreshSessions()"),
            "status_update must refresh sessions to pick up metadata immediately"
        );
        assert!(
            status_arm.contains("ev.detail"),
            "status_update must keep the detail notice"
        );

        let turn_end_start = script.find("case \"turn_end\":").expect("turn_end arm");
        let usage_start = script.find("case \"usage\":").expect("usage arm");
        assert!(ask_start < turn_end_start && turn_end_start < usage_start);
        let ask_arm = &script[ask_start..turn_end_start];
        assert!(
            ask_arm.contains("applySessionEvent(sess, ev)")
                && ask_arm.contains("refreshController.invalidate()")
                && ask_arm.contains("syncSelectedSession()"),
            "ask_prompt must set waiting_ask through applySessionEvent, invalidate refreshes, and sync selection"
        );
        assert!(
            ask_arm.contains("renderAskCard(ev)"),
            "ask_prompt must still render the ask card"
        );
        let turn_end_arm = &script[turn_end_start..usage_start];
        assert!(
            turn_end_arm.contains("applySessionEvent(sess, ev)")
                && turn_end_arm.contains("refreshController.invalidate()")
                && turn_end_arm.contains("syncSelectedSession()"),
            "turn_end must set idle through applySessionEvent, invalidate refreshes, and sync selection"
        );

        let submit_start = script
            .find("async function submitAskReply")
            .expect("submitAskReply");
        let render_start = script
            .find("function renderHubEvent")
            .expect("renderHubEvent");
        assert!(submit_start < render_start);
        let submit = &script[submit_start..render_start];
        assert!(
            submit.contains("applyAskReplyResult(state.sessions, hubSessionId, true)"),
            "a successful ask reply marks the selected session running via the helper"
        );
        assert!(
            submit.contains("updateActiveHeaderAndControls()")
                && submit.contains("renderSessionList()"),
            "a successful ask reply re-renders the header and list"
        );
        let reply_check = submit
            .find("if (!resp.ok || data.ok === false)")
            .expect("ask reply success check");
        let reply_apply = submit
            .find("applyAskReplyResult(state.sessions, hubSessionId, true)")
            .expect("ask reply helper call");
        let reply_catch = submit.find("} catch (err) {").expect("ask reply catch");
        assert!(
            reply_check < reply_apply && reply_apply < reply_catch,
            "success side effects must run inside try after the response check"
        );
        let reply_tail = &submit[reply_apply..reply_catch];
        assert!(
            !reply_tail.contains("refreshSessions")
                && !reply_tail.contains("refreshController.invalidate"),
            "a successful ask reply must not refresh immediately and overwrite optimistic state; the StatusUpdate drives it"
        );
        assert!(
            !submit[reply_catch..].contains("applyAskReplyResult"),
            "ask reply failure must leave session state untouched"
        );

        let refresh_start = script
            .find("const refreshController = createSessionRefreshController")
            .expect("refresh controller");
        let send_start = script
            .find("async function sendPrompt")
            .expect("sendPrompt");
        assert!(refresh_start < send_start);
        let refresh = &script[refresh_start..send_start];
        assert!(
            refresh.contains("syncSelectedSession()"),
            "refresh must apply sessions through syncSelectedSession"
        );
        assert!(
            !refresh.contains("selectedPresent")
                && !refresh.contains("s.connected")
                && !refresh.contains("state.sessions[0]"),
            "refresh must not keep inline selection fallback logic outside planSelection"
        );
        assert!(
            refresh.contains("await refreshController.refresh()"),
            "refreshSessions must delegate to the single-flight controller"
        );
    }

    #[test]
    fn pwa_auth_tailscale_and_service_worker_wiring_markers_are_present() {
        let core = extract_pwa_script(HUB_PWA_HTML, "hrdr-stream-core");
        for needle in [
            "function parseAuthMode",
            "function authUiState",
            "function sentBearerAuth",
            "function authFailureMessage",
            "function buildAuthHeaders",
            "function isSessionOnline",
            "function planSelection",
            "function streamHttpAction",
            "function clearStreamCursor",
        ] {
            assert!(core.contains(needle), "stream core missing {needle:?}");
        }
        for needle in [
            "id=\"auth-description\"",
            "id=\"auth-token-fields\"",
            "id=\"auth-connect-btn\"",
            "id=\"auth-retry-btn\"",
            "id=\"auth-overlay\"",
            "id=\"auth-form\"",
            "id=\"auth-title\"",
            "id=\"auth-token-input\"",
            "id=\"auth-error\"",
            "[hidden] { display: none !important; }",
            "<link rel=\"icon\" href=\"/icon-192.png\">",
            "<link rel=\"apple-touch-icon\" href=\"/icon-192.png\">",
        ] {
            assert!(HUB_PWA_HTML.contains(needle), "PWA HTML missing {needle:?}");
        }

        let script = extract_pwa_main_script(HUB_PWA_HTML);
        for needle in [
            "parseAuthMode(raw)",
            "authUiState(state.authMode, Boolean(state.token))",
            "sentBearerAuth(state.authMode, state.token)",
            "authFailureMessage(mode, state.token, Boolean(sentBearer))",
            "buildAuthHeaders(state.authMode, state.token, extra)",
            "async function handleUnauthorized(sentBearer)",
            "await fetchAuthMode(true)",
            "\"serviceWorker\" in navigator",
            "register(\"/sw.js\", { scope: \"/\", updateViaCache: \"none\" })",
        ] {
            assert!(
                script.contains(needle),
                "PWA main script missing {needle:?}"
            );
        }

        let fetch_auth_start = script
            .find("async function fetchAuthMode(force)")
            .expect("fetchAuthMode");
        let apply_auth_start = script
            .find("function applyAuthMode(mode)")
            .expect("applyAuthMode");
        let show_auth_start = script
            .find("function showAuthModal(errorMsg)")
            .expect("showAuthModal");
        assert!(fetch_auth_start < apply_auth_start && apply_auth_start < show_auth_start);
        let fetch_auth = &script[fetch_auth_start..apply_auth_start];
        assert!(
            fetch_auth.contains("fetch(\"/api/auth\", { cache: \"no-store\" })")
                && fetch_auth.contains("parseAuthMode(raw)"),
            "fetchAuthMode must fetch public mode metadata with no-store and parse it"
        );
        let apply_auth = &script[apply_auth_start..show_auth_start];
        assert!(
            apply_auth.contains("ui.clearStoredToken")
                && apply_auth.contains("sessionStorage.removeItem(TOKEN_KEY)"),
            "Tailscale auth mode must clear stored bearer tokens"
        );
        let show_auth_end = script
            .find("function hideAuthModal()")
            .expect("hideAuthModal");
        let show_auth = &script[show_auth_start..show_auth_end];
        for copy in [
            "tailscale serve or a trusted local proxy",
            "allowed Tailscale account",
            "bearer tokens are not used",
            "sign out through Tailscale",
        ] {
            assert!(
                show_auth.contains(copy),
                "Tailscale auth modal copy missing {copy:?}"
            );
        }
        assert!(
            show_auth.contains("ui.kind === \"bearer\"")
                && show_auth.contains("ui.kind === \"tailscale\"")
                && show_auth.contains("el.authTokenFields.hidden = !ui.tokenForm")
                && show_auth.contains("el.authRetryBtn.hidden = !ui.retry"),
            "showAuthModal must switch on authUiState kind and drive form/retry from tokenForm/retry"
        );

        let select_start = script
            .find("function selectSession(hubSessionId)")
            .expect("selectSession");
        let sync_start = script
            .find("function syncSelectedSession()")
            .expect("syncSelectedSession");
        let sleep_start = script
            .find("function sleepAbortable(")
            .expect("sleepAbortable");
        assert!(select_start < sync_start && sync_start < sleep_start);
        let select_fn = &script[select_start..sync_start];
        let stop_pos = select_fn.find("stopStream()").expect("select stopStream");
        let reset_pos = select_fn
            .find("resetTranscript()")
            .expect("select resetTranscript");
        let sync_pos = select_fn
            .rfind("syncSelectedSession()")
            .expect("select syncSelectedSession");
        assert!(
            stop_pos < reset_pos && reset_pos < sync_pos,
            "selectSession must stop, reset, then sync"
        );
        assert!(
            select_fn.contains("if (state.selectedHubSessionId === hubSessionId)")
                && select_fn.contains("clearStreamHalt()"),
            "selectSession must special-case the same session and clear a halted stream"
        );
        let sync_fn = &script[sync_start..sleep_start];
        assert!(
            sync_fn.contains("planSelection(")
                && sync_fn.contains("state.haltedHubSessionId")
                && sync_fn.contains("plan.action === \"halted\"")
                && sync_fn.contains("setTranscriptNotice(")
                && sync_fn.contains("hideTranscriptNotice()")
                && sync_fn.contains("browserOffline()")
                && sync_fn.contains("startStream(plan.selectedId)"),
            "syncSelectedSession must drive selection, halt, and stream lifecycle from planSelection"
        );
        let reset_start = script
            .find("function resetTranscript()")
            .expect("resetTranscript");
        let reset_end = script
            .find("function browserOffline()")
            .expect("browserOffline");
        let reset_fn = &script[reset_start..reset_end];
        assert!(
            reset_fn.contains("clearTranscriptNotice()")
                && reset_fn.contains("clearStreamCursor(state)"),
            "resetTranscript must clear the notice and stream cursor"
        );

        let signout_start = script
            .find("el.signoutBtn.addEventListener(\"click\"")
            .expect("signout handler");
        let retry_start = script
            .find("el.authRetryBtn.addEventListener(\"click\"")
            .expect("retry handler");
        let signout = &script[signout_start..retry_start];
        assert!(
            signout.contains("if (ui.kind !== \"bearer\") return;")
                && signout.contains("sessionStorage.removeItem(TOKEN_KEY)")
                && signout.contains("stopStream()")
                && signout.contains("resetTranscript()")
                && signout.contains("refreshSessions()"),
            "signout must be bearer-gated and clear local state"
        );
        let retry_end = script
            .find("el.authForm.addEventListener(\"submit\"")
            .expect("auth form handler");
        let retry = &script[retry_start..retry_end];
        assert!(
            retry.contains("await fetchAuthMode(true)")
                && retry.contains("showAuthModal(\"\")")
                && retry.contains("await refreshSessions()"),
            "retry must refresh auth mode then show bearer modal or refresh sessions"
        );

        let update_controls_start = script
            .find("function updateActiveHeaderAndControls()")
            .expect("updateActiveHeaderAndControls");
        let set_badge_start = script
            .find("function setStreamBadge(")
            .expect("setStreamBadge");
        let update_controls = &script[update_controls_start..set_badge_start];
        assert!(
            update_controls.contains("const isOffline = !isSessionOnline(sess)")
                && update_controls
                    .contains("const isRunning = !isOffline && sess.run_state === \"running\""),
            "offline sessions must disable prompt/send and hide cancel even when stale running"
        );

        let stream_start = script
            .find("async function runStreamLoop(")
            .expect("runStreamLoop");
        let start_stream_start = script.find("function startStream(").expect("startStream");
        let stream_fn = &script[stream_start..start_stream_start];
        assert!(
            stream_fn.contains("streamHttpAction(resp.status)")
                && stream_fn.contains("await handleUnauthorized(sentBearer)")
                && stream_fn.contains("haltStream(hubSessionId)")
                && stream_fn.contains("await refreshSessions()")
                && stream_fn.contains("sentBearerAuth(state.authMode, state.token)")
                && stream_fn.contains("throw new Error(\"HTTP \" + resp.status)")
                && stream_fn.contains("nextRetryState(retryAttempt, stable)"),
            "stream loop must classify HTTP failures, halt gone/fatal, and keep bounded backoff"
        );

        let send_start = script
            .find("async function sendPrompt()")
            .expect("sendPrompt");
        let cancel_start = script
            .find("async function cancelTurn()")
            .expect("cancelTurn");
        let listeners_start = script.find("// Event listeners").expect("event listeners");
        assert!(send_start < cancel_start && cancel_start < listeners_start);
        assert!(
            script[send_start..cancel_start].contains("isSessionOnline(sess)")
                && script[send_start..cancel_start].contains("prompt not sent"),
            "sendPrompt must reject offline sessions locally"
        );
        assert!(
            script[cancel_start..listeners_start].contains("isSessionOnline(sess)")
                && script[cancel_start..listeners_start].contains("cancel not sent"),
            "cancelTurn must reject offline sessions locally"
        );

        let offline_start = script
            .find("window.addEventListener(\"offline\"")
            .expect("offline listener");
        let online_start = script
            .find("window.addEventListener(\"online\"")
            .expect("online listener");
        let boot_start = script.find("// Boot").expect("boot block");
        assert!(offline_start < online_start && online_start < boot_start);
        let offline_listener = &script[offline_start..online_start];
        assert!(
            offline_listener.contains("stopStream()")
                && offline_listener.contains("setTranscriptNotice("),
            "offline event must stop the stream and show an offline notice"
        );
        let online_listener = &script[online_start..boot_start];
        assert!(
            online_listener.contains("refreshSessions()"),
            "online event must refresh sessions so selection restarts with its cursor"
        );
        let boot = &script[boot_start..];
        let boot_auth = boot.find("await fetchAuthMode()").expect("boot auth mode");
        let boot_timer = boot
            .find("state.pollTimer = window.setInterval(")
            .expect("boot poll timer");
        let boot_refresh = boot
            .find("await refreshSessions()")
            .expect("boot refresh sessions");
        assert!(
            boot_auth < boot_timer && boot_timer < boot_refresh,
            "boot must await fetchAuthMode, start polling only after it settles, then refreshSessions"
        );
        let refresh_start = script
            .find("async function refreshSessions()")
            .expect("refreshSessions");
        let poll_start = script
            .find("async function pollSessions()")
            .expect("pollSessions");
        let send_start = script
            .find("async function sendPrompt()")
            .expect("sendPrompt");
        assert!(refresh_start < poll_start && poll_start < send_start);
        let refresh_sessions = &script[refresh_start..poll_start];
        let ensure_pos = refresh_sessions
            .find("await ensureAuthMode()")
            .expect("ensureAuthMode");
        let refresh_pos = refresh_sessions
            .find("await refreshController.refresh()")
            .expect("refreshController.refresh");
        assert!(
            ensure_pos < refresh_pos,
            "refreshSessions must fetch unknown auth mode before data requests"
        );
        let poll_fn = &script[poll_start..send_start];
        assert!(
            poll_fn.contains("if (browserOffline())")
                && poll_fn.contains("el.authOverlay.classList.contains(\"visible\")")
                && poll_fn.contains("await refreshSessions()"),
            "pollSessions must skip offline/browser-hidden polls and refresh otherwise"
        );
        let refresh_controller_start = script
            .find("const refreshController = createSessionRefreshController")
            .expect("refresh controller");
        let refresh_block = &script[refresh_controller_start..refresh_start];
        assert!(
            refresh_block.contains("!browserOffline()"),
            "refresh error toast must be suppressed while the browser is offline"
        );
        let refresh_btn_start = script
            .find("el.refreshBtn.addEventListener(\"click\"")
            .expect("refresh button");
        let signout_start = script
            .find("el.signoutBtn.addEventListener(\"click\"")
            .expect("signout handler");
        let refresh_btn = &script[refresh_btn_start..signout_start];
        assert!(
            refresh_btn.contains("clearStreamHalt()") && refresh_btn.contains("refreshSessions()"),
            "manual refresh must clear a halted stream before refreshing"
        );
    }

    #[test]
    fn pwa_auth_and_offline_helpers_execute_under_node() {
        let core_script = extract_pwa_script(HUB_PWA_HTML, "hrdr-stream-core");
        let harness = r##"
const assert = require("assert");
const core = globalThis.__hrdrHubStreamCore;
assert.ok(core, "hrdr stream core global missing");
const E1 = "0123456789abcdef0123456789abcdef";

assert.strictEqual(core.parseAuthMode('{"mode":"bearer"}'), "bearer");
assert.strictEqual(core.parseAuthMode('{"mode":"tailscale"}'), "tailscale");
for (const invalid of [
  null,
  undefined,
  "",
  "null",
  "{}",
  "[]",
  '"bearer"',
  '{"mode":"Bearer"}',
  '{"mode":"other"}',
  '{"mode":1}',
  '{"mode":true}',
  '{"mode":["bearer"]}',
  "{not json",
  '{"mode":"bearer"',
  { mode: "bearer" }
]) {
  assert.strictEqual(core.parseAuthMode(invalid), null, "parseAuthMode accepted " + String(invalid));
}

const TAILSCALE_UI = {
  kind: "tailscale",
  tokenForm: false,
  signout: false,
  retry: true,
  clearStoredToken: true
};
const BEARER_NO_TOKEN = {
  kind: "bearer",
  tokenForm: true,
  signout: false,
  retry: false,
  clearStoredToken: false
};
const BEARER_TOKEN = {
  kind: "bearer",
  tokenForm: true,
  signout: true,
  retry: false,
  clearStoredToken: false
};
const UNKNOWN_UI = {
  kind: "unknown",
  tokenForm: false,
  signout: false,
  retry: true,
  clearStoredToken: false
};
assert.deepStrictEqual(core.authUiState("tailscale", true), TAILSCALE_UI);
assert.deepStrictEqual(core.authUiState("tailscale", false), TAILSCALE_UI);
assert.deepStrictEqual(core.authUiState("bearer", false), BEARER_NO_TOKEN);
assert.deepStrictEqual(core.authUiState("bearer", true), BEARER_TOKEN);
assert.deepStrictEqual(core.authUiState("bearer", ""), BEARER_NO_TOKEN);
assert.deepStrictEqual(core.authUiState("unknown", true), UNKNOWN_UI);
assert.deepStrictEqual(core.authUiState(null, true), UNKNOWN_UI);
assert.deepStrictEqual(core.authUiState("other", false), UNKNOWN_UI);

assert.strictEqual(core.sentBearerAuth("bearer", "tok"), true);
assert.strictEqual(core.sentBearerAuth("bearer", "  tok  "), true);
assert.strictEqual(core.sentBearerAuth("bearer", ""), false);
assert.strictEqual(core.sentBearerAuth("bearer", "   "), false);
assert.strictEqual(core.sentBearerAuth("bearer", null), false);
assert.strictEqual(core.sentBearerAuth("tailscale", "tok"), false);
assert.strictEqual(core.sentBearerAuth("unknown", "tok"), false);
assert.strictEqual(
  core.authFailureMessage("bearer", "tok", true),
  "Invalid or expired bearer token."
);
assert.strictEqual(core.authFailureMessage("bearer", "tok", false), "");
assert.strictEqual(core.authFailureMessage("bearer", "", true), "");
assert.strictEqual(core.authFailureMessage("unknown", "tok", false), "");
assert.strictEqual(core.authFailureMessage("unknown", "tok", true), "");
assert.ok(core.authFailureMessage("tailscale", "", false).includes("Tailscale"));
assert.ok(core.authFailureMessage("tailscale", "", true).includes("Tailscale"));

const extra = { Accept: "text/event-stream", Authorization: "Bearer stale" };
const bearerHeaders = core.buildAuthHeaders("bearer", "tok", extra);
assert.strictEqual(bearerHeaders.Authorization, "Bearer tok");
assert.strictEqual(bearerHeaders.Accept, "text/event-stream");
assert.strictEqual(extra.Authorization, "Bearer stale", "extra must not be mutated");
assert.notStrictEqual(bearerHeaders, extra);
for (const [mode, token] of [
  ["tailscale", "tok"],
  ["unknown", "tok"],
  ["bearer", ""],
  ["bearer", "   "],
  ["bearer", null],
  ["bearer", undefined]
]) {
  const headers = core.buildAuthHeaders(mode, token, {
    Accept: "text/event-stream",
    Authorization: "Bearer stale",
    authorization: "Bearer stale2"
  });
  assert.strictEqual(
    headers.Authorization,
    undefined,
    `Authorization must not be sent for ${mode}/${String(token)}`
  );
  assert.strictEqual(headers.authorization, undefined);
  assert.strictEqual(headers.Accept, "text/event-stream");
}
assert.deepStrictEqual(core.buildAuthHeaders("tailscale", "tok", { "Last-Event-ID": E1 + ":7" }), {
  "Last-Event-ID": E1 + ":7"
});
const composed = core.buildAuthHeaders(
  "bearer",
  "tok",
  core.buildStreamHeaders({ Accept: "text/event-stream" }, E1 + ":7")
);
assert.deepStrictEqual(composed, {
  Accept: "text/event-stream",
  "Last-Event-ID": E1 + ":7",
  Authorization: "Bearer tok"
});
assert.deepStrictEqual(
  core.buildStreamHeaders(
    core.buildAuthHeaders("bearer", "tok", { Accept: "text/event-stream" }),
    E1 + ":7"
  ),
  composed
);
assert.deepStrictEqual(
  core.buildStreamHeaders(
    core.buildAuthHeaders("tailscale", "tok", { Accept: "text/event-stream" }),
    E1 + ":7"
  ),
  { Accept: "text/event-stream", "Last-Event-ID": E1 + ":7" }
);

assert.strictEqual(core.isSessionOnline({ connected: true, run_state: "idle" }), true);
assert.strictEqual(core.isSessionOnline({ connected: true, run_state: "running" }), true);
assert.strictEqual(core.isSessionOnline({ connected: true, run_state: "waiting_ask" }), true);
assert.strictEqual(core.isSessionOnline({ connected: true, run_state: "offline" }), false);
assert.strictEqual(core.isSessionOnline({ connected: false, run_state: "idle" }), false);
assert.strictEqual(core.isSessionOnline({ run_state: "idle" }), false);
assert.strictEqual(core.isSessionOnline(null), false);
assert.strictEqual(core.isSessionOnline(undefined), false);

const aOnline = { hub_session_id: "hs_a", connected: true, run_state: "idle" };
const bOnline = { hub_session_id: "hs_b", connected: true, run_state: "running" };
const aOffline = { hub_session_id: "hs_a", connected: false, run_state: "offline" };
const bOffline = { hub_session_id: "hs_b", connected: true, run_state: "offline" };

assert.deepStrictEqual(core.planSelection([], null, false), {
  selectedId: null,
  session: null,
  changed: false,
  action: "clear"
});
assert.deepStrictEqual(core.planSelection([], "hs_a", true), {
  selectedId: null,
  session: null,
  changed: true,
  action: "clear"
});
const keep = core.planSelection([aOnline, bOnline], "hs_a", true);
assert.strictEqual(keep.selectedId, "hs_a");
assert.strictEqual(keep.session, aOnline);
assert.strictEqual(keep.changed, false);
assert.strictEqual(keep.action, "keep");
const restart = core.planSelection([aOnline], "hs_a", false);
assert.strictEqual(restart.selectedId, "hs_a");
assert.strictEqual(restart.session, aOnline);
assert.strictEqual(restart.changed, false);
assert.strictEqual(restart.action, "start");
const preservedOffline = core.planSelection([aOffline, bOnline], "hs_a", true);
assert.strictEqual(preservedOffline.selectedId, "hs_a");
assert.strictEqual(preservedOffline.session, aOffline);
assert.strictEqual(preservedOffline.changed, false);
assert.strictEqual(preservedOffline.action, "offline");
const preservedOfflineStopped = core.planSelection([aOffline, bOnline], "hs_a", false);
assert.strictEqual(preservedOfflineStopped.selectedId, "hs_a");
assert.strictEqual(preservedOfflineStopped.action, "offline");
assert.strictEqual(preservedOfflineStopped.changed, false);
const fallbackOnline = core.planSelection([aOffline, bOnline], "hs_missing", true);
assert.strictEqual(fallbackOnline.selectedId, "hs_b");
assert.strictEqual(fallbackOnline.session, bOnline);
assert.strictEqual(fallbackOnline.changed, true);
assert.strictEqual(fallbackOnline.action, "start");
const fallbackNoSelection = core.planSelection([aOffline, bOnline], null, true);
assert.strictEqual(fallbackNoSelection.selectedId, "hs_b");
assert.strictEqual(fallbackNoSelection.changed, true);
assert.strictEqual(fallbackNoSelection.action, "start");
const fallbackAllOffline = core.planSelection([aOffline, bOffline], "hs_missing", true);
assert.strictEqual(fallbackAllOffline.selectedId, "hs_a");
assert.strictEqual(fallbackAllOffline.session, aOffline);
assert.strictEqual(fallbackAllOffline.changed, true);
assert.strictEqual(fallbackAllOffline.action, "offline");
const fallbackAllOfflineNull = core.planSelection([aOffline], null, false);
assert.strictEqual(fallbackAllOfflineNull.selectedId, "hs_a");
assert.strictEqual(fallbackAllOfflineNull.changed, true);
assert.strictEqual(fallbackAllOfflineNull.action, "offline");
const haltedActive = core.planSelection([aOnline, bOnline], "hs_a", true, "hs_a");
assert.strictEqual(haltedActive.selectedId, "hs_a");
assert.strictEqual(haltedActive.session, aOnline);
assert.strictEqual(haltedActive.changed, false);
assert.strictEqual(haltedActive.action, "halted");
const haltedStopped = core.planSelection([aOnline, bOnline], "hs_a", false, "hs_a");
assert.strictEqual(haltedStopped.action, "halted");
assert.strictEqual(haltedStopped.changed, false);
const haltedOther = core.planSelection([aOnline, bOnline], "hs_a", false, "hs_b");
assert.strictEqual(haltedOther.action, "start");
const haltedFallback = core.planSelection([aOffline, bOnline], "hs_missing", true, "hs_missing");
assert.strictEqual(haltedFallback.selectedId, "hs_b");
assert.strictEqual(haltedFallback.changed, true);
assert.strictEqual(haltedFallback.action, "start");
const haltedOffline = core.planSelection([aOffline], "hs_a", false, "hs_a");
assert.strictEqual(haltedOffline.action, "offline");

assert.strictEqual(core.streamHttpAction(401), "unauthorized");
assert.strictEqual(core.streamHttpAction(404), "gone");
for (const status of [400, 403, 405, 409, 410, 422, 499]) {
  assert.strictEqual(core.streamHttpAction(status), "fatal", "status " + status);
}
for (const status of [408, 429, 500, 502, 503, 504, 0, 200]) {
  assert.strictEqual(core.streamHttpAction(status), "retry", "status " + status);
}

const cursorState = { streamEpoch: E1, lastSeq: 7, lastEventId: E1 + ":7" };
assert.strictEqual(core.clearStreamCursor(cursorState), cursorState);
assert.deepStrictEqual(cursorState, { streamEpoch: "", lastSeq: 0, lastEventId: null });

console.log("hrdr-auth-offline-tests: passed");
"##;
        let script = format!("{core_script}\n{harness}");
        run_node_script(
            &script,
            "hrdr-auth-offline-tests: passed",
            "PWA auth/offline helpers",
        );
    }

    #[test]
    fn pwa_halted_stream_does_not_restart_on_poll_until_manual_refresh() {
        let core_script = extract_pwa_script(HUB_PWA_HTML, "hrdr-stream-core");
        let main_script = extract_pwa_main_script(HUB_PWA_HTML);
        let core_literal = serde_json::to_string(&core_script).expect("serialize core script");
        let main_literal = serde_json::to_string(main_script).expect("serialize main script");
        let harness = r##"
const assert = require("assert");
const vm = require("vm");
const coreSource = __CORE_SOURCE__;
const mainSource = __MAIN_SOURCE__;

function makeClassList() {
  const classes = new Set();
  return {
    add(...names) {
      for (const name of names) classes.add(name);
    },
    remove(...names) {
      for (const name of names) classes.delete(name);
    },
    contains(name) {
      return classes.has(name);
    },
    toggle(name, force) {
      if (force === undefined) {
        if (classes.has(name)) classes.delete(name);
        else classes.add(name);
      } else if (force) {
        classes.add(name);
      } else {
        classes.delete(name);
      }
    }
  };
}

function makeElement(id) {
  const listeners = new Map();
  const node = {
    id: id || "",
    style: {},
    classList: makeClassList(),
    children: [],
    parentNode: null,
    dataset: {},
    textContent: "",
    className: "",
    value: "",
    disabled: false,
    checked: false,
    hidden: false,
    required: false,
    title: "",
    scrollHeight: 0,
    scrollTop: 0,
    clientHeight: 0,
    listeners,
    addEventListener(type, fn) {
      listeners.set(type, fn);
    },
    appendChild(child) {
      child.parentNode = this;
      this.children.push(child);
      return child;
    },
    removeChild(child) {
      const index = this.children.indexOf(child);
      if (index >= 0) this.children.splice(index, 1);
      child.parentNode = null;
      return child;
    },
    get firstChild() {
      return this.children[0] || null;
    },
    focus() {}
  };
  return node;
}

async function settleTicks(count) {
  for (let i = 0; i < count; i += 1) {
    await new Promise((resolve) => setImmediate(resolve));
  }
}

async function waitFor(predicate, label) {
  for (let i = 0; i < 200; i += 1) {
    if (predicate()) return;
    await new Promise((resolve) => setImmediate(resolve));
  }
  assert.fail("timed out waiting for " + label);
}

function sampleSessions() {
  return [
    {
      hub_session_id: "hs_a",
      session_id: "sess-a",
      session_name: "session a",
      machine: "machine-a",
      node_fingerprint: "sha256:test",
      connected: true,
      run_state: "idle",
      provider: "provider",
      model: "model",
      cwd: "/tmp"
    }
  ];
}

function createRuntime(fetchImpl, options) {
  const opts = options || {};
  const elements = new Map();
  for (const id of [
    "drawer-backdrop",
    "sidebar",
    "refresh-btn",
    "signout-btn",
    "session-list",
    "menu-btn",
    "active-dot",
    "active-title",
    "active-sub",
    "stream-badge",
    "cancel-btn",
    "transcript",
    "toast",
    "composer-form",
    "prompt-input",
    "steer-toggle",
    "send-btn",
    "auth-overlay",
    "auth-form",
    "auth-title",
    "auth-description",
    "auth-token-fields",
    "auth-token-input",
    "auth-error",
    "auth-connect-btn",
    "auth-retry-btn"
  ]) {
    elements.set(id, makeElement(id));
  }
  const document = {
    getElementById(id) {
      return elements.get(id) || null;
    },
    createElement() {
      return makeElement("");
    }
  };
  const storage = new Map();
  if (opts.token) {
    storage.set("hrdr_hub_token", opts.token);
  }
  const sessionStorage = {
    getItem(key) {
      return storage.has(key) ? storage.get(key) : null;
    },
    setItem(key, value) {
      storage.set(key, String(value));
    },
    removeItem(key) {
      storage.delete(key);
    }
  };
  let pollFn = null;
  const window = {
    addEventListener() {},
    setInterval(fn) {
      pollFn = fn;
      return 1;
    }
  };
  const navigator = { onLine: true };
  const sandbox = {
    console,
    document,
    sessionStorage,
    window,
    navigator,
    fetch: fetchImpl,
    AbortController,
    TextDecoder,
    setTimeout,
    clearTimeout,
    setImmediate
  };
  sandbox.globalThis = sandbox;
  vm.runInNewContext(coreSource, sandbox);
  vm.runInNewContext(mainSource, sandbox);
  return {
    elements,
    document,
    sessionStorage,
    storage,
    window,
    navigator,
    sandbox,
    getPollFn() {
      return pollFn;
    }
  };
}

async function runScenario(httpStatus) {
  const sessions = sampleSessions();
  let streamFetches = 0;
  const fetchImpl = async (path) => {
    if (path === "/api/auth") {
      return { ok: true, status: 200, text: async () => '{"mode":"bearer"}' };
    }
    if (path === "/api/sessions") {
      return {
        ok: true,
        status: 200,
        json: async () => sessions.map((sess) => Object.assign({}, sess))
      };
    }
    if (path.startsWith("/api/sessions/") && path.endsWith("/stream")) {
      streamFetches += 1;
      return { ok: false, status: httpStatus, body: null };
    }
    throw new Error("unexpected fetch " + path);
  };
  const runtime = createRuntime(fetchImpl);

  await waitFor(() => runtime.getPollFn() !== null, "boot poll timer");
  await waitFor(() => streamFetches >= 1, "initial stream request");
  await settleTicks(20);
  assert.strictEqual(
    streamFetches,
    1,
    "initial stream request count for status " + httpStatus
  );

  runtime.getPollFn()();
  await settleTicks(20);
  assert.strictEqual(
    streamFetches,
    1,
    "poll refresh must not restart a halted stream after HTTP " + httpStatus
  );

  const refreshHandler = runtime.elements.get("refresh-btn").listeners.get("click");
  assert.strictEqual(typeof refreshHandler, "function", "refresh listener missing");
  refreshHandler();
  await waitFor(() => streamFetches >= 2, "manual refresh stream restart");
  await settleTicks(20);
  assert.strictEqual(
    streamFetches,
    2,
    "manual refresh must restart the halted stream once after HTTP " + httpStatus
  );
}

async function runAuthRecoveryScenario() {
  const sessions = sampleSessions();
  let authFetches = 0;
  const sessionRequests = [];
  let streamFetches = 0;
  const fetchImpl = async (path, options) => {
    if (path === "/api/auth") {
      authFetches += 1;
      if (authFetches === 1) {
        throw new Error("auth metadata unavailable");
      }
      return { ok: true, status: 200, text: async () => '{"mode":"bearer"}' };
    }
    if (path === "/api/sessions") {
      sessionRequests.push(
        options && options.headers ? Object.assign({}, options.headers) : {}
      );
      return {
        ok: true,
        status: 200,
        json: async () => sessions.map((sess) => Object.assign({}, sess))
      };
    }
    if (path.startsWith("/api/sessions/") && path.endsWith("/stream")) {
      streamFetches += 1;
      return { ok: false, status: 404, body: null };
    }
    throw new Error("unexpected fetch " + path);
  };
  const runtime = createRuntime(fetchImpl, { token: "valid-stored-token" });

  await waitFor(() => runtime.getPollFn() !== null, "poll timer after auth failure");
  await waitFor(() => streamFetches >= 1, "recovered stream request");
  await settleTicks(20);
  assert.strictEqual(authFetches, 2, "auth mode must be fetched before data recovery");
  assert.ok(sessionRequests.length >= 1, "sessions must load after auth mode recovers");
  assert.strictEqual(
    sessionRequests[0].Authorization,
    "Bearer valid-stored-token",
    "recovered bearer auth must send the stored token"
  );
  assert.strictEqual(runtime.elements.get("auth-error").textContent, "");
  assert.strictEqual(
    runtime.elements.get("auth-overlay").classList.contains("visible"),
    false,
    "successful recovery must not open the auth modal"
  );
}

async function runUnauthorizedWithoutBearerScenario() {
  let authFetches = 0;
  const sessionRequests = [];
  const fetchImpl = async (path, options) => {
    if (path === "/api/auth") {
      authFetches += 1;
      if (authFetches <= 2) {
        throw new Error("auth metadata unavailable");
      }
      return { ok: true, status: 200, text: async () => '{"mode":"bearer"}' };
    }
    if (path === "/api/sessions") {
      sessionRequests.push(
        options && options.headers ? Object.assign({}, options.headers) : {}
      );
      return { ok: false, status: 401, body: null };
    }
    throw new Error("unexpected fetch " + path);
  };
  const runtime = createRuntime(fetchImpl, { token: "valid-stored-token" });

  await waitFor(
    () => runtime.elements.get("auth-overlay").classList.contains("visible"),
    "auth modal after unauthenticated 401"
  );
  await settleTicks(20);
  assert.strictEqual(authFetches, 3, "401 must force a fresh auth mode fetch");
  assert.ok(sessionRequests.length >= 1, "data request attempted");
  assert.strictEqual(
    sessionRequests[0].Authorization,
    undefined,
    "401 request must have been sent without Authorization"
  );
  const errorText = runtime.elements.get("auth-error").textContent;
  assert.strictEqual(errorText, "", "must not show an invalid-token error: " + errorText);
  assert.strictEqual(
    runtime.elements.get("auth-title").textContent,
    "Sign in to hrdr hub"
  );
  assert.strictEqual(
    runtime.elements.get("auth-token-fields").hidden,
    false,
    "bearer mode must show the token form after refetching auth mode"
  );
}

(async () => {
  await runAuthRecoveryScenario();
  await runUnauthorizedWithoutBearerScenario();
  for (const status of [404, 400, 403]) {
    await runScenario(status);
  }
  console.log("hrdr-hub-runtime-tests: passed");
})().catch((err) => {
  console.error(err);
  process.exit(1);
});
"##;
        let script = harness
            .replace("__CORE_SOURCE__", &core_literal)
            .replace("__MAIN_SOURCE__", &main_literal);
        assert!(
            script.len() > 32_767,
            "runtime harness must exceed the Windows command-line limit to exercise stdin piping"
        );
        run_node_script(&script, "hrdr-hub-runtime-tests: passed", "PWA hub runtime");
    }

    #[test]
    fn pwa_service_worker_caches_shell_only_and_bypasses_api_and_auth() {
        let sw_source = serde_json::to_string(HUB_SW_JS).expect("serialize sw.js");
        let harness = r##"
const assert = require("assert");
const vm = require("vm");
const swSource = __SW_SOURCE__;
const ORIGIN = "https://hub.example";
const SHELL_PATHS = ["/", "/index.html", "/manifest.webmanifest", "/icon-192.png", "/icon-512.png"];

function makeResponse(body, options) {
  const opts = options || {};
  return {
    ok: opts.ok !== undefined ? opts.ok : true,
    status: opts.status !== undefined ? opts.status : 200,
    type: opts.type !== undefined ? opts.type : "basic",
    url: opts.url !== undefined ? opts.url : "",
    body: body,
    clone() {
      return makeResponse(body, opts);
    }
  };
}

function makeRequest(url, options) {
  const opts = options || {};
  const headers = new Map();
  for (const [name, value] of Object.entries(opts.headers || {})) {
    headers.set(String(name).toLowerCase(), String(value));
  }
  return {
    url: url,
    method: opts.method || "GET",
    headers: {
      has(name) {
        return headers.has(String(name).toLowerCase());
      },
      get(name) {
        return headers.get(String(name).toLowerCase());
      }
    }
  };
}

function createSwRuntime() {
  const listeners = new Map();
  const fetchCalls = [];
  const cacheStores = new Map();
  const deleteCalls = [];
  let skipWaitingCalls = 0;
  let claimCalls = 0;
  let nextFetch = async () => makeResponse("network");
  const cacheObject = (name) => {
    if (!cacheStores.has(name)) {
      cacheStores.set(name, new Map());
    }
    const store = cacheStores.get(name);
    return {
      async addAll(urls) {
        for (const url of urls) {
          store.set(url, makeResponse("precached"));
        }
      },
      async put(key, response) {
        store.set(key, response);
      },
      async match(key) {
        return store.get(key);
      }
    };
  };
  const caches = {
    async open(name) {
      return cacheObject(name);
    },
    async keys() {
      return Array.from(cacheStores.keys());
    },
    async delete(name) {
      deleteCalls.push(name);
      return cacheStores.delete(name);
    }
  };
  const self = {
    location: { origin: ORIGIN },
    addEventListener(type, handler) {
      listeners.set(type, handler);
    },
    async skipWaiting() {
      skipWaitingCalls += 1;
    },
    clients: {
      async claim() {
        claimCalls += 1;
      }
    }
  };
  const sandbox = {
    self,
    caches,
    fetch: async (request) => {
      fetchCalls.push(request);
      return nextFetch(request);
    },
    URL,
    Promise,
    console
  };
  sandbox.globalThis = sandbox;
  vm.runInNewContext(swSource, sandbox);
  return {
    self,
    caches,
    listeners,
    fetchCalls,
    cacheStores,
    deleteCalls,
    setFetch(fn) {
      nextFetch = fn;
    },
    counts() {
      return { skipWaiting: skipWaitingCalls, claim: claimCalls };
    }
  };
}

async function dispatchLifecycle(runtime, type) {
  const handler = runtime.listeners.get(type);
  assert.strictEqual(typeof handler, "function", "missing " + type + " listener");
  const waits = [];
  handler({
    waitUntil(promise) {
      waits.push(promise);
    }
  });
  await Promise.all(waits);
}

async function dispatchFetch(runtime, request) {
  const handler = runtime.listeners.get("fetch");
  assert.strictEqual(typeof handler, "function", "missing fetch listener");
  let responded = false;
  let responsePromise = null;
  handler({
    request,
    respondWith(promise) {
      responded = true;
      responsePromise = Promise.resolve(promise);
    }
  });
  return { responded, responsePromise };
}

async function main() {
  const runtime = createSwRuntime();
  await dispatchLifecycle(runtime, "install");
  const store = runtime.cacheStores.get("hrdr-hub-shell-v1");
  assert.ok(store, "install must open hrdr-hub-shell-v1");
  assert.deepStrictEqual(
    Array.from(store.keys()).sort(),
    SHELL_PATHS.map((path) => ORIGIN + path).sort()
  );
  assert.strictEqual(runtime.counts().skipWaiting, 1, "install must call skipWaiting");

  runtime.cacheStores.set("hrdr-hub-shell-v0", new Map());
  runtime.cacheStores.set("unrelated-cache", new Map());
  await dispatchLifecycle(runtime, "activate");
  assert.strictEqual(
    runtime.cacheStores.has("hrdr-hub-shell-v0"),
    false,
    "activate must delete older hrdr-hub-shell-* caches"
  );
  assert.strictEqual(
    runtime.cacheStores.has("unrelated-cache"),
    true,
    "activate must preserve unrelated caches"
  );
  assert.strictEqual(runtime.cacheStores.has("hrdr-hub-shell-v1"), true);
  assert.strictEqual(runtime.counts().claim, 1, "activate must claim clients");

  runtime.setFetch(async () => makeResponse("network-root", { url: ORIGIN + "/" }));
  const rootFetch = await dispatchFetch(runtime, makeRequest(ORIGIN + "/?ignored=1"));
  assert.strictEqual(rootFetch.responded, true);
  assert.strictEqual((await rootFetch.responsePromise).body, "network-root");
  assert.strictEqual(store.has(ORIGIN + "/"), true, "query must be stripped from cache key");
  assert.strictEqual(store.has(ORIGIN + "/?ignored=1"), false);
  assert.strictEqual(store.get(ORIGIN + "/").body, "network-root");

  runtime.setFetch(async () => makeResponse("network-icon", { url: ORIGIN + "/icon-512.png" }));
  const iconFetch = await dispatchFetch(runtime, makeRequest(ORIGIN + "/icon-512.png"));
  assert.strictEqual(iconFetch.responded, true);
  assert.strictEqual((await iconFetch.responsePromise).body, "network-icon");
  assert.strictEqual(store.get(ORIGIN + "/icon-512.png").body, "network-icon");

  runtime.setFetch(async () => {
    throw new Error("offline");
  });
  const offlineFetch = await dispatchFetch(runtime, makeRequest(ORIGIN + "/"));
  assert.strictEqual(offlineFetch.responded, true);
  assert.strictEqual((await offlineFetch.responsePromise).body, "network-root");

  const manifestKey = ORIGIN + "/manifest.webmanifest";
  const beforeManifest = store.get(manifestKey);
  for (const [status, type] of [
    [401, "basic"],
    [404, "basic"],
    [500, "basic"],
    [200, "opaque"]
  ]) {
    runtime.setFetch(async () =>
      makeResponse("bad-" + status + "-" + type, {
        ok: status === 200,
        status: status,
        type: type,
        url: manifestKey
      })
    );
    const result = await dispatchFetch(runtime, makeRequest(manifestKey));
    assert.strictEqual(result.responded, true);
    const response = await result.responsePromise;
    assert.strictEqual(response.status, status);
    assert.strictEqual(
      store.get(manifestKey),
      beforeManifest,
      "must not cache " + status + "/" + type
    );
  }

  const bypassCases = [
    makeRequest(ORIGIN + "/api/sessions"),
    makeRequest(ORIGIN + "/api/auth"),
    makeRequest(ORIGIN + "/api/sessions/hs_fake/stream", {
      headers: { Accept: "text/event-stream" }
    }),
    makeRequest(ORIGIN + "/", { method: "POST" }),
    makeRequest("https://elsewhere.example/"),
    makeRequest(ORIGIN + "/", { headers: { Authorization: "Bearer secret" } }),
    makeRequest(ORIGIN + "/", { headers: { "Tailscale-User-Login": "alice@example.com" } }),
    makeRequest(ORIGIN + "/sw.js"),
    makeRequest(ORIGIN + "/not-in-shell")
  ];
  const fetchCountBefore = runtime.fetchCalls.length;
  const cacheKeysBefore = Array.from(store.keys()).sort();
  for (const request of bypassCases) {
    runtime.setFetch(async () => {
      throw new Error("bypassed request must not fetch");
    });
    const result = await dispatchFetch(runtime, request);
    assert.strictEqual(
      result.responded,
      false,
      "must not intercept " + request.method + " " + request.url
    );
    assert.strictEqual(result.responsePromise, null);
  }
  assert.strictEqual(
    runtime.fetchCalls.length,
    fetchCountBefore,
    "bypassed requests must not call fetch"
  );
  assert.deepStrictEqual(
    Array.from(store.keys()).sort(),
    cacheKeysBefore,
    "bypassed requests must not write cache"
  );
  console.log("hrdr-service-worker-tests: passed");
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
"##;
        let script = harness.replace("__SW_SOURCE__", &sw_source);
        run_node_script(
            &script,
            "hrdr-service-worker-tests: passed",
            "PWA service worker",
        );
    }

    #[test]
    fn pwa_stream_core_parser_and_envelope_filter_execute_under_node() {
        let core_script = extract_pwa_script(HUB_PWA_HTML, "hrdr-stream-core");
        let harness = r##"
const assert = require("assert");
const core = globalThis.__hrdrHubStreamCore;
assert.ok(core, "hrdr stream core global missing");
const encoder = new TextEncoder();
const E1 = "0123456789abcdef0123456789abcdef";
const E2 = "fedcba9876543210fedcba9876543210";

function collect(chunks) {
  const out = [];
  const parser = core.createSseParser((evt) => out.push(evt));
  for (const chunk of chunks) {
    parser.push(chunk);
  }
  parser.finish();
  return out;
}
function bytes(text) {
  return encoder.encode(text);
}
function newState() {
  return { streamEpoch: "", lastSeq: 0, lastEventId: null };
}
function envJson(epoch, seq, kind) {
  return JSON.stringify({
    seq: seq,
    stream_epoch: epoch,
    ts: 1,
    session_id: "sess",
    event: { kind: kind },
    truncated: false
  });
}

// Partial chunks split a line and multiple events arrive in one byte stream.
const twoEvents = bytes('data: {"seq":1}\n\ndata: {"seq":2}\n\n');
const smallChunks = [];
for (let i = 0; i < twoEvents.length; i += 3) {
  smallChunks.push(twoEvents.slice(i, i + 3));
}
assert.deepStrictEqual(collect(smallChunks), [
  { id: null, event: "message", data: '{"seq":1}' },
  { id: null, event: "message", data: '{"seq":2}' }
]);

// Multibyte UTF-8 split across byte chunks decodes correctly.
const utf8Chunks = [];
const utf8Bytes = bytes('data: {"seq":1,"text":"café 🚀"}\n\n');
for (let i = 0; i < utf8Bytes.length; i += 1) {
  utf8Chunks.push(utf8Bytes.slice(i, i + 1));
}
assert.deepStrictEqual(collect(utf8Chunks), [
  { id: null, event: "message", data: '{"seq":1,"text":"café 🚀"}' }
]);

// CRLF delimiters are accepted.
assert.deepStrictEqual(collect([bytes('data: {"seq":1}\r\n\r\n')]), [
  { id: null, event: "message", data: '{"seq":1}' }
]);

// Multi-line data is joined; comments are ignored; id and event are dispatched.
assert.deepStrictEqual(
  collect([bytes(": keepalive\nid: " + E1 + ":7\nevent: message\ndata: line1\ndata: line2\n\n")]),
  [{ id: E1 + ":7", event: "message", data: "line1\nline2" }]
);

// Control events dispatch with their own event type and no id.
assert.deepStrictEqual(
  collect([
    bytes(
      'event: hrdr-control\ndata: {"type":"gap","stream_epoch":"' +
        E1 +
        '","from_seq":2,"to_seq":4}\n\n'
    )
  ]),
  [
    {
      id: null,
      event: "hrdr-control",
      data: '{"type":"gap","stream_epoch":"' + E1 + '","from_seq":2,"to_seq":4}'
    }
  ]
);

// EOF flush emits a trailing event without a final blank line.
assert.deepStrictEqual(collect([bytes("data: tail")]), [
  { id: null, event: "message", data: "tail" }
]);
assert.deepStrictEqual(collect([bytes("data: tail\n")]), [
  { id: null, event: "message", data: "tail" }
]);

// Malformed JSON and structurally invalid envelopes are ignored.
const state = newState();
const rendered = [];
const render = (ev) => rendered.push(ev.kind);
assert.strictEqual(core.applyStreamEnvelope("{not json", state, render), false);
assert.strictEqual(state.lastSeq, 0);
assert.deepStrictEqual(rendered, []);

for (const raw of [
  "null",
  "42",
  '"text"',
  "true",
  "[]",
  "{}",
  '{"seq":1,"event":{"kind":"no-epoch"}}',
  '{"stream_epoch":"' + E1 + '","event":{"kind":"no-seq"}}',
  '{"stream_epoch":"' + E1 + '","seq":0,"event":{"kind":"zero"}}',
  '{"stream_epoch":"' + E1 + '","seq":2.5,"event":{"kind":"float"}}'
]) {
  assert.strictEqual(
    core.applyStreamEnvelope(raw, state, render),
    false,
    `non-object/malformed envelope accepted: ${raw}`
  );
}
assert.strictEqual(state.lastSeq, 0);
assert.deepStrictEqual(rendered, []);
const floatState = newState();
assert.strictEqual(
  core.applyStreamEnvelope(envJson(E1, 1.5, "float"), floatState, render, E1 + ":1"),
  false
);
assert.strictEqual(floatState.lastSeq, 0);
assert.strictEqual(floatState.lastEventId, null);
assert.deepStrictEqual(rendered, []);

// Epoch-aware dedupe: duplicates and old seqs are filtered; a new epoch resets.
assert.strictEqual(core.applyStreamEnvelope(envJson(E1, 2, "one"), state, render, E1 + ":2"), true);
assert.strictEqual(state.streamEpoch, E1);
assert.strictEqual(state.lastSeq, 2);
assert.strictEqual(state.lastEventId, E1 + ":2");
assert.strictEqual(core.applyStreamEnvelope(envJson(E1, 2, "dup"), state, render, E1 + ":2"), false);
assert.strictEqual(core.applyStreamEnvelope(envJson(E1, 1, "old"), state, render, E1 + ":1"), false);
assert.strictEqual(core.applyStreamEnvelope(envJson(E1, 3, "three"), state, render, E1 + ":3"), true);
assert.strictEqual(state.lastSeq, 3);
assert.strictEqual(state.lastEventId, E1 + ":3");
assert.strictEqual(core.applyStreamEnvelope(envJson(E2, 1, "epoch2-one"), state, render, E2 + ":1"), true);
assert.strictEqual(state.streamEpoch, E2);
assert.strictEqual(state.lastSeq, 1);
assert.strictEqual(state.lastEventId, E2 + ":1");
// An invalid SSE id falls back to the envelope's own cursor.
assert.strictEqual(core.applyStreamEnvelope(envJson(E2, 2, "epoch2-two"), state, render, "bogus"), true);
assert.strictEqual(state.lastEventId, E2 + ":2");
// Only an SSE id that strictly equals the derived cursor is stored.
const mismatchState = newState();
assert.strictEqual(
  core.applyStreamEnvelope(envJson(E1, 1, "mismatch-1"), mismatchState, render, E1 + ":9"),
  true
);
assert.strictEqual(mismatchState.lastEventId, E1 + ":1");
assert.strictEqual(
  core.applyStreamEnvelope(envJson(E1, 2, "mismatch-2"), mismatchState, render, E2 + ":2"),
  true
);
assert.strictEqual(mismatchState.lastEventId, E1 + ":2");
rendered.pop();
rendered.pop();
// Switching back to E1 resets the dedupe cursor again.
assert.strictEqual(core.applyStreamEnvelope(envJson(E1, 4, "four"), state, render, E1 + ":4"), true);
assert.strictEqual(state.lastSeq, 4);
assert.deepStrictEqual(rendered, ["one", "three", "epoch2-one", "epoch2-two", "four"]);

// Gap control reports the exact missed count without moving the cursor.
const beforeGap = state.lastEventId;
const gap = core.applyStreamControl(
  JSON.stringify({
    type: "gap",
    stream_epoch: E1,
    from_seq: 5,
    to_seq: 9,
    oldest_seq: 10,
    latest_seq: 12
  }),
  state
);
assert.deepStrictEqual(gap, { type: "gap", missed: 5, message: "missed 5 events" });
assert.strictEqual(state.lastSeq, 4);
assert.strictEqual(state.lastEventId, beforeGap);
assert.strictEqual(state.streamEpoch, E1);

// Reset control visibly resets the cursor and accepts the new epoch.
const reset = core.applyStreamControl(
  JSON.stringify({ type: "reset", stream_epoch: E2, oldest_seq: 1, latest_seq: 4 }),
  state
);
assert.strictEqual(reset.type, "reset");
assert.ok(reset.message.includes("1-4"), reset.message);
assert.ok(!reset.message.includes("beginning"), reset.message);
assert.strictEqual(state.streamEpoch, E2);
assert.strictEqual(state.lastSeq, 0);
assert.strictEqual(state.lastEventId, null);
assert.strictEqual(core.applyStreamEnvelope(envJson(E2, 1, "after-reset"), state, render, E2 + ":1"), true);
assert.strictEqual(state.lastSeq, 1);
assert.strictEqual(state.lastEventId, E2 + ":1");
const resetWithoutBounds = core.applyStreamControl(
  JSON.stringify({ type: "reset", stream_epoch: E1, oldest_seq: null, latest_seq: null }),
  newState()
);
assert.strictEqual(
  resetWithoutBounds.message,
  "stream reset; replaying from the beginning"
);
const resetLatestOnly = core.applyStreamControl(
  JSON.stringify({ type: "reset", stream_epoch: E1, oldest_seq: null, latest_seq: 4 }),
  newState()
);
assert.ok(resetLatestOnly.message.includes("4"), resetLatestOnly.message);
assert.ok(!resetLatestOnly.message.includes("beginning"), resetLatestOnly.message);

// Invalid control payloads are ignored (no string/number coercion).
for (const raw of [
  "{not json",
  "null",
  "[]",
  "{}",
  '{"type":"gap","from_seq":1,"to_seq":2}',
  '{"type":"gap","stream_epoch":"' + E1 + '","from_seq":5,"to_seq":4}',
  '{"type":"gap","stream_epoch":"' + E1 + '","from_seq":"1","to_seq":"2"}',
  '{"type":"gap","stream_epoch":"' + E1 + '","from_seq":1.5,"to_seq":2}',
  '{"type":"gap","stream_epoch":"' + E1 + '","from_seq":0,"to_seq":2}',
  '{"type":"reset"}',
  '{"type":"reset","stream_epoch":"' + E1 + '","oldest_seq":"bad"}',
  '{"type":"reset","stream_epoch":"' + E1 + '","oldest_seq":"1"}',
  '{"type":"other","stream_epoch":"' + E1 + '"}'
]) {
  assert.strictEqual(core.applyStreamControl(raw, newState()), null, `control accepted: ${raw}`);
}

// Cursor parsing is strict; headers only send a valid Last-Event-ID.
assert.deepStrictEqual(core.parseStreamCursor(E1 + ":7"), { stream_epoch: E1, seq: 7 });
for (const invalid of [
  null,
  undefined,
  "",
  E1 + ":0",
  E1 + ":07",
  E1 + ":+1",
  E1 + ":abc",
  E1,
  "abc:1",
  E1.toUpperCase() + ":1",
  "0123456789abcdef0123456789abcdef0:1"
]) {
  assert.strictEqual(core.parseStreamCursor(invalid), null, `cursor accepted: ${invalid}`);
}
const baseHeaders = { Accept: "text/event-stream" };
const resumedHeaders = core.buildStreamHeaders(baseHeaders, E1 + ":7");
assert.strictEqual(resumedHeaders.Accept, "text/event-stream");
assert.strictEqual(resumedHeaders["Last-Event-ID"], E1 + ":7");
assert.strictEqual(baseHeaders["Last-Event-ID"], undefined);
assert.deepStrictEqual(core.buildStreamHeaders(baseHeaders, null), baseHeaders);
assert.deepStrictEqual(core.buildStreamHeaders(baseHeaders, "bogus"), baseHeaders);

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
// applySessionEvent drives local session state from live hub events.
assert.strictEqual(typeof core.applySessionEvent, "function", "applySessionEvent missing");
const sess = { run_state: "idle", connected: true };
assert.strictEqual(core.applySessionEvent(sess, { kind: "turn_start" }), true);
assert.strictEqual(sess.run_state, "running");
assert.strictEqual(core.applySessionEvent(sess, { kind: "turn_start" }), false);
assert.strictEqual(sess.run_state, "running");
assert.strictEqual(
  core.applySessionEvent(sess, { kind: "status_update", run_state: "waiting_ask" }),
  true
);
assert.strictEqual(sess.run_state, "waiting_ask");
assert.strictEqual(
  core.applySessionEvent(sess, { kind: "status_update", run_state: "waiting_ask" }),
  false
);
assert.strictEqual(core.applySessionEvent(sess, { kind: "status_update", run_state: "idle" }), true);
assert.strictEqual(sess.run_state, "idle");
assert.strictEqual(
  core.applySessionEvent(sess, { kind: "ask_prompt", request_id: "r", question: "q", options: [] }),
  true
);
assert.strictEqual(sess.run_state, "waiting_ask");
assert.strictEqual(core.applySessionEvent(sess, { kind: "turn_end" }), true);
assert.strictEqual(sess.run_state, "idle");
assert.strictEqual(core.applySessionEvent(sess, { kind: "turn_end" }), false);
const offline = { run_state: "offline", connected: false };
assert.strictEqual(core.applySessionEvent(offline, { kind: "turn_end" }), false);
assert.strictEqual(offline.run_state, "offline");
const disconnected = { run_state: "running", connected: false };
assert.strictEqual(core.applySessionEvent(disconnected, { kind: "turn_end" }), false);
assert.strictEqual(disconnected.run_state, "running");
for (const [target, ev] of [
  [null, { kind: "turn_start" }],
  [sess, null],
  [sess, "turn_start"],
  [sess, { kind: "unknown" }],
  [sess, { kind: "status_update" }],
  [sess, { kind: "status_update", run_state: 42 }],
  [sess, { kind: "status_update", run_state: "" }]
]) {
  assert.strictEqual(
    core.applySessionEvent(target, ev),
    false,
    `invalid applySessionEvent input accepted: ${JSON.stringify(ev)}`
  );
}
// applyAskReplyResult: success sets running; failures and unknown sessions leave state.
const replySessions = [{ hub_session_id: "hs_reply", run_state: "waiting_ask" }];
assert.strictEqual(core.applyAskReplyResult(replySessions, "hs_reply", true), true);
assert.strictEqual(replySessions[0].run_state, "running");
assert.strictEqual(core.applyAskReplyResult(replySessions, "hs_reply", true), false);
const failedReplySessions = [{ hub_session_id: "hs_fail", run_state: "waiting_ask" }];
assert.strictEqual(core.applyAskReplyResult(failedReplySessions, "hs_fail", false), false);
assert.strictEqual(failedReplySessions[0].run_state, "waiting_ask");
assert.strictEqual(core.applyAskReplyResult(failedReplySessions, "missing", true), false);
assert.strictEqual(core.applyAskReplyResult(null, "hs_fail", true), false);

function deferred() {
  let resolve;
  let reject;
  const promise = new Promise((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}
const tick = () => new Promise((resolve) => setImmediate(resolve));

async function runRefreshCoordinatorTests() {
  // Single-flight: a second refresh coalesces onto the in-flight GET and
  // causes one follow-up fetch after it settles.
  const coalesceFirst = deferred();
  const coalesceSecond = deferred();
  const coalesceApplied = [];
  let coalesceFetches = 0;
  const coalescer = core.createSessionRefreshController(
    () => {
      coalesceFetches += 1;
      return coalesceFetches === 1 ? coalesceFirst.promise : coalesceSecond.promise;
    },
    (list) => coalesceApplied.push(list),
    () => assert.fail("coalesced refresh must not fail")
  );
  const firstRun = coalescer.refresh();
  const secondCall = coalescer.refresh();
  await tick();
  assert.strictEqual(coalesceFetches, 1, "only one GET may be in flight");
  coalesceFirst.resolve([{ hub_session_id: "hs_c", run_state: "running" }]);
  await tick();
  await tick();
  assert.strictEqual(coalesceFetches, 2, "coalesced refresh reruns once");
  coalesceSecond.resolve([{ hub_session_id: "hs_c", run_state: "idle" }]);
  await firstRun;
  await secondCall;
  assert.strictEqual(coalesceApplied.length, 2);
  assert.strictEqual(coalesceApplied[1][0].run_state, "idle");

  // Stale completion: a GET started before a local optimistic change is
  // discarded, and a fresh GET is issued instead of overwriting local state.
  const staleFirst = deferred();
  const staleSecond = deferred();
  const staleApplied = [];
  let staleFetches = 0;
  const staleCoordinator = core.createSessionRefreshController(
    () => {
      staleFetches += 1;
      return staleFetches === 1 ? staleFirst.promise : staleSecond.promise;
    },
    (list) => staleApplied.push(list),
    () => assert.fail("stale refresh must not fail")
  );
  const localSessions = [{ hub_session_id: "hs_s", run_state: "waiting_ask" }];
  const staleRun = staleCoordinator.refresh();
  await tick();
  assert.strictEqual(staleFetches, 1);
  localSessions[0].run_state = "running";
  staleCoordinator.invalidate();
  staleFirst.resolve([{ hub_session_id: "hs_s", run_state: "waiting_ask" }]);
  await tick();
  await tick();
  assert.strictEqual(staleApplied.length, 0, "stale response must not overwrite local state");
  assert.strictEqual(localSessions[0].run_state, "running");
  assert.strictEqual(staleFetches, 2, "invalidation forces one fresh fetch");
  staleSecond.resolve([{ hub_session_id: "hs_s", run_state: "running" }]);
  await staleRun;
  assert.strictEqual(staleApplied.length, 1);
  assert.strictEqual(staleApplied[0][0].run_state, "running");

  // Errors report once and do not spin.
  let failingFetches = 0;
  const failingErrors = [];
  const failing = core.createSessionRefreshController(
    async () => {
      failingFetches += 1;
      throw new Error("boom");
    },
    () => assert.fail("failed refresh must not apply"),
    (err) => failingErrors.push(err.message)
  );
  await failing.refresh();
  assert.strictEqual(failingFetches, 1);
  assert.deepStrictEqual(failingErrors, ["boom"]);
}

runRefreshCoordinatorTests()
  .then(() => {
    console.log("hrdr-stream-core-tests: passed");
  })
  .catch((err) => {
    console.error(err);
    process.exit(1);
  });
"##;
        let script = format!("{core_script}\n{harness}");
        run_node_script(&script, "hrdr-stream-core-tests: passed", "PWA stream core");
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
    fn hub_record_event_assigns_contiguous_hub_sequence_across_producer_epochs_and_ignores_duplicates()
     {
        let state = test_hub_state();
        let (hub_id, _rx) = register_test_session(&state, "sess-seq");
        let send = |epoch: &str, seq: u64, text: &str| HubEventUpload {
            seq,
            ts: seq,
            session_id: "sess-seq".to_string(),
            producer_epoch: epoch.to_string(),
            event: HubEvent::TextDelta {
                text: text.to_string(),
            },
            truncated: false,
        };

        state.record_event(send("epoch-a", 1, "a1"), &hub_id, 1);
        state.record_event(send("epoch-b", 1, "b1"), &hub_id, 1);
        state.record_event(send("epoch-a", 2, "a2"), &hub_id, 1);
        // Replayed uploads from either epoch are ignored outright.
        state.record_event(send("epoch-a", 1, "dup-a1"), &hub_id, 1);
        state.record_event(send("epoch-a", 2, "dup-a2"), &hub_id, 1);
        state.record_event(send("epoch-b", 1, "dup-b1"), &hub_id, 1);

        {
            let sessions = state.sessions.lock().unwrap();
            let record = sessions.get(&hub_id).expect("record exists");
            assert_eq!(record.next_seq, 4);
            let seqs: Vec<u64> = record.replay.iter().map(|e| e.envelope.seq).collect();
            assert_eq!(seqs, vec![1, 2, 3]);
            assert_eq!(
                record.replay[0].envelope.event,
                HubEvent::TextDelta {
                    text: "a1".to_string()
                }
            );
            assert_eq!(
                record.replay[1].envelope.event,
                HubEvent::TextDelta {
                    text: "b1".to_string()
                }
            );
            assert_eq!(
                record.replay[2].envelope.event,
                HubEvent::TextDelta {
                    text: "a2".to_string()
                }
            );
            let epoch = &record.stream_epoch;
            assert_eq!(epoch.len(), 32);
            assert!(
                epoch
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            );
            assert!(
                record
                    .replay
                    .iter()
                    .all(|e| e.envelope.stream_epoch == *epoch && !e.envelope.truncated)
            );
        }

        // A reconnecting node re-registers and replays old (epoch, seq) uploads.
        let fp = node_fingerprint(&state.install_key);
        let (tx2, _rx2) = mpsc::channel(HUB_NODE_COMMAND_QUEUE_CAPACITY);
        assert_eq!(
            state
                .register_session(sample_registration("sess-seq"), &fp, 2, tx2)
                .expect("reconnect register"),
            hub_id
        );
        state.record_event(send("epoch-a", 1, "replayed-a1"), &hub_id, 2);
        state.record_event(send("epoch-a", 2, "replayed-a2"), &hub_id, 2);
        state.record_event(send("epoch-b", 1, "replayed-b1"), &hub_id, 2);
        let sessions = state.sessions.lock().unwrap();
        let record = sessions.get(&hub_id).expect("record exists");
        assert_eq!(record.next_seq, 4);
        assert_eq!(record.replay.len(), 3);
        assert_eq!(record.replay[2].envelope.seq, 3);
        let metrics = state.snapshot_metrics();
        assert_eq!(metrics.events_accepted, 3);
        assert_eq!(metrics.events_duplicate, 6);
        assert_eq!(metrics.events_truncated, 0);
        assert_eq!(metrics.events_missing_from_producer, 0);
    }

    #[test]
    fn hub_record_event_gap_inserts_notice_before_event_and_bounds_payload() {
        let state = test_hub_state();
        let (hub_id, _rx) = register_test_session(&state, "sess-seq");
        let send = |epoch: &str, seq: u64, event: HubEvent| HubEventUpload {
            seq,
            ts: seq,
            session_id: "sess-seq".to_string(),
            producer_epoch: epoch.to_string(),
            event,
            truncated: false,
        };

        state.record_event(
            send(
                "epoch-gap",
                1,
                HubEvent::TextDelta {
                    text: "first".to_string(),
                },
            ),
            &hub_id,
            1,
        );
        let oversized = "y".repeat(crate::hub::protocol::HUB_EVENT_TEXT_MAX_BYTES * 3);
        state.record_event(
            send("epoch-gap", 4, HubEvent::TextDelta { text: oversized }),
            &hub_id,
            1,
        );
        // A brand new producer epoch starting past 1 also reports the missing prefix.
        state.record_event(
            send(
                "epoch-new",
                3,
                HubEvent::TextDelta {
                    text: "new".to_string(),
                },
            ),
            &hub_id,
            1,
        );

        let sessions = state.sessions.lock().unwrap();
        let record = sessions.get(&hub_id).expect("record exists");
        let seqs: Vec<u64> = record.replay.iter().map(|e| e.envelope.seq).collect();
        assert_eq!(seqs, vec![1, 2, 3, 4, 5]);
        assert_eq!(
            record.replay[1].envelope.event,
            HubEvent::Notice {
                message: "2 event(s) did not reach the hub".to_string()
            }
        );
        assert!(!record.replay[1].envelope.truncated);
        let HubEvent::TextDelta { text } = &record.replay[2].envelope.event else {
            panic!("expected bounded TextDelta");
        };
        assert!(record.replay[2].envelope.truncated);
        assert_eq!(text.len(), crate::hub::protocol::HUB_EVENT_TEXT_MAX_BYTES);
        assert!(text.ends_with("…[truncated]"));
        assert_eq!(
            record.replay[3].envelope.event,
            HubEvent::Notice {
                message: "2 event(s) did not reach the hub".to_string()
            }
        );
        assert_eq!(
            record.replay[4].envelope.event,
            HubEvent::TextDelta {
                text: "new".to_string()
            }
        );
        drop(sessions);
        let metrics = state.snapshot_metrics();
        assert_eq!(metrics.events_accepted, 3);
        assert_eq!(metrics.events_truncated, 1);
        assert_eq!(metrics.events_missing_from_producer, 4);
        assert_eq!(metrics.events_duplicate, 0);
    }

    #[test]
    fn hub_record_event_evicts_replay_on_byte_cap_and_skips_oversized_single_event() {
        let mut state = test_hub_state();
        state.replay_max_bytes = 1024;
        state.replay_capacity = 50;
        let (hub_id, _rx) = register_test_session(&state, "sess-seq");
        // Fixed timestamp makes each serialized envelope deterministic in size,
        // so exact retained count, bytes, and eviction delta are asserted.
        let fixed_ts_upload = |seq: u64| HubEventUpload {
            seq,
            ts: 42,
            session_id: "sess-seq".to_string(),
            producer_epoch: "epoch-bytes".to_string(),
            event: HubEvent::TextDelta {
                text: "x".repeat(120),
            },
            truncated: false,
        };
        for seq in 1..=10 {
            state.record_event(fixed_ts_upload(seq), &hub_id, 1);
        }
        let (retained_len, retained_bytes) = {
            let sessions = state.sessions.lock().unwrap();
            let record = sessions.get(&hub_id).expect("record exists");
            assert!(record.replay_bytes <= state.replay_max_bytes);
            assert_eq!(
                record.replay_bytes,
                record
                    .replay
                    .iter()
                    .map(|stored| stored.bytes)
                    .sum::<usize>()
            );
            let newest = record.replay.back().expect("newest event retained");
            let expected_json = serde_json::to_string(&newest.envelope).expect("serialize");
            assert_eq!(newest.json, expected_json);
            let seqs: Vec<u64> = record
                .replay
                .iter()
                .map(|stored| stored.envelope.seq)
                .collect();
            assert_eq!(
                seqs,
                vec![8, 9, 10],
                "expected exact byte-cap retained suffix"
            );
            assert_eq!(record.replay_bytes, 808);
            assert_eq!(record.replay.len(), 3);
            (record.replay.len(), record.replay_bytes)
        };
        let metrics_before = state.snapshot_metrics();
        assert_eq!(metrics_before.events_accepted, 10);
        assert_eq!(
            metrics_before.replay_evicted, 7,
            "expected exactly seven oldest events evicted"
        );

        // One event that alone exceeds replay_max_bytes is rejected/skipped
        // without evicting retained events or counting as accepted.
        state.record_event(
            HubEventUpload {
                seq: 11,
                ts: 42,
                session_id: "sess-seq".to_string(),
                producer_epoch: "epoch-bytes".to_string(),
                event: HubEvent::TextDelta {
                    text: "y".repeat(2000),
                },
                truncated: false,
            },
            &hub_id,
            1,
        );
        {
            let sessions = state.sessions.lock().unwrap();
            let record = sessions.get(&hub_id).expect("record exists");
            assert_eq!(record.replay.len(), retained_len);
            assert_eq!(record.replay_bytes, retained_bytes);
            assert_eq!(
                record.next_seq, 11,
                "a skipped oversized event must not consume a hub sequence"
            );
        }
        let metrics_after = state.snapshot_metrics();
        assert_eq!(metrics_after.events_accepted, 10);
        assert_eq!(metrics_after.replay_evicted, 7);
        assert_eq!(metrics_after.events_truncated, 0);
    }

    #[test]
    fn huge_replay_capacity_does_not_allocate_eagerly() {
        let mut state = test_hub_state();
        state.replay_capacity = usize::MAX;
        state.replay_max_bytes = DEFAULT_HUB_REPLAY_MAX_BYTES;
        let (hub_id, _rx) = register_test_session(&state, "sess-seq");
        state.record_event(
            upload(
                "epoch-huge",
                1,
                HubEvent::TextDelta {
                    text: "small".to_string(),
                },
            ),
            &hub_id,
            1,
        );
        let sessions = state.sessions.lock().unwrap();
        let record = sessions.get(&hub_id).expect("record exists");
        assert_eq!(record.replay.len(), 1);
        assert_eq!(record.replay[0].envelope.seq, 1);
    }

    #[test]
    fn skipped_oversized_events_do_not_mutate_run_state_or_truncated_counter() {
        let mut state = test_hub_state();
        state.replay_max_bytes = 1024;
        let (hub_id, _rx) = register_test_session(&state, "sess-seq");
        let send = |seq: u64, event: HubEvent| HubEventUpload {
            seq,
            ts: 42,
            session_id: "sess-seq".to_string(),
            producer_epoch: "epoch-skip".to_string(),
            event,
            truncated: false,
        };
        state.record_event(
            send(
                1,
                HubEvent::TextDelta {
                    text: "x".repeat(crate::hub::protocol::HUB_EVENT_TEXT_MAX_BYTES + 1024),
                },
            ),
            &hub_id,
            1,
        );
        state.record_event(
            send(
                2,
                HubEvent::StatusUpdate {
                    run_state: HubRunState::Running,
                    detail: Some("d".repeat(2000)),
                },
            ),
            &hub_id,
            1,
        );
        {
            let sessions = state.sessions.lock().unwrap();
            let record = sessions.get(&hub_id).expect("record exists");
            assert!(record.replay.is_empty());
            assert_eq!(record.replay_bytes, 0);
            assert_eq!(record.next_seq, 1);
            assert_eq!(record.registration.run_state, HubRunState::Idle);
        }
        let metrics = state.snapshot_metrics();
        assert_eq!(metrics.events_accepted, 0);
        assert_eq!(metrics.events_truncated, 0);
        assert_eq!(metrics.replay_evicted, 0);
    }

    #[test]
    fn register_session_enqueues_acceptance_before_exposing_command_tx() {
        let state = test_hub_state();
        let fp = node_fingerprint(&state.install_key);
        let (control_tx, mut control_rx) = mpsc::channel(1);
        let (cmd_tx, _cmd_rx) = mpsc::channel(HUB_NODE_COMMAND_QUEUE_CAPACITY);
        let hub_id = state
            .register_session_with_acceptance(
                sample_registration("sess-order"),
                &fp,
                1,
                cmd_tx,
                Some(&control_tx),
            )
            .expect("register with acceptance");
        match control_rx
            .try_recv()
            .expect("acceptance enqueued before registration returns")
        {
            NodeWriterControl::Send(HubFrame::RegisterAccepted) => {}
            _ => panic!("expected RegisterAccepted control frame"),
        }
        assert!(state.sessions.lock().unwrap().contains_key(&hub_id));
    }

    #[test]
    fn hub_record_event_evicts_oldest_producer_epoch_when_cap_exceeded() {
        let state = test_hub_state();
        let (hub_id, _rx) = register_test_session(&state, "sess-seq");
        for i in 0..=HUB_PRODUCER_EPOCH_MAX {
            let epoch = format!("epoch-{i}");
            state.record_event(
                upload(
                    &epoch,
                    1,
                    HubEvent::TextDelta {
                        text: format!("event-{i}"),
                    },
                ),
                &hub_id,
                1,
            );
        }
        {
            let sessions = state.sessions.lock().unwrap();
            let record = sessions.get(&hub_id).expect("record exists");
            assert_eq!(record.producer_cursors.len(), HUB_PRODUCER_EPOCH_MAX);
            assert_eq!(record.replay.len(), HUB_PRODUCER_EPOCH_MAX + 1);
            assert!(
                record
                    .producer_cursors
                    .iter()
                    .all(|cursor| cursor.epoch != "epoch-0")
            );
        }
        // The evicted epoch is treated as a fresh producer stream, so its seq 2
        // is accepted after a gap notice rather than deduplicated away.
        state.record_event(
            upload(
                "epoch-0",
                2,
                HubEvent::TextDelta {
                    text: "epoch-0-late".to_string(),
                },
            ),
            &hub_id,
            1,
        );
        let sessions = state.sessions.lock().unwrap();
        let record = sessions.get(&hub_id).expect("record exists");
        assert_eq!(record.replay.len(), HUB_PRODUCER_EPOCH_MAX + 3);
        assert_eq!(
            record.replay[HUB_PRODUCER_EPOCH_MAX + 1].envelope.event,
            HubEvent::Notice {
                message: "1 event(s) did not reach the hub".to_string()
            }
        );
        assert_eq!(
            record.replay[HUB_PRODUCER_EPOCH_MAX + 2].envelope.event,
            HubEvent::TextDelta {
                text: "epoch-0-late".to_string()
            }
        );
        assert_eq!(record.producer_cursors.len(), HUB_PRODUCER_EPOCH_MAX);
    }

    #[tokio::test]
    async fn sse_last_event_id_replays_only_newer_events_including_live() {
        let hub = start_hub_with_node("sess-sse-resume").await;
        for text in ["one", "two", "three"] {
            hub.node.send_event(HubEvent::TextDelta {
                text: text.to_string(),
            });
        }
        wait_for_sessions(&hub.http, &hub.base_url, &hub.token, |list| {
            list.len() == 1 && list[0].event_count == 3
        })
        .await;

        // Learn the stream epoch from a full replay, then drop that connection.
        let mut full = open_sse_stream(hub.server.http_addr(), &hub.hub_id, &hub.token).await;
        let first = timeout(Duration::from_secs(5), read_next_sse_envelope(&mut full))
            .await
            .expect("full replay event");
        assert_eq!(first.seq, 1);
        let epoch = first.stream_epoch.clone();
        drop(full);

        let cursor = format!("{epoch}:2");
        let mut resumed = open_sse_stream_with_last_event_id(
            hub.server.http_addr(),
            &hub.hub_id,
            &hub.token,
            Some(&cursor),
        )
        .await;
        let frame = timeout(Duration::from_secs(5), read_next_sse_frame(&mut resumed))
            .await
            .expect("resumed replay event");
        let SseFrame::Message { id, envelope } = frame else {
            panic!("expected message frame after resume");
        };
        let expected_id = format!("{epoch}:3");
        assert_eq!(id.as_deref(), Some(expected_id.as_str()));
        assert_eq!(envelope.seq, 3);
        assert_eq!(envelope.stream_epoch, epoch);
        assert_eq!(
            envelope.event,
            HubEvent::TextDelta {
                text: "three".to_string()
            }
        );

        hub.node.send_event(HubEvent::TextDelta {
            text: "four".to_string(),
        });
        let live = timeout(Duration::from_secs(5), read_next_sse_envelope(&mut resumed))
            .await
            .expect("live event after resume");
        assert_eq!(live.seq, 4);
        assert_eq!(
            live.event,
            HubEvent::TextDelta {
                text: "four".to_string()
            }
        );
    }

    #[tokio::test]
    async fn sse_last_event_id_evicted_range_sends_exact_gap_then_retained() {
        let hub = start_hub_with_node("sess-sse-gap").await;
        hub.node.send_event(HubEvent::TextDelta {
            text: "seed".to_string(),
        });
        wait_for_sessions(&hub.http, &hub.base_url, &hub.token, |list| {
            list.len() == 1 && list[0].event_count >= 1
        })
        .await;
        let mut full = open_sse_stream(hub.server.http_addr(), &hub.hub_id, &hub.token).await;
        let first = timeout(Duration::from_secs(5), read_next_sse_envelope(&mut full))
            .await
            .expect("seed event");
        let epoch = first.stream_epoch.clone();
        drop(full);

        let total = DEFAULT_HUB_REPLAY_CAPACITY + 5;
        // The node client keeps a bounded replay outbox, so pace the burst in
        // chunks smaller than its capacity and use a run_state marker as a
        // deterministic signal that the hub processed the whole chunk.
        const CHUNK: usize = 100;
        let markers = [HubRunState::Running, HubRunState::Idle];
        for i in 2..=total {
            let chunk_end = (i - 1).is_multiple_of(CHUNK) || i == total;
            let marker_state = if i == total {
                HubRunState::WaitingAsk
            } else {
                markers[((i - 1).div_ceil(CHUNK) - 1) % markers.len()]
            };
            // The final event flips run_state, giving the wait below an
            // unambiguous signal that all events (including the ones past the
            // saturated replay-ring count) were processed by the hub.
            let event = if chunk_end {
                HubEvent::StatusUpdate {
                    run_state: marker_state,
                    detail: None,
                }
            } else {
                HubEvent::TextDelta {
                    text: format!("event-{i}"),
                }
            };
            hub.node.send_event(event);
            if chunk_end {
                wait_for_sessions(&hub.http, &hub.base_url, &hub.token, |list| {
                    list.len() == 1 && list[0].run_state == marker_state
                })
                .await;
            }
        }
        wait_for_sessions(&hub.http, &hub.base_url, &hub.token, |list| {
            list.len() == 1
                && list[0].event_count == DEFAULT_HUB_REPLAY_CAPACITY
                && list[0].run_state == HubRunState::WaitingAsk
        })
        .await;

        let cursor = format!("{epoch}:2");
        let mut resumed = open_sse_stream_with_last_event_id(
            hub.server.http_addr(),
            &hub.hub_id,
            &hub.token,
            Some(&cursor),
        )
        .await;
        let control = timeout(Duration::from_secs(5), read_next_sse_frame(&mut resumed))
            .await
            .expect("gap control frame");
        assert_eq!(
            control,
            SseFrame::Control(HubStreamControl::Gap {
                stream_epoch: epoch.clone(),
                from_seq: 3,
                to_seq: 5,
                oldest_seq: Some(6),
                latest_seq: Some(total as u64),
            })
        );
        let next = timeout(Duration::from_secs(5), read_next_sse_envelope(&mut resumed))
            .await
            .expect("first retained envelope");
        assert_eq!(next.seq, 6);
        assert_eq!(next.stream_epoch, epoch);
        assert_eq!(hub.server.metrics().sse_gap_notices, 1);
    }

    #[tokio::test]
    async fn sse_last_event_id_wrong_epoch_or_ahead_cursor_sends_reset_then_full_replay() {
        let hub = start_hub_with_node("sess-sse-reset").await;
        for text in ["one", "two"] {
            hub.node.send_event(HubEvent::TextDelta {
                text: text.to_string(),
            });
        }
        wait_for_sessions(&hub.http, &hub.base_url, &hub.token, |list| {
            list.len() == 1 && list[0].event_count == 2
        })
        .await;
        let mut full = open_sse_stream(hub.server.http_addr(), &hub.hub_id, &hub.token).await;
        let first = timeout(Duration::from_secs(5), read_next_sse_envelope(&mut full))
            .await
            .expect("full replay");
        let epoch = first.stream_epoch.clone();
        drop(full);

        // Wrong epoch.
        let wrong_epoch = if epoch == "0".repeat(32) {
            "1".repeat(32)
        } else {
            "0".repeat(32)
        };
        for cursor in [format!("{wrong_epoch}:1"), format!("{epoch}:99")] {
            let mut resumed = open_sse_stream_with_last_event_id(
                hub.server.http_addr(),
                &hub.hub_id,
                &hub.token,
                Some(&cursor),
            )
            .await;
            let control = timeout(Duration::from_secs(5), read_next_sse_frame(&mut resumed))
                .await
                .expect("reset control frame");
            assert_eq!(
                control,
                SseFrame::Control(HubStreamControl::Reset {
                    stream_epoch: epoch.clone(),
                    oldest_seq: Some(1),
                    latest_seq: Some(2),
                }),
                "cursor {cursor}"
            );
            let replayed = timeout(Duration::from_secs(5), read_next_sse_envelope(&mut resumed))
                .await
                .expect("replayed first event");
            assert_eq!(replayed.seq, 1);
            let replayed = timeout(Duration::from_secs(5), read_next_sse_envelope(&mut resumed))
                .await
                .expect("replayed second event");
            assert_eq!(replayed.seq, 2);
        }

        // Syntactically invalid cursor string is ignored (full replay, no control),
        // and the header name is matched case-insensitively.
        let mut malformed = open_sse_stream_with_extra_header(
            hub.server.http_addr(),
            &hub.hub_id,
            &hub.token,
            "last-event-id: not-a-cursor\r\n",
        )
        .await;
        let replayed = timeout(Duration::from_secs(5), read_next_sse_frame(&mut malformed))
            .await
            .expect("full replay on invalid cursor");
        let SseFrame::Message { envelope, .. } = replayed else {
            panic!("invalid cursor must not emit a control event");
        };
        assert_eq!(envelope.seq, 1);
        let metrics = hub.server.metrics();
        assert_eq!(metrics.sse_reset_notices, 2);
        assert_eq!(metrics.sse_gap_notices, 0);
    }

    #[tokio::test]
    async fn sse_rejects_duplicate_and_invalid_length_last_event_id_headers() {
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
        .expect("start hub server");
        let addr = server.http_addr();
        let hub_id = "hs_unknown";
        let (status, response) = send_raw_http(
            addr,
            &format!(
                "GET /api/sessions/{hub_id}/stream HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\nLast-Event-ID: a:1\r\nLast-Event-ID: b:2\r\n\r\n"
            ),
        )
        .await;
        assert_eq!(status, 400);
        assert!(
            response.contains("duplicate Last-Event-ID header"),
            "unexpected response: {response}"
        );

        let oversized = format!("{}:1", "a".repeat(HUB_LAST_EVENT_ID_MAX_BYTES));
        for value in ["", oversized.as_str()] {
            let (status, response) = send_raw_http(
                addr,
                &format!(
                    "GET /api/sessions/{hub_id}/stream HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\nLast-Event-ID: {value}\r\n\r\n"
                ),
            )
            .await;
            assert_eq!(status, 400, "value len {}", value.len());
            assert!(
                response.contains("invalid Last-Event-ID header length"),
                "unexpected response: {response}"
            );
        }
    }

    #[tokio::test]
    async fn sse_lagged_recovery_resends_retained_or_gaps_evicted_prefix() {
        let state = Arc::new(test_hub_state());
        let (hub_id, _rx) = register_test_session(&state, "sess-seq");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client = TcpStream::connect(addr).await.unwrap();
        let (server_sock, _) = listener.accept().await.unwrap();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let serve_state = Arc::clone(&state);
        let serve_hub_id = hub_id.clone();
        let serve_task = tokio::spawn(async move {
            let mut server_sock = server_sock;
            let mut access = HttpAccessLog::new(None);
            let _ = serve_sse_stream(
                &mut server_sock,
                &mut access,
                &serve_state,
                &serve_hub_id,
                None,
                shutdown_rx,
            )
            .await;
        });
        let mut reader = tokio::io::BufReader::new(client);
        read_sse_response_headers(&mut reader).await;

        // Deliver five events live first.
        for seq in 1..=5 {
            state.record_event(
                upload(
                    "epoch-lag",
                    seq,
                    HubEvent::TextDelta {
                        text: format!("event-{seq}"),
                    },
                ),
                &hub_id,
                1,
            );
            let replayed = timeout(Duration::from_secs(5), read_next_sse_envelope(&mut reader))
                .await
                .expect("live event");
            assert_eq!(replayed.seq, seq);
        }
        let epoch = state
            .sessions
            .lock()
            .unwrap()
            .get(&hub_id)
            .expect("record")
            .stream_epoch
            .clone();

        // Record 800 events without yielding, overflowing the broadcast channel
        // and evicting the prefix from the 500-event replay ring.
        for seq in 6..=805 {
            state.record_event(
                upload(
                    "epoch-lag",
                    seq,
                    HubEvent::TextDelta {
                        text: format!("event-{seq}"),
                    },
                ),
                &hub_id,
                1,
            );
        }
        let control = timeout(Duration::from_secs(5), read_next_sse_frame(&mut reader))
            .await
            .expect("gap control after lagged broadcast");
        assert_eq!(
            control,
            SseFrame::Control(HubStreamControl::Gap {
                stream_epoch: epoch.clone(),
                from_seq: 6,
                to_seq: 305,
                oldest_seq: Some(306),
                latest_seq: Some(805),
            })
        );
        let first_retained = timeout(Duration::from_secs(5), read_next_sse_envelope(&mut reader))
            .await
            .expect("retained event after gap");
        assert_eq!(first_retained.seq, 306);
        assert_eq!(state.snapshot_metrics().sse_gap_notices, 1);
        serve_task.abort();

        // Retained-only catch-up: no gap when the cursor is still inside the ring.
        let retained =
            catch_up_from_state(&state, &hub_id, &epoch, Some(803)).expect("record still present");
        assert_eq!(retained.control, None);
        assert_eq!(
            retained
                .events
                .iter()
                .map(|stored| stored.envelope.seq)
                .collect::<Vec<_>>(),
            vec![804, 805]
        );
        assert_eq!(retained.last_seq, Some(805));

        // Epoch change resets and replays the retained ring.
        let reset = catch_up_from_state(&state, &hub_id, &"0".repeat(32), Some(805))
            .expect("record still present");
        assert_eq!(
            reset.control,
            Some(HubStreamControl::Reset {
                stream_epoch: epoch.clone(),
                oldest_seq: Some(306),
                latest_seq: Some(805),
            })
        );
        assert_eq!(reset.events.len(), DEFAULT_HUB_REPLAY_CAPACITY);
        assert_eq!(reset.last_seq, Some(805));

        // Missing session breaks the SSE loop.
        assert!(catch_up_from_state(&state, "hs_missing", &epoch, Some(1)).is_none());
        let _ = shutdown_tx.send(true);
    }

    #[test]
    fn hub_record_event_rejects_invalid_uploads_without_poisoning_state() {
        let state = test_hub_state();
        let (hub_id, _rx) = register_test_session(&state, "sess-seq");
        state.record_event(
            upload(
                "epoch-valid",
                1,
                HubEvent::TextDelta {
                    text: "one".to_string(),
                },
            ),
            &hub_id,
            1,
        );

        let bad_uploads = [
            upload(
                "epoch-valid",
                0,
                HubEvent::TextDelta {
                    text: "seq-zero".to_string(),
                },
            ),
            upload(
                "epoch-valid",
                HUB_PRODUCER_SEQ_MAX + 1,
                HubEvent::TextDelta {
                    text: "seq-over-max".to_string(),
                },
            ),
            upload(
                "epoch-valid",
                u64::MAX,
                HubEvent::TextDelta {
                    text: "seq-u64-max".to_string(),
                },
            ),
            upload(
                "",
                2,
                HubEvent::TextDelta {
                    text: "empty-epoch".to_string(),
                },
            ),
            upload(
                &"e".repeat(HUB_PRODUCER_EPOCH_MAX_BYTES + 1),
                2,
                HubEvent::TextDelta {
                    text: "long-epoch".to_string(),
                },
            ),
            upload(
                "bad/epoch",
                2,
                HubEvent::TextDelta {
                    text: "slash-epoch".to_string(),
                },
            ),
            HubEventUpload {
                session_id: "s".repeat(HUB_REGISTRATION_SESSION_ID_MAX_BYTES + 1),
                ..upload(
                    "epoch-valid",
                    2,
                    HubEvent::TextDelta {
                        text: "long-session".to_string(),
                    },
                )
            },
        ];
        for bad in bad_uploads {
            state.record_event(bad, &hub_id, 1);
        }
        {
            let sessions = state.sessions.lock().unwrap();
            let record = sessions.get(&hub_id).expect("record exists");
            assert_eq!(record.next_seq, 2);
            assert_eq!(record.replay.len(), 1);
            assert_eq!(record.replay[0].envelope.seq, 1);
            assert_eq!(record.producer_cursors.len(), 1);
            assert_eq!(record.producer_cursors[0].max_seq, 1);
        }

        // The cursor is not poisoned: the next valid upload appends with no gap.
        state.record_event(
            upload(
                "epoch-valid",
                2,
                HubEvent::TextDelta {
                    text: "two".to_string(),
                },
            ),
            &hub_id,
            1,
        );
        let sessions = state.sessions.lock().unwrap();
        let record = sessions.get(&hub_id).expect("record exists");
        let seqs: Vec<u64> = record.replay.iter().map(|e| e.envelope.seq).collect();
        assert_eq!(seqs, vec![1, 2]);
        assert_eq!(
            record.replay[1].envelope.event,
            HubEvent::TextDelta {
                text: "two".to_string()
            }
        );
        assert_eq!(record.producer_cursors.len(), 1);
        assert_eq!(record.producer_cursors[0].max_seq, 2);
    }

    #[test]
    fn register_session_rejects_invalid_registration_without_overwriting() {
        let state = test_hub_state();
        let (hub_id, _rx) = register_test_session(&state, "sess-valid");
        let fp = node_fingerprint(&state.install_key);

        let mut over_cwd = sample_registration("sess-valid");
        over_cwd.session_name = "replacement".to_string();
        over_cwd.cwd = "c".repeat(HUB_REGISTRATION_CWD_MAX_BYTES + 1);
        let (tx_over, _rx_over) = mpsc::channel(HUB_NODE_COMMAND_QUEUE_CAPACITY);
        assert!(state.register_session(over_cwd, &fp, 2, tx_over).is_err());
        {
            let sessions = state.sessions.lock().unwrap();
            let record = sessions.get(&hub_id).expect("record exists");
            assert_eq!(record.connection_id, 1);
            assert_eq!(record.registration.session_name, "demo-session");
            assert_eq!(record.registration.cwd, "/tmp/demo");
            assert_eq!(sessions.len(), 1);
        }

        let mut over_id = sample_registration("x");
        over_id.session_id = "s".repeat(HUB_REGISTRATION_SESSION_ID_MAX_BYTES + 1);
        let (tx_id, _rx_id) = mpsc::channel(HUB_NODE_COMMAND_QUEUE_CAPACITY);
        assert!(state.register_session(over_id, &fp, 2, tx_id).is_err());
        let sessions = state.sessions.lock().unwrap();
        assert_eq!(sessions.len(), 1);
    }

    #[tokio::test]
    async fn hub_server_closes_connection_on_invalid_registration_to_force_reconnect() {
        let hub_key = InstallKey::generate();
        let node_key = InstallKey::generate();
        let fp = node_fingerprint(&node_key);
        let token = generate_hub_bearer_token();
        let server = HubServer::start(
            hub_key,
            config_allowing_nodes(HubHttpAuth::Bearer(token.clone()), [fp]),
        )
        .await
        .expect("start hub server");
        let http = http_client();
        let base_url = format!("http://{}", server.http_addr());

        let mut raw = connect_raw_node(&server, &node_key).await;
        let mut bad = sample_registration("sess-bad");
        bad.session_id = "s".repeat(HUB_REGISTRATION_SESSION_ID_MAX_BYTES + 1);
        write_frame(&mut raw, &HubFrame::Register(bad)).await;
        let rejected = timeout(
            Duration::from_secs(2),
            raw.read_frame(Duration::from_secs(5)),
        )
        .await
        .expect("hub should send RegisterRejected after invalid registration")
        .expect("read rejection frame");
        let HubFrame::RegisterRejected { reason } = rejected else {
            panic!("expected RegisterRejected, got {rejected:?}");
        };
        assert!(
            reason.contains("invalid registration") && reason.contains("session_id"),
            "unexpected rejection reason: {reason}"
        );
        assert_eq!(server.metrics().registrations_rejected, 1);
        let read = timeout(
            Duration::from_secs(2),
            raw.read_frame(Duration::from_secs(5)),
        )
        .await
        .expect("hub should close connection after invalid registration");
        assert!(
            read.is_err(),
            "invalid registration must close the node link for reconnect, got {read:?}"
        );
        let sessions = fetch_sessions(&http, &base_url, &token).await;
        assert!(
            sessions.is_empty(),
            "invalid registration must not create a record: {sessions:?}"
        );
    }

    #[test]
    fn register_session_enforces_connected_cap_without_evicting_and_frees_slot_offline() {
        let mut state = test_hub_state();
        state.max_connected_sessions = 1;
        let (hub_a, _rx_a) = register_test_session(&state, "sess-cap-unit-a");
        let fp = node_fingerprint(&state.install_key);
        let (tx_b, _rx_b) = mpsc::channel(HUB_NODE_COMMAND_QUEUE_CAPACITY);
        let rejection = state
            .register_session(sample_registration("sess-cap-unit-b"), &fp, 2, tx_b)
            .expect_err("second connected session must be rejected at cap");
        let RegisterSessionError::Rejected(reason) = rejection else {
            panic!("expected Rejected, got {rejection:?}");
        };
        assert!(reason.contains("session cap"), "{reason}");
        {
            let sessions = state.sessions.lock().unwrap();
            assert_eq!(sessions.len(), 1);
            assert!(sessions.get(&hub_a).is_some_and(|r| r.connected));
        }
        assert_eq!(state.snapshot_metrics().registrations_rejected, 1);

        state.mark_connection_offline(&hub_a, 1);
        let (tx_b2, _rx_b2) = mpsc::channel(HUB_NODE_COMMAND_QUEUE_CAPACITY);
        let hub_b = state
            .register_session(sample_registration("sess-cap-unit-b"), &fp, 2, tx_b2)
            .expect("offline record must not occupy the connected-session cap");
        {
            let sessions = state.sessions.lock().unwrap();
            assert_eq!(sessions.len(), 2);
            assert!(!sessions.get(&hub_a).expect("a").connected);
            assert!(sessions.get(&hub_b).is_some_and(|r| r.connected));
        }
        assert_eq!(state.snapshot_metrics().registrations_rejected, 1);
    }

    #[tokio::test]
    async fn hub_server_rejects_registration_at_connected_session_cap_without_eviction() {
        let hub_key = InstallKey::generate();
        let node_key = InstallKey::generate();
        let fp = node_fingerprint(&node_key);
        let token = generate_hub_bearer_token();
        let mut cfg = config_allowing_nodes(HubHttpAuth::Bearer(token.clone()), [fp.clone()]);
        cfg.max_connected_sessions = 1;
        let server = HubServer::start(hub_key, cfg)
            .await
            .expect("start capped hub server");
        let http = http_client();
        let base_url = format!("http://{}", server.http_addr());
        let hub_a = derive_hub_session_id(&fp, "sess-cap-a");
        let hub_b = derive_hub_session_id(&fp, "sess-cap-b");

        let mut c1 = connect_raw_node(&server, &node_key).await;
        write_frame(
            &mut c1,
            &HubFrame::Register(sample_registration("sess-cap-a")),
        )
        .await;
        wait_for_sessions(&http, &base_url, &token, |list| {
            list.len() == 1 && list[0].connected && list[0].hub_session_id == hub_a
        })
        .await;

        let mut c2 = connect_raw_node(&server, &node_key).await;
        write_frame(
            &mut c2,
            &HubFrame::Register(sample_registration("sess-cap-b")),
        )
        .await;
        // Send a following frame before reading the rejection so the hub must
        // drain unread peer data instead of resetting the link and losing the
        // rejection frame.
        write_frame(
            &mut c2,
            &HubFrame::Event(HubEventUpload {
                seq: 1,
                ts: unix_now_secs(),
                session_id: "sess-cap-b".to_string(),
                producer_epoch: "epoch-cap-b".to_string(),
                event: HubEvent::TextDelta {
                    text: "rejected tail".to_string(),
                },
                truncated: false,
            }),
        )
        .await;
        let rejected = timeout(
            Duration::from_secs(2),
            c2.read_frame(Duration::from_secs(5)),
        )
        .await
        .expect("over-cap registration should be rejected")
        .expect("read rejection frame");
        let HubFrame::RegisterRejected { reason } = rejected else {
            panic!("expected RegisterRejected, got {rejected:?}");
        };
        assert!(
            reason.contains("session cap"),
            "unexpected reason: {reason}"
        );
        let closed = timeout(
            Duration::from_secs(2),
            c2.read_frame(Duration::from_secs(5)),
        )
        .await
        .expect("over-cap link should close after rejection");
        assert!(
            closed.is_err(),
            "over-cap registration must close the node link, got {closed:?}"
        );
        assert_eq!(server.metrics().registrations_rejected, 1);

        // The connected session stays registered and functional; nothing was
        // evicted to admit the new session.
        let sessions = fetch_sessions(&http, &base_url, &token).await;
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].hub_session_id, hub_a);
        assert!(sessions[0].connected);
        assert!(
            sessions
                .iter()
                .all(|summary| summary.hub_session_id != hub_b)
        );
        write_frame(
            &mut c1,
            &HubFrame::Event(HubEventUpload {
                seq: 1,
                ts: unix_now_secs(),
                session_id: "sess-cap-a".to_string(),
                producer_epoch: "epoch-cap-a".to_string(),
                event: HubEvent::TextDelta {
                    text: "still connected".to_string(),
                },
                truncated: false,
            }),
        )
        .await;
        wait_for_sessions(&http, &base_url, &token, |list| {
            list.iter()
                .any(|summary| summary.hub_session_id == hub_a && summary.event_count == 1)
        })
        .await;
    }

    #[tokio::test]
    async fn register_accepted_is_sent_before_concurrently_dispatched_command() {
        let hub_key = InstallKey::generate();
        let node_key = InstallKey::generate();
        let fp = node_fingerprint(&node_key);
        let token = generate_hub_bearer_token();
        let server = HubServer::start(
            hub_key,
            config_allowing_nodes(HubHttpAuth::Bearer(token.clone()), [fp.clone()]),
        )
        .await
        .expect("start hub server");
        let http = http_client();
        let base_url = format!("http://{}", server.http_addr());

        for index in 0..2 {
            let session_id = format!("sess-order-{index}");
            let hub_id = derive_hub_session_id(&fp, &session_id);
            let mut raw = connect_raw_node(&server, &node_key).await;
            write_frame(
                &mut raw,
                &HubFrame::Register(sample_registration(&session_id)),
            )
            .await;
            wait_for_sessions(&http, &base_url, &token, |list| {
                list.iter()
                    .any(|summary| summary.hub_session_id == hub_id && summary.connected)
            })
            .await;
            let prompt_task = spawn_post_command(
                &http,
                format!("{base_url}/api/sessions/{hub_id}/prompt"),
                &token,
                Some(json!({ "text": "ordered prompt", "steer": false })),
            );
            let first = timeout(
                Duration::from_secs(5),
                raw.read_frame(Duration::from_secs(5)),
            )
            .await
            .expect("first node frame within timeout")
            .expect("read first node frame");
            assert!(
                matches!(first, HubFrame::RegisterAccepted),
                "RegisterAccepted must precede any command, got {first:?}"
            );
            let second = timeout(
                Duration::from_secs(5),
                raw.read_frame(Duration::from_secs(5)),
            )
            .await
            .expect("command frame within timeout")
            .expect("read command frame");
            let HubFrame::Command(cmd) = second else {
                panic!("expected Command after Accept, got {second:?}");
            };
            assert_eq!(cmd.session_id, session_id);
            write_frame(
                &mut raw,
                &HubFrame::CommandAck {
                    request_id: cmd.request_id,
                    ok: true,
                    error: None,
                },
            )
            .await;
            let resp = timeout(Duration::from_secs(5), prompt_task)
                .await
                .expect("prompt response")
                .expect("prompt task");
            assert_eq!(resp.status().as_u16(), 200);
        }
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
            node_idle_timeout: DEFAULT_HUB_NODE_IDLE_TIMEOUT,
            max_connected_sessions: DEFAULT_HUB_MAX_CONNECTED_SESSIONS,
            replay_capacity: DEFAULT_HUB_REPLAY_CAPACITY,
            replay_max_bytes: DEFAULT_HUB_REPLAY_MAX_BYTES,
            metrics: HubServerMetricCounters::default(),
            active_connections: AtomicUsize::new(0),
            connections_drained: Notify::new(),
            sessions: Mutex::new(HashMap::new()),
            pending_acks: Mutex::new(HashMap::new()),
            next_connection_id: AtomicU64::new(1),
        };
        let hub_id = derive_hub_session_id(&fp, "same-slug");
        let (tx_newer, mut rx_newer) =
            mpsc::channel::<SignedHubCommand>(HUB_NODE_COMMAND_QUEUE_CAPACITY);
        let (tx_older, mut rx_older) =
            mpsc::channel::<SignedHubCommand>(HUB_NODE_COMMAND_QUEUE_CAPACITY);

        assert_eq!(
            state
                .register_session(sample_registration("same-slug"), &fp, 2, tx_newer)
                .expect("newer register"),
            hub_id
        );
        // A superseded connection's delayed Register is ignored outright and
        // is not counted as a rejected registration (no rejection frame sent).
        assert!(matches!(
            state.register_session(sample_registration("same-slug"), &fp, 1, tx_older),
            Err(RegisterSessionError::Superseded)
        ));
        assert_eq!(state.snapshot_metrics().registrations_rejected, 0);

        // Equal connection_id (re-registration/update) is allowed.
        let (tx_updated, mut rx_updated) =
            mpsc::channel::<SignedHubCommand>(HUB_NODE_COMMAND_QUEUE_CAPACITY);
        let mut updated = sample_registration("same-slug");
        updated.session_name = "renamed".to_string();
        assert_eq!(
            state
                .register_session(updated, &fp, 2, tx_updated)
                .expect("update register"),
            hub_id
        );

        // Stale connection heartbeat, event, and disconnect are all ignored.
        state.record_heartbeat(&hub_id, HubRunState::Running, 1);
        state.record_event(
            HubEventUpload {
                seq: 1,
                ts: unix_now_secs(),
                session_id: "same-slug".to_string(),
                producer_epoch: "stale-epoch".to_string(),
                event: HubEvent::TextDelta {
                    text: "stale".to_string(),
                },
                truncated: false,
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
                .try_send(SignedHubCommand::new_signed(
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
                &HubFrame::Event(HubEventUpload {
                    seq: 1,
                    ts,
                    session_id: stale_session.to_string(),
                    producer_epoch: "epoch-stale".to_string(),
                    event: HubEvent::TextDelta {
                        text: "stale".to_string(),
                    },
                    truncated: false,
                }),
            )
            .await;
        }
        // Ordered after the stale frames on the same connection, so observing
        // it proves they were processed and ignored.
        write_frame(
            &mut raw,
            &HubFrame::Event(HubEventUpload {
                seq: 1,
                ts,
                session_id: "sess-b".to_string(),
                producer_epoch: "epoch-b".to_string(),
                event: HubEvent::TextDelta {
                    text: "matching".to_string(),
                },
                truncated: false,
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
            &HubFrame::Event(HubEventUpload {
                seq: 1,
                ts: unix_now_secs(),
                session_id: "sess-a".to_string(),
                producer_epoch: "epoch-c1-a".to_string(),
                event: HubEvent::TextDelta {
                    text: "from c1 on a".to_string(),
                },
                truncated: false,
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
            &HubFrame::Event(HubEventUpload {
                seq: 1,
                ts,
                session_id: "sess-takeover".to_string(),
                producer_epoch: "epoch-c2".to_string(),
                event: HubEvent::TextDelta {
                    text: "replacement".to_string(),
                },
                truncated: false,
            }),
        )
        .await;
        wait_for_sessions(&http, &base_url, &token, |list| {
            list.len() == 1 && list[0].event_count == 1
        })
        .await;

        // C1's delayed Register, Heartbeat, and Event must all be ignored.
        expect_register_accepted(&mut c1).await;
        expect_register_accepted(&mut c2).await;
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
            &HubFrame::Event(HubEventUpload {
                seq: 1,
                ts: unix_now_secs(),
                session_id: "sess-takeover".to_string(),
                producer_epoch: "epoch-c1-stale".to_string(),
                event: HubEvent::TextDelta {
                    text: "stale".to_string(),
                },
                truncated: false,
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

    #[tokio::test]
    async fn hub_command_queue_full_returns_503_and_cleans_pending_ack() {
        let state = test_hub_state();
        let (hub_id, _rx) = register_test_session(&state, "sess-queue-full");
        {
            let sessions = state.sessions.lock().unwrap();
            let record = sessions.get(&hub_id).expect("record exists");
            let tx = record.command_tx.clone().expect("command channel");
            for i in 0..HUB_NODE_COMMAND_QUEUE_CAPACITY {
                let cmd = SignedHubCommand::new_signed(
                    &state.install_key,
                    format!("{i:032x}"),
                    unix_now_secs(),
                    "sess-queue-full",
                    HubCommand::Cancel,
                );
                tx.try_send(cmd).expect("fill command queue");
            }
        }
        let (status, body) = dispatch_command_response(&state, &hub_id, HubCommand::Cancel).await;
        assert_eq!(status, 503, "{body}");
        assert!(body.contains("session command queue full"), "{body}");
        assert!(
            state.pending_acks.lock().unwrap().is_empty(),
            "queue-full send must not leak a pending ack"
        );
        let metrics = state.snapshot_metrics();
        assert_eq!(metrics.command_queue_rejections, 1);
        assert_eq!(metrics.pending_ack_rejections, 0);
    }

    #[tokio::test]
    async fn hub_command_to_closed_channel_returns_409_and_cleans_pending_ack() {
        let state = test_hub_state();
        let (hub_id, rx) = register_test_session(&state, "sess-closed");
        drop(rx);
        let (status, body) = dispatch_command_response(&state, &hub_id, HubCommand::Cancel).await;
        assert_eq!(status, 409, "{body}");
        assert!(body.contains("session is offline"), "{body}");
        assert!(
            state.pending_acks.lock().unwrap().is_empty(),
            "closed send must not leak a pending ack"
        );
        let metrics = state.snapshot_metrics();
        assert_eq!(metrics.command_queue_rejections, 0);
    }

    #[tokio::test]
    async fn hub_pending_ack_cap_returns_503_without_inserting_another_entry() {
        let state = test_hub_state();
        let (hub_id, _rx) = register_test_session(&state, "sess-pending-cap");
        let mut receivers = Vec::with_capacity(HUB_MAX_PENDING_ACKS);
        {
            let mut pending = state.pending_acks.lock().unwrap();
            for i in 0..HUB_MAX_PENDING_ACKS {
                let (tx, rx) = oneshot::channel();
                receivers.push(rx);
                pending.insert(
                    format!("pending-{i:032}"),
                    PendingAck {
                        connection_id: 1,
                        tx,
                    },
                );
            }
        }
        let (status, body) = dispatch_command_response(&state, &hub_id, HubCommand::Cancel).await;
        assert_eq!(status, 503, "{body}");
        assert!(body.contains("too many pending commands"), "{body}");
        assert_eq!(
            state.pending_acks.lock().unwrap().len(),
            HUB_MAX_PENDING_ACKS
        );
        let metrics = state.snapshot_metrics();
        assert_eq!(metrics.pending_ack_rejections, 1);
        assert_eq!(metrics.command_queue_rejections, 0);
        drop(receivers);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn dispatch_admission_is_atomic_with_disconnect() {
        let state = Arc::new(test_hub_state());
        let (hub_id, _rx) = register_test_session(&state, "sess-race");

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut client = TcpStream::connect(addr).await.unwrap();
        let (mut server_sock, _) = listener.accept().await.unwrap();

        // Hold pending_acks so dispatch blocks on admission while holding the
        // sessions lock; a concurrent disconnect must serialize behind it.
        let lock_state = Arc::clone(&state);
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let locker = std::thread::spawn(move || {
            let _guard = lock_state.pending_acks.lock().unwrap();
            let _ = held_tx.send(());
            let _ = release_rx.recv();
        });
        held_rx.recv().expect("pending lock thread holds lock");

        let (started_tx, started_rx) = oneshot::channel();
        let dispatch_state = Arc::clone(&state);
        let dispatch_id = hub_id.clone();
        let dispatch = tokio::spawn(async move {
            let _ = started_tx.send(());
            let mut access = HttpAccessLog::new(None);
            let (_shutdown_tx, shutdown_rx) = watch::channel(false);
            dispatch_http_command(
                &mut server_sock,
                &mut access,
                &dispatch_state,
                &dispatch_id,
                HubCommand::Cancel,
                shutdown_rx,
            )
            .await
        });
        started_rx.await.expect("dispatch task started");
        timeout(Duration::from_secs(2), async {
            loop {
                match state.sessions.try_lock() {
                    Err(std::sync::TryLockError::WouldBlock) => break,
                    Err(std::sync::TryLockError::Poisoned(_)) => {
                        panic!("sessions lock poisoned")
                    }
                    Ok(guard) => drop(guard),
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("dispatch must acquire the sessions lock");
        // The old non-atomic path released sessions before blocking on
        // pending admission; the atomic path still holds it here.
        sleep(Duration::from_millis(50)).await;
        assert!(
            matches!(
                state.sessions.try_lock(),
                Err(std::sync::TryLockError::WouldBlock)
            ),
            "dispatch must hold the sessions lock while blocked on pending admission"
        );

        let offline_state = Arc::clone(&state);
        let offline_id = hub_id.clone();
        let offline = tokio::task::spawn_blocking(move || {
            offline_state.mark_connection_offline(&offline_id, 1);
        });
        sleep(Duration::from_millis(20)).await;
        release_tx.send(()).expect("release pending lock");
        locker.join().expect("pending lock thread");

        let dispatch_result = timeout(Duration::from_secs(2), dispatch)
            .await
            .expect("dispatch must not wait for the 10s ack timeout")
            .expect("dispatch task");
        assert!(dispatch_result.is_ok(), "{dispatch_result:?}");
        offline.await.expect("offline task");
        assert!(
            state.pending_acks.lock().unwrap().is_empty(),
            "disconnect must clean up the pending admission"
        );

        let mut response = String::new();
        client
            .read_to_string(&mut response)
            .await
            .expect("read dispatch response");
        assert!(
            response.starts_with("HTTP/1.1 409 Conflict"),
            "unexpected dispatch response: {response}"
        );
    }

    #[tokio::test]
    async fn hub_server_rejects_zero_node_idle_timeout() {
        let mut cfg = HubServerConfig::new(
            loopback_addr(),
            loopback_addr(),
            HubHttpAuth::Bearer("tok".to_string()),
        );
        cfg.node_idle_timeout = Duration::ZERO;
        let err = match HubServer::start(InstallKey::generate(), cfg).await {
            Ok(_) => panic!("zero node_idle_timeout must be rejected"),
            Err(err) => err,
        };
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("node_idle_timeout"));
    }

    #[test]
    fn hub_server_config_defaults_have_expected_memory_and_session_ceilings() {
        let cfg = HubServerConfig::new(
            loopback_addr(),
            loopback_addr(),
            HubHttpAuth::Bearer("tok".to_string()),
        );
        assert_eq!(DEFAULT_HUB_MAX_CONNECTED_SESSIONS, 256);
        assert_eq!(DEFAULT_HUB_REPLAY_CAPACITY, 500);
        assert_eq!(DEFAULT_HUB_REPLAY_MAX_BYTES, 8 * 1024 * 1024);
        assert_eq!(
            cfg.max_connected_sessions,
            DEFAULT_HUB_MAX_CONNECTED_SESSIONS
        );
        assert_eq!(cfg.replay_capacity, DEFAULT_HUB_REPLAY_CAPACITY);
        assert_eq!(cfg.replay_max_bytes, DEFAULT_HUB_REPLAY_MAX_BYTES);
        assert_eq!(HUB_MAX_PENDING_ACKS, 256);
        assert_eq!(HUB_NODE_COMMAND_QUEUE_CAPACITY, 32);
    }

    #[tokio::test]
    async fn hub_server_start_rejects_invalid_memory_and_session_ceilings_before_binding() {
        let held_listener = TcpListener::bind(loopback_addr())
            .await
            .expect("bind held listener");
        let held_addr = held_listener.local_addr().expect("held listener addr");

        async fn expect_rejected(cfg: HubServerConfig, expected_field: &str) {
            let err = match HubServer::start(InstallKey::generate(), cfg).await {
                Ok(_) => panic!("{expected_field} must be validated before binding"),
                Err(err) => err,
            };
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{expected_field}");
            assert!(
                err.to_string().contains(expected_field),
                "expected {expected_field} in error: {err}"
            );
        }
        let config = || {
            HubServerConfig::new(
                held_addr,
                loopback_addr(),
                HubHttpAuth::Bearer("tok".to_string()),
            )
        };
        let mut cfg = config();
        cfg.replay_max_bytes = HUB_EVENT_MAX_BYTES - 1;
        expect_rejected(cfg, "replay_max_bytes").await;
        let mut cfg = config();
        cfg.replay_capacity = 0;
        expect_rejected(cfg, "replay_capacity").await;
        let mut cfg = config();
        cfg.max_connected_sessions = 0;
        expect_rejected(cfg, "max_connected_sessions").await;
    }

    #[tokio::test]
    async fn silent_node_expires_after_idle_timeout_and_commands_return_409() {
        let hub_key = InstallKey::generate();
        let node_key = InstallKey::generate();
        let fp = node_fingerprint(&node_key);
        let token = generate_hub_bearer_token();
        let mut cfg = config_allowing_nodes(HubHttpAuth::Bearer(token.clone()), [fp.clone()]);
        cfg.node_idle_timeout = Duration::from_secs(1);
        let server = HubServer::start(hub_key, cfg)
            .await
            .expect("start hub server");
        let http = http_client();
        let base_url = format!("http://{}", server.http_addr());
        let hub_id = derive_hub_session_id(&fp, "sess-idle");

        let mut raw = connect_raw_node(&server, &node_key).await;
        write_frame(
            &mut raw,
            &HubFrame::Register(sample_registration("sess-idle")),
        )
        .await;
        wait_for_sessions(&http, &base_url, &token, |list| {
            list.len() == 1 && list[0].connected && list[0].hub_session_id == hub_id
        })
        .await;
        expect_register_accepted(&mut raw).await;

        // Keep the TCP link open, deliver one command, then never ack and stay
        // silent: the per-frame idle deadline must expire the node and fail the
        // pending acknowledgement promptly with 409 (not the 10s ack timeout).
        let prompt_task = spawn_post_command(
            &http,
            format!("{base_url}/api/sessions/{hub_id}/prompt"),
            &token,
            Some(json!({ "text": "never acked", "steer": false })),
        );
        let delivered = timeout(
            Duration::from_secs(5),
            raw.read_frame(Duration::from_secs(5)),
        )
        .await
        .expect("command delivered within timeout")
        .expect("read command frame");
        assert!(matches!(delivered, HubFrame::Command(_)));

        let started = std::time::Instant::now();
        let resp = timeout(Duration::from_secs(3), prompt_task)
            .await
            .expect("idle timeout must fail pending ack promptly")
            .expect("prompt task");
        assert_eq!(
            resp.status().as_u16(),
            409,
            "idle-timeout pending ack failure must be 409"
        );
        let body: Value = resp.json().await.expect("error json");
        assert!(
            body["error"]
                .as_str()
                .is_some_and(|error| error.contains("disconnected")),
            "unexpected error body: {body}"
        );
        assert!(
            started.elapsed() < HUB_COMMAND_ACK_TIMEOUT,
            "idle-timeout pending ack failure must not wait for the ack timeout"
        );

        let offline = timeout(Duration::from_secs(3), async {
            loop {
                let list = fetch_sessions(&http, &base_url, &token).await;
                if list
                    .iter()
                    .any(|summary| summary.hub_session_id == hub_id && !summary.connected)
                {
                    break list;
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("silent node must expire after idle timeout");
        let summary = offline
            .into_iter()
            .find(|summary| summary.hub_session_id == hub_id)
            .expect("offline session summary");
        assert_eq!(summary.run_state, HubRunState::Offline);
        assert_eq!(server.metrics().node_idle_timeouts, 1);

        let started = std::time::Instant::now();
        let resp = http
            .post(format!("{base_url}/api/sessions/{hub_id}/prompt"))
            .header("Authorization", format!("Bearer {token}"))
            .json(&json!({ "text": "hello", "steer": false }))
            .send()
            .await
            .expect("POST prompt");
        assert_eq!(resp.status().as_u16(), 409, "offline session must be 409");
        let body: Value = resp.json().await.expect("error json");
        assert_eq!(body["error"], "session is offline");
        assert!(
            started.elapsed() < HUB_COMMAND_ACK_TIMEOUT,
            "offline command must not wait for the ack timeout"
        );
        drop(raw);
        drop(server);
    }

    #[tokio::test]
    async fn heartbeat_prevents_node_idle_expiry() {
        let hub_key = InstallKey::generate();
        let node_key = InstallKey::generate();
        let fp = node_fingerprint(&node_key);
        let token = generate_hub_bearer_token();
        let mut cfg = config_allowing_nodes(HubHttpAuth::Bearer(token.clone()), [fp.clone()]);
        cfg.node_idle_timeout = Duration::from_secs(1);
        let server = HubServer::start(hub_key, cfg)
            .await
            .expect("start hub server");
        let http = http_client();
        let base_url = format!("http://{}", server.http_addr());
        let hub_id = derive_hub_session_id(&fp, "sess-heartbeat");

        let mut raw = connect_raw_node(&server, &node_key).await;
        write_frame(
            &mut raw,
            &HubFrame::Register(sample_registration("sess-heartbeat")),
        )
        .await;
        wait_for_sessions(&http, &base_url, &token, |list| {
            list.len() == 1 && list[0].connected && list[0].hub_session_id == hub_id
        })
        .await;

        // Repeated heartbeats reset the per-frame idle deadline well past it.
        for _ in 0..50 {
            sleep(Duration::from_millis(25)).await;
            write_frame(
                &mut raw,
                &HubFrame::Heartbeat {
                    session_id: "sess-heartbeat".to_string(),
                    run_state: HubRunState::Running,
                    ts: unix_now_secs(),
                },
            )
            .await;
        }
        let sessions = fetch_sessions(&http, &base_url, &token).await;
        assert_eq!(sessions.len(), 1);
        assert!(
            sessions[0].connected,
            "heartbeats must keep the session connected past the idle timeout"
        );
        assert_eq!(sessions[0].run_state, HubRunState::Running);

        // Once heartbeats stop, the idle timeout still expires the node.
        let offline = timeout(Duration::from_secs(3), async {
            loop {
                let list = fetch_sessions(&http, &base_url, &token).await;
                if list
                    .iter()
                    .any(|summary| summary.hub_session_id == hub_id && !summary.connected)
                {
                    break list;
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("node must expire after heartbeats stop");
        assert_eq!(offline[0].run_state, HubRunState::Offline);
        assert_eq!(server.metrics().node_idle_timeouts, 1);
    }

    #[tokio::test]
    async fn abrupt_disconnect_marks_offline_promptly_and_fails_pending_ack_with_409() {
        let hub_key = InstallKey::generate();
        let node_key = InstallKey::generate();
        let fp = node_fingerprint(&node_key);
        let token = generate_hub_bearer_token();
        let mut cfg = config_allowing_nodes(HubHttpAuth::Bearer(token.clone()), [fp.clone()]);
        // Much longer than the test's promptness bound: disconnect detection
        // must not wait for the idle timeout.
        cfg.node_idle_timeout = Duration::from_secs(30);
        let server = HubServer::start(hub_key, cfg)
            .await
            .expect("start hub server");
        let http = http_client();
        let base_url = format!("http://{}", server.http_addr());
        let hub_id = derive_hub_session_id(&fp, "sess-abrupt");

        let mut raw = connect_raw_node(&server, &node_key).await;
        write_frame(
            &mut raw,
            &HubFrame::Register(sample_registration("sess-abrupt")),
        )
        .await;
        wait_for_sessions(&http, &base_url, &token, |list| {
            list.len() == 1 && list[0].connected && list[0].hub_session_id == hub_id
        })
        .await;
        expect_register_accepted(&mut raw).await;

        let prompt_task = spawn_post_command(
            &http,
            format!("{base_url}/api/sessions/{hub_id}/prompt"),
            &token,
            Some(json!({ "text": "never acked", "steer": false })),
        );
        let delivered = timeout(
            Duration::from_secs(5),
            raw.read_frame(Duration::from_secs(5)),
        )
        .await
        .expect("command delivered within timeout")
        .expect("read command frame");
        assert!(
            matches!(delivered, HubFrame::Command(_)),
            "expected Command frame, got {delivered:?}"
        );

        let started = std::time::Instant::now();
        drop(raw);
        let resp = timeout(Duration::from_secs(2), prompt_task)
            .await
            .expect("pending ack must fail promptly on disconnect")
            .expect("prompt task");
        assert_eq!(resp.status().as_u16(), 409, "disconnect ack failure is 409");
        let body: Value = resp.json().await.expect("error json");
        assert!(
            body["error"]
                .as_str()
                .is_some_and(|error| error.contains("disconnected")),
            "unexpected error body: {body}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "pending ack failure must not wait for the 30s idle timeout"
        );

        let offline = timeout(Duration::from_secs(2), async {
            loop {
                let list = fetch_sessions(&http, &base_url, &token).await;
                if list
                    .iter()
                    .any(|summary| summary.hub_session_id == hub_id && !summary.connected)
                {
                    break list;
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("abruptly disconnected node must go offline promptly");
        assert_eq!(offline[0].run_state, HubRunState::Offline);
    }

    #[tokio::test]
    async fn hub_writer_write_failure_breaks_connection_and_fails_pending_ack() {
        let hub_key = InstallKey::generate();
        let node_key = InstallKey::generate();
        let hub_noise_keypair = hub_key.noise_keypair();
        let hub_noise_public_b64 = hub_noise_keypair.public_key_b64();
        let fp = node_fingerprint(&node_key);
        let state = Arc::new(HubServerState {
            install_key: hub_key,
            hub_noise_keypair,
            http_auth: HubHttpAuth::Bearer("tok".to_string()),
            allowed_node_fingerprints: HashSet::from([fp.clone()]),
            node_idle_timeout: Duration::from_secs(30),
            max_connected_sessions: DEFAULT_HUB_MAX_CONNECTED_SESSIONS,
            replay_capacity: DEFAULT_HUB_REPLAY_CAPACITY,
            replay_max_bytes: DEFAULT_HUB_REPLAY_MAX_BYTES,
            metrics: HubServerMetricCounters::default(),
            active_connections: AtomicUsize::new(0),
            connections_drained: Notify::new(),
            sessions: Mutex::new(HashMap::new()),
            pending_acks: Mutex::new(HashMap::new()),
            next_connection_id: AtomicU64::new(1),
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accept_state = Arc::clone(&state);
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        let conn_task = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let _ = sock.set_nodelay(true);
            handle_node_connection(sock, accept_state, shutdown_rx).await;
        });

        let tcp = TcpStream::connect(addr).await.unwrap();
        let hub_noise_pk = decode_noise_public_key(&hub_noise_public_b64).unwrap();
        let mut raw = noise_connect_to_hub(
            tcp,
            &node_key.noise_keypair(),
            &hub_noise_pk,
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        write_frame(
            &mut raw,
            &HubFrame::Register(sample_registration("sess-write-fail")),
        )
        .await;
        let hub_id = derive_hub_session_id(&fp, "sess-write-fail");
        let (connection_id, cmd_tx) = timeout(Duration::from_secs(2), async {
            loop {
                let found = {
                    let sessions = state.sessions.lock().unwrap();
                    sessions.get(&hub_id).and_then(|record| {
                        if record.connected {
                            record
                                .command_tx
                                .clone()
                                .map(|tx| (record.connection_id, tx))
                        } else {
                            None
                        }
                    })
                };
                if let Some(found) = found {
                    break found;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("node registered");

        let request_id = "dddddddddddddddddddddddddddddddd".to_string();
        let (ack_tx, ack_rx) = oneshot::channel();
        state.pending_acks.lock().unwrap().insert(
            request_id.clone(),
            PendingAck {
                connection_id,
                tx: ack_tx,
            },
        );
        // A command that cannot be framed locally makes the writer task fail
        // while the node's reader stays open and silent (no peer EOF).
        let oversized = SignedHubCommand::new_signed(
            &state.install_key,
            request_id,
            unix_now_secs(),
            "sess-write-fail",
            HubCommand::Prompt {
                text: "x".repeat(HUB_FRAME_MAX_BYTES + 1024),
            },
        );
        cmd_tx.try_send(oversized).unwrap();

        let started = std::time::Instant::now();
        let ack_result = timeout(Duration::from_secs(2), ack_rx)
            .await
            .expect("pending ack fails promptly on writer error");
        assert!(
            ack_result.is_err(),
            "pending ack sender must be dropped when the writer fails"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "writer failure must break the link before the 30s idle timeout"
        );
        timeout(Duration::from_secs(2), async {
            loop {
                let offline = state
                    .sessions
                    .lock()
                    .unwrap()
                    .get(&hub_id)
                    .is_some_and(|record| !record.connected);
                if offline {
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("writer failure must mark the session offline");
        assert!(state.pending_acks.lock().unwrap().is_empty());
        timeout(Duration::from_secs(2), conn_task)
            .await
            .expect("connection task exits after writer failure")
            .expect("connection task result");
        drop(raw);
    }

    #[tokio::test]
    async fn live_unacked_command_times_out_with_504() {
        let hub_key = InstallKey::generate();
        let node_key = InstallKey::generate();
        let fp = node_fingerprint(&node_key);
        let token = generate_hub_bearer_token();
        let server = HubServer::start(
            hub_key,
            config_allowing_nodes(HubHttpAuth::Bearer(token.clone()), [fp.clone()]),
        )
        .await
        .expect("start hub server");
        let http = http_client();
        let base_url = format!("http://{}", server.http_addr());
        let hub_id = derive_hub_session_id(&fp, "sess-unacked");

        let mut raw = connect_raw_node(&server, &node_key).await;
        write_frame(
            &mut raw,
            &HubFrame::Register(sample_registration("sess-unacked")),
        )
        .await;
        wait_for_sessions(&http, &base_url, &token, |list| {
            list.len() == 1 && list[0].connected && list[0].hub_session_id == hub_id
        })
        .await;
        expect_register_accepted(&mut raw).await;

        let prompt_task = spawn_post_command(
            &http,
            format!("{base_url}/api/sessions/{hub_id}/prompt"),
            &token,
            Some(json!({ "text": "no ack coming", "steer": false })),
        );
        let delivered = timeout(
            Duration::from_secs(5),
            raw.read_frame(Duration::from_secs(5)),
        )
        .await
        .expect("command delivered within timeout")
        .expect("read command frame");
        assert!(matches!(delivered, HubFrame::Command(_)));

        let resp = timeout(
            HUB_COMMAND_ACK_TIMEOUT + Duration::from_secs(5),
            prompt_task,
        )
        .await
        .expect("live unacked command must time out")
        .expect("prompt task");
        assert_eq!(resp.status().as_u16(), 504);
        let body: Value = resp.json().await.expect("error json");
        assert!(
            body["error"]
                .as_str()
                .is_some_and(|error| error.contains("timed out")),
            "unexpected error body: {body}"
        );
    }
    #[tokio::test(flavor = "current_thread")]
    async fn hub_logs_lifecycle_and_http_access_without_secrets() {
        let logs = CaptureLogs::default();
        let _guard = install_capture_subscriber(&logs);

        let hub_key = InstallKey::generate();
        let node_key = InstallKey::generate();
        let node_fp = node_fingerprint(&node_key);
        let expected_hub_id = derive_hub_session_id(&node_fp, "sess-log");
        let token = generate_hub_bearer_token();
        let server = HubServer::start(
            hub_key,
            config_allowing_nodes(HubHttpAuth::Bearer(token.clone()), [node_fp.clone()]),
        )
        .await
        .expect("start hub server");
        let node_addr = server.node_addr();
        let http_addr = server.http_addr();
        let client_cfg = HubClientConfig {
            addr: node_addr.to_string(),
            hub_fingerprint: server.hub_fingerprint().to_string(),
            hub_public_key: server.hub_public_key_b64().to_string(),
            hub_noise_public_key: server.hub_noise_public_key_b64().to_string(),
        };
        let mut node = HubClient::start(node_key, client_cfg, sample_registration("sess-log"));
        wait_until_connected(&node).await;

        let http = http_client();
        let base_url = format!("http://{http_addr}");
        let sessions = fetch_sessions(&http, &base_url, &token).await;
        assert_eq!(sessions[0].hub_session_id, expected_hub_id);

        let sse_reader = open_sse_stream(http_addr, &expected_hub_id, &token).await;

        let prompt_task = spawn_post_command(
            &http,
            format!("{base_url}/api/sessions/{expected_hub_id}/prompt"),
            &token,
            Some(json!({
                "text": "TOP-SECRET-PROMPT",
                "steer": false
            })),
        );
        let received = timeout(Duration::from_secs(5), node.recv_command())
            .await
            .expect("node receives prompt")
            .expect("command channel open");
        assert_eq!(
            received.command,
            HubCommand::Prompt {
                text: "TOP-SECRET-PROMPT".to_string()
            }
        );
        received.ack(true, None);
        let prompt_resp = prompt_task.await.expect("prompt task");
        assert_eq!(prompt_resp.status().as_u16(), 200);

        let unauthorized = http
            .get(format!("{base_url}/api/sessions"))
            .send()
            .await
            .expect("unauthorized GET");
        assert_eq!(unauthorized.status().as_u16(), 401);

        let query_token = "TOP-SECRET-QUERY-TOKEN";
        let query_resp = http
            .get(format!("{base_url}/api/sessions?token={query_token}"))
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await
            .expect("query-token GET");
        assert_eq!(query_resp.status().as_u16(), 400);

        server.shutdown(Duration::from_secs(5)).await;

        let text = wait_for_log(&logs, |text| {
            text.contains("hub node connection closed")
                && text.contains("hub sse stream closed")
                && text.contains("status=401")
                && text.contains("status=400")
        })
        .await;

        for needle in [
            "hub node connected",
            "hub node registration accepted",
            "hub session transitioned offline",
            "hub node connection closed",
            "hub command dispatch",
            "hub sse stream opened",
            "hub sse stream closed",
            "command=prompt",
            "method=GET",
            "method=POST",
            "path=/api/sessions",
            "status=200",
            "status=400",
            "status=401",
            "local_session_id=sess-log",
        ] {
            assert!(text.contains(needle), "missing {needle:?} in logs:\n{text}");
        }
        assert!(
            text.contains(&format!("hub_session_id={expected_hub_id}")),
            "missing hub session id in logs:\n{text}"
        );
        for secret in [
            token.as_str(),
            "TOP-SECRET-PROMPT",
            query_token,
            "Authorization",
            "Bearer ",
            "?token=",
        ] {
            assert!(!text.contains(secret), "logs leaked {secret:?}:\n{text}");
        }
        drop(node);
        drop(sse_reader);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn hub_logs_registration_rejection_and_idle_timeout_without_key_material() {
        let logs = CaptureLogs::default();
        let _guard = install_capture_subscriber(&logs);

        let node_key = InstallKey::generate();
        let node_fp = node_fingerprint(&node_key);
        let token = generate_hub_bearer_token();
        let mut cfg = config_allowing_nodes(HubHttpAuth::Bearer(token.clone()), [node_fp.clone()]);
        cfg.node_idle_timeout = Duration::from_secs(1);
        let server = HubServer::start(InstallKey::generate(), cfg)
            .await
            .expect("start hub server");

        let mut rejected = connect_raw_node(&server, &node_key).await;
        let mut bad_reg = sample_registration("bad-reg");
        bad_reg.session_name = format!(
            "TOP-SECRET-REGISTRATION{}",
            "x".repeat(HUB_REGISTRATION_SESSION_NAME_MAX_BYTES)
        );
        write_frame(&mut rejected, &HubFrame::Register(bad_reg)).await;
        let reply = timeout(
            Duration::from_secs(5),
            rejected.read_frame(Duration::from_secs(5)),
        )
        .await
        .expect("rejection sent promptly")
        .expect("read rejection frame");
        let HubFrame::RegisterRejected { reason } = reply else {
            panic!("expected RegisterRejected, got {reply:?}");
        };
        assert!(reason.contains("session_name"), "{reason}");
        drop(rejected);

        let mut idle = connect_raw_node(&server, &node_key).await;
        let idle_hub_id = derive_hub_session_id(&node_fp, "idle-node");
        write_frame(
            &mut idle,
            &HubFrame::Register(sample_registration("idle-node")),
        )
        .await;
        expect_register_accepted(&mut idle).await;

        let text = wait_for_log(&logs, |text| {
            text.contains("hub node registration rejected")
                && text.contains("hub node connection idle timeout")
                && text.contains(&idle_hub_id)
        })
        .await;
        assert!(
            text.contains("reason=invalid registration: session_name exceeds"),
            "missing safe rejection reason:\n{text}"
        );
        for secret in [
            token.as_str(),
            "TOP-SECRET-REGISTRATION",
            &node_key.public_key_b64(),
            &node_key.noise_keypair().public_key_b64(),
        ] {
            assert!(
                !text.contains(secret),
                "logs leaked key material or token {secret:?}:\n{text}"
            );
        }
        drop(idle);
        server.shutdown(Duration::from_secs(1)).await;
    }

    #[tokio::test]
    async fn shutdown_stops_accepting_and_closes_active_sse_streams() {
        let hub_key = InstallKey::generate();
        let node_key = InstallKey::generate();
        let node_fp = node_fingerprint(&node_key);
        let token = generate_hub_bearer_token();
        let server = HubServer::start(
            hub_key,
            config_allowing_nodes(HubHttpAuth::Bearer(token.clone()), [node_fp.clone()]),
        )
        .await
        .expect("start hub server");
        let node_addr = server.node_addr();
        let http_addr = server.http_addr();
        let client_cfg = HubClientConfig {
            addr: node_addr.to_string(),
            hub_fingerprint: server.hub_fingerprint().to_string(),
            hub_public_key: server.hub_public_key_b64().to_string(),
            hub_noise_public_key: server.hub_noise_public_key_b64().to_string(),
        };
        let mut node = HubClient::start(node_key, client_cfg, sample_registration("sess-shutdown"));
        wait_until_connected(&node).await;
        let hub_id = derive_hub_session_id(&node_fp, "sess-shutdown");

        let mut sse_reader = open_sse_stream(http_addr, &hub_id, &token).await;
        let http = http_client();
        let base_url = format!("http://{http_addr}");
        let prompt_task = spawn_post_command(
            &http,
            format!("{base_url}/api/sessions/{hub_id}/prompt"),
            &token,
            Some(json!({ "text": "pending prompt", "steer": false })),
        );
        let pending_command = timeout(Duration::from_secs(5), node.recv_command())
            .await
            .expect("node receives prompt")
            .expect("command channel open");

        server.shutdown(Duration::from_secs(5)).await;

        let prompt_resp = timeout(Duration::from_secs(5), prompt_task)
            .await
            .expect("in-flight prompt completes on shutdown")
            .expect("prompt task");
        assert_eq!(prompt_resp.status().as_u16(), 503);
        let body = prompt_resp.text().await.expect("prompt response body");
        assert!(body.contains("hub is shutting down"), "{body}");

        let mut line = String::new();
        let read = timeout(Duration::from_secs(5), sse_reader.read_line(&mut line))
            .await
            .expect("SSE stream closes on shutdown");
        assert_eq!(read.expect("read SSE EOF"), 0, "expected EOF, got {line:?}");

        for addr in [node_addr, http_addr] {
            let connect = timeout(Duration::from_secs(2), TcpStream::connect(addr))
                .await
                .expect("connect attempt completes");
            assert!(
                connect.is_err(),
                "listener at {addr} must refuse new connections after shutdown"
            );
        }
        drop(pending_command);
        drop(node);
    }

    #[tokio::test]
    async fn shutdown_closes_half_open_node_handshakes_and_idle_http_connections() {
        let server = HubServer::start(
            InstallKey::generate(),
            HubServerConfig::new(
                loopback_addr(),
                loopback_addr(),
                HubHttpAuth::Bearer("tok".to_string()),
            ),
        )
        .await
        .expect("start hub server");
        let node_addr = server.node_addr();
        let http_addr = server.http_addr();
        let mut node_conn = TcpStream::connect(node_addr).await.expect("connect node");
        let mut http_conn = TcpStream::connect(http_addr).await.expect("connect http");
        timeout(Duration::from_secs(5), async {
            loop {
                if server.state.active_connections.load(Ordering::Acquire) == 2 {
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("both connections accepted");

        let started = Instant::now();
        server.shutdown(Duration::from_secs(5)).await;
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(2),
            "shutdown took {elapsed:?} with half-open handshake and idle HTTP connection"
        );

        let mut buf = [0u8; 1];
        for (name, conn) in [("node", &mut node_conn), ("http", &mut http_conn)] {
            let read = timeout(Duration::from_secs(2), conn.read(&mut buf))
                .await
                .unwrap_or_else(|_| panic!("{name} connection did not close"));
            assert_eq!(
                read.expect("read closed connection"),
                0,
                "{name} connection should be EOF"
            );
        }
    }

    #[test]
    fn hub_command_kind_labels_each_command() {
        assert_eq!(
            hub_command_kind(&HubCommand::Prompt { text: "x".into() }),
            "prompt"
        );
        assert_eq!(
            hub_command_kind(&HubCommand::Steer { text: "x".into() }),
            "steer"
        );
        assert_eq!(hub_command_kind(&HubCommand::Cancel), "cancel");
        assert_eq!(
            hub_command_kind(&HubCommand::AskReply {
                request_id: "r".into(),
                option: None,
                chat_about_it: false,
            }),
            "ask_reply"
        );
    }

    #[test]
    fn http_access_log_sanitizes_controls_and_truncates_path() {
        let mut access = HttpAccessLog::new(None);
        assert_eq!(access.method, "-");
        assert_eq!(access.path, "-");
        assert_eq!(access.status, None);
        let long_path = format!("/{}", "a".repeat(HUB_ACCESS_LOG_PATH_MAX_CHARS * 2));
        access.set_request_line("GET\r\n", &format!("/bad\npath\t{long_path}"));
        assert_eq!(access.method, "GET??");
        assert_eq!(access.path.chars().count(), HUB_ACCESS_LOG_PATH_MAX_CHARS);
        assert!(access.path.starts_with("/bad?path?/"));
        assert!(access.path.chars().all(|ch| !ch.is_control()));
    }

    #[test]
    fn http_access_log_does_not_log_a_response_status_when_none_was_sent() {
        let logs = CaptureLogs::default();
        let _guard = install_capture_subscriber(&logs);
        let access = HttpAccessLog::new(None);
        access.warn_early_failure();
        drop(access);
        let text = logs.contents();
        assert!(
            text.contains("hub http request failed before request line with no response"),
            "missing early failure warning:\n{text}"
        );
        assert!(
            !text.contains("status="),
            "fabricated status in log:\n{text}"
        );
        assert!(
            !text.contains("duration_ms="),
            "no-response failure must not emit an access log:\n{text}"
        );
    }
}
