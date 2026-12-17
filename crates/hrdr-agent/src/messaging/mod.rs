//! Authenticated local session messaging, independent of the agent and frontend.
pub mod adapter;
pub mod attachments;
pub mod discovery;
pub mod identity;
pub mod network;
pub mod outbox;
pub mod peers;
mod protocol;
#[cfg(test)]
mod tests;

use crate::seam::{Address, AgentId, Envelope, Mailbox, Transport};
pub use crate::session::sanitize_session_name;
use crate::{PeerIdentity, PeerMessage};
pub use adapter::{
    CodexForwarderHandle, DEFAULT_CODEX_BIN, McpAdapterContext, PROMPT_BOUNDARY_SPOOL_CAPACITY,
    PromptBoundarySpool, SpoolerHandle, forward_to_codex, resolve_foreign_session_id,
    run_mcp_stdio, spawn_codex_wake_forwarder, spawn_prompt_boundary_spooler,
};
pub use attachments::{
    ATTACHMENT_CHUNK_MAX_BYTES, ATTACHMENT_FILENAME_MAX_BYTES, ATTACHMENT_MEDIA_TYPE_MAX_BYTES,
    ATTACHMENT_TRANSFERS_CAPACITY, AttachmentAssembler, AttachmentError, AttachmentManifest,
    DEFAULT_ATTACHMENT_TRANSFER_TTL, OutgoingAttachment, PEER_ATTACHMENT_MAX_BYTES,
    PEER_ATTACHMENTS_MAX_COUNT, PEER_ATTACHMENTS_TOTAL_MAX_BYTES, SignedAttachmentChunk,
    is_valid_attachment_filename, is_valid_media_type, validate_attachment_manifests,
};
pub use discovery::{
    CandidateList, DEFAULT_PRESENCE_INTERVAL, DEFAULT_PRESENCE_PORT, DEFAULT_PRESENCE_TTL,
    DISCOVERY_CANDIDATE_CAPACITY, DISCOVERY_PROBE_CONCURRENCY, DISCOVERY_PROBE_DEADLINE,
    DiscoveredCandidate, PRESENCE_BEACON_MAX_BYTES, PRESENCE_PROTOCOL_VERSION, PeerDiscovery,
    PeerStatus, PresenceBeacon, PresenceBroadcaster, PresenceHandle, PresenceListener, probe_peers,
};
use hrdr_tools::local_ipc::{Connection, Listener, Registration, SessionDescriptor, UserDirectory};
pub use hrdr_tools::local_ipc::{DeliveryShape, Harness};
pub use identity::{
    CONTENT_TYPE_SESSION_RENAME, ChildCertificate, ChildKey, DEDUPE_CAPACITY, DEDUPE_TTL,
    DEFAULT_CHILD_CERT_TTL_SECS, DEFAULT_CLOCK_SKEW_SECS, DEFAULT_CONTENT_TYPE,
    DEFAULT_SESSION_CERT_TTL_SECS, EnvelopeError, INSTALL_KEY_FILENAME, InstallKey,
    NOISE_KEY_LENGTH, NoiseKeypair, RequestDedupe, SessionCertificate, SessionKey, SignedEnvelope,
    VerifiedSender, fingerprint_from_bytes, is_allowed_envelope_content_type,
    is_valid_text_content_type, verify_attachment_chunk, verify_attachment_chunk_with_skew,
    verify_envelope, verify_envelope_with_skew,
};
use identity::{generate_request_id, unix_now_secs};
pub use network::{
    DEFAULT_LEADER_RETRY_DELAY, LOOPBACK_TOKEN_CAPACITY, LOOPBACK_TOKEN_TTL, LoopbackTokenGrant,
    LoopbackTokenStore, NETWORK_FRAME_MAX_BYTES, NETWORK_PROTOCOL_VERSION, NOISE_CHUNK_MAX_BYTES,
    NOISE_MESSAGE_MAX_BYTES, NOISE_PATTERN, NetworkLeader, NetworkListener, NetworkSessionInfo,
    NetworkTransport, PeerTrust, RemotePeer, TrustedPeer,
};
pub use outbox::{
    DEFAULT_OUTBOX_RETRY_DELAY, DEFAULT_OUTBOX_WAIT, OUTBOX_CAPACITY, OUTBOX_TTL_SECS, Outbox,
    OutboxDeliveryOutcome, OutboxEntry, OutboxFlushReport, OutboxRetryHandle, is_valid_request_id,
};
pub use peers::{
    PairingCandidate, PairingError, PairingOutcome, PeerConfig, PeerTransport, pair_peer_in_config,
    validate_peers,
};
use protocol::{DEADLINE, Hello, Payload, Reply, Request, SessionRef, VERSION};
pub use protocol::{MAX_MESSAGE_BYTES, SendStatus};
use std::{
    collections::{HashMap, VecDeque},
    io,
    net::{IpAddr, Ipv4Addr},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::{Notify, mpsc, oneshot},
    task::{JoinHandle, JoinSet},
    time::{Instant, sleep, timeout},
};

pub use crate::seam::{MAX_INBOX_BYTES, MAX_INBOX_MESSAGES};
const MAX_WORKERS: usize = 16;
const MAX_PROBES: usize = 64;
/// Probes in flight at once during discovery. Bounds the connections it opens
/// while keeping a full directory's worst case to a few protocol deadlines.
const PROBE_CONCURRENCY: usize = 8;
/// Pause before a failed probe's single retry: long enough for a briefly
/// starved peer to reach its accept loop.
const PROBE_RETRY_DELAY: Duration = Duration::from_millis(200);
/// How long a discovery-directory operation retries a contended lock. Longer
/// than the wire [`DEADLINE`]: a peer holds the lock across an fsync, which a
/// loaded disk can stretch well past it.
const DIRECTORY_DEADLINE: Duration = Duration::from_secs(10);
/// How long a message exchange may take, on both ends: the wire [`DEADLINE`]
/// plus the receiver's [`DIRECTORY_DEADLINE`] wait for the directory while it
/// verifies the sender. A shorter bound would cut the exchange off while that
/// wait is still allowed to run, and the sender would see a dropped pipe.
const MESSAGE_DEADLINE: Duration = DEADLINE.saturating_add(DIRECTORY_DEADLINE);
/// How many connection events [`Messaging::connections`] keeps, newest last.
const RECENT_CONNECTIONS: usize = 16;

struct LoopbackAttachment {
    port: u16,
    tokens: Arc<LoopbackTokenStore>,
}

struct State {
    descriptor: SessionDescriptor,
    install_key: Arc<InstallKey>,
    session_key: SessionKey,
    dedupe: RequestDedupe,
    assembler: AttachmentAssembler,
    loopback: Option<LoopbackAttachment>,
    open: bool,
    /// The accept error that stopped the server, when one did rather than a close.
    stopped_by: Option<String>,
    /// The most recent connection events, oldest first: each accept, and how
    /// each connection ended while the runtime served, answered or not.
    connections: VecDeque<String>,
}
struct Shared {
    state: Mutex<State>,
    /// Where an accepted message goes: the session's own mailbox, which is the
    /// only queue between the wire and the agent.
    mailbox: Arc<Mailbox>,
    /// Optional live agent registry for routing cross-session peer messages
    /// addressed to a granted sub-agent (`recipient_agent = "task#<id>"`).
    registry: Mutex<Option<crate::AgentRegistry>>,
    notify: Notify,
    #[cfg(test)]
    worker_exit: Mutex<Option<Arc<tests::WorkerExit>>>,
}
struct Refresh {
    session_id: String,
    name: String,
    cwd: String,
    reply: oneshot::Sender<io::Result<()>>,
}

/// What [`Messaging::discover_detailed`] found: the sessions that answered a
/// probe, and the registered ones that did not, with why.
#[derive(Debug, Default)]
pub struct Discovery {
    pub live: Vec<SessionDescriptor>,
    pub unreachable: Vec<(SessionDescriptor, String)>,
}

/// Owns listener lifetime. Explicitly close before drop when the frontend must
/// report what it could not deliver. Drop aborts all transport workers.
pub struct Messaging {
    directory: Arc<UserDirectory>,
    shared: Arc<Shared>,
    refresh: mpsc::Sender<Refresh>,
    shutdown: Mutex<Option<oneshot::Sender<()>>>,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl Messaging {
    /// Start serving under `session_id` as [`Harness::Hrdr`], delivering every
    /// accepted peer message straight into `mailbox` — the agent's own queue,
    /// whose bounds decide the status a sender is answered with.
    pub async fn start(
        directory: UserDirectory,
        session_id: String,
        name: String,
        cwd: String,
        mailbox: Arc<Mailbox>,
    ) -> io::Result<Self> {
        Self::start_for_harness(directory, session_id, name, cwd, Harness::Hrdr, mailbox).await
    }

    /// Start serving under `session_id` and `harness`, certifying this node's
    /// ephemeral [`SessionKey`] under the default [`InstallKey`].
    pub async fn start_for_harness(
        directory: UserDirectory,
        session_id: String,
        name: String,
        cwd: String,
        harness: Harness,
        mailbox: Arc<Mailbox>,
    ) -> io::Result<Self> {
        let key_path = InstallKey::default_path()?;
        let install_key = Arc::new(InstallKey::load_or_create(&key_path)?);
        Self::start_with_install_key_for_harness(
            directory,
            session_id,
            name,
            cwd,
            harness,
            mailbox,
            install_key,
        )
        .await
    }

    /// Start serving with an explicit [`InstallKey`] as [`Harness::Hrdr`]
    /// (for tests or callers that manage their own key path).
    pub async fn start_with_install_key(
        directory: UserDirectory,
        session_id: String,
        name: String,
        cwd: String,
        mailbox: Arc<Mailbox>,
        install_key: Arc<InstallKey>,
    ) -> io::Result<Self> {
        Self::start_with_install_key_for_harness(
            directory,
            session_id,
            name,
            cwd,
            Harness::Hrdr,
            mailbox,
            install_key,
        )
        .await
    }

    /// Start serving with an explicit [`InstallKey`] and [`Harness`].
    pub async fn start_with_install_key_for_harness(
        directory: UserDirectory,
        session_id: String,
        name: String,
        cwd: String,
        harness: Harness,
        mailbox: Arc<Mailbox>,
        install_key: Arc<InstallKey>,
    ) -> io::Result<Self> {
        let listener = retry(|| Listener::bind(&directory)).await?;
        let session_key = SessionKey::generate_for_harness(
            &install_key,
            session_id.clone(),
            None,
            harness,
            unix_now_secs(),
            DEFAULT_SESSION_CERT_TTL_SECS,
        );
        let descriptor = SessionDescriptor {
            endpoint: listener.endpoint().clone(),
            session_id,
            session_name: name,
            working_directory: cwd,
            harness,
        };
        let registration = retry(|| Registration::publish(&listener, descriptor.clone())).await?;
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                descriptor,
                install_key,
                session_key,
                dedupe: RequestDedupe::default(),
                assembler: AttachmentAssembler::default(),
                loopback: None,
                open: true,
                stopped_by: None,
                connections: VecDeque::new(),
            }),
            mailbox,
            registry: Mutex::new(None),
            notify: Notify::new(),
            #[cfg(test)]
            worker_exit: Mutex::new(None),
        });
        let directory = Arc::new(directory);
        let (refresh, commands) = mpsc::channel(1);
        let (shutdown, stopping) = oneshot::channel();
        let task = tokio::spawn(serve(
            listener,
            registration,
            commands,
            stopping,
            directory.clone(),
            shared.clone(),
        ));
        Ok(Self {
            directory,
            shared,
            refresh,
            shutdown: Mutex::new(Some(shutdown)),
            task: Mutex::new(Some(task)),
        })
    }

    /// The SHA-256 fingerprint of this runtime's [`InstallKey`].
    pub fn fingerprint(&self) -> String {
        self.shared.state.lock().unwrap().install_key.fingerprint()
    }

    /// This session's current [`SessionCertificate`].
    pub fn session_certificate(&self) -> SessionCertificate {
        self.shared
            .state
            .lock()
            .unwrap()
            .session_key
            .certificate()
            .clone()
    }

    /// Internal endpoint-bearing selection; do not serialize this into model tools.
    pub fn descriptor(&self) -> SessionDescriptor {
        self.shared.state.lock().unwrap().descriptor.clone()
    }

    /// The [`Harness`] this messaging node is registered under.
    pub fn harness(&self) -> Harness {
        self.shared.state.lock().unwrap().descriptor.harness
    }

    /// Shared mailbox handle for co-located transports (e.g. [`NetworkListener`]
    /// local fan-out).
    pub(crate) fn mailbox(&self) -> Arc<Mailbox> {
        Arc::clone(&self.shared.mailbox)
    }

    /// Attach the session's live [`crate::AgentRegistry`] so inbound peer
    /// messages addressed to a granted sub-agent (`task#<id>`) are delivered
    /// directly into that sub-agent's mailbox.
    pub fn set_registry(&self, registry: crate::AgentRegistry) {
        *self.shared.registry.lock().unwrap() = Some(registry);
    }

    /// Snapshot the attached [`crate::AgentRegistry`], if any.
    pub(crate) fn registry(&self) -> Option<crate::AgentRegistry> {
        self.shared.registry.lock().unwrap().clone()
    }

    /// Wake a consumer waiting on [`Self::arrival`] after an external transport
    /// delivers directly onto this session's mailbox.
    pub(crate) fn notify_arrival(&self) {
        self.shared.notify.notify_one();
    }

    /// Attach a loopback TCP listener's port and [`LoopbackTokenStore`] so
    /// kernel-authenticated `local_ipc` peers can request single-use loopback
    /// tokens without the token ever appearing in [`SessionDescriptor`].
    pub fn attach_loopback_listener(&self, port: u16, tokens: Arc<LoopbackTokenStore>) {
        self.shared.state.lock().unwrap().loopback = Some(LoopbackAttachment { port, tokens });
    }

    /// Detach any previously attached loopback TCP listener.
    pub fn detach_loopback_listener(&self) {
        self.shared.state.lock().unwrap().loopback = None;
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

    /// Request a single-use loopback authentication token from `target` over
    /// kernel-authenticated `local_ipc`. Returns `Ok(None)` if `target` has no
    /// loopback listener attached or is unavailable.
    pub async fn request_loopback_token(
        &self,
        target: &SessionDescriptor,
    ) -> io::Result<Option<LoopbackTokenGrant>> {
        let (reply, _) = exchange_reply(&self.directory, target, Payload::LoopbackToken).await?;
        match (reply.status, reply.loopback_port, reply.loopback_token) {
            (SendStatus::Accepted, Some(port), Some(token)) => {
                Ok(Some(LoopbackTokenGrant { port, token }))
            }
            _ => Ok(None),
        }
    }

    /// Republish this session under a new id, name and working directory. The
    /// endpoint, and with it the mailbox, stays: a frontend renames a registration
    /// when its session gets an id, and rotates it (a new [`Self::start`]) only
    /// when the conversation itself is replaced.
    pub async fn refresh(&self, session_id: String, name: String, cwd: String) -> io::Result<()> {
        let (reply, result) = oneshot::channel();
        self.refresh
            .send(Refresh {
                session_id,
                name,
                cwd,
                reply,
            })
            .await
            .map_err(|_| closed())?;
        result.await.map_err(|_| closed())?
    }

    /// Only kernel-authenticated live probes are returned. At most
    /// `PROBE_CONCURRENCY` probes run at once, so discovery opens a bounded
    /// number of connections rather than one per registry candidate.
    ///
    /// A candidate whose probe fails twice — unreachable, or a session speaking
    /// another protocol version — is left out rather than failing the whole scan:
    /// one incompatible session must not hide every other one. The retry keeps a
    /// live session that was momentarily too loaded to answer in the list.
    pub async fn discover(&self) -> io::Result<Vec<SessionDescriptor>> {
        Ok(self.discover_detailed().await?.live)
    }

    /// [`Self::discover`], keeping the candidates it left out and why: the
    /// status a probe was answered with, or the error it failed with. A session
    /// that is registered but cannot be reached is otherwise indistinguishable
    /// from one that is not there at all.
    pub async fn discover_detailed(&self) -> io::Result<Discovery> {
        use futures_util::StreamExt;

        let candidates = retry(|| self.directory.list_candidates()).await?;
        if candidates.len() > MAX_PROBES {
            return Err(io::Error::other(
                "messaging discovery probe budget exceeded",
            ));
        }
        let probes = futures_util::stream::iter(candidates)
            .map(|candidate| async move {
                // Retried once on an error AND on `Unavailable`: `exchange`
                // reports a connect that failed as unavailable (refused, reset,
                // not found) as that status, not as an error, so a live session
                // missing one connect would otherwise drop out on its first try.
                let probe = match exchange(&self.directory, &candidate, Payload::Probe).await {
                    Err(_) | Ok((SendStatus::Unavailable, _)) => {
                        sleep(PROBE_RETRY_DELAY).await;
                        exchange(&self.directory, &candidate, Payload::Probe).await
                    }
                    probe => probe,
                };
                (candidate, probe)
            })
            .buffered(PROBE_CONCURRENCY)
            .collect::<Vec<_>>()
            .await;
        let mut discovery = Discovery::default();
        for (candidate, probe) in probes {
            match probe {
                Ok((SendStatus::Accepted, descriptor)) => discovery.live.push(descriptor),
                Ok((status, _)) => discovery
                    .unreachable
                    .push((candidate, format!("answered {status:?}"))),
                Err(error) => discovery.unreachable.push((candidate, error.to_string())),
            }
        }
        Ok(discovery)
    }

    pub async fn send(&self, target: &SessionDescriptor, text: String) -> io::Result<SendStatus> {
        self.send_as(target, None, "main", DEFAULT_CONTENT_TYPE, text)
            .await
    }

    /// Send a signed peer envelope with an explicit `content_type` (e.g.
    /// [`DEFAULT_CONTENT_TYPE`] or [`CONTENT_TYPE_SESSION_RENAME`]) over
    /// authenticated local IPC.
    pub async fn send_with_content_type(
        &self,
        target: &SessionDescriptor,
        content_type: &str,
        body: String,
    ) -> io::Result<SendStatus> {
        self.send_as(target, None, "main", content_type, body).await
    }

    /// Send a signed peer envelope with explicit `sender_agent` (`None` or
    /// `Some("main")` for the session's main agent; `Some("task#<id>")` for a
    /// sub-agent certified via [`ChildKey`]) and `recipient_agent` (`"main"` or
    /// `"task#<id>"`) over authenticated local IPC.
    pub async fn send_as(
        &self,
        target: &SessionDescriptor,
        sender_agent: Option<&str>,
        recipient_agent: &str,
        content_type: &str,
        body: String,
    ) -> io::Result<SendStatus> {
        if body.len() > MAX_MESSAGE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "peer message exceeds byte limit",
            ));
        }
        let (sender, envelope) = {
            let mut state = self.shared.state.lock().unwrap();
            if !state.open {
                return Ok(SendStatus::Unavailable);
            }
            let now = unix_now_secs();
            if state.session_key.certificate().expires_at_secs <= now.saturating_add(60) {
                let install_key = Arc::clone(&state.install_key);
                let session_id = state.descriptor.session_id.clone();
                let machine = state.session_key.certificate().machine.clone();
                state.session_key.recertify(
                    &install_key,
                    session_id,
                    machine,
                    now,
                    DEFAULT_SESSION_CERT_TTL_SECS,
                );
            }
            let sender = SessionRef::from(&state.descriptor);
            let envelope = match sender_agent.filter(|a| *a != "main") {
                Some(agent_id) => {
                    let child_key = ChildKey::generate(
                        &state.session_key,
                        agent_id,
                        now,
                        DEFAULT_CHILD_CERT_TTL_SECS,
                    );
                    child_key.sign_envelope(
                        target.session_id.clone(),
                        recipient_agent,
                        content_type,
                        body,
                    )
                }
                None => state.session_key.sign_envelope(
                    target.session_id.clone(),
                    recipient_agent,
                    content_type,
                    body,
                ),
            }
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err.to_string()))?;
            (sender, envelope)
        };
        // Once payload IO starts, even a disconnect can mean the receiver accepted
        // it. Preserve that error rather than claiming delivery failed safely.
        exchange(
            &self.directory,
            target,
            Payload::Message {
                sender,
                envelope: Box::new(envelope),
            },
        )
        .await
        .map(|(status, _)| status)
    }

    /// Send a signed peer message with zero or more chunked binary attachments
    /// over authenticated local IPC.
    ///
    /// When `attachments` is empty, behaves identically to [`Self::send`].
    pub async fn send_with_attachments(
        &self,
        target: &SessionDescriptor,
        text: String,
        attachments: &[OutgoingAttachment],
    ) -> io::Result<SendStatus> {
        self.send_with_attachments_as(target, None, "main", text, attachments)
            .await
    }

    /// Send a signed peer message with optional chunked binary attachments,
    /// explicit `sender_agent` (certified via [`ChildKey`] when not `"main"`),
    /// and explicit `recipient_agent` (`"main"` or `"task#<id>"`).
    pub async fn send_with_attachments_as(
        &self,
        target: &SessionDescriptor,
        sender_agent: Option<&str>,
        recipient_agent: &str,
        text: String,
        attachments: &[OutgoingAttachment],
    ) -> io::Result<SendStatus> {
        if attachments.is_empty() {
            return self
                .send_as(
                    target,
                    sender_agent,
                    recipient_agent,
                    DEFAULT_CONTENT_TYPE,
                    text,
                )
                .await;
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
        let (sender, child_key, envelope) = {
            let mut state = self.shared.state.lock().unwrap();
            if !state.open {
                return Ok(SendStatus::Unavailable);
            }
            let now = unix_now_secs();
            if state.session_key.certificate().expires_at_secs <= now.saturating_add(60) {
                let install_key = Arc::clone(&state.install_key);
                let session_id = state.descriptor.session_id.clone();
                let machine = state.session_key.certificate().machine.clone();
                state.session_key.recertify(
                    &install_key,
                    session_id,
                    machine,
                    now,
                    DEFAULT_SESSION_CERT_TTL_SECS,
                );
            }
            let sender = SessionRef::from(&state.descriptor);
            let child_key = sender_agent.filter(|a| *a != "main").map(|agent_id| {
                ChildKey::generate(
                    &state.session_key,
                    agent_id,
                    now,
                    DEFAULT_CHILD_CERT_TTL_SECS,
                )
            });
            let envelope = match &child_key {
                Some(child) => child.sign_envelope_with_attachments(
                    request_id.clone(),
                    target.session_id.clone(),
                    recipient_agent,
                    DEFAULT_CONTENT_TYPE,
                    text,
                    manifests,
                ),
                None => state.session_key.sign_envelope_with_attachments(
                    request_id.clone(),
                    target.session_id.clone(),
                    recipient_agent,
                    DEFAULT_CONTENT_TYPE,
                    text,
                    manifests,
                ),
            }
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err.to_string()))?;
            (sender, child_key, envelope)
        };

        let (status, _) = exchange(
            &self.directory,
            target,
            Payload::Message {
                sender,
                envelope: Box::new(envelope),
            },
        )
        .await?;
        if status != SendStatus::AwaitingAttachments {
            return Ok(status);
        }

        let mut last_status = status;
        for att in attachments {
            for (chunk_idx, chunk_bytes) in att.chunks().iter().enumerate() {
                let (sender, chunk) = {
                    let state = self.shared.state.lock().unwrap();
                    if !state.open {
                        return Ok(SendStatus::Unavailable);
                    }
                    let sender = SessionRef::from(&state.descriptor);
                    let chunk = match &child_key {
                        Some(child) => child.sign_attachment_chunk(
                            &request_id,
                            &att.manifest().attachment_id,
                            chunk_idx as u32,
                            chunk_bytes,
                        ),
                        None => state.session_key.sign_attachment_chunk(
                            &request_id,
                            &att.manifest().attachment_id,
                            chunk_idx as u32,
                            chunk_bytes,
                        ),
                    }
                    .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err.to_string()))?;
                    (sender, chunk)
                };
                let (chunk_status, _) = exchange(
                    &self.directory,
                    target,
                    Payload::AttachmentChunk {
                        sender,
                        chunk: Box::new(chunk),
                    },
                )
                .await?;
                last_status = chunk_status;
                if chunk_status != SendStatus::AwaitingAttachments {
                    return Ok(chunk_status);
                }
            }
        }
        Ok(last_status)
    }

    /// Forward a verified remote [`SignedEnvelope`] to a local sibling session
    /// over kernel-authenticated `local_ipc`. The sibling independently
    /// verifies the remote peer's Ed25519 signature and certificate chain.
    pub async fn forward_remote_envelope(
        &self,
        target: &SessionDescriptor,
        peer_machine: String,
        envelope: SignedEnvelope,
    ) -> io::Result<SendStatus> {
        self.forward_remote_envelope_with_metadata(target, peer_machine, None, None, envelope)
            .await
    }

    /// Forward a verified remote [`SignedEnvelope`] along with optional remote
    /// sender display metadata (`sender_name`, `sender_cwd`) to a local sibling
    /// session over kernel-authenticated `local_ipc`.
    pub(crate) async fn forward_remote_envelope_with_metadata(
        &self,
        target: &SessionDescriptor,
        peer_machine: String,
        sender_name: Option<String>,
        sender_cwd: Option<String>,
        envelope: SignedEnvelope,
    ) -> io::Result<SendStatus> {
        if envelope.body.len() > MAX_MESSAGE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "peer message exceeds byte limit",
            ));
        }
        let forwarder = {
            let state = self.shared.state.lock().unwrap();
            if !state.open {
                return Ok(SendStatus::Unavailable);
            }
            SessionRef::from(&state.descriptor)
        };
        exchange(
            &self.directory,
            target,
            Payload::ForwardedRemote {
                forwarder,
                peer_machine,
                sender_name,
                sender_cwd,
                envelope: Box::new(envelope),
            },
        )
        .await
        .map(|(status, _)| status)
    }

    /// Forward a verified remote [`SignedAttachmentChunk`] to a local sibling
    /// session over kernel-authenticated `local_ipc`. The sibling independently
    /// verifies the chunk's Ed25519 signature and certificate chain.
    pub async fn forward_remote_chunk(
        &self,
        target: &SessionDescriptor,
        chunk: SignedAttachmentChunk,
    ) -> io::Result<SendStatus> {
        let forwarder = {
            let state = self.shared.state.lock().unwrap();
            if !state.open {
                return Ok(SendStatus::Unavailable);
            }
            SessionRef::from(&state.descriptor)
        };
        exchange(
            &self.directory,
            target,
            Payload::ForwardedRemoteChunk {
                forwarder,
                chunk: Box::new(chunk),
            },
        )
        .await
        .map(|(status, _)| status)
    }

    /// The peer messages accepted onto the mailbox and not yet delivered to the
    /// agent.
    pub fn pending(&self) -> usize {
        self.shared
            .mailbox
            .snapshot()
            .iter()
            .filter(|envelope| envelope.from.is_peer())
            .count()
    }

    /// Whether the runtime still admits messages.
    pub fn is_open(&self) -> bool {
        self.shared.state.lock().unwrap().open
    }

    /// Why the runtime stopped serving, when an accept error stopped it rather
    /// than a close. A server that stops this way also leaves discovery — its
    /// lease is released, so the next listing reaps its record — and nothing
    /// else would say why the session became unreachable.
    pub fn stopped_by(&self) -> Option<String> {
        self.shared.state.lock().unwrap().stopped_by.clone()
    }

    /// The last `RECENT_CONNECTIONS` connection events, oldest first, each
    /// stamped with the milliseconds since the runtime started: every accept
    /// with its peer's pid, and how each connection ended while the runtime
    /// served — what it was answered, or the step it failed at and why. The
    /// serve loop carries on after a failed connection (one peer's failure, not
    /// the server's), so a session can be open and serving while a peer's
    /// probes fail; this says what this side saw of them, including the
    /// connections it answered. Connections still open when the runtime stops
    /// are cancelled unrecorded.
    pub fn connections(&self) -> Vec<String> {
        let state = self.shared.state.lock().unwrap();
        state.connections.iter().cloned().collect()
    }

    /// Resolve on the next arrival or close, without inspecting the mailbox — for
    /// a consumer that drains it elsewhere and only needs waking. An arrival with
    /// no waiter is kept for the next call, so none is lost between calls.
    pub async fn arrival(&self) {
        self.shared.notify.notified().await;
    }

    /// Refuse further peer admission synchronously, without waiting for the
    /// listener task to shut down. A caller rotating runtimes on a shared
    /// mailbox calls this before draining the replaced session's peer messages,
    /// so no in-flight worker can admit another message after the drain. Follow
    /// with [`Self::close`] to shut down the listener.
    pub fn stop_accepting(&self) {
        self.shared.state.lock().unwrap().open = false;
        self.shared.notify.notify_waiters();
    }

    /// Refuse admission atomically and return how many peer messages the
    /// mailbox still holds. Those stay queued: the agent may still deliver them,
    /// and the caller reports the count if it does not.
    pub async fn close(&self) -> usize {
        let pending = {
            let mut state = self.shared.state.lock().unwrap();
            state.open = false;
            self.pending()
        };
        self.shared.notify.notify_one();
        if let Some(shutdown) = self.shutdown.lock().unwrap().take() {
            let _ = shutdown.send(());
        }
        let task = self.task.lock().unwrap().take();
        if let Some(task) = task {
            let _ = task.await;
        }
        pending
    }
}

/// Cross-session local IPC transport over [`Messaging`].
///
/// Addresses both [`AgentId::Main`] and peer-granted [`AgentId::Task`]
/// sub-agents on the receiving session over local IPC.
///
/// The wire payload is `envelope.body.sent` — attachments are not carried over
/// local IPC. `envelope.from` is not sent on the wire: the receiver derives
/// [`crate::seam::Origin::Peer`] from the sender's kernel-authenticated
/// registration.
impl Transport for Messaging {
    async fn deliver(&self, to: &Address, envelope: Envelope) -> io::Result<SendStatus> {
        if envelope.body.sent.len() > MAX_MESSAGE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "peer message exceeds byte limit",
            ));
        }
        if !self.is_open() {
            return Ok(SendStatus::Unavailable);
        }
        let candidates = retry(|| self.directory.list_candidates()).await?;
        let mut matches = candidates
            .into_iter()
            .filter(|candidate| candidate.session_id == to.session);
        let target = match (matches.next(), matches.next()) {
            (Some(target), None) => target,
            (None, _) => return Ok(SendStatus::Unavailable),
            (Some(_), Some(_)) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "more than one registered session has session_id {:?}",
                        to.session
                    ),
                ));
            }
        };
        let recipient_agent = to.agent.to_string();
        self.send_as(
            &target,
            None,
            &recipient_agent,
            DEFAULT_CONTENT_TYPE,
            envelope.body.sent,
        )
        .await
    }
}

impl Drop for Messaging {
    fn drop(&mut self) {
        self.shared.state.lock().unwrap().open = false;
        self.shared.notify.notify_one();
        if let Some(task) = self.task.lock().unwrap().as_ref() {
            task.abort();
        }
    }
}

async fn serve(
    mut listener: Listener,
    mut registration: Registration,
    mut commands: mpsc::Receiver<Refresh>,
    mut stopping: oneshot::Receiver<()>,
    directory: Arc<UserDirectory>,
    shared: Arc<Shared>,
) {
    let mut workers = JoinSet::new();
    // Each worker's peer, kept outside the task so a worker that panicked is
    // still named.
    let mut peers = HashMap::new();
    let started = Instant::now();
    let record = |event: String| {
        let mut state = shared.state.lock().unwrap();
        if state.connections.len() == RECENT_CONNECTIONS {
            state.connections.pop_front();
        }
        let ms = started.elapsed().as_millis();
        state.connections.push_back(format!("{ms}ms {event}"));
    };
    loop {
        tokio::select! {
            _ = &mut stopping => break,
            Some(command) = commands.recv() => {
                let mut descriptor = shared.state.lock().unwrap().descriptor.clone();
                descriptor.session_id = command.session_id;
                descriptor.session_name = command.name;
                descriptor.working_directory = command.cwd;
                let result = retry(|| registration.refresh(&listener, descriptor.clone())).await;
                if result.is_ok() {
                    let mut state = shared.state.lock().unwrap();
                    let install_key = Arc::clone(&state.install_key);
                    let machine = state.session_key.certificate().machine.clone();
                    state.session_key.recertify(
                        &install_key,
                        descriptor.session_id.clone(),
                        machine,
                        unix_now_secs(),
                        DEFAULT_SESSION_CERT_TTL_SECS,
                    );
                    state.descriptor = descriptor;
                }
                let _ = command.reply.send(result);
            }
            Some(joined) = workers.join_next_with_id(), if !workers.is_empty() => {
                let id = joined.as_ref().map_or_else(|error| error.id(), |(id, _)| *id);
                let pid = peers.remove(&id).map_or_else(|| "unknown".into(), |pid: u32| pid.to_string());
                record(match joined {
                    Ok((_, Ok(Ok(answered)))) => format!("pid {pid}: answered {answered}"),
                    Ok((_, Ok(Err(error)))) => format!("pid {pid}: connection failed: {error}"),
                    Ok((_, Err(_))) => format!("pid {pid}: connection timed out"),
                    Err(error) => format!("pid {pid}: connection worker ended: {error}"),
                });
            }
            accepted = listener.accept(DEADLINE), if workers.len() < MAX_WORKERS => {
                match accepted {
                    Ok(connection) => {
                        let pid = connection.peer_pid();
                        record(format!("pid {pid}: accepted"));
                        let directory = directory.clone();
                        let shared = shared.clone();
                        let worker = workers.spawn(async move {
                            #[cfg(test)]
                            let _exit = tests::WorkerExitGuard(shared.worker_exit.lock().unwrap().clone());
                            timeout(MESSAGE_DEADLINE, receive(connection, &directory, &shared)).await
                        });
                        peers.insert(worker.id(), pid);
                    }
                    Err(error) if unavailable(&error) => {
                        // An idle accept times out every DEADLINE; that is no event.
                        if error.kind() != io::ErrorKind::TimedOut {
                            record(format!("accept failed: {error}"));
                        }
                    },
                    Err(error) => {
                        shared.state.lock().unwrap().stopped_by = Some(error.to_string());
                        break;
                    }
                }
            }
        }
    }
    shared.state.lock().unwrap().open = false;
    shared.notify.notify_one();
    workers.abort_all();
    while workers.join_next().await.is_some() {}
}

/// Serve one connection, returning what it was answered: the request's kind
/// and the status sent back. An error names the step it failed at — the
/// greeting, the request, or, once the request is read, its kind.
async fn receive(
    mut connection: Connection,
    directory: &UserDirectory,
    shared: &Shared,
) -> io::Result<String> {
    let descriptor = shared.state.lock().unwrap().descriptor.clone();
    protocol::write(
        &mut connection,
        &Hello {
            version: VERSION,
            descriptor: descriptor.clone(),
        },
    )
    .await
    .map_err(|error| at_step("writing the greeting", error))?;
    let request: Request = protocol::read(&mut connection)
        .await
        .map_err(|error| at_step("reading the request", error))?;
    protocol::version(request.version).map_err(|error| at_step("reading the request", error))?;
    let kind = match request.payload {
        Payload::Probe => "probe",
        Payload::Message { .. } => "message",
        Payload::AttachmentChunk { .. } => "attachment_chunk",
        Payload::ForwardedRemote { .. } => "forwarded_remote",
        Payload::ForwardedRemoteChunk { .. } => "forwarded_remote_chunk",
        Payload::LoopbackToken => "loopback_token",
    };
    answer(&mut connection, request, &descriptor, directory, shared)
        .await
        .map(|status| format!("{kind} with {status:?}"))
        .map_err(|error| at_step(kind, error))
}

/// Act on `request` and send its reply, returning the status sent.
async fn answer(
    connection: &mut Connection,
    request: Request,
    descriptor: &SessionDescriptor,
    directory: &UserDirectory,
    shared: &Shared,
) -> io::Result<SendStatus> {
    let status = if !request.receiver.matches(descriptor) {
        SendStatus::SessionChanged
    } else {
        match request.payload {
            Payload::Probe => {
                if shared.state.lock().unwrap().open {
                    SendStatus::Accepted
                } else {
                    SendStatus::Unavailable
                }
            }
            Payload::LoopbackToken => {
                let grant = {
                    let state = shared.state.lock().unwrap();
                    if !state.open {
                        None
                    } else {
                        state.loopback.as_ref().map(|loopback| {
                            let token = loopback
                                .tokens
                                .issue(loopback.port, IpAddr::V4(Ipv4Addr::LOCALHOST));
                            (loopback.port, token)
                        })
                    }
                };
                return match grant {
                    Some((port, token)) => {
                        write_reply_full(
                            connection,
                            Reply {
                                version: VERSION,
                                status: SendStatus::Accepted,
                                loopback_port: Some(port),
                                loopback_token: Some(token),
                            },
                        )
                        .await
                    }
                    None => write_reply(connection, SendStatus::Unavailable).await,
                };
            }
            Payload::Message { sender, envelope } => {
                if envelope.body.len() > MAX_MESSAGE_BYTES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "peer message exceeds byte limit",
                    ));
                }
                let Some(recipient) = AgentId::parse(&envelope.recipient_agent) else {
                    return write_reply(connection, SendStatus::Unauthorized).await;
                };
                // Verify the cryptographic envelope BEFORE deduplication or
                // mailbox admission so an unverified message is always refused
                // and can never pollute the dedupe cache or queue.
                let verified = match verify_envelope(&envelope, unix_now_secs(), None) {
                    Ok(verified)
                        if verified.session_id == sender.session_id
                            && envelope.recipient_session_id == descriptor.session_id =>
                    {
                        verified
                    }
                    Ok(_) | Err(_) => {
                        return write_reply(connection, SendStatus::Unauthorized).await;
                    }
                };
                let candidates = retry(|| directory.list_candidates()).await?;
                let registered_sender = candidates
                    .into_iter()
                    .find(|candidate| {
                        sender.matches(candidate)
                            && candidate.endpoint.pid() == connection.peer_pid()
                    })
                    .ok_or_else(|| {
                        io::Error::new(io::ErrorKind::PermissionDenied, "unregistered peer sender")
                    })?;
                let peer_identity = PeerIdentity {
                    session_id: verified.session_id.clone(),
                    session_name: registered_sender.session_name,
                    cwd: registered_sender.working_directory,
                    agent: verified.agent.clone(),
                    machine: verified.machine.clone(),
                    fingerprint: Some(verified.fingerprint.clone()),
                    harness: Some(verified.harness),
                };
                admit_envelope(shared, *envelope, verified, peer_identity, recipient)
            }
            Payload::AttachmentChunk { sender, chunk } => {
                let verified = match verify_attachment_chunk(&chunk, unix_now_secs(), None) {
                    Ok(verified) if verified.session_id == sender.session_id => verified,
                    Ok(_) | Err(_) => {
                        return write_reply(connection, SendStatus::Unauthorized).await;
                    }
                };
                let candidates = retry(|| directory.list_candidates()).await?;
                let _registered_sender = candidates
                    .into_iter()
                    .find(|candidate| {
                        sender.matches(candidate)
                            && candidate.endpoint.pid() == connection.peer_pid()
                    })
                    .ok_or_else(|| {
                        io::Error::new(io::ErrorKind::PermissionDenied, "unregistered peer sender")
                    })?;
                admit_chunk(shared, &chunk, &verified)
            }
            Payload::ForwardedRemote {
                forwarder,
                peer_machine,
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
                let Some(recipient) = AgentId::parse(&envelope.recipient_agent) else {
                    return write_reply(connection, SendStatus::Unauthorized).await;
                };
                // Verify the local forwarder is a live, kernel-authenticated
                // same-OS-user process before admitting the forwarded envelope.
                let candidates = retry(|| directory.list_candidates()).await?;
                let _registered_forwarder = candidates
                    .into_iter()
                    .find(|candidate| {
                        forwarder.matches(candidate)
                            && candidate.endpoint.pid() == connection.peer_pid()
                    })
                    .ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            "unregistered peer forwarder",
                        )
                    })?;
                // Independently verify the remote peer's Ed25519 signature and
                // certificate chain with clock skew tolerance so even the local
                // leader cannot forge a remote peer's signature.
                let verified = match verify_envelope_with_skew(
                    &envelope,
                    unix_now_secs(),
                    DEFAULT_CLOCK_SKEW_SECS,
                    None,
                ) {
                    Ok(verified) if envelope.recipient_session_id == descriptor.session_id => {
                        verified
                    }
                    Ok(_) | Err(_) => {
                        return write_reply(connection, SendStatus::Unauthorized).await;
                    }
                };
                let machine = (!peer_machine.is_empty())
                    .then_some(peer_machine)
                    .or_else(|| verified.machine.clone());
                let peer_identity = PeerIdentity {
                    session_id: verified.session_id.clone(),
                    session_name: sender_name.unwrap_or_else(|| verified.session_id.clone()),
                    cwd: sender_cwd.unwrap_or_default(),
                    agent: verified.agent.clone(),
                    machine,
                    fingerprint: Some(verified.fingerprint.clone()),
                    harness: Some(verified.harness),
                };
                admit_envelope(shared, *envelope, verified, peer_identity, recipient)
            }
            Payload::ForwardedRemoteChunk { forwarder, chunk } => {
                let candidates = retry(|| directory.list_candidates()).await?;
                let _registered_forwarder = candidates
                    .into_iter()
                    .find(|candidate| {
                        forwarder.matches(candidate)
                            && candidate.endpoint.pid() == connection.peer_pid()
                    })
                    .ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            "unregistered peer forwarder",
                        )
                    })?;
                let verified = match verify_attachment_chunk_with_skew(
                    &chunk,
                    unix_now_secs(),
                    DEFAULT_CLOCK_SKEW_SECS,
                    None,
                ) {
                    Ok(verified) => verified,
                    Err(_) => {
                        return write_reply(connection, SendStatus::Unauthorized).await;
                    }
                };
                admit_chunk(shared, &chunk, &verified)
            }
        }
    };
    write_reply(connection, status).await
}

fn admit_envelope(
    shared: &Shared,
    envelope: SignedEnvelope,
    verified: VerifiedSender,
    peer_identity: PeerIdentity,
    recipient: AgentId,
) -> SendStatus {
    if recipient != AgentId::Main && envelope.content_type == CONTENT_TYPE_SESSION_RENAME {
        return SendStatus::Unauthorized;
    }
    let registry = shared.registry.lock().unwrap().clone();
    if let AgentId::Task(bg_id) = recipient
        && let Some(rejection) = registry
            .as_ref()
            .map_or(Some(SendStatus::Unavailable), |r| {
                r.check_subagent_peer_target(bg_id)
            })
    {
        return rejection;
    }
    let now = std::time::Instant::now();
    // Admission, deduplication and main-mailbox delivery are decided under the
    // same lock, so a close either sees this message queued or refuses it here,
    // and concurrent resends of the same `request_id` cannot double-deliver.
    {
        let mut state = shared.state.lock().unwrap();
        if !state.open {
            return SendStatus::Unavailable;
        }
        if state.dedupe.contains(&envelope.request_id, now) {
            return SendStatus::Accepted;
        }
        if !envelope.attachments.is_empty() {
            return match state
                .assembler
                .begin_transfer(&envelope, verified, peer_identity, now)
            {
                Ok(()) => SendStatus::AwaitingAttachments,
                Err(AttachmentError::TransferCapacityExceeded) => SendStatus::QueueFull,
                Err(_) => SendStatus::Unauthorized,
            };
        }
        if recipient == AgentId::Main {
            let request_id = envelope.request_id;
            let message = PeerMessage {
                sender: peer_identity,
                body: envelope.body,
                content_type: envelope.content_type,
                attachments: Vec::new(),
            };
            let status = shared.mailbox.send(Envelope::peer(message));
            if status == SendStatus::Accepted {
                state.dedupe.record(request_id, now);
                // The frontend's idle loop wakes on `arrival`; the
                // mailbox's own notify is for a waiter on `recv`.
                shared.notify.notify_one();
            }
            return status;
        }
    }
    // Deliver to sub-agent outside `shared.state` lock to prevent lock-order
    // inversion with `AgentRegistry`.
    let AgentId::Task(bg_id) = recipient else {
        unreachable!("AgentId::Main returned above");
    };
    let Some(registry) = registry else {
        return SendStatus::Unavailable;
    };
    let request_id = envelope.request_id;
    let message = PeerMessage {
        sender: peer_identity,
        body: envelope.body,
        content_type: envelope.content_type,
        attachments: Vec::new(),
    };
    let status = registry.deliver_cross_session_peer_to_subagent(bg_id, message);
    if status == SendStatus::Accepted {
        shared.state.lock().unwrap().dedupe.record(request_id, now);
        shared.notify.notify_one();
    }
    status
}

fn admit_chunk(
    shared: &Shared,
    chunk: &SignedAttachmentChunk,
    verified: &VerifiedSender,
) -> SendStatus {
    let now = std::time::Instant::now();
    let completed = {
        let mut state = shared.state.lock().unwrap();
        if !state.open {
            return SendStatus::Unavailable;
        }
        if state.dedupe.contains(&chunk.request_id, now) {
            return SendStatus::Accepted;
        }
        match state.assembler.accept_chunk_addressed(chunk, verified, now) {
            Ok(None) => return SendStatus::AwaitingAttachments,
            Ok(Some((recipient_agent, message))) => {
                let Some(recipient) = AgentId::parse(&recipient_agent) else {
                    let persisted_paths: Vec<PathBuf> =
                        message.attachments.iter().map(|a| a.path.clone()).collect();
                    attachments::cleanup_persisted_attachments(&persisted_paths);
                    return SendStatus::Unauthorized;
                };
                if recipient == AgentId::Main {
                    let persisted_paths: Vec<PathBuf> =
                        message.attachments.iter().map(|a| a.path.clone()).collect();
                    let status = shared.mailbox.send(Envelope::peer(message));
                    if status == SendStatus::Accepted {
                        state.dedupe.record(chunk.request_id.clone(), now);
                        shared.notify.notify_one();
                    } else {
                        attachments::cleanup_persisted_attachments(&persisted_paths);
                    }
                    return status;
                }
                (recipient, message)
            }
            Err(_) => return SendStatus::Unauthorized,
        }
    };
    let (AgentId::Task(bg_id), message) = completed else {
        unreachable!("AgentId::Main returned above");
    };
    let persisted_paths: Vec<PathBuf> =
        message.attachments.iter().map(|a| a.path.clone()).collect();
    let registry = shared.registry.lock().unwrap().clone();
    let status = match registry {
        Some(registry) => registry.deliver_cross_session_peer_to_subagent(bg_id, message),
        None => SendStatus::Unavailable,
    };
    if status == SendStatus::Accepted {
        shared
            .state
            .lock()
            .unwrap()
            .dedupe
            .record(chunk.request_id.clone(), now);
        shared.notify.notify_one();
    } else {
        attachments::cleanup_persisted_attachments(&persisted_paths);
    }
    status
}

async fn write_reply(connection: &mut Connection, status: SendStatus) -> io::Result<SendStatus> {
    write_reply_full(
        connection,
        Reply {
            version: VERSION,
            status,
            loopback_port: None,
            loopback_token: None,
        },
    )
    .await
}

async fn write_reply_full(connection: &mut Connection, reply: Reply) -> io::Result<SendStatus> {
    let status = reply.status;
    protocol::write(connection, &reply).await?;
    Ok(status)
}

async fn exchange(
    directory: &UserDirectory,
    target: &SessionDescriptor,
    payload: Payload,
) -> io::Result<(SendStatus, SessionDescriptor)> {
    let (reply, descriptor) = exchange_reply(directory, target, payload).await?;
    Ok((reply.status, descriptor))
}

async fn exchange_reply(
    directory: &UserDirectory,
    target: &SessionDescriptor,
    payload: Payload,
) -> io::Result<(Reply, SessionDescriptor)> {
    // A probe's or loopback token's reply is immediate; a message's waits on
    // the receiver checking the sender against the directory.
    let reply_deadline = match payload {
        Payload::Probe | Payload::LoopbackToken => DEADLINE,
        Payload::Message { .. }
        | Payload::AttachmentChunk { .. }
        | Payload::ForwardedRemote { .. }
        | Payload::ForwardedRemoteChunk { .. } => MESSAGE_DEADLINE,
    };
    timeout(DEADLINE.saturating_add(reply_deadline), async {
        let mut connection = match Connection::connect(directory, &target.endpoint, DEADLINE).await
        {
            Ok(connection) => connection,
            Err(error) if unavailable(&error) => {
                return Ok((
                    Reply {
                        version: VERSION,
                        status: SendStatus::Unavailable,
                        loopback_port: None,
                        loopback_token: None,
                    },
                    target.clone(),
                ));
            }
            Err(error) => return Err(at_step("connecting", error)),
        };
        let hello: Hello = protocol::read(&mut connection)
            .await
            .map_err(|error| at_step("reading the greeting", error))?;
        protocol::version(hello.version)?;
        if !SessionRef::from(target).matches(&hello.descriptor) {
            return Ok((
                Reply {
                    version: VERSION,
                    status: SendStatus::SessionChanged,
                    loopback_port: None,
                    loopback_token: None,
                },
                hello.descriptor,
            ));
        }
        protocol::write(
            &mut connection,
            &Request {
                version: VERSION,
                receiver: SessionRef::from(target),
                payload,
            },
        )
        .await
        .map_err(|error| at_step("sending the request", error))?;
        let reply: Reply = protocol::read_within(&mut connection, reply_deadline)
            .await
            .map_err(|error| at_step("reading the reply", error))?;
        protocol::version(reply.version)?;
        Ok((reply, hello.descriptor))
    })
    .await?
}

/// `error` prefixed with the step of an exchange it failed at, its kind kept
/// for the callers that branch on it. A peer that "did not answer" is otherwise
/// one bare OS error, with no telling which side hung up when.
fn at_step(step: &str, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{step}: {error}"))
}

async fn retry<T>(mut operation: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let end = Instant::now() + DIRECTORY_DEADLINE;
    loop {
        match operation() {
            Err(error) if error.kind() == io::ErrorKind::WouldBlock && Instant::now() < end => {
                sleep(Duration::from_millis(5)).await
            }
            result => return result,
        }
    }
}
fn unavailable(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound
            | io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::NotConnected
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::UnexpectedEof
            | io::ErrorKind::TimedOut
    )
}

fn closed() -> io::Error {
    io::Error::new(io::ErrorKind::NotConnected, "messaging runtime closed")
}
