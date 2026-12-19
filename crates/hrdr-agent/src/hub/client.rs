//! Outbound persistent Noise IK client connecting a `hrdr` session to `hrdr hub`.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::{interval, sleep, timeout};

use super::protocol::{
    HUB_PRODUCER_SEQ_MAX, HubCommand, HubEvent, HubEventUpload, HubFrame, HubSessionRegistration,
    bound_hub_event, generate_hub_epoch, noise_connect_to_hub, read_hub_frame_unbounded,
    validate_hub_event_upload, validate_hub_registration, write_hub_frame,
};
use crate::config::HubConfig;
use crate::messaging::identity::{
    DEFAULT_CLOCK_SKEW_SECS, InstallKey, NOISE_KEY_LENGTH, RequestDedupe, fingerprint_from_bytes,
    unix_now_secs,
};
use crate::messaging::peers::{decode_ed25519_public_key, decode_noise_public_key};

/// Initial backoff delay after a failed hub connection attempt.
pub const HUB_RECONNECT_INITIAL_DELAY: Duration = Duration::from_secs(1);

/// Maximum backoff delay between hub reconnect attempts.
pub const HUB_RECONNECT_MAX_DELAY: Duration = Duration::from_secs(30);

/// Interval between outbound session heartbeats while connected.
pub const HUB_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);

/// Per-operation I/O deadline for TCP connect, Noise IK handshake, and writes.
pub const HUB_IO_DEADLINE: Duration = Duration::from_secs(10);

/// Maximum number of recent [`HubEventUpload`]s retained for replay on reconnect.
pub const HUB_REPLAY_CAPACITY: usize = 256;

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
        let addr = cfg
            .addr
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "hub.addr is not configured".to_string())?
            .to_string();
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
    ack: Option<mpsc::UnboundedSender<AckEnvelope>>,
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
        let _ = tx.send(AckEnvelope {
            frame: HubFrame::CommandAck {
                request_id: std::mem::take(&mut self.request_id),
                ok,
                error,
            },
            flushed: Some(flushed_tx),
        });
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

enum OutboundMsg {
    Event(HubEventUpload),
    Register(HubSessionRegistration),
}

struct SharedClientState {
    status: Mutex<HubConnectionStatus>,
    registration: Mutex<HubSessionRegistration>,
    producer_epoch: String,
    next_seq: Mutex<u64>,
}

/// Factory namespace for starting an outbound hub client task.
pub struct HubClient;

impl HubClient {
    /// Start a persistent outbound Noise IK connection to the configured hub.
    ///
    /// The returned [`HubClientHandle`] owns the background task and cleanly
    /// terminates it when dropped.
    pub fn start(
        install_key: InstallKey,
        config: HubClientConfig,
        initial_registration: HubSessionRegistration,
    ) -> HubClientHandle {
        let shared = Arc::new(SharedClientState {
            status: Mutex::new(HubConnectionStatus::Connecting),
            registration: Mutex::new(initial_registration),
            producer_epoch: generate_hub_epoch(),
            next_seq: Mutex::new(1),
        });
        let (outbound_tx, outbound_rx) = mpsc::unbounded_channel();
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();

        let task_shared = Arc::clone(&shared);
        let task_config = config.clone();
        let task = tokio::spawn(async move {
            run_client_loop(install_key, task_config, task_shared, outbound_rx, cmd_tx).await;
        });

        HubClientHandle {
            config,
            shared,
            outbound_tx,
            commands: Some(cmd_rx),
            task,
        }
    }
}

/// Handle to a running outbound [`HubClient`] task.
pub struct HubClientHandle {
    config: HubClientConfig,
    shared: Arc<SharedClientState>,
    outbound_tx: mpsc::UnboundedSender<OutboundMsg>,
    commands: Option<mpsc::UnboundedReceiver<VerifiedHubCommand>>,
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
        let _ = enqueue_event(&self.shared, &self.outbound_tx, event);
    }

    /// Update the session metadata snapshot and publish it to the hub.
    ///
    /// Invalid registrations (over the protocol metadata bounds) are ignored so
    /// oversized metadata is never stored or sent.
    pub fn update_registration(&self, reg: HubSessionRegistration) {
        if validate_hub_registration(&reg).is_err() {
            return;
        }
        *self.shared.registration.lock().unwrap() = reg.clone();
        let _ = self.outbound_tx.send(OutboundMsg::Register(reg));
    }

    /// Current connection state of the outbound hub link.
    pub fn status(&self) -> HubConnectionStatus {
        self.shared.status.lock().unwrap().clone()
    }

    /// Take ownership of the inbound verified-command receiver (e.g. to bridge
    /// into a frontend event loop).
    pub fn take_commands(&mut self) -> Option<mpsc::UnboundedReceiver<VerifiedHubCommand>> {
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

async fn run_client_loop(
    install_key: InstallKey,
    config: HubClientConfig,
    shared: Arc<SharedClientState>,
    mut outbound_rx: mpsc::UnboundedReceiver<OutboundMsg>,
    cmd_tx: mpsc::UnboundedSender<VerifiedHubCommand>,
) {
    let hub_noise_pk = match config.decode_and_verify_keys() {
        Ok(pk) => pk,
        Err(err) => {
            *shared.status.lock().unwrap() = HubConnectionStatus::Reconnecting {
                attempt: 1,
                last_error: err,
            };
            return;
        }
    };
    if let Err(err) = validate_hub_registration(&shared.registration.lock().unwrap()) {
        *shared.status.lock().unwrap() = HubConnectionStatus::Reconnecting {
            attempt: 1,
            last_error: format!("invalid hub registration: {err}"),
        };
        return;
    }

    let local_noise = install_key.noise_keypair();
    let mut dedupe = RequestDedupe::default();
    let mut replay_buf: VecDeque<HubEventUpload> = VecDeque::with_capacity(HUB_REPLAY_CAPACITY);
    let mut attempt: u32 = 0;
    let mut backoff = HUB_RECONNECT_INITIAL_DELAY;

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
                attempt = attempt.saturating_add(1);
                *shared.status.lock().unwrap() = HubConnectionStatus::Reconnecting {
                    attempt,
                    last_error: err.to_string(),
                };
                // Drain outbound events into the bounded replay buffer while offline.
                let sleep_fut = sleep(backoff);
                tokio::pin!(sleep_fut);
                loop {
                    tokio::select! {
                        () = &mut sleep_fut => break,
                        msg = outbound_rx.recv() => match msg {
                            Some(OutboundMsg::Event(env)) => push_replay(&mut replay_buf, env),
                            Some(OutboundMsg::Register(_)) => {}
                            None => return,
                        }
                    }
                }
                backoff = (backoff.saturating_mul(2)).min(HUB_RECONNECT_MAX_DELAY);
                continue;
            }
        };

        let (mut reader, mut writer) = noise_stream.into_split();

        // Send initial registration + any buffered replay events.
        let initial_reg = shared.registration.lock().unwrap().clone();
        if let Err(err) = write_hub_frame(
            &mut writer,
            &HubFrame::Register(initial_reg),
            HUB_IO_DEADLINE,
        )
        .await
        {
            attempt = attempt.saturating_add(1);
            *shared.status.lock().unwrap() = HubConnectionStatus::Reconnecting {
                attempt,
                last_error: err.to_string(),
            };
            sleep(backoff).await;
            backoff = (backoff.saturating_mul(2)).min(HUB_RECONNECT_MAX_DELAY);
            continue;
        }

        let mut replay_ok = true;
        for env in &replay_buf {
            if let Err(err) =
                write_hub_frame(&mut writer, &HubFrame::Event(env.clone()), HUB_IO_DEADLINE).await
            {
                attempt = attempt.saturating_add(1);
                *shared.status.lock().unwrap() = HubConnectionStatus::Reconnecting {
                    attempt,
                    last_error: err.to_string(),
                };
                replay_ok = false;
                break;
            }
        }
        if !replay_ok {
            sleep(backoff).await;
            backoff = (backoff.saturating_mul(2)).min(HUB_RECONNECT_MAX_DELAY);
            continue;
        }

        // Connection established and registered.
        attempt = 0;
        backoff = HUB_RECONNECT_INITIAL_DELAY;
        *shared.status.lock().unwrap() = HubConnectionStatus::Connected;

        // Spawn dedicated reader task so `read_hub_frame_unbounded` is never
        // cancelled mid-frame by outbound writes or heartbeats.
        let (ack_tx, mut ack_rx) = mpsc::unbounded_channel::<AckEnvelope>();
        let (reader_done_tx, mut reader_done_rx) = tokio::sync::oneshot::channel::<String>();
        let reader_shared = Arc::clone(&shared);
        let expected_fp = config.hub_fingerprint.clone();
        let reader_cmd_tx = cmd_tx.clone();
        // Move `dedupe` into the reader task and recover it when the connection ends
        // so deduplication persists across reconnects.
        let dedupe_mutex = Arc::new(Mutex::new(dedupe));
        let reader_dedupe = Arc::clone(&dedupe_mutex);

        let mut reader_guard = AbortTaskOnDrop(Some(tokio::spawn(async move {
            loop {
                let frame = match read_hub_frame_unbounded(&mut reader).await {
                    Ok(f) => f,
                    Err(err) => {
                        let _ = reader_done_tx.send(err.to_string());
                        break;
                    }
                };
                if let HubFrame::Command(signed) = frame {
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
                                let _ = ack_tx.send(AckEnvelope {
                                    frame: HubFrame::CommandAck {
                                        request_id: req_id,
                                        ok: false,
                                        error: Some("duplicate request_id".to_string()),
                                    },
                                    flushed: None,
                                });
                            } else {
                                let _ = reader_cmd_tx.send(VerifiedHubCommand {
                                    request_id: signed.request_id,
                                    ts: signed.ts,
                                    session_id: signed.session_id,
                                    command: signed.command,
                                    ack: Some(ack_tx.clone()),
                                });
                            }
                        }
                        Err(err) => {
                            let _ = ack_tx.send(AckEnvelope {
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
            }
        })));

        let mut heartbeat = interval(HUB_HEARTBEAT_INTERVAL);
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // First tick fires immediately; skip it since we just sent Register.
        heartbeat.tick().await;

        let disconnect_reason: Option<String> = loop {
            tokio::select! {
                res = &mut reader_done_rx => {
                    break Some(res.unwrap_or_else(|_| "hub reader closed".to_string()));
                }
                ack = ack_rx.recv() => {
                    if let Some(ack) = ack {
                        match write_hub_frame(&mut writer, &ack.frame, HUB_IO_DEADLINE).await {
                            Ok(()) => {
                                if let Some(flushed) = ack.flushed {
                                    let _ = flushed.send(());
                                }
                            }
                            Err(err) => break Some(err.to_string()),
                        }
                    }
                }
                msg = outbound_rx.recv() => match msg {
                    Some(OutboundMsg::Event(env)) => {
                        push_replay(&mut replay_buf, env.clone());
                        if let Err(err) = write_hub_frame(&mut writer, &HubFrame::Event(env), HUB_IO_DEADLINE).await {
                            break Some(err.to_string());
                        }
                    }
                    Some(OutboundMsg::Register(reg)) => {
                        if let Err(err) = write_hub_frame(&mut writer, &HubFrame::Register(reg), HUB_IO_DEADLINE).await {
                            break Some(err.to_string());
                        }
                    }
                    None => {
                        break None;
                    }
                },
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
                        break Some(err.to_string());
                    }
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

        attempt = attempt.saturating_add(1);
        *shared.status.lock().unwrap() = HubConnectionStatus::Reconnecting {
            attempt,
            last_error: reason,
        };
        sleep(backoff).await;
        backoff = (backoff.saturating_mul(2)).min(HUB_RECONNECT_MAX_DELAY);
    }
}

fn push_replay(buf: &mut VecDeque<HubEventUpload>, env: HubEventUpload) {
    if buf.len() >= HUB_REPLAY_CAPACITY {
        buf.pop_front();
    }
    buf.push_back(env);
}

/// Bound and enqueue one event with an atomically allocated producer sequence.
fn enqueue_event(
    shared: &SharedClientState,
    outbound_tx: &mpsc::UnboundedSender<OutboundMsg>,
    event: HubEvent,
) -> bool {
    let (event, truncated) = bound_hub_event(event);
    let session_id = shared.registration.lock().unwrap().session_id.clone();
    let mut next_seq = shared.next_seq.lock().unwrap();
    let seq = *next_seq;
    if seq > HUB_PRODUCER_SEQ_MAX {
        return false;
    }
    let upload = HubEventUpload {
        seq,
        ts: unix_now_secs(),
        session_id,
        producer_epoch: shared.producer_epoch.clone(),
        event,
        truncated,
    };
    if validate_hub_event_upload(&upload).is_err() {
        return false;
    }
    if outbound_tx.send(OutboundMsg::Event(upload)).is_err() {
        return false;
    }
    *next_seq = seq + 1;
    true
}

/// Drop every queued acknowledgement envelope, resolving any `ack_flushed`
/// waiters immediately when the connection ends.
fn drain_ack_envelopes(ack_rx: &mut mpsc::UnboundedReceiver<AckEnvelope>) {
    while let Ok(ack) = ack_rx.try_recv() {
        drop(ack);
    }
}

#[cfg(test)]
mod tests {
    use tokio::net::TcpListener;

    use super::*;
    use crate::hub::protocol::{HubCapabilities, HubRunState, SignedHubCommand, noise_accept_node};

    fn sample_registration(session_id: &str) -> HubSessionRegistration {
        HubSessionRegistration {
            session_id: session_id.to_string(),
            session_name: "demo".to_string(),
            machine: "workstation".to_string(),
            cwd: "/tmp/demo".to_string(),
            provider: "openai".to_string(),
            model: "gpt-5".to_string(),
            run_state: HubRunState::Idle,
            capabilities: HubCapabilities::default(),
        }
    }

    #[tokio::test]
    async fn hub_client_connects_over_noise_ik_streams_events_and_dedupes_signed_commands() {
        let hub_key = InstallKey::generate();
        let node_key = InstallKey::generate();
        let expected_node_noise = node_key.noise_keypair().public;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let config = HubClientConfig::for_install_key(addr.to_string(), &hub_key);

        let server = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let (mut stream, remote_static) = noise_accept_node(
                sock,
                &hub_key.noise_keypair(),
                |k| *k == expected_node_noise,
                Duration::from_secs(5),
            )
            .await
            .unwrap();
            assert_eq!(remote_static, expected_node_noise);

            // 1. Receive Register frame.
            let reg_frame = stream.read_frame(Duration::from_secs(5)).await.unwrap();
            match reg_frame {
                HubFrame::Register(reg) => {
                    assert_eq!(reg.session_id, "sess-alpha");
                    assert_eq!(reg.session_name, "demo");
                }
                other => panic!("expected Register frame, got {other:?}"),
            }

            // 2. Receive streamed TextDelta event.
            let ev_frame = stream.read_frame(Duration::from_secs(5)).await.unwrap();
            match ev_frame {
                HubFrame::Event(upload) => {
                    assert_eq!(upload.seq, 1);
                    assert_eq!(upload.session_id, "sess-alpha");
                    assert_eq!(upload.producer_epoch.len(), 32);
                    assert!(
                        upload
                            .producer_epoch
                            .bytes()
                            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                    );
                    assert!(!upload.truncated);
                    assert_eq!(
                        upload.event,
                        HubEvent::TextDelta {
                            text: "hello hub".to_string()
                        }
                    );
                }
                other => panic!("expected Event frame, got {other:?}"),
            }

            // 3. Send a valid signed command, then replay the exact same request_id.
            let cmd = SignedHubCommand::new_signed(
                &hub_key,
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                unix_now_secs(),
                "sess-alpha",
                HubCommand::Prompt {
                    text: "ping".to_string(),
                },
            );
            stream
                .write_frame(&HubFrame::Command(cmd.clone()), Duration::from_secs(5))
                .await
                .unwrap();
            let ack1 = stream.read_frame(Duration::from_secs(5)).await.unwrap();
            assert_eq!(
                ack1,
                HubFrame::CommandAck {
                    request_id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
                    ok: true,
                    error: None,
                }
            );

            // Replay same request_id -> must be rejected as duplicate!
            stream
                .write_frame(&HubFrame::Command(cmd), Duration::from_secs(5))
                .await
                .unwrap();
            let ack2 = stream.read_frame(Duration::from_secs(5)).await.unwrap();
            match ack2 {
                HubFrame::CommandAck {
                    request_id,
                    ok,
                    error,
                } => {
                    assert_eq!(request_id, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
                    assert!(!ok);
                    assert!(
                        error.as_deref().is_some_and(|e| e.contains("duplicate")),
                        "expected duplicate error, got {error:?}"
                    );
                }
                other => panic!("expected CommandAck, got {other:?}"),
            }

            // Send a second distinct command (Cancel) to prove the stream stays healthy.
            let cancel = SignedHubCommand::new_signed(
                &hub_key,
                "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                unix_now_secs(),
                "sess-alpha",
                HubCommand::Cancel,
            );
            stream
                .write_frame(&HubFrame::Command(cancel), Duration::from_secs(5))
                .await
                .unwrap();
            let ack3 = stream.read_frame(Duration::from_secs(5)).await.unwrap();
            assert_eq!(
                ack3,
                HubFrame::CommandAck {
                    request_id: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string(),
                    ok: true,
                    error: None,
                }
            );
        });

        let mut handle = HubClient::start(node_key, config, sample_registration("sess-alpha"));

        // Wait briefly for Connected status.
        timeout(Duration::from_secs(5), async {
            loop {
                if handle.status() == HubConnectionStatus::Connected {
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("hub client should connect");

        handle.send_event(HubEvent::TextDelta {
            text: "hello hub".to_string(),
        });

        let cmd1 = timeout(Duration::from_secs(5), handle.recv_command())
            .await
            .expect("should receive first command")
            .expect("command channel open");
        assert_eq!(cmd1.request_id, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        assert_eq!(
            cmd1.command,
            HubCommand::Prompt {
                text: "ping".to_string()
            }
        );
        cmd1.ack(true, None);

        // Next received command MUST be Cancel (the replayed Prompt was dropped by dedupe).
        let cmd2 = timeout(Duration::from_secs(5), handle.recv_command())
            .await
            .expect("should receive cancel command")
            .expect("command channel open");
        assert_eq!(cmd2.request_id, "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
        assert_eq!(cmd2.command, HubCommand::Cancel);
        cmd2.ack(true, None);

        server.await.unwrap();
    }

    #[tokio::test]
    async fn hub_client_acks_only_when_called_and_drop_sends_one_failure_ack() {
        let hub_key = InstallKey::generate();
        let node_key = InstallKey::generate();
        let expected_node_noise = node_key.noise_keypair().public;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let config = HubClientConfig::for_install_key(addr.to_string(), &hub_key);
        let (allow_ack_tx, allow_ack_rx) = tokio::sync::oneshot::channel::<()>();

        let server = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let (mut stream, _) = noise_accept_node(
                sock,
                &hub_key.noise_keypair(),
                |k| *k == expected_node_noise,
                Duration::from_secs(5),
            )
            .await
            .unwrap();
            let reg = stream.read_frame(Duration::from_secs(5)).await.unwrap();
            assert!(matches!(reg, HubFrame::Register(_)));

            let first = SignedHubCommand::new_signed(
                &hub_key,
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                unix_now_secs(),
                "sess-ack",
                HubCommand::Prompt {
                    text: "ack me".to_string(),
                },
            );
            stream
                .write_frame(&HubFrame::Command(first), Duration::from_secs(5))
                .await
                .unwrap();
            // No auto-ack: nothing arrives until the caller explicitly acks.
            assert!(
                timeout(
                    Duration::from_millis(200),
                    stream.read_frame(Duration::from_secs(1))
                )
                .await
                .is_err(),
                "client must not acknowledge a command before the caller does"
            );
            let _ = allow_ack_tx.send(());
            let ack1 = stream.read_frame(Duration::from_secs(5)).await.unwrap();
            assert_eq!(
                ack1,
                HubFrame::CommandAck {
                    request_id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
                    ok: true,
                    error: None,
                }
            );

            let second = SignedHubCommand::new_signed(
                &hub_key,
                "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                unix_now_secs(),
                "sess-ack",
                HubCommand::Cancel,
            );
            stream
                .write_frame(&HubFrame::Command(second), Duration::from_secs(5))
                .await
                .unwrap();
            let ack2 = stream.read_frame(Duration::from_secs(5)).await.unwrap();
            assert_eq!(
                ack2,
                HubFrame::CommandAck {
                    request_id: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string(),
                    ok: false,
                    error: Some("command was dropped without acknowledgement".to_string()),
                }
            );
            // Dropping the command sends one failure ack, never a second.
            assert!(
                timeout(
                    Duration::from_millis(300),
                    stream.read_frame(Duration::from_secs(1))
                )
                .await
                .is_err(),
                "dropped command must not send a duplicate ack"
            );
        });

        let mut handle = HubClient::start(node_key, config, sample_registration("sess-ack"));
        timeout(Duration::from_secs(5), async {
            loop {
                if handle.status() == HubConnectionStatus::Connected {
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("hub client should connect");

        let first = timeout(Duration::from_secs(5), handle.recv_command())
            .await
            .expect("first command")
            .expect("command channel open");
        assert_eq!(first.request_id, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        allow_ack_rx.await.expect("server allows ack");
        first.ack(true, None);

        let second = timeout(Duration::from_secs(5), handle.recv_command())
            .await
            .expect("second command")
            .expect("command channel open");
        assert_eq!(second.request_id, "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
        drop(second);

        server.await.unwrap();
    }

    #[tokio::test]
    async fn hub_client_bounds_oversized_events_before_enqueue() {
        use crate::hub::protocol::HUB_EVENT_TEXT_MAX_BYTES;

        let hub_key = InstallKey::generate();
        let node_key = InstallKey::generate();
        let expected_node_noise = node_key.noise_keypair().public;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let config = HubClientConfig::for_install_key(addr.to_string(), &hub_key);

        let server = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let (mut stream, _) = noise_accept_node(
                sock,
                &hub_key.noise_keypair(),
                |k| *k == expected_node_noise,
                Duration::from_secs(5),
            )
            .await
            .unwrap();
            let reg = stream.read_frame(Duration::from_secs(5)).await.unwrap();
            assert!(matches!(reg, HubFrame::Register(_)));
            let HubFrame::Event(upload) = stream.read_frame(Duration::from_secs(5)).await.unwrap()
            else {
                panic!("expected Event frame");
            };
            upload
        });

        let handle = HubClient::start(node_key, config, sample_registration("sess-bound"));
        timeout(Duration::from_secs(5), async {
            loop {
                if handle.status() == HubConnectionStatus::Connected {
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("hub client should connect");
        handle.send_event(HubEvent::TextDelta {
            text: "x".repeat(HUB_EVENT_TEXT_MAX_BYTES * 4),
        });
        let upload = timeout(Duration::from_secs(5), server)
            .await
            .expect("bounded event delivered")
            .expect("server task");
        assert_eq!(upload.seq, 1);
        assert!(upload.truncated);
        let HubEvent::TextDelta { text } = upload.event else {
            panic!("expected TextDelta");
        };
        assert_eq!(text.len(), HUB_EVENT_TEXT_MAX_BYTES);
        assert!(text.ends_with("…[truncated]"));
    }

    #[test]
    fn concurrent_send_event_allocates_contiguous_ordered_sequences() {
        const THREADS: usize = 8;
        const PER_THREAD: usize = 100;

        let shared = Arc::new(SharedClientState {
            status: Mutex::new(HubConnectionStatus::Connecting),
            registration: Mutex::new(sample_registration("sess-concurrent")),
            producer_epoch: generate_hub_epoch(),
            next_seq: Mutex::new(1),
        });
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut handles = Vec::new();
        for thread in 0..THREADS {
            let shared = Arc::clone(&shared);
            let tx = tx.clone();
            handles.push(std::thread::spawn(move || {
                for i in 0..PER_THREAD {
                    assert!(enqueue_event(
                        &shared,
                        &tx,
                        HubEvent::TextDelta {
                            text: format!("t{thread}-{i}"),
                        }
                    ));
                }
            }));
        }
        drop(tx);
        for handle in handles {
            handle.join().expect("sender thread");
        }

        let mut uploads = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            match msg {
                OutboundMsg::Event(upload) => uploads.push(upload),
                OutboundMsg::Register(_) => panic!("unexpected register message"),
            }
        }
        let total = THREADS * PER_THREAD;
        assert_eq!(uploads.len(), total);
        let seqs: Vec<u64> = uploads.iter().map(|upload| upload.seq).collect();
        assert_eq!(seqs, (1..=total as u64).collect::<Vec<_>>());
        let epoch = uploads[0].producer_epoch.clone();
        assert!(
            uploads
                .iter()
                .all(|upload| upload.producer_epoch == epoch && !upload.truncated)
        );
        let mut texts: Vec<&str> = uploads
            .iter()
            .map(|upload| match &upload.event {
                HubEvent::TextDelta { text } => text.as_str(),
                other => panic!("unexpected event {other:?}"),
            })
            .collect();
        texts.sort_unstable();
        texts.dedup();
        assert_eq!(texts.len(), total);
        assert_eq!(*shared.next_seq.lock().unwrap(), total as u64 + 1);
    }

    #[tokio::test]
    async fn hub_client_reports_invalid_registration_without_connecting() {
        let hub_key = InstallKey::generate();
        let config = HubClientConfig::for_install_key("127.0.0.1:1", &hub_key);
        let mut registration = sample_registration("sess-bad");
        registration.session_id =
            "s".repeat(crate::hub::protocol::HUB_REGISTRATION_SESSION_ID_MAX_BYTES + 1);
        let handle = HubClient::start(InstallKey::generate(), config, registration);
        timeout(Duration::from_secs(2), async {
            loop {
                if let HubConnectionStatus::Reconnecting { last_error, .. } = handle.status()
                    && last_error.contains("invalid hub registration")
                {
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("invalid registration should be reported without connecting");
    }

    #[tokio::test]
    async fn draining_queued_ack_envelopes_resolves_flush_waiters_immediately() {
        let (tx, mut rx) = mpsc::unbounded_channel::<AckEnvelope>();
        let (flush1_tx, flush1_rx) = oneshot::channel();
        let (flush2_tx, flush2_rx) = oneshot::channel();
        tx.send(AckEnvelope {
            frame: HubFrame::CommandAck {
                request_id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
                ok: true,
                error: None,
            },
            flushed: Some(flush1_tx),
        })
        .unwrap();
        tx.send(AckEnvelope {
            frame: HubFrame::CommandAck {
                request_id: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string(),
                ok: false,
                error: None,
            },
            flushed: Some(flush2_tx),
        })
        .unwrap();

        drain_ack_envelopes(&mut rx);
        assert!(
            timeout(Duration::from_millis(50), flush1_rx).await.is_ok(),
            "first queued flush waiter resolves when drained"
        );
        assert!(
            timeout(Duration::from_millis(50), flush2_rx).await.is_ok(),
            "second queued flush waiter resolves when drained"
        );
        drop(rx);
        let (flush3_tx, _flush3_rx) = oneshot::channel();
        assert!(
            tx.send(AckEnvelope {
                frame: HubFrame::CommandAck {
                    request_id: "cccccccccccccccccccccccccccccccc".to_string(),
                    ok: true,
                    error: None,
                },
                flushed: Some(flush3_tx),
            })
            .is_err(),
            "closed ack channel rejects subsequent acks"
        );
    }

    #[tokio::test]
    async fn hub_client_refuses_mismatched_hub_fingerprint() {
        let actual_hub_key = InstallKey::generate();
        let pinned_other_key = InstallKey::generate();
        let node_key = InstallKey::generate();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        // Server presents `actual_hub_key`, while the client pins `pinned_other_key`.
        let server = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let res = noise_accept_node(
                sock,
                &actual_hub_key.noise_keypair(),
                |_| true,
                Duration::from_secs(2),
            )
            .await;
            // Handshake MUST fail because the client encrypted msg1 to a different static key.
            assert!(
                res.is_err(),
                "mismatched hub key must fail Noise IK handshake"
            );
        });

        let config = HubClientConfig::for_install_key(addr.to_string(), &pinned_other_key);
        let handle = HubClient::start(node_key, config, sample_registration("sess-mismatch"));

        // Client should transition to Reconnecting (never Connected).
        timeout(Duration::from_secs(5), async {
            loop {
                match handle.status() {
                    HubConnectionStatus::Reconnecting { attempt, .. } if attempt >= 1 => break,
                    HubConnectionStatus::Connected => {
                        panic!("client must never connect to a mismatched hub key")
                    }
                    _ => sleep(Duration::from_millis(10)).await,
                }
            }
        })
        .await
        .expect("client should report reconnecting after handshake refusal");

        server.await.unwrap();
        drop(handle);

        // Also verify that even if Noise keys matched, a mismatched fingerprint in config
        // refuses to start connecting at all.
        let bad_config = HubClientConfig {
            addr: addr.to_string(),
            hub_fingerprint:
                "sha256:0000000000000000000000000000000000000000000000000000000000000000"
                    .to_string(),
            hub_public_key: pinned_other_key.public_key_b64(),
            hub_noise_public_key: pinned_other_key.noise_keypair().public_key_b64(),
        };
        let handle2 = HubClient::start(
            InstallKey::generate(),
            bad_config,
            sample_registration("sess-bad-fp"),
        );
        timeout(Duration::from_secs(2), async {
            loop {
                if let HubConnectionStatus::Reconnecting { last_error, .. } = handle2.status()
                    && last_error.contains("fingerprint mismatch")
                {
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("config fingerprint mismatch should be refused");
    }
}
