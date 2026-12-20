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
    HUB_EVENT_MAX_BYTES, HUB_EVENT_TEXT_MAX_BYTES, HUB_MAX_CHILDREN_PER_SESSION, HubCapabilities,
    HubChildRegistration, HubCommand, HubEvent, HubEventEnvelope, HubEventUpload, HubFrame,
    HubRunState, HubSessionRegistration, HubStreamControl, HubStreamCursor, SignedHubCommand,
    bound_hub_event, generate_hub_epoch, is_valid_child_id, noise_accept_node, read_hub_frame,
    validate_hub_child_registration, validate_hub_event_upload, validate_hub_registration,
    write_hub_frame,
};
use crate::messaging::identity::{InstallKey, NoiseKeypair, fingerprint_from_bytes, unix_now_secs};
use crate::messaging::peers::{PeerConfig, decode_noise_public_key};

/// Default TCP address for inbound Noise IK node connections.
pub const DEFAULT_HUB_LISTEN_ADDR: &str = "127.0.0.1:45850";

/// Default TCP address for the hub HTTP/1.1 + SSE client API.
pub const DEFAULT_HUB_HTTP_LISTEN_ADDR: &str = "127.0.0.1:45851";

/// Default maximum number of recent [`HubEventEnvelope`]s retained per session
/// for SSE catch-up replay. A run of consecutive streaming deltas takes one
/// slot, and a full ring folds each into one entry before it evicts the oldest.
pub const DEFAULT_HUB_REPLAY_CAPACITY: usize = 500;

/// Default maximum serialized bytes retained per session for SSE catch-up
/// replay (folding delta runs, then evicting oldest events first, on either
/// cap).
pub const DEFAULT_HUB_REPLAY_MAX_BYTES: usize = 8 * 1024 * 1024;

/// Maximum number of recent events retained per child session for SSE replay.
pub const HUB_CHILD_REPLAY_CAPACITY: usize = 200;

/// Maximum serialized bytes retained per child session for SSE replay.
pub const HUB_CHILD_REPLAY_MAX_BYTES: usize = 1024 * 1024;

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

/// Embedded built Svelte Web / Mobile PWA shell served at `GET /` and `GET /index.html`.
const HUB_PWA_HTML: &str = include_str!("../../web/hub/dist/index.html");

/// Embedded PWA web app manifest served at `GET /manifest.webmanifest`.
const HUB_WEBMANIFEST_JSON: &str = include_str!("../../web/hub/dist/manifest.webmanifest");

/// Embedded 192x192 PWA maskable icon served at `GET /icon-192.png`.
const HUB_ICON_192_PNG: &[u8] = include_bytes!("../../web/hub/dist/icon-192.png");

/// Embedded 512x512 PWA maskable icon served at `GET /icon-512.png`.
const HUB_ICON_512_PNG: &[u8] = include_bytes!("../../web/hub/dist/icon-512.png");

/// Embedded static-shell service worker served at `GET /sw.js`.
const HUB_SW_JS: &str = include_str!("../../web/hub/dist/sw.js");

/// Cache policy for content-hashed built JS/CSS assets embedded by `build.rs`.
const HUB_PWA_ASSET_CACHE_CONTROL: &str = "public, max-age=31536000, immutable";

/// Strict Content-Security-Policy for the embedded Svelte PWA (zero external
/// origins, no inline scripts or styles).
const HUB_PWA_CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self'; connect-src 'self'; img-src 'self'; manifest-src 'self'; worker-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'";

include!(concat!(env!("OUT_DIR"), "/hub_pwa_assets.rs"));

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

/// Domain separation prefix for [`derive_child_hub_session_id`].
const HUB_CHILD_SESSION_ID_DOMAIN: &[u8] = b"hrdr-hub-child-session-id-v1\0";

/// Derive the collision-free child hub session identifier (`hc_<64 lowercase
/// hex>`) from a node's authenticated Noise static-key fingerprint, its parent
/// session's node-local id and the child session id.
///
/// Inputs are length-prefixed and the domain prefix separates child ids from
/// parent [`derive_hub_session_id`] digests and every other SHA-256 use.
pub fn derive_child_hub_session_id(
    node_fingerprint: &str,
    parent_local_session_id: &str,
    child_id: &str,
) -> String {
    let fp_len =
        u32::try_from(node_fingerprint.len()).expect("node fingerprint length fits in u32");
    let parent_len =
        u32::try_from(parent_local_session_id.len()).expect("parent session id length fits in u32");
    let child_len = u32::try_from(child_id.len()).expect("child id length fits in u32");
    let mut input = Vec::with_capacity(
        HUB_CHILD_SESSION_ID_DOMAIN.len()
            + 12
            + node_fingerprint.len()
            + parent_local_session_id.len()
            + child_id.len(),
    );
    input.extend_from_slice(HUB_CHILD_SESSION_ID_DOMAIN);
    input.extend_from_slice(&fp_len.to_be_bytes());
    input.extend_from_slice(node_fingerprint.as_bytes());
    input.extend_from_slice(&parent_len.to_be_bytes());
    input.extend_from_slice(parent_local_session_id.as_bytes());
    input.extend_from_slice(&child_len.to_be_bytes());
    input.extend_from_slice(child_id.as_bytes());
    format!("hc_{}", hrdr_llm::sha256_hex(&input))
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
    /// Entries in the session's replay ring, where a fold of streaming deltas
    /// counts as one entry.
    pub event_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_hub_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_label: Option<String>,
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
///
/// A full replay ring folds a run of consecutive streaming deltas into one
/// entry ([`fold_delta_run`]): its envelope carries the run's last `seq` and
/// the run's text joined, and `delta_ends` records where each folded event's
/// text ended so a cursor inside the run resumes with only the unseen suffix.
struct StoredHubEvent {
    envelope: HubEventEnvelope,
    /// Cached JSON serialization of `envelope` (one copy for every subscriber).
    json: String,
    bytes: usize,
    /// For a folded run: the byte offset in the delta text at which each folded
    /// event ended, oldest first, so entry `i` ends seq `first_seq() + i`.
    /// Empty for an entry holding a single event.
    delta_ends: Vec<usize>,
}

impl StoredHubEvent {
    fn new(envelope: HubEventEnvelope, delta_ends: Vec<usize>) -> Option<Self> {
        let json = serde_json::to_string(&envelope).ok()?;
        Some(Self {
            bytes: json.len(),
            envelope,
            json,
            delta_ends,
        })
    }

    /// The `seq` of the oldest event this entry holds.
    fn first_seq(&self) -> u64 {
        let folded = self.delta_ends.len().max(1) as u64;
        self.envelope.seq + 1 - folded
    }

    /// What a subscriber whose cursor is `seq` still has to receive from this
    /// entry: all of it when `seq` is before the entry, none of it when `seq`
    /// is at or past its end, and the unseen suffix of a folded run otherwise.
    fn after(self: &Arc<Self>, seq: u64) -> Option<Arc<Self>> {
        if seq >= self.envelope.seq {
            return None;
        }
        let first = self.first_seq();
        if seq < first {
            return Some(Arc::clone(self));
        }
        let suffix = self.suffix_after(seq - first);
        debug_assert!(suffix.is_some(), "a folded entry resumes inside its run");
        // Should the fold's bookkeeping ever be wrong, resend the whole entry:
        // repeated text beats lost text.
        Some(suffix.unwrap_or_else(|| Arc::clone(self)))
    }

    /// This folded entry without the text of its first `seen + 1` events.
    fn suffix_after(&self, seen: u64) -> Option<Arc<Self>> {
        let seen = usize::try_from(seen).ok()?;
        let offset = *self.delta_ends.get(seen)?;
        let text = delta_text(&self.envelope.event)?;
        let event = with_delta_text(&self.envelope.event, text.get(offset..)?.to_string())?;
        let delta_ends = self.delta_ends[seen + 1..]
            .iter()
            .map(|end| end - offset)
            .collect();
        let envelope = HubEventEnvelope {
            event,
            ..self.envelope.clone()
        };
        Self::new(envelope, delta_ends).map(Arc::new)
    }
}

/// The streamed text of an event a replay ring may fold into its neighbour.
fn delta_text(event: &HubEvent) -> Option<&str> {
    match event {
        HubEvent::TextDelta { text } | HubEvent::ReasoningDelta { text } => Some(text),
        HubEvent::ToolOutput { chunk, .. } => Some(chunk),
        _ => None,
    }
}

/// `event` with its streamed text replaced by `text`.
fn with_delta_text(event: &HubEvent, text: String) -> Option<HubEvent> {
    match event {
        HubEvent::TextDelta { .. } => Some(HubEvent::TextDelta { text }),
        HubEvent::ReasoningDelta { .. } => Some(HubEvent::ReasoningDelta { text }),
        HubEvent::ToolOutput { id, .. } => Some(HubEvent::ToolOutput {
            id: id.clone(),
            chunk: text,
        }),
        _ => None,
    }
}

/// Whether `next` streams more of the same entry `prev` ends with: the same
/// delta kind (the same call, for tool output), the very next `seq` in the same
/// epoch, and neither cut short by truncation.
fn continues_delta(prev: &StoredHubEvent, next: &StoredHubEvent) -> bool {
    let (a, b) = (&prev.envelope, &next.envelope);
    if a.truncated || b.truncated || a.stream_epoch != b.stream_epoch {
        return false;
    }
    if next.first_seq() != a.seq + 1 {
        return false;
    }
    match (&a.event, &b.event) {
        (HubEvent::TextDelta { .. }, HubEvent::TextDelta { .. })
        | (HubEvent::ReasoningDelta { .. }, HubEvent::ReasoningDelta { .. }) => true,
        (HubEvent::ToolOutput { id: a, .. }, HubEvent::ToolOutput { id: b, .. }) => a == b,
        _ => false,
    }
}

/// Fold a run of entries that each continue the one before into one entry,
/// keeping where every folded event ended. A run of one, or a fold that fails
/// to serialize, comes back unchanged.
fn fold_delta_run(run: Vec<Arc<StoredHubEvent>>) -> Vec<Arc<StoredHubEvent>> {
    if run.len() < 2 {
        return run;
    }
    let mut text = String::new();
    let mut delta_ends = Vec::new();
    for stored in &run {
        let Some(part) = delta_text(&stored.envelope.event) else {
            return run;
        };
        let base = text.len();
        if stored.delta_ends.is_empty() {
            delta_ends.push(base + part.len());
        } else {
            delta_ends.extend(stored.delta_ends.iter().map(|end| base + end));
        }
        text.push_str(part);
    }
    let last = &run[run.len() - 1].envelope;
    let Some(event) = with_delta_text(&run[0].envelope.event, text) else {
        return run;
    };
    let envelope = HubEventEnvelope {
        event,
        ..last.clone()
    };
    match StoredHubEvent::new(envelope, delta_ends) {
        Some(folded) => vec![Arc::new(folded)],
        None => run,
    }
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

/// Where the replay ring's delta runs stand, so folding them costs a bounded
/// amount of work per event rather than a sweep of the whole ring.
#[derive(Debug, Default)]
struct DeltaRuns {
    /// Trailing replay entries forming the delta run still streaming. It holds
    /// one replay slot however many events it has, and is folded when it ends;
    /// under the byte cap what it has streamed so far is folded early
    /// ([`HubSessionRecord::fold_open_run`]).
    open: usize,
    /// Delta text bytes in the open run.
    open_text_bytes: usize,
    /// Serialized bytes of the open run's entries after its first one.
    open_tail_bytes: usize,
    /// Replay slots that folding the runs which ended unfolded would free.
    foldable: usize,
    /// Serialized bytes passed through a fold, and serialized bytes pushed,
    /// so a test can bound the folding work against the input.
    #[cfg(test)]
    work: usize,
    #[cfg(test)]
    pushed_bytes: usize,
    /// Early folds of the open run, so a test can tell that path ran.
    #[cfg(test)]
    open_folds: usize,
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
    delta_runs: DeltaRuns,
    events_tx: broadcast::Sender<Arc<StoredHubEvent>>,
    command_tx: Option<mpsc::Sender<SignedHubCommand>>,
    parent_hub_session_id: Option<String>,
    child_label: Option<String>,
    children: HashSet<String>,
    /// A parent takeover/reconnect detached prior children; protects them from
    /// reclaim until the client sends `ChildSyncComplete` for this connection.
    children_sync_pending: bool,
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
            parent_hub_session_id: self.parent_hub_session_id.clone(),
            child_label: self.child_label.clone(),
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
        let Some(stored) = StoredHubEvent::new(envelope, Vec::new()) else {
            return false;
        };
        let bytes = stored.bytes;
        if self.replay_capacity == 0 || bytes > self.replay_max_bytes {
            return false;
        }
        // Streaming sends a delta per token, so a ring counted in events would
        // otherwise hold only the tail of the latest reply: a run of deltas
        // takes one slot while it streams and is folded into one entry when it
        // ends on a full ring, so a (re)connecting subscriber still replays the
        // tool calls between runs.
        let text_bytes = delta_text(&stored.envelope.event).map(str::len);
        let joins = self.delta_runs.open > 0
            && self
                .replay
                .back()
                .is_some_and(|prev| continues_delta(prev, &stored))
            && text_bytes.is_some_and(|text_bytes| {
                self.delta_runs.open_text_bytes + text_bytes <= HUB_EVENT_TEXT_MAX_BYTES
            });
        if !joins {
            self.end_open_run(bytes);
        }
        while self.over_capacity(joins, bytes) {
            if self.delta_runs.foldable > 0 {
                self.fold_ended_runs();
                continue;
            }
            if self.fold_open_run(bytes) {
                continue;
            }
            let Some(evicted) = self.replay.pop_front() else {
                break;
            };
            self.replay_bytes = self.replay_bytes.saturating_sub(evicted.bytes);
            metrics.replay_evicted.fetch_add(1, Ordering::Relaxed);
            if self.delta_runs.open > self.replay.len() {
                self.delta_runs.open = self.replay.len();
                self.delta_runs.open_text_bytes = self
                    .replay
                    .iter()
                    .filter_map(|stored| delta_text(&stored.envelope.event))
                    .map(str::len)
                    .sum();
                self.delta_runs.open_tail_bytes =
                    self.replay.iter().skip(1).map(|stored| stored.bytes).sum();
            }
        }
        match (joins, text_bytes) {
            (true, Some(text_bytes)) => {
                self.delta_runs.open += 1;
                self.delta_runs.open_text_bytes += text_bytes;
                self.delta_runs.open_tail_bytes += bytes;
            }
            (_, text_bytes) => {
                self.delta_runs.open = usize::from(text_bytes.is_some());
                self.delta_runs.open_text_bytes = text_bytes.unwrap_or(0);
                self.delta_runs.open_tail_bytes = 0;
            }
        }
        #[cfg(test)]
        {
            self.delta_runs.pushed_bytes += bytes;
        }
        let stored = Arc::new(stored);
        self.next_seq = self.next_seq.saturating_add(1);
        self.replay.push_back(Arc::clone(&stored));
        self.replay_bytes = self.replay_bytes.saturating_add(bytes);
        let _ = self.events_tx.send(stored);
        true
    }

    /// Whether adding an event of `bytes` overflows the ring, counting the open
    /// delta run as one slot and an event that `joins` it as no new one.
    fn over_capacity(&self, joins: bool, bytes: usize) -> bool {
        let slots = self.replay.len() - self.delta_runs.open.saturating_sub(1);
        slots + usize::from(!joins) > self.replay_capacity
            || self.replay_bytes.saturating_add(bytes) > self.replay_max_bytes
    }

    /// The open delta run has ended. On a ring an event of `incoming_bytes`
    /// would overflow it is folded now, once; otherwise it is left as it
    /// streamed and counted for [`Self::fold_ended_runs`].
    fn end_open_run(&mut self, incoming_bytes: usize) {
        let open = std::mem::take(&mut self.delta_runs.open);
        self.delta_runs.open_text_bytes = 0;
        self.delta_runs.open_tail_bytes = 0;
        if open < 2 {
            return;
        }
        let full = self.replay.len() + 1 > self.replay_capacity
            || self.replay_bytes.saturating_add(incoming_bytes) > self.replay_max_bytes;
        if !full {
            self.delta_runs.foldable += open - 1;
            return;
        }
        let run: Vec<_> = self.replay.split_off(self.replay.len() - open).into();
        let run_bytes: usize = run.iter().map(|stored| stored.bytes).sum();
        #[cfg(test)]
        {
            self.delta_runs.work += run_bytes;
        }
        let folded = fold_delta_run(run);
        let folded_bytes: usize = folded.iter().map(|stored| stored.bytes).sum();
        self.replay_bytes = self.replay_bytes - run_bytes + folded_bytes;
        self.replay.extend(folded);
    }

    /// Under the byte cap, fold what the open delta run has streamed so far
    /// into one entry, which the run then goes on from, rather than evict
    /// older events for a run that is one slot. A run of small deltas holds
    /// far more envelope than text, enough to fill a sub-agent view's byte cap
    /// by itself. Folding only once the entries after the first outweigh it
    /// (the first being the earlier fold) keeps the work per event bounded.
    /// Reports whether it folded.
    fn fold_open_run(&mut self, incoming_bytes: usize) -> bool {
        let open = self.delta_runs.open;
        if open < 2 || self.replay_bytes.saturating_add(incoming_bytes) <= self.replay_max_bytes {
            return false;
        }
        let start = self.replay.len() - open;
        if self.delta_runs.open_tail_bytes < self.replay[start].bytes {
            return false;
        }
        let run: Vec<_> = self.replay.split_off(start).into();
        let run_bytes: usize = run.iter().map(|stored| stored.bytes).sum();
        #[cfg(test)]
        {
            self.delta_runs.work += run_bytes;
            self.delta_runs.open_folds += 1;
        }
        let folded = fold_delta_run(run);
        let folded_bytes: usize = folded.iter().map(|stored| stored.bytes).sum();
        self.replay_bytes = self.replay_bytes - run_bytes + folded_bytes;
        self.delta_runs.open = folded.len();
        self.delta_runs.open_tail_bytes = folded.iter().skip(1).map(|stored| stored.bytes).sum();
        let shrank = folded.len() < open;
        self.replay.extend(folded);
        shrank
    }

    /// Fold every run of consecutive streaming deltas that ended unfolded into
    /// one entry per run, each holding at most [`HUB_EVENT_TEXT_MAX_BYTES`] of
    /// text so a folded event stays within the protocol's field bound. The open
    /// run is left to stream on.
    fn fold_ended_runs(&mut self) {
        let open = self
            .replay
            .split_off(self.replay.len() - self.delta_runs.open);
        #[cfg(test)]
        {
            self.delta_runs.work += self.replay.iter().map(|stored| stored.bytes).sum::<usize>();
        }
        let mut folded = VecDeque::with_capacity(self.replay.len() + open.len());
        let mut run: Vec<Arc<StoredHubEvent>> = Vec::new();
        let mut run_text_bytes = 0;
        for stored in self.replay.drain(..) {
            let text_bytes = delta_text(&stored.envelope.event).map_or(0, str::len);
            let joins = run
                .last()
                .is_some_and(|prev| continues_delta(prev, &stored))
                && run_text_bytes + text_bytes <= HUB_EVENT_TEXT_MAX_BYTES;
            if !joins {
                folded.extend(fold_delta_run(std::mem::take(&mut run)));
                run_text_bytes = 0;
            }
            run_text_bytes += text_bytes;
            run.push(stored);
        }
        folded.extend(fold_delta_run(run));
        folded.extend(open);
        self.replay_bytes = folded.iter().map(|stored| stored.bytes).sum();
        self.replay = folded;
        self.delta_runs.foldable = 0;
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
                            record.connected
                                && record.parent_hub_session_id.is_none()
                                && record.hub_session_id != hub_session_id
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
                let previous_connection_id = existing.connection_id;
                let previous_connected = existing.connected;
                let connection_changed = connection_id != previous_connection_id;
                let child_ids: Vec<String> = existing.children.iter().cloned().collect();
                let (kept_children, dropped_children): (Vec<String>, Vec<String>) =
                    if connection_changed {
                        // A new connection takes over/reconnects the parent.
                        // Keep children attached to the previous connection and
                        // detach them (offline) until `register_child` reattaches
                        // them, preserving their epoch/replay. Children already
                        // detached from an even older connection are unclaimed
                        // and dropped.
                        child_ids.into_iter().partition(|child_id| {
                            sessions.get(child_id).is_some_and(|child| {
                                child.parent_hub_session_id.as_deref()
                                    == Some(hub_session_id.as_str())
                                    && child.connection_id == previous_connection_id
                            })
                        })
                    } else if !previous_connected {
                        // Same-connection reactivation after switching away:
                        // the client clears children on session switch.
                        (Vec::new(), child_ids)
                    } else {
                        child_ids
                            .into_iter()
                            .partition(|id| sessions.contains_key(id))
                    };
                let kept_child_set: HashSet<String> = kept_children.iter().cloned().collect();
                {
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
                    if connection_changed {
                        existing.children_sync_pending = true;
                    } else if !previous_connected {
                        existing.children_sync_pending = false;
                    }
                    existing.registration = reg;
                    existing.node_fingerprint = node_fingerprint.to_string();
                    existing.connected = true;
                    existing.last_seen_ts = now;
                    existing.connection_id = connection_id;
                    existing.command_tx = Some(command_tx);
                    existing.children = kept_child_set;
                }
                for child_hub_id in dropped_children {
                    sessions.remove(&child_hub_id);
                }
                let inherited = sessions.get(&hub_session_id).map(|parent| {
                    (
                        parent.registration.session_name.clone(),
                        parent.registration.machine.clone(),
                        parent.registration.cwd.clone(),
                    )
                });
                if let Some((session_name, machine, cwd)) = inherited {
                    for child_hub_id in kept_children {
                        if let Some(child) = sessions.get_mut(&child_hub_id) {
                            child.registration.session_name = session_name.clone();
                            child.registration.machine = machine.clone();
                            child.registration.cwd = cwd.clone();
                            if connection_changed {
                                mark_record_offline(child, now);
                            }
                        }
                    }
                }
            }
            None => {
                let connected = sessions
                    .values()
                    .filter(|record| record.connected && record.parent_hub_session_id.is_none())
                    .count();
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
                        delta_runs: DeltaRuns::default(),
                        events_tx,
                        command_tx: Some(command_tx),
                        parent_hub_session_id: None,
                        child_label: None,
                        children: HashSet::new(),
                        children_sync_pending: false,
                    },
                );
            }
        }
        Ok(hub_session_id)
    }

    fn record_heartbeat(&self, hub_session_id: &str, run_state: HubRunState, connection_id: u64) {
        let mut sessions = self.sessions.lock().unwrap();
        let now = unix_now_secs();
        let children = match sessions.get_mut(hub_session_id) {
            Some(record) if record.connection_id == connection_id => {
                record.registration.run_state = run_state;
                record.last_seen_ts = now;
                record.children.iter().cloned().collect::<Vec<_>>()
            }
            _ => return,
        };
        for child_hub_id in children {
            if let Some(child) = sessions.get_mut(&child_hub_id) {
                child.last_seen_ts = now;
            }
        }
    }

    fn record_event(&self, upload: HubEventUpload, hub_session_id: &str, connection_id: u64) {
        if validate_hub_event_upload(&upload).is_err() {
            return;
        }
        let mut sessions = self.sessions.lock().unwrap();
        let now = unix_now_secs();
        let target_hub_session_id = {
            let Some(parent) = sessions.get(hub_session_id) else {
                return;
            };
            if parent.connection_id != connection_id
                || parent.parent_hub_session_id.is_some()
                || parent.registration.session_id != upload.session_id
            {
                return;
            }
            match upload.child_id.as_deref() {
                None => Some(hub_session_id.to_string()),
                Some(child_id) => {
                    let child_hub_id = derive_child_hub_session_id(
                        &parent.node_fingerprint,
                        &parent.registration.session_id,
                        child_id,
                    );
                    sessions.get(&child_hub_id).and_then(|child| {
                        (child.parent_hub_session_id.as_deref() == Some(hub_session_id)
                            && child.connection_id == parent.connection_id)
                            .then_some(child_hub_id)
                    })
                }
            }
        };

        let HubEventUpload {
            seq,
            ts,
            session_id: _,
            producer_epoch,
            event,
            child_id: _,
            truncated,
        } = upload;

        {
            let parent = sessions
                .get_mut(hub_session_id)
                .expect("parent checked above");
            parent.last_seen_ts = now;
        }
        if let Some(target_hub_session_id) = target_hub_session_id.as_deref()
            && target_hub_session_id != hub_session_id
            && let Some(target) = sessions.get_mut(target_hub_session_id)
        {
            target.last_seen_ts = now;
        }

        let missing = {
            let parent = sessions
                .get_mut(hub_session_id)
                .expect("parent checked above");
            match parent
                .producer_cursors
                .iter_mut()
                .find(|cursor| cursor.epoch == producer_epoch)
            {
                Some(cursor) => {
                    if seq <= cursor.max_seq {
                        // Replayed upload from a reconnected node (or duplicate
                        // child upload sharing the parent stream) already recorded.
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
                    if parent.producer_cursors.len() >= HUB_PRODUCER_EPOCH_MAX {
                        parent.producer_cursors.pop_front();
                    }
                    parent.producer_cursors.push_back(ProducerCursor {
                        epoch: producer_epoch,
                        max_seq: seq,
                    });
                    missing
                }
            }
        };

        // A validated upload for an absent, retired or stale-connection child
        // still consumes its parent producer sequence, but stores no event.
        let Some(target_hub_session_id) = target_hub_session_id else {
            if missing > 0 {
                self.metrics
                    .events_missing_from_producer
                    .fetch_add(missing, Ordering::Relaxed);
                let notice = format!("{missing} event(s) did not reach the hub");
                let _ = sessions
                    .get_mut(hub_session_id)
                    .expect("parent checked above")
                    .push_event(
                        HubEvent::Notice { message: notice },
                        false,
                        unix_now_secs(),
                        &self.metrics,
                    );
            }
            return;
        };

        if missing > 0 {
            self.metrics
                .events_missing_from_producer
                .fetch_add(missing, Ordering::Relaxed);
            let notice = format!("{missing} event(s) did not reach the hub");
            let target = sessions
                .get_mut(&target_hub_session_id)
                .expect("target checked above");
            let _ = target.push_event(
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
        let target = sessions
            .get_mut(&target_hub_session_id)
            .expect("target checked above");
        if target.push_event(event, truncated, ts, &self.metrics) {
            if let Some(run_state) = updated_run_state {
                target.registration.run_state = run_state;
            }
            if truncated {
                self.metrics
                    .events_truncated
                    .fetch_add(1, Ordering::Relaxed);
            }
            self.metrics.events_accepted.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn register_child(&self, hub_session_id: &str, connection_id: u64, reg: HubChildRegistration) {
        if let Err(err) = validate_hub_child_registration(&reg) {
            tracing::warn!(
                hub_session_id = %hub_session_id,
                error = %err,
                "hub child registration rejected"
            );
            return;
        }
        let now = unix_now_secs();
        let mut sessions = self.sessions.lock().unwrap();
        let (
            child_hub_id,
            parent_connected,
            parent_node_fingerprint,
            child_registration,
            reclaim_ids,
        ) = {
            let Some(parent) = sessions.get(hub_session_id) else {
                return;
            };
            if parent.connection_id != connection_id || parent.parent_hub_session_id.is_some() {
                return;
            }
            let child_hub_id = derive_child_hub_session_id(
                &parent.node_fingerprint,
                &parent.registration.session_id,
                &reg.child_id,
            );
            let child_exists = match sessions.get(&child_hub_id) {
                Some(existing) => {
                    if existing.parent_hub_session_id.as_deref() != Some(hub_session_id) {
                        return;
                    }
                    true
                }
                None => false,
            };
            if parent.children_sync_pending {
                let attached_count = parent
                    .children
                    .iter()
                    .filter(|child_id| {
                        sessions.get(*child_id).is_some_and(|child| {
                            child.parent_hub_session_id.as_deref() == Some(hub_session_id)
                                && child.connection_id == parent.connection_id
                                && child.connected
                        })
                    })
                    .count();
                let existing_attached = child_exists
                    && sessions.get(&child_hub_id).is_some_and(|child| {
                        child.connection_id == parent.connection_id && child.connected
                    });
                if !existing_attached && attached_count >= HUB_MAX_CHILDREN_PER_SESSION {
                    tracing::warn!(
                        hub_session_id = %hub_session_id,
                        child_id = %reg.child_id,
                        "hub child registration rejected: child session cap reached"
                    );
                    return;
                }
            }
            let reclaim_ids = if child_exists
                || parent.children_sync_pending
                || parent.children.len() < HUB_MAX_CHILDREN_PER_SESSION
            {
                Vec::new()
            } else {
                // Reclaim unclaimed detached children (offline or from an older
                // parent connection) before rejecting a new child over the cap.
                let mut detached: Vec<(u64, String)> = parent
                    .children
                    .iter()
                    .filter_map(|child_id| {
                        sessions.get(child_id).and_then(|child| {
                            (child.parent_hub_session_id.as_deref() == Some(hub_session_id)
                                && (child.connection_id != parent.connection_id
                                    || !child.connected))
                                .then(|| (child.last_seen_ts, child_id.clone()))
                        })
                    })
                    .collect();
                detached.sort_by(|(ts_a, id_a), (ts_b, id_b)| {
                    ts_a.cmp(ts_b).then_with(|| id_a.cmp(id_b))
                });
                let excess = parent
                    .children
                    .len()
                    .saturating_add(1)
                    .saturating_sub(HUB_MAX_CHILDREN_PER_SESSION);
                let candidates: Vec<String> = detached
                    .into_iter()
                    .take(excess)
                    .map(|(_, child_id)| child_id)
                    .collect();
                if candidates.len() < excess {
                    tracing::warn!(
                        hub_session_id = %hub_session_id,
                        child_id = %reg.child_id,
                        "hub child registration rejected: child session cap reached"
                    );
                    return;
                }
                candidates
            };
            let mut child_registration = parent.registration.clone();
            child_registration.session_id = reg.child_id.clone();
            child_registration.provider = reg.provider.clone();
            child_registration.model = reg.model.clone();
            child_registration.run_state = reg.run_state;
            child_registration.capabilities = HubCapabilities {
                live_stream: true,
                interrupt: false,
                ask: false,
            };
            (
                child_hub_id,
                parent.connected,
                parent.node_fingerprint.clone(),
                child_registration,
                reclaim_ids,
            )
        };
        for reclaim_id in reclaim_ids {
            sessions.remove(&reclaim_id);
            if let Some(parent) = sessions.get_mut(hub_session_id) {
                parent.children.remove(&reclaim_id);
            }
        }

        if let Some(existing) = sessions.get_mut(&child_hub_id) {
            existing.registration = child_registration;
            existing.child_label = Some(reg.label);
            existing.connected = parent_connected;
            existing.connection_id = connection_id;
            existing.last_seen_ts = now;
        } else {
            let (events_tx, _) = broadcast::channel(HUB_BROADCAST_CAPACITY);
            sessions.insert(
                child_hub_id.clone(),
                HubSessionRecord {
                    hub_session_id: child_hub_id.clone(),
                    node_fingerprint: parent_node_fingerprint,
                    registration: child_registration,
                    connected: parent_connected,
                    last_seen_ts: now,
                    connection_id,
                    stream_epoch: generate_hub_epoch(),
                    next_seq: 1,
                    producer_cursors: VecDeque::with_capacity(HUB_PRODUCER_EPOCH_MAX),
                    replay: VecDeque::new(),
                    replay_bytes: 0,
                    replay_capacity: self.replay_capacity.min(HUB_CHILD_REPLAY_CAPACITY),
                    replay_max_bytes: self.replay_max_bytes.min(HUB_CHILD_REPLAY_MAX_BYTES),
                    delta_runs: DeltaRuns::default(),
                    events_tx,
                    command_tx: None,
                    parent_hub_session_id: Some(hub_session_id.to_string()),
                    child_label: Some(reg.label),
                    children: HashSet::new(),
                    children_sync_pending: false,
                },
            );
        }
        if let Some(parent) = sessions.get_mut(hub_session_id) {
            parent.children.insert(child_hub_id);
        }
    }

    fn retire_child(&self, hub_session_id: &str, connection_id: u64, child_id: &str) {
        if !is_valid_child_id(child_id) {
            tracing::warn!(
                hub_session_id = %hub_session_id,
                "hub child retire rejected: invalid child_id"
            );
            return;
        }
        let mut sessions = self.sessions.lock().unwrap();
        let Some(parent) = sessions.get(hub_session_id) else {
            return;
        };
        if parent.connection_id != connection_id || parent.parent_hub_session_id.is_some() {
            return;
        }
        let child_hub_id = derive_child_hub_session_id(
            &parent.node_fingerprint,
            &parent.registration.session_id,
            child_id,
        );
        let linked = sessions
            .get(&child_hub_id)
            .is_some_and(|child| child.parent_hub_session_id.as_deref() == Some(hub_session_id));
        if !linked {
            return;
        }
        sessions.remove(&child_hub_id);
        if let Some(parent) = sessions.get_mut(hub_session_id) {
            parent.children.remove(&child_hub_id);
        }
    }

    fn complete_child_sync(&self, hub_session_id: &str, connection_id: u64) {
        let mut sessions = self.sessions.lock().unwrap();
        let Some(parent) = sessions.get_mut(hub_session_id) else {
            return;
        };
        if parent.connection_id != connection_id
            || parent.parent_hub_session_id.is_some()
            || !parent.children_sync_pending
        {
            return;
        }
        parent.children_sync_pending = false;
        let parent_connection_id = parent.connection_id;
        let child_ids: Vec<String> = parent.children.iter().cloned().collect();
        let mut detached = Vec::new();
        for child_hub_id in child_ids {
            let Some(child) = sessions.get(&child_hub_id) else {
                continue;
            };
            if child.parent_hub_session_id.as_deref() == Some(hub_session_id)
                && (child.connection_id != parent_connection_id || !child.connected)
            {
                detached.push(child_hub_id);
            }
        }
        for child_hub_id in detached {
            sessions.remove(&child_hub_id);
            if let Some(parent) = sessions.get_mut(hub_session_id) {
                parent.children.remove(&child_hub_id);
            }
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
            let now = unix_now_secs();
            let (children, parent_connection_id): (Vec<String>, u64) =
                match sessions.get_mut(hub_session_id) {
                    Some(record) if record.connection_id == connection_id => {
                        transitioned = record.connected;
                        mark_record_offline(record, now);
                        (
                            record.children.iter().cloned().collect(),
                            record.connection_id,
                        )
                    }
                    _ => (Vec::new(), 0),
                };
            for child_hub_id in children {
                let Some(child) = sessions.get(&child_hub_id) else {
                    continue;
                };
                if child.parent_hub_session_id.as_deref() != Some(hub_session_id) {
                    continue;
                }
                if child.connection_id != parent_connection_id {
                    // Unclaimed detached child from an older connection: do not
                    // keep it around after the parent goes offline.
                    sessions.remove(&child_hub_id);
                    if let Some(parent) = sessions.get_mut(hub_session_id) {
                        parent.children.remove(&child_hub_id);
                    }
                } else if let Some(child) = sessions.get_mut(&child_hub_id) {
                    mark_record_offline(child, now);
                }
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

fn mark_record_offline(record: &mut HubSessionRecord, now: u64) {
    record.connected = false;
    record.registration.run_state = HubRunState::Offline;
    record.command_tx = None;
    record.last_seen_ts = now;
    record.children_sync_pending = false;
}

fn session_cap_reason(max_connected_sessions: usize) -> String {
    format!("hub connected session cap reached (max {max_connected_sessions})")
}

fn evict_excess_offline_sessions(sessions: &mut HashMap<String, HubSessionRecord>) {
    loop {
        let offline_count = sessions
            .values()
            .filter(|r| !r.connected && r.parent_hub_session_id.is_none())
            .count();
        if offline_count <= HUB_MAX_OFFLINE_SESSIONS {
            break;
        }
        let oldest_key = sessions
            .iter()
            .filter(|(_, r)| !r.connected && r.parent_hub_session_id.is_none())
            .min_by(|(id_a, a), (id_b, b)| {
                a.last_seen_ts
                    .cmp(&b.last_seen_ts)
                    .then_with(|| id_a.cmp(id_b))
            })
            .map(|(id, _)| id.clone());
        match oldest_key {
            Some(key) => remove_session_with_children(sessions, &key),
            None => break,
        }
    }
    remove_orphan_children(sessions);
}

fn remove_session_with_children(sessions: &mut HashMap<String, HubSessionRecord>, key: &str) {
    let mut children: Vec<String> = sessions
        .remove(key)
        .map(|record| record.children.into_iter().collect())
        .unwrap_or_default();
    children.extend(
        sessions
            .iter()
            .filter(|(_, record)| record.parent_hub_session_id.as_deref() == Some(key))
            .map(|(child_id, _)| child_id.clone()),
    );
    for child_id in children {
        sessions.remove(&child_id);
    }
}

fn remove_orphan_children(sessions: &mut HashMap<String, HubSessionRecord>) {
    let orphans: Vec<String> = sessions
        .iter()
        .filter_map(|(id, record)| {
            record
                .parent_hub_session_id
                .as_ref()
                .filter(|parent_id| !sessions.contains_key(*parent_id))
                .map(|_| id.clone())
        })
        .collect();
    for orphan_id in orphans {
        sessions.remove(&orphan_id);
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
            HubFrame::ChildRegister(reg) => {
                if let Some((hub_session_id, _)) = active_session.as_ref() {
                    state.register_child(hub_session_id, connection_id, reg);
                }
            }
            HubFrame::ChildRetire { child_id } => {
                if let Some((hub_session_id, _)) = active_session.as_ref() {
                    state.retire_child(hub_session_id, connection_id, &child_id);
                }
            }
            HubFrame::ChildSyncComplete => {
                if let Some((hub_session_id, _)) = active_session.as_ref() {
                    state.complete_child_sync(hub_session_id, connection_id);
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
    PwaAsset {
        path: String,
    },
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
    if let Some(rest) = path.strip_prefix("/assets/") {
        if !rest.is_empty()
            && rest
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        {
            return Ok(Some(Route::PwaAsset {
                path: path.to_string(),
            }));
        }
        return Ok(None);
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
        Route::PwaAsset { path } => {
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
            let Some((_, content_type, body)) = HUB_PWA_ASSETS
                .iter()
                .find(|(asset_path, _, _)| *asset_path == path)
            else {
                send_json_error(&mut stream, &mut access, 404, "Not Found", "not found").await?;
                return Ok(());
            };
            send_static_response(
                &mut stream,
                &mut access,
                content_type,
                &[
                    ("X-Content-Type-Options", "nosniff"),
                    ("Cache-Control", HUB_PWA_ASSET_CACHE_CONTROL),
                ],
                body,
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
        | Route::PwaAsset { .. }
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
        | Route::PwaAsset { .. }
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
    let oldest_seq = replay.front().map(|stored| stored.first_seq());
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
        .filter_map(|stored| stored.after(cursor.seq))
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
            Some(record) if record.parent_hub_session_id.is_some() => {
                Err((403, "Forbidden", "child sessions are view-only"))
            }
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

    thread_local! {
        static THREAD_CAPTURE: std::cell::RefCell<Option<CaptureLogs>> =
            const { std::cell::RefCell::new(None) };
    }

    /// Hands each formatted event to the `CaptureLogs` its emitting thread
    /// installed, and discards it on every other thread.
    struct ThreadCaptureWriter;

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for ThreadCaptureWriter {
        type Writer = tracing_subscriber::fmt::writer::OptionalWriter<CaptureLogs>;

        fn make_writer(&'a self) -> Self::Writer {
            THREAD_CAPTURE
                .with(|capture| capture.borrow().clone())
                .into()
        }
    }

    /// Stops the current thread's capture when dropped.
    struct CaptureGuard;

    impl Drop for CaptureGuard {
        fn drop(&mut self) {
            THREAD_CAPTURE.with(|capture| capture.borrow_mut().take());
        }
    }

    /// Captures the INFO-and-above events emitted on the current thread until
    /// the guard drops, so the test's runtime must be `current_thread`.
    ///
    /// The subscriber is the process-wide global default rather than a
    /// per-test `set_default`: tracing caches a callsite's interest when it is
    /// first hit, and while at most one dispatcher is registered that interest
    /// comes from the default of the thread that first reaches the callsite.
    /// Another test thread first reaching a hub log callsite with no
    /// subscriber of its own would cache it as never enabled, and this
    /// thread's scoped subscriber would then miss the event. With one global
    /// subscriber every thread computes the same interest.
    fn install_capture_subscriber(logs: &CaptureLogs) -> CaptureGuard {
        static GLOBAL: std::sync::Once = std::sync::Once::new();
        GLOBAL.call_once(|| {
            let subscriber = tracing_subscriber::fmt()
                .with_ansi(false)
                .with_max_level(tracing::Level::INFO)
                .with_writer(ThreadCaptureWriter)
                .finish();
            tracing::subscriber::set_global_default(subscriber)
                .expect("no other global subscriber in the hrdr-agent tests");
            // Registering the dispatcher rebuilt every interest before it
            // became the global default, so a callsite first reached on
            // another thread in between was cached as never enabled.
            tracing::callsite::rebuild_interest_cache();
        });
        THREAD_CAPTURE.with(|capture| {
            let previous = capture.borrow_mut().replace(logs.clone());
            assert!(
                previous.is_none(),
                "log capture already active on this thread"
            );
        });
        CaptureGuard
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
            child_id: None,
            truncated: false,
        }
    }

    struct TestNodeHub {
        server: HubServerHandle,
        http: reqwest::Client,
        base_url: String,
        token: String,
        hub_id: String,
        node_fingerprint: String,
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
            node_fingerprint: fp,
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

    fn pwa_html_asset_paths(html: &str) -> Vec<String> {
        let mut paths = Vec::new();
        for prefix in ["src=\"/assets/", "href=\"/assets/"] {
            let mut search = html;
            while let Some(position) = search.find(prefix) {
                let path_start = position + prefix.len() - "/assets/".len();
                let rest = &search[path_start..];
                let end = rest.find('"').expect("unterminated asset attribute");
                paths.push(rest[..end].to_string());
                search = &search[position + prefix.len()..];
            }
        }
        paths.sort();
        paths.dedup();
        paths
    }

    fn pwa_expected_content_type(path: &str) -> &'static str {
        match path.rsplit_once('.').map(|(_, ext)| ext) {
            Some("js") => "text/javascript; charset=utf-8",
            Some("css") => "text/css; charset=utf-8",
            Some("png") => "image/png",
            Some("svg") => "image/svg+xml",
            Some("json") | Some("webmanifest") => "application/json; charset=utf-8",
            _ => panic!("unexpected built PWA asset extension: {path}"),
        }
    }

    fn embedded_pwa_asset(path: &str) -> (&'static str, &'static [u8]) {
        HUB_PWA_ASSETS
            .iter()
            .find(|(asset_path, _, _)| *asset_path == path)
            .map(|(_, content_type, bytes)| (*content_type, *bytes))
            .unwrap_or_else(|| panic!("missing embedded PWA asset {path}"))
    }

    /// Attribute names that inline a style or event handler, parsed
    /// quote-aware and skipping comments, doctypes, processing instructions
    /// and closing tags.
    fn inline_style_or_event_attrs(html: &str) -> Vec<String> {
        let bytes = html.as_bytes();
        let mut found = Vec::new();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] != b'<' {
                i += 1;
                continue;
            }
            if html[i..].starts_with("<!--") {
                let Some(end) = html[i + 4..].find("-->") else {
                    break;
                };
                i += 4 + end + 3;
                continue;
            }
            if html[i..].starts_with("</")
                || html[i..].starts_with("<!")
                || html[i..].starts_with("<?")
            {
                let Some(end) = html[i..].find('>') else {
                    break;
                };
                i += end + 1;
                continue;
            }
            let mut j = i + 1;
            if j >= bytes.len() || !bytes[j].is_ascii_alphabetic() {
                i += 1;
                continue;
            }
            while j < bytes.len()
                && !bytes[j].is_ascii_whitespace()
                && bytes[j] != b'>'
                && bytes[j] != b'/'
            {
                j += 1;
            }
            loop {
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j >= bytes.len() {
                    break;
                }
                if bytes[j] == b'>' {
                    j += 1;
                    break;
                }
                if bytes[j] == b'/' {
                    j += 1;
                    continue;
                }
                let name_start = j;
                while j < bytes.len()
                    && !bytes[j].is_ascii_whitespace()
                    && bytes[j] != b'='
                    && bytes[j] != b'>'
                    && bytes[j] != b'/'
                {
                    j += 1;
                }
                if j == name_start {
                    j += 1;
                    continue;
                }
                let name = html[name_start..j].to_ascii_lowercase();
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < bytes.len() && bytes[j] == b'=' {
                    j += 1;
                    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    if j < bytes.len() && (bytes[j] == b'"' || bytes[j] == b'\'') {
                        let quote = bytes[j];
                        j += 1;
                        while j < bytes.len() && bytes[j] != quote {
                            j += 1;
                        }
                        if j < bytes.len() {
                            j += 1;
                        }
                    } else {
                        while j < bytes.len() && !bytes[j].is_ascii_whitespace() && bytes[j] != b'>'
                        {
                            j += 1;
                        }
                    }
                }
                let is_event = name.len() > 2
                    && name.starts_with("on")
                    && name[2..].bytes().all(|b| b.is_ascii_alphabetic());
                if name == "style" || is_event {
                    found.push(name);
                }
            }
            i = j;
        }
        found
    }

    #[test]
    fn pwa_inline_attribute_scanner_catches_spaced_and_quoted_forms() {
        assert_eq!(
            inline_style_or_event_attrs("<div style = \"color:red\">"),
            ["style"]
        );
        assert_eq!(
            inline_style_or_event_attrs("<div onclick = \"x()\">"),
            ["onclick"]
        );
        assert_eq!(
            inline_style_or_event_attrs("<div STYLE = 'x' ONLOAD = \"y()\">"),
            ["style", "onload"]
        );
        assert!(
            inline_style_or_event_attrs("<div title=\"a onclick=x style=y\">").is_empty(),
            "quoted attribute values must not trip the scanner"
        );
        assert!(
            inline_style_or_event_attrs(
                "<!-- <div onclick=\"x()\"> --><!doctype html><div data-style=\"onclick=x\" title=\"a > b\"></div>"
            )
            .is_empty(),
            "comments, doctypes and non-handler attributes must not trip the scanner"
        );
        assert_eq!(
            inline_style_or_event_attrs("<div\n  onclick = \"x()\"\n  style = \"y\" >"),
            ["onclick", "style"]
        );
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
            let cache_control = resp
                .headers()
                .get("cache-control")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            assert_eq!(cache_control, "no-cache");

            let body = resp.text().await.expect("PWA html body");
            assert_eq!(body, HUB_PWA_HTML);
            assert!(body.contains("hrdr hub"), "missing title in {path}");
            assert!(body.contains("<link rel=\"manifest\" href=\"/manifest.webmanifest\""));
            assert!(body.contains("<link rel=\"icon\" href=\"/icon-192.png\""));
            assert!(body.contains("<link rel=\"apple-touch-icon\" href=\"/icon-192.png\""));
            assert!(
                !body.contains("<style"),
                "built PWA shell must not contain inline styles"
            );
            let inline_attrs = inline_style_or_event_attrs(&body);
            assert!(
                inline_attrs.is_empty(),
                "built PWA shell must not contain inline style or event-handler attributes: {inline_attrs:?}"
            );
            let script_tags: Vec<&str> = body
                .split("<script")
                .skip(1)
                .map(|rest| rest.split('>').next().unwrap_or(""))
                .collect();
            assert!(
                !script_tags.is_empty(),
                "built PWA shell must load its compiled script"
            );
            for tag in &script_tags {
                assert!(
                    tag.contains("src=\"/assets/"),
                    "every script tag must be an external built asset: {tag:?}"
                );
            }
            let asset_paths = pwa_html_asset_paths(&body);
            assert!(
                asset_paths.iter().any(|asset| asset.ends_with(".js")),
                "built PWA shell must reference a JS bundle"
            );
            assert!(
                asset_paths.iter().any(|asset| asset.ends_with(".css")),
                "built PWA shell must reference a CSS bundle"
            );
            let mut expected_assets: Vec<String> = HUB_PWA_ASSETS
                .iter()
                .map(|(asset_path, _, _)| (*asset_path).to_string())
                .collect();
            expected_assets.sort();
            assert_eq!(
                asset_paths, expected_assets,
                "every embedded built asset must be referenced by index.html and served"
            );

            for asset_path in &asset_paths {
                let (embedded_type, expected_bytes) = embedded_pwa_asset(asset_path);
                let expected_type = pwa_expected_content_type(asset_path);
                assert_eq!(
                    embedded_type, expected_type,
                    "embedded content-type mapping for {asset_path}"
                );
                let asset_resp = http
                    .get(format!("{base_url}{asset_path}"))
                    .send()
                    .await
                    .unwrap_or_else(|err| panic!("GET {asset_path}: {err}"));
                assert_eq!(asset_resp.status().as_u16(), 200, "GET {asset_path}");
                assert_eq!(
                    asset_resp
                        .headers()
                        .get("content-type")
                        .and_then(|v| v.to_str().ok()),
                    Some(expected_type),
                    "content-type for {asset_path}"
                );
                assert_eq!(
                    asset_resp
                        .headers()
                        .get("cache-control")
                        .and_then(|v| v.to_str().ok()),
                    Some(HUB_PWA_ASSET_CACHE_CONTROL),
                    "immutable cache policy for {asset_path}"
                );
                assert_eq!(
                    asset_resp
                        .headers()
                        .get("x-content-type-options")
                        .and_then(|v| v.to_str().ok()),
                    Some("nosniff")
                );
                let bytes = asset_resp.bytes().await.expect("embedded asset body");
                assert_eq!(
                    bytes.as_ref(),
                    expected_bytes,
                    "embedded bytes for {asset_path}"
                );

                if asset_path.ends_with(".js") {
                    let source = String::from_utf8_lossy(&bytes);
                    assert!(
                        !source.contains("new EventSource"),
                        "PWA must not use EventSource"
                    );
                    assert!(
                        !source.contains("?token="),
                        "PWA must keep tokens out of URLs"
                    );
                    assert!(
                        !source.contains("tokenQuery"),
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
                            !source.contains(forbidden),
                            "PWA must not contain removed approval identifier {forbidden:?}"
                        );
                    }
                }
            }

            let post_asset = http
                .post(format!("{base_url}{}", asset_paths[0]))
                .send()
                .await
                .expect("POST built asset");
            assert_eq!(post_asset.status().as_u16(), 405);
        }

        let missing_asset = http
            .get(format!("{base_url}/assets/not-built.js"))
            .send()
            .await
            .expect("GET missing built asset");
        assert_eq!(missing_asset.status().as_u16(), 404);
        let traversal_asset = http
            .get(format!("{base_url}/assets/..%2findex.html"))
            .send()
            .await
            .expect("GET traversal asset");
        assert_eq!(traversal_asset.status().as_u16(), 404);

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
        assert_eq!(
            manifest_resp
                .headers()
                .get("cache-control")
                .and_then(|v| v.to_str().ok()),
            Some("no-cache")
        );
        assert_eq!(
            manifest_resp
                .headers()
                .get("x-content-type-options")
                .and_then(|v| v.to_str().ok()),
            Some("nosniff")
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

        let expected_csp = "default-src 'self'; script-src 'self'; style-src 'self'; connect-src 'self'; img-src 'self'; manifest-src 'self'; worker-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'";
        assert_eq!(HUB_PWA_CSP, expected_csp);
        assert!(expected_csp.contains("worker-src 'self'"));
        assert!(expected_csp.contains("script-src 'self'"));
        assert!(expected_csp.contains("style-src 'self'"));
        assert!(!expected_csp.contains("unsafe-inline"));
        assert!(!expected_csp.contains("http"));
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
        assert!(sw_body.contains("hrdr-hub-shell-v2"));
        assert!(!sw_body.contains("hrdr-hub-shell-v1"));
        let shell_list_start = sw_body
            .find("const SHELL_PATHS = [")
            .expect("service worker shell list");
        let shell_list_end = sw_body[shell_list_start..]
            .find("];")
            .expect("service worker shell list end");
        let shell_list = &sw_body[shell_list_start..shell_list_start + shell_list_end];
        for shell_path in [
            "/",
            "/index.html",
            "/manifest.webmanifest",
            "/icon-192.png",
            "/icon-512.png",
        ] {
            assert!(
                shell_list.contains(&format!("{shell_path:?}")),
                "service worker precache missing {shell_path}"
            );
        }
        let html_assets = pwa_html_asset_paths(HUB_PWA_HTML);
        assert!(!html_assets.is_empty());
        for asset_path in &html_assets {
            assert!(
                shell_list.contains(&format!("{asset_path:?}")),
                "service worker precache missing built asset {asset_path}"
            );
        }
        assert!(!shell_list.contains("\"/sw.js\""));
        assert!(!shell_list.contains("\"/api"));
        assert!(sw_body.contains("CACHE_PREFIX = \"hrdr-hub-shell-\""));

        let post_sw = http
            .post(format!("{base_url}/sw.js"))
            .send()
            .await
            .expect("POST /sw.js");
        assert_eq!(post_sw.status().as_u16(), 405);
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
            child_id: None,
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
            child_id: None,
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
            // Notices, not deltas: a run of deltas would fold instead of evict.
            event: HubEvent::Notice {
                message: "x".repeat(120),
            },
            child_id: None,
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
            assert_eq!(record.replay_bytes, 805);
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
                child_id: None,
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
            child_id: None,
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

    /// Send `events` from the node, waiting for the hub to accept each batch so
    /// the node's bounded outbox never has to drop one.
    async fn send_accepted(hub: &TestNodeHub, events: Vec<HubEvent>) {
        const BATCH: usize = 64;
        let base = hub.server.metrics().events_accepted;
        let mut sent = 0u64;
        for batch in events.chunks(BATCH) {
            for event in batch {
                hub.node.send_event(event.clone());
            }
            sent += batch.len() as u64;
            timeout(Duration::from_secs(10), async {
                while hub.server.metrics().events_accepted < base + sent {
                    sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("hub accepts every sent event");
        }
    }

    #[tokio::test]
    async fn a_new_subscriber_still_replays_tool_calls_behind_long_delta_runs() {
        const ROUNDS: usize = 4;
        let hub = start_hub_with_node("sess-sse-folded").await;
        let mut events = vec![HubEvent::TurnStart];
        let mut reasoning = String::new();
        for round in 0..ROUNDS {
            // One reply alone streams more deltas than the ring holds events.
            for i in 0..DEFAULT_HUB_REPLAY_CAPACITY {
                let text = format!("r{round}-{i} ");
                reasoning.push_str(&text);
                events.push(HubEvent::ReasoningDelta { text });
            }
            let id = format!("call_{round}");
            events.push(HubEvent::ToolStart {
                id: id.clone(),
                name: "shell".to_string(),
                args: r#"{"command":"echo hi"}"#.to_string(),
            });
            events.push(HubEvent::ToolOutput {
                id: id.clone(),
                chunk: "hi\n".to_string(),
            });
            events.push(HubEvent::ToolEnd {
                id,
                name: "shell".to_string(),
                result: "hi".to_string(),
                ok: true,
            });
        }
        events.push(HubEvent::TurnEnd { error: None });
        send_accepted(&hub, events).await;

        let mut sse = open_sse_stream(hub.server.http_addr(), &hub.hub_id, &hub.token).await;
        let mut replayed = Vec::new();
        loop {
            let envelope = timeout(Duration::from_secs(5), read_next_sse_envelope(&mut sse))
                .await
                .expect("replayed event");
            let done = matches!(envelope.event, HubEvent::TurnEnd { .. });
            replayed.push(envelope.event);
            if done {
                break;
            }
        }
        let tool_starts: Vec<&str> = replayed
            .iter()
            .filter_map(|event| match event {
                HubEvent::ToolStart { id, .. } => Some(id.as_str()),
                _ => None,
            })
            .collect();
        let expected: Vec<String> = (0..ROUNDS).map(|round| format!("call_{round}")).collect();
        assert_eq!(tool_starts, expected, "every tool call is replayed");
        assert_eq!(
            replayed
                .iter()
                .filter(|event| matches!(event, HubEvent::ToolEnd { ok: true, .. }))
                .count(),
            ROUNDS,
            "every tool call's end is replayed"
        );
        let replayed_reasoning: String = replayed
            .iter()
            .filter_map(|event| match event {
                HubEvent::ReasoningDelta { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(replayed_reasoning, reasoning, "no reasoning is lost");
        assert_eq!(hub.server.metrics().replay_evicted, 0);
    }

    /// The `(seq, event)` pairs a subscriber whose cursor is `seq` is sent,
    /// checking each stored JSON is its envelope.
    fn resume_from(record: &HubSessionRecord, seq: u64) -> Vec<(u64, HubEvent)> {
        let cursor = HubStreamCursor {
            stream_epoch: record.stream_epoch.clone(),
            seq,
        };
        let plan = plan_stream_catch_up(&record.stream_epoch, &record.replay, Some(&cursor));
        assert!(plan.control.is_none(), "no gap at seq {seq}");
        plan.events
            .iter()
            .map(|stored| {
                let parsed: HubEventEnvelope =
                    serde_json::from_str(&stored.json).expect("stored JSON parses");
                assert_eq!(parsed, stored.envelope, "JSON matches the envelope");
                (parsed.seq, parsed.event)
            })
            .collect()
    }

    fn reasoning(text: &str) -> HubEvent {
        HubEvent::ReasoningDelta {
            text: text.to_string(),
        }
    }

    #[test]
    fn a_cursor_inside_a_folded_delta_run_resumes_with_the_unseen_suffix() {
        let state = test_hub_state();
        let (hub_id, _commands) = register_test_session(&state, "sess-fold");
        let mut sessions = state.sessions.lock().unwrap();
        let record = sessions.get_mut(&hub_id).expect("registered record");
        record.replay_capacity = 5;
        let output = |id: &str, chunk: &str| HubEvent::ToolOutput {
            id: id.to_string(),
            chunk: chunk.to_string(),
        };
        let notice = HubEvent::Notice {
            message: "n".to_string(),
        };
        for event in [
            reasoning("a"),
            reasoning("b"),
            HubEvent::TextDelta {
                text: "c".to_string(),
            },
            output("t1", "x"),
            output("t2", "y"),
            output("t2", "z"),
            // The ring is full: the run that just ended folds, then the one
            // that ended while there was room, and nothing is evicted.
            notice.clone(),
        ] {
            assert!(record.push_event(event, false, 1, &state.metrics));
        }
        assert_eq!(state.metrics.snapshot().replay_evicted, 0);
        let retained: Vec<(u64, HubEvent)> = record
            .replay
            .iter()
            .map(|stored| (stored.envelope.seq, stored.envelope.event.clone()))
            .collect();
        assert_eq!(
            retained,
            vec![
                (2, reasoning("ab")),
                (
                    3,
                    HubEvent::TextDelta {
                        text: "c".to_string()
                    }
                ),
                (4, output("t1", "x")),
                (6, output("t2", "yz")),
                (7, notice.clone()),
            ],
            "only consecutive deltas of one kind and one call fold"
        );
        assert_eq!(
            record.replay_bytes,
            record
                .replay
                .iter()
                .map(|stored| stored.bytes)
                .sum::<usize>()
        );

        let from_one = resume_from(record, 1);
        assert_eq!(
            from_one[0],
            (2, reasoning("b")),
            "a cursor inside the run gets only its unseen suffix"
        );
        assert_eq!(from_one.len(), 5);
        assert_eq!(
            resume_from(record, 2)[0].0,
            3,
            "a cursor at a run's end skips it"
        );
        assert_eq!(resume_from(record, 5)[0], (6, output("t2", "z")));

        let full = plan_stream_catch_up(&record.stream_epoch, &record.replay, None);
        assert_eq!(full.events[0].envelope.event, reasoning("ab"));
        let stale = HubStreamCursor {
            stream_epoch: record.stream_epoch.clone(),
            seq: 0,
        };
        let plan = plan_stream_catch_up(&record.stream_epoch, &record.replay, Some(&stale));
        assert!(
            plan.control.is_none(),
            "the folded run still starts at seq 1, so nothing is missing"
        );
        assert_eq!(
            plan.events[0].envelope,
            HubEventEnvelope {
                seq: 2,
                event: reasoning("ab"),
                ..plan.events[0].envelope.clone()
            },
            "a cursor before the run gets all of it"
        );
    }

    #[test]
    fn a_run_longer_than_the_text_cap_folds_into_chunks_that_resume_exactly() {
        const DELTA: &str = "日本語 ";
        let state = test_hub_state();
        let (hub_id, _commands) = register_test_session(&state, "sess-fold-cap");
        let mut sessions = state.sessions.lock().unwrap();
        let record = sessions.get_mut(&hub_id).expect("registered record");
        record.replay_capacity = 3;
        let deltas = HUB_EVENT_TEXT_MAX_BYTES * 3 / 2 / DELTA.len();
        for _ in 0..deltas {
            assert!(record.push_event(reasoning(DELTA), false, 1, &state.metrics));
        }
        assert!(record.push_event(
            HubEvent::Notice {
                message: "end".to_string()
            },
            false,
            1,
            &state.metrics
        ));
        assert_eq!(state.metrics.snapshot().replay_evicted, 0);
        let chunks: Vec<(u64, u64, &str)> = record
            .replay
            .iter()
            .filter_map(|stored| {
                let text = delta_text(&stored.envelope.event)?;
                Some((stored.first_seq(), stored.envelope.seq, text))
            })
            .collect();
        assert_eq!(chunks.len(), 2, "the run splits at the text cap");
        for (_, _, text) in &chunks {
            assert!(text.len() <= HUB_EVENT_TEXT_MAX_BYTES);
        }
        let joined: String = chunks.iter().map(|(_, _, text)| *text).collect();
        assert_eq!(
            joined,
            DELTA.repeat(deltas),
            "the chunks concatenate exactly"
        );

        let (second_first, second_last, _) = chunks[1];
        let cursor = second_first + 10;
        assert!(
            cursor < second_last,
            "the cursor is inside the second chunk"
        );
        let resumed: String = resume_from(record, cursor)
            .into_iter()
            .filter_map(|(_, event)| delta_text(&event).map(str::to_string))
            .collect();
        let unseen = deltas - usize::try_from(cursor).unwrap();
        assert_eq!(resumed, DELTA.repeat(unseen));
    }

    #[test]
    fn a_cursor_inside_a_refolded_entry_resumes_with_the_unseen_suffix() {
        let stored = |seq: u64, text: &str| {
            Arc::new(
                StoredHubEvent::new(
                    HubEventEnvelope {
                        seq,
                        stream_epoch: "e".repeat(32),
                        ts: 1,
                        session_id: "sess".to_string(),
                        event: reasoning(text),
                        truncated: false,
                    },
                    Vec::new(),
                )
                .expect("serializes"),
            )
        };
        let [ab] = <[_; 1]>::try_from(fold_delta_run(vec![stored(1, "a"), stored(2, "bb")]))
            .ok()
            .expect("one folded entry");
        let [abc] = <[_; 1]>::try_from(fold_delta_run(vec![ab, stored(3, "ccc")]))
            .ok()
            .expect("one refolded entry");
        assert_eq!(abc.envelope.event, reasoning("abbccc"));
        assert_eq!(abc.first_seq(), 1);
        let text_after = |seq: u64| {
            abc.after(seq)
                .map(|entry| (entry.envelope.seq, entry.envelope.event.clone()))
        };
        assert_eq!(text_after(0), Some((3, reasoning("abbccc"))));
        assert_eq!(text_after(1), Some((3, reasoning("bbccc"))));
        assert_eq!(text_after(2), Some((3, reasoning("ccc"))));
        assert_eq!(text_after(3), None);
    }

    /// Bytes passed through a fold per byte pushed, and how many times the open
    /// run was folded early, over `runs` runs of `run_deltas` deltas of `delta`
    /// each ending in a notice, on a ring of `capacity` events and `max_bytes`
    /// bytes.
    fn fold_work_per_byte(
        capacity: usize,
        max_bytes: usize,
        runs: usize,
        run_deltas: usize,
        delta: &str,
    ) -> (f64, usize) {
        let state = test_hub_state();
        let (hub_id, _commands) = register_test_session(&state, "sess-fold-work");
        let mut sessions = state.sessions.lock().unwrap();
        let record = sessions.get_mut(&hub_id).expect("registered record");
        record.replay_capacity = capacity;
        record.replay_max_bytes = max_bytes;
        for run in 0..runs {
            for _ in 0..run_deltas {
                assert!(record.push_event(reasoning(delta), false, 1, &state.metrics));
            }
            assert!(record.push_event(
                HubEvent::Notice {
                    message: format!("end {run}")
                },
                false,
                1,
                &state.metrics
            ));
        }
        assert!(
            state.metrics.snapshot().replay_evicted > 0,
            "the ring filled and turned over"
        );
        (
            record.delta_runs.work as f64 / record.delta_runs.pushed_bytes as f64,
            record.delta_runs.open_folds,
        )
    }

    #[test]
    fn folding_does_work_in_proportion_to_what_was_pushed() {
        // An early fold of a streaming run happens only once the entries after
        // its head outweigh the head, so it folds at most twice the bytes
        // pushed since the previous one; the fold when the run ends passes
        // them about once more, for an analytic worst case of about three.
        // Measured 2026-12-21: 1.04 on the count-bound ring and 1.36 on the
        // byte-bound one, against 3.60 when the open run refolds on every
        // event and 15.59 when the ring is swept on every insert. The bound
        // is a margin above the first two and below both of those.
        const MAX_FOLDED_PER_PUSHED: f64 = 1.75;
        let (by_count, _) =
            fold_work_per_byte(200, DEFAULT_HUB_REPLAY_MAX_BYTES, 400, 30, "token ");
        assert!(
            by_count <= MAX_FOLDED_PER_PUSHED,
            "{by_count} bytes folded per byte pushed"
        );
        // Long runs of one-byte deltas against the byte cap fold their open
        // run as they stream.
        let (by_bytes, open_folds) = fold_work_per_byte(200, 64 * 1024, 20, 8000, "x");
        assert!(open_folds > 0, "the open run was folded under the byte cap");
        assert!(
            by_bytes <= MAX_FOLDED_PER_PUSHED,
            "{by_bytes} bytes folded per byte pushed"
        );
    }

    /// A sub-agent view's ring after a tool call and then a run of one-byte
    /// deltas as long as the text cap allows, still streaming. Returns the
    /// tool call's `seq` and the run's length.
    fn child_view_after_a_long_run(
        record: &mut HubSessionRecord,
        metrics: &HubServerMetricCounters,
    ) -> (u64, usize) {
        record.replay_capacity = HUB_CHILD_REPLAY_CAPACITY;
        record.replay_max_bytes = HUB_CHILD_REPLAY_MAX_BYTES;
        let tool_seq = record.next_seq;
        assert!(record.push_event(
            HubEvent::ToolStart {
                id: "call_0".to_string(),
                name: "shell".to_string(),
                args: "{}".to_string(),
            },
            false,
            1,
            metrics
        ));
        let deltas = HUB_EVENT_TEXT_MAX_BYTES;
        for _ in 0..deltas {
            assert!(record.push_event(reasoning("x"), false, 1, metrics));
        }
        assert!(record.replay_bytes <= record.replay_max_bytes);
        (tool_seq, deltas)
    }

    #[test]
    fn a_streaming_run_under_the_byte_cap_does_not_evict_the_tool_call_before_it() {
        let state = test_hub_state();
        let (hub_id, _commands) = register_test_session(&state, "sess-fold-bytes");
        let mut sessions = state.sessions.lock().unwrap();
        let record = sessions.get_mut(&hub_id).expect("registered record");
        let (tool_seq, deltas) = child_view_after_a_long_run(record, &state.metrics);
        assert!(record.push_event(
            HubEvent::Notice {
                message: "end".to_string()
            },
            false,
            1,
            &state.metrics
        ));
        assert_eq!(state.metrics.snapshot().replay_evicted, 0);
        let replayed = resume_from(record, 0);
        assert!(
            matches!(&replayed[0], (seq, HubEvent::ToolStart { .. }) if *seq == tool_seq),
            "the tool call is still replayed: {:?}",
            replayed[0]
        );
        let text: String = replayed
            .iter()
            .filter_map(|(_, event)| delta_text(event))
            .collect();
        assert_eq!(text, "x".repeat(deltas));
    }

    #[test]
    fn a_run_past_the_text_cap_after_early_folds_splits_into_chunks_that_resume_exactly() {
        let state = test_hub_state();
        let (hub_id, _commands) = register_test_session(&state, "sess-fold-early-cap");
        let mut sessions = state.sessions.lock().unwrap();
        let record = sessions.get_mut(&hub_id).expect("registered record");
        record.replay_capacity = HUB_CHILD_REPLAY_CAPACITY;
        record.replay_max_bytes = HUB_CHILD_REPLAY_MAX_BYTES;
        assert!(record.push_event(
            HubEvent::ToolStart {
                id: "call_0".to_string(),
                name: "shell".to_string(),
                args: "{}".to_string(),
            },
            false,
            1,
            &state.metrics
        ));
        let deltas = HUB_EVENT_TEXT_MAX_BYTES * 3 / 2;
        for _ in 0..deltas {
            assert!(record.push_event(reasoning("x"), false, 1, &state.metrics));
        }
        let end_seq = record.next_seq;
        assert!(record.push_event(
            HubEvent::Notice {
                message: "end".to_string()
            },
            false,
            1,
            &state.metrics
        ));
        assert!(record.delta_runs.open_folds > 0, "the run folded early");
        assert_eq!(state.metrics.snapshot().replay_evicted, 0);

        let chunks: Vec<&StoredHubEvent> = record
            .replay
            .iter()
            .filter(|stored| delta_text(&stored.envelope.event).is_some())
            .map(Arc::as_ref)
            .collect();
        let folded: Vec<&&StoredHubEvent> = chunks
            .iter()
            .filter(|stored| stored.delta_ends.len() > 1)
            .collect();
        assert!(folded.len() >= 2, "the run splits at the text cap");
        let mut joined = String::new();
        for chunk in &chunks {
            let text = delta_text(&chunk.envelope.event).expect("a delta");
            assert!(text.len() <= HUB_EVENT_TEXT_MAX_BYTES);
            joined.push_str(text);
        }
        assert_eq!(joined, "x".repeat(deltas), "the chunks join back exactly");

        for chunk in folded {
            let cursor = chunk.first_seq() + chunk.delta_ends.len() as u64 / 2;
            assert!(
                cursor < chunk.envelope.seq,
                "the cursor is inside the chunk"
            );
            let resumed: String = resume_from(record, cursor)
                .iter()
                .filter_map(|(_, event)| delta_text(event))
                .collect();
            let unseen = usize::try_from(end_seq - 1 - cursor).unwrap();
            assert_eq!(resumed, "x".repeat(unseen), "resuming at seq {cursor}");
        }
    }

    #[test]
    fn a_cursor_inside_the_folded_part_of_a_streaming_run_resumes_with_the_unseen_suffix() {
        let state = test_hub_state();
        let (hub_id, _commands) = register_test_session(&state, "sess-fold-open");
        let mut sessions = state.sessions.lock().unwrap();
        let record = sessions.get_mut(&hub_id).expect("registered record");
        let (tool_seq, deltas) = child_view_after_a_long_run(record, &state.metrics);
        let head = &record.replay[1];
        assert!(
            head.delta_ends.len() > 1 && record.delta_runs.open > 1,
            "the run is still streaming on from a folded entry"
        );
        let seen = 100;
        assert!(
            tool_seq + seen < head.envelope.seq,
            "the cursor is in the fold"
        );
        let resumed: String = resume_from(record, tool_seq + seen)
            .iter()
            .filter_map(|(_, event)| delta_text(event))
            .collect();
        assert_eq!(resumed, "x".repeat(deltas - seen as usize));
    }

    #[tokio::test]
    async fn tool_events_from_a_node_reach_the_sse_stream_in_order() {
        let hub = start_hub_with_node("sess-sse-tools").await;
        let events = vec![
            HubEvent::TurnStart,
            HubEvent::TextDelta {
                text: "looking".to_string(),
            },
            HubEvent::ToolStart {
                id: "call_1".to_string(),
                name: "read".to_string(),
                args: r#"{"path":"src/main.rs"}"#.to_string(),
            },
            HubEvent::ToolOutput {
                id: "call_1".to_string(),
                chunk: "fn main() {}\n".to_string(),
            },
            HubEvent::ToolEnd {
                id: "call_1".to_string(),
                name: "read".to_string(),
                result: "fn main() {}\n".to_string(),
                ok: true,
            },
            HubEvent::TurnEnd { error: None },
        ];
        for event in events.clone() {
            hub.node.send_event(event);
        }
        let mut sse = open_sse_stream(hub.server.http_addr(), &hub.hub_id, &hub.token).await;
        let mut received = Vec::new();
        for _ in 0..events.len() {
            let envelope = timeout(Duration::from_secs(5), read_next_sse_envelope(&mut sse))
                .await
                .expect("tool event reaches the SSE stream");
            received.push(envelope.event);
        }
        assert_eq!(received, events);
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
                // Notices, not deltas: a run of deltas would fold instead of
                // evict.
                HubEvent::Notice {
                    message: format!("event-{i}"),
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
        // and evicting the prefix from the 500-event replay ring. Notices, not
        // deltas: a run of deltas would fold instead of evict.
        for seq in 6..=805 {
            state.record_event(
                upload(
                    "epoch-lag",
                    seq,
                    HubEvent::Notice {
                        message: format!("event-{seq}"),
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
                child_id: None,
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
                child_id: None,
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
                child_id: None,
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
                    child_id: None,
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
                child_id: None,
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
                child_id: None,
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
                child_id: None,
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
                child_id: None,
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
            let connect = timeout(Duration::from_secs(2), TcpStream::connect(addr)).await;
            assert!(
                !matches!(connect, Ok(Ok(_))),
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
    fn a_log_capture_sees_events_whose_callsite_another_thread_hit_first() {
        fn emit_probe() {
            tracing::warn!("log capture probe event");
        }

        let logs = CaptureLogs::default();
        let _guard = install_capture_subscriber(&logs);
        std::thread::spawn(emit_probe).join().expect("probe thread");
        emit_probe();
        let text = logs.contents();
        assert_eq!(
            text.matches("log capture probe event").count(),
            1,
            "capture must see this thread's event and only that one:\n{text}"
        );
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

    fn sample_child_registration(child_id: &str) -> HubChildRegistration {
        HubChildRegistration {
            child_id: child_id.to_string(),
            label: format!("label-{child_id}"),
            provider: "anthropic".to_string(),
            model: "claude-sonnet".to_string(),
            run_state: HubRunState::Running,
        }
    }

    fn make_upload(
        epoch: &str,
        seq: u64,
        session_id: &str,
        child_id: Option<&str>,
        event: HubEvent,
    ) -> HubEventUpload {
        HubEventUpload {
            seq,
            ts: unix_now_secs(),
            session_id: session_id.to_string(),
            producer_epoch: epoch.to_string(),
            event,
            child_id: child_id.map(str::to_string),
            truncated: false,
        }
    }

    #[test]
    fn derive_child_hub_session_id_is_deterministic_domain_separated_and_collision_resistant() {
        let fp = format!("sha256:{}", "a".repeat(64));
        let id = derive_child_hub_session_id(&fp, "parent", "child-1");
        assert_eq!(id, derive_child_hub_session_id(&fp, "parent", "child-1"));
        assert_eq!(id.len(), 67);
        assert!(
            id.strip_prefix("hc_").is_some_and(|hex| hex.len() == 64
                && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
        );
        assert_ne!(id, derive_hub_session_id(&fp, "parent"));
        assert!(
            !id.starts_with("hs_"),
            "child ids must be domain-separated from parent hub ids"
        );
        assert_ne!(
            derive_child_hub_session_id(&fp, "ab", "c"),
            derive_child_hub_session_id(&fp, "a", "bc")
        );
        assert_ne!(
            derive_child_hub_session_id(&fp, "parent", "child-1"),
            derive_child_hub_session_id(&fp, "parent", "child-2")
        );
        assert_ne!(
            derive_child_hub_session_id(&fp, "parent", "child-1"),
            derive_child_hub_session_id(&fp, "other", "child-1")
        );
        assert_ne!(
            derive_child_hub_session_id(&fp, "parent", "child-1"),
            derive_child_hub_session_id(&format!("sha256:{}", "b".repeat(64)), "parent", "child-1")
        );
    }

    #[test]
    fn hub_child_record_inherits_parent_metadata_is_view_only_and_bounds_replay() {
        assert_eq!(HUB_CHILD_REPLAY_CAPACITY, 200);
        assert_eq!(HUB_CHILD_REPLAY_MAX_BYTES, 1024 * 1024);
        let state = test_hub_state();
        let fp = node_fingerprint(&state.install_key);
        let (tx, _rx) = mpsc::channel(HUB_NODE_COMMAND_QUEUE_CAPACITY);
        let parent_reg = HubSessionRegistration {
            session_id: "parent".to_string(),
            session_name: "parent-name".to_string(),
            machine: "host-a".to_string(),
            cwd: "/parent/cwd".to_string(),
            provider: "openai".to_string(),
            model: "gpt-5".to_string(),
            run_state: HubRunState::Running,
            capabilities: HubCapabilities::default(),
        };
        let parent_id = state
            .register_session(parent_reg, &fp, 1, tx)
            .expect("register parent");
        let child_reg = HubChildRegistration {
            child_id: "child-1".to_string(),
            label: "Explore".to_string(),
            provider: "anthropic".to_string(),
            model: "claude-x".to_string(),
            run_state: HubRunState::WaitingAsk,
        };
        state.register_child(&parent_id, 1, child_reg);
        let child_id = derive_child_hub_session_id(&fp, "parent", "child-1");
        let (parent_summary, child_summary, child_epoch, parent_epoch) = {
            let sessions = state.sessions.lock().unwrap();
            let parent = sessions.get(&parent_id).expect("parent record");
            assert_eq!(parent.children, HashSet::from([child_id.clone()]));
            let parent_summary = parent.summary();
            assert_eq!(parent_summary.parent_hub_session_id, None);
            assert_eq!(parent_summary.child_label, None);
            let child = sessions.get(&child_id).expect("child record");
            assert_eq!(child.registration.session_id, "child-1");
            assert_eq!(child.registration.session_name, "parent-name");
            assert_eq!(child.registration.machine, "host-a");
            assert_eq!(child.registration.cwd, "/parent/cwd");
            assert_eq!(child.registration.provider, "anthropic");
            assert_eq!(child.registration.model, "claude-x");
            assert_eq!(child.registration.run_state, HubRunState::WaitingAsk);
            assert_eq!(
                child.registration.capabilities,
                HubCapabilities {
                    live_stream: true,
                    interrupt: false,
                    ask: false,
                }
            );
            assert!(child.connected);
            assert_eq!(child.connection_id, 1);
            assert!(child.command_tx.is_none());
            assert_eq!(
                child.parent_hub_session_id.as_deref(),
                Some(parent_id.as_str())
            );
            assert_eq!(child.child_label.as_deref(), Some("Explore"));
            assert!(child.children.is_empty());
            assert_eq!(child.replay_capacity, HUB_CHILD_REPLAY_CAPACITY);
            assert_eq!(child.replay_max_bytes, HUB_CHILD_REPLAY_MAX_BYTES);
            assert_eq!(child.replay_capacity, 200);
            assert_eq!(child.replay_max_bytes, 1024 * 1024);
            assert_ne!(child.stream_epoch, parent.stream_epoch);
            (
                parent_summary,
                child.summary(),
                child.stream_epoch.clone(),
                parent.stream_epoch.clone(),
            )
        };
        assert_eq!(
            child_summary.parent_hub_session_id.as_deref(),
            Some(parent_id.as_str())
        );
        assert_eq!(child_summary.child_label.as_deref(), Some("Explore"));
        assert_eq!(child_summary.run_state, HubRunState::WaitingAsk);
        assert_eq!(child_summary.session_id, "child-1");
        assert_eq!(child_summary.session_name, "parent-name");
        assert_eq!(child_summary.machine, "host-a");
        assert_eq!(child_summary.cwd, "/parent/cwd");
        assert_eq!(
            child_summary.capabilities,
            HubCapabilities {
                live_stream: true,
                interrupt: false,
                ask: false,
            }
        );
        assert_ne!(child_epoch, parent_epoch);

        let parent_json = serde_json::to_value(&parent_summary).expect("parent summary json");
        assert!(parent_json.get("parent_hub_session_id").is_none());
        assert!(parent_json.get("child_label").is_none());
        let old_parent_json = serde_json::json!({
            "hub_session_id": "hs_legacy",
            "session_id": "legacy",
            "node_fingerprint": "sha256:legacy",
            "session_name": "legacy",
            "machine": "old",
            "cwd": "/old",
            "provider": "openai",
            "model": "gpt-4",
            "run_state": "idle",
            "connected": true,
            "last_seen_ts": 1,
            "capabilities": {"live_stream": true, "interrupt": true, "ask": true},
            "event_count": 0
        });
        let old_parent: HubSessionSummary =
            serde_json::from_value(old_parent_json).expect("legacy summary parses");
        assert_eq!(old_parent.parent_hub_session_id, None);
        assert_eq!(old_parent.child_label, None);
        let child_json = serde_json::to_value(&child_summary).expect("child summary json");
        assert_eq!(child_json["parent_hub_session_id"], parent_id);
        assert_eq!(child_json["child_label"], "Explore");
        assert_eq!(child_json["run_state"], "waiting_ask");
        assert_eq!(
            serde_json::from_value::<HubSessionSummary>(child_json).expect("child summary parses"),
            child_summary
        );

        // A smaller hub replay config caps the child record below its own caps.
        let small_state = test_hub_state();
        let small_fp = node_fingerprint(&small_state.install_key);
        let mut small_state = small_state;
        small_state.replay_capacity = 50;
        small_state.replay_max_bytes = HUB_EVENT_MAX_BYTES;
        let (tx, _rx) = mpsc::channel(HUB_NODE_COMMAND_QUEUE_CAPACITY);
        let small_parent_id = small_state
            .register_session(sample_registration("small-parent"), &small_fp, 1, tx)
            .expect("register small parent");
        small_state.register_child(
            &small_parent_id,
            1,
            sample_child_registration("small-child"),
        );
        let small_child_id = derive_child_hub_session_id(&small_fp, "small-parent", "small-child");
        let sessions = small_state.sessions.lock().unwrap();
        let small_child = sessions.get(&small_child_id).expect("small child record");
        assert_eq!(small_child.replay_capacity, 50);
        assert_eq!(small_child.replay_max_bytes, HUB_EVENT_MAX_BYTES);
    }

    #[test]
    fn a_finished_child_reports_the_finished_run_state_in_its_summary() {
        let state = test_hub_state();
        let fp = node_fingerprint(&state.install_key);
        let (tx, _rx) = mpsc::channel(HUB_NODE_COMMAND_QUEUE_CAPACITY);
        let parent_id = state
            .register_session(sample_registration("parent-finish"), &fp, 1, tx)
            .expect("register parent");
        state.register_child(&parent_id, 1, sample_child_registration("child-finish"));
        let mut finished = sample_child_registration("child-finish");
        finished.run_state = HubRunState::Finished;
        state.register_child(&parent_id, 1, finished);

        let child_hub_id = derive_child_hub_session_id(&fp, "parent-finish", "child-finish");
        let child_summary = state
            .list_sessions()
            .into_iter()
            .find(|summary| summary.hub_session_id == child_hub_id)
            .expect("child summary listed");
        assert_eq!(child_summary.run_state, HubRunState::Finished);
        let child_json = serde_json::to_value(&child_summary).expect("child summary json");
        assert_eq!(child_json["run_state"], "finished");
    }

    #[test]
    fn child_uploads_share_parent_producer_cursor_and_missing_targets_consume_sequences() {
        let state = test_hub_state();
        let fp = node_fingerprint(&state.install_key);
        let (tx, _rx) = mpsc::channel(HUB_NODE_COMMAND_QUEUE_CAPACITY);
        let parent_id = state
            .register_session(
                HubSessionRegistration {
                    session_id: "parent".to_string(),
                    run_state: HubRunState::Idle,
                    ..sample_registration("parent")
                },
                &fp,
                1,
                tx,
            )
            .expect("register parent");
        state.register_child(&parent_id, 1, sample_child_registration("child-a"));
        let child_hub_id = derive_child_hub_session_id(&fp, "parent", "child-a");
        let epoch = "epoch-shared";

        state.record_event(
            make_upload(
                epoch,
                1,
                "parent",
                None,
                HubEvent::TextDelta {
                    text: "parent-1".to_string(),
                },
            ),
            &parent_id,
            1,
        );
        {
            let sessions = state.sessions.lock().unwrap();
            let parent = sessions.get(&parent_id).unwrap();
            let child = sessions.get(&child_hub_id).unwrap();
            assert_eq!(parent.replay.len(), 1);
            assert_eq!(parent.replay[0].envelope.seq, 1);
            assert_eq!(parent.replay[0].envelope.session_id, "parent");
            assert_eq!(parent.producer_cursors.len(), 1);
            assert_eq!(parent.producer_cursors[0].max_seq, 1);
            assert_eq!(child.replay.len(), 0);
            assert!(child.producer_cursors.is_empty());
        }

        state.record_event(
            make_upload(
                epoch,
                2,
                "parent",
                Some("child-a"),
                HubEvent::UserMessage {
                    text: "child-1".to_string(),
                },
            ),
            &parent_id,
            1,
        );
        {
            let sessions = state.sessions.lock().unwrap();
            let parent = sessions.get(&parent_id).unwrap();
            let child = sessions.get(&child_hub_id).unwrap();
            assert_eq!(parent.replay.len(), 1, "child event must not enter parent");
            assert_eq!(parent.producer_cursors[0].max_seq, 2);
            assert_eq!(child.replay.len(), 1);
            assert_eq!(child.producer_cursors.len(), 0);
            let env = &child.replay[0].envelope;
            assert_eq!(env.seq, 1);
            assert_eq!(env.stream_epoch, child.stream_epoch);
            assert_eq!(env.session_id, "child-a");
            assert_eq!(
                env.event,
                HubEvent::UserMessage {
                    text: "child-1".to_string()
                }
            );
        }

        state.record_event(
            make_upload(
                epoch,
                2,
                "parent",
                Some("child-a"),
                HubEvent::TextDelta {
                    text: "duplicate".to_string(),
                },
            ),
            &parent_id,
            1,
        );
        let after_duplicate = state.snapshot_metrics();
        assert_eq!(after_duplicate.events_duplicate, 1);
        assert_eq!(after_duplicate.events_accepted, 2);
        {
            let sessions = state.sessions.lock().unwrap();
            assert_eq!(sessions.get(&child_hub_id).unwrap().replay.len(), 1);
        }

        // A validated upload for an unknown child consumes its shared parent
        // sequence but stores nothing and creates no gap in later uploads.
        state.record_event(
            make_upload(
                epoch,
                3,
                "parent",
                Some("unknown-child"),
                HubEvent::TextDelta {
                    text: "ignored".to_string(),
                },
            ),
            &parent_id,
            1,
        );
        {
            let sessions = state.sessions.lock().unwrap();
            let parent = sessions.get(&parent_id).unwrap();
            assert_eq!(
                parent.producer_cursors[0].max_seq, 3,
                "validated missing-child upload must consume its parent sequence"
            );
            assert_eq!(parent.replay.len(), 1);
            assert_eq!(sessions.get(&child_hub_id).unwrap().replay.len(), 1);
        }
        let after_unknown = state.snapshot_metrics();
        assert_eq!(after_unknown.events_accepted, 2);
        assert_eq!(after_unknown.events_missing_from_producer, 0);

        // Reusing the consumed seq 3 is a duplicate; the next upload is seq 4.
        state.record_event(
            make_upload(
                epoch,
                3,
                "parent",
                None,
                HubEvent::TextDelta {
                    text: "duplicate-after-unknown".to_string(),
                },
            ),
            &parent_id,
            1,
        );
        assert_eq!(state.snapshot_metrics().events_duplicate, 2);
        state.record_event(
            make_upload(
                epoch,
                4,
                "parent",
                None,
                HubEvent::TextDelta {
                    text: "parent-4".to_string(),
                },
            ),
            &parent_id,
            1,
        );
        {
            let sessions = state.sessions.lock().unwrap();
            let parent = sessions.get(&parent_id).unwrap();
            assert_eq!(parent.replay.len(), 2);
            assert_eq!(parent.replay[1].envelope.seq, 2);
            assert_eq!(
                parent.replay[1].envelope.event,
                HubEvent::TextDelta {
                    text: "parent-4".to_string()
                }
            );
        }
        assert_eq!(state.snapshot_metrics().events_missing_from_producer, 0);

        // A skipped sequence inserts the gap notice in the target stream only.
        state.record_event(
            make_upload(
                epoch,
                6,
                "parent",
                Some("child-a"),
                HubEvent::TextDelta {
                    text: "child-6".to_string(),
                },
            ),
            &parent_id,
            1,
        );
        {
            let sessions = state.sessions.lock().unwrap();
            let parent = sessions.get(&parent_id).unwrap();
            let child = sessions.get(&child_hub_id).unwrap();
            assert_eq!(parent.replay.len(), 2);
            assert_eq!(child.replay.len(), 3);
            assert_eq!(
                child.replay[1].envelope.event,
                HubEvent::Notice {
                    message: "1 event(s) did not reach the hub".to_string()
                }
            );
            assert_eq!(child.replay[2].envelope.seq, 3);
            assert_eq!(
                child.replay[2].envelope.event,
                HubEvent::TextDelta {
                    text: "child-6".to_string()
                }
            );
        }
        assert_eq!(state.snapshot_metrics().events_missing_from_producer, 1);

        state.record_event(
            make_upload(
                epoch,
                9,
                "parent",
                None,
                HubEvent::StatusUpdate {
                    run_state: HubRunState::Running,
                    detail: None,
                },
            ),
            &parent_id,
            1,
        );
        {
            let sessions = state.sessions.lock().unwrap();
            let parent = sessions.get(&parent_id).unwrap();
            let child = sessions.get(&child_hub_id).unwrap();
            assert_eq!(parent.replay.len(), 4);
            assert_eq!(
                parent.replay[2].envelope.event,
                HubEvent::Notice {
                    message: "2 event(s) did not reach the hub".to_string()
                }
            );
            assert_eq!(parent.replay[3].envelope.seq, 4);
            assert_eq!(parent.registration.run_state, HubRunState::Running);
            assert_eq!(child.replay.len(), 3);
            assert_eq!(
                child.registration.run_state,
                HubRunState::Running,
                "parent status update must not change child run_state"
            );
        }
        assert_eq!(state.snapshot_metrics().events_missing_from_producer, 3);

        state.record_event(
            make_upload(
                epoch,
                10,
                "parent",
                Some("child-a"),
                HubEvent::StatusUpdate {
                    run_state: HubRunState::Idle,
                    detail: None,
                },
            ),
            &parent_id,
            1,
        );
        {
            let sessions = state.sessions.lock().unwrap();
            let parent = sessions.get(&parent_id).unwrap();
            let child = sessions.get(&child_hub_id).unwrap();
            assert_eq!(child.replay.len(), 4);
            assert_eq!(child.registration.run_state, HubRunState::Idle);
            assert_eq!(parent.registration.run_state, HubRunState::Running);
        }

        // Parent heartbeats refresh last_seen on children without changing
        // their own run_state.
        {
            let mut sessions = state.sessions.lock().unwrap();
            sessions.get_mut(&parent_id).unwrap().last_seen_ts = 0;
            sessions.get_mut(&child_hub_id).unwrap().last_seen_ts = 0;
        }
        state.record_heartbeat(&parent_id, HubRunState::WaitingAsk, 1);
        {
            let sessions = state.sessions.lock().unwrap();
            let parent = sessions.get(&parent_id).unwrap();
            let child = sessions.get(&child_hub_id).unwrap();
            assert_ne!(parent.last_seen_ts, 0);
            assert_eq!(child.last_seen_ts, parent.last_seen_ts);
            assert_eq!(parent.registration.run_state, HubRunState::WaitingAsk);
            assert_eq!(child.registration.run_state, HubRunState::Idle);
        }

        // Retired-child uploads likewise consume their shared sequence without
        // storing an event or creating a gap for the following accepted event.
        state.retire_child(&parent_id, 1, "child-a");
        state.record_event(
            make_upload(
                epoch,
                11,
                "parent",
                Some("child-a"),
                HubEvent::TextDelta {
                    text: "retired".to_string(),
                },
            ),
            &parent_id,
            1,
        );
        {
            let sessions = state.sessions.lock().unwrap();
            let parent = sessions.get(&parent_id).unwrap();
            assert_eq!(parent.producer_cursors[0].max_seq, 11);
            assert_eq!(parent.replay.len(), 4);
            assert!(!sessions.contains_key(&child_hub_id));
        }
        let after_retired = state.snapshot_metrics();
        assert_eq!(after_retired.events_accepted, 6);
        assert_eq!(after_retired.events_missing_from_producer, 3);
        state.record_event(
            make_upload(
                epoch,
                12,
                "parent",
                None,
                HubEvent::TextDelta {
                    text: "parent-12".to_string(),
                },
            ),
            &parent_id,
            1,
        );
        {
            let sessions = state.sessions.lock().unwrap();
            let parent = sessions.get(&parent_id).unwrap();
            assert_eq!(parent.replay.len(), 5);
            assert_eq!(parent.producer_cursors[0].max_seq, 12);
            assert_eq!(
                parent.replay[4].envelope.event,
                HubEvent::TextDelta {
                    text: "parent-12".to_string()
                }
            );
        }
        let after_followup = state.snapshot_metrics();
        assert_eq!(after_followup.events_accepted, 7);
        assert_eq!(after_followup.events_missing_from_producer, 3);
    }

    #[test]
    fn child_reregister_updates_metadata_and_cap_and_retire_remove_record() {
        let state = test_hub_state();
        let fp = node_fingerprint(&state.install_key);
        let (tx, _rx) = mpsc::channel(HUB_NODE_COMMAND_QUEUE_CAPACITY);
        let parent_id = state
            .register_session(sample_registration("parent"), &fp, 1, tx)
            .expect("register parent");
        state.register_child(&parent_id, 1, sample_child_registration("child-update"));
        let child_hub_id = derive_child_hub_session_id(&fp, "parent", "child-update");
        state.record_event(
            make_upload(
                "epoch",
                1,
                "parent",
                Some("child-update"),
                HubEvent::TextDelta {
                    text: "kept".to_string(),
                },
            ),
            &parent_id,
            1,
        );
        let (stream_epoch, replay_len) = {
            let sessions = state.sessions.lock().unwrap();
            let child = sessions.get(&child_hub_id).unwrap();
            (child.stream_epoch.clone(), child.replay.len())
        };
        assert_eq!(replay_len, 1);

        let updated = HubChildRegistration {
            child_id: "child-update".to_string(),
            label: "Updated label".to_string(),
            provider: "google".to_string(),
            model: "gemini-3".to_string(),
            run_state: HubRunState::Finished,
        };
        state.register_child(&parent_id, 1, updated.clone());
        {
            let sessions = state.sessions.lock().unwrap();
            let parent = sessions.get(&parent_id).unwrap();
            assert_eq!(parent.children.len(), 1);
            let child = sessions.get(&child_hub_id).unwrap();
            assert_eq!(child.child_label.as_deref(), Some("Updated label"));
            assert!(child.connected);
            assert_eq!(child.connection_id, 1);
            assert_eq!(child.registration.provider, "google");
            assert_eq!(child.registration.model, "gemini-3");
            assert_eq!(child.registration.run_state, HubRunState::Finished);
            assert_eq!(
                child.registration.session_name,
                sample_registration("parent").session_name
            );
            assert_eq!(child.stream_epoch, stream_epoch);
            assert_eq!(child.replay.len(), replay_len);
            assert_eq!(child.next_seq, 2);
        }

        state.retire_child(&parent_id, 1, "bad/child");
        state.retire_child(&parent_id, 1, "missing-child");
        {
            let sessions = state.sessions.lock().unwrap();
            assert!(sessions.contains_key(&child_hub_id));
        }
        state.retire_child(&parent_id, 1, "child-update");
        {
            let sessions = state.sessions.lock().unwrap();
            assert!(!sessions.contains_key(&child_hub_id));
            assert!(sessions.get(&parent_id).unwrap().children.is_empty());
        }

        for i in 0..HUB_MAX_CHILDREN_PER_SESSION {
            state.register_child(
                &parent_id,
                1,
                sample_child_registration(&format!("cap-child-{i}")),
            );
        }
        let too_many = sample_child_registration("cap-child-extra");
        state.register_child(&parent_id, 1, too_many);
        let mut invalid = sample_child_registration("invalid-child");
        invalid.label = "l".repeat(crate::hub::protocol::HUB_CHILD_LABEL_MAX_BYTES + 1);
        state.register_child(&parent_id, 1, invalid);
        state.register_child(&parent_id, 1, sample_child_registration("bad/id"));
        {
            let sessions = state.sessions.lock().unwrap();
            let parent = sessions.get(&parent_id).unwrap();
            assert_eq!(parent.children.len(), HUB_MAX_CHILDREN_PER_SESSION);
            let extra_id = derive_child_hub_session_id(&fp, "parent", "cap-child-extra");
            assert!(!sessions.contains_key(&extra_id));
        }
        // Updating an existing child is still allowed at the cap.
        let mut cap_update = sample_child_registration("cap-child-0");
        cap_update.label = "cap-updated".to_string();
        cap_update.run_state = HubRunState::Finished;
        state.register_child(&parent_id, 1, cap_update);
        let cap_child_id = derive_child_hub_session_id(&fp, "parent", "cap-child-0");
        let sessions = state.sessions.lock().unwrap();
        let child = sessions.get(&cap_child_id).unwrap();
        assert_eq!(child.child_label.as_deref(), Some("cap-updated"));
        assert_eq!(child.registration.run_state, HubRunState::Finished);
    }

    #[test]
    fn parent_takeover_preserves_child_replay_and_ignores_old_connection_frames() {
        let state = test_hub_state();
        let fp = node_fingerprint(&state.install_key);
        let (tx, _rx) = mpsc::channel(HUB_NODE_COMMAND_QUEUE_CAPACITY);
        let parent_id = state
            .register_session(sample_registration("parent-a"), &fp, 1, tx)
            .expect("register parent");
        state.register_child(&parent_id, 1, sample_child_registration("child-a"));
        state.register_child(&parent_id, 1, sample_child_registration("child-retire"));
        let child_hub_id = derive_child_hub_session_id(&fp, "parent-a", "child-a");
        let retire_hub_id = derive_child_hub_session_id(&fp, "parent-a", "child-retire");
        state.record_event(
            make_upload(
                "epoch-takeover",
                1,
                "parent-a",
                Some("child-a"),
                HubEvent::TextDelta {
                    text: "before-reconnect".to_string(),
                },
            ),
            &parent_id,
            1,
        );
        let (old_child_epoch, old_replay_bytes, mut child_events) = {
            let sessions = state.sessions.lock().unwrap();
            let child = sessions.get(&child_hub_id).unwrap();
            assert_eq!(child.replay.len(), 1);
            assert_eq!(child.next_seq, 2);
            (
                child.stream_epoch.clone(),
                child.replay_bytes,
                child.events_tx.subscribe(),
            )
        };

        // A newer connection takes over the parent record; prior children are
        // preserved detached/offline so reattachment keeps their epoch and
        // replay, and can be reclaimed if unclaimed.
        let (tx, _rx) = mpsc::channel(HUB_NODE_COMMAND_QUEUE_CAPACITY);
        assert_eq!(
            state
                .register_session(sample_registration("parent-a"), &fp, 2, tx)
                .expect("takeover parent"),
            parent_id
        );
        {
            let sessions = state.sessions.lock().unwrap();
            let parent = sessions.get(&parent_id).unwrap();
            assert!(parent.connected);
            assert_eq!(parent.connection_id, 2);
            assert_eq!(
                parent.children,
                HashSet::from([child_hub_id.clone(), retire_hub_id.clone()])
            );
            let child = sessions.get(&child_hub_id).expect("child preserved");
            assert!(!child.connected);
            assert_eq!(child.registration.run_state, HubRunState::Offline);
            assert_eq!(child.connection_id, 1);
            assert_eq!(child.stream_epoch, old_child_epoch);
            assert_eq!(child.replay.len(), 1);
            assert_eq!(child.next_seq, 2);
            assert_eq!(child.replay_bytes, old_replay_bytes);
            assert_eq!(
                child.replay[0].envelope.event,
                HubEvent::TextDelta {
                    text: "before-reconnect".to_string()
                }
            );
        }

        // Delayed child frames from the superseded connection are ignored.
        state.register_child(&parent_id, 1, sample_child_registration("stale-child"));
        state.register_child(
            &parent_id,
            1,
            HubChildRegistration {
                label: "stale-update".to_string(),
                ..sample_child_registration("child-a")
            },
        );
        state.retire_child(&parent_id, 1, "child-a");
        {
            let sessions = state.sessions.lock().unwrap();
            let stale_id = derive_child_hub_session_id(&fp, "parent-a", "stale-child");
            assert!(!sessions.contains_key(&stale_id));
            let child = sessions.get(&child_hub_id).expect("child still present");
            assert_eq!(child.child_label.as_deref(), Some("label-child-a"));
            assert_eq!(child.connection_id, 1);
        }

        // A detached stale-connection child upload consumes the parent
        // sequence without storing an event.
        state.record_event(
            make_upload(
                "epoch-takeover",
                2,
                "parent-a",
                Some("child-a"),
                HubEvent::TextDelta {
                    text: "stale child".to_string(),
                },
            ),
            &parent_id,
            2,
        );
        {
            let sessions = state.sessions.lock().unwrap();
            let parent = sessions.get(&parent_id).unwrap();
            let child = sessions.get(&child_hub_id).unwrap();
            assert_eq!(parent.producer_cursors[0].max_seq, 2);
            assert_eq!(child.replay.len(), 1);
        }
        assert_eq!(state.snapshot_metrics().events_accepted, 1);
        assert_eq!(state.snapshot_metrics().events_missing_from_producer, 0);

        let reattached = HubChildRegistration {
            child_id: "child-a".to_string(),
            label: "Reattached".to_string(),
            provider: "google".to_string(),
            model: "gemini".to_string(),
            run_state: HubRunState::Finished,
        };
        state.register_child(&parent_id, 2, reattached);
        {
            let sessions = state.sessions.lock().unwrap();
            let parent = sessions.get(&parent_id).unwrap();
            assert_eq!(
                parent.children,
                HashSet::from([child_hub_id.clone(), retire_hub_id.clone()])
            );
            let child = sessions.get(&child_hub_id).unwrap();
            assert!(child.connected);
            assert_eq!(child.connection_id, 2);
            assert_eq!(child.child_label.as_deref(), Some("Reattached"));
            assert_eq!(child.registration.run_state, HubRunState::Finished);
            assert_eq!(child.registration.provider, "google");
            assert_eq!(child.registration.model, "gemini");
            assert_eq!(child.stream_epoch, old_child_epoch);
            assert_eq!(child.replay.len(), 1);
            assert_eq!(child.next_seq, 2);
            assert_eq!(child.replay_bytes, old_replay_bytes);
        }

        // Replayed old parent sequence is still deduplicated; a new child event
        // appends to the preserved `events_tx`/replay under the same epoch.
        state.record_event(
            make_upload(
                "epoch-takeover",
                1,
                "parent-a",
                Some("child-a"),
                HubEvent::TextDelta {
                    text: "duplicate".to_string(),
                },
            ),
            &parent_id,
            2,
        );
        assert_eq!(state.snapshot_metrics().events_duplicate, 1);
        state.record_event(
            make_upload(
                "epoch-takeover",
                3,
                "parent-a",
                Some("child-a"),
                HubEvent::TextDelta {
                    text: "after-reconnect".to_string(),
                },
            ),
            &parent_id,
            2,
        );
        {
            let sessions = state.sessions.lock().unwrap();
            let child = sessions.get(&child_hub_id).unwrap();
            assert_eq!(child.replay.len(), 2);
            assert_eq!(child.next_seq, 3);
            assert_eq!(child.stream_epoch, old_child_epoch);
            assert_eq!(child.replay[1].envelope.seq, 2);
            assert_eq!(
                child.replay[1].envelope.event,
                HubEvent::TextDelta {
                    text: "after-reconnect".to_string()
                }
            );
        }
        assert_eq!(state.snapshot_metrics().events_accepted, 2);
        let pushed = child_events.try_recv().expect("preserved events_tx");
        assert_eq!(pushed.envelope.seq, 2);
        assert_eq!(
            pushed.envelope.event,
            HubEvent::TextDelta {
                text: "after-reconnect".to_string()
            }
        );

        // Retiring a child that was never reattached on the new connection
        // still removes its preserved record.
        state.retire_child(&parent_id, 2, "child-retire");
        {
            let sessions = state.sessions.lock().unwrap();
            assert!(!sessions.contains_key(&retire_hub_id));
            assert_eq!(
                sessions.get(&parent_id).unwrap().children,
                HashSet::from([child_hub_id.clone()])
            );
        }

        state.mark_connection_offline(&parent_id, 2);
        {
            let sessions = state.sessions.lock().unwrap();
            let parent = sessions.get(&parent_id).unwrap();
            let child = sessions.get(&child_hub_id).unwrap();
            assert!(!parent.connected);
            assert_eq!(parent.registration.run_state, HubRunState::Offline);
            assert!(parent.command_tx.is_none());
            assert!(!child.connected);
            assert_eq!(child.registration.run_state, HubRunState::Offline);
            assert!(child.command_tx.is_none());
            assert_eq!(child.stream_epoch, old_child_epoch);
            assert_eq!(child.replay.len(), 2);
        }
    }

    #[test]
    fn same_connection_switch_away_and_back_drops_old_children_and_reclaims_cap() {
        let state = test_hub_state();
        let fp = node_fingerprint(&state.install_key);
        let (tx, _rx) = mpsc::channel(HUB_NODE_COMMAND_QUEUE_CAPACITY);
        let parent_a = state
            .register_session(sample_registration("sess-switch-a"), &fp, 1, tx)
            .expect("register parent a");
        for i in 0..HUB_MAX_CHILDREN_PER_SESSION {
            state.register_child(
                &parent_a,
                1,
                sample_child_registration(&format!("old-child-{i}")),
            );
        }
        let old_child_ids: Vec<String> = (0..HUB_MAX_CHILDREN_PER_SESSION)
            .map(|i| derive_child_hub_session_id(&fp, "sess-switch-a", &format!("old-child-{i}")))
            .collect();
        let (tx, _rx) = mpsc::channel(HUB_NODE_COMMAND_QUEUE_CAPACITY);
        let parent_b = state
            .register_session(sample_registration("sess-switch-b"), &fp, 1, tx)
            .expect("register parent b");
        state.mark_connection_offline(&parent_a, 1);
        {
            let sessions = state.sessions.lock().unwrap();
            assert!(!sessions.get(&parent_a).unwrap().connected);
            assert!(
                old_child_ids
                    .iter()
                    .all(|child_id| sessions.contains_key(child_id)),
                "switching away keeps prior children offline until reactivation"
            );
            assert!(sessions.get(&parent_b).unwrap().connected);
        }

        // Switching back on the same connection reactivates A and drops its
        // stale children, freeing the child cap for fresh registrations.
        let (tx, _rx) = mpsc::channel(HUB_NODE_COMMAND_QUEUE_CAPACITY);
        assert_eq!(
            state
                .register_session(sample_registration("sess-switch-a"), &fp, 1, tx)
                .expect("reactivate parent a"),
            parent_a
        );
        {
            let sessions = state.sessions.lock().unwrap();
            let parent = sessions.get(&parent_a).unwrap();
            assert!(parent.connected);
            assert!(parent.children.is_empty());
            assert!(
                old_child_ids
                    .iter()
                    .all(|child_id| !sessions.contains_key(child_id)),
                "reactivated parent must not retain stale child records"
            );
        }
        state.register_child(&parent_a, 1, sample_child_registration("fresh-child"));
        let fresh_id = derive_child_hub_session_id(&fp, "sess-switch-a", "fresh-child");
        {
            let sessions = state.sessions.lock().unwrap();
            let parent = sessions.get(&parent_a).unwrap();
            assert_eq!(parent.children, HashSet::from([fresh_id.clone()]));
            assert_eq!(
                sessions.get(&fresh_id).unwrap().child_label.as_deref(),
                Some("label-fresh-child")
            );
        }
    }

    #[test]
    fn detached_children_are_protected_during_sync_and_cleaned_at_complete_or_offline() {
        let state = test_hub_state();
        let fp = node_fingerprint(&state.install_key);
        let (tx, _rx) = mpsc::channel(HUB_NODE_COMMAND_QUEUE_CAPACITY);
        let parent_id = state
            .register_session(sample_registration("parent-cap"), &fp, 1, tx)
            .expect("register parent");
        state.register_child(&parent_id, 1, sample_child_registration("old-unclaimed"));
        let old_hub_id = derive_child_hub_session_id(&fp, "parent-cap", "old-unclaimed");
        let (tx, _rx) = mpsc::channel(HUB_NODE_COMMAND_QUEUE_CAPACITY);
        state
            .register_session(sample_registration("parent-cap"), &fp, 2, tx)
            .expect("reconnect parent");
        {
            let sessions = state.sessions.lock().unwrap();
            assert!(sessions.get(&parent_id).unwrap().children_sync_pending);
        }
        for i in 0..(HUB_MAX_CHILDREN_PER_SESSION - 1) {
            state.register_child(
                &parent_id,
                2,
                sample_child_registration(&format!("new-{i}")),
            );
        }
        {
            let sessions = state.sessions.lock().unwrap();
            let parent = sessions.get(&parent_id).unwrap();
            assert_eq!(parent.children.len(), HUB_MAX_CHILDREN_PER_SESSION);
            assert!(sessions.contains_key(&old_hub_id));
            assert_eq!(sessions.get(&old_hub_id).unwrap().connection_id, 1);
            assert!(!sessions.get(&old_hub_id).unwrap().connected);
        }
        // During the pending reconnect batch new children are accepted without
        // reclaiming detached children that may still be re-registered.
        state.register_child(&parent_id, 2, sample_child_registration("new-final"));
        let final_hub_id = derive_child_hub_session_id(&fp, "parent-cap", "new-final");
        {
            let sessions = state.sessions.lock().unwrap();
            let parent = sessions.get(&parent_id).unwrap();
            assert_eq!(parent.children.len(), HUB_MAX_CHILDREN_PER_SESSION + 1);
            assert!(sessions.contains_key(&old_hub_id));
            assert!(sessions.contains_key(&final_hub_id));
        }
        // ChildSyncComplete prunes unattached detached children and restores cap.
        state.complete_child_sync(&parent_id, 2);
        {
            let sessions = state.sessions.lock().unwrap();
            let parent = sessions.get(&parent_id).unwrap();
            assert!(!parent.children_sync_pending);
            assert_eq!(parent.children.len(), HUB_MAX_CHILDREN_PER_SESSION);
            assert!(!sessions.contains_key(&old_hub_id));
            assert!(!parent.children.contains(&old_hub_id));
            assert!(sessions.contains_key(&final_hub_id));
            assert!(parent.children.contains(&final_hub_id));
        }

        // Unclaimed detached children are dropped when the parent goes offline.
        let (tx, _rx) = mpsc::channel(HUB_NODE_COMMAND_QUEUE_CAPACITY);
        let offline_parent = state
            .register_session(sample_registration("parent-detached-offline"), &fp, 1, tx)
            .expect("register offline parent");
        state.register_child(
            &offline_parent,
            1,
            sample_child_registration("detached-offline-child"),
        );
        let detached_hub_id =
            derive_child_hub_session_id(&fp, "parent-detached-offline", "detached-offline-child");
        let (tx, _rx) = mpsc::channel(HUB_NODE_COMMAND_QUEUE_CAPACITY);
        state
            .register_session(sample_registration("parent-detached-offline"), &fp, 2, tx)
            .expect("reconnect offline parent");
        {
            let sessions = state.sessions.lock().unwrap();
            assert!(sessions.contains_key(&detached_hub_id));
        }
        state.mark_connection_offline(&offline_parent, 2);
        {
            let sessions = state.sessions.lock().unwrap();
            let parent = sessions.get(&offline_parent).unwrap();
            assert!(!parent.children_sync_pending);
            assert!(!sessions.contains_key(&detached_hub_id));
            assert!(parent.children.is_empty());
        }
    }

    #[test]
    fn missing_child_upload_with_skipped_sequence_puts_gap_notice_on_parent_stream() {
        let state = test_hub_state();
        let fp = node_fingerprint(&state.install_key);
        let (tx, _rx) = mpsc::channel(HUB_NODE_COMMAND_QUEUE_CAPACITY);
        let parent_id = state
            .register_session(sample_registration("parent-gap"), &fp, 1, tx)
            .expect("register parent");
        state.record_event(
            make_upload(
                "epoch-gap",
                3,
                "parent-gap",
                Some("unknown-child"),
                HubEvent::TextDelta {
                    text: "ignored".to_string(),
                },
            ),
            &parent_id,
            1,
        );
        {
            let sessions = state.sessions.lock().unwrap();
            let parent = sessions.get(&parent_id).unwrap();
            assert_eq!(parent.producer_cursors[0].max_seq, 3);
            assert_eq!(parent.replay.len(), 1);
            assert_eq!(parent.replay[0].envelope.seq, 1);
            assert_eq!(parent.replay[0].envelope.session_id, "parent-gap");
            assert_eq!(
                parent.replay[0].envelope.event,
                HubEvent::Notice {
                    message: "2 event(s) did not reach the hub".to_string()
                }
            );
            let unknown_hub_id = derive_child_hub_session_id(&fp, "parent-gap", "unknown-child");
            assert!(!sessions.contains_key(&unknown_hub_id));
        }
        let metrics = state.snapshot_metrics();
        assert_eq!(metrics.events_accepted, 0);
        assert_eq!(metrics.events_missing_from_producer, 2);
        assert_eq!(metrics.events_truncated, 0);
        state.record_event(
            make_upload(
                "epoch-gap",
                4,
                "parent-gap",
                None,
                HubEvent::TextDelta {
                    text: "after".to_string(),
                },
            ),
            &parent_id,
            1,
        );
        {
            let sessions = state.sessions.lock().unwrap();
            let parent = sessions.get(&parent_id).unwrap();
            assert_eq!(parent.replay.len(), 2);
            assert_eq!(parent.replay[1].envelope.seq, 2);
            assert_eq!(
                parent.replay[1].envelope.event,
                HubEvent::TextDelta {
                    text: "after".to_string()
                }
            );
        }
        let metrics = state.snapshot_metrics();
        assert_eq!(metrics.events_accepted, 1);
        assert_eq!(metrics.events_missing_from_producer, 2);

        // A skipped sequence for a retired child likewise lands the gap notice
        // on the parent stream without storing a child event.
        state.register_child(&parent_id, 1, sample_child_registration("retired-child"));
        let retired_hub_id = derive_child_hub_session_id(&fp, "parent-gap", "retired-child");
        state.retire_child(&parent_id, 1, "retired-child");
        state.record_event(
            make_upload(
                "epoch-gap",
                6,
                "parent-gap",
                Some("retired-child"),
                HubEvent::TextDelta {
                    text: "retired-ignored".to_string(),
                },
            ),
            &parent_id,
            1,
        );
        {
            let sessions = state.sessions.lock().unwrap();
            let parent = sessions.get(&parent_id).unwrap();
            assert_eq!(parent.producer_cursors[0].max_seq, 6);
            assert_eq!(parent.replay.len(), 3);
            assert_eq!(
                parent.replay[2].envelope.event,
                HubEvent::Notice {
                    message: "1 event(s) did not reach the hub".to_string()
                }
            );
            assert!(!sessions.contains_key(&retired_hub_id));
        }
        let metrics = state.snapshot_metrics();
        assert_eq!(metrics.events_accepted, 1);
        assert_eq!(metrics.events_missing_from_producer, 3);
    }

    #[test]
    fn parent_metadata_reregister_propagates_inherited_fields_to_children_only() {
        let state = test_hub_state();
        let fp = node_fingerprint(&state.install_key);
        let (tx, _rx) = mpsc::channel(HUB_NODE_COMMAND_QUEUE_CAPACITY);
        let initial = HubSessionRegistration {
            session_id: "parent-meta".to_string(),
            session_name: "old-name".to_string(),
            machine: "old-machine".to_string(),
            cwd: "/old/cwd".to_string(),
            provider: "openai".to_string(),
            model: "gpt-5".to_string(),
            run_state: HubRunState::Idle,
            capabilities: HubCapabilities::default(),
        };
        let parent_id = state
            .register_session(initial, &fp, 1, tx)
            .expect("register parent");
        let child_reg = HubChildRegistration {
            child_id: "child-meta".to_string(),
            label: "Child".to_string(),
            provider: "anthropic".to_string(),
            model: "claude-x".to_string(),
            run_state: HubRunState::Idle,
        };
        state.register_child(&parent_id, 1, child_reg);
        let child_hub_id = derive_child_hub_session_id(&fp, "parent-meta", "child-meta");
        state.record_event(
            make_upload(
                "epoch-meta",
                1,
                "parent-meta",
                Some("child-meta"),
                HubEvent::TextDelta {
                    text: "kept".to_string(),
                },
            ),
            &parent_id,
            1,
        );
        let (child_epoch, child_replay) = {
            let sessions = state.sessions.lock().unwrap();
            let child = sessions.get(&child_hub_id).unwrap();
            (child.stream_epoch.clone(), child.replay.len())
        };

        let updated = HubSessionRegistration {
            session_id: "parent-meta".to_string(),
            session_name: "new-name".to_string(),
            machine: "new-machine".to_string(),
            cwd: "/new/cwd".to_string(),
            provider: "google".to_string(),
            model: "gemini".to_string(),
            run_state: HubRunState::Running,
            capabilities: HubCapabilities::default(),
        };
        let (tx, _rx) = mpsc::channel(HUB_NODE_COMMAND_QUEUE_CAPACITY);
        assert_eq!(
            state
                .register_session(updated, &fp, 1, tx)
                .expect("update parent metadata"),
            parent_id
        );
        let sessions = state.sessions.lock().unwrap();
        let child = sessions.get(&child_hub_id).expect("child kept");
        assert_eq!(child.registration.session_name, "new-name");
        assert_eq!(child.registration.machine, "new-machine");
        assert_eq!(child.registration.cwd, "/new/cwd");
        assert_eq!(child.registration.provider, "anthropic");
        assert_eq!(child.registration.model, "claude-x");
        assert_eq!(child.registration.run_state, HubRunState::Idle);
        assert_eq!(
            child.registration.capabilities,
            HubCapabilities {
                live_stream: true,
                interrupt: false,
                ask: false,
            }
        );
        assert_eq!(child.stream_epoch, child_epoch);
        assert_eq!(child.replay.len(), child_replay);
    }

    #[test]
    fn offline_eviction_counts_parents_only_and_removes_children_and_orphans() {
        let state = test_hub_state();
        let fp = node_fingerprint(&state.install_key);
        let mut pairs = Vec::new();
        for i in 0..HUB_MAX_OFFLINE_SESSIONS {
            let local_session_id = format!("offline-parent-{i:03}");
            let child_id = format!("child-{i:03}");
            let (tx, _rx) = mpsc::channel(HUB_NODE_COMMAND_QUEUE_CAPACITY);
            let parent_id = state
                .register_session(sample_registration(&local_session_id), &fp, 1, tx)
                .expect("register offline parent");
            state.register_child(&parent_id, 1, sample_child_registration(&child_id));
            let child_hub_id = derive_child_hub_session_id(&fp, &local_session_id, &child_id);
            state.mark_connection_offline(&parent_id, 1);
            pairs.push((parent_id, child_hub_id));
        }
        {
            let sessions = state.sessions.lock().unwrap();
            assert_eq!(sessions.len(), HUB_MAX_OFFLINE_SESSIONS * 2);
            assert_eq!(
                sessions
                    .values()
                    .filter(|r| !r.connected && r.parent_hub_session_id.is_none())
                    .count(),
                HUB_MAX_OFFLINE_SESSIONS,
                "offline children must not count against the parent cap"
            );
        }

        // Adding one more offline parent+child parents count 129; one oldest
        // parent and its child are evicted together.
        let extra_local = "offline-parent-extra";
        let (tx, _rx) = mpsc::channel(HUB_NODE_COMMAND_QUEUE_CAPACITY);
        let extra_parent = state
            .register_session(sample_registration(extra_local), &fp, 1, tx)
            .expect("register extra parent");
        state.register_child(&extra_parent, 1, sample_child_registration("child-extra"));
        let extra_child = derive_child_hub_session_id(&fp, extra_local, "child-extra");
        state.mark_connection_offline(&extra_parent, 1);
        pairs.push((extra_parent, extra_child));
        let sessions = state.sessions.lock().unwrap();
        assert_eq!(sessions.len(), HUB_MAX_OFFLINE_SESSIONS * 2);
        let missing: Vec<_> = pairs
            .iter()
            .filter(|(parent_id, _)| !sessions.contains_key(parent_id))
            .collect();
        assert_eq!(missing.len(), 1, "exactly one offline parent evicted");
        assert!(
            !sessions.contains_key(&missing[0].1),
            "evicted parent's child must be removed too"
        );
        assert_eq!(
            sessions
                .values()
                .filter(|r| r.parent_hub_session_id.is_none())
                .count(),
            HUB_MAX_OFFLINE_SESSIONS
        );
        assert_eq!(
            sessions
                .values()
                .filter(|r| r.parent_hub_session_id.is_some())
                .count(),
            HUB_MAX_OFFLINE_SESSIONS
        );

        // Defensive orphan cleanup: a child whose parent disappeared is removed
        // the next time session eviction runs.
        let (orphan_parent, orphan_child) = pairs
            .iter()
            .find(|(parent_id, child_id)| {
                sessions.contains_key(parent_id) && sessions.contains_key(child_id)
            })
            .cloned()
            .expect("remaining parent/child pair");
        drop(sessions);
        {
            let mut sessions = state.sessions.lock().unwrap();
            sessions.remove(&orphan_parent);
        }
        let (tx, _rx) = mpsc::channel(HUB_NODE_COMMAND_QUEUE_CAPACITY);
        state
            .register_session(sample_registration("trigger-cleanup"), &fp, 1, tx)
            .expect("register cleanup trigger");
        let sessions = state.sessions.lock().unwrap();
        assert!(
            !sessions.contains_key(&orphan_child),
            "orphan child must be removed once its parent is gone"
        );
    }

    #[tokio::test]
    async fn hub_child_http_routes_are_view_only_403_and_parent_commands_still_work() {
        let mut hub = start_hub_with_node("sess-child-http").await;
        let child_hub_id =
            derive_child_hub_session_id(&hub.node_fingerprint, "sess-child-http", "child-http");
        let mut commands = hub.node.take_commands().expect("command receiver");
        hub.node
            .register_child(sample_child_registration("child-http"));
        wait_for_sessions(&hub.http, &hub.base_url, &hub.token, |list| {
            list.len() == 2
                && list.iter().any(|session| {
                    session.hub_session_id == child_hub_id
                        && session.parent_hub_session_id.as_deref() == Some(hub.hub_id.as_str())
                        && session.child_label.as_deref() == Some("label-child-http")
                        && session.run_state == HubRunState::Running
                        && session.capabilities
                            == HubCapabilities {
                                live_stream: true,
                                interrupt: false,
                                ask: false,
                            }
                        && session.cwd == sample_registration("sess-child-http").cwd
                })
        })
        .await;

        let child_url = format!("{}/api/sessions/{child_hub_id}", hub.base_url);
        let prompt = hub
            .http
            .post(format!("{child_url}/prompt"))
            .header("Authorization", format!("Bearer {}", hub.token))
            .json(&json!({"text": "not allowed"}))
            .send()
            .await
            .expect("POST child prompt");
        assert_eq!(prompt.status().as_u16(), 403);
        let body: Value = prompt.json().await.expect("child prompt error json");
        assert_eq!(body["error"], "child sessions are view-only");

        let cancel = hub
            .http
            .post(format!("{child_url}/cancel"))
            .header("Authorization", format!("Bearer {}", hub.token))
            .send()
            .await
            .expect("POST child cancel");
        assert_eq!(cancel.status().as_u16(), 403);
        let body: Value = cancel.json().await.expect("child cancel error json");
        assert_eq!(body["error"], "child sessions are view-only");

        let ask = hub
            .http
            .post(format!("{child_url}/ask/req-1"))
            .header("Authorization", format!("Bearer {}", hub.token))
            .json(&json!({"option": 0}))
            .send()
            .await
            .expect("POST child ask");
        assert_eq!(ask.status().as_u16(), 403);
        let body: Value = ask.json().await.expect("child ask error json");
        assert_eq!(body["error"], "child sessions are view-only");
        assert!(
            timeout(Duration::from_millis(100), commands.recv())
                .await
                .is_err(),
            "child commands must never be dispatched to the node"
        );

        // Parent prompt and cancel still dispatch and acknowledge normally.
        for (path, payload, expected) in [
            (
                format!("{}/api/sessions/{}/prompt", hub.base_url, hub.hub_id),
                Some(json!({"text": "parent prompt"})),
                HubCommand::Prompt {
                    text: "parent prompt".to_string(),
                },
            ),
            (
                format!("{}/api/sessions/{}/cancel", hub.base_url, hub.hub_id),
                None,
                HubCommand::Cancel,
            ),
        ] {
            let http = hub.http.clone();
            let token = hub.token.clone();
            let request = tokio::spawn(async move {
                let mut req = http
                    .post(path)
                    .header("Authorization", format!("Bearer {token}"));
                if let Some(payload) = payload {
                    req = req.json(&payload);
                }
                req.send().await.expect("POST parent command")
            });
            let command = timeout(Duration::from_secs(2), commands.recv())
                .await
                .expect("parent command dispatched")
                .expect("command channel open");
            assert_eq!(command.session_id, "sess-child-http");
            assert_eq!(command.command, expected);
            command.ack(true, None);
            let response = timeout(Duration::from_secs(2), request)
                .await
                .expect("parent command response")
                .expect("request task");
            assert_eq!(response.status().as_u16(), 200);
        }
    }

    #[tokio::test]
    async fn hub_child_events_stream_only_to_child_and_child_stream_requires_auth() {
        let hub = start_hub_with_node("sess-child-stream").await;
        hub.node
            .register_child(sample_child_registration("child-a"));
        hub.node
            .register_child(sample_child_registration("child-b"));
        let child_a_hub_id = child_id_for_test(&hub, "sess-child-stream", "child-a");
        let child_b_hub_id = child_id_for_test(&hub, "sess-child-stream", "child-b");
        wait_for_sessions(&hub.http, &hub.base_url, &hub.token, |list| {
            list.len() == 3
                && list.iter().any(|s| s.hub_session_id == hub.hub_id)
                && list.iter().any(|s| s.hub_session_id == child_a_hub_id)
                && list.iter().any(|s| s.hub_session_id == child_b_hub_id)
        })
        .await;

        let mut parent_stream =
            open_sse_stream(hub.server.http_addr(), &hub.hub_id, &hub.token).await;
        let mut child_a_stream =
            open_sse_stream(hub.server.http_addr(), &child_a_hub_id, &hub.token).await;
        let mut child_b_stream =
            open_sse_stream(hub.server.http_addr(), &child_b_hub_id, &hub.token).await;

        // Parent event must not reach either child stream: each child's own
        // sentinel is queued immediately after it, so the child's next frame
        // must be that sentinel (any leaked parent event would arrive first).
        hub.node.send_event(HubEvent::TextDelta {
            text: "parent-live".to_string(),
        });
        hub.node.send_child_event(
            "child-a",
            HubEvent::TextDelta {
                text: "child-a-sentinel-1".to_string(),
            },
        );
        hub.node.send_child_event(
            "child-b",
            HubEvent::TextDelta {
                text: "child-b-sentinel-1".to_string(),
            },
        );
        let parent_env = timeout(
            Duration::from_secs(5),
            read_next_sse_envelope(&mut parent_stream),
        )
        .await
        .expect("parent live event");
        let parent_epoch = parent_env.stream_epoch.clone();
        assert_eq!(parent_env.seq, 1);
        assert_eq!(parent_env.session_id, "sess-child-stream");
        assert_eq!(
            parent_env.event,
            HubEvent::TextDelta {
                text: "parent-live".to_string()
            }
        );
        let child_a_env = timeout(
            Duration::from_secs(5),
            read_next_sse_envelope(&mut child_a_stream),
        )
        .await
        .expect("child-a sentinel after parent event");
        let child_a_epoch = child_a_env.stream_epoch.clone();
        assert_eq!(child_a_env.seq, 1);
        assert_eq!(child_a_env.session_id, "child-a");
        assert_ne!(child_a_epoch, parent_epoch);
        assert_eq!(
            child_a_env.event,
            HubEvent::TextDelta {
                text: "child-a-sentinel-1".to_string()
            },
            "parent event must not reach child-a stream"
        );
        let child_b_env = timeout(
            Duration::from_secs(5),
            read_next_sse_envelope(&mut child_b_stream),
        )
        .await
        .expect("child-b sentinel after parent event");
        let child_b_epoch = child_b_env.stream_epoch.clone();
        assert_eq!(child_b_env.seq, 1);
        assert_eq!(child_b_env.session_id, "child-b");
        assert_ne!(child_b_epoch, parent_epoch);
        assert_ne!(child_b_epoch, child_a_epoch);
        assert_eq!(
            child_b_env.event,
            HubEvent::TextDelta {
                text: "child-b-sentinel-1".to_string()
            },
            "parent event must not reach sibling stream"
        );

        // A child-a event must not reach the parent or sibling stream: queue
        // parent and child-b sentinels immediately after it and assert order.
        hub.node.send_child_event(
            "child-a",
            HubEvent::UserMessage {
                text: "child-live".to_string(),
            },
        );
        hub.node.send_event(HubEvent::TextDelta {
            text: "parent-sentinel-2".to_string(),
        });
        hub.node.send_child_event(
            "child-b",
            HubEvent::TextDelta {
                text: "child-b-sentinel-2".to_string(),
            },
        );
        let parent_sentinel = timeout(
            Duration::from_secs(5),
            read_next_sse_envelope(&mut parent_stream),
        )
        .await
        .expect("parent sentinel after child event");
        assert_eq!(parent_sentinel.seq, 2);
        assert_eq!(parent_sentinel.session_id, "sess-child-stream");
        assert_eq!(parent_sentinel.stream_epoch, parent_epoch);
        assert_eq!(
            parent_sentinel.event,
            HubEvent::TextDelta {
                text: "parent-sentinel-2".to_string()
            },
            "child event must not reach parent stream"
        );
        let child_b_sentinel = timeout(
            Duration::from_secs(5),
            read_next_sse_envelope(&mut child_b_stream),
        )
        .await
        .expect("child-b sentinel after child-a event");
        assert_eq!(child_b_sentinel.seq, 2);
        assert_eq!(child_b_sentinel.session_id, "child-b");
        assert_eq!(child_b_sentinel.stream_epoch, child_b_epoch);
        assert_eq!(
            child_b_sentinel.event,
            HubEvent::TextDelta {
                text: "child-b-sentinel-2".to_string()
            },
            "child event must not reach sibling stream"
        );
        let child_a_live = timeout(
            Duration::from_secs(5),
            read_next_sse_envelope(&mut child_a_stream),
        )
        .await
        .expect("child-a live event");
        assert_eq!(child_a_live.seq, 2);
        assert_eq!(child_a_live.session_id, "child-a");
        assert_eq!(child_a_live.stream_epoch, child_a_epoch);
        assert_eq!(
            child_a_live.event,
            HubEvent::UserMessage {
                text: "child-live".to_string()
            }
        );

        let unauthorized = hub
            .http
            .get(format!(
                "{}/api/sessions/{child_a_hub_id}/stream",
                hub.base_url
            ))
            .send()
            .await
            .expect("GET child stream without auth");
        assert_eq!(unauthorized.status().as_u16(), 401);
    }

    fn child_id_for_test(
        hub: &TestNodeHub,
        parent_local_session_id: &str,
        child_id: &str,
    ) -> String {
        derive_child_hub_session_id(&hub.node_fingerprint, parent_local_session_id, child_id)
    }

    #[tokio::test]
    async fn hub_child_stream_replays_gaps_and_resets_within_child_caps() {
        let hub = start_hub_with_node("sess-child-replay").await;
        hub.node
            .register_child(sample_child_registration("child-replay"));
        let child_hub_id = child_id_for_test(&hub, "sess-child-replay", "child-replay");
        wait_for_sessions(&hub.http, &hub.base_url, &hub.token, |list| {
            list.iter()
                .any(|s| s.hub_session_id == child_hub_id && s.child_label.is_some())
        })
        .await;

        let total = HUB_CHILD_REPLAY_CAPACITY + 5;
        for i in 1..=total {
            let event = if i == total {
                HubEvent::StatusUpdate {
                    run_state: HubRunState::WaitingAsk,
                    detail: None,
                }
            } else {
                // Notices, not deltas: a run of deltas would fold instead of evict.
                HubEvent::Notice {
                    message: format!("child-event-{i}"),
                }
            };
            hub.node.send_child_event("child-replay", event);
        }
        wait_for_sessions(&hub.http, &hub.base_url, &hub.token, |list| {
            list.iter().any(|s| {
                s.hub_session_id == child_hub_id
                    && s.event_count == HUB_CHILD_REPLAY_CAPACITY
                    && s.run_state == HubRunState::WaitingAsk
                    && s.connected
            }) && list
                .iter()
                .find(|s| s.hub_session_id == hub.hub_id)
                .is_some_and(|parent| parent.event_count == 0)
        })
        .await;

        let mut full = open_sse_stream(hub.server.http_addr(), &child_hub_id, &hub.token).await;
        let first = timeout(Duration::from_secs(5), read_next_sse_envelope(&mut full))
            .await
            .expect("first retained child event");
        let epoch = first.stream_epoch.clone();
        assert_eq!(first.seq, (total - HUB_CHILD_REPLAY_CAPACITY + 1) as u64);
        assert_eq!(first.session_id, "child-replay");
        assert_eq!(
            first.event,
            HubEvent::Notice {
                message: format!("child-event-{}", total - HUB_CHILD_REPLAY_CAPACITY + 1)
            }
        );
        drop(full);

        // Cursor inside the evicted prefix yields an exact Gap then retained events.
        let gap_cursor = format!("{epoch}:2");
        let mut gap_stream = open_sse_stream_with_last_event_id(
            hub.server.http_addr(),
            &child_hub_id,
            &hub.token,
            Some(&gap_cursor),
        )
        .await;
        let control = timeout(Duration::from_secs(5), read_next_sse_frame(&mut gap_stream))
            .await
            .expect("child gap control");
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
        let retained = timeout(
            Duration::from_secs(5),
            read_next_sse_envelope(&mut gap_stream),
        )
        .await
        .expect("first retained after gap");
        assert_eq!(retained.seq, 6);
        assert_eq!(retained.stream_epoch, epoch);

        // Wrong epoch yields Reset with the child's own bounds and full replay.
        let wrong_epoch = if epoch == "0".repeat(32) {
            "1".repeat(32)
        } else {
            "0".repeat(32)
        };
        let mut reset_stream = open_sse_stream_with_last_event_id(
            hub.server.http_addr(),
            &child_hub_id,
            &hub.token,
            Some(&format!("{wrong_epoch}:1")),
        )
        .await;
        let control = timeout(
            Duration::from_secs(5),
            read_next_sse_frame(&mut reset_stream),
        )
        .await
        .expect("child reset control");
        assert_eq!(
            control,
            SseFrame::Control(HubStreamControl::Reset {
                stream_epoch: epoch.clone(),
                oldest_seq: Some(6),
                latest_seq: Some(total as u64),
            })
        );
        let replayed = timeout(
            Duration::from_secs(5),
            read_next_sse_envelope(&mut reset_stream),
        )
        .await
        .expect("first reset replay event");
        assert_eq!(replayed.seq, 6);
        assert_eq!(replayed.stream_epoch, epoch);
        assert_eq!(hub.server.metrics().sse_gap_notices, 1);
        assert_eq!(hub.server.metrics().sse_reset_notices, 1);
    }

    #[tokio::test]
    async fn hub_server_session_switch_marks_previous_parent_children_offline() {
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
        let parent_a = derive_hub_session_id(&fp, "switch-a");
        let parent_b = derive_hub_session_id(&fp, "switch-b");
        let child_hub_id = derive_child_hub_session_id(&fp, "switch-a", "switch-child");

        let mut raw = connect_raw_node(&server, &node_key).await;
        write_frame(
            &mut raw,
            &HubFrame::Register(sample_registration("switch-a")),
        )
        .await;
        expect_register_accepted(&mut raw).await;
        write_frame(
            &mut raw,
            &HubFrame::ChildRegister(sample_child_registration("switch-child")),
        )
        .await;
        wait_for_sessions(&http, &base_url, &token, |list| {
            list.len() == 2
                && list
                    .iter()
                    .any(|s| s.hub_session_id == parent_a && s.connected)
                && list
                    .iter()
                    .any(|s| s.hub_session_id == child_hub_id && s.connected)
        })
        .await;

        write_frame(
            &mut raw,
            &HubFrame::Register(sample_registration("switch-b")),
        )
        .await;
        let sessions = wait_for_sessions(&http, &base_url, &token, |list| {
            list.len() == 3
                && list
                    .iter()
                    .any(|s| s.hub_session_id == parent_b && s.connected)
                && list
                    .iter()
                    .any(|s| s.hub_session_id == parent_a && !s.connected)
                && list
                    .iter()
                    .any(|s| s.hub_session_id == child_hub_id && !s.connected)
        })
        .await;
        let child = sessions
            .iter()
            .find(|s| s.hub_session_id == child_hub_id)
            .expect("child summary");
        assert_eq!(
            child.parent_hub_session_id.as_deref(),
            Some(parent_a.as_str())
        );
        assert_eq!(child.run_state, HubRunState::Offline);
        assert_eq!(
            child.capabilities,
            HubCapabilities {
                live_stream: true,
                interrupt: false,
                ask: false,
            }
        );

        // Switching back to A on the same connection reactivates A without
        // stale children from before the switch.
        write_frame(
            &mut raw,
            &HubFrame::Register(sample_registration("switch-a")),
        )
        .await;
        let sessions = wait_for_sessions(&http, &base_url, &token, |list| {
            list.len() == 2
                && list
                    .iter()
                    .any(|s| s.hub_session_id == parent_a && s.connected)
                && list
                    .iter()
                    .any(|s| s.hub_session_id == parent_b && !s.connected)
                && list.iter().all(|s| s.hub_session_id != child_hub_id)
        })
        .await;
        assert!(
            sessions.iter().all(|s| s.hub_session_id != child_hub_id),
            "reactivated parent must drop stale child records"
        );

        write_frame(
            &mut raw,
            &HubFrame::ChildRegister(sample_child_registration("fresh-child")),
        )
        .await;
        let fresh_child_id = derive_child_hub_session_id(&fp, "switch-a", "fresh-child");
        wait_for_sessions(&http, &base_url, &token, |list| {
            list.len() == 3
                && list
                    .iter()
                    .any(|s| s.hub_session_id == fresh_child_id && s.connected)
        })
        .await;
    }

    #[tokio::test]
    async fn hub_server_child_retire_removes_summary_and_closes_child_stream() {
        let hub = start_hub_with_node("sess-child-retire").await;
        hub.node
            .register_child(sample_child_registration("child-retire"));
        let child_hub_id = child_id_for_test(&hub, "sess-child-retire", "child-retire");
        hub.node.send_child_event(
            "child-retire",
            HubEvent::TextDelta {
                text: "before-retire".to_string(),
            },
        );
        wait_for_sessions(&hub.http, &hub.base_url, &hub.token, |list| {
            list.iter()
                .any(|s| s.hub_session_id == child_hub_id && s.event_count == 1)
        })
        .await;
        let mut stream = open_sse_stream(hub.server.http_addr(), &child_hub_id, &hub.token).await;
        let first = timeout(Duration::from_secs(5), read_next_sse_envelope(&mut stream))
            .await
            .expect("child replay before retire");
        assert_eq!(first.seq, 1);
        assert_eq!(first.session_id, "child-retire");

        hub.node.retire_child("child-retire");
        let sessions = wait_for_sessions(&hub.http, &hub.base_url, &hub.token, |list| {
            list.len() == 1 && list[0].hub_session_id == hub.hub_id
        })
        .await;
        assert!(
            !sessions.iter().any(|s| s.hub_session_id == child_hub_id),
            "retired child must disappear from /api/sessions"
        );
        let mut buf = [0u8; 1];
        let read = timeout(Duration::from_secs(5), stream.read(&mut buf))
            .await
            .expect("child stream should close after retire")
            .expect("read closed child stream");
        assert_eq!(read, 0, "child stream should reach EOF after retire");
    }

    #[tokio::test]
    async fn hub_client_reconnect_preserves_child_replay_and_reclaims_unclaimed_child_at_cap() {
        use rand::RngExt as _;

        let hub_key = InstallKey::generate();
        let mut node_secret = [0u8; 32];
        rand::rng().fill(&mut node_secret);
        let fp = node_fingerprint(&InstallKey::from_bytes(&node_secret));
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
        let http = http_client();
        let base_url = format!("http://{}", server.http_addr());
        let parent_local = "sess-e2e-child";
        let parent_hub = derive_hub_session_id(&fp, parent_local);
        let keep_hub = derive_child_hub_session_id(&fp, parent_local, "keep-child");
        let old_hub = derive_child_hub_session_id(&fp, parent_local, "old-unclaimed");

        let handle1 = HubClient::start(
            InstallKey::from_bytes(&node_secret),
            client_cfg.clone(),
            sample_registration(parent_local),
        );
        wait_until_connected(&handle1).await;
        handle1.register_child(sample_child_registration("keep-child"));
        handle1.register_child(sample_child_registration("old-unclaimed"));
        wait_for_sessions(&http, &base_url, &token, |list| {
            list.len() == 3
                && list
                    .iter()
                    .any(|s| s.hub_session_id == parent_hub && s.connected)
                && list
                    .iter()
                    .any(|s| s.hub_session_id == keep_hub && s.connected)
                && list
                    .iter()
                    .any(|s| s.hub_session_id == old_hub && s.connected)
        })
        .await;
        handle1.send_child_event(
            "keep-child",
            HubEvent::TextDelta {
                text: "keep-1".to_string(),
            },
        );
        handle1.send_child_event(
            "keep-child",
            HubEvent::TextDelta {
                text: "keep-2".to_string(),
            },
        );
        wait_for_sessions(&http, &base_url, &token, |list| {
            list.iter()
                .any(|s| s.hub_session_id == keep_hub && s.event_count == 2)
        })
        .await;

        let mut full = open_sse_stream(server.http_addr(), &keep_hub, &token).await;
        let first = timeout(Duration::from_secs(5), read_next_sse_envelope(&mut full))
            .await
            .expect("first child replay");
        let epoch = first.stream_epoch.clone();
        assert_eq!(first.seq, 1);
        assert_eq!(first.session_id, "keep-child");
        assert_eq!(
            first.event,
            HubEvent::TextDelta {
                text: "keep-1".to_string()
            }
        );
        let second = timeout(Duration::from_secs(5), read_next_sse_envelope(&mut full))
            .await
            .expect("second child replay");
        assert_eq!(second.seq, 2);
        assert_eq!(second.stream_epoch, epoch);
        assert_eq!(
            second.event,
            HubEvent::TextDelta {
                text: "keep-2".to_string()
            }
        );
        drop(full);

        drop(handle1);
        wait_for_sessions(&http, &base_url, &token, |list| {
            list.iter()
                .any(|s| s.hub_session_id == parent_hub && !s.connected)
                && list
                    .iter()
                    .any(|s| s.hub_session_id == keep_hub && !s.connected && s.event_count == 2)
        })
        .await;

        let handle2 = HubClient::start_with_children(
            InstallKey::from_bytes(&node_secret),
            client_cfg,
            sample_registration(parent_local),
            [sample_child_registration("keep-child")],
        );
        wait_until_connected(&handle2).await;
        wait_for_sessions(&http, &base_url, &token, |list| {
            list.iter()
                .any(|s| s.hub_session_id == keep_hub && s.connected && s.event_count == 2)
                && list
                    .iter()
                    .any(|s| s.hub_session_id == parent_hub && s.connected)
        })
        .await;

        // Resuming from the pre-reconnect cursor replays the preserved event
        // under the same epoch without a Reset, then streams a new live event.
        let cursor = format!("{epoch}:1");
        let mut resumed = open_sse_stream_with_last_event_id(
            server.http_addr(),
            &keep_hub,
            &token,
            Some(&cursor),
        )
        .await;
        let resumed_first = timeout(Duration::from_secs(5), read_next_sse_frame(&mut resumed))
            .await
            .expect("resumed child cursor frame");
        let SseFrame::Message { envelope, .. } = resumed_first else {
            panic!("expected preserved child replay without Reset, got {resumed_first:?}");
        };
        assert_eq!(envelope.seq, 2);
        assert_eq!(envelope.stream_epoch, epoch);
        assert_eq!(
            envelope.event,
            HubEvent::TextDelta {
                text: "keep-2".to_string()
            }
        );
        handle2.send_child_event(
            "keep-child",
            HubEvent::TextDelta {
                text: "keep-3".to_string(),
            },
        );
        let live = timeout(Duration::from_secs(5), read_next_sse_envelope(&mut resumed))
            .await
            .expect("live child event after reconnect");
        assert_eq!(live.seq, 3);
        assert_eq!(live.stream_epoch, epoch);
        assert_eq!(live.session_id, "keep-child");
        assert_eq!(
            live.event,
            HubEvent::TextDelta {
                text: "keep-3".to_string()
            }
        );
        drop(resumed);

        // Fill the child cap on the new connection; the unclaimed old child is
        // reclaimed instead of blocking the new registration.
        for i in 0..(HUB_MAX_CHILDREN_PER_SESSION - 2) {
            handle2.register_child(sample_child_registration(&format!("new-{i}")));
        }
        handle2.register_child(sample_child_registration("new-final"));
        let final_hub = derive_child_hub_session_id(&fp, parent_local, "new-final");
        wait_for_sessions(&http, &base_url, &token, |list| {
            list.len() == 1 + HUB_MAX_CHILDREN_PER_SESSION
                && list
                    .iter()
                    .any(|s| s.hub_session_id == keep_hub && s.connected && s.event_count == 3)
                && list
                    .iter()
                    .any(|s| s.hub_session_id == final_hub && s.connected)
                && list.iter().all(|s| s.hub_session_id != old_hub)
        })
        .await;

        // Retiring a reattached child after reconnect still removes it.
        handle2.retire_child("keep-child");
        wait_for_sessions(&http, &base_url, &token, |list| {
            list.len() == HUB_MAX_CHILDREN_PER_SESSION
                && list.iter().all(|s| s.hub_session_id != keep_hub)
                && list.iter().any(|s| s.hub_session_id == final_hub)
        })
        .await;
    }

    #[tokio::test]
    async fn hub_client_fresh_handle_batch_protects_retained_child_at_cap() {
        use rand::RngExt as _;

        let hub_key = InstallKey::generate();
        let mut node_secret = [0u8; 32];
        rand::rng().fill(&mut node_secret);
        let fp = node_fingerprint(&InstallKey::from_bytes(&node_secret));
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
        let http = http_client();
        let base_url = format!("http://{}", server.http_addr());
        let parent_local = "sess-e2e-batch";
        let parent_hub = derive_hub_session_id(&fp, parent_local);
        let replacement_child_id = "a-replacement";
        let replacement_hub = derive_child_hub_session_id(&fp, parent_local, replacement_child_id);

        // The node key is random, so the derived hub ids' order is too. Take a
        // full cap of candidates and retain the one whose derived hub id sorts
        // first: a premature reclaim would then deterministically delete the
        // retained child before any filler. Every candidate's child id sorts
        // after the replacement's, so the batch below sends the replacement
        // first.
        let mut candidates: Vec<(String, String)> = (0..HUB_MAX_CHILDREN_PER_SESSION)
            .map(|n| {
                let child_id = format!("z-child-{n}");
                let hub_id = derive_child_hub_session_id(&fp, parent_local, &child_id);
                (hub_id, child_id)
            })
            .collect();
        candidates.sort();
        let mut candidates = candidates.into_iter();
        let (retained_hub, retained_child_id) = candidates.next().expect("retained candidate");
        let retained_child_id = retained_child_id.as_str();
        let (filler_hubs, filler_ids): (Vec<String>, Vec<String>) = candidates.unzip();

        let handle1 = HubClient::start(
            InstallKey::from_bytes(&node_secret),
            client_cfg.clone(),
            sample_registration(parent_local),
        );
        wait_until_connected(&handle1).await;
        handle1.register_child(sample_child_registration(retained_child_id));
        for child_id in &filler_ids {
            handle1.register_child(sample_child_registration(child_id));
        }
        wait_for_sessions(&http, &base_url, &token, |list| {
            list.len() == 1 + HUB_MAX_CHILDREN_PER_SESSION
                && list
                    .iter()
                    .any(|s| s.hub_session_id == retained_hub && s.connected)
        })
        .await;
        handle1.send_child_event(
            retained_child_id,
            HubEvent::TextDelta {
                text: "keep-1".to_string(),
            },
        );
        handle1.send_child_event(
            retained_child_id,
            HubEvent::TextDelta {
                text: "keep-2".to_string(),
            },
        );
        wait_for_sessions(&http, &base_url, &token, |list| {
            list.iter()
                .any(|s| s.hub_session_id == retained_hub && s.event_count == 2)
        })
        .await;
        let mut full = open_sse_stream(server.http_addr(), &retained_hub, &token).await;
        let first = timeout(Duration::from_secs(5), read_next_sse_envelope(&mut full))
            .await
            .expect("first retained event");
        let epoch = first.stream_epoch.clone();
        assert_eq!(first.seq, 1);
        let second = timeout(Duration::from_secs(5), read_next_sse_envelope(&mut full))
            .await
            .expect("second retained event");
        assert_eq!(second.seq, 2);
        assert_eq!(second.stream_epoch, epoch);
        drop(full);

        drop(handle1);
        wait_for_sessions(&http, &base_url, &token, |list| {
            list.iter()
                .any(|s| s.hub_session_id == parent_hub && !s.connected)
                && list
                    .iter()
                    .any(|s| s.hub_session_id == retained_hub && !s.connected && s.event_count == 2)
        })
        .await;

        // Fresh handle with both children passed atomically to
        // `start_with_children`: the replacement id sorts before the retained
        // id in the BTreeMap batch, and must not reclaim the still-awaiting
        // retained child.
        let handle2 = HubClient::start_with_children(
            InstallKey::from_bytes(&node_secret),
            client_cfg,
            sample_registration(parent_local),
            [
                sample_child_registration(replacement_child_id),
                sample_child_registration(retained_child_id),
            ],
        );
        wait_until_connected(&handle2).await;
        let sessions = wait_for_sessions(&http, &base_url, &token, |list| {
            list.len() == 3
                && list
                    .iter()
                    .any(|s| s.hub_session_id == parent_hub && s.connected)
                && list
                    .iter()
                    .any(|s| s.hub_session_id == retained_hub && s.connected && s.event_count == 2)
                && list
                    .iter()
                    .any(|s| s.hub_session_id == replacement_hub && s.connected)
        })
        .await;
        assert!(
            sessions
                .iter()
                .all(|s| !filler_hubs.contains(&s.hub_session_id)),
            "unclaimed detached children must be cleaned up at ChildSyncComplete"
        );

        let cursor = format!("{epoch}:1");
        let mut resumed = open_sse_stream_with_last_event_id(
            server.http_addr(),
            &retained_hub,
            &token,
            Some(&cursor),
        )
        .await;
        let frame = timeout(Duration::from_secs(5), read_next_sse_frame(&mut resumed))
            .await
            .expect("resumed retained child frame");
        let SseFrame::Message { envelope, .. } = frame else {
            panic!("expected retained child replay under original epoch, got {frame:?}");
        };
        assert_eq!(envelope.seq, 2);
        assert_eq!(envelope.stream_epoch, epoch);
        assert_eq!(
            envelope.event,
            HubEvent::TextDelta {
                text: "keep-2".to_string()
            }
        );
    }

    #[tokio::test]
    async fn hub_client_empty_child_batch_sends_sync_complete_and_prunes_detached() {
        use rand::RngExt as _;

        let hub_key = InstallKey::generate();
        let mut node_secret = [0u8; 32];
        rand::rng().fill(&mut node_secret);
        let fp = node_fingerprint(&InstallKey::from_bytes(&node_secret));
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
        let http = http_client();
        let base_url = format!("http://{}", server.http_addr());
        let parent_local = "sess-e2e-empty-child-batch";
        let parent_hub = derive_hub_session_id(&fp, parent_local);
        let detached_hub = derive_child_hub_session_id(&fp, parent_local, "detached-child");

        let handle1 = HubClient::start(
            InstallKey::from_bytes(&node_secret),
            client_cfg.clone(),
            sample_registration(parent_local),
        );
        wait_until_connected(&handle1).await;
        handle1.register_child(sample_child_registration("detached-child"));
        wait_for_sessions(&http, &base_url, &token, |list| {
            list.len() == 2
                && list
                    .iter()
                    .any(|s| s.hub_session_id == detached_hub && s.connected)
        })
        .await;
        drop(handle1);
        wait_for_sessions(&http, &base_url, &token, |list| {
            list.iter()
                .any(|s| s.hub_session_id == parent_hub && !s.connected)
                && list
                    .iter()
                    .any(|s| s.hub_session_id == detached_hub && !s.connected)
        })
        .await;

        let handle2 = HubClient::start(
            InstallKey::from_bytes(&node_secret),
            client_cfg,
            sample_registration(parent_local),
        );
        wait_until_connected(&handle2).await;
        wait_for_sessions(&http, &base_url, &token, |list| {
            list.len() == 1 && list[0].hub_session_id == parent_hub && list[0].connected
        })
        .await;
        {
            let sessions = server.state.sessions.lock().unwrap();
            let parent = sessions.get(&parent_hub).expect("parent record");
            assert!(!parent.children_sync_pending);
            assert!(parent.children.is_empty());
            assert!(!sessions.contains_key(&detached_hub));
        }

        // Later child registrations work normally and leave live children alone.
        handle2.register_child(sample_child_registration("live-a"));
        handle2.register_child(sample_child_registration("live-b"));
        let live_a = derive_child_hub_session_id(&fp, parent_local, "live-a");
        let live_b = derive_child_hub_session_id(&fp, parent_local, "live-b");
        handle2.send_child_event(
            "live-a",
            HubEvent::TextDelta {
                text: "live-event".to_string(),
            },
        );
        wait_for_sessions(&http, &base_url, &token, |list| {
            list.len() == 3
                && list
                    .iter()
                    .any(|s| s.hub_session_id == live_a && s.connected && s.event_count == 1)
                && list
                    .iter()
                    .any(|s| s.hub_session_id == live_b && s.connected)
                && list
                    .iter()
                    .any(|s| s.hub_session_id == parent_hub && s.connected)
        })
        .await;
        let sessions = server.state.sessions.lock().unwrap();
        let parent = sessions.get(&parent_hub).expect("parent record");
        assert!(!parent.children_sync_pending);
        assert_eq!(
            parent.children,
            HashSet::from([live_a.clone(), live_b.clone()])
        );
        assert!(sessions.contains_key(&live_a));
        assert!(sessions.contains_key(&live_b));
    }
}
