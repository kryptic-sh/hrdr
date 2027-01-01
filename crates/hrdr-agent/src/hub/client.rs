//! Outbound persistent Noise IK client connecting a `hrdr` session to `hrdr hub`.

use std::collections::{
    BTreeMap,
    VecDeque,
};
use std::sync::atomic::{
    AtomicU64,
    Ordering,
};
use std::sync::{
    Arc,
    Mutex,
};
use std::time::{
    Duration,
    Instant,
};

use tokio::net::TcpStream;
use tokio::sync::{
    mpsc,
    oneshot,
    watch,
};
use tokio::task::JoinHandle;
use tokio::time::{
    interval,
    sleep,
    timeout,
};

use super::protocol::{
    HUB_MAX_CHILDREN_PER_SESSION,
    HUB_PRODUCER_SEQ_MAX,
    HubChildRegistration,
    HubCommand,
    HubEvent,
    HubEventUpload,
    HubFrame,
    HubSessionRegistration,
    bound_hub_event,
    generate_hub_epoch,
    is_valid_child_id,
    noise_connect_to_hub,
    read_hub_frame_unbounded,
    validate_hub_child_registration,
    validate_hub_event_upload,
    validate_hub_registration,
    write_hub_frame,
};
use crate::config::HubConfig;
use crate::messaging::identity::{
    DEFAULT_CLOCK_SKEW_SECS,
    InstallKey,
    NOISE_KEY_LENGTH,
    RequestDedupe,
    fingerprint_from_bytes,
    unix_now_secs,
};
use crate::messaging::peers::{
    decode_ed25519_public_key,
    decode_noise_public_key,
};

/// Initial backoff delay after a failed hub connection attempt.
pub const HUB_RECONNECT_INITIAL_DELAY: Duration = Duration::from_secs(1);

/// Maximum backoff delay between hub reconnect attempts.
pub const HUB_RECONNECT_MAX_DELAY: Duration = Duration::from_secs(30);

/// Interval between outbound session heartbeats while connected.
pub const HUB_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);

/// Per-operation I/O deadline for TCP connect, Noise IK handshake, and writes.
pub const HUB_IO_DEADLINE: Duration = Duration::from_secs(10);

/// Maximum number of recent [`HubEventUpload`]s retained in the bounded outbox.
pub const HUB_REPLAY_CAPACITY: usize = 256;

/// Maximum serialized bytes retained in the bounded outbox.
pub const HUB_REPLAY_MAX_BYTES: usize = 4 * 1024 * 1024;

/// Capacity of the inbound verified-command channel.
pub const HUB_CLIENT_COMMAND_QUEUE_CAPACITY: usize = 32;

/// Capacity of the outbound command-ack channel.
pub const HUB_CLIENT_ACK_QUEUE_CAPACITY: usize = 64;

/// Parse a hub `HOST[:PORT]` or `HOST:port` target without DNS resolution.
///
/// The host must be a valid IPv4 literal, a bracketed IPv6 literal, or a
/// hostname: non-empty dot-separated labels of at most 63 ASCII characters each,
/// total host at most 253 bytes, characters `A-Z`, `a-z`, `0-9`, `-`, or `_`
/// (underscore is accepted for Docker service names), with no leading or
/// trailing hyphen in a label. Bracketed IPv6 hosts are normalized to their
/// compressed form and kept bracketed so `format!("{host}:{port}")` is a valid
/// address.
///
/// Rejects empty input, whitespace and control characters, URL schemes
/// (`://`), paths/queries/fragments, userinfo (`@`), malformed hosts or
/// unbracketed IPv6 literals, and non-numeric or out-of-range ports. Returns the
/// normalized host and an optional validated port (`1..=65535`); use
/// [`validate_hub_node_addr`] when the port is required.
pub fn parse_hub_host_port(raw: &str) -> Result<(String, Option<u16>), String> {
    if raw.is_empty() {
        return Err("must not be empty".to_string());
    }
    if raw.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("must not contain whitespace or control characters".to_string());
    }
    if raw.contains("://") {
        return Err("must be a bare \"host:port\" without a URL scheme (\"://\")".to_string());
    }
    if raw.contains('/') || raw.contains('?') || raw.contains('#') {
        return Err("must be a bare \"host:port\" with no path, query, or fragment".to_string());
    }
    if raw.contains('@') {
        return Err("must not include userinfo (\"@\")".to_string());
    }
    if let Some(rest) = raw.strip_prefix('[') {
        let Some(close) = rest.find(']') else {
            return Err("missing closing \"]\" for bracketed IPv6 address".to_string());
        };
        let inner = &rest[..close];
        let after = &rest[close + 1..];
        let ip = inner
            .parse::<std::net::Ipv6Addr>()
            .map_err(|_| format!("invalid bracketed IPv6 address {inner:?}"))?;
        let host = format!("[{ip}]");
        let port = match after {
            "" => None,
            _ => {
                let Some(port_raw) = after.strip_prefix(':') else {
                    return Err(
                        "unexpected characters after the bracketed IPv6 address".to_string()
                    );
                };
                Some(parse_hub_port(port_raw)?)
            }
        };
        return Ok((host, port));
    }
    if raw.contains('[') || raw.contains(']') {
        return Err("brackets are only valid around an IPv6 address".to_string());
    }
    let colon_count = raw.matches(':').count();
    if colon_count > 1 {
        return Err("bracket IPv6 addresses, e.g. \"[fd7a::1]:45850\"".to_string());
    }
    if colon_count == 1 {
        let (host, port_raw) = raw.split_once(':').expect("one colon");
        if host.is_empty() {
            return Err("host must not be empty".to_string());
        }
        validate_hub_host(host)?;
        let port = parse_hub_port(port_raw)?;
        Ok((host.to_string(), Some(port)))
    } else {
        validate_hub_host(raw)?;
        Ok((raw.to_string(), None))
    }
}

fn validate_hub_host(host: &str) -> Result<(), String> {
    if host.is_empty() {
        return Err("host must not be empty".to_string());
    }
    if host.len() > 253 {
        return Err(format!(
            "host {host:?} is too long ({} bytes, maximum 253)",
            host.len()
        ));
    }
    let labels: Vec<&str> = host.split('.').collect();
    // Treat four all-numeric labels as an IPv4 candidate so a malformed dotted
    // quad like `999.999.999.999` is reported as invalid IPv4, not a hostname.
    if labels.len() == 4
        && labels
            .iter()
            .all(|label| !label.is_empty() && label.bytes().all(|b| b.is_ascii_digit()))
    {
        return host
            .parse::<std::net::Ipv4Addr>()
            .map(|_| ())
            .map_err(|_| format!("host {host:?} is not a valid IPv4 address"));
    }
    for label in labels {
        if label.is_empty() {
            return Err(format!("host {host:?} contains an empty label"));
        }
        if label.len() > 63 {
            return Err(format!(
                "host {host:?} has a label longer than 63 characters"
            ));
        }
        if label.starts_with('-') || label.ends_with('-') {
            return Err(format!(
                "host {host:?} has a label starting or ending with a hyphen"
            ));
        }
        if !label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(format!(
                "host {host:?} contains an invalid character; expected ASCII letters, digits, '-', or '_'"
            ));
        }
    }
    Ok(())
}

fn parse_hub_port(raw: &str) -> Result<u16, String> {
    if raw.is_empty() {
        return Err("port must not be empty".to_string());
    }
    if !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("port {raw:?} must be numeric (1..=65535)"));
    }
    let parsed: u32 = raw
        .parse()
        .map_err(|_| format!("port {raw:?} is out of range (1..=65535)"))?;
    if parsed == 0 || parsed > u16::MAX as u32 {
        return Err(format!("port {raw:?} is out of range (1..=65535)"));
    }
    Ok(parsed as u16)
}

/// Validate a hub node address, requiring an explicit port.
///
/// Returns the normalized `host:port` string.
pub fn validate_hub_node_addr(raw: &str) -> Result<String, String> {
    let (host, port) = parse_hub_host_port(raw)?;
    let Some(port) = port else {
        return Err(
            "missing a port; expected \"host:port\" with port 1..=65535 (e.g. \"hub.tailnet.ts.net:9877\")"
                .to_string(),
        );
    };
    Ok(format!("{host}:{port}"))
}

/// Validated connection target and pinned identity for a remote `hrdr hub`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HubClientConfig {
    /// Hub Noise IK TCP address (`host:port`).
    pub addr: String,
    /// Pinned SHA-256 fingerprint (`sha256:<hex>`) of the hub's Ed25519 [`InstallKey`].
    pub hub_fingerprint: String,
    /// Base64-encoded 32-byte Ed25519 install public key of the hub.
    pub hub_public_key: String,
    /// Base64-encoded 32-byte X25519 Noise static public key of the hub.
    pub hub_noise_public_key: String,
}

impl HubClientConfig {
    /// Build a [`HubClientConfig`] directly from a hub's [`InstallKey`] (useful
    /// in tests and local pairing flows).
    pub fn for_install_key(addr: impl Into<String>, hub_key: &InstallKey) -> Self {
        Self {
            addr: addr.into(),
            hub_fingerprint: hub_key.fingerprint(),
            hub_public_key: hub_key.public_key_b64(),
            hub_noise_public_key: hub_key.noise_keypair().public_key_b64(),
        }
    }

    /// Resolve and validate a [`HubClientConfig`] from `[hub]` in `config.toml`.
    pub fn from_hub_config(cfg: &HubConfig) -> Result<Self, String> {
        let Some(raw) = cfg.addr.as_deref() else {
            return Err("hub.addr is not configured".to_string());
        };
        let addr = validate_hub_node_addr(raw)
            .map_err(|reason| format!("hub.addr = {raw:?} is invalid; {reason}"))?;
        let hub_public_key = cfg
            .public_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "hub.public_key is not configured".to_string())?
            .to_string();
        let hub_noise_public_key = cfg
            .noise_public_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "hub.noise_public_key is not configured".to_string())?
            .to_string();

        let pk_bytes = decode_ed25519_public_key(&hub_public_key)?;
        let _noise_bytes = decode_noise_public_key(&hub_noise_public_key)?;
        let derived_fp = fingerprint_from_bytes(&pk_bytes);

        if let Some(configured_fp) = cfg
            .fingerprint
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            && configured_fp != derived_fp
        {
            return Err(format!(
                "hub.fingerprint ({configured_fp}) does not match hub.public_key ({derived_fp})"
            ));
        }

        Ok(Self {
            addr,
            hub_fingerprint: derived_fp,
            hub_public_key,
            hub_noise_public_key,
        })
    }

    fn decode_and_verify_keys(&self) -> Result<[u8; NOISE_KEY_LENGTH], String> {
        let pk_bytes = decode_ed25519_public_key(&self.hub_public_key)?;
        let derived_fp = fingerprint_from_bytes(&pk_bytes);
        if derived_fp != self.hub_fingerprint {
            return Err(format!(
                "hub fingerprint mismatch: expected {}, public_key hashes to {}",
                self.hub_fingerprint, derived_fp
            ));
        }
        decode_noise_public_key(&self.hub_noise_public_key)
    }
}

/// Live connection state of a [`HubClientHandle`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HubConnectionStatus {
    Connecting,
    Connected,
    Reconnecting { attempt: u32, last_error: String },
    Disconnected,
}

impl HubConnectionStatus {
    pub fn summary(&self) -> String {
        match self {
            Self::Connecting => "connecting".to_string(),
            Self::Connected => "connected".to_string(),
            Self::Reconnecting {
                attempt,
                last_error,
            } => format!("reconnecting (attempt {attempt}: {last_error})"),
            Self::Disconnected => "disconnected".to_string(),
        }
    }
}

/// One queued `CommandAck` frame, with an optional notification fired after the
/// frame was written so a caller can safely tear the link down afterwards.
struct AckEnvelope {
    frame: HubFrame,
    flushed: Option<oneshot::Sender<()>>,
}

/// Connection-level events reported by the reader task to the main loop.
enum ReaderEvent {
    /// The hub accepted our registration; reset reconnect attempt and backoff.
    Accepted,
    /// The link ended (rejection or I/O error); reconnect with this reason.
    Ended(String),
}

/// Drain already-queued reader events after a local write error so a pending
/// registration rejection reason (or acceptance) is not lost behind the error.
fn drain_reader_events(
    rx: &mut mpsc::Receiver<ReaderEvent>,
    attempt: &mut u32,
    backoff: &mut Duration,
) -> Option<String> {
    loop {
        match rx.try_recv() {
            Ok(ReaderEvent::Accepted) => {
                *attempt = 0;
                *backoff = HUB_RECONNECT_INITIAL_DELAY;
            }
            Ok(ReaderEvent::Ended(reason)) => return Some(reason),
            Err(mpsc::error::TryRecvError::Empty)
            | Err(mpsc::error::TryRecvError::Disconnected) => return None,
        }
    }
}

/// A hub command whose Ed25519 signature, pinned hub fingerprint, timestamp,
/// `session_id`, and `request_id` uniqueness have all been verified.
///
/// The command is not acknowledged until the session calls [`Self::ack`].
/// Dropping it unacknowledged sends a failure [`HubFrame::CommandAck`], so the
/// hub never mistakes a dropped command for a successful one.
#[derive(Debug)]
pub struct VerifiedHubCommand {
    pub request_id: String,
    pub ts: u64,
    pub session_id: String,
    pub command: HubCommand,
    ack: Option<mpsc::Sender<AckEnvelope>>,
}

impl VerifiedHubCommand {
    /// Acknowledge this command with whether the session accepted and handled it.
    ///
    /// Consumes the command so it can be acknowledged at most once.
    pub fn ack(mut self, ok: bool, error: Option<String>) {
        let _ = self.send_ack(ok, error);
    }

    /// Acknowledge this command and return a future that resolves once the ack
    /// frame has been written to the hub connection (or the connection ended).
    ///
    /// For a command whose effect tears the connection down (e.g. `/remote-control
    /// off`), awaiting this before disconnecting lets the acknowledgement go out.
    pub fn ack_flushed(
        mut self,
        ok: bool,
        error: Option<String>,
    ) -> impl std::future::Future<Output = ()> + Send + 'static {
        let flushed = self.send_ack(ok, error);
        async move {
            if let Some(flushed) = flushed {
                let _ = flushed.await;
            }
        }
    }

    fn send_ack(&mut self, ok: bool, error: Option<String>) -> Option<oneshot::Receiver<()>> {
        let tx = self.ack.take()?;
        let (flushed_tx, flushed_rx) = oneshot::channel();
        let envelope = AckEnvelope {
            frame: HubFrame::CommandAck {
                request_id: std::mem::take(&mut self.request_id),
                ok,
                error,
            },
            flushed: Some(flushed_tx),
        };
        // A full ack queue drops this acknowledgement (and resolves any flush
        // waiter immediately); the hub's command-ack timeout handles the rest.
        if tx.try_send(envelope).is_err() {
            return None;
        }
        Some(flushed_rx)
    }
}

impl Drop for VerifiedHubCommand {
    fn drop(&mut self) {
        if self.ack.is_some() {
            let _ = self.send_ack(
                false,
                Some("command was dropped without acknowledgement".to_string()),
            );
        }
    }
}

/// One queued upload, already encoded as the `HubFrame::Event` frame it will be
/// sent as, so the byte total the outbox cap keeps is the length of what goes
/// on the wire and the flush encodes nothing a second time.
#[derive(Debug, Clone)]
struct PendingHubEvent {
    seq: u64,
    session_id: String,
    frame: Vec<u8>,
}

struct ClientOutbox {
    events: VecDeque<PendingHubEvent>,
    total_bytes: usize,
    dropped: u64,
    producer_epoch: String,
    next_seq: u64,
}

impl ClientOutbox {
    fn new() -> Self {
        Self {
            events: VecDeque::new(),
            total_bytes: 0,
            dropped: 0,
            producer_epoch: generate_hub_epoch(),
            next_seq: 1,
        }
    }
}

/// Counters describing a client's bounded outbox and connection churn.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HubClientMetrics {
    pub queued: u64,
    pub dropped: u64,
    pub truncated: u64,
    pub poison_skipped: u64,
    pub reconnect_attempts: u64,
    pub outbox_events: usize,
    pub outbox_bytes: usize,
}

struct SharedClientState {
    status: Mutex<HubConnectionStatus>,
    registration: Mutex<HubSessionRegistration>,
    children: Mutex<BTreeMap<String, HubChildRegistration>>,
    outbox: Mutex<ClientOutbox>,
    revision: watch::Sender<u64>,
    queued: AtomicU64,
    truncated: AtomicU64,
    poison_skipped: AtomicU64,
    reconnect_attempts: AtomicU64,
}

impl SharedClientState {
    fn new(registration: HubSessionRegistration) -> Self {
        let (revision, _) = watch::channel(0u64);
        Self {
            status: Mutex::new(HubConnectionStatus::Connecting),
            registration: Mutex::new(registration),
            children: Mutex::new(BTreeMap::new()),
            outbox: Mutex::new(ClientOutbox::new()),
            revision,
            queued: AtomicU64::new(0),
            truncated: AtomicU64::new(0),
            poison_skipped: AtomicU64::new(0),
            reconnect_attempts: AtomicU64::new(0),
        }
    }

    fn notify_revision(&self) {
        self.revision.send_modify(|rev| *rev = rev.wrapping_add(1));
    }

    fn metrics(&self) -> HubClientMetrics {
        let outbox = self.outbox.lock().unwrap();
        HubClientMetrics {
            queued: self.queued.load(Ordering::Relaxed),
            dropped: outbox.dropped,
            truncated: self.truncated.load(Ordering::Relaxed),
            poison_skipped: self.poison_skipped.load(Ordering::Relaxed),
            reconnect_attempts: self.reconnect_attempts.load(Ordering::Relaxed),
            outbox_events: outbox.events.len(),
            outbox_bytes: outbox.total_bytes,
        }
    }
}

/// Factory namespace for starting an outbound hub client task.
pub struct HubClient;

impl HubClient {
    /// Start a persistent outbound Noise IK connection to the configured hub
    /// with no initial child sessions.
    ///
    /// Use [`Self::start_with_children`] instead when restoring retained child
    /// sessions after a reconnect or on a fresh handle: a post-start
    /// [`HubClientHandle::register_child`] is a live update and the initial
    /// `ChildSyncComplete` may already have pruned detached records.
    ///
    /// The returned [`HubClientHandle`] owns the background task and cleanly
    /// terminates it when dropped.
    pub fn start(
        install_key: InstallKey,
        config: HubClientConfig,
        initial_registration: HubSessionRegistration,
    ) -> HubClientHandle {
        Self::start_with_children(
            install_key,
            config,
            initial_registration,
            std::iter::empty::<HubChildRegistration>(),
        )
    }

    /// Start a persistent outbound Noise IK connection with initial child
    /// sessions populated atomically before the client task is spawned.
    ///
    /// Initial children go through the normal validation and per-session cap
    /// path and are included in the connection's first child sync batch before
    /// `ChildSyncComplete`, so retained child records are reattached before the
    /// hub prunes detached records. Invalid or over-cap entries are ignored.
    pub fn start_with_children(
        install_key: InstallKey,
        config: HubClientConfig,
        initial_registration: HubSessionRegistration,
        initial_children: impl IntoIterator<Item = HubChildRegistration>,
    ) -> HubClientHandle {
        let shared = Arc::new(SharedClientState::new(initial_registration));
        for child in initial_children {
            register_child_state(&shared, child);
        }
        let (cmd_tx, cmd_rx) = mpsc::channel(HUB_CLIENT_COMMAND_QUEUE_CAPACITY);

        let task_shared = Arc::clone(&shared);
        let task_config = config.clone();
        let task = tokio::spawn(async move {
            run_client_loop(install_key, task_config, task_shared, cmd_tx).await;
        });

        HubClientHandle {
            config,
            shared,
            commands: Some(cmd_rx),
            task,
        }
    }
}

/// Handle to a running outbound [`HubClient`] task.
pub struct HubClientHandle {
    config: HubClientConfig,
    shared: Arc<SharedClientState>,
    commands: Option<mpsc::Receiver<VerifiedHubCommand>>,
    task: JoinHandle<()>,
}

impl HubClientHandle {
    /// Target hub configuration (`addr`, pinned `hub_fingerprint`, keys).
    pub fn config(&self) -> &HubClientConfig {
        &self.config
    }

    /// Queue a live [`HubEvent`] for delivery to the hub.
    ///
    /// Event bounding and the session snapshot happen first; sequence
    /// allocation and enqueue are atomic under one lock so concurrent callers
    /// cannot enqueue a higher sequence ahead of a lower one and create a
    /// spurious hub-visible gap.
    pub fn send_event(&self, event: HubEvent) {
        let _ = enqueue_event(&self.shared, event);
    }

    /// Update the session metadata snapshot and publish it to the hub.
    ///
    /// Invalid registrations (over the protocol metadata bounds) are ignored so
    /// oversized metadata is never stored or sent.
    pub fn update_registration(&self, reg: HubSessionRegistration) {
        update_registration_state(&self.shared, reg);
    }

    /// Register or update a view-only child session under the current parent.
    ///
    /// This is a live update after the client has started. To restore retained
    /// children after a reconnect or on a fresh [`HubClient`] handle, pass them
    /// to [`HubClient::start_with_children`] so they are in the initial sync
    /// batch before `ChildSyncComplete`; a post-start registration may arrive
    /// after the hub has already pruned detached records. Invalid
    /// registrations and registrations beyond the per-session child cap are
    /// ignored.
    pub fn register_child(&self, registration: HubChildRegistration) {
        register_child_state(&self.shared, registration);
    }

    /// Retire a previously registered child session (no-op when unknown).
    pub fn retire_child(&self, child_id: &str) {
        retire_child_state(&self.shared, child_id);
    }

    /// Queue a live event for a registered child session.
    ///
    /// Child uploads carry the parent `session_id`, producer epoch and
    /// sequence stream, tagged with `child_id`; invalid or unregistered ids are
    /// ignored.
    pub fn send_child_event(&self, child_id: &str, event: HubEvent) {
        let _ = enqueue_child_event(&self.shared, child_id, event);
    }

    /// Current bounded outbox and connection counters.
    pub fn metrics(&self) -> HubClientMetrics {
        self.shared.metrics()
    }

    /// Current connection state of the outbound hub link.
    pub fn status(&self) -> HubConnectionStatus {
        self.shared.status.lock().unwrap().clone()
    }

    /// Take ownership of the inbound verified-command receiver (e.g. to bridge
    /// into a frontend event loop).
    pub fn take_commands(&mut self) -> Option<mpsc::Receiver<VerifiedHubCommand>> {
        self.commands.take()
    }

    /// Receive the next verified command directly (when [`Self::take_commands`]
    /// has not been called).
    pub async fn recv_command(&mut self) -> Option<VerifiedHubCommand> {
        match self.commands.as_mut() {
            Some(rx) => rx.recv().await,
            None => None,
        }
    }
}

impl Drop for HubClientHandle {
    fn drop(&mut self) {
        self.task.abort();
        *self.shared.status.lock().unwrap() = HubConnectionStatus::Disconnected;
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

/// Whether a frame write failed locally (serialization or frame-size limit)
/// before touching the socket, so only the offending event is unpublishable.
fn is_local_frame_error(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::InvalidData | std::io::ErrorKind::InvalidInput
    )
}

fn note_reconnect(shared: &SharedClientState, attempt: &mut u32, error: impl Into<String>) {
    *attempt = attempt.saturating_add(1);
    shared.reconnect_attempts.fetch_add(1, Ordering::Relaxed);
    *shared.status.lock().unwrap() = HubConnectionStatus::Reconnecting {
        attempt: *attempt,
        last_error: error.into(),
    };
}

struct OutboxSnapshot {
    registration: HubSessionRegistration,
    children: BTreeMap<String, HubChildRegistration>,
    producer_epoch: String,
    producer_epoch_changed: bool,
    events: Vec<PendingHubEvent>,
    has_more: bool,
}

/// Capture the registration, children, producer epoch, and next outbox batch
/// as one atomic snapshot under the registration -> children -> outbox lock
/// order, so a child registration or event can never be written ahead of the
/// `Register` that names its session and epoch. When the producer epoch changed,
/// the sequence cursor restarts at 1.
fn outbox_snapshot(
    shared: &SharedClientState,
    last_sent_seq: u64,
    last_sent_producer_epoch: Option<&str>,
    limit: usize,
) -> OutboxSnapshot {
    let registration = shared.registration.lock().unwrap();
    let children = shared.children.lock().unwrap();
    let outbox = shared.outbox.lock().unwrap();
    let producer_epoch_changed = last_sent_producer_epoch != Some(outbox.producer_epoch.as_str());
    let after_seq = if producer_epoch_changed {
        0
    } else {
        last_sent_seq
    };
    let mut events = Vec::new();
    let mut has_more = false;
    for pending in outbox
        .events
        .iter()
        .filter(|pending| pending.seq > after_seq)
    {
        if events.len() >= limit {
            has_more = true;
            break;
        }
        events.push(pending.clone());
    }
    OutboxSnapshot {
        registration: registration.clone(),
        children: children.clone(),
        producer_epoch: outbox.producer_epoch.clone(),
        producer_epoch_changed,
        events,
        has_more,
    }
}

/// Remove one unpublishable poison event and count it while holding the outbox
/// lock so `metrics()` observes the removal and counter atomically together.
fn skip_poison_event(shared: &SharedClientState, seq: u64) {
    let mut outbox = shared.outbox.lock().unwrap();
    if let Some(pos) = outbox.events.iter().position(|pending| pending.seq == seq)
        && let Some(removed) = outbox.events.remove(pos)
    {
        outbox.total_bytes = outbox.total_bytes.saturating_sub(removed.frame.len());
    }
    shared.poison_skipped.fetch_add(1, Ordering::Relaxed);
}

/// Maximum number of outbox events written per select pass before returning to
/// the connected select so command acks and heartbeats can interleave.
const HUB_CLIENT_FLUSH_BATCH_MAX_EVENTS: usize = 8;

/// Maximum time one flush pass may spend writing events before returning to
/// the connected select.
const HUB_CLIENT_FLUSH_BATCH_MAX_DURATION: Duration = Duration::from_millis(100);

/// Write a snapshot batch of retained outbox events, advancing the cursor past
/// each one. Returns `true` when the time budget ran out before the batch was
/// finished. A frame that cannot be written locally (over `HUB_FRAME_MAX_BYTES`)
/// skips only that poison event; I/O and timeout failures abort the write with
/// an error.
async fn flush_outbox(
    writer: &mut super::protocol::HubNoiseWriter,
    shared: &SharedClientState,
    pending: Vec<PendingHubEvent>,
    last_sent_seq: &mut u64,
) -> Result<bool, String> {
    let started = Instant::now();
    let mut timed_out = false;
    for event in pending {
        if started.elapsed() >= HUB_CLIENT_FLUSH_BATCH_MAX_DURATION {
            timed_out = true;
            break;
        }
        let seq = event.seq;
        match writer.write_bytes(&event.frame, HUB_IO_DEADLINE).await {
            Ok(()) => {
                *last_sent_seq = seq;
            }
            Err(err) if is_local_frame_error(&err) => {
                skip_poison_event(shared, seq);
                *last_sent_seq = seq;
            }
            Err(err) => return Err(err.to_string()),
        }
    }
    Ok(timed_out)
}

/// Send child retirements and registrations so the hub's child view matches
/// `children`, updating `last_sent_children` only after each successful write.
///
/// With `force_register` every current child is (re)sent even when unchanged:
/// a new hub connection has a new connection id and the hub keeps previous
/// child records detached until `register_child` reattaches them on the new
/// link, so each retained child must be re-registered before its replayed
/// events.
async fn sync_children(
    writer: &mut super::protocol::HubNoiseWriter,
    last_sent_children: &mut BTreeMap<String, HubChildRegistration>,
    children: &BTreeMap<String, HubChildRegistration>,
    force_register: bool,
) -> Result<(), String> {
    let retired: Vec<String> = last_sent_children
        .keys()
        .filter(|child_id| !children.contains_key(*child_id))
        .cloned()
        .collect();
    for child_id in retired {
        write_hub_frame(
            writer,
            &HubFrame::ChildRetire {
                child_id: child_id.clone(),
            },
            HUB_IO_DEADLINE,
        )
        .await
        .map_err(|err| err.to_string())?;
        last_sent_children.remove(&child_id);
    }
    for (child_id, registration) in children {
        if !force_register && last_sent_children.get(child_id) == Some(registration) {
            continue;
        }
        write_hub_frame(
            writer,
            &HubFrame::ChildRegister(registration.clone()),
            HUB_IO_DEADLINE,
        )
        .await
        .map_err(|err| err.to_string())?;
        last_sent_children.insert(child_id.clone(), registration.clone());
    }
    Ok(())
}

async fn run_client_loop(
    install_key: InstallKey,
    config: HubClientConfig,
    shared: Arc<SharedClientState>,
    cmd_tx: mpsc::Sender<VerifiedHubCommand>,
) {
    let mut revision_rx = shared.revision.subscribe();
    let mut attempt: u32 = 0;
    let hub_noise_pk = match config.decode_and_verify_keys() {
        Ok(pk) => pk,
        Err(err) => {
            note_reconnect(&shared, &mut attempt, err);
            return;
        }
    };
    if let Err(err) = validate_hub_registration(&shared.registration.lock().unwrap()) {
        note_reconnect(
            &shared,
            &mut attempt,
            format!("invalid hub registration: {err}"),
        );
        return;
    }

    let local_noise = install_key.noise_keypair();
    let mut dedupe = RequestDedupe::default();
    let mut backoff = HUB_RECONNECT_INITIAL_DELAY;
    let mut last_sent_children: BTreeMap<String, HubChildRegistration> = BTreeMap::new();
    let mut last_children_producer_epoch: Option<String> = None;

    loop {
        if attempt == 0 {
            *shared.status.lock().unwrap() = HubConnectionStatus::Connecting;
        }

        let connect_res = async {
            let tcp = timeout(HUB_IO_DEADLINE, TcpStream::connect(&config.addr))
                .await
                .map_err(|_| {
                    std::io::Error::new(std::io::ErrorKind::TimedOut, "connect timeout")
                })??;
            let _ = tcp.set_nodelay(true);
            noise_connect_to_hub(tcp, &local_noise, &hub_noise_pk, HUB_IO_DEADLINE).await
        }
        .await;

        let noise_stream = match connect_res {
            Ok(s) => s,
            Err(err) => {
                note_reconnect(&shared, &mut attempt, err.to_string());
                // Events queued while offline stay in the bounded outbox and
                // are replayed on the next successful connection.
                sleep(backoff).await;
                backoff = (backoff.saturating_mul(2)).min(HUB_RECONNECT_MAX_DELAY);
                continue;
            }
        };

        let (mut reader, mut writer) = noise_stream.into_split();

        // Send initial registration. The reader is spawned before any retained
        // outbox is flushed so an early `RegisterRejected` is observed even
        // when the outbox is non-empty instead of being lost to a write error.
        let (initial_reg, initial_producer_epoch) = {
            let reg = shared.registration.lock().unwrap();
            let outbox = shared.outbox.lock().unwrap();
            (reg.clone(), outbox.producer_epoch.clone())
        };
        if let Err(err) = write_hub_frame(
            &mut writer,
            &HubFrame::Register(initial_reg.clone()),
            HUB_IO_DEADLINE,
        )
        .await
        {
            note_reconnect(&shared, &mut attempt, err.to_string());
            sleep(backoff).await;
            backoff = (backoff.saturating_mul(2)).min(HUB_RECONNECT_MAX_DELAY);
            continue;
        }
        let mut last_sent_registration = Some(initial_reg);
        if last_children_producer_epoch.as_deref() != Some(initial_producer_epoch.as_str()) {
            last_sent_children.clear();
            last_children_producer_epoch = Some(initial_producer_epoch.clone());
        }
        // A new connection starts with a new hub connection id: the hub keeps
        // prior child records detached/offline until `register_child`
        // reattaches them on this connection, so every retained child must be
        // re-registered on this link before any child event is replayed.
        // Retirements still use the retained tracking to cover children retired
        // while offline.
        let mut force_reregister_children = true;
        let mut last_sent_producer_epoch = Some(initial_producer_epoch);
        let mut last_sent_seq = 0u64;

        // Spawn dedicated reader task so `read_hub_frame_unbounded` is never
        // cancelled mid-frame by outbound writes or heartbeats.
        let (ack_tx, mut ack_rx) = mpsc::channel::<AckEnvelope>(HUB_CLIENT_ACK_QUEUE_CAPACITY);
        let (reader_event_tx, mut reader_event_rx) = mpsc::channel::<ReaderEvent>(2);
        let reader_shared = Arc::clone(&shared);
        let expected_fp = config.hub_fingerprint.clone();
        let reader_cmd_tx = cmd_tx.clone();
        // Move `dedupe` into the reader task and recover it when the connection ends
        // so deduplication persists across reconnects.
        let dedupe_mutex = Arc::new(Mutex::new(dedupe));
        let reader_dedupe = Arc::clone(&dedupe_mutex);

        let mut reader_guard = AbortTaskOnDrop(Some(tokio::spawn(async move {
            let mut accepted = false;
            loop {
                let frame = match read_hub_frame_unbounded(&mut reader).await {
                    Ok(f) => f,
                    Err(err) => {
                        let _ = reader_event_tx
                            .send(ReaderEvent::Ended(err.to_string()))
                            .await;
                        break;
                    }
                };
                match frame {
                    HubFrame::RegisterAccepted => {
                        if !accepted {
                            accepted = true;
                            if reader_event_tx.send(ReaderEvent::Accepted).await.is_err() {
                                break;
                            }
                        }
                    }
                    HubFrame::RegisterRejected { reason } => {
                        let _ = reader_event_tx.send(ReaderEvent::Ended(reason)).await;
                        break;
                    }
                    HubFrame::Command(signed) => {
                        let req_id = signed.request_id.clone();
                        let current_session = reader_shared
                            .registration
                            .lock()
                            .unwrap()
                            .session_id
                            .clone();
                        let verification = signed
                            .verify(&expected_fp, DEFAULT_CLOCK_SKEW_SECS)
                            .map_err(|e| e.to_string())
                            .and_then(|()| {
                                if signed.session_id != current_session {
                                    Err(format!(
                                        "session_id mismatch: expected {current_session}, got {}",
                                        signed.session_id
                                    ))
                                } else {
                                    Ok(())
                                }
                            });

                        match verification {
                            Ok(()) => {
                                let now = Instant::now();
                                let is_dup = {
                                    let mut guard = reader_dedupe.lock().unwrap();
                                    if guard.contains(&signed.request_id, now) {
                                        true
                                    } else {
                                        guard.record(signed.request_id.clone(), now);
                                        false
                                    }
                                };
                                if is_dup {
                                    let _ = ack_tx.try_send(AckEnvelope {
                                        frame: HubFrame::CommandAck {
                                            request_id: req_id,
                                            ok: false,
                                            error: Some("duplicate request_id".to_string()),
                                        },
                                        flushed: None,
                                    });
                                } else {
                                    let command = VerifiedHubCommand {
                                        request_id: signed.request_id,
                                        ts: signed.ts,
                                        session_id: signed.session_id,
                                        command: signed.command,
                                        ack: Some(ack_tx.clone()),
                                    };
                                    match reader_cmd_tx.try_send(command) {
                                        Ok(()) => {}
                                        Err(mpsc::error::TrySendError::Full(command)) => {
                                            command.ack(
                                                false,
                                                Some("session command queue is full".to_string()),
                                            );
                                        }
                                        Err(mpsc::error::TrySendError::Closed(command)) => {
                                            drop(command);
                                        }
                                    }
                                }
                            }
                            Err(err) => {
                                let _ = ack_tx.try_send(AckEnvelope {
                                    frame: HubFrame::CommandAck {
                                        request_id: req_id,
                                        ok: false,
                                        error: Some(err),
                                    },
                                    flushed: None,
                                });
                            }
                        }
                    }
                    HubFrame::Register(_)
                    | HubFrame::Heartbeat { .. }
                    | HubFrame::Event(_)
                    | HubFrame::CommandAck { .. }
                    | HubFrame::ChildRegister(_)
                    | HubFrame::ChildRetire { .. }
                    | HubFrame::ChildSyncComplete => {}
                }
            }
        })));

        // Connection established; `Connected` and the attempt/backoff reset
        // happen only when the hub's `RegisterAccepted` frame confirms the
        // registration succeeded.
        let mut heartbeat = interval(HUB_HEARTBEAT_INTERVAL);
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // First tick fires immediately; skip it since we just sent Register.
        heartbeat.tick().await;
        let mut outbox_dirty = true;

        let disconnect_reason: Option<String> = loop {
            tokio::select! {
                biased;
                event = reader_event_rx.recv() => match event {
                    Some(ReaderEvent::Accepted) => {
                        attempt = 0;
                        backoff = HUB_RECONNECT_INITIAL_DELAY;
                        *shared.status.lock().unwrap() = HubConnectionStatus::Connected;
                    }
                    Some(ReaderEvent::Ended(reason)) => break Some(reason),
                    None => break Some("hub reader closed".to_string()),
                },
                ack = ack_rx.recv() => {
                    let Some(ack) = ack else {
                        break Some("ack channel closed".to_string());
                    };
                    match write_hub_frame(&mut writer, &ack.frame, HUB_IO_DEADLINE).await {
                        Ok(()) => {
                            if let Some(flushed) = ack.flushed {
                                let _ = flushed.send(());
                            }
                        }
                        Err(err) => {
                            break Some(
                                drain_reader_events(&mut reader_event_rx, &mut attempt, &mut backoff)
                                    .unwrap_or_else(|| err.to_string()),
                            );
                        }
                    }
                }
                _ = heartbeat.tick() => {
                    let (session_id, run_state) = {
                        let reg = shared.registration.lock().unwrap();
                        (reg.session_id.clone(), reg.run_state)
                    };
                    let hb = HubFrame::Heartbeat {
                        session_id,
                        run_state,
                        ts: unix_now_secs(),
                    };
                    if let Err(err) = write_hub_frame(&mut writer, &hb, HUB_IO_DEADLINE).await {
                        break Some(
                            drain_reader_events(&mut reader_event_rx, &mut attempt, &mut backoff)
                                .unwrap_or_else(|| err.to_string()),
                        );
                    }
                }
                _ = async {
                    if outbox_dirty {
                        std::future::ready(()).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    let snapshot = outbox_snapshot(
                        &shared,
                        last_sent_seq,
                        last_sent_producer_epoch.as_deref(),
                        HUB_CLIENT_FLUSH_BATCH_MAX_EVENTS,
                    );
                    let registration_changed =
                        last_sent_registration.as_ref() != Some(&snapshot.registration);
                    if registration_changed || snapshot.producer_epoch_changed {
                        if let Err(err) = write_hub_frame(
                            &mut writer,
                            &HubFrame::Register(snapshot.registration.clone()),
                            HUB_IO_DEADLINE,
                        )
                        .await
                        {
                            break Some(
                                drain_reader_events(
                                    &mut reader_event_rx,
                                    &mut attempt,
                                    &mut backoff,
                                )
                                .unwrap_or_else(|| err.to_string()),
                            );
                        }
                        if snapshot.producer_epoch_changed {
                            // The producer epoch and sequence reset for the new
                            // session; replay the new session's events from 1.
                            last_sent_seq = 0;
                            last_sent_producer_epoch = Some(snapshot.producer_epoch.clone());
                            last_sent_children.clear();
                            last_children_producer_epoch = Some(snapshot.producer_epoch);
                        }
                        last_sent_registration = Some(snapshot.registration);
                    }
                    if let Err(err) = sync_children(
                        &mut writer,
                        &mut last_sent_children,
                        &snapshot.children,
                        force_reregister_children,
                    )
                    .await
                    {
                        break Some(
                            drain_reader_events(&mut reader_event_rx, &mut attempt, &mut backoff)
                                .unwrap_or(err),
                        );
                    }
                    if force_reregister_children {
                        if let Err(err) = write_hub_frame(
                            &mut writer,
                            &HubFrame::ChildSyncComplete,
                            HUB_IO_DEADLINE,
                        )
                        .await
                        {
                            break Some(
                                drain_reader_events(
                                    &mut reader_event_rx,
                                    &mut attempt,
                                    &mut backoff,
                                )
                                .unwrap_or_else(|| err.to_string()),
                            );
                        }
                        force_reregister_children = false;
                    }
                    let snapshot_has_more = snapshot.has_more;
                    match flush_outbox(
                        &mut writer,
                        &shared,
                        snapshot.events,
                        &mut last_sent_seq,
                    )
                    .await
                    {
                        Ok(timed_out) => outbox_dirty = snapshot_has_more || timed_out,
                        Err(err) => {
                            break Some(
                                drain_reader_events(&mut reader_event_rx, &mut attempt, &mut backoff)
                                    .unwrap_or(err),
                            );
                        }
                    }
                }
                changed = revision_rx.changed() => {
                    if changed.is_err() {
                        break None;
                    }
                    outbox_dirty = true;
                }
            }
        };

        if let Some(reader_task) = reader_guard.0.take() {
            reader_task.abort();
            let _ = reader_task.await;
        }
        // Connection is over: resolve any queued ack-flush waiters now rather
        // than holding them through the reconnect backoff, and close the ack
        // channel so later acks fail immediately too.
        drain_ack_envelopes(&mut ack_rx);
        drop(ack_rx);
        dedupe = match Arc::try_unwrap(dedupe_mutex) {
            Ok(mutex) => mutex.into_inner().unwrap(),
            Err(_) => RequestDedupe::default(),
        };

        let Some(reason) = disconnect_reason else {
            *shared.status.lock().unwrap() = HubConnectionStatus::Disconnected;
            return;
        };

        note_reconnect(&shared, &mut attempt, reason);
        sleep(backoff).await;
        backoff = (backoff.saturating_mul(2)).min(HUB_RECONNECT_MAX_DELAY);
    }
}

/// Validate and store a registration snapshot, resetting the producer epoch and
/// sequence and dropping queued events that belonged to a previous session.
fn update_registration_state(shared: &SharedClientState, reg: HubSessionRegistration) {
    if validate_hub_registration(&reg).is_err() {
        return;
    }
    let mut registration = shared.registration.lock().unwrap();
    if *registration == reg {
        return;
    }
    let session_changed = registration.session_id != reg.session_id;
    *registration = reg;
    if session_changed {
        let new_session_id = registration.session_id.clone();
        let mut children = shared.children.lock().unwrap();
        children.clear();
        let mut outbox = shared.outbox.lock().unwrap();
        outbox.producer_epoch = generate_hub_epoch();
        outbox.next_seq = 1;
        let mut freed_bytes = 0usize;
        let mut pruned = 0u64;
        outbox.events.retain(|pending| {
            if pending.session_id == new_session_id {
                true
            } else {
                freed_bytes = freed_bytes.saturating_add(pending.frame.len());
                pruned += 1;
                false
            }
        });
        outbox.total_bytes = outbox.total_bytes.saturating_sub(freed_bytes);
        outbox.dropped = outbox.dropped.saturating_add(pruned);
        drop(outbox);
        drop(children);
    }
    drop(registration);
    shared.notify_revision();
}

fn register_child_state(shared: &SharedClientState, registration: HubChildRegistration) {
    if validate_hub_child_registration(&registration).is_err() {
        return;
    }
    let _registration = shared.registration.lock().unwrap();
    let mut children = shared.children.lock().unwrap();
    let exists = children.contains_key(&registration.child_id);
    if !exists && children.len() >= HUB_MAX_CHILDREN_PER_SESSION {
        return;
    }
    let changed = children.get(&registration.child_id) != Some(&registration);
    if changed {
        children.insert(registration.child_id.clone(), registration);
    }
    drop(children);
    drop(_registration);
    if changed {
        shared.notify_revision();
    }
}

fn retire_child_state(shared: &SharedClientState, child_id: &str) {
    if !is_valid_child_id(child_id) {
        return;
    }
    let _registration = shared.registration.lock().unwrap();
    let mut children = shared.children.lock().unwrap();
    let removed = children.remove(child_id).is_some();
    drop(children);
    drop(_registration);
    if removed {
        shared.notify_revision();
    }
}

/// Bound and enqueue one event with an atomically allocated producer sequence.
///
/// The registration lock is held across the outbox enqueue (registration ->
/// outbox lock order), so the session id, producer epoch, and sequence are read
/// as one consistent snapshot even when a concurrent registration update swaps
/// sessions.
fn enqueue_event(shared: &SharedClientState, event: HubEvent) -> bool {
    enqueue_upload_event(shared, event, None)
}

fn enqueue_child_event(shared: &SharedClientState, child_id: &str, event: HubEvent) -> bool {
    if !is_valid_child_id(child_id) {
        return false;
    }
    enqueue_upload_event(shared, event, Some(child_id.to_string()))
}

fn enqueue_upload_event(
    shared: &SharedClientState,
    event: HubEvent,
    child_id: Option<String>,
) -> bool {
    let (event, truncated) = bound_hub_event(event);
    let registration = shared.registration.lock().unwrap();
    let children = child_id.as_ref().map(|_| shared.children.lock().unwrap());
    if let Some(child_id) = &child_id
        && !children
            .as_ref()
            .is_some_and(|children| children.contains_key(child_id))
    {
        return false;
    }
    let session_id = registration.session_id.clone();
    let mut outbox = shared.outbox.lock().unwrap();
    let seq = outbox.next_seq;
    if seq > HUB_PRODUCER_SEQ_MAX {
        return false;
    }
    let upload = HubEventUpload {
        seq,
        ts: unix_now_secs(),
        session_id: session_id.clone(),
        producer_epoch: outbox.producer_epoch.clone(),
        event,
        child_id,
        truncated,
    };
    if validate_hub_event_upload(&upload).is_err() {
        return false;
    }
    let Ok(frame) = serde_json::to_vec(&HubFrame::Event(upload)) else {
        return false;
    };
    let bytes = frame.len();
    outbox.events.push_back(PendingHubEvent {
        seq,
        session_id,
        frame,
    });
    outbox.total_bytes = outbox.total_bytes.saturating_add(bytes);
    outbox.next_seq = seq + 1;
    while outbox.events.len() > HUB_REPLAY_CAPACITY || outbox.total_bytes > HUB_REPLAY_MAX_BYTES {
        let Some(oldest) = outbox.events.pop_front() else {
            break;
        };
        outbox.total_bytes = outbox.total_bytes.saturating_sub(oldest.frame.len());
        outbox.dropped = outbox.dropped.saturating_add(1);
    }
    shared.queued.fetch_add(1, Ordering::Relaxed);
    if truncated {
        shared.truncated.fetch_add(1, Ordering::Relaxed);
    }
    drop(outbox);
    drop(children);
    drop(registration);
    shared.notify_revision();
    true
}

/// Drop every queued acknowledgement envelope, resolving any `ack_flushed`
/// waiters immediately when the connection ends.
fn drain_ack_envelopes(ack_rx: &mut mpsc::Receiver<AckEnvelope>) {
    while let Ok(ack) = ack_rx.try_recv() {
        drop(ack);
    }
}

#[cfg(test)]
mod tests;
