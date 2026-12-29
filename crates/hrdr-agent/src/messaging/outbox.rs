//! Durable disk-backed outbox for remote peer messaging.
//!
//! Every remote send is persisted to disk first (`<request_id>.json` with
//! owner-only `0600` permissions on Unix inside a `0700` outbox directory).
//! The caller waits up to [`DEFAULT_OUTBOX_WAIT`] (10 s) for immediate
//! delivery:
//! - Delivered within the window -> outbox file is deleted and
//!   [`OutboxDeliveryOutcome::Delivered`] is returned.
//! - Permanently refused ([`SendStatus::Unauthorized`] or
//!   [`SendStatus::SessionChanged`]) -> outbox file is deleted and
//!   [`OutboxDeliveryOutcome::Rejected`] is returned without retrying over any
//!   weaker path.
//! - Offline / transiently unreachable after the window -> outbox file stays
//!   on disk, [`OutboxDeliveryOutcome::QueuedOffline`] is returned, and
//!   [`Outbox::flush_once`] / [`Outbox::spawn_retry_loop`] retries with the
//!   same `request_id` (so receiver-side [`super::RequestDedupe`] guarantees
//!   at-most-once delivery) while re-signing with a fresh session certificate.
//! - Entries undelivered after [`OUTBOX_TTL_SECS`] (30 days) are purged.

use std::collections::HashSet;
use std::fmt;
use std::io;
use std::path::{
    Path,
    PathBuf,
};
use std::sync::{
    Arc,
    Mutex,
};
use std::time::Duration;

use serde::{
    Deserialize,
    Serialize,
};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::{
    Instant,
    sleep,
    timeout,
};

use super::identity::{
    DEFAULT_CONTENT_TYPE,
    generate_request_id,
    is_allowed_envelope_content_type,
    unix_now_secs,
};
use super::network::{
    NetworkTransport,
    RemotePeer,
};
use super::peers::PeerConfig;
use super::protocol::{
    DEADLINE,
    MAX_MESSAGE_BYTES,
    SendStatus,
};

/// Default caller wait window for immediate remote delivery (10 seconds).
pub const DEFAULT_OUTBOX_WAIT: Duration = Duration::from_secs(10);

/// Default interval between background outbox retry sweeps (5 seconds).
pub const DEFAULT_OUTBOX_RETRY_DELAY: Duration = Duration::from_secs(5);

/// Default pause between transient delivery attempts within the caller's wait window.
const DEFAULT_SEND_RETRY_DELAY: Duration = Duration::from_millis(500);

/// Lifetime of an undelivered outbox entry before expiry and deletion (30 days).
pub const OUTBOX_TTL_SECS: u64 = 30 * 24 * 60 * 60;

/// Maximum number of queued entries retained on disk by an [`Outbox`].
pub const OUTBOX_CAPACITY: usize = 1024;

/// Maximum permitted length of a `request_id` used as an outbox filename stem.
const REQUEST_ID_MAX_BYTES: usize = 128;

/// Returns `true` when `request_id` is a non-empty ASCII alphanumeric token
/// safe to use directly as a filename stem (no path separators, dots, or
/// control characters).
pub fn is_valid_request_id(request_id: &str) -> bool {
    !request_id.is_empty()
        && request_id.len() <= REQUEST_ID_MAX_BYTES
        && request_id.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// One durably queued remote peer message persisted as `<request_id>.json`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OutboxEntry {
    pub request_id: String,
    pub peer_name: String,
    pub target_session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_agent: Option<String>,
    pub content_type: String,
    pub body: String,
    pub queued_at_secs: u64,
    pub expires_at_secs: u64,
    pub attempts: u32,
}

impl fmt::Debug for OutboxEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Deliberately omit `body` so message content never leaks into logs.
        f.debug_struct("OutboxEntry")
            .field("request_id", &self.request_id)
            .field("peer_name", &self.peer_name)
            .field("target_session_id", &self.target_session_id)
            .field("content_type", &self.content_type)
            .field("body_bytes", &self.body.len())
            .field("queued_at_secs", &self.queued_at_secs)
            .field("expires_at_secs", &self.expires_at_secs)
            .field("attempts", &self.attempts)
            .finish_non_exhaustive()
    }
}

/// Outcome of [`Outbox::send_and_wait`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutboxDeliveryOutcome {
    /// Delivered within the wait window and removed from disk.
    Delivered,
    /// Peer was offline or unreachable after the wait window; entry remains
    /// durably queued on disk for retry.
    QueuedOffline {
        request_id: String,
        peer_name: String,
    },
    /// Receiver permanently refused the message ([`SendStatus::Unauthorized`]
    /// or [`SendStatus::SessionChanged`]); entry was removed from disk and will
    /// not be retried.
    Rejected { status: SendStatus },
}

/// Summary of one [`Outbox::flush_once`] sweep.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct OutboxFlushReport {
    pub delivered: usize,
    pub rejected: usize,
    pub expired: usize,
    pub deferred: usize,
}

/// Handle to a background outbox retry loop spawned by [`Outbox::spawn_retry_loop`].
///
/// Stops cleanly on [`Self::stop`] and aborts on drop.
pub struct OutboxRetryHandle {
    shutdown: Mutex<Option<oneshot::Sender<()>>>,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl OutboxRetryHandle {
    /// Signal the background retry loop to stop and await its exit.
    pub async fn stop(&self) {
        if let Some(shutdown) = self.shutdown.lock().unwrap().take() {
            let _ = shutdown.send(());
        }
        let task = self.task.lock().unwrap().take();
        if let Some(task) = task {
            let _ = task.await;
        }
    }
}

impl Drop for OutboxRetryHandle {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.lock().unwrap().take() {
            let _ = shutdown.send(());
        }
        if let Some(task) = self.task.lock().unwrap().as_ref() {
            task.abort();
        }
    }
}

/// RAII guard that removes a `request_id` from [`Outbox::in_flight`] on drop,
/// ensuring cancellation or panic never leaves an entry permanently claimed.
struct InFlightGuard {
    in_flight: Arc<Mutex<HashSet<String>>>,
    request_id: String,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.in_flight.lock() {
            guard.remove(&self.request_id);
        }
    }
}

/// Durable, bounded disk outbox for remote peer messages.
#[derive(Debug, Clone)]
pub struct Outbox {
    dir: PathBuf,
    wait_duration: Duration,
    send_retry_delay: Duration,
    retry_delay: Duration,
    ttl_secs: u64,
    capacity: usize,
    in_flight: Arc<Mutex<HashSet<String>>>,
}

impl Outbox {
    /// Default outbox directory under hrdr's data directory
    /// (`$XDG_DATA_HOME/hrdr/outbox` / `~/.local/share/hrdr/outbox`).
    pub fn default_dir() -> io::Result<PathBuf> {
        hjkl_xdg::data_dir("hrdr")
            .map(|dir| dir.join("outbox"))
            .map_err(|err| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("could not resolve hrdr data directory: {err}"),
                )
            })
    }

    /// Open (creating if missing, `0700` on Unix) the default outbox directory.
    pub fn open_default() -> io::Result<Self> {
        Self::open(Self::default_dir()?)
    }

    /// Open (creating if missing, `0700` on Unix) an outbox rooted at `dir`.
    pub fn open(dir: PathBuf) -> io::Result<Self> {
        crate::auth::create_dir_owner_only(&dir)?;
        Ok(Self {
            dir,
            wait_duration: DEFAULT_OUTBOX_WAIT,
            send_retry_delay: DEFAULT_SEND_RETRY_DELAY,
            retry_delay: DEFAULT_OUTBOX_RETRY_DELAY,
            ttl_secs: OUTBOX_TTL_SECS,
            capacity: OUTBOX_CAPACITY,
            in_flight: Arc::new(Mutex::new(HashSet::new())),
        })
    }

    /// Override how long [`Self::send_and_wait`] waits for immediate delivery.
    pub fn with_wait_duration(mut self, wait_duration: Duration) -> Self {
        self.wait_duration = wait_duration;
        self
    }

    /// Override the pause between transient retries inside [`Self::send_and_wait`].
    pub fn with_send_retry_delay(mut self, send_retry_delay: Duration) -> Self {
        self.send_retry_delay = send_retry_delay;
        self
    }

    /// Override the background retry sweep interval used by [`Self::spawn_retry_loop`].
    pub fn with_retry_delay(mut self, retry_delay: Duration) -> Self {
        self.retry_delay = retry_delay;
        self
    }

    /// Override the entry TTL in seconds (default: [`OUTBOX_TTL_SECS`]).
    pub fn with_ttl_secs(mut self, ttl_secs: u64) -> Self {
        self.ttl_secs = ttl_secs;
        self
    }

    /// Override the maximum number of queued entries allowed on disk.
    pub fn with_capacity(mut self, capacity: usize) -> Self {
        self.capacity = capacity;
        self
    }

    /// Path to the on-disk outbox directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Validate `request_id` and compute its `<request_id>.json` path.
    pub fn entry_path(&self, request_id: &str) -> io::Result<PathBuf> {
        if !is_valid_request_id(request_id) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid outbox request_id: must be non-empty ASCII alphanumeric",
            ));
        }
        Ok(self.dir.join(format!("{request_id}.json")))
    }

    /// Validate and durably persist a new [`OutboxEntry`] to disk with `0600`
    /// permissions on Unix, enforcing [`OUTBOX_CAPACITY`].
    pub fn enqueue(&self, entry: &OutboxEntry) -> io::Result<()> {
        validate_entry(entry)?;
        let path = self.entry_path(&entry.request_id)?;
        if !path.exists() {
            let now = unix_now_secs();
            self.enforce_capacity(now)?;
        }
        self.save_entry(entry)
    }

    /// Validate and durably queue a message directly for offline retry without
    /// attempting immediate delivery (e.g. when DNS resolution failed because
    /// the peer is currently unreachable).
    pub fn enqueue_offline(
        &self,
        peer_name: &str,
        target_session_id: &str,
        body: String,
        content_type: Option<&str>,
    ) -> io::Result<OutboxEntry> {
        self.enqueue_offline_as(peer_name, target_session_id, None, None, body, content_type)
    }

    /// Like [`Self::enqueue_offline`], carrying optional `sender_agent` and
    /// `target_agent` identifiers; non-main targets are rejected on delivery.
    pub fn enqueue_offline_as(
        &self,
        peer_name: &str,
        target_session_id: &str,
        sender_agent: Option<&str>,
        target_agent: Option<&str>,
        body: String,
        content_type: Option<&str>,
    ) -> io::Result<OutboxEntry> {
        let entry = self.build_entry(
            peer_name,
            target_session_id,
            sender_agent,
            target_agent,
            body,
            content_type,
        )?;
        self.enqueue(&entry)?;
        Ok(entry)
    }

    /// Read a single queued entry by `request_id`, returning `Ok(None)` if not present.
    pub fn get(&self, request_id: &str) -> io::Result<Option<OutboxEntry>> {
        let path = self.entry_path(request_id)?;
        read_entry_file(&path, request_id)
    }

    /// Delete a queued entry by `request_id` (succeeding if already removed).
    pub fn remove(&self, request_id: &str) -> io::Result<()> {
        let path = self.entry_path(request_id)?;
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        }
    }

    /// List all valid queued entries on disk, ordered oldest-first by
    /// `(queued_at_secs, request_id)`.
    pub fn list(&self) -> io::Result<Vec<OutboxEntry>> {
        let mut entries = Vec::new();
        let read_dir = match std::fs::read_dir(&self.dir) {
            Ok(rd) => rd,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(entries),
            Err(err) => return Err(err),
        };
        for item in read_dir {
            let Ok(item) = item else {
                continue;
            };
            let path = item.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if !is_valid_request_id(stem) {
                continue;
            }
            if let Ok(Some(entry)) = read_entry_file(&path, stem) {
                entries.push(entry);
            }
        }
        entries.sort_by(|a, b| {
            a.queued_at_secs
                .cmp(&b.queued_at_secs)
                .then_with(|| a.request_id.cmp(&b.request_id))
        });
        Ok(entries)
    }

    /// Number of valid queued entries currently on disk.
    pub fn len(&self) -> io::Result<usize> {
        Ok(self.list()?.len())
    }

    /// Whether the outbox currently holds no queued entries.
    pub fn is_empty(&self) -> io::Result<bool> {
        Ok(self.list()?.is_empty())
    }

    /// Persist a message durably to disk first, then attempt delivery over
    /// `transport` to `remote` for up to `wait_duration` (default 10 s).
    ///
    /// - On [`SendStatus::Accepted`]: deletes the outbox file and returns
    ///   [`OutboxDeliveryOutcome::Delivered`].
    /// - On [`SendStatus::Unauthorized`] or [`SendStatus::SessionChanged`]:
    ///   deletes the outbox file and returns [`OutboxDeliveryOutcome::Rejected`].
    /// - On transient network errors, [`SendStatus::Unavailable`], or
    ///   [`SendStatus::QueueFull`] after the wait window elapses: keeps the
    ///   file on disk and returns [`OutboxDeliveryOutcome::QueuedOffline`].
    pub async fn send_and_wait(
        &self,
        transport: &NetworkTransport,
        remote: &RemotePeer,
        peer_name: &str,
        target_session_id: &str,
        body: String,
        content_type: Option<&str>,
    ) -> io::Result<OutboxDeliveryOutcome> {
        self.send_and_wait_as(
            transport,
            remote,
            peer_name,
            target_session_id,
            None,
            None,
            body,
            content_type,
        )
        .await
    }

    /// Like [`Self::send_and_wait`], carrying optional `sender_agent` (certified
    /// via [`super::ChildKey`] when not `"main"`) and `target_agent` (default
    /// `"main"`).
    #[allow(clippy::too_many_arguments)]
    pub async fn send_and_wait_as(
        &self,
        transport: &NetworkTransport,
        remote: &RemotePeer,
        peer_name: &str,
        target_session_id: &str,
        sender_agent: Option<&str>,
        target_agent: Option<&str>,
        body: String,
        content_type: Option<&str>,
    ) -> io::Result<OutboxDeliveryOutcome> {
        let mut entry = self.build_entry(
            peer_name,
            target_session_id,
            sender_agent,
            target_agent,
            body,
            content_type,
        )?;
        let _in_flight = self
            .try_claim_in_flight(&entry.request_id)
            .ok_or_else(|| io::Error::other("duplicate outbox request_id is already in flight"))?;
        self.enqueue(&entry)?;

        let deadline = Instant::now() + self.wait_duration;
        let mut first_attempt = true;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if !first_attempt && remaining.is_zero() {
                break;
            }
            first_attempt = false;

            entry.attempts = entry.attempts.saturating_add(1);
            let recipient_agent = entry.target_agent.as_deref().unwrap_or("main");
            let envelope = transport.sign_envelope_with_id_as(
                &entry.request_id,
                &entry.target_session_id,
                entry.sender_agent.as_deref(),
                recipient_agent,
                &entry.content_type,
                entry.body.clone(),
            )?;

            let attempt = if self.wait_duration.is_zero() {
                Ok(transport.send_envelope(remote, envelope, None).await)
            } else {
                timeout(remaining, transport.send_envelope(remote, envelope, None)).await
            };

            match attempt {
                Ok(Ok(SendStatus::Accepted)) => {
                    self.remove(&entry.request_id)?;
                    return Ok(OutboxDeliveryOutcome::Delivered);
                }
                Ok(Ok(status @ (SendStatus::Unauthorized | SendStatus::SessionChanged))) => {
                    self.remove(&entry.request_id)?;
                    return Ok(OutboxDeliveryOutcome::Rejected { status });
                }
                Ok(Ok(
                    SendStatus::Unavailable
                    | SendStatus::QueueFull
                    | SendStatus::AwaitingAttachments,
                ))
                | Ok(Err(_))
                | Err(_) => {
                    let _ = self.save_entry(&entry);
                }
            }

            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            sleep(self.send_retry_delay.min(remaining)).await;
        }

        Ok(OutboxDeliveryOutcome::QueuedOffline {
            request_id: entry.request_id,
            peer_name: entry.peer_name,
        })
    }

    /// Sweep all queued outbox entries once at wall-clock timestamp `now_secs`:
    ///
    /// - Purges expired entries (`now_secs >= expires_at_secs`).
    /// - Resolves each entry's paired [`PeerConfig`] by `peer_name` (skipping
    ///   cleanly if the peer was removed or unpaired).
    /// - Re-signs a fresh [`super::SignedEnvelope`] with the entry's original
    ///   `request_id` (so entries survive session certificate rotation while
    ///   preserving receiver-side deduplication) and attempts delivery.
    /// - Deletes on [`SendStatus::Accepted`] or permanent refusal
    ///   ([`SendStatus::Unauthorized`] / [`SendStatus::SessionChanged`]);
    ///   retains on transient failure.
    pub async fn flush_once(
        &self,
        transport: &NetworkTransport,
        peers: &[PeerConfig],
        now_secs: u64,
    ) -> io::Result<OutboxFlushReport> {
        let entries = self.list()?;
        let mut report = OutboxFlushReport::default();

        for listed in entries {
            let Some(_in_flight) = self.try_claim_in_flight(&listed.request_id) else {
                report.deferred += 1;
                continue;
            };
            // Re-read after claiming the in-flight guard so an entry that
            // finished and was deleted between `list()` and `try_claim_in_flight`
            // is never re-sent or resurrected.
            let Some(mut entry) = self.get(&listed.request_id)? else {
                continue;
            };

            if now_secs >= entry.expires_at_secs {
                let _ = self.remove(&entry.request_id);
                report.expired += 1;
                continue;
            }

            let Some(peer_cfg) = peers
                .iter()
                .find(|peer| peer.name == entry.peer_name && peer.is_paired())
            else {
                report.deferred += 1;
                continue;
            };

            let Ok(remote) = peer_cfg.resolve_remote_peer(DEADLINE).await else {
                report.deferred += 1;
                continue;
            };

            let recipient_agent = entry.target_agent.as_deref().unwrap_or("main");
            let Ok(envelope) = transport.sign_envelope_with_id_as(
                &entry.request_id,
                &entry.target_session_id,
                entry.sender_agent.as_deref(),
                recipient_agent,
                &entry.content_type,
                entry.body.clone(),
            ) else {
                report.deferred += 1;
                continue;
            };

            entry.attempts = entry.attempts.saturating_add(1);
            match transport.send_envelope(&remote, envelope, None).await {
                Ok(SendStatus::Accepted) => {
                    let _ = self.remove(&entry.request_id);
                    report.delivered += 1;
                }
                Ok(SendStatus::Unauthorized | SendStatus::SessionChanged) => {
                    let _ = self.remove(&entry.request_id);
                    report.rejected += 1;
                }
                Ok(
                    SendStatus::Unavailable
                    | SendStatus::QueueFull
                    | SendStatus::AwaitingAttachments,
                )
                | Err(_) => {
                    let _ = self.save_entry(&entry);
                    report.deferred += 1;
                }
            }
        }

        Ok(report)
    }

    /// Spawn a background Tokio task that periodically runs [`Self::flush_once`]
    /// every `retry_delay` until the returned [`OutboxRetryHandle`] is stopped
    /// or dropped.
    pub fn spawn_retry_loop(
        &self,
        transport: Arc<NetworkTransport>,
        peers: Arc<Vec<PeerConfig>>,
    ) -> OutboxRetryHandle {
        let outbox = self.clone();
        let interval = self.retry_delay.max(Duration::from_millis(10));
        let (shutdown, mut stopping) = oneshot::channel();
        let task = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // Wait one full interval before the first background sweep.
            ticker.tick().await;
            loop {
                tokio::select! {
                    _ = &mut stopping => break,
                    _ = ticker.tick() => {
                        let _ = outbox.flush_once(&transport, &peers, unix_now_secs()).await;
                    }
                }
            }
        });
        OutboxRetryHandle {
            shutdown: Mutex::new(Some(shutdown)),
            task: Mutex::new(Some(task)),
        }
    }

    fn try_claim_in_flight(&self, request_id: &str) -> Option<InFlightGuard> {
        let mut guard = self.in_flight.lock().unwrap();
        if guard.insert(request_id.to_string()) {
            Some(InFlightGuard {
                in_flight: Arc::clone(&self.in_flight),
                request_id: request_id.to_string(),
            })
        } else {
            None
        }
    }

    fn build_entry(
        &self,
        peer_name: &str,
        target_session_id: &str,
        sender_agent: Option<&str>,
        target_agent: Option<&str>,
        body: String,
        content_type: Option<&str>,
    ) -> io::Result<OutboxEntry> {
        let content_type = content_type.unwrap_or(DEFAULT_CONTENT_TYPE).to_string();
        let now = unix_now_secs();
        let entry = OutboxEntry {
            request_id: generate_request_id(),
            peer_name: peer_name.to_string(),
            target_session_id: target_session_id.to_string(),
            sender_agent: sender_agent.filter(|a| *a != "main").map(ToOwned::to_owned),
            target_agent: target_agent.filter(|a| *a != "main").map(ToOwned::to_owned),
            content_type,
            body,
            queued_at_secs: now,
            expires_at_secs: now.saturating_add(self.ttl_secs),
            attempts: 0,
        };
        validate_entry(&entry)?;
        Ok(entry)
    }

    fn save_entry(&self, entry: &OutboxEntry) -> io::Result<()> {
        crate::auth::create_dir_owner_only(&self.dir)?;
        let path = self.entry_path(&entry.request_id)?;
        let bytes = serde_json::to_vec(entry)?;
        crate::write_atomic(&path, &bytes)
    }

    fn enforce_capacity(&self, now_secs: u64) -> io::Result<()> {
        let entries = self.list()?;
        if entries.len() < self.capacity {
            return Ok(());
        }
        // Purge expired entries before declaring the outbox full.
        let mut live = 0usize;
        for entry in entries {
            if now_secs >= entry.expires_at_secs {
                let _ = self.remove(&entry.request_id);
            } else {
                live += 1;
            }
        }
        if live >= self.capacity {
            return Err(io::Error::other(format!(
                "outbox capacity exceeded ({} queued entries)",
                self.capacity
            )));
        }
        Ok(())
    }
}

fn validate_entry(entry: &OutboxEntry) -> io::Result<()> {
    if !is_valid_request_id(&entry.request_id) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid outbox request_id: must be non-empty ASCII alphanumeric",
        ));
    }
    if entry.peer_name.trim().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "outbox peer_name must not be empty",
        ));
    }
    if entry.target_session_id.trim().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "outbox target_session_id must not be empty",
        ));
    }
    if entry.body.len() > MAX_MESSAGE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "peer message exceeds byte limit",
        ));
    }
    if !is_allowed_envelope_content_type(&entry.content_type) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "unsupported message content_type {:?}; expected text/* or a supported hrdr control media type",
                entry.content_type
            ),
        ));
    }
    Ok(())
}

fn read_entry_file(path: &Path, expected_request_id: &str) -> io::Result<Option<OutboxEntry>> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "outbox entry must be a regular file",
        ));
    }
    let bytes = std::fs::read(path)?;
    let entry: OutboxEntry = serde_json::from_slice(&bytes)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    if entry.request_id != expected_request_id || !is_valid_request_id(&entry.request_id) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "outbox entry request_id does not match filename",
        ));
    }
    Ok(Some(entry))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::messaging::{
        InstallKey,
        NetworkListener,
        PeerTransport,
        PeerTrust,
    };
    use crate::seam::Mailbox;
    use std::net::{
        Ipv4Addr,
        SocketAddr,
    };

    fn paired_peer_config(name: &str, port: u16, key: &InstallKey) -> PeerConfig {
        PeerConfig {
            name: name.to_string(),
            host: "127.0.0.1".to_string(),
            port,
            public_key: Some(key.public_key_b64()),
            noise_public_key: Some(key.noise_keypair().public_key_b64()),
            transport: PeerTransport::Tcp,
        }
    }

    async fn bind_receiver(
        session_id: &str,
        server_key: Arc<InstallKey>,
        trusted_client: &InstallKey,
        mailbox: Arc<Mailbox>,
        port: u16,
    ) -> NetworkListener {
        let mut trust = PeerTrust::new();
        trust.insert_install_key(trusted_client, Some("box-sender".into()));
        NetworkListener::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
            session_id.to_string(),
            "receiver".to_string(),
            "/srv/receiver".to_string(),
            Some("box-receiver".to_string()),
            server_key,
            Arc::new(Mutex::new(trust)),
            mailbox,
            None,
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn immediate_delivery_removes_outbox_file_and_delivers_once_to_mailbox() {
        let dir = tempfile::tempdir().unwrap();
        let outbox = Outbox::open(dir.path().join("outbox"))
            .unwrap()
            .with_wait_duration(Duration::from_secs(2))
            .with_send_retry_delay(Duration::from_millis(25));

        let sender_key = Arc::new(InstallKey::generate());
        let receiver_key = Arc::new(InstallKey::generate());
        let mailbox = Mailbox::new();
        let listener = bind_receiver(
            "remote-sess-1",
            Arc::clone(&receiver_key),
            &sender_key,
            Arc::clone(&mailbox),
            0,
        )
        .await;

        let transport = NetworkTransport::new(
            Arc::clone(&sender_key),
            "sender-sess".into(),
            "sender".into(),
            "/srv/sender".into(),
            Some("box-sender".into()),
        );
        let remote = RemotePeer {
            addr: listener.local_addr(),
            noise_public_key: listener.noise_public_key(),
            machine: Some("box-receiver".into()),
        };

        let outcome = outbox
            .send_and_wait(
                &transport,
                &remote,
                "box-receiver",
                "remote-sess-1",
                "hello immediate".into(),
                None,
            )
            .await
            .unwrap();
        assert_eq!(outcome, OutboxDeliveryOutcome::Delivered);
        assert!(outbox.is_empty().unwrap());

        let delivered = mailbox.try_recv().expect("message delivered to mailbox");
        assert_eq!(delivered.body.sent, "hello immediate");
        assert!(mailbox.try_recv().is_none(), "must deliver exactly once");

        listener.close().await;
    }

    #[tokio::test]
    async fn offline_peer_queues_entry_on_disk_and_delivers_once_when_peer_returns() {
        let dir = tempfile::tempdir().unwrap();
        let outbox_dir = dir.path().join("outbox");
        let outbox = Outbox::open(outbox_dir.clone())
            .unwrap()
            .with_wait_duration(Duration::from_millis(120))
            .with_send_retry_delay(Duration::from_millis(25));

        let sender_key = Arc::new(InstallKey::generate());
        let receiver_key = Arc::new(InstallKey::generate());

        // Reserve an ephemeral port and close it so the peer is initially offline.
        let probe_sock = tokio::net::TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let port = probe_sock.local_addr().unwrap().port();
        drop(probe_sock);

        let transport = NetworkTransport::new(
            Arc::clone(&sender_key),
            "sender-sess".into(),
            "sender".into(),
            "/srv/sender".into(),
            Some("box-sender".into()),
        );
        let peer_cfg = paired_peer_config("box-receiver", port, &receiver_key);
        let remote = peer_cfg.to_remote_peer().unwrap();

        let outcome = outbox
            .send_and_wait(
                &transport,
                &remote,
                "box-receiver",
                "remote-sess-offline",
                "deliver when back".into(),
                Some("text/plain"),
            )
            .await
            .unwrap();
        let request_id = match outcome {
            OutboxDeliveryOutcome::QueuedOffline {
                request_id,
                peer_name,
            } => {
                assert_eq!(peer_name, "box-receiver");
                request_id
            }
            other => panic!("expected QueuedOffline, got {other:?}"),
        };

        // Entry is persisted on disk with owner-only permissions on Unix.
        let entry_path = outbox.entry_path(&request_id).unwrap();
        assert!(entry_path.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = std::fs::metadata(&outbox_dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700, "outbox dir should be 0700");
            let file_mode = std::fs::metadata(&entry_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(file_mode, 0o600, "outbox file should be 0600");
        }
        let persisted = outbox.get(&request_id).unwrap().expect("queued entry");
        assert_eq!(persisted.body, "deliver when back");
        assert_eq!(persisted.content_type, "text/plain");
        assert!(persisted.attempts >= 1);

        // Peer comes online on the same port.
        let mailbox = Mailbox::new();
        let listener = bind_receiver(
            "remote-sess-offline",
            Arc::clone(&receiver_key),
            &sender_key,
            Arc::clone(&mailbox),
            port,
        )
        .await;

        let report = outbox
            .flush_once(&transport, &[peer_cfg], unix_now_secs())
            .await
            .unwrap();
        assert_eq!(
            report,
            OutboxFlushReport {
                delivered: 1,
                rejected: 0,
                expired: 0,
                deferred: 0,
            }
        );
        assert!(!entry_path.exists());
        assert!(outbox.is_empty().unwrap());

        let delivered = mailbox.try_recv().expect("flushed message delivered");
        assert_eq!(delivered.body.sent, "deliver when back");
        assert!(mailbox.try_recv().is_none(), "must deliver exactly once");

        listener.close().await;
    }

    #[tokio::test]
    async fn retry_with_same_request_id_after_acceptance_does_not_double_deliver() {
        let dir = tempfile::tempdir().unwrap();
        let outbox = Outbox::open(dir.path().join("outbox")).unwrap();

        let sender_key = Arc::new(InstallKey::generate());
        let receiver_key = Arc::new(InstallKey::generate());
        let mailbox = Mailbox::new();
        let listener = bind_receiver(
            "remote-dedupe",
            Arc::clone(&receiver_key),
            &sender_key,
            Arc::clone(&mailbox),
            0,
        )
        .await;

        let transport = NetworkTransport::new(
            Arc::clone(&sender_key),
            "sender-sess".into(),
            "sender".into(),
            "/srv/sender".into(),
            Some("box-sender".into()),
        );
        let peer_cfg =
            paired_peer_config("box-receiver", listener.local_addr().port(), &receiver_key);
        let remote = peer_cfg.to_remote_peer().unwrap();

        let now = unix_now_secs();
        let entry = OutboxEntry {
            request_id: "fixedreqid0000000000000000000001".into(),
            peer_name: "box-receiver".into(),
            target_session_id: "remote-dedupe".into(),
            sender_agent: None,
            target_agent: None,
            content_type: DEFAULT_CONTENT_TYPE.into(),
            body: "idempotent payload".into(),
            queued_at_secs: now,
            expires_at_secs: now + OUTBOX_TTL_SECS,
            attempts: 0,
        };

        // First send succeeds on the wire (simulating a crash before deleting the outbox file).
        let env = transport
            .sign_envelope_with_id(
                &entry.request_id,
                &entry.target_session_id,
                &entry.content_type,
                entry.body.clone(),
            )
            .unwrap();
        assert_eq!(
            transport.send_envelope(&remote, env, None).await.unwrap(),
            SendStatus::Accepted
        );

        // Re-queue the exact same entry and flush_once: receiver dedupes and returns Accepted.
        outbox.enqueue(&entry).unwrap();
        let report = outbox
            .flush_once(&transport, &[peer_cfg], now)
            .await
            .unwrap();
        assert_eq!(report.delivered, 1);
        assert!(outbox.is_empty().unwrap());

        let delivered = mailbox.try_recv().expect("first delivery present");
        assert_eq!(delivered.body.sent, "idempotent payload");
        assert!(
            mailbox.try_recv().is_none(),
            "receiver RequestDedupe must prevent duplicate delivery"
        );

        listener.close().await;
    }

    #[tokio::test]
    async fn permanent_refusal_removes_outbox_file_and_returns_rejected_without_retrying() {
        let dir = tempfile::tempdir().unwrap();
        let outbox = Outbox::open(dir.path().join("outbox"))
            .unwrap()
            .with_wait_duration(Duration::from_secs(2))
            .with_send_retry_delay(Duration::from_millis(25));

        let sender_key = Arc::new(InstallKey::generate());
        let receiver_key = Arc::new(InstallKey::generate());
        let mailbox = Mailbox::new();
        // Listener serves "actual-session", so addressing "wrong-session" returns Unauthorized.
        let listener = bind_receiver(
            "actual-session",
            Arc::clone(&receiver_key),
            &sender_key,
            Arc::clone(&mailbox),
            0,
        )
        .await;

        let transport = NetworkTransport::new(
            Arc::clone(&sender_key),
            "sender-sess".into(),
            "sender".into(),
            "/srv/sender".into(),
            Some("box-sender".into()),
        );
        let remote = RemotePeer {
            addr: listener.local_addr(),
            noise_public_key: listener.noise_public_key(),
            machine: Some("box-receiver".into()),
        };

        let started = Instant::now();
        let outcome = outbox
            .send_and_wait(
                &transport,
                &remote,
                "box-receiver",
                "wrong-session",
                "should be refused".into(),
                None,
            )
            .await
            .unwrap();
        assert_eq!(
            outcome,
            OutboxDeliveryOutcome::Rejected {
                status: SendStatus::Unauthorized
            }
        );
        // Must return immediately without sleeping out the 2s wait window.
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(outbox.is_empty().unwrap());
        assert!(mailbox.is_empty());

        listener.close().await;
    }

    #[tokio::test]
    async fn thirty_day_ttl_expiry_purges_undelivered_outbox_entry_from_disk() {
        let dir = tempfile::tempdir().unwrap();
        let outbox = Outbox::open(dir.path().join("outbox")).unwrap();

        let sender_key = Arc::new(InstallKey::generate());
        let transport = NetworkTransport::new(
            sender_key,
            "sender-sess".into(),
            "sender".into(),
            "/srv/sender".into(),
            None,
        );

        let queued_at = 1_700_000_000u64;
        let entry = OutboxEntry {
            request_id: "expiredentry00000000000000000001".into(),
            peer_name: "missing-peer".into(),
            target_session_id: "remote-sess".into(),
            sender_agent: None,
            target_agent: None,
            content_type: DEFAULT_CONTENT_TYPE.into(),
            body: "never delivered".into(),
            queued_at_secs: queued_at,
            expires_at_secs: queued_at + OUTBOX_TTL_SECS,
            attempts: 3,
        };
        outbox.enqueue(&entry).unwrap();
        assert_eq!(outbox.len().unwrap(), 1);

        // One second before expiry: still deferred, kept on disk.
        let before = outbox
            .flush_once(&transport, &[], queued_at + OUTBOX_TTL_SECS - 1)
            .await
            .unwrap();
        assert_eq!(before.expired, 0);
        assert_eq!(before.deferred, 1);
        assert_eq!(outbox.len().unwrap(), 1);

        // At exact 30-day TTL boundary: purged from disk.
        let at_expiry = outbox
            .flush_once(&transport, &[], queued_at + OUTBOX_TTL_SECS)
            .await
            .unwrap();
        assert_eq!(at_expiry.expired, 1);
        assert_eq!(at_expiry.deferred, 0);
        assert!(outbox.is_empty().unwrap());
        assert!(!outbox.entry_path(&entry.request_id).unwrap().exists());
    }

    #[test]
    fn outbox_entry_debug_redacts_body_and_rejects_unsafe_request_id_traversal() {
        let dir = tempfile::tempdir().unwrap();
        let outbox = Outbox::open(dir.path().join("outbox")).unwrap();

        let entry = OutboxEntry {
            request_id: "safeid1234".into(),
            peer_name: "box2".into(),
            target_session_id: "sess-1".into(),
            sender_agent: None,
            target_agent: None,
            content_type: DEFAULT_CONTENT_TYPE.into(),
            body: "TOP_SECRET_BODY_DO_NOT_LOG".into(),
            queued_at_secs: 100,
            expires_at_secs: 200,
            attempts: 1,
        };
        let debug_str = format!("{entry:?}");
        assert!(
            !debug_str.contains("TOP_SECRET_BODY_DO_NOT_LOG"),
            "Debug must redact body: {debug_str}"
        );
        assert!(
            debug_str.contains("body_bytes: 26"),
            "Debug should report body_bytes: {debug_str}"
        );

        for bad_id in [
            "",
            ".",
            "..",
            "../escape",
            "a/b",
            "a\\b",
            "id.json",
            "bad id",
            "bad\nid",
        ] {
            assert!(!is_valid_request_id(bad_id), "should reject {bad_id:?}");
            let err = outbox.entry_path(bad_id).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
            let mut bad_entry = entry.clone();
            bad_entry.request_id = bad_id.to_string();
            let enqueue_err = outbox.enqueue(&bad_entry).unwrap_err();
            assert_eq!(enqueue_err.kind(), io::ErrorKind::InvalidInput);
        }
    }

    #[tokio::test]
    async fn background_retry_loop_delivers_queued_entry_and_stops_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let outbox = Outbox::open(dir.path().join("outbox"))
            .unwrap()
            .with_retry_delay(Duration::from_millis(25));

        let sender_key = Arc::new(InstallKey::generate());
        let receiver_key = Arc::new(InstallKey::generate());
        let mailbox = Mailbox::new();
        let listener = bind_receiver(
            "remote-bg",
            Arc::clone(&receiver_key),
            &sender_key,
            Arc::clone(&mailbox),
            0,
        )
        .await;

        let transport = Arc::new(NetworkTransport::new(
            Arc::clone(&sender_key),
            "sender-sess".into(),
            "sender".into(),
            "/srv/sender".into(),
            Some("box-sender".into()),
        ));
        let peers = Arc::new(vec![paired_peer_config(
            "box-receiver",
            listener.local_addr().port(),
            &receiver_key,
        )]);

        outbox
            .enqueue_offline(
                "box-receiver",
                "remote-bg",
                "background delivery".into(),
                None,
            )
            .unwrap();
        assert_eq!(outbox.len().unwrap(), 1);

        let handle = outbox.spawn_retry_loop(Arc::clone(&transport), Arc::clone(&peers));

        let delivered = timeout(Duration::from_secs(2), async {
            loop {
                if let Some(env) = mailbox.try_recv() {
                    return env;
                }
                sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .expect("background retry loop delivered message");
        assert_eq!(delivered.body.sent, "background delivery");

        handle.stop().await;
        assert!(outbox.is_empty().unwrap());
        listener.close().await;
    }

    #[test]
    fn outbox_capacity_purges_expired_entries_before_refusing_new_enqueues() {
        let dir = tempfile::tempdir().unwrap();
        let outbox = Outbox::open(dir.path().join("outbox"))
            .unwrap()
            .with_capacity(2);

        let now = unix_now_secs();
        let make_entry = |id: &str, expires_at_secs: u64| OutboxEntry {
            request_id: id.into(),
            peer_name: "box2".into(),
            target_session_id: "sess-1".into(),
            sender_agent: None,
            target_agent: None,
            content_type: DEFAULT_CONTENT_TYPE.into(),
            body: "payload".into(),
            queued_at_secs: now.saturating_sub(100),
            expires_at_secs,
            attempts: 0,
        };

        // Fill to capacity with one expired entry and one live entry.
        outbox
            .enqueue(&make_entry("expired001", now.saturating_sub(1)))
            .unwrap();
        outbox
            .enqueue(&make_entry("live001", now + OUTBOX_TTL_SECS))
            .unwrap();
        assert_eq!(outbox.len().unwrap(), 2);

        // Enqueuing another live entry purges the expired entry first and succeeds.
        outbox
            .enqueue(&make_entry("live002", now + OUTBOX_TTL_SECS))
            .unwrap();
        assert_eq!(outbox.len().unwrap(), 2);
        assert!(outbox.get("expired001").unwrap().is_none());

        // Now all 2 slots are live: a third enqueue is refused.
        let err = outbox
            .enqueue(&make_entry("live003", now + OUTBOX_TTL_SECS))
            .unwrap_err();
        assert!(
            err.to_string().contains("outbox capacity exceeded"),
            "unexpected error: {err}"
        );
        assert_eq!(outbox.len().unwrap(), 2);
    }

    #[test]
    fn outbox_read_refuses_symlinks_and_mismatched_request_id_stem() {
        let dir = tempfile::tempdir().unwrap();
        let outbox = Outbox::open(dir.path().join("outbox")).unwrap();

        let now = unix_now_secs();
        let mismatched = OutboxEntry {
            request_id: "actualid001".into(),
            peer_name: "box2".into(),
            target_session_id: "sess-1".into(),
            sender_agent: None,
            target_agent: None,
            content_type: DEFAULT_CONTENT_TYPE.into(),
            body: "payload".into(),
            queued_at_secs: now,
            expires_at_secs: now + OUTBOX_TTL_SECS,
            attempts: 0,
        };
        let wrong_path = outbox.entry_path("differentstem001").unwrap();
        std::fs::write(&wrong_path, serde_json::to_vec(&mismatched).unwrap()).unwrap();

        let err = outbox.get("differentstem001").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(
            outbox.list().unwrap().is_empty(),
            "list() must skip entries whose request_id does not match filename stem"
        );

        #[cfg(unix)]
        {
            let outside = dir.path().join("outside.json");
            let valid = OutboxEntry {
                request_id: "symlinkid001".into(),
                ..mismatched
            };
            std::fs::write(&outside, serde_json::to_vec(&valid).unwrap()).unwrap();
            let link_path = outbox.entry_path("symlinkid001").unwrap();
            std::os::unix::fs::symlink(&outside, &link_path).unwrap();

            let err = outbox.get("symlinkid001").unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
            assert!(
                outbox.list().unwrap().is_empty(),
                "list() must skip symlinked outbox files"
            );
        }
    }

    #[tokio::test]
    async fn flush_once_skips_in_flight_entry_without_resurrecting_deleted_file() {
        let dir = tempfile::tempdir().unwrap();
        let outbox = Outbox::open(dir.path().join("outbox"))
            .unwrap()
            .with_wait_duration(Duration::from_millis(250))
            .with_send_retry_delay(Duration::from_millis(50));

        let sender_key = Arc::new(InstallKey::generate());
        let receiver_key = Arc::new(InstallKey::generate());

        // Bind a TCP listener that accepts a connection and stalls before Noise
        // completes, keeping `send_and_wait` active while `flush_once` runs.
        let stall_listener =
            tokio::net::TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
                .await
                .unwrap();
        let port = stall_listener.local_addr().unwrap().port();
        let stall_task = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = stall_listener.accept().await {
                held.push(stream);
            }
        });

        let transport = Arc::new(NetworkTransport::new(
            Arc::clone(&sender_key),
            "sender-sess".into(),
            "sender".into(),
            "/srv/sender".into(),
            Some("box-sender".into()),
        ));
        let peer_cfg = paired_peer_config("box-receiver", port, &receiver_key);
        let remote = peer_cfg.to_remote_peer().unwrap();

        let outbox_send = outbox.clone();
        let transport_send = Arc::clone(&transport);
        let send_task = tokio::spawn(async move {
            outbox_send
                .send_and_wait(
                    &transport_send,
                    &remote,
                    "box-receiver",
                    "remote-sess",
                    "in flight body".into(),
                    None,
                )
                .await
        });

        // Wait until `send_and_wait` has persisted the entry on disk and is in flight.
        timeout(Duration::from_secs(1), async {
            while outbox.len().unwrap() == 0 {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("send_and_wait persisted entry");

        // Concurrent `flush_once` must see the entry as in-flight and defer it
        // immediately without touching the file or incrementing attempts.
        let before = outbox.list().unwrap();
        assert_eq!(before.len(), 1);
        let report = outbox
            .flush_once(&transport, std::slice::from_ref(&peer_cfg), unix_now_secs())
            .await
            .unwrap();
        assert_eq!(report.deferred, 1);
        assert_eq!(report.delivered, 0);

        // Wait for `send_and_wait` to finish and release the in-flight guard.
        let outcome = send_task.await.unwrap().unwrap();
        let request_id = match outcome {
            OutboxDeliveryOutcome::QueuedOffline { request_id, .. } => request_id,
            other => panic!("expected QueuedOffline, got {other:?}"),
        };

        // Simulate the entry being deleted while an in-flight guard is held, then
        // released: a subsequent flush must not resurrect the deleted file.
        outbox.remove(&request_id).unwrap();
        let after_delete = outbox
            .flush_once(&transport, &[peer_cfg], unix_now_secs())
            .await
            .unwrap();
        assert_eq!(after_delete, OutboxFlushReport::default());
        assert!(!outbox.entry_path(&request_id).unwrap().exists());

        stall_task.abort();
    }

    #[tokio::test]
    async fn offline_enqueue_preserves_sender_and_target_agent_across_reload_and_refuses_subagent_target()
     {
        let dir = tempfile::tempdir().unwrap();
        let outbox_dir = dir.path().join("outbox");
        let outbox = Outbox::open(outbox_dir.clone()).unwrap();

        let sender_key = Arc::new(InstallKey::generate());
        let receiver_key = Arc::new(InstallKey::generate());

        // Enqueue offline entries carrying sub-agent sender_agent and target_agent.
        let to_main = outbox
            .enqueue_offline_as(
                "box-receiver",
                "remote-sess-child",
                Some("task#5"),
                None,
                "offline from task 5".into(),
                None,
            )
            .unwrap();
        let to_subagent = outbox
            .enqueue_offline_as(
                "box-receiver",
                "remote-sess-child",
                Some("task#5"),
                Some("task#9"),
                "offline for task 9".into(),
                None,
            )
            .unwrap();

        // Reload from disk via a fresh Outbox instance and verify both fields survive.
        let reloaded = Outbox::open(outbox_dir).unwrap();
        let reloaded_main = reloaded.get(&to_main.request_id).unwrap().unwrap();
        assert_eq!(reloaded_main.sender_agent.as_deref(), Some("task#5"));
        assert_eq!(reloaded_main.target_agent, None);

        let reloaded_sub = reloaded.get(&to_subagent.request_id).unwrap().unwrap();
        assert_eq!(reloaded_sub.sender_agent.as_deref(), Some("task#5"));
        assert_eq!(reloaded_sub.target_agent.as_deref(), Some("task#9"));

        // Receiver comes online: the main-targeted entry is delivered, while the
        // entry targeting `task#9` is refused (cross-session sub-agent targets are
        // unauthorized and never touch a mailbox).
        let mailbox = Mailbox::new();
        let listener = bind_receiver(
            "remote-sess-child",
            Arc::clone(&receiver_key),
            &sender_key,
            Arc::clone(&mailbox),
            0,
        )
        .await;
        let port = listener.local_addr().port();

        let transport = NetworkTransport::new(
            Arc::clone(&sender_key),
            "sender-sess".into(),
            "sender".into(),
            "/srv/sender".into(),
            Some("box-sender".into()),
        );
        let peer_cfg = paired_peer_config("box-receiver", port, &receiver_key);

        let report = reloaded
            .flush_once(&transport, &[peer_cfg], unix_now_secs())
            .await
            .unwrap();
        assert_eq!(report.delivered, 1, "entry targeting main must deliver");
        assert_eq!(
            report.rejected, 1,
            "entry targeting another session's task#9 must be refused as unauthorized"
        );
        assert_eq!(report.deferred, 0);

        let delivered = mailbox.try_recv().expect("flushed child message delivered");
        assert_eq!(delivered.body.sent, "offline from task 5");
        assert!(
            matches!(
                &delivered.from,
                crate::Origin::Peer(id, crate::PeerKind::MainToMain) if id.agent == "task#5" && id.session_id == "sender-sess"
            ),
            "re-signed outbox retry must carry verified ChildKey identity task#5, got {:?}",
            delivered.from
        );
        assert!(
            mailbox.try_recv().is_none(),
            "message targeting task#9 must not land in main mailbox"
        );

        listener.close().await;
    }
}
