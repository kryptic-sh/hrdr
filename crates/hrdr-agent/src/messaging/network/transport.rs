//! TCP + Noise IK client that signs and sends to pinned peers.

use std::collections::HashMap;
use std::io;
use std::sync::{
    Arc,
    Mutex,
};

use hrdr_tools::local_ipc::Harness;
use tokio::net::TcpStream;
use tokio::time::timeout;

use super::noise::NoiseStream;
use super::{
    NETWORK_FRAME_MAX_BYTES,
    NETWORK_PROTOCOL_VERSION,
    NetworkPayload,
    NetworkReply,
    NetworkRequest,
    NetworkSessionInfo,
    RemotePeer,
};
use crate::messaging::attachments::{
    AttachmentManifest,
    OutgoingAttachment,
    PEER_ATTACHMENT_MAX_BYTES,
    PEER_ATTACHMENTS_MAX_COUNT,
    PEER_ATTACHMENTS_TOTAL_MAX_BYTES,
    SignedAttachmentChunk,
    validate_attachment_manifests,
};
use crate::messaging::identity::{
    ChildKey,
    DEFAULT_CHILD_CERT_TTL_SECS,
    DEFAULT_CONTENT_TYPE,
    DEFAULT_SESSION_CERT_TTL_SECS,
    InstallKey,
    NOISE_KEY_LENGTH,
    NoiseKeypair,
    SessionKey,
    SignedEnvelope,
    generate_request_id,
    unix_now_secs,
};
use crate::messaging::protocol::{
    DEADLINE,
    MAX_MESSAGE_BYTES,
    SendStatus,
};
use crate::seam::{
    Address,
    AgentId,
    Envelope,
    Transport,
};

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
        self.send_with_content_type(
            peer,
            recipient_session_id,
            DEFAULT_CONTENT_TYPE,
            text,
            loopback_token,
        )
        .await
    }

    /// Sign and deliver `body` with an explicit `content_type` to
    /// `recipient_session_id` on `peer` over TCP + Noise IK.
    pub async fn send_with_content_type(
        &self,
        peer: &RemotePeer,
        recipient_session_id: &str,
        content_type: &str,
        body: String,
        loopback_token: Option<String>,
    ) -> io::Result<SendStatus> {
        if body.len() > MAX_MESSAGE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "peer message exceeds byte limit",
            ));
        }
        let request_id = generate_request_id();
        let envelope =
            self.sign_envelope_with_id(&request_id, recipient_session_id, content_type, body)?;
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
        self.send_with_attachments_as(remote, target_session_id, None, "main", text, attachments)
            .await
    }

    /// Send a signed peer message with optional chunked binary attachments over
    /// Noise IK TCP, using explicit `sender_agent` (certified via [`ChildKey`]
    /// when not `"main"`) and `recipient_agent` (`"main"` only; a `task#<id>`
    /// recipient is refused).
    pub async fn send_with_attachments_as(
        &self,
        remote: &RemotePeer,
        target_session_id: &str,
        sender_agent: Option<&str>,
        recipient_agent: &str,
        text: String,
        attachments: &[OutgoingAttachment],
    ) -> io::Result<SendStatus> {
        if attachments.is_empty() {
            let request_id = generate_request_id();
            let envelope = self.sign_envelope_with_id_as(
                &request_id,
                target_session_id,
                sender_agent,
                recipient_agent,
                DEFAULT_CONTENT_TYPE,
                text,
            )?;
            return self.send_envelope(remote, envelope, None).await;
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
        let (child_key, envelope) = {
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
            let child_key = sender_agent.filter(|a| *a != "main").map(|agent_id| {
                ChildKey::generate(&session_key, agent_id, now, DEFAULT_CHILD_CERT_TTL_SECS)
            });
            let envelope = match &child_key {
                Some(child) => child.sign_envelope_with_attachments(
                    request_id.clone(),
                    target_session_id,
                    recipient_agent,
                    DEFAULT_CONTENT_TYPE,
                    text,
                    manifests,
                ),
                None => session_key.sign_envelope_with_attachments(
                    request_id.clone(),
                    target_session_id,
                    recipient_agent,
                    DEFAULT_CONTENT_TYPE,
                    text,
                    manifests,
                ),
            }
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err.to_string()))?;
            (child_key, envelope)
        };

        let status = self.send_envelope(remote, envelope, None).await?;
        if status != SendStatus::AwaitingAttachments {
            return Ok(status);
        }

        let mut last_status = status;
        for att in attachments {
            for (chunk_idx, chunk_bytes) in att.chunks().iter().enumerate() {
                let chunk = {
                    match &child_key {
                        Some(child) => child.sign_attachment_chunk(
                            &request_id,
                            &att.manifest().attachment_id,
                            chunk_idx as u32,
                            chunk_bytes,
                        ),
                        None => {
                            let session_key = self.session_key.lock().unwrap();
                            session_key.sign_attachment_chunk(
                                &request_id,
                                &att.manifest().attachment_id,
                                chunk_idx as u32,
                                chunk_bytes,
                            )
                        }
                    }
                    .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err.to_string()))?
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
        self.sign_envelope_with_id_as(
            request_id,
            recipient_session_id,
            None,
            "main",
            content_type,
            body,
        )
    }

    /// Sign a [`SignedEnvelope`] using an explicit `request_id`,
    /// `sender_agent` (certified via [`ChildKey`] when not `"main"`),
    /// `recipient_agent`, and `content_type`.
    pub fn sign_envelope_with_id_as(
        &self,
        request_id: &str,
        recipient_session_id: &str,
        sender_agent: Option<&str>,
        recipient_agent: &str,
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
        match sender_agent.filter(|a| *a != "main") {
            Some(agent_id) => {
                let child =
                    ChildKey::generate(&session_key, agent_id, now, DEFAULT_CHILD_CERT_TTL_SECS);
                child.sign_envelope_with_id(
                    request_id,
                    recipient_session_id,
                    recipient_agent,
                    content_type,
                    body,
                )
            }
            None => session_key.sign_envelope_with_id(
                request_id,
                recipient_session_id,
                recipient_agent,
                content_type,
                body,
            ),
        }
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
/// [`AgentId::Task`] address is refused without opening a socket (and the
/// receiving side likewise rejects any non-main recipient as Unauthorized).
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
