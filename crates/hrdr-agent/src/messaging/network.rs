//! TCP + Noise IK authenticated transport implementing [`crate::seam::Transport`].
//!
//! Framing and authentication:
//! - Mutual static X25519 authentication via [`NOISE_PATTERN`] (`snow`), with
//!   keys deterministically derived from each peer's [`InstallKey`]. Unknown or
//!   unpinned static keys are refused during the handshake — never falling back
//!   to an unencrypted or unverified path.
//! - Logical application frames are bounded by [`NETWORK_FRAME_MAX_BYTES`]
//!   (enforced before sending and before allocating on receive) and chunked
//!   across Noise transport messages ([`NOISE_CHUNK_MAX_BYTES`]) so a full
//!   64 KiB [`MAX_MESSAGE_BYTES`] body plus certificate chain transfers cleanly
//!   within Noise's 65,535-byte message cap.
//! - Every peer message carries a [`SignedEnvelope`] verified against the
//!   pinned peer's Ed25519 install public key with [`DEFAULT_CLOCK_SKEW_SECS`]
//!   NTP drift tolerance, deduplicated by `request_id` via [`RequestDedupe`],
//!   and delivered into the target [`Mailbox`].
//! - For same-machine loopback listeners (`127.0.0.1`), an optional
//!   [`LoopbackTokenStore`] requires a single-use, short-TTL token issued over
//!   kernel-authenticated `local_ipc` and bound to `(listener_port, client_ip)`.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ed25519_dalek::PUBLIC_KEY_LENGTH;
use hrdr_tools::local_ipc::Harness;
use rand::RngExt as _;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, oneshot};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::timeout;

use super::attachments::{
    AttachmentAssembler, AttachmentError, AttachmentManifest, OutgoingAttachment,
    PEER_ATTACHMENT_MAX_BYTES, PEER_ATTACHMENTS_MAX_COUNT, PEER_ATTACHMENTS_TOTAL_MAX_BYTES,
    SignedAttachmentChunk, cleanup_persisted_attachments, validate_attachment_manifests,
};
use super::identity::{
    DEFAULT_CLOCK_SKEW_SECS, DEFAULT_CONTENT_TYPE, DEFAULT_SESSION_CERT_TTL_SECS, InstallKey,
    NOISE_KEY_LENGTH, NoiseKeypair, RequestDedupe, SessionKey, SignedEnvelope, generate_request_id,
    unix_now_secs, verify_attachment_chunk_with_skew, verify_envelope_with_skew,
};
use super::protocol::{DEADLINE, MAX_MESSAGE_BYTES, SendStatus};
use crate::seam::{Address, AgentId, Envelope, Mailbox, Transport};
use crate::{PeerIdentity, PeerMessage};

/// Noise IK handshake pattern used by the TCP transport.
pub const NOISE_PATTERN: &str = "Noise_IK_25519_ChaChaPoly_BLAKE2s";

/// Handshake prologue binding the Noise transcript to hrdr's network protocol.
const NOISE_PROLOGUE: &[u8] = b"hrdr-net-v1";

/// Wire version for JSON requests and replies carried inside the Noise stream.
pub const NETWORK_PROTOCOL_VERSION: u32 = 3;

/// Maximum encrypted Noise message size permitted by the Noise specification.
pub const NOISE_MESSAGE_MAX_BYTES: usize = 65_535;

/// ChaCha20-Poly1305 AEAD authentication tag length in bytes.
const NOISE_TAG_BYTES: usize = 16;

/// Maximum plaintext bytes carried in a single Noise transport message.
pub const NOISE_CHUNK_MAX_BYTES: usize = NOISE_MESSAGE_MAX_BYTES - NOISE_TAG_BYTES;

/// Maximum logical frame size (in bytes) over the Noise stream.
///
/// Accommodates a full 64 KiB [`MAX_MESSAGE_BYTES`] body plus JSON framing,
/// [`SignedEnvelope`] metadata, and session/child certificates while remaining
/// strictly bounded.
pub const NETWORK_FRAME_MAX_BYTES: usize = 128 * 1024;

/// Overall wall-clock budget for a single accepted connection worker
/// (Noise IK handshake + request + reply).
const CONNECTION_DEADLINE: Duration = DEADLINE.saturating_mul(3);

/// Default lifetime of a single-use loopback OS-user authentication token.
pub const LOOPBACK_TOKEN_TTL: Duration = Duration::from_secs(10);

/// Maximum number of active loopback tokens retained by [`LoopbackTokenStore`].
pub const LOOPBACK_TOKEN_CAPACITY: usize = 256;

/// Maximum concurrent connection workers served by a [`NetworkListener`].
const MAX_WORKERS: usize = 16;

/// Length of the 4-byte big-endian frame length prefix.
const LENGTH_PREFIX_BYTES: usize = 4;

/// Single-use loopback authentication grant returned over `local_ipc`.
#[derive(Clone, PartialEq, Eq)]
pub struct LoopbackTokenGrant {
    pub port: u16,
    pub token: String,
}

impl fmt::Debug for LoopbackTokenGrant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Never print the secret loopback token in Debug output.
        f.debug_struct("LoopbackTokenGrant")
            .field("port", &self.port)
            .finish_non_exhaustive()
    }
}

struct LoopbackTokenEntry {
    listener_port: u16,
    client_ip: IpAddr,
    issued_at: Instant,
}

struct TokenStoreInner {
    capacity: usize,
    ttl: Duration,
    tokens: HashMap<String, LoopbackTokenEntry>,
    order: VecDeque<(String, Instant)>,
}

impl TokenStoreInner {
    fn evict_expired(&mut self, now: Instant) {
        while let Some((token, issued_at)) = self.order.front() {
            let stale = self
                .tokens
                .get(token)
                .is_none_or(|entry| entry.issued_at != *issued_at);
            if stale {
                self.order.pop_front();
            } else if now.saturating_duration_since(*issued_at) >= self.ttl {
                if let Some((token, _)) = self.order.pop_front() {
                    self.tokens.remove(&token);
                }
            } else {
                break;
            }
        }
        // Compact out-of-order consumed entries if the queue grows beyond 2x capacity.
        if self.order.len() > self.capacity.saturating_mul(2) {
            self.order.retain(|(token, issued_at)| {
                self.tokens
                    .get(token)
                    .is_some_and(|entry| entry.issued_at == *issued_at)
            });
        }
    }
}

/// Bounded, short-TTL store of single-use tokens binding a kernel-authenticated
/// `local_ipc` caller to a specific loopback `(listener_port, client_ip)`.
pub struct LoopbackTokenStore {
    inner: Mutex<TokenStoreInner>,
}

impl Default for LoopbackTokenStore {
    fn default() -> Self {
        Self::new(LOOPBACK_TOKEN_CAPACITY, LOOPBACK_TOKEN_TTL)
    }
}

impl fmt::Debug for LoopbackTokenStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let inner = self.inner.lock().unwrap();
        f.debug_struct("LoopbackTokenStore")
            .field("capacity", &inner.capacity)
            .field("ttl", &inner.ttl)
            .field("active_tokens", &inner.tokens.len())
            .finish_non_exhaustive()
    }
}

impl LoopbackTokenStore {
    /// Create a token store with explicit capacity and TTL bounds.
    pub fn new(capacity: usize, ttl: Duration) -> Self {
        Self {
            inner: Mutex::new(TokenStoreInner {
                capacity,
                ttl,
                tokens: HashMap::new(),
                order: VecDeque::new(),
            }),
        }
    }

    /// Issue a fresh 256-bit random token bound to `(listener_port, client_ip)`.
    pub fn issue(&self, listener_port: u16, client_ip: IpAddr) -> String {
        self.issue_at(listener_port, client_ip, Instant::now())
    }

    /// Deterministic variant of [`Self::issue`] accepting an explicit timestamp.
    pub fn issue_at(&self, listener_port: u16, client_ip: IpAddr, now: Instant) -> String {
        let mut bytes = [0u8; 32];
        rand::rng().fill(&mut bytes);
        let mut token = String::with_capacity(64);
        for byte in bytes {
            use std::fmt::Write as _;
            let _ = write!(&mut token, "{byte:02x}");
        }

        let mut inner = self.inner.lock().unwrap();
        inner.evict_expired(now);
        if inner.capacity > 0 {
            while inner.tokens.len() >= inner.capacity {
                let Some((oldest, oldest_ts)) = inner.order.pop_front() else {
                    break;
                };
                if inner
                    .tokens
                    .get(&oldest)
                    .is_some_and(|entry| entry.issued_at == oldest_ts)
                {
                    inner.tokens.remove(&oldest);
                }
            }
            inner.tokens.insert(
                token.clone(),
                LoopbackTokenEntry {
                    listener_port,
                    client_ip,
                    issued_at: now,
                },
            );
            inner.order.push_back((token.clone(), now));
        }
        token
    }

    /// Verify and atomically consume `token` if it is unexpired and matches
    /// `(listener_port, client_ip)`. Returns `false` for missing, expired,
    /// replayed, or mismatched tokens.
    pub fn verify_and_consume(&self, token: &str, listener_port: u16, client_ip: IpAddr) -> bool {
        self.verify_and_consume_at(token, listener_port, client_ip, Instant::now())
    }

    /// Deterministic variant of [`Self::verify_and_consume`] accepting an explicit timestamp.
    pub fn verify_and_consume_at(
        &self,
        token: &str,
        listener_port: u16,
        client_ip: IpAddr,
        now: Instant,
    ) -> bool {
        let mut inner = self.inner.lock().unwrap();
        inner.evict_expired(now);
        let matches = inner.tokens.get(token).is_some_and(|entry| {
            entry.listener_port == listener_port
                && entry.client_ip == client_ip
                && now.saturating_duration_since(entry.issued_at) < inner.ttl
        });
        if matches {
            inner.tokens.remove(token);
            true
        } else {
            false
        }
    }

    /// Number of currently stored (not yet evicted) tokens.
    pub fn len(&self) -> usize {
        self.inner.lock().unwrap().tokens.len()
    }

    /// Whether the store currently holds no tokens.
    pub fn is_empty(&self) -> bool {
        self.inner.lock().unwrap().tokens.is_empty()
    }
}

/// A pinned peer authorized to connect over Noise IK.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustedPeer {
    /// Human-readable machine name for remote provenance, or `None` for loopback.
    pub machine: Option<String>,
    /// Pinned 32-byte Noise X25519 static public key.
    pub noise_public_key: [u8; NOISE_KEY_LENGTH],
    /// Pinned 32-byte Ed25519 install public key used to verify [`SignedEnvelope`]s.
    pub install_public_key: [u8; PUBLIC_KEY_LENGTH],
}

/// Registry of pinned peers authorized for Noise IK connections, indexed by
/// their 32-byte Noise X25519 static public key.
#[derive(Debug, Clone, Default)]
pub struct PeerTrust {
    peers: HashMap<[u8; NOISE_KEY_LENGTH], TrustedPeer>,
}

impl PeerTrust {
    pub fn new() -> Self {
        Self::default()
    }

    /// Authorize a pinned peer.
    pub fn insert(&mut self, peer: TrustedPeer) {
        self.peers.insert(peer.noise_public_key, peer);
    }

    /// Authorize a peer directly from its [`InstallKey`] (deriving its Noise
    /// X25519 static public key automatically).
    pub fn insert_install_key(&mut self, install_key: &InstallKey, machine: Option<String>) {
        self.insert(TrustedPeer {
            machine,
            noise_public_key: install_key.noise_keypair().public,
            install_public_key: install_key.public_key_bytes(),
        });
    }

    /// Remove an authorized peer by its Noise static public key.
    pub fn remove(&mut self, noise_public_key: &[u8; NOISE_KEY_LENGTH]) -> Option<TrustedPeer> {
        self.peers.remove(noise_public_key)
    }

    /// Look up an authorized peer by its Noise static public key.
    pub fn get(&self, noise_public_key: &[u8; NOISE_KEY_LENGTH]) -> Option<&TrustedPeer> {
        self.peers.get(noise_public_key)
    }

    pub fn len(&self) -> usize {
        self.peers.len()
    }

    pub fn is_empty(&self) -> bool {
        self.peers.is_empty()
    }
}

/// Live session metadata returned by a network probe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkSessionInfo {
    pub session_id: String,
    pub session_name: String,
    pub working_directory: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
    pub fingerprint: String,
    pub harness: Harness,
}

/// Addressable destination and pinned Noise static public key for a peer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemotePeer {
    pub addr: SocketAddr,
    pub noise_public_key: [u8; NOISE_KEY_LENGTH],
    pub machine: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct NetworkRequest {
    version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    loopback_token: Option<String>,
    payload: NetworkPayload,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum NetworkPayload {
    Probe,
    Message {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sender_name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sender_cwd: Option<String>,
        envelope: Box<SignedEnvelope>,
    },
    AttachmentChunk {
        chunk: Box<SignedAttachmentChunk>,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct NetworkReply {
    version: u32,
    status: SendStatus,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    sessions: Vec<NetworkSessionInfo>,
}

fn noise_params() -> snow::params::NoiseParams {
    NOISE_PATTERN
        .parse()
        .expect("NOISE_PATTERN is a valid Noise IK parameter string")
}

async fn write_raw_frame_inner(
    stream: &mut TcpStream,
    payload: &[u8],
    max_len: usize,
) -> io::Result<()> {
    if payload.len() > max_len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "wire frame exceeds byte limit",
        ));
    }
    let len = u32::try_from(payload.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "wire frame length overflow"))?;
    stream.write_all(&len.to_be_bytes()).await?;
    stream.write_all(payload).await?;
    stream.flush().await
}

async fn write_raw_frame(
    stream: &mut TcpStream,
    payload: &[u8],
    max_len: usize,
    deadline: Duration,
) -> io::Result<()> {
    timeout(deadline, write_raw_frame_inner(stream, payload, max_len))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "timed out writing network frame"))?
}

async fn read_raw_frame_inner(stream: &mut TcpStream, max_len: usize) -> io::Result<Vec<u8>> {
    let mut header = [0u8; LENGTH_PREFIX_BYTES];
    stream.read_exact(&mut header).await?;
    let len = u32::from_be_bytes(header) as usize;
    if len > max_len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "wire frame exceeds byte limit",
        ));
    }
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf).await?;
    Ok(buf)
}

async fn read_raw_frame(
    stream: &mut TcpStream,
    max_len: usize,
    deadline: Duration,
) -> io::Result<Vec<u8>> {
    timeout(deadline, read_raw_frame_inner(stream, max_len))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "timed out reading network frame"))?
}

/// Authenticated, encrypted TCP stream in Noise IK transport mode.
pub(crate) struct NoiseStream {
    stream: TcpStream,
    transport: snow::TransportState,
}

impl NoiseStream {
    /// Perform the initiator side of a Noise IK handshake, pinning the
    /// responder's 32-byte X25519 static public key.
    pub(crate) async fn handshake_initiator(
        mut stream: TcpStream,
        local_keypair: &NoiseKeypair,
        remote_public_key: &[u8; NOISE_KEY_LENGTH],
        deadline: Duration,
    ) -> io::Result<Self> {
        let mut handshake = snow::Builder::new(noise_params())
            .local_private_key(&local_keypair.private)
            .map_err(noise_err)?
            .remote_public_key(remote_public_key)
            .map_err(noise_err)?
            .prologue(NOISE_PROLOGUE)
            .map_err(noise_err)?
            .build_initiator()
            .map_err(noise_err)?;

        let mut buf = vec![0u8; NOISE_MESSAGE_MAX_BYTES];
        let n = handshake.write_message(&[], &mut buf).map_err(noise_err)?;
        write_raw_frame(&mut stream, &buf[..n], NOISE_MESSAGE_MAX_BYTES, deadline).await?;

        let response = read_raw_frame(&mut stream, NOISE_MESSAGE_MAX_BYTES, deadline).await?;
        handshake
            .read_message(&response, &mut buf)
            .map_err(noise_err)?;

        let transport = handshake.into_transport_mode().map_err(noise_err)?;
        Ok(Self { stream, transport })
    }

    /// Perform the responder side of a Noise IK handshake, immediately refusing
    /// any initiator whose static X25519 public key is not pinned in `trust`.
    pub(crate) async fn handshake_responder(
        mut stream: TcpStream,
        local_keypair: &NoiseKeypair,
        trust: &Mutex<PeerTrust>,
        deadline: Duration,
    ) -> io::Result<(Self, TrustedPeer)> {
        let mut handshake = snow::Builder::new(noise_params())
            .local_private_key(&local_keypair.private)
            .map_err(noise_err)?
            .prologue(NOISE_PROLOGUE)
            .map_err(noise_err)?
            .build_responder()
            .map_err(noise_err)?;

        let mut buf = vec![0u8; NOISE_MESSAGE_MAX_BYTES];
        let msg1 = read_raw_frame(&mut stream, NOISE_MESSAGE_MAX_BYTES, deadline).await?;
        handshake.read_message(&msg1, &mut buf).map_err(noise_err)?;

        let remote_static: [u8; NOISE_KEY_LENGTH] = handshake
            .get_remote_static()
            .and_then(|slice| slice.try_into().ok())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "missing remote Noise static key",
                )
            })?;
        let trusted_peer = trust
            .lock()
            .unwrap()
            .get(&remote_static)
            .cloned()
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "unpinned remote Noise static key",
                )
            })?;

        let n = handshake.write_message(&[], &mut buf).map_err(noise_err)?;
        write_raw_frame(&mut stream, &buf[..n], NOISE_MESSAGE_MAX_BYTES, deadline).await?;

        let transport = handshake.into_transport_mode().map_err(noise_err)?;
        Ok((Self { stream, transport }, trusted_peer))
    }

    /// Encrypt and send one logical application frame, chunked across Noise
    /// transport messages under a single overall `deadline`. Rejects oversize
    /// payloads before touching the socket.
    pub(crate) async fn write_frame(
        &mut self,
        payload: &[u8],
        deadline: Duration,
    ) -> io::Result<()> {
        if payload.len() > NETWORK_FRAME_MAX_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "network frame exceeds byte limit",
            ));
        }
        let total_len = u32::try_from(payload.len()).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "network frame length overflow")
        })?;

        timeout(deadline, async {
            let mut cipher_buf = vec![0u8; NOISE_MESSAGE_MAX_BYTES];
            let first_payload_len = payload
                .len()
                .min(NOISE_CHUNK_MAX_BYTES - LENGTH_PREFIX_BYTES);
            let mut first_plain = Vec::with_capacity(LENGTH_PREFIX_BYTES + first_payload_len);
            first_plain.extend_from_slice(&total_len.to_be_bytes());
            first_plain.extend_from_slice(&payload[..first_payload_len]);

            let n = self
                .transport
                .write_message(&first_plain, &mut cipher_buf)
                .map_err(noise_err)?;
            write_raw_frame_inner(&mut self.stream, &cipher_buf[..n], NOISE_MESSAGE_MAX_BYTES)
                .await?;

            let mut offset = first_payload_len;
            while offset < payload.len() {
                let end = (offset + NOISE_CHUNK_MAX_BYTES).min(payload.len());
                let n = self
                    .transport
                    .write_message(&payload[offset..end], &mut cipher_buf)
                    .map_err(noise_err)?;
                write_raw_frame_inner(&mut self.stream, &cipher_buf[..n], NOISE_MESSAGE_MAX_BYTES)
                    .await?;
                offset = end;
            }
            Ok(())
        })
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "timed out writing network frame"))?
    }

    /// Receive and decrypt one logical application frame under a single overall
    /// `deadline`, rejecting oversize frames before allocating the reassembly
    /// buffer.
    pub(crate) async fn read_frame(&mut self, deadline: Duration) -> io::Result<Vec<u8>> {
        timeout(deadline, async {
            let mut plain_buf = vec![0u8; NOISE_MESSAGE_MAX_BYTES];
            let first_raw = read_raw_frame_inner(&mut self.stream, NOISE_MESSAGE_MAX_BYTES).await?;
            let first_len = self
                .transport
                .read_message(&first_raw, &mut plain_buf)
                .map_err(noise_err)?;
            if first_len < LENGTH_PREFIX_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "truncated network frame header",
                ));
            }
            let total_len = u32::from_be_bytes(
                plain_buf[..LENGTH_PREFIX_BYTES]
                    .try_into()
                    .expect("slice length matches 4-byte prefix"),
            ) as usize;
            if total_len > NETWORK_FRAME_MAX_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "network frame exceeds byte limit",
                ));
            }
            let first_data = &plain_buf[LENGTH_PREFIX_BYTES..first_len];
            if first_data.len() > total_len {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "network frame chunk exceeds declared length",
                ));
            }

            let mut out = Vec::with_capacity(total_len);
            out.extend_from_slice(first_data);
            while out.len() < total_len {
                let raw = read_raw_frame_inner(&mut self.stream, NOISE_MESSAGE_MAX_BYTES).await?;
                let n = self
                    .transport
                    .read_message(&raw, &mut plain_buf)
                    .map_err(noise_err)?;
                if n == 0 || out.len() + n > total_len {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "malformed network frame continuation chunk",
                    ));
                }
                out.extend_from_slice(&plain_buf[..n]);
            }
            Ok(out)
        })
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "timed out reading network frame"))?
    }

    async fn write_json<T: Serialize>(&mut self, value: &T, deadline: Duration) -> io::Result<()> {
        let bytes = serde_json::to_vec(value)?;
        self.write_frame(&bytes, deadline).await
    }

    async fn read_json<T: DeserializeOwned>(&mut self, deadline: Duration) -> io::Result<T> {
        let bytes = self.read_frame(deadline).await?;
        Ok(serde_json::from_slice(&bytes)?)
    }
}

fn noise_err(err: snow::Error) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("noise handshake or transport failed: {err}"),
    )
}

struct ListenerState {
    session_info: NetworkSessionInfo,
    dedupe: RequestDedupe,
    assembler: AttachmentAssembler,
    open: bool,
}

struct ListenerShared {
    local_addr: SocketAddr,
    noise_keypair: NoiseKeypair,
    trust: Arc<Mutex<PeerTrust>>,
    loopback_tokens: Option<Arc<LoopbackTokenStore>>,
    mailbox: Arc<Mailbox>,
    notify: Notify,
    state: Mutex<ListenerState>,
}

/// TCP + Noise IK server delivering verified peer messages into a [`Mailbox`].
pub struct NetworkListener {
    shared: Arc<ListenerShared>,
    install_public_key: [u8; PUBLIC_KEY_LENGTH],
    shutdown: Mutex<Option<oneshot::Sender<()>>>,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl NetworkListener {
    /// Bind a TCP + Noise IK listener on `bind_addr`.
    ///
    /// When `loopback_tokens` is `Some`, every request must present a valid,
    /// single-use token bound to `(local_addr.port(), peer_addr.ip())` inside
    /// the encrypted Noise IK stream.
    #[allow(clippy::too_many_arguments)]
    pub async fn bind(
        bind_addr: SocketAddr,
        session_id: String,
        session_name: String,
        working_directory: String,
        machine: Option<String>,
        install_key: Arc<InstallKey>,
        trust: Arc<Mutex<PeerTrust>>,
        mailbox: Arc<Mailbox>,
        loopback_tokens: Option<Arc<LoopbackTokenStore>>,
    ) -> io::Result<Self> {
        Self::bind_for_harness(
            bind_addr,
            session_id,
            session_name,
            working_directory,
            machine,
            Harness::Hrdr,
            install_key,
            trust,
            mailbox,
            loopback_tokens,
        )
        .await
    }

    /// Bind a TCP + Noise IK listener on `bind_addr` for a specific [`Harness`].
    #[allow(clippy::too_many_arguments)]
    pub async fn bind_for_harness(
        bind_addr: SocketAddr,
        session_id: String,
        session_name: String,
        working_directory: String,
        machine: Option<String>,
        harness: Harness,
        install_key: Arc<InstallKey>,
        trust: Arc<Mutex<PeerTrust>>,
        mailbox: Arc<Mailbox>,
        loopback_tokens: Option<Arc<LoopbackTokenStore>>,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind(bind_addr).await?;
        let local_addr = listener.local_addr()?;
        let noise_keypair = install_key.noise_keypair();
        let install_public_key = install_key.public_key_bytes();
        let session_info = NetworkSessionInfo {
            session_id,
            session_name,
            working_directory,
            machine,
            fingerprint: install_key.fingerprint(),
            harness,
        };
        let shared = Arc::new(ListenerShared {
            local_addr,
            noise_keypair,
            trust,
            loopback_tokens,
            mailbox,
            notify: Notify::new(),
            state: Mutex::new(ListenerState {
                session_info,
                dedupe: RequestDedupe::default(),
                assembler: AttachmentAssembler::default(),
                open: true,
            }),
        });
        let (shutdown, stopping) = oneshot::channel();
        let task = tokio::spawn(serve_network(listener, stopping, shared.clone()));
        Ok(Self {
            shared,
            install_public_key,
            shutdown: Mutex::new(Some(shutdown)),
            task: Mutex::new(Some(task)),
        })
    }

    /// Convenience constructor binding `127.0.0.1:0` with a fresh
    /// [`LoopbackTokenStore`] and the local [`InstallKey`] pinned in `PeerTrust`.
    pub async fn bind_loopback(
        session_id: String,
        session_name: String,
        working_directory: String,
        install_key: Arc<InstallKey>,
        mailbox: Arc<Mailbox>,
    ) -> io::Result<Self> {
        let mut trust = PeerTrust::new();
        trust.insert_install_key(&install_key, None);
        let tokens = Arc::new(LoopbackTokenStore::default());
        Self::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            session_id,
            session_name,
            working_directory,
            None,
            install_key,
            Arc::new(Mutex::new(trust)),
            mailbox,
            Some(tokens),
        )
        .await
    }

    /// Socket address the TCP listener is bound to.
    pub fn local_addr(&self) -> SocketAddr {
        self.shared.local_addr
    }

    /// This listener's 32-byte Noise X25519 static public key.
    pub fn noise_public_key(&self) -> [u8; NOISE_KEY_LENGTH] {
        self.shared.noise_keypair.public
    }

    /// This listener's 32-byte Ed25519 install public key.
    pub fn install_public_key(&self) -> [u8; PUBLIC_KEY_LENGTH] {
        self.install_public_key
    }

    /// Shared handle to the pinned peer trust registry.
    pub fn trust(&self) -> &Arc<Mutex<PeerTrust>> {
        &self.shared.trust
    }

    /// Shared handle to the [`LoopbackTokenStore`], if loopback token
    /// enforcement is enabled on this listener.
    pub fn loopback_tokens(&self) -> Option<Arc<LoopbackTokenStore>> {
        self.shared.loopback_tokens.clone()
    }

    /// Override the directory where verified incoming peer attachments are
    /// persisted (primarily for tests).
    pub fn set_attachment_storage_dir(&self, dir: PathBuf) {
        self.shared
            .state
            .lock()
            .unwrap()
            .assembler
            .set_storage_dir(dir);
    }

    /// Whether the listener still admits incoming messages.
    pub fn is_open(&self) -> bool {
        self.shared.state.lock().unwrap().open
    }

    /// Resolve on the next accepted message arrival or close.
    pub async fn arrival(&self) {
        self.shared.notify.notified().await;
    }

    /// Stop accepting new connections and wait for active workers to exit.
    pub async fn close(&self) {
        self.shared.state.lock().unwrap().open = false;
        self.shared.notify.notify_waiters();
        if let Some(shutdown) = self.shutdown.lock().unwrap().take() {
            let _ = shutdown.send(());
        }
        let task = self.task.lock().unwrap().take();
        if let Some(task) = task {
            let _ = task.await;
        }
    }
}

impl Drop for NetworkListener {
    fn drop(&mut self) {
        self.shared.state.lock().unwrap().open = false;
        self.shared.notify.notify_waiters();
        if let Some(task) = self.task.lock().unwrap().as_ref() {
            task.abort();
        }
    }
}

async fn serve_network(
    listener: TcpListener,
    mut stopping: oneshot::Receiver<()>,
    shared: Arc<ListenerShared>,
) {
    let mut workers = JoinSet::new();
    loop {
        tokio::select! {
            _ = &mut stopping => break,
            Some(_) = workers.join_next(), if !workers.is_empty() => {}
            accepted = listener.accept(), if workers.len() < MAX_WORKERS => {
                match accepted {
                    Ok((stream, peer_addr)) => {
                        let shared = shared.clone();
                        workers.spawn(async move {
                            let _ = timeout(
                                CONNECTION_DEADLINE,
                                handle_connection(stream, peer_addr, &shared),
                            )
                            .await;
                        });
                    }
                    Err(_) => {
                        // Transient accept errors (e.g. peer reset before accept)
                        // must not tear down the listener.
                    }
                }
            }
        }
    }
    shared.state.lock().unwrap().open = false;
    shared.notify.notify_waiters();
    workers.abort_all();
    while workers.join_next().await.is_some() {}
}

async fn handle_connection(
    stream: TcpStream,
    peer_addr: SocketAddr,
    shared: &ListenerShared,
) -> io::Result<()> {
    let _ = stream.set_nodelay(true);
    let (mut noise, trusted_peer) =
        NoiseStream::handshake_responder(stream, &shared.noise_keypair, &shared.trust, DEADLINE)
            .await?;

    let request: NetworkRequest = noise.read_json(DEADLINE).await?;
    if request.version != NETWORK_PROTOCOL_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsupported network messaging version",
        ));
    }

    if let Some(tokens) = &shared.loopback_tokens {
        let valid = request.loopback_token.as_deref().is_some_and(|token| {
            tokens.verify_and_consume(token, shared.local_addr.port(), peer_addr.ip())
        });
        if !valid {
            let reply = NetworkReply {
                version: NETWORK_PROTOCOL_VERSION,
                status: SendStatus::Unauthorized,
                sessions: Vec::new(),
            };
            return noise.write_json(&reply, DEADLINE).await;
        }
    }

    let reply = match request.payload {
        NetworkPayload::Probe => {
            let state = shared.state.lock().unwrap();
            if state.open {
                NetworkReply {
                    version: NETWORK_PROTOCOL_VERSION,
                    status: SendStatus::Accepted,
                    sessions: vec![state.session_info.clone()],
                }
            } else {
                NetworkReply {
                    version: NETWORK_PROTOCOL_VERSION,
                    status: SendStatus::Unavailable,
                    sessions: Vec::new(),
                }
            }
        }
        NetworkPayload::Message {
            sender_name,
            sender_cwd,
            envelope,
        } => {
            if envelope.body.len() > MAX_MESSAGE_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "peer message exceeds byte limit",
                ));
            }
            let local_session_id = shared.state.lock().unwrap().session_info.session_id.clone();
            let verified = match verify_envelope_with_skew(
                &envelope,
                unix_now_secs(),
                DEFAULT_CLOCK_SKEW_SECS,
                Some(&trusted_peer.install_public_key),
            ) {
                Ok(verified)
                    if envelope.recipient_session_id == local_session_id
                        && envelope.recipient_agent == "main" =>
                {
                    verified
                }
                Ok(_) | Err(_) => {
                    let reply = NetworkReply {
                        version: NETWORK_PROTOCOL_VERSION,
                        status: SendStatus::Unauthorized,
                        sessions: Vec::new(),
                    };
                    return noise.write_json(&reply, DEADLINE).await;
                }
            };

            let session_name = sender_name.unwrap_or_else(|| verified.session_id.clone());
            let cwd = sender_cwd.unwrap_or_default();
            let machine = trusted_peer
                .machine
                .clone()
                .or_else(|| verified.machine.clone());
            let peer_identity = PeerIdentity {
                session_id: verified.session_id.clone(),
                session_name,
                cwd,
                agent: verified.agent.clone(),
                machine,
                fingerprint: Some(verified.fingerprint.clone()),
                harness: Some(verified.harness),
            };

            let status = {
                let mut state = shared.state.lock().unwrap();
                if !state.open {
                    SendStatus::Unavailable
                } else if state.dedupe.contains(&envelope.request_id, Instant::now()) {
                    SendStatus::Accepted
                } else if !envelope.attachments.is_empty() {
                    match state.assembler.begin_transfer(
                        &envelope,
                        verified,
                        peer_identity,
                        Instant::now(),
                    ) {
                        Ok(()) => SendStatus::AwaitingAttachments,
                        Err(AttachmentError::TransferCapacityExceeded) => SendStatus::QueueFull,
                        Err(_) => SendStatus::Unauthorized,
                    }
                } else {
                    let request_id = envelope.request_id;
                    let message = PeerMessage {
                        sender: peer_identity,
                        body: envelope.body,
                        attachments: Vec::new(),
                    };
                    let status = shared.mailbox.send(Envelope::peer(message));
                    if status == SendStatus::Accepted {
                        state.dedupe.record(request_id, Instant::now());
                        shared.notify.notify_one();
                    }
                    status
                }
            };
            NetworkReply {
                version: NETWORK_PROTOCOL_VERSION,
                status,
                sessions: Vec::new(),
            }
        }
        NetworkPayload::AttachmentChunk { chunk } => {
            let verified = match verify_attachment_chunk_with_skew(
                &chunk,
                unix_now_secs(),
                DEFAULT_CLOCK_SKEW_SECS,
                Some(&trusted_peer.install_public_key),
            ) {
                Ok(verified) => verified,
                Err(_) => {
                    let reply = NetworkReply {
                        version: NETWORK_PROTOCOL_VERSION,
                        status: SendStatus::Unauthorized,
                        sessions: Vec::new(),
                    };
                    return noise.write_json(&reply, DEADLINE).await;
                }
            };
            let status = {
                let mut state = shared.state.lock().unwrap();
                if !state.open {
                    SendStatus::Unavailable
                } else if state.dedupe.contains(&chunk.request_id, Instant::now()) {
                    SendStatus::Accepted
                } else {
                    let request_id = chunk.request_id.clone();
                    match state
                        .assembler
                        .accept_chunk(&chunk, &verified, Instant::now())
                    {
                        Ok(None) => SendStatus::AwaitingAttachments,
                        Ok(Some(message)) => {
                            let persisted_paths: Vec<PathBuf> =
                                message.attachments.iter().map(|a| a.path.clone()).collect();
                            let status = shared.mailbox.send(Envelope::peer(message));
                            if status == SendStatus::Accepted {
                                state.dedupe.record(request_id, Instant::now());
                                shared.notify.notify_one();
                            } else {
                                cleanup_persisted_attachments(&persisted_paths);
                            }
                            status
                        }
                        Err(_) => SendStatus::Unauthorized,
                    }
                }
            };
            NetworkReply {
                version: NETWORK_PROTOCOL_VERSION,
                status,
                sessions: Vec::new(),
            }
        }
    };

    noise.write_json(&reply, DEADLINE).await
}

/// TCP + Noise IK client transport implementing [`crate::seam::Transport`].
pub struct NetworkTransport {
    install_key: Arc<InstallKey>,
    noise_keypair: NoiseKeypair,
    session_key: Mutex<SessionKey>,
    sender_name: String,
    sender_cwd: String,
    routes: Mutex<HashMap<String, RemotePeer>>,
}

impl NetworkTransport {
    /// Create a network transport signing envelopes under `install_key` and
    /// `session_id` as [`Harness::Hrdr`].
    pub fn new(
        install_key: Arc<InstallKey>,
        session_id: String,
        sender_name: String,
        sender_cwd: String,
        machine: Option<String>,
    ) -> Self {
        Self::new_for_harness(
            install_key,
            session_id,
            sender_name,
            sender_cwd,
            machine,
            Harness::Hrdr,
        )
    }

    /// Create a network transport signing envelopes under `install_key`,
    /// `session_id`, and `harness`.
    pub fn new_for_harness(
        install_key: Arc<InstallKey>,
        session_id: String,
        sender_name: String,
        sender_cwd: String,
        machine: Option<String>,
        harness: Harness,
    ) -> Self {
        let noise_keypair = install_key.noise_keypair();
        let session_key = SessionKey::generate_for_harness(
            &install_key,
            session_id,
            machine,
            harness,
            unix_now_secs(),
            DEFAULT_SESSION_CERT_TTL_SECS,
        );
        Self {
            install_key,
            noise_keypair,
            session_key: Mutex::new(session_key),
            sender_name,
            sender_cwd,
            routes: Mutex::new(HashMap::new()),
        }
    }

    /// Register a route mapping `session_id` to `peer` for [`Transport::deliver`].
    pub fn register_route(&self, session_id: impl Into<String>, peer: RemotePeer) {
        self.routes.lock().unwrap().insert(session_id.into(), peer);
    }

    /// Remove a previously registered route.
    pub fn unregister_route(&self, session_id: &str) {
        self.routes.lock().unwrap().remove(session_id);
    }

    /// This transport's 32-byte Noise X25519 static public key.
    pub fn noise_public_key(&self) -> [u8; NOISE_KEY_LENGTH] {
        self.noise_keypair.public
    }

    /// The SHA-256 fingerprint of this transport's [`InstallKey`].
    pub fn fingerprint(&self) -> String {
        self.install_key.fingerprint()
    }

    /// Probe a pinned peer over Noise IK for its live session descriptors.
    pub async fn probe(
        &self,
        peer: &RemotePeer,
        loopback_token: Option<String>,
    ) -> io::Result<(SendStatus, Vec<NetworkSessionInfo>)> {
        let reply = self
            .exchange(
                peer,
                NetworkRequest {
                    version: NETWORK_PROTOCOL_VERSION,
                    loopback_token,
                    payload: NetworkPayload::Probe,
                },
            )
            .await?;
        Ok((reply.status, reply.sessions))
    }

    /// Sign and deliver `text` to `recipient_session_id` on `peer` over TCP + Noise IK.
    pub async fn send_text(
        &self,
        peer: &RemotePeer,
        recipient_session_id: &str,
        text: String,
        loopback_token: Option<String>,
    ) -> io::Result<SendStatus> {
        if text.len() > MAX_MESSAGE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "peer message exceeds byte limit",
            ));
        }
        let envelope = self.sign_text(recipient_session_id, text)?;
        self.send_envelope(peer, envelope, loopback_token).await
    }

    /// Deliver a pre-signed [`SignedEnvelope`] to `peer` over TCP + Noise IK.
    pub async fn send_envelope(
        &self,
        peer: &RemotePeer,
        envelope: SignedEnvelope,
        loopback_token: Option<String>,
    ) -> io::Result<SendStatus> {
        if envelope.body.len() > MAX_MESSAGE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "peer message exceeds byte limit",
            ));
        }
        let reply = self
            .exchange(
                peer,
                NetworkRequest {
                    version: NETWORK_PROTOCOL_VERSION,
                    loopback_token,
                    payload: NetworkPayload::Message {
                        sender_name: Some(self.sender_name.clone()),
                        sender_cwd: Some(self.sender_cwd.clone()),
                        envelope: Box::new(envelope),
                    },
                },
            )
            .await?;
        Ok(reply.status)
    }

    /// Deliver a pre-signed [`SignedAttachmentChunk`] to `peer` over TCP + Noise IK.
    pub async fn send_attachment_chunk(
        &self,
        peer: &RemotePeer,
        chunk: SignedAttachmentChunk,
        loopback_token: Option<String>,
    ) -> io::Result<SendStatus> {
        let reply = self
            .exchange(
                peer,
                NetworkRequest {
                    version: NETWORK_PROTOCOL_VERSION,
                    loopback_token,
                    payload: NetworkPayload::AttachmentChunk {
                        chunk: Box::new(chunk),
                    },
                },
            )
            .await?;
        Ok(reply.status)
    }

    /// Sign and deliver `text` with zero or more chunked binary attachments to
    /// `target_session_id` on `remote` over TCP + Noise IK.
    ///
    /// When `attachments` is empty, behaves identically to [`Self::send_text`]
    /// without a loopback token.
    pub async fn send_with_attachments(
        &self,
        remote: &RemotePeer,
        target_session_id: &str,
        text: String,
        attachments: &[OutgoingAttachment],
    ) -> io::Result<SendStatus> {
        if attachments.is_empty() {
            return self.send_text(remote, target_session_id, text, None).await;
        }
        if text.len() > MAX_MESSAGE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "peer message exceeds byte limit",
            ));
        }
        let manifests: Vec<AttachmentManifest> = attachments
            .iter()
            .map(|att| att.manifest().clone())
            .collect();
        validate_attachment_manifests(
            &manifests,
            PEER_ATTACHMENT_MAX_BYTES,
            PEER_ATTACHMENTS_TOTAL_MAX_BYTES,
            PEER_ATTACHMENTS_MAX_COUNT,
        )
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err.to_string()))?;

        let request_id = generate_request_id();
        let envelope = {
            let mut session_key = self.session_key.lock().unwrap();
            let now = unix_now_secs();
            if session_key.certificate().expires_at_secs <= now.saturating_add(60) {
                let session_id = session_key.certificate().session_id.clone();
                let machine = session_key.certificate().machine.clone();
                session_key.recertify(
                    &self.install_key,
                    session_id,
                    machine,
                    now,
                    DEFAULT_SESSION_CERT_TTL_SECS,
                );
            }
            session_key
                .sign_envelope_with_attachments(
                    request_id.clone(),
                    target_session_id,
                    "main",
                    DEFAULT_CONTENT_TYPE,
                    text,
                    manifests,
                )
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err.to_string()))?
        };

        let status = self.send_envelope(remote, envelope, None).await?;
        if status != SendStatus::AwaitingAttachments {
            return Ok(status);
        }

        let mut last_status = status;
        for att in attachments {
            for (chunk_idx, chunk_bytes) in att.chunks().iter().enumerate() {
                let chunk = {
                    let session_key = self.session_key.lock().unwrap();
                    session_key
                        .sign_attachment_chunk(
                            &request_id,
                            &att.manifest().attachment_id,
                            chunk_idx as u32,
                            chunk_bytes,
                        )
                        .map_err(|err| {
                            io::Error::new(io::ErrorKind::InvalidInput, err.to_string())
                        })?
                };
                let chunk_status = self.send_attachment_chunk(remote, chunk, None).await?;
                last_status = chunk_status;
                if chunk_status != SendStatus::AwaitingAttachments {
                    return Ok(chunk_status);
                }
            }
        }
        Ok(last_status)
    }

    /// Sign a [`SignedEnvelope`] as `"main"` using an explicit `request_id`
    /// and `content_type`, recertifying the session key if its certificate is
    /// nearing expiry.
    pub fn sign_envelope_with_id(
        &self,
        request_id: &str,
        recipient_session_id: &str,
        content_type: &str,
        body: String,
    ) -> io::Result<SignedEnvelope> {
        let mut session_key = self.session_key.lock().unwrap();
        let now = unix_now_secs();
        if session_key.certificate().expires_at_secs <= now.saturating_add(60) {
            let session_id = session_key.certificate().session_id.clone();
            let machine = session_key.certificate().machine.clone();
            session_key.recertify(
                &self.install_key,
                session_id,
                machine,
                now,
                DEFAULT_SESSION_CERT_TTL_SECS,
            );
        }
        session_key
            .sign_envelope_with_id(request_id, recipient_session_id, "main", content_type, body)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err.to_string()))
    }

    fn sign_text(&self, recipient_session_id: &str, text: String) -> io::Result<SignedEnvelope> {
        let mut session_key = self.session_key.lock().unwrap();
        let now = unix_now_secs();
        if session_key.certificate().expires_at_secs <= now.saturating_add(60) {
            let session_id = session_key.certificate().session_id.clone();
            let machine = session_key.certificate().machine.clone();
            session_key.recertify(
                &self.install_key,
                session_id,
                machine,
                now,
                DEFAULT_SESSION_CERT_TTL_SECS,
            );
        }
        session_key
            .sign_envelope(recipient_session_id, "main", DEFAULT_CONTENT_TYPE, text)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err.to_string()))
    }

    async fn exchange(
        &self,
        peer: &RemotePeer,
        request: NetworkRequest,
    ) -> io::Result<NetworkReply> {
        // Pre-serialize and validate frame size before opening a connection so
        // an oversize frame is rejected without touching the wire.
        let encoded = serde_json::to_vec(&request)?;
        if encoded.len() > NETWORK_FRAME_MAX_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "network frame exceeds byte limit",
            ));
        }

        let stream = timeout(DEADLINE, TcpStream::connect(peer.addr))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "timed out connecting to peer"))?
            .map_err(|err| io::Error::new(err.kind(), format!("connecting to peer: {err}")))?;
        let _ = stream.set_nodelay(true);

        let mut noise = NoiseStream::handshake_initiator(
            stream,
            &self.noise_keypair,
            &peer.noise_public_key,
            DEADLINE,
        )
        .await?;
        noise.write_frame(&encoded, DEADLINE).await?;
        let reply: NetworkReply = noise.read_json(DEADLINE).await?;
        if reply.version != NETWORK_PROTOCOL_VERSION {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unsupported network messaging version",
            ));
        }
        Ok(reply)
    }
}

/// Cross-machine / loopback TCP + Noise IK transport over [`NetworkTransport`].
///
/// Only [`AgentId::Main`] is addressable across network peers; a
/// [`AgentId::Task`] address returns [`SendStatus::Unavailable`] without
/// opening a socket.
impl Transport for NetworkTransport {
    async fn deliver(&self, to: &Address, envelope: Envelope) -> io::Result<SendStatus> {
        if to.agent != AgentId::Main {
            return Ok(SendStatus::Unavailable);
        }
        if envelope.body.sent.len() > MAX_MESSAGE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "peer message exceeds byte limit",
            ));
        }
        let peer = {
            let routes = self.routes.lock().unwrap();
            match routes.get(&to.session).cloned() {
                Some(peer) => peer,
                None => return Ok(SendStatus::Unavailable),
            }
        };
        self.send_text(&peer, &to.session, envelope.body.sent, None)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Steer;
    use crate::messaging::Messaging;
    use crate::seam::Origin;
    use hrdr_tools::local_ipc::UserDirectory;

    fn temp_root() -> tempfile::TempDir {
        #[cfg(unix)]
        let root = tempfile::tempdir_in("/tmp");
        #[cfg(windows)]
        let root = tempfile::tempdir();
        root.unwrap()
    }

    #[tokio::test]
    async fn noise_ik_delivers_signed_envelope_including_full_64_kib_payload() {
        let server_key = Arc::new(InstallKey::generate());
        let client_key = Arc::new(InstallKey::generate());
        let mut trust = PeerTrust::new();
        trust.insert_install_key(&client_key, Some("box-sender".into()));

        let mailbox = Mailbox::new();
        let listener = NetworkListener::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            "session-receiver".into(),
            "receiver".into(),
            "/srv/receiver".into(),
            Some("box-receiver".into()),
            server_key.clone(),
            Arc::new(Mutex::new(trust)),
            mailbox.clone(),
            None,
        )
        .await
        .unwrap();

        let transport = NetworkTransport::new(
            client_key.clone(),
            "session-sender".into(),
            "sender".into(),
            "/srv/sender".into(),
            Some("box-sender".into()),
        );
        let peer = RemotePeer {
            addr: listener.local_addr(),
            noise_public_key: listener.noise_public_key(),
            machine: Some("box-receiver".into()),
        };

        // Probe returns the live session descriptor over Noise IK.
        let (probe_status, sessions) = transport.probe(&peer, None).await.unwrap();
        assert_eq!(probe_status, SendStatus::Accepted);
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].session_id, "session-receiver");
        assert_eq!(sessions[0].fingerprint, server_key.fingerprint());

        // Deliver a full 64 KiB (`MAX_MESSAGE_BYTES`) payload, which exceeds
        // `NOISE_CHUNK_MAX_BYTES` and exercises multi-chunk Noise framing.
        let full_body = "x".repeat(MAX_MESSAGE_BYTES);
        assert!(full_body.len() > NOISE_CHUNK_MAX_BYTES);
        let status = transport
            .send_text(&peer, "session-receiver", full_body.clone(), None)
            .await
            .unwrap();
        assert_eq!(status, SendStatus::Accepted);

        let delivered = mailbox.try_recv().expect("message queued in mailbox");
        assert_eq!(delivered.body.sent, full_body);
        match delivered.from {
            Origin::Peer(identity) => {
                assert_eq!(identity.session_id, "session-sender");
                assert_eq!(identity.session_name, "sender");
                assert_eq!(identity.cwd, "/srv/sender");
                assert_eq!(identity.agent, "main");
                assert_eq!(identity.machine.as_deref(), Some("box-sender"));
                assert_eq!(
                    identity.fingerprint.as_deref(),
                    Some(client_key.fingerprint().as_str())
                );
            }
            other => panic!("expected peer origin, got {other:?}"),
        }

        listener.close().await;
    }

    #[tokio::test]
    async fn unpinned_or_wrong_static_key_is_refused_on_both_sides() {
        let server_key = Arc::new(InstallKey::generate());
        let trusted_client_key = Arc::new(InstallKey::generate());
        let rogue_client_key = Arc::new(InstallKey::generate());
        let wrong_server_key = Arc::new(InstallKey::generate());

        let mut trust = PeerTrust::new();
        trust.insert_install_key(&trusted_client_key, Some("trusted".into()));

        let mailbox = Mailbox::new();
        let listener = NetworkListener::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            "session-receiver".into(),
            "receiver".into(),
            "/srv/receiver".into(),
            None,
            server_key.clone(),
            Arc::new(Mutex::new(trust)),
            mailbox.clone(),
            None,
        )
        .await
        .unwrap();

        // 1. Responder refuses an unpinned initiator static key.
        let rogue_transport = NetworkTransport::new(
            rogue_client_key,
            "session-rogue".into(),
            "rogue".into(),
            "/tmp".into(),
            None,
        );
        let real_peer = RemotePeer {
            addr: listener.local_addr(),
            noise_public_key: listener.noise_public_key(),
            machine: None,
        };
        let err = rogue_transport
            .send_text(&real_peer, "session-receiver", "sneaky".into(), None)
            .await
            .unwrap_err();
        assert!(
            matches!(
                err.kind(),
                io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::BrokenPipe
                    | io::ErrorKind::PermissionDenied
            ),
            "unexpected error kind for unpinned initiator: {err:?}"
        );
        assert!(mailbox.is_empty());

        // 2. Initiator pinning the wrong responder static key fails the handshake.
        let trusted_transport = NetworkTransport::new(
            trusted_client_key,
            "session-trusted".into(),
            "trusted".into(),
            "/tmp".into(),
            None,
        );
        let wrong_pin = RemotePeer {
            addr: listener.local_addr(),
            noise_public_key: wrong_server_key.noise_keypair().public,
            machine: None,
        };
        let err = trusted_transport
            .send_text(&wrong_pin, "session-receiver", "hello".into(), None)
            .await
            .unwrap_err();
        assert!(
            matches!(
                err.kind(),
                io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::BrokenPipe
                    | io::ErrorKind::PermissionDenied
            ),
            "unexpected error kind for wrong responder pin: {err:?}"
        );
        assert!(mailbox.is_empty());

        listener.close().await;
    }

    #[tokio::test]
    async fn tampered_or_unauthorized_signed_envelope_returns_unauthorized_without_polluting_dedupe()
     {
        let server_key = Arc::new(InstallKey::generate());
        let client_key = Arc::new(InstallKey::generate());
        let other_key = Arc::new(InstallKey::generate());

        let mut trust = PeerTrust::new();
        trust.insert_install_key(&client_key, Some("box-a".into()));

        let mailbox = Mailbox::new();
        let listener = NetworkListener::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            "session-receiver".into(),
            "receiver".into(),
            "/tmp".into(),
            None,
            server_key,
            Arc::new(Mutex::new(trust)),
            mailbox.clone(),
            None,
        )
        .await
        .unwrap();

        let transport = NetworkTransport::new(
            client_key.clone(),
            "session-sender".into(),
            "sender".into(),
            "/tmp".into(),
            Some("box-a".into()),
        );
        let peer = RemotePeer {
            addr: listener.local_addr(),
            noise_public_key: listener.noise_public_key(),
            machine: None,
        };

        let session_key = SessionKey::generate(
            &client_key,
            "session-sender",
            Some("box-a".into()),
            unix_now_secs(),
            DEFAULT_SESSION_CERT_TTL_SECS,
        );
        let valid = session_key
            .sign_envelope_with_id(
                "req-tamper-1",
                "session-receiver",
                "main",
                DEFAULT_CONTENT_TYPE,
                "legitimate body",
            )
            .unwrap();

        // Tamper the body while keeping the same `request_id`.
        let mut tampered = valid.clone();
        tampered.body = "evil body".into();
        let status = transport
            .send_envelope(&peer, tampered, None)
            .await
            .unwrap();
        assert_eq!(status, SendStatus::Unauthorized);
        assert!(mailbox.is_empty());

        // Envelope signed by a different install key over the valid Noise session is also refused.
        let other_session = SessionKey::generate(
            &other_key,
            "session-sender",
            None,
            unix_now_secs(),
            DEFAULT_SESSION_CERT_TTL_SECS,
        );
        let wrong_signer = other_session
            .sign_envelope_with_id(
                "req-tamper-1",
                "session-receiver",
                "main",
                DEFAULT_CONTENT_TYPE,
                "wrong install key",
            )
            .unwrap();
        let status = transport
            .send_envelope(&peer, wrong_signer, None)
            .await
            .unwrap();
        assert_eq!(status, SendStatus::Unauthorized);
        assert!(mailbox.is_empty());

        // Because the rejected attempts did not pollute `RequestDedupe`, the genuine
        // envelope with the same `request_id` is accepted and queued.
        let status = transport.send_envelope(&peer, valid, None).await.unwrap();
        assert_eq!(status, SendStatus::Accepted);
        let delivered = mailbox.try_recv().expect("genuine envelope queued");
        assert_eq!(delivered.body.sent, "legitimate body");

        listener.close().await;
    }

    #[tokio::test]
    async fn duplicate_request_id_over_noise_ik_delivers_once() {
        let server_key = Arc::new(InstallKey::generate());
        let client_key = Arc::new(InstallKey::generate());
        let mut trust = PeerTrust::new();
        trust.insert_install_key(&client_key, None);

        let mailbox = Mailbox::new();
        let listener = NetworkListener::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            "session-receiver".into(),
            "receiver".into(),
            "/tmp".into(),
            None,
            server_key,
            Arc::new(Mutex::new(trust)),
            mailbox.clone(),
            None,
        )
        .await
        .unwrap();

        let transport = NetworkTransport::new(
            client_key.clone(),
            "session-sender".into(),
            "sender".into(),
            "/tmp".into(),
            None,
        );
        let peer = RemotePeer {
            addr: listener.local_addr(),
            noise_public_key: listener.noise_public_key(),
            machine: None,
        };

        let session_key = SessionKey::generate(
            &client_key,
            "session-sender",
            None,
            unix_now_secs(),
            DEFAULT_SESSION_CERT_TTL_SECS,
        );
        let envelope = session_key
            .sign_envelope_with_id(
                "req-dedupe-42",
                "session-receiver",
                "main",
                DEFAULT_CONTENT_TYPE,
                "deliver once",
            )
            .unwrap();

        assert_eq!(
            transport
                .send_envelope(&peer, envelope.clone(), None)
                .await
                .unwrap(),
            SendStatus::Accepted
        );
        assert_eq!(
            transport
                .send_envelope(&peer, envelope, None)
                .await
                .unwrap(),
            SendStatus::Accepted
        );

        assert_eq!(mailbox.len(), 1);
        assert_eq!(mailbox.try_recv().unwrap().body.sent, "deliver once");
        assert!(mailbox.try_recv().is_none());

        listener.close().await;
    }

    #[test]
    fn loopback_token_store_enforces_single_use_ttl_and_port_ip_binding() {
        let start = Instant::now();
        let store = LoopbackTokenStore::new(2, Duration::from_secs(10));
        let lo = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let other_ip = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2));

        let tok = store.issue_at(4000, lo, start);
        // Wrong port and wrong client IP are refused without consuming the token.
        assert!(!store.verify_and_consume_at(&tok, 4001, lo, start + Duration::from_secs(1)));
        assert!(!store.verify_and_consume_at(&tok, 4000, other_ip, start + Duration::from_secs(1)));
        // Exact match succeeds once.
        assert!(store.verify_and_consume_at(&tok, 4000, lo, start + Duration::from_secs(2)));
        // Replay is immediately refused.
        assert!(!store.verify_and_consume_at(&tok, 4000, lo, start + Duration::from_secs(2)));

        // Expired token is refused.
        let expiring = store.issue_at(4000, lo, start);
        assert!(!store.verify_and_consume_at(&expiring, 4000, lo, start + Duration::from_secs(10)));

        // Capacity bound evicts the oldest token.
        let t1 = store.issue_at(4000, lo, start);
        let t2 = store.issue_at(4000, lo, start + Duration::from_secs(1));
        let t3 = store.issue_at(4000, lo, start + Duration::from_secs(2));
        assert_eq!(store.len(), 2);
        assert!(!store.verify_and_consume_at(&t1, 4000, lo, start + Duration::from_secs(3)));
        assert!(store.verify_and_consume_at(&t2, 4000, lo, start + Duration::from_secs(3)));
        assert!(store.verify_and_consume_at(&t3, 4000, lo, start + Duration::from_secs(3)));

        // Rapid issue+consume within TTL must not grow `order` unboundedly.
        for _ in 0..32 {
            let rapid = store.issue_at(4000, lo, start + Duration::from_secs(4));
            assert!(store.verify_and_consume_at(&rapid, 4000, lo, start + Duration::from_secs(4)));
        }
        assert!(store.inner.lock().unwrap().order.len() <= 4);
    }

    #[tokio::test]
    async fn loopback_token_handshake_authenticates_tcp_and_never_appears_in_session_descriptor() {
        let root = temp_root();
        let install_key = Arc::new(InstallKey::generate());
        let receiver_mailbox = Mailbox::new();
        let sender_mailbox = Mailbox::new();

        let receiver_ipc = Messaging::start_with_install_key(
            UserDirectory::open_in(root.path()).unwrap(),
            "session-receiver".into(),
            "receiver".into(),
            "/tmp/receiver".into(),
            receiver_mailbox.clone(),
            install_key.clone(),
        )
        .await
        .unwrap();
        let sender_ipc = Messaging::start_with_install_key(
            UserDirectory::open_in(root.path()).unwrap(),
            "session-sender".into(),
            "sender".into(),
            "/tmp/sender".into(),
            sender_mailbox,
            install_key.clone(),
        )
        .await
        .unwrap();

        let loopback_listener = NetworkListener::bind_loopback(
            "session-receiver".into(),
            "receiver".into(),
            "/tmp/receiver".into(),
            install_key.clone(),
            receiver_mailbox.clone(),
        )
        .await
        .unwrap();
        receiver_ipc.attach_loopback_listener(
            loopback_listener.local_addr().port(),
            loopback_listener.loopback_tokens().unwrap(),
        );

        let target_desc = receiver_ipc.descriptor();
        let grant = sender_ipc
            .request_loopback_token(&target_desc)
            .await
            .unwrap()
            .expect("loopback token grant from local_ipc");
        assert_eq!(grant.port, loopback_listener.local_addr().port());

        // Token must never appear in SessionDescriptor (or its serialized form) or grant Debug.
        let desc_json = serde_json::to_string(&target_desc).unwrap();
        assert!(!desc_json.contains(&grant.token));
        let discovered = sender_ipc.discover().await.unwrap();
        let discovered_json = serde_json::to_string(&discovered).unwrap();
        assert!(!discovered_json.contains(&grant.token));
        assert!(!format!("{grant:?}").contains(&grant.token));

        let transport = NetworkTransport::new(
            install_key.clone(),
            "session-sender".into(),
            "sender".into(),
            "/tmp/sender".into(),
            None,
        );
        let loopback_peer = RemotePeer {
            addr: loopback_listener.local_addr(),
            noise_public_key: loopback_listener.noise_public_key(),
            machine: None,
        };

        // Missing token is refused.
        assert_eq!(
            transport
                .send_text(&loopback_peer, "session-receiver", "no token".into(), None)
                .await
                .unwrap(),
            SendStatus::Unauthorized
        );
        assert!(receiver_mailbox.is_empty());

        // Wrong-port token is refused.
        let wrong_port_tok = loopback_listener.loopback_tokens().unwrap().issue(
            loopback_listener.local_addr().port().wrapping_add(1),
            IpAddr::V4(Ipv4Addr::LOCALHOST),
        );
        assert_eq!(
            transport
                .send_text(
                    &loopback_peer,
                    "session-receiver",
                    "wrong port".into(),
                    Some(wrong_port_tok),
                )
                .await
                .unwrap(),
            SendStatus::Unauthorized
        );
        assert!(receiver_mailbox.is_empty());

        // Valid token succeeds once.
        assert_eq!(
            transport
                .send_text(
                    &loopback_peer,
                    "session-receiver",
                    "authenticated loopback".into(),
                    Some(grant.token.clone()),
                )
                .await
                .unwrap(),
            SendStatus::Accepted
        );
        assert_eq!(
            receiver_mailbox.try_recv().unwrap().body.sent,
            "authenticated loopback"
        );

        // Replaying the same token is immediately refused.
        assert_eq!(
            transport
                .send_text(
                    &loopback_peer,
                    "session-receiver",
                    "replayed token".into(),
                    Some(grant.token),
                )
                .await
                .unwrap(),
            SendStatus::Unauthorized
        );
        assert!(receiver_mailbox.is_empty());

        loopback_listener.close().await;
        sender_ipc.close().await;
        receiver_ipc.close().await;
    }

    #[tokio::test]
    async fn oversize_frame_is_rejected_before_sending_and_on_receive() {
        let server_key = Arc::new(InstallKey::generate());
        let client_key = Arc::new(InstallKey::generate());
        let server_kp = server_key.noise_keypair();
        let client_kp = client_key.noise_keypair();

        let mut trust = PeerTrust::new();
        trust.insert_install_key(&client_key, None);
        let trust = Arc::new(Mutex::new(trust));

        let tcp_listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let addr = tcp_listener.local_addr().unwrap();

        // Establish a raw NoiseStream pair to test frame bounds directly.
        let server_kp_clone = server_kp.clone();
        let trust_clone = trust.clone();
        let accept_task = tokio::spawn(async move {
            let (stream, _) = tcp_listener.accept().await.unwrap();
            NoiseStream::handshake_responder(stream, &server_kp_clone, &trust_clone, DEADLINE)
                .await
                .unwrap()
        });

        let client_tcp = TcpStream::connect(addr).await.unwrap();
        let mut client_noise =
            NoiseStream::handshake_initiator(client_tcp, &client_kp, &server_kp.public, DEADLINE)
                .await
                .unwrap();
        let (mut server_noise, trusted_peer) = accept_task.await.unwrap();
        assert_eq!(trusted_peer.noise_public_key, client_kp.public);

        // 1. Send-side rejection BEFORE touching the socket: `write_frame` returns
        // InvalidInput immediately and the stream remains usable for a subsequent valid frame.
        let oversize = vec![b'a'; NETWORK_FRAME_MAX_BYTES + 1];
        let err = client_noise
            .write_frame(&oversize, DEADLINE)
            .await
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

        client_noise
            .write_frame(b"still clean", DEADLINE)
            .await
            .unwrap();
        assert_eq!(
            server_noise.read_frame(DEADLINE).await.unwrap(),
            b"still clean"
        );

        // 2. Receive-side rejection: craft an encrypted first chunk declaring
        // `total_len = NETWORK_FRAME_MAX_BYTES + 1` and verify `read_frame` refuses it.
        let bad_header = ((NETWORK_FRAME_MAX_BYTES + 1) as u32).to_be_bytes();
        let mut cipher_buf = vec![0u8; NOISE_MESSAGE_MAX_BYTES];
        let n = client_noise
            .transport
            .write_message(&bad_header, &mut cipher_buf)
            .unwrap();
        write_raw_frame(
            &mut client_noise.stream,
            &cipher_buf[..n],
            NOISE_MESSAGE_MAX_BYTES,
            DEADLINE,
        )
        .await
        .unwrap();

        let err = server_noise.read_frame(DEADLINE).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn network_transport_implements_seam_transport_and_delivers_to_mailbox() {
        let server_key = Arc::new(InstallKey::generate());
        let client_key = Arc::new(InstallKey::generate());
        let mut trust = PeerTrust::new();
        trust.insert_install_key(&client_key, Some("remote-box".into()));

        let mailbox = Mailbox::new();
        let listener = NetworkListener::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            "remote-session".into(),
            "remote".into(),
            "/srv/remote".into(),
            Some("target-box".into()),
            server_key,
            Arc::new(Mutex::new(trust)),
            mailbox.clone(),
            None,
        )
        .await
        .unwrap();

        let transport = NetworkTransport::new(
            client_key.clone(),
            "local-session".into(),
            "local".into(),
            "/srv/local".into(),
            Some("remote-box".into()),
        );
        transport.register_route(
            "remote-session",
            RemotePeer {
                addr: listener.local_addr(),
                noise_public_key: listener.noise_public_key(),
                machine: Some("target-box".into()),
            },
        );

        // Call through the `crate::seam::Transport` trait.
        async fn deliver_via_seam<T: Transport>(
            transport: &T,
            to: &Address,
            body: &str,
        ) -> io::Result<SendStatus> {
            transport
                .deliver(to, Envelope::user(Steer::plain(body)))
                .await
        }

        // Sub-agent address returns Unavailable without touching the network.
        let task_addr = Address {
            session: "remote-session".into(),
            agent: AgentId::Task(7),
        };
        assert_eq!(
            deliver_via_seam(&transport, &task_addr, "nope")
                .await
                .unwrap(),
            SendStatus::Unavailable
        );

        // Unregistered route returns Unavailable.
        assert_eq!(
            deliver_via_seam(&transport, &Address::main("unknown-session"), "nope")
                .await
                .unwrap(),
            SendStatus::Unavailable
        );

        // Oversize body is rejected before sending.
        let oversize = "z".repeat(MAX_MESSAGE_BYTES + 1);
        let err = deliver_via_seam(&transport, &Address::main("remote-session"), &oversize)
            .await
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

        // Valid main-agent delivery reaches the target Mailbox with verified provenance.
        let status = deliver_via_seam(&transport, &Address::main("remote-session"), "via seam")
            .await
            .unwrap();
        assert_eq!(status, SendStatus::Accepted);

        let delivered = mailbox.try_recv().expect("delivered via seam::Transport");
        assert_eq!(delivered.body.sent, "via seam");
        match delivered.from {
            Origin::Peer(identity) => {
                assert_eq!(identity.session_id, "local-session");
                assert_eq!(identity.machine.as_deref(), Some("remote-box"));
                assert_eq!(
                    identity.fingerprint.as_deref(),
                    Some(client_key.fingerprint().as_str())
                );
            }
            other => panic!("expected peer origin, got {other:?}"),
        }

        listener.close().await;
    }

    #[tokio::test]
    async fn noise_ik_delivers_multi_chunk_binary_attachments_with_integrity_and_dedupe() {
        let root = temp_root();
        let storage = root.path().join("net-attachments");
        let server_key = Arc::new(InstallKey::generate());
        let client_key = Arc::new(InstallKey::generate());
        let mut trust = PeerTrust::new();
        trust.insert_install_key(&client_key, Some("box-sender".into()));

        let mailbox = Mailbox::new();
        let listener = NetworkListener::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            "session-receiver".into(),
            "receiver".into(),
            "/srv/receiver".into(),
            Some("box-receiver".into()),
            server_key,
            Arc::new(Mutex::new(trust)),
            mailbox.clone(),
            None,
        )
        .await
        .unwrap();
        listener.set_attachment_storage_dir(storage.clone());

        let transport = NetworkTransport::new(
            client_key.clone(),
            "session-sender".into(),
            "sender".into(),
            "/srv/sender".into(),
            Some("box-sender".into()),
        );
        let peer = RemotePeer {
            addr: listener.local_addr(),
            noise_public_key: listener.noise_public_key(),
            machine: Some("box-receiver".into()),
        };

        // 100 KiB deterministic binary payload (> 64 KiB, spans 4 chunks).
        let payload: Vec<u8> = (0..(100 * 1024))
            .map(|i| ((i * 53 + 9) & 0xff) as u8)
            .collect();
        let att =
            OutgoingAttachment::from_bytes("artifact.tar.gz", "application/gzip", payload.clone())
                .unwrap();
        assert_eq!(att.chunks().len(), 4);

        let status = transport
            .send_with_attachments(
                &peer,
                "session-receiver",
                "remote binary payload".into(),
                std::slice::from_ref(&att),
            )
            .await
            .unwrap();
        assert_eq!(status, SendStatus::Accepted);

        let delivered = mailbox
            .try_recv()
            .expect("remote attachment message queued");
        assert_eq!(delivered.body.sent, "remote binary payload");
        assert_eq!(delivered.peer_attachments.len(), 1);
        let received = &delivered.peer_attachments[0];
        assert_eq!(received.filename, "artifact.tar.gz");
        assert_eq!(received.media_type, "application/gzip");
        assert_eq!(received.byte_len, payload.len() as u64);
        assert_eq!(received.sha256, att.manifest().sha256);
        assert!(received.path.starts_with(&storage));
        assert_eq!(std::fs::read(&received.path).unwrap(), payload);

        // Dedupe check over TCP + Noise IK: re-sending completed request_id returns Accepted
        // without double-delivering.
        let session_key = SessionKey::generate(
            &client_key,
            "session-sender",
            Some("box-sender".into()),
            unix_now_secs(),
            DEFAULT_SESSION_CERT_TTL_SECS,
        );
        let small = OutgoingAttachment::from_bytes(
            "small.bin",
            "application/octet-stream",
            b"xyz".to_vec(),
        )
        .unwrap();
        let env = session_key
            .sign_envelope_with_attachments(
                "reqdedupenet1",
                "session-receiver",
                "main",
                DEFAULT_CONTENT_TYPE,
                "dedupe remote",
                vec![small.manifest().clone()],
            )
            .unwrap();
        let chunk = session_key
            .sign_attachment_chunk(
                "reqdedupenet1",
                &small.manifest().attachment_id,
                0,
                &small.chunks()[0],
            )
            .unwrap();

        assert_eq!(
            transport
                .send_envelope(&peer, env.clone(), None)
                .await
                .unwrap(),
            SendStatus::AwaitingAttachments
        );
        assert_eq!(
            transport
                .send_attachment_chunk(&peer, chunk, None)
                .await
                .unwrap(),
            SendStatus::Accepted
        );
        assert!(mailbox.try_recv().is_some());

        // Re-sending the same envelope request_id is deduplicated cleanly.
        assert_eq!(
            transport.send_envelope(&peer, env, None).await.unwrap(),
            SendStatus::Accepted
        );
        assert!(mailbox.is_empty());

        listener.close().await;
    }
}
