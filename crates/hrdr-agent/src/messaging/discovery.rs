//! Two-source remote peer discovery: configured candidate probing and
//! best-effort LAN/VLAN UDP presence broadcasts.
//!
//! Discovery never implies trust:
//! - Paired `[[peers]]` entries are probed over TCP + Noise IK mutual
//!   authentication (`NetworkTransport::probe`); an auth or key failure marks
//!   the peer offline with a diagnostic reason and never downgrades.
//! - Unpaired configured candidates and UDP-announced peers appear in the
//!   in-memory [`CandidateList`] for the current run only — never persisted to
//!   `config.toml`, never auto-trusted, and never exposing session rows until
//!   explicitly paired.

use std::collections::{
    HashMap,
    HashSet,
};
use std::io;
use std::net::{
    IpAddr,
    Ipv4Addr,
    SocketAddr,
};
use std::sync::{
    Arc,
    Mutex,
};
use std::time::{
    Duration,
    Instant,
};

use ed25519_dalek::PUBLIC_KEY_LENGTH;
use futures_util::StreamExt as _;
use serde::{
    Deserialize,
    Serialize,
};
use tokio::net::{
    TcpStream,
    UdpSocket,
};
use tokio::sync::{
    Notify,
    oneshot,
};
use tokio::task::JoinHandle;
use tokio::time::timeout;

use super::identity::{
    InstallKey,
    NOISE_KEY_LENGTH,
    fingerprint_from_bytes,
};
use super::network::{
    NetworkSessionInfo,
    NetworkTransport,
};
use super::peers::{
    PairingCandidate,
    PeerConfig,
    decode_ed25519_public_key,
    decode_noise_public_key,
    is_valid_peer_name,
};
use super::protocol::{
    DEADLINE,
    SendStatus,
};

/// Wire version for UDP presence beacons.
pub const PRESENCE_PROTOCOL_VERSION: u32 = 1;

/// Default UDP port for best-effort LAN/VLAN presence broadcasts.
pub const DEFAULT_PRESENCE_PORT: u16 = 45845;

/// Maximum serialized byte size of a [`PresenceBeacon`] UDP datagram.
pub const PRESENCE_BEACON_MAX_BYTES: usize = 1024;

/// Maximum length in bytes of a peer name carried in a [`PresenceBeacon`].
const PRESENCE_NAME_MAX_BYTES: usize = 128;

/// Default interval between periodic presence announcements.
pub const DEFAULT_PRESENCE_INTERVAL: Duration = Duration::from_secs(5);

/// Default time-to-live for an in-memory UDP-discovered peer before expiry.
pub const DEFAULT_PRESENCE_TTL: Duration = Duration::from_secs(30);

/// Maximum number of in-memory discovered candidates kept by [`CandidateList`].
pub const DISCOVERY_CANDIDATE_CAPACITY: usize = 128;

/// Maximum concurrent peer probes executed during one discovery pass.
pub const DISCOVERY_PROBE_CONCURRENCY: usize = 8;

/// Default per-peer probe deadline.
pub const DISCOVERY_PROBE_DEADLINE: Duration = DEADLINE;

/// Best-effort UDP presence announcement broadcast on local networks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PresenceBeacon {
    pub version: u32,
    pub name: String,
    pub tcp_port: u16,
    pub public_key: String,
    pub noise_public_key: String,
}

impl PresenceBeacon {
    /// Construct a presence beacon for this install's identity and TCP port.
    pub fn new(name: impl Into<String>, tcp_port: u16, install_key: &InstallKey) -> Self {
        Self {
            version: PRESENCE_PROTOCOL_VERSION,
            name: name.into(),
            tcp_port,
            public_key: install_key.public_key_b64(),
            noise_public_key: install_key.noise_keypair().public_key_b64(),
        }
    }

    /// Encode this beacon to JSON, enforcing [`PRESENCE_BEACON_MAX_BYTES`].
    pub fn encode(&self) -> io::Result<Vec<u8>> {
        let bytes = serde_json::to_vec(self)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;
        if bytes.len() > PRESENCE_BEACON_MAX_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "presence beacon exceeds byte limit",
            ));
        }
        Ok(bytes)
    }

    /// Parse and validate a received UDP datagram. Returns `None` for oversize,
    /// unknown-version, malformed, or invalid-key payloads.
    pub fn decode_and_validate(
        bytes: &[u8],
    ) -> Option<(Self, [u8; PUBLIC_KEY_LENGTH], [u8; NOISE_KEY_LENGTH])> {
        if bytes.is_empty() || bytes.len() > PRESENCE_BEACON_MAX_BYTES {
            return None;
        }
        let beacon: Self = serde_json::from_slice(bytes).ok()?;
        if beacon.version != PRESENCE_PROTOCOL_VERSION {
            return None;
        }
        if beacon.tcp_port == 0
            || beacon.name.len() > PRESENCE_NAME_MAX_BYTES
            || !is_valid_peer_name(&beacon.name)
        {
            return None;
        }
        let public_key = decode_ed25519_public_key(&beacon.public_key).ok()?;
        let noise_public_key = decode_noise_public_key(&beacon.noise_public_key).ok()?;
        Some((beacon, public_key, noise_public_key))
    }
}

/// An unverified peer heard on the network via UDP presence broadcast.
///
/// Kept in memory for the current run only — never persisted or auto-trusted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredCandidate {
    pub name: String,
    pub host: String,
    pub port: u16,
    pub public_key: [u8; PUBLIC_KEY_LENGTH],
    pub noise_public_key: [u8; NOISE_KEY_LENGTH],
    pub last_seen: Instant,
}

impl DiscoveredCandidate {
    /// Deterministic SHA-256 fingerprint derived from the announced `public_key`.
    pub fn fingerprint(&self) -> String {
        fingerprint_from_bytes(&self.public_key)
    }

    /// Convert into a [`PairingCandidate`] for explicit user-confirmed pairing.
    pub fn to_pairing_candidate(&self) -> PairingCandidate {
        PairingCandidate {
            name: self.name.clone(),
            host: self.host.clone(),
            port: self.port,
            public_key: self.public_key,
            noise_public_key: self.noise_public_key,
        }
    }
}

/// Bounded in-memory table of UDP-discovered peer candidates for this run.
///
/// Entries expire after `ttl` and are never persisted to `config.toml` or
/// promoted into [`super::PeerTrust`] automatically.
#[derive(Debug)]
pub struct CandidateList {
    capacity: usize,
    ttl: Duration,
    entries: HashMap<(String, u16), DiscoveredCandidate>,
}

impl Default for CandidateList {
    fn default() -> Self {
        Self::new(DISCOVERY_CANDIDATE_CAPACITY, DEFAULT_PRESENCE_TTL)
    }
}

impl CandidateList {
    /// Create a candidate list with explicit capacity and entry TTL.
    pub fn new(capacity: usize, ttl: Duration) -> Self {
        Self {
            capacity,
            ttl,
            entries: HashMap::new(),
        }
    }

    /// Record or refresh a validated beacon heard from `host`.
    pub fn record(
        &mut self,
        host: String,
        beacon: &PresenceBeacon,
        public_key: [u8; PUBLIC_KEY_LENGTH],
        noise_public_key: [u8; NOISE_KEY_LENGTH],
        now: Instant,
    ) {
        self.prune_expired(now);
        if self.capacity == 0 {
            return;
        }
        let key = (host.clone(), beacon.tcp_port);
        if !self.entries.contains_key(&key) && self.entries.len() >= self.capacity {
            // Evict the stalest entry to stay within capacity.
            if let Some(oldest_key) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_seen)
                .map(|(k, _)| k.clone())
            {
                self.entries.remove(&oldest_key);
            }
        }
        self.entries.insert(
            key,
            DiscoveredCandidate {
                name: beacon.name.clone(),
                host,
                port: beacon.tcp_port,
                public_key,
                noise_public_key,
                last_seen: now,
            },
        );
    }

    /// Remove entries whose `last_seen` age has reached `ttl`.
    pub fn prune_expired(&mut self, now: Instant) {
        self.entries
            .retain(|_, entry| now.saturating_duration_since(entry.last_seen) < self.ttl);
    }

    /// Return a deterministic snapshot of all unexpired discovered candidates.
    pub fn snapshot(&self, now: Instant) -> Vec<DiscoveredCandidate> {
        let mut out: Vec<DiscoveredCandidate> = self
            .entries
            .values()
            .filter(|entry| now.saturating_duration_since(entry.last_seen) < self.ttl)
            .cloned()
            .collect();
        out.sort_by(|a, b| {
            a.name
                .cmp(&b.name)
                .then_with(|| a.host.cmp(&b.host))
                .then_with(|| a.port.cmp(&b.port))
        });
        out
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Best-effort UDP broadcaster sending [`PresenceBeacon`] datagrams.
pub struct PresenceBroadcaster {
    socket: UdpSocket,
    targets: Vec<SocketAddr>,
}

impl PresenceBroadcaster {
    /// Bind a UDP socket on `bind_addr` targeting `targets`.
    ///
    /// Enabling `SO_BROADCAST` is best-effort: if the OS refuses it, the
    /// broadcaster still binds and sends unicast/routed targets cleanly.
    pub async fn bind(
        bind_addr: SocketAddr,
        targets: Vec<SocketAddr>,
        enable_broadcast: bool,
    ) -> io::Result<Self> {
        let socket = UdpSocket::bind(bind_addr).await?;
        if enable_broadcast {
            let _ = socket.set_broadcast(true);
        }
        Ok(Self { socket, targets })
    }

    /// Bound local UDP socket address.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.socket.local_addr()
    }

    /// Broadcast `beacon` once to every configured target, returning how many
    /// sends succeeded. Send failures are non-fatal.
    pub async fn announce(&self, beacon: &PresenceBeacon) -> usize {
        let Ok(bytes) = beacon.encode() else {
            return 0;
        };
        let mut sent = 0;
        for target in &self.targets {
            if self.socket.send_to(&bytes, target).await.is_ok() {
                sent += 1;
            }
        }
        sent
    }

    /// Spawn a background task announcing `beacon` immediately and then every
    /// `interval` until the returned [`PresenceHandle`] is closed or dropped.
    pub fn spawn_periodic(self, beacon: PresenceBeacon, interval: Duration) -> PresenceHandle {
        let (shutdown, mut stopping) = oneshot::channel();
        let task = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            loop {
                tokio::select! {
                    _ = &mut stopping => break,
                    _ = ticker.tick() => {
                        let _ = self.announce(&beacon).await;
                    }
                }
            }
        });
        PresenceHandle {
            shutdown: Mutex::new(Some(shutdown)),
            task: Mutex::new(Some(task)),
        }
    }
}

/// Handle owning a periodic [`PresenceBroadcaster`] task.
pub struct PresenceHandle {
    shutdown: Mutex<Option<oneshot::Sender<()>>>,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl PresenceHandle {
    /// Stop announcing and wait for the background task to exit.
    pub async fn close(&self) {
        if let Some(shutdown) = self.shutdown.lock().unwrap().take() {
            let _ = shutdown.send(());
        }
        let task = self.task.lock().unwrap().take();
        if let Some(task) = task {
            let _ = task.await;
        }
    }
}

impl Drop for PresenceHandle {
    fn drop(&mut self) {
        if let Some(task) = self.task.lock().unwrap().as_ref() {
            task.abort();
        }
    }
}

/// Best-effort UDP listener receiving [`PresenceBeacon`] datagrams into an
/// in-memory [`CandidateList`].
pub struct PresenceListener {
    local_addr: SocketAddr,
    candidates: Arc<Mutex<CandidateList>>,
    updated: Arc<Notify>,
    shutdown: Mutex<Option<oneshot::Sender<()>>>,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl PresenceListener {
    /// Bind a UDP presence listener on `bind_addr`.
    ///
    /// Beacons matching `own_public_key` or failing validation are silently
    /// ignored. Valid beacons from other installs are recorded into `candidates`
    /// using the datagram's source IP address as `host`.
    pub async fn bind(
        bind_addr: SocketAddr,
        own_public_key: [u8; PUBLIC_KEY_LENGTH],
        candidates: Arc<Mutex<CandidateList>>,
    ) -> io::Result<Self> {
        let socket = UdpSocket::bind(bind_addr).await?;
        let _ = socket.set_broadcast(true);
        let local_addr = socket.local_addr()?;
        let updated = Arc::new(Notify::new());
        let (shutdown, mut stopping) = oneshot::channel();

        let candidates_bg = Arc::clone(&candidates);
        let updated_bg = Arc::clone(&updated);
        let task = tokio::spawn(async move {
            let mut buf = vec![0u8; PRESENCE_BEACON_MAX_BYTES + 1];
            loop {
                tokio::select! {
                    _ = &mut stopping => break,
                    received = socket.recv_from(&mut buf) => {
                        let Ok((len, peer_addr)) = received else {
                            continue;
                        };
                        if len > PRESENCE_BEACON_MAX_BYTES {
                            continue;
                        }
                        let Some((beacon, public_key, noise_public_key)) =
                            PresenceBeacon::decode_and_validate(&buf[..len])
                        else {
                            continue;
                        };
                        if public_key == own_public_key {
                            continue;
                        }
                        candidates_bg.lock().unwrap().record(
                            peer_addr.ip().to_string(),
                            &beacon,
                            public_key,
                            noise_public_key,
                            Instant::now(),
                        );
                        updated_bg.notify_waiters();
                    }
                }
            }
        });

        Ok(Self {
            local_addr,
            candidates,
            updated,
            shutdown: Mutex::new(Some(shutdown)),
            task: Mutex::new(Some(task)),
        })
    }

    /// Bound local UDP socket address.
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Shared handle to the in-memory [`CandidateList`].
    pub fn candidates(&self) -> &Arc<Mutex<CandidateList>> {
        &self.candidates
    }

    /// Wait until the next valid non-self beacon updates the candidate list.
    pub async fn wait_for_update(&self) {
        self.updated.notified().await;
    }

    /// Stop listening and wait for the background task to exit.
    pub async fn close(&self) {
        if let Some(shutdown) = self.shutdown.lock().unwrap().take() {
            let _ = shutdown.send(());
        }
        let task = self.task.lock().unwrap().take();
        if let Some(task) = task {
            let _ = task.await;
        }
    }
}

impl Drop for PresenceListener {
    fn drop(&mut self) {
        if let Some(task) = self.task.lock().unwrap().as_ref() {
            task.abort();
        }
    }
}

/// Unified status of a known remote peer (configured or discovered).
///
/// Invariant: whenever `!online || !paired`, `sessions` is always empty.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerStatus {
    pub name: String,
    pub host: String,
    pub port: u16,
    pub paired: bool,
    pub online: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sessions: Vec<NetworkSessionInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Two-source peer discovery service combining configured `[[peers]]` entries
/// with an optional in-memory UDP [`CandidateList`].
pub struct PeerDiscovery {
    transport: Arc<NetworkTransport>,
    peers: Vec<PeerConfig>,
    candidates: Option<Arc<Mutex<CandidateList>>>,
    probe_deadline: Duration,
}

impl PeerDiscovery {
    /// Create a discovery service for configured `peers`.
    pub fn new(transport: Arc<NetworkTransport>, peers: Vec<PeerConfig>) -> Self {
        Self {
            transport,
            peers,
            candidates: None,
            probe_deadline: DISCOVERY_PROBE_DEADLINE,
        }
    }

    /// Attach an in-memory [`CandidateList`] fed by [`PresenceListener`].
    pub fn with_candidates(mut self, candidates: Arc<Mutex<CandidateList>>) -> Self {
        self.candidates = Some(candidates);
        self
    }

    /// Override the per-peer probe deadline (primarily for tests).
    pub fn with_deadline(mut self, deadline: Duration) -> Self {
        self.probe_deadline = deadline;
        self
    }

    /// Whether there are neither configured peers nor currently discovered
    /// candidates.
    pub fn is_empty(&self) -> bool {
        if !self.peers.is_empty() {
            return false;
        }
        match &self.candidates {
            None => true,
            Some(list) => list.lock().unwrap().snapshot(Instant::now()).is_empty(),
        }
    }

    /// Probe all configured peers and merge any unexpired UDP-discovered
    /// candidates into a unified, deduplicated list of [`PeerStatus`] rows.
    pub async fn discover(&self) -> Vec<PeerStatus> {
        let discovered = self
            .candidates
            .as_ref()
            .map(|list| list.lock().unwrap().snapshot(Instant::now()))
            .unwrap_or_default();
        probe_peers(
            &self.transport,
            &self.peers,
            &discovered,
            self.probe_deadline,
        )
        .await
    }
}

/// Probe configured `[[peers]]` and merge in-memory `discovered` candidates
/// concurrently (bounded by [`DISCOVERY_PROBE_CONCURRENCY`] and `probe_deadline`).
///
/// Deduplication rules:
/// - Configured peers always take precedence over discovered candidates matching
///   the same `name` or `(host, port)`, so a broadcast can never downgrade or
///   replace a pinned key.
/// - Paired peers are probed exclusively via [`NetworkTransport::probe`] (Noise
///   IK mutual auth). Reachability or authentication failures return
///   `online: false` with empty `sessions` and a diagnostic `error`.
/// - Unpaired configured candidates and UDP-discovered peers always report
///   `paired: false` and empty `sessions`.
pub async fn probe_peers(
    transport: &NetworkTransport,
    configured: &[PeerConfig],
    discovered: &[DiscoveredCandidate],
    probe_deadline: Duration,
) -> Vec<PeerStatus> {
    let discovered_by_addr: HashMap<(&str, u16), &DiscoveredCandidate> = discovered
        .iter()
        .map(|cand| ((cand.host.as_str(), cand.port), cand))
        .collect();

    let mut seen_names: HashSet<String> = HashSet::new();
    let mut seen_addrs: HashSet<(String, u16)> = HashSet::new();

    enum ProbeTarget {
        Configured(PeerConfig, Option<DiscoveredCandidate>),
        Discovered(DiscoveredCandidate),
    }

    let mut targets: Vec<ProbeTarget> = Vec::with_capacity(configured.len() + discovered.len());
    for peer in configured {
        seen_names.insert(peer.name.clone());
        seen_addrs.insert((peer.host.clone(), peer.port));
        let matching_discovered = discovered_by_addr
            .get(&(peer.host.as_str(), peer.port))
            .copied()
            .cloned();
        targets.push(ProbeTarget::Configured(peer.clone(), matching_discovered));
    }
    for cand in discovered {
        if seen_names.contains(&cand.name) || seen_addrs.contains(&(cand.host.clone(), cand.port)) {
            continue;
        }
        seen_names.insert(cand.name.clone());
        seen_addrs.insert((cand.host.clone(), cand.port));
        targets.push(ProbeTarget::Discovered(cand.clone()));
    }

    futures_util::stream::iter(targets)
        .map(|target| async move {
            match target {
                ProbeTarget::Configured(peer, announced) => {
                    probe_configured_peer(transport, &peer, announced.as_ref(), probe_deadline)
                        .await
                }
                ProbeTarget::Discovered(cand) => {
                    let fingerprint = cand.fingerprint();
                    PeerStatus {
                        name: cand.name,
                        host: cand.host,
                        port: cand.port,
                        paired: false,
                        online: true,
                        fingerprint: Some(fingerprint),
                        sessions: Vec::new(),
                        error: None,
                    }
                }
            }
        })
        .buffered(DISCOVERY_PROBE_CONCURRENCY)
        .collect()
        .await
}

async fn probe_configured_peer(
    transport: &NetworkTransport,
    peer: &PeerConfig,
    announced: Option<&DiscoveredCandidate>,
    probe_deadline: Duration,
) -> PeerStatus {
    if peer.is_paired() {
        let pinned_fp = peer.fingerprint();
        let remote = match resolve_socket_addr(&peer.host, peer.port, probe_deadline).await {
            Ok(addr) => match peer.to_remote_peer_with_addr(addr) {
                Some(remote) => remote,
                None => {
                    return PeerStatus {
                        name: peer.name.clone(),
                        host: peer.host.clone(),
                        port: peer.port,
                        paired: true,
                        online: false,
                        fingerprint: pinned_fp,
                        sessions: Vec::new(),
                        error: Some("invalid pinned peer configuration".to_string()),
                    };
                }
            },
            Err(err) => {
                return PeerStatus {
                    name: peer.name.clone(),
                    host: peer.host.clone(),
                    port: peer.port,
                    paired: true,
                    online: false,
                    fingerprint: pinned_fp,
                    sessions: Vec::new(),
                    error: Some(err.to_string()),
                };
            }
        };

        match timeout(probe_deadline, transport.probe(&remote, None)).await {
            Ok(Ok((SendStatus::Accepted, sessions))) => {
                // Verify every returned session matches the pinned install key fingerprint.
                if let Some(expected_fp) = pinned_fp.as_deref()
                    && sessions.iter().any(|s| s.fingerprint != expected_fp)
                {
                    return PeerStatus {
                        name: peer.name.clone(),
                        host: peer.host.clone(),
                        port: peer.port,
                        paired: true,
                        online: false,
                        fingerprint: pinned_fp,
                        sessions: Vec::new(),
                        error: Some(
                            "remote session fingerprint does not match pinned peer key".to_string(),
                        ),
                    };
                }
                PeerStatus {
                    name: peer.name.clone(),
                    host: peer.host.clone(),
                    port: peer.port,
                    paired: true,
                    online: true,
                    fingerprint: pinned_fp,
                    sessions,
                    error: None,
                }
            }
            Ok(Ok((status, _))) => PeerStatus {
                name: peer.name.clone(),
                host: peer.host.clone(),
                port: peer.port,
                paired: true,
                online: false,
                fingerprint: pinned_fp,
                sessions: Vec::new(),
                error: Some(format!("peer answered {status:?}")),
            },
            Ok(Err(err)) => PeerStatus {
                name: peer.name.clone(),
                host: peer.host.clone(),
                port: peer.port,
                paired: true,
                online: false,
                fingerprint: pinned_fp,
                sessions: Vec::new(),
                error: Some(err.to_string()),
            },
            Err(_) => PeerStatus {
                name: peer.name.clone(),
                host: peer.host.clone(),
                port: peer.port,
                paired: true,
                online: false,
                fingerprint: pinned_fp,
                sessions: Vec::new(),
                error: Some("probe timed out".to_string()),
            },
        }
    } else {
        // Unpaired configured candidate: check reachability only; NEVER expose sessions.
        let announced_fp = announced.map(DiscoveredCandidate::fingerprint);
        if announced.is_some() {
            return PeerStatus {
                name: peer.name.clone(),
                host: peer.host.clone(),
                port: peer.port,
                paired: false,
                online: true,
                fingerprint: announced_fp,
                sessions: Vec::new(),
                error: None,
            };
        }
        let reachable = match resolve_socket_addr(&peer.host, peer.port, probe_deadline).await {
            Ok(addr) => match timeout(probe_deadline, TcpStream::connect(addr)).await {
                Ok(Ok(_stream)) => Ok(()),
                Ok(Err(err)) => Err(err.to_string()),
                Err(_) => Err("connect timed out".to_string()),
            },
            Err(err) => Err(err.to_string()),
        };
        match reachable {
            Ok(()) => PeerStatus {
                name: peer.name.clone(),
                host: peer.host.clone(),
                port: peer.port,
                paired: false,
                online: true,
                fingerprint: None,
                sessions: Vec::new(),
                error: None,
            },
            Err(err) => PeerStatus {
                name: peer.name.clone(),
                host: peer.host.clone(),
                port: peer.port,
                paired: false,
                online: false,
                fingerprint: None,
                sessions: Vec::new(),
                error: Some(err),
            },
        }
    }
}

pub(crate) async fn resolve_socket_addr(
    host: &str,
    port: u16,
    deadline: Duration,
) -> io::Result<SocketAddr> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(SocketAddr::new(ip, port));
    }
    if host.eq_ignore_ascii_case("localhost") {
        return Ok(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port));
    }
    let mut addrs = timeout(deadline, tokio::net::lookup_host((host, port)))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "DNS lookup timed out"))??;
    addrs
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::AddrNotAvailable, "host resolved to no addrs"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::messaging::{
        NetworkListener,
        PeerTransport,
        PeerTrust,
    };
    use crate::seam::Mailbox;

    #[tokio::test]
    async fn loopback_candidate_probing_reports_online_offline_and_mismatched_key_peers() {
        let client_key = Arc::new(InstallKey::generate());
        let peer_a_key = Arc::new(InstallKey::generate());
        let peer_b_key = Arc::new(InstallKey::generate());
        let wrong_key = Arc::new(InstallKey::generate());

        // Start a live Noise IK listener for peer-a trusting client_key.
        let mut trust_a = PeerTrust::new();
        trust_a.insert_install_key(&client_key, Some("local".into()));
        let listener_a = NetworkListener::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            "sess-a".into(),
            "alpha".into(),
            "/work/alpha".into(),
            Some("box-a".into()),
            Arc::clone(&peer_a_key),
            Arc::new(Mutex::new(trust_a)),
            Mailbox::new(),
            None,
        )
        .await
        .unwrap();

        // Start a live listener for peer-b, but configure client with wrong_key.
        let mut trust_b = PeerTrust::new();
        trust_b.insert_install_key(&client_key, Some("local".into()));
        let listener_b = NetworkListener::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            "sess-b".into(),
            "beta".into(),
            "/work/beta".into(),
            Some("box-b".into()),
            Arc::clone(&peer_b_key),
            Arc::new(Mutex::new(trust_b)),
            Mailbox::new(),
            None,
        )
        .await
        .unwrap();

        // Reserve a closed port for offline peer-c.
        let closed_listener =
            tokio::net::TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
                .await
                .unwrap();
        let closed_port = closed_listener.local_addr().unwrap().port();
        drop(closed_listener);

        let transport = Arc::new(NetworkTransport::new(
            Arc::clone(&client_key),
            "local-sess".into(),
            "local".into(),
            "/work/local".into(),
            Some("local".into()),
        ));

        let peers = vec![
            PeerConfig {
                name: "box-a".into(),
                host: "127.0.0.1".into(),
                port: listener_a.local_addr().port(),
                public_key: Some(peer_a_key.public_key_b64()),
                noise_public_key: Some(peer_a_key.noise_keypair().public_key_b64()),
                transport: PeerTransport::Tcp,
            },
            PeerConfig {
                name: "box-offline".into(),
                host: "127.0.0.1".into(),
                port: closed_port,
                public_key: Some(peer_a_key.public_key_b64()),
                noise_public_key: Some(peer_a_key.noise_keypair().public_key_b64()),
                transport: PeerTransport::Tcp,
            },
            PeerConfig {
                name: "box-mismatched".into(),
                host: "127.0.0.1".into(),
                port: listener_b.local_addr().port(),
                public_key: Some(wrong_key.public_key_b64()),
                noise_public_key: Some(wrong_key.noise_keypair().public_key_b64()),
                transport: PeerTransport::Tcp,
            },
            // Unpaired configured candidate pointing at a live listener: reachable,
            // but NEVER exposes sessions.
            PeerConfig {
                name: "unpaired-live".into(),
                host: "127.0.0.1".into(),
                port: listener_a.local_addr().port(),
                public_key: None,
                noise_public_key: None,
                transport: PeerTransport::Auto,
            },
        ];

        let discovery = PeerDiscovery::new(transport, peers);
        let statuses = discovery.discover().await;
        assert_eq!(statuses.len(), 4);

        let online = statuses.iter().find(|s| s.name == "box-a").unwrap();
        assert!(online.online);
        assert!(online.paired);
        assert_eq!(online.fingerprint, Some(peer_a_key.fingerprint()));
        assert_eq!(online.sessions.len(), 1);
        assert_eq!(online.sessions[0].session_id, "sess-a");
        assert!(online.error.is_none());

        let offline = statuses.iter().find(|s| s.name == "box-offline").unwrap();
        assert!(!offline.online);
        assert!(offline.paired);
        assert!(offline.sessions.is_empty());
        assert!(offline.error.is_some());

        let mismatched = statuses
            .iter()
            .find(|s| s.name == "box-mismatched")
            .unwrap();
        assert!(!mismatched.online);
        assert!(mismatched.paired);
        assert!(mismatched.sessions.is_empty());
        assert!(mismatched.error.is_some());

        let unpaired = statuses.iter().find(|s| s.name == "unpaired-live").unwrap();
        assert!(unpaired.online);
        assert!(!unpaired.paired);
        assert!(unpaired.sessions.is_empty());

        listener_a.close().await;
        listener_b.close().await;
    }

    #[tokio::test]
    async fn loopback_udp_presence_beacon_updates_candidate_list_without_persisting_or_trusting() {
        let local_key = Arc::new(InstallKey::generate());
        let remote_key = Arc::new(InstallKey::generate());
        let candidates = Arc::new(Mutex::new(CandidateList::default()));

        let listener = PresenceListener::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            local_key.public_key_bytes(),
            Arc::clone(&candidates),
        )
        .await
        .unwrap();

        let broadcaster = PresenceBroadcaster::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            vec![listener.local_addr()],
            false,
        )
        .await
        .unwrap();

        // Malformed datagrams and own beacons must be ignored.
        let own_beacon = PresenceBeacon::new("self-box", 45845, &local_key);
        assert_eq!(broadcaster.announce(&own_beacon).await, 1);

        // Send a valid remote beacon and wait for the listener to record it.
        let remote_beacon = PresenceBeacon::new("lan-box", 45900, &remote_key);
        let waiter = listener.wait_for_update();
        assert_eq!(broadcaster.announce(&remote_beacon).await, 1);
        timeout(Duration::from_secs(2), waiter)
            .await
            .expect("listener should receive remote presence beacon");

        let snapshot = candidates.lock().unwrap().snapshot(Instant::now());
        assert_eq!(snapshot.len(), 1);
        assert_eq!(snapshot[0].name, "lan-box");
        assert_eq!(snapshot[0].host, "127.0.0.1");
        assert_eq!(snapshot[0].port, 45900);
        assert_eq!(snapshot[0].fingerprint(), remote_key.fingerprint());

        // Discovery surfaces the UDP candidate as unpaired (no sessions, not trusted).
        let transport = Arc::new(NetworkTransport::new(
            Arc::clone(&local_key),
            "local-sess".into(),
            "local".into(),
            "/work/local".into(),
            None,
        ));
        let discovery = PeerDiscovery::new(transport, Vec::new()).with_candidates(candidates);
        let statuses = discovery.discover().await;
        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].name, "lan-box");
        assert!(statuses[0].online);
        assert!(!statuses[0].paired);
        assert_eq!(statuses[0].fingerprint, Some(remote_key.fingerprint()));
        assert!(statuses[0].sessions.is_empty());

        listener.close().await;
    }

    #[test]
    fn candidate_list_expires_stale_entries_and_evicts_oldest_at_capacity() {
        let ttl = Duration::from_secs(10);
        let mut list = CandidateList::new(2, ttl);
        let t0 = Instant::now();

        let key_a = InstallKey::generate();
        let key_b = InstallKey::generate();
        let key_c = InstallKey::generate();
        let beacon_a = PresenceBeacon::new("peer-a", 45001, &key_a);
        let beacon_b = PresenceBeacon::new("peer-b", 45002, &key_b);
        let beacon_c = PresenceBeacon::new("peer-c", 45003, &key_c);

        list.record(
            "10.0.0.1".into(),
            &beacon_a,
            key_a.public_key_bytes(),
            key_a.noise_keypair().public,
            t0,
        );
        list.record(
            "10.0.0.2".into(),
            &beacon_b,
            key_b.public_key_bytes(),
            key_b.noise_keypair().public,
            t0 + Duration::from_secs(2),
        );
        assert_eq!(list.len(), 2);

        // Inserting a 3rd entry at capacity evicts the stalest (peer-a at t0).
        list.record(
            "10.0.0.3".into(),
            &beacon_c,
            key_c.public_key_bytes(),
            key_c.noise_keypair().public,
            t0 + Duration::from_secs(4),
        );
        let names: Vec<String> = list
            .snapshot(t0 + Duration::from_secs(4))
            .into_iter()
            .map(|c| c.name)
            .collect();
        assert_eq!(names, vec!["peer-b", "peer-c"]);

        // At t0 + 12s, peer-b (seen at t0 + 2s) has reached TTL while peer-c (t0 + 4s) remains live.
        let names_after_ttl: Vec<String> = list
            .snapshot(t0 + Duration::from_secs(12))
            .into_iter()
            .map(|c| c.name)
            .collect();
        assert_eq!(names_after_ttl, vec!["peer-c"]);

        list.prune_expired(t0 + Duration::from_secs(14));
        assert!(list.is_empty());
    }

    #[test]
    fn presence_beacon_validation_rejects_oversize_unknown_version_port_zero_control_chars_and_bad_keys()
     {
        let key = InstallKey::generate();
        let valid = PresenceBeacon::new("good-box", 45845, &key);
        let encoded = valid.encode().unwrap();
        assert!(PresenceBeacon::decode_and_validate(&encoded).is_some());

        // Oversize payload
        let oversize = vec![b' '; PRESENCE_BEACON_MAX_BYTES + 1];
        assert!(PresenceBeacon::decode_and_validate(&oversize).is_none());

        // Unknown protocol version
        let mut wrong_version = valid.clone();
        wrong_version.version = PRESENCE_PROTOCOL_VERSION + 1;
        let bytes = serde_json::to_vec(&wrong_version).unwrap();
        assert!(PresenceBeacon::decode_and_validate(&bytes).is_none());

        // Port 0
        let mut zero_port = valid.clone();
        zero_port.tcp_port = 0;
        let bytes = serde_json::to_vec(&zero_port).unwrap();
        assert!(PresenceBeacon::decode_and_validate(&bytes).is_none());

        // Control character in name
        let mut ctrl_name = valid.clone();
        ctrl_name.name = "bad\nname".into();
        let bytes = serde_json::to_vec(&ctrl_name).unwrap();
        assert!(PresenceBeacon::decode_and_validate(&bytes).is_none());

        // Invalid public_key
        let mut bad_pk = valid.clone();
        bad_pk.public_key = "not-base64!!!".into();
        let bytes = serde_json::to_vec(&bad_pk).unwrap();
        assert!(PresenceBeacon::decode_and_validate(&bytes).is_none());

        // Invalid noise_public_key length
        let mut bad_nk = valid;
        bad_nk.noise_public_key =
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, [7u8; 8]);
        let bytes = serde_json::to_vec(&bad_nk).unwrap();
        assert!(PresenceBeacon::decode_and_validate(&bytes).is_none());
    }
}
