//! Wire protocol and Noise IK framed transport for `hrdr` ↔ `hrdr hub`.
//!
//! Every `hrdr` session connects outbound to the configured hub over TCP +
//! Noise IK (`Noise_IK_25519_ChaChaPoly_BLAKE2s`), mutually authenticating with
//! deterministic X25519 static keys derived from each side's [`InstallKey`].
//! Application commands flowing from the hub back to the session carry an
//! Ed25519 [`SignedHubCommand`] verified against the hub's pinned
//! [`InstallKey`] fingerprint before entering the session as `Origin::User`.

use std::fmt;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ed25519_dalek::{PUBLIC_KEY_LENGTH, SIGNATURE_LENGTH, Signature, VerifyingKey};
use serde::{Deserialize, Serialize};
use tokio::net::TcpStream;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::time::timeout;

use crate::messaging::identity::{
    InstallKey, NOISE_KEY_LENGTH, NoiseKeypair, fingerprint_from_bytes, unix_now_secs,
};
use crate::messaging::network::{
    LENGTH_PREFIX_BYTES, NOISE_CHUNK_MAX_BYTES, NOISE_MESSAGE_MAX_BYTES, noise_err, noise_params,
    read_raw_frame, read_raw_frame_inner, write_raw_frame, write_raw_frame_inner,
};
use crate::messaging::outbox::is_valid_request_id;

/// Current hub wire protocol version.
pub const HUB_PROTOCOL_VERSION: u32 = 2;

/// Maximum logical JSON frame size (in bytes) carried over a hub Noise link.
pub const HUB_FRAME_MAX_BYTES: usize = 2 * 1024 * 1024;

/// Handshake prologue binding the Noise IK transcript to the hub wire protocol
/// (domain-separated from peer messaging's `hrdr-net-v1`).
const HUB_NOISE_PROLOGUE: &[u8] = b"hrdr-hub-v2";

/// Domain separation prefix for [`SignedHubCommand`] Ed25519 signatures.
const HUB_COMMAND_DOMAIN: &[u8] = b"hrdr-hub-command-v2\0";

/// Live execution state of a connected `hrdr` session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HubRunState {
    #[default]
    Idle,
    Running,
    WaitingAsk,
    Offline,
}

impl HubRunState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Running => "running",
            Self::WaitingAsk => "waiting_ask",
            Self::Offline => "offline",
        }
    }
}

/// Capabilities advertised by a connected `hrdr` session to the hub.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HubCapabilities {
    pub live_stream: bool,
    pub interrupt: bool,
    pub ask: bool,
}

impl Default for HubCapabilities {
    fn default() -> Self {
        Self {
            live_stream: true,
            interrupt: true,
            ask: true,
        }
    }
}

/// Metadata published by a `hrdr` session upon connecting and whenever its
/// active session state changes.
///
/// `session_id` is the node-local session slug; the hub derives the public
/// routing identifier (`hub_session_id`) from it and the node's authenticated
/// Noise fingerprint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HubSessionRegistration {
    pub session_id: String,
    pub session_name: String,
    pub machine: String,
    pub cwd: String,
    pub provider: String,
    pub model: String,
    pub run_state: HubRunState,
    pub capabilities: HubCapabilities,
}

/// Normalized live event streamed from a `hrdr` session to the hub.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum HubEvent {
    TextDelta {
        text: String,
    },
    ReasoningDelta {
        text: String,
    },
    ToolStart {
        id: String,
        name: String,
        args: String,
    },
    ToolOutput {
        id: String,
        chunk: String,
    },
    ToolEnd {
        id: String,
        name: String,
        result: String,
        ok: bool,
    },
    Notice {
        message: String,
    },
    StatusUpdate {
        run_state: HubRunState,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    AskPrompt {
        request_id: String,
        question: String,
        options: Vec<String>,
    },
    TurnStart,
    TurnEnd {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    Usage {
        prompt_tokens: u32,
        completion_tokens: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cost_usd: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_cost_usd: Option<f64>,
    },
}

/// Sequenced envelope wrapping a [`HubEvent`] emitted by a session.
///
/// `session_id` is the node-local session slug; the receiving hub resolves the
/// owning session from its authenticated connection and the local slug.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HubEventEnvelope {
    pub seq: u64,
    pub ts: u64,
    pub session_id: String,
    pub event: HubEvent,
}

/// Authenticated user control command sent from the hub to a `hrdr` session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum HubCommand {
    Prompt {
        text: String,
    },
    Steer {
        text: String,
    },
    Cancel,
    AskReply {
        request_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        option: Option<usize>,
        #[serde(default)]
        chat_about_it: bool,
    },
}

/// Reason a [`SignedHubCommand`] failed cryptographic or freshness verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HubCommandError {
    UnsupportedVersion(u32),
    InvalidRequestId,
    EmptySessionId,
    ClockSkew { ts: u64, now: u64, max_skew: u64 },
    InvalidPublicKey(String),
    FingerprintMismatch { expected: String, actual: String },
    InvalidSignature(String),
    SignatureVerificationFailed,
}

impl fmt::Display for HubCommandError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedVersion(v) => {
                write!(
                    f,
                    "unsupported hub command version {v} (expected {HUB_PROTOCOL_VERSION})"
                )
            }
            Self::InvalidRequestId => write!(f, "invalid or empty request_id"),
            Self::EmptySessionId => write!(f, "empty session_id"),
            Self::ClockSkew { ts, now, max_skew } => {
                write!(
                    f,
                    "hub command timestamp {ts} outside allowed clock skew ({max_skew}s from {now})"
                )
            }
            Self::InvalidPublicKey(msg) => write!(f, "invalid hub_public_key: {msg}"),
            Self::FingerprintMismatch { expected, actual } => {
                write!(
                    f,
                    "hub fingerprint mismatch: expected {expected}, got {actual}"
                )
            }
            Self::InvalidSignature(msg) => write!(f, "invalid signature encoding: {msg}"),
            Self::SignatureVerificationFailed => {
                write!(f, "hub command Ed25519 signature verification failed")
            }
        }
    }
}

impl std::error::Error for HubCommandError {}

/// Ed25519-signed control command sent from the hub to a `hrdr` session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignedHubCommand {
    pub version: u32,
    pub request_id: String,
    pub ts: u64,
    pub session_id: String,
    pub command: HubCommand,
    pub hub_public_key: String,
    pub signature: String,
}

impl SignedHubCommand {
    /// Construct and sign a [`SignedHubCommand`] with `hub_key`.
    pub fn new_signed(
        hub_key: &InstallKey,
        request_id: impl Into<String>,
        ts: u64,
        session_id: impl Into<String>,
        command: HubCommand,
    ) -> Self {
        let mut cmd = Self {
            version: HUB_PROTOCOL_VERSION,
            request_id: request_id.into(),
            ts,
            session_id: session_id.into(),
            command,
            hub_public_key: String::new(),
            signature: String::new(),
        };
        cmd.sign(hub_key);
        cmd
    }

    /// Populate `version`, `hub_public_key`, and `signature` using `hub_key`.
    pub fn sign(&mut self, hub_key: &InstallKey) {
        self.version = HUB_PROTOCOL_VERSION;
        self.hub_public_key = hub_key.public_key_b64();
        let bytes = hub_command_signing_bytes(self);
        let sig = hub_key.sign_bytes(&bytes);
        self.signature = STANDARD.encode(sig);
    }

    /// Verify version, timestamp freshness, pinned hub fingerprint, and Ed25519
    /// signature against `expected_hub_fingerprint` using current wall-clock time.
    pub fn verify(
        &self,
        expected_hub_fingerprint: &str,
        max_skew_secs: u64,
    ) -> Result<(), HubCommandError> {
        self.verify_at(expected_hub_fingerprint, unix_now_secs(), max_skew_secs)
    }

    /// Deterministic variant of [`Self::verify`] accepting an explicit `now_secs`.
    pub fn verify_at(
        &self,
        expected_hub_fingerprint: &str,
        now_secs: u64,
        max_skew_secs: u64,
    ) -> Result<(), HubCommandError> {
        if self.version != HUB_PROTOCOL_VERSION {
            return Err(HubCommandError::UnsupportedVersion(self.version));
        }
        if !is_valid_request_id(&self.request_id) {
            return Err(HubCommandError::InvalidRequestId);
        }
        if self.session_id.trim().is_empty() {
            return Err(HubCommandError::EmptySessionId);
        }
        if self.ts.abs_diff(now_secs) > max_skew_secs {
            return Err(HubCommandError::ClockSkew {
                ts: self.ts,
                now: now_secs,
                max_skew: max_skew_secs,
            });
        }
        let pk_raw = STANDARD
            .decode(&self.hub_public_key)
            .map_err(|e| HubCommandError::InvalidPublicKey(e.to_string()))?;
        let pk_bytes: [u8; PUBLIC_KEY_LENGTH] = pk_raw.try_into().map_err(|_| {
            HubCommandError::InvalidPublicKey("must decode to 32 bytes".to_string())
        })?;
        let verifying_key = VerifyingKey::from_bytes(&pk_bytes)
            .map_err(|e| HubCommandError::InvalidPublicKey(e.to_string()))?;

        let actual_fp = fingerprint_from_bytes(&pk_bytes);
        if actual_fp != expected_hub_fingerprint {
            return Err(HubCommandError::FingerprintMismatch {
                expected: expected_hub_fingerprint.to_string(),
                actual: actual_fp,
            });
        }

        let sig_raw = STANDARD
            .decode(&self.signature)
            .map_err(|e| HubCommandError::InvalidSignature(e.to_string()))?;
        let sig_bytes: [u8; SIGNATURE_LENGTH] = sig_raw.try_into().map_err(|_| {
            HubCommandError::InvalidSignature("must decode to 64 bytes".to_string())
        })?;
        let signature = Signature::from_bytes(&sig_bytes);

        let signing_bytes = hub_command_signing_bytes(self);
        verifying_key
            .verify_strict(&signing_bytes, &signature)
            .map_err(|_| HubCommandError::SignatureVerificationFailed)
    }
}

fn push_len_prefixed(out: &mut Vec<u8>, bytes: &[u8]) {
    let len = u32::try_from(bytes.len()).expect("signing field fits in u32");
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(bytes);
}

fn hub_command_signing_bytes(cmd: &SignedHubCommand) -> Vec<u8> {
    hub_command_signing_bytes_for_domain(cmd, HUB_COMMAND_DOMAIN)
}

fn hub_command_signing_bytes_for_domain(cmd: &SignedHubCommand, domain: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(256);
    out.extend_from_slice(domain);
    out.extend_from_slice(&cmd.version.to_be_bytes());
    push_len_prefixed(&mut out, cmd.request_id.as_bytes());
    out.extend_from_slice(&cmd.ts.to_be_bytes());
    push_len_prefixed(&mut out, cmd.session_id.as_bytes());
    push_len_prefixed(&mut out, cmd.hub_public_key.as_bytes());
    match &cmd.command {
        HubCommand::Prompt { text } => {
            out.push(1);
            push_len_prefixed(&mut out, text.as_bytes());
        }
        HubCommand::Steer { text } => {
            out.push(2);
            push_len_prefixed(&mut out, text.as_bytes());
        }
        HubCommand::Cancel => {
            out.push(3);
        }
        HubCommand::AskReply {
            request_id,
            option,
            chat_about_it,
        } => {
            out.push(4);
            push_len_prefixed(&mut out, request_id.as_bytes());
            match option {
                Some(idx) => {
                    out.push(1);
                    out.extend_from_slice(&(*idx as u64).to_be_bytes());
                }
                None => out.push(0),
            }
            out.push(u8::from(*chat_about_it));
        }
    }
    out
}

/// Top-level JSON frame exchanged over an encrypted hub Noise IK connection.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum HubFrame {
    Register(HubSessionRegistration),
    Heartbeat {
        session_id: String,
        run_state: HubRunState,
        ts: u64,
    },
    Event(HubEventEnvelope),
    Command(SignedHubCommand),
    CommandAck {
        request_id: String,
        ok: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
}

/// Encrypted read half of a Noise IK hub connection.
pub struct HubNoiseReader {
    reader: OwnedReadHalf,
    transport: Arc<snow::StatelessTransportState>,
    nonce: u64,
}

/// Encrypted write half of a Noise IK hub connection.
pub struct HubNoiseWriter {
    writer: OwnedWriteHalf,
    transport: Arc<snow::StatelessTransportState>,
    nonce: u64,
}

/// Full-duplex Noise IK stream for `hrdr` ↔ `hrdr hub` connections.
///
/// Backed by [`snow::StatelessTransportState`] + split TCP halves so callers
/// can either read/write sequentially on [`HubNoiseStream`] or call
/// [`Self::into_split`] to run independent reader and writer tasks without
/// risking mid-frame cancellation corruption.
pub struct HubNoiseStream {
    reader: HubNoiseReader,
    writer: HubNoiseWriter,
}

impl HubNoiseStream {
    fn from_handshake(stream: TcpStream, handshake: snow::HandshakeState) -> io::Result<Self> {
        let transport = Arc::new(
            handshake
                .into_stateless_transport_mode()
                .map_err(noise_err)?,
        );
        let (read_half, write_half) = stream.into_split();
        Ok(Self {
            reader: HubNoiseReader {
                reader: read_half,
                transport: Arc::clone(&transport),
                nonce: 0,
            },
            writer: HubNoiseWriter {
                writer: write_half,
                transport,
                nonce: 0,
            },
        })
    }

    /// Split into independent read and write halves for concurrent full-duplex I/O.
    pub fn into_split(self) -> (HubNoiseReader, HubNoiseWriter) {
        (self.reader, self.writer)
    }

    /// Encrypt and write one [`HubFrame`] within `deadline`.
    pub async fn write_frame(&mut self, frame: &HubFrame, deadline: Duration) -> io::Result<()> {
        write_hub_frame(&mut self.writer, frame, deadline).await
    }

    /// Read and decrypt one [`HubFrame`] within `deadline`.
    pub async fn read_frame(&mut self, deadline: Duration) -> io::Result<HubFrame> {
        read_hub_frame(&mut self.reader, deadline).await
    }
}

impl HubNoiseWriter {
    /// Encrypt and send one logical byte frame, chunked across Noise transport
    /// messages, enforcing [`HUB_FRAME_MAX_BYTES`] before touching the socket.
    pub async fn write_bytes(&mut self, payload: &[u8], deadline: Duration) -> io::Result<()> {
        if payload.len() > HUB_FRAME_MAX_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "hub frame exceeds byte limit",
            ));
        }
        let total_len = u32::try_from(payload.len()).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "hub frame length overflow")
        })?;

        timeout(deadline, async {
            let mut cipher_buf = vec![0u8; NOISE_MESSAGE_MAX_BYTES];
            let first_payload_len = payload
                .len()
                .min(NOISE_CHUNK_MAX_BYTES - LENGTH_PREFIX_BYTES);
            let mut first_plain = Vec::with_capacity(LENGTH_PREFIX_BYTES + first_payload_len);
            first_plain.extend_from_slice(&total_len.to_be_bytes());
            first_plain.extend_from_slice(&payload[..first_payload_len]);

            let next_nonce = self
                .nonce
                .checked_add(1)
                .ok_or_else(|| io::Error::other("hub noise send nonce exhausted"))?;
            let n = self
                .transport
                .write_message(self.nonce, &first_plain, &mut cipher_buf)
                .map_err(noise_err)?;
            self.nonce = next_nonce;
            write_raw_frame_inner(&mut self.writer, &cipher_buf[..n], NOISE_MESSAGE_MAX_BYTES)
                .await?;

            let mut offset = first_payload_len;
            while offset < payload.len() {
                let end = (offset + NOISE_CHUNK_MAX_BYTES).min(payload.len());
                let next_nonce = self
                    .nonce
                    .checked_add(1)
                    .ok_or_else(|| io::Error::other("hub noise send nonce exhausted"))?;
                let n = self
                    .transport
                    .write_message(self.nonce, &payload[offset..end], &mut cipher_buf)
                    .map_err(noise_err)?;
                self.nonce = next_nonce;
                write_raw_frame_inner(&mut self.writer, &cipher_buf[..n], NOISE_MESSAGE_MAX_BYTES)
                    .await?;
                offset = end;
            }
            Ok(())
        })
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "timed out writing hub frame"))?
    }
}

impl HubNoiseReader {
    /// Receive and decrypt one logical byte frame, enforcing [`HUB_FRAME_MAX_BYTES`]
    /// before allocating the reassembly buffer.
    pub async fn read_bytes(&mut self, deadline: Option<Duration>) -> io::Result<Vec<u8>> {
        let fut = async {
            let mut plain_buf = vec![0u8; NOISE_MESSAGE_MAX_BYTES];
            let first_raw = read_raw_frame_inner(&mut self.reader, NOISE_MESSAGE_MAX_BYTES).await?;
            let next_nonce = self
                .nonce
                .checked_add(1)
                .ok_or_else(|| io::Error::other("hub noise recv nonce exhausted"))?;
            let first_len = self
                .transport
                .read_message(self.nonce, &first_raw, &mut plain_buf)
                .map_err(noise_err)?;
            self.nonce = next_nonce;
            if first_len < LENGTH_PREFIX_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "truncated hub frame header",
                ));
            }
            let total_len = u32::from_be_bytes(
                plain_buf[..LENGTH_PREFIX_BYTES]
                    .try_into()
                    .expect("slice length matches 4-byte prefix"),
            ) as usize;
            if total_len > HUB_FRAME_MAX_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "hub frame exceeds byte limit",
                ));
            }
            let first_data = &plain_buf[LENGTH_PREFIX_BYTES..first_len];
            if first_data.len() > total_len {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "hub frame chunk exceeds declared length",
                ));
            }

            let mut out = Vec::with_capacity(total_len);
            out.extend_from_slice(first_data);
            while out.len() < total_len {
                let raw = read_raw_frame_inner(&mut self.reader, NOISE_MESSAGE_MAX_BYTES).await?;
                let next_nonce = self
                    .nonce
                    .checked_add(1)
                    .ok_or_else(|| io::Error::other("hub noise recv nonce exhausted"))?;
                let n = self
                    .transport
                    .read_message(self.nonce, &raw, &mut plain_buf)
                    .map_err(noise_err)?;
                self.nonce = next_nonce;
                if n == 0 || out.len() + n > total_len {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "malformed hub frame continuation chunk",
                    ));
                }
                out.extend_from_slice(&plain_buf[..n]);
            }
            Ok(out)
        };

        match deadline {
            Some(d) => timeout(d, fut).await.map_err(|_| {
                io::Error::new(io::ErrorKind::TimedOut, "timed out reading hub frame")
            })?,
            None => fut.await,
        }
    }
}

/// Perform the initiator (session) side of a Noise IK handshake to the hub,
/// pinning the hub's 32-byte X25519 static public key.
pub async fn noise_connect_to_hub(
    mut stream: TcpStream,
    local_keypair: &NoiseKeypair,
    hub_noise_public_key: &[u8; NOISE_KEY_LENGTH],
    deadline: Duration,
) -> io::Result<HubNoiseStream> {
    let mut handshake = snow::Builder::new(noise_params())
        .local_private_key(&local_keypair.private)
        .map_err(noise_err)?
        .remote_public_key(hub_noise_public_key)
        .map_err(noise_err)?
        .prologue(HUB_NOISE_PROLOGUE)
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

    HubNoiseStream::from_handshake(stream, handshake)
}

/// Perform the responder (hub) side of a Noise IK handshake with a connecting
/// `hrdr` node, refusing any node for which `is_allowed` returns `false`.
pub async fn noise_accept_node(
    mut stream: TcpStream,
    hub_keypair: &NoiseKeypair,
    is_allowed: impl FnOnce(&[u8; NOISE_KEY_LENGTH]) -> bool,
    deadline: Duration,
) -> io::Result<(HubNoiseStream, [u8; NOISE_KEY_LENGTH])> {
    let mut handshake = snow::Builder::new(noise_params())
        .local_private_key(&hub_keypair.private)
        .map_err(noise_err)?
        .prologue(HUB_NOISE_PROLOGUE)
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
    if !is_allowed(&remote_static) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unpinned remote node Noise static key",
        ));
    }

    let n = handshake.write_message(&[], &mut buf).map_err(noise_err)?;
    write_raw_frame(&mut stream, &buf[..n], NOISE_MESSAGE_MAX_BYTES, deadline).await?;

    let noise_stream = HubNoiseStream::from_handshake(stream, handshake)?;
    Ok((noise_stream, remote_static))
}

/// Serialize, encrypt, and send a [`HubFrame`] over `writer`.
pub async fn write_hub_frame(
    writer: &mut HubNoiseWriter,
    frame: &HubFrame,
    deadline: Duration,
) -> io::Result<()> {
    let bytes =
        serde_json::to_vec(frame).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    writer.write_bytes(&bytes, deadline).await
}

/// Receive, decrypt, and deserialize a [`HubFrame`] from `reader`.
pub async fn read_hub_frame(
    reader: &mut HubNoiseReader,
    deadline: Duration,
) -> io::Result<HubFrame> {
    let bytes = reader.read_bytes(Some(deadline)).await?;
    serde_json::from_slice(&bytes).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

/// Receive, decrypt, and deserialize a [`HubFrame`] from `reader` without an
/// idle read timeout (for persistent streaming connections).
pub(crate) async fn read_hub_frame_unbounded(reader: &mut HubNoiseReader) -> io::Result<HubFrame> {
    let bytes = reader.read_bytes(None).await?;
    serde_json::from_slice(&bytes).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::messaging::identity::DEFAULT_CLOCK_SKEW_SECS;

    #[test]
    fn signed_hub_command_verifies_valid_signature_and_rejects_wrong_fingerprint_or_tampering() {
        let hub_key = InstallKey::generate();
        let other_key = InstallKey::generate();
        let now = 1_700_000_000u64;

        let cmd = SignedHubCommand::new_signed(
            &hub_key,
            "0123456789abcdef0123456789abcdef",
            now,
            "sess-1",
            HubCommand::Prompt {
                text: "run tests".to_string(),
            },
        );

        // Valid signature + matching fingerprint passes.
        cmd.verify_at(&hub_key.fingerprint(), now, DEFAULT_CLOCK_SKEW_SECS)
            .expect("valid signed hub command should verify");

        // Wrong expected fingerprint is refused.
        let err = cmd
            .verify_at(&other_key.fingerprint(), now, DEFAULT_CLOCK_SKEW_SECS)
            .unwrap_err();
        assert!(
            matches!(err, HubCommandError::FingerprintMismatch { .. }),
            "expected FingerprintMismatch, got {err:?}"
        );

        // Tampered command payload is refused.
        let mut tampered_payload = cmd.clone();
        tampered_payload.command = HubCommand::Prompt {
            text: "rm -rf /".to_string(),
        };
        assert_eq!(
            tampered_payload
                .verify_at(&hub_key.fingerprint(), now, DEFAULT_CLOCK_SKEW_SECS)
                .unwrap_err(),
            HubCommandError::SignatureVerificationFailed
        );

        // Tampered session_id is refused.
        let mut tampered_session = cmd.clone();
        tampered_session.session_id = "sess-2".to_string();
        assert_eq!(
            tampered_session
                .verify_at(&hub_key.fingerprint(), now, DEFAULT_CLOCK_SKEW_SECS)
                .unwrap_err(),
            HubCommandError::SignatureVerificationFailed
        );

        // Stale timestamp outside clock skew is refused.
        assert!(matches!(
            cmd.verify_at(
                &hub_key.fingerprint(),
                now + DEFAULT_CLOCK_SKEW_SECS + 1,
                DEFAULT_CLOCK_SKEW_SECS
            ),
            Err(HubCommandError::ClockSkew { .. })
        ));
    }

    #[test]
    fn protocol_v2_rejects_version_one_and_v1_signing_domain() {
        let hub_key = InstallKey::generate();
        let now = 1_700_000_000u64;
        let cmd = SignedHubCommand::new_signed(
            &hub_key,
            "0123456789abcdef0123456789abcdef",
            now,
            "sess-v2",
            HubCommand::Cancel,
        );
        cmd.verify_at(&hub_key.fingerprint(), now, DEFAULT_CLOCK_SKEW_SECS)
            .expect("current v2 command verifies");

        let mut old_version = cmd.clone();
        old_version.version = 1;
        assert_eq!(
            old_version
                .verify_at(&hub_key.fingerprint(), now, DEFAULT_CLOCK_SKEW_SECS)
                .unwrap_err(),
            HubCommandError::UnsupportedVersion(1)
        );

        let mut v1_domain = cmd.clone();
        let v1_bytes = hub_command_signing_bytes_for_domain(&v1_domain, b"hrdr-hub-command-v1\0");
        assert_ne!(
            hub_command_signing_bytes(&v1_domain),
            v1_bytes,
            "v2 signing bytes must differ from the v1 domain"
        );
        v1_domain.signature = STANDARD.encode(hub_key.sign_bytes(&v1_bytes));
        assert_eq!(
            v1_domain
                .verify_at(&hub_key.fingerprint(), now, DEFAULT_CLOCK_SKEW_SECS)
                .unwrap_err(),
            HubCommandError::SignatureVerificationFailed
        );
    }

    #[tokio::test]
    async fn noise_handshake_with_v1_prologue_is_rejected() {
        use std::time::Duration;

        use tokio::net::TcpListener;

        let hub_key = InstallKey::generate();
        let node_key = InstallKey::generate();
        let hub_noise_pk = hub_key.noise_keypair().public;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            noise_accept_node(
                sock,
                &hub_key.noise_keypair(),
                |_| true,
                Duration::from_secs(2),
            )
            .await
        });

        let mut stream = TcpStream::connect(addr).await.unwrap();
        let mut handshake = snow::Builder::new(noise_params())
            .local_private_key(&node_key.noise_keypair().private)
            .unwrap()
            .remote_public_key(&hub_noise_pk)
            .unwrap()
            .prologue(b"hrdr-hub-v1")
            .unwrap()
            .build_initiator()
            .unwrap();
        let mut buf = vec![0u8; NOISE_MESSAGE_MAX_BYTES];
        let n = handshake.write_message(&[], &mut buf).unwrap();
        write_raw_frame(
            &mut stream,
            &buf[..n],
            NOISE_MESSAGE_MAX_BYTES,
            Duration::from_secs(2),
        )
        .await
        .unwrap();

        let accepted = server.await.unwrap();
        assert!(
            accepted.is_err(),
            "a v1 Noise prologue handshake must be rejected by the v2 hub"
        );
    }
}
