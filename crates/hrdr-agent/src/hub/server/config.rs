use std::collections::HashSet;
use std::fmt::{
    self,
    Write as _,
};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

use rand::RngExt as _;

use crate::messaging::identity::fingerprint_from_bytes;
use crate::messaging::peers::{
    PeerConfig,
    decode_noise_public_key,
};

/// Default TCP address for inbound Noise IK node connections.
pub const DEFAULT_HUB_LISTEN_ADDR: &str = "127.0.0.1:45850";

/// Default TCP address for the hub HTTP/1.1 + SSE client API.
pub const DEFAULT_HUB_HTTP_LISTEN_ADDR: &str = "127.0.0.1:45851";

/// The default hub state directory: `$XDG_DATA_HOME/hrdr` (or
/// `~/.local/share/hrdr`), the same root a local hrdr keeps its sessions under.
/// `--state-dir` / `HRDR_HUB_STATE_DIR` / `[hub] state_dir` override it.
pub fn default_hub_state_dir() -> PathBuf {
    // The fallback must be absolute: a relative path would scatter session
    // files into whatever directory the hub happened to be started in.
    hjkl_xdg::data_dir("hrdr").unwrap_or_else(|_| std::env::temp_dir().join("hrdr"))
}

/// Default maximum number of recent [`HubEventEnvelope`]s retained per session
/// for SSE catch-up replay. A run of consecutive streaming deltas takes one
/// slot, and a full ring folds each into one entry before it evicts the oldest.
///
/// [`HubEventEnvelope`]: crate::hub::protocol::HubEventEnvelope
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
///
/// [`broadcast`]: tokio::sync::broadcast
pub const HUB_BROADCAST_CAPACITY: usize = 256;

/// Maximum time an HTTP command endpoint waits for a node's `CommandAck`.
pub const HUB_COMMAND_ACK_TIMEOUT: Duration = Duration::from_secs(10);

/// Default maximum silence between node frames before the hub marks the node
/// offline and fails its pending command acknowledgements.
pub const DEFAULT_HUB_NODE_IDLE_TIMEOUT: Duration = Duration::from_secs(45);

/// Default maximum time hub shutdown waits for active connections to finish.
pub const DEFAULT_HUB_SHUTDOWN_GRACE: Duration = Duration::from_secs(10);

/// Maximum time allowed for a connecting node to finish the Noise IK handshake.
pub(super) const HUB_NODE_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Maximum number of producer epochs tracked per session for gap detection.
pub(super) const HUB_PRODUCER_EPOCH_MAX: usize = 8;

/// Response header on every hub HTTP response carrying the hub's build
/// identity ([`HubBuildVersion`]).
pub const HUB_BUILD_VERSION_HEADER: &str = "X-Hrdr-Version";

/// Build identity a hub reports when its embedding binary does not supply one:
/// this crate's version with an unknown commit suffix.
pub const DEFAULT_HUB_BUILD_VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), "+unknown");

/// Build identity stamped in [`HUB_BUILD_VERSION_HEADER`]: the release version
/// (semver) plus the git commit it was built from, e.g. `0.39.0+4f2a1c9`, so a
/// rebuild of the same version is still a different identity.
///
/// Validated at construction, so no response head can be split by a value a
/// caller passed in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HubBuildVersion(String);

impl HubBuildVersion {
    /// The header value.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for HubBuildVersion {
    type Err = String;

    /// Parse a build identity for [`HUB_BUILD_VERSION_HEADER`]: surrounding
    /// whitespace is trimmed; the remainder must be non-empty and free of
    /// internal whitespace and control characters.
    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("build version must not be empty".to_string());
        }
        if trimmed
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
        {
            return Err(format!(
                "build version {trimmed:?} must not contain whitespace or control characters"
            ));
        }
        Ok(Self(trimmed.to_string()))
    }
}

impl fmt::Display for HubBuildVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Default for HubBuildVersion {
    fn default() -> Self {
        Self(DEFAULT_HUB_BUILD_VERSION.to_string())
    }
}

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
    pub(super) fn mode_name(&self) -> &'static str {
        match self {
            HubHttpAuth::Bearer(_) => "bearer",
            HubHttpAuth::Tailscale { .. } | HubHttpAuth::TailscaleAnyUser => "tailscale",
        }
    }
}

/// Configuration for starting a [`HubServer`].
///
/// [`HubServer`]: super::HubServer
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
    /// Durable hub state directory (`--state-dir` / `HRDR_HUB_STATE_DIR`): the
    /// hub keeps each node's session records and transcripts in the shared
    /// session format under `<state_dir>/nodes/<node-partition>/sessions`
    /// ([`default_hub_state_dir`] is the CLI's default). `None` keeps the store
    /// memory-only, as a hub with no state directory runs.
    pub state_dir: Option<PathBuf>,
    /// Build identity stamped in [`HUB_BUILD_VERSION_HEADER`] on every HTTP
    /// response. Defaults to [`DEFAULT_HUB_BUILD_VERSION`].
    pub build_version: HubBuildVersion,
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
            state_dir: None,
            build_version: HubBuildVersion::default(),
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

pub(super) fn generate_request_id() -> String {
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
