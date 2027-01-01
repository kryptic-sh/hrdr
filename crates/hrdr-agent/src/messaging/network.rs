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
//!
//! [`InstallKey`]: crate::messaging::identity::InstallKey
//! [`MAX_MESSAGE_BYTES`]: crate::messaging::protocol::MAX_MESSAGE_BYTES
//! [`DEFAULT_CLOCK_SKEW_SECS`]: crate::messaging::identity::DEFAULT_CLOCK_SKEW_SECS
//! [`RequestDedupe`]: crate::messaging::identity::RequestDedupe
//! [`Mailbox`]: crate::seam::Mailbox

use std::net::SocketAddr;

use hrdr_tools::local_ipc::Harness;
use serde::{
    Deserialize,
    Serialize,
};

use super::attachments::SignedAttachmentChunk;
use super::identity::{
    NOISE_KEY_LENGTH,
    SignedEnvelope,
};
use super::protocol::SendStatus;

mod leader;
mod listener;
mod loopback;
mod noise;
mod transfers;
mod transport;
mod trust;

pub use leader::{
    DEFAULT_LEADER_RETRY_DELAY,
    NetworkLeader,
};
pub use listener::NetworkListener;
pub use loopback::{
    LOOPBACK_TOKEN_CAPACITY,
    LOOPBACK_TOKEN_TTL,
    LoopbackTokenGrant,
    LoopbackTokenStore,
};
pub(crate) use noise::{
    LENGTH_PREFIX_BYTES,
    NoiseBuffer,
    noise_err,
    noise_params,
    read_raw_frame,
    read_raw_frame_inner,
    write_raw_frame,
    write_raw_frame_inner,
};
pub use noise::{
    NETWORK_FRAME_MAX_BYTES,
    NOISE_CHUNK_MAX_BYTES,
    NOISE_MESSAGE_MAX_BYTES,
    NOISE_PATTERN,
};
pub use transport::NetworkTransport;
pub use trust::{
    PeerTrust,
    TrustedPeer,
};

/// Wire version for JSON requests and replies carried inside the Noise stream.
pub const NETWORK_PROTOCOL_VERSION: u32 = 3;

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

#[cfg(test)]
mod tests;
