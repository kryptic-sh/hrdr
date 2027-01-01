//! TCP server verifying peer requests and delivering them to the local
//! mailbox or a sibling session.

use std::collections::HashSet;
use std::io;
use std::net::{
    Ipv4Addr,
    SocketAddr,
};
use std::path::PathBuf;
use std::sync::{
    Arc,
    Mutex,
};
use std::time::{
    Duration,
    Instant,
};

use ed25519_dalek::PUBLIC_KEY_LENGTH;
use hrdr_tools::local_ipc::Harness;
use tokio::net::{
    TcpListener,
    TcpStream,
};
use tokio::sync::{
    Notify,
    oneshot,
};
use tokio::task::{
    JoinHandle,
    JoinSet,
};
use tokio::time::timeout;

use super::noise::NoiseStream;
use super::transfers::ForwardedTransferMap;
use super::{
    LoopbackTokenStore,
    NETWORK_PROTOCOL_VERSION,
    NetworkPayload,
    NetworkReply,
    NetworkRequest,
    NetworkSessionInfo,
    PeerTrust,
};
use crate::messaging::Messaging;
use crate::messaging::attachments::{
    AttachmentAssembler,
    AttachmentError,
    cleanup_persisted_attachments,
};
use crate::messaging::identity::{
    DEFAULT_CLOCK_SKEW_SECS,
    InstallKey,
    NOISE_KEY_LENGTH,
    NoiseKeypair,
    RequestDedupe,
    unix_now_secs,
    verify_attachment_chunk_with_skew,
    verify_envelope_with_skew,
};
use crate::messaging::protocol::{
    DEADLINE,
    MAX_MESSAGE_BYTES,
    SendStatus,
};
use crate::router::deliver_received;
use crate::seam::{
    AgentId,
    Mailbox,
};
use crate::{
    PeerIdentity,
    PeerMessage,
};

/// Overall wall-clock budget for a single accepted connection worker
/// (Noise IK handshake + request + reply).
const CONNECTION_DEADLINE: Duration = DEADLINE.saturating_mul(3);

/// Maximum concurrent connection workers served by a [`NetworkListener`].
const MAX_WORKERS: usize = 16;

struct ListenerState {
    session_info: NetworkSessionInfo,
    dedupe: RequestDedupe,
    assembler: AttachmentAssembler,
    forwarded_transfers: ForwardedTransferMap,
    open: bool,
}

struct ListenerShared {
    local_addr: SocketAddr,
    noise_keypair: NoiseKeypair,
    trust: Arc<Mutex<PeerTrust>>,
    loopback_tokens: Option<Arc<LoopbackTokenStore>>,
    local_messaging: Mutex<Option<Arc<Messaging>>>,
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
        Self::bind_inner(
            bind_addr,
            session_id,
            session_name,
            working_directory,
            machine,
            harness,
            install_key,
            trust,
            mailbox,
            loopback_tokens,
            None,
        )
        .await
    }

    /// Bind a TCP + Noise IK listener on `bind_addr` with `local_ipc` fan-out
    /// backed by `local_messaging`.
    ///
    /// Probes return all live local sessions discovered via `local_messaging`
    /// (always including self), and messages or attachment chunks targeting a
    /// local sibling session are forwarded over kernel-authenticated `local_ipc`.
    pub async fn bind_with_local_fanout(
        bind_addr: SocketAddr,
        machine: Option<String>,
        install_key: Arc<InstallKey>,
        trust: Arc<Mutex<PeerTrust>>,
        local_messaging: Arc<Messaging>,
        loopback_tokens: Option<Arc<LoopbackTokenStore>>,
    ) -> io::Result<Self> {
        let desc = local_messaging.descriptor();
        let mailbox = local_messaging.mailbox();
        Self::bind_inner(
            bind_addr,
            desc.session_id,
            desc.session_name,
            desc.working_directory,
            machine,
            desc.harness,
            install_key,
            trust,
            mailbox,
            loopback_tokens,
            Some(local_messaging),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn bind_inner(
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
        local_messaging: Option<Arc<Messaging>>,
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
            local_messaging: Mutex::new(local_messaging),
            mailbox,
            notify: Notify::new(),
            state: Mutex::new(ListenerState {
                session_info,
                dedupe: RequestDedupe::default(),
                assembler: AttachmentAssembler::default(),
                forwarded_transfers: ForwardedTransferMap::default(),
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

    /// Swap the attached local [`Messaging`] runtime in place without closing
    /// the TCP listener (e.g. when a frontend rotates sessions). Clears
    /// per-session dedupe and in-flight self-attachment state so nothing leaks
    /// across sessions.
    pub fn set_local_messaging(&self, local_messaging: Arc<Messaging>) {
        let desc = local_messaging.descriptor();
        *self.shared.local_messaging.lock().unwrap() = Some(local_messaging);
        let mut state = self.shared.state.lock().unwrap();
        state.session_info.session_id = desc.session_id;
        state.session_info.session_name = desc.session_name;
        state.session_info.working_directory = desc.working_directory;
        state.session_info.harness = desc.harness;
        state.dedupe = RequestDedupe::default();
        state.assembler = AttachmentAssembler::default();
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

    let local_messaging = shared.local_messaging.lock().unwrap().clone();
    let reply = match request.payload {
        NetworkPayload::Probe => {
            let (open, self_info) = {
                let state = shared.state.lock().unwrap();
                (state.open, state.session_info.clone())
            };
            if !open {
                NetworkReply {
                    version: NETWORK_PROTOCOL_VERSION,
                    status: SendStatus::Unavailable,
                    sessions: Vec::new(),
                }
            } else if let Some(local) = &local_messaging {
                let mut sessions = Vec::new();
                let mut seen = HashSet::new();
                if local.is_open() {
                    let own = local.descriptor();
                    seen.insert(own.session_id.clone());
                    sessions.push(NetworkSessionInfo {
                        session_id: own.session_id,
                        session_name: own.session_name,
                        working_directory: own.working_directory,
                        machine: self_info.machine.clone(),
                        fingerprint: self_info.fingerprint.clone(),
                        harness: own.harness,
                    });
                }
                if let Ok(live) = local.discover().await {
                    for desc in live {
                        if seen.insert(desc.session_id.clone()) {
                            sessions.push(NetworkSessionInfo {
                                session_id: desc.session_id,
                                session_name: desc.session_name,
                                working_directory: desc.working_directory,
                                machine: self_info.machine.clone(),
                                fingerprint: self_info.fingerprint.clone(),
                                harness: desc.harness,
                            });
                        }
                    }
                }
                NetworkReply {
                    version: NETWORK_PROTOCOL_VERSION,
                    status: SendStatus::Accepted,
                    sessions,
                }
            } else {
                NetworkReply {
                    version: NETWORK_PROTOCOL_VERSION,
                    status: SendStatus::Accepted,
                    sessions: vec![self_info],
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
            let local_session_id = match &local_messaging {
                Some(local) => local.descriptor().session_id,
                None => shared.state.lock().unwrap().session_info.session_id.clone(),
            };
            let Some(recipient) = AgentId::parse(&envelope.recipient_agent) else {
                let reply = NetworkReply {
                    version: NETWORK_PROTOCOL_VERSION,
                    status: SendStatus::Unauthorized,
                    sessions: Vec::new(),
                };
                return noise.write_json(&reply, DEADLINE).await;
            };
            let verified = match verify_envelope_with_skew(
                &envelope,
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

            let status = if envelope.recipient_session_id == local_session_id {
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

                if recipient != AgentId::Main {
                    // Cross-session targets are other main agents only: a
                    // sub-agent of another session is refused before any
                    // mailbox or attachment transfer touches it. The delivery's
                    // own refusal is the router's (`deliver_received`).
                    SendStatus::Unauthorized
                } else {
                    let target_mailbox = local_messaging
                        .as_ref()
                        .map_or_else(|| Arc::clone(&shared.mailbox), |local| local.mailbox());
                    let now = Instant::now();
                    let mut state = shared.state.lock().unwrap();
                    if !state.open
                        || local_messaging
                            .as_ref()
                            .is_some_and(|local| !local.is_open())
                    {
                        SendStatus::Unavailable
                    } else if state.dedupe.contains(&envelope.request_id, now) {
                        SendStatus::Accepted
                    } else if !envelope.attachments.is_empty() {
                        match state.assembler.begin_transfer(
                            &envelope,
                            verified,
                            peer_identity,
                            now,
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
                            content_type: envelope.content_type,
                            attachments: Vec::new(),
                        };
                        let status = deliver_received(&target_mailbox, recipient, message);
                        if status == SendStatus::Accepted {
                            state.dedupe.record(request_id, now);
                            shared.notify.notify_one();
                            if let Some(local) = &local_messaging {
                                local.notify_arrival();
                            }
                        }
                        status
                    }
                }
            } else if let Some(local) = &local_messaging {
                if !shared.state.lock().unwrap().open {
                    SendStatus::Unavailable
                } else {
                    match local.discover().await {
                        Err(_) => SendStatus::Unavailable,
                        Ok(live) => {
                            let target = live
                                .into_iter()
                                .find(|desc| desc.session_id == envelope.recipient_session_id);
                            match target {
                                None => SendStatus::SessionChanged,
                                Some(target) => {
                                    let peer_machine = trusted_peer
                                        .machine
                                        .clone()
                                        .or_else(|| verified.machine.clone())
                                        .unwrap_or_default();
                                    let request_id = envelope.request_id.clone();
                                    let has_attachments = !envelope.attachments.is_empty();
                                    match local
                                        .forward_remote_envelope_with_metadata(
                                            &target,
                                            peer_machine,
                                            sender_name,
                                            sender_cwd,
                                            *envelope,
                                        )
                                        .await
                                    {
                                        Ok(status) => {
                                            if has_attachments
                                                && status == SendStatus::AwaitingAttachments
                                            {
                                                shared
                                                    .state
                                                    .lock()
                                                    .unwrap()
                                                    .forwarded_transfers
                                                    .insert(
                                                        request_id,
                                                        trusted_peer.install_public_key,
                                                        target,
                                                        Instant::now(),
                                                    );
                                            }
                                            status
                                        }
                                        Err(_) => SendStatus::Unavailable,
                                    }
                                }
                            }
                        }
                    }
                }
            } else {
                SendStatus::Unauthorized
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
            let forwarded_target = {
                let mut state = shared.state.lock().unwrap();
                if !state.open {
                    None
                } else {
                    state.forwarded_transfers.get(
                        &chunk.request_id,
                        &trusted_peer.install_public_key,
                        Instant::now(),
                    )
                }
            };
            let status = if let (Some(target), Some(local)) = (forwarded_target, &local_messaging) {
                let request_id = chunk.request_id.clone();
                match local.forward_remote_chunk(&target, *chunk).await {
                    Ok(status) => {
                        if status != SendStatus::AwaitingAttachments {
                            shared
                                .state
                                .lock()
                                .unwrap()
                                .forwarded_transfers
                                .remove(&request_id, &trusted_peer.install_public_key);
                        }
                        status
                    }
                    Err(_) => {
                        shared
                            .state
                            .lock()
                            .unwrap()
                            .forwarded_transfers
                            .remove(&request_id, &trusted_peer.install_public_key);
                        SendStatus::Unavailable
                    }
                }
            } else {
                let target_mailbox = local_messaging
                    .as_ref()
                    .map_or_else(|| Arc::clone(&shared.mailbox), |local| local.mailbox());
                let now = Instant::now();
                let request_id = chunk.request_id.clone();
                {
                    let mut state = shared.state.lock().unwrap();
                    if !state.open
                        || local_messaging
                            .as_ref()
                            .is_some_and(|local| !local.is_open())
                    {
                        SendStatus::Unavailable
                    } else if state.dedupe.contains(&chunk.request_id, now) {
                        SendStatus::Accepted
                    } else {
                        match state
                            .assembler
                            .accept_chunk_addressed(&chunk, &verified, now)
                        {
                            Ok(None) => SendStatus::AwaitingAttachments,
                            Ok(Some((recipient_agent, message))) => {
                                let persisted_paths: Vec<PathBuf> =
                                    message.attachments.iter().map(|a| a.path.clone()).collect();
                                let status = match AgentId::parse(&recipient_agent) {
                                    Some(recipient) => {
                                        deliver_received(&target_mailbox, recipient, message)
                                    }
                                    // A wire recipient that names no agent id reaches nobody.
                                    None => SendStatus::Unauthorized,
                                };
                                if status == SendStatus::Accepted {
                                    state.dedupe.record(request_id.clone(), now);
                                    shared.notify.notify_one();
                                    if let Some(local) = &local_messaging {
                                        local.notify_arrival();
                                    }
                                } else {
                                    cleanup_persisted_attachments(&persisted_paths);
                                }
                                status
                            }
                            Err(_) => SendStatus::Unauthorized,
                        }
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
