//! Session messaging: publish this session to the user's other hrdr sessions,
//! keep its registration in step with the session, and deliver what peers send.
//!
//! Peer messages go straight onto the session's own mailbox — the one queue
//! every message to the agent shares, with the bounds that decide what a sender
//! is answered. An idle agent is woken by one; a busy agent's run loop drains
//! the mailbox before each request, the way it does every other message.

use super::messaging_tools::RemoteMessaging;
use super::*;

fn trace_origin() -> std::time::Instant {
    static ORIGIN: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    *ORIGIN.get_or_init(std::time::Instant::now)
}

fn messaging_trace_path() -> Option<&'static std::path::Path> {
    static PATH: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    PATH.get_or_init(|| {
        std::env::var_os("HRDR_MESSAGING_TRACE_FILE")
            .filter(|value| !value.is_empty())
            .map(std::path::PathBuf::from)
    })
    .as_deref()
}

fn trace_wake_to(path: Option<&std::path::Path>, event: impl std::fmt::Display) {
    let Some(path) = path else {
        return;
    };
    use std::io::Write as _;
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let elapsed_ms = trace_origin().elapsed().as_millis();
        // One write for the whole line: two processes can share the trace file,
        // and a `writeln!` splits it into several writes.
        let line = format!("pid={} +{elapsed_ms}ms {event}\n", std::process::id());
        let _ = file.write_all(line.as_bytes());
    }
}

/// Append a timestamped wake-loop diagnostic line when `HRDR_MESSAGING_TRACE_FILE`
/// is set; zero-overhead no-op when unset.
pub(crate) fn trace_wake(event: impl std::fmt::Display) {
    trace_wake_to(messaging_trace_path(), event);
}

/// What a registration publishes: the session id peers address, and the name
/// and working directory they are shown.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Published {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) cwd: String,
}

/// A started runtime and the registration it currently publishes.
pub(crate) struct ActiveMessaging {
    runtime: Arc<hrdr_agent::messaging::Messaging>,
    /// What was last published, or last attempted if that failed.
    published: Published,
    /// Published under [`provisional_session_id`], before the session had an id.
    provisional: bool,
    refreshing: bool,
}

/// The id a session is published under before it has one of its own. Its id is
/// minted from the first message, and its auto-name follows `session_naming`
/// (the directory's basename by default, the first user turn under `msg`); until
/// then it is still a running session other sessions can find and message.
pub(crate) fn provisional_session_id() -> String {
    format!("new-{}", std::process::id())
}

/// How long after a failed start the first retry waits. Each further failure
/// for the same id doubles it, up to [`MAX_START_RETRY_DELAY`].
const START_RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(5);
/// The longest wait between retries of a start that keeps failing.
const MAX_START_RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(300);

/// A start that failed, and when to try that id again.
struct FailedStart {
    id: String,
    retry_at: std::time::Instant,
    /// The wait that produced `retry_at`; the next failure doubles it.
    delay: std::time::Duration,
}

/// Lifecycle handle for the optional opportunistic [`hrdr_agent::messaging::NetworkLeader`].
struct NetworkLeaderHandle {
    slot: Arc<std::sync::Mutex<Option<hrdr_agent::messaging::NetworkLeader>>>,
    pending_local: Arc<std::sync::Mutex<Option<Arc<hrdr_agent::messaging::Messaging>>>>,
    start_task: Option<tokio::task::JoinHandle<()>>,
}

impl NetworkLeaderHandle {
    fn set_local_messaging(&self, runtime: Arc<hrdr_agent::messaging::Messaging>) {
        // Hold `slot` while updating `pending_local` so `start_task` cannot
        // install a leader between the check and the store.
        let slot = self.slot.lock().unwrap();
        if let Some(leader) = slot.as_ref() {
            leader.set_local_messaging(runtime);
        } else {
            *self.pending_local.lock().unwrap() = Some(runtime);
        }
    }

    async fn shutdown(mut self) {
        if let Some(task) = self.start_task.take() {
            task.abort();
            let _ = task.await;
        }
        let leader = self.slot.lock().unwrap().take();
        if let Some(leader) = leader {
            leader.shutdown().await;
        }
    }
}

impl Drop for NetworkLeaderHandle {
    fn drop(&mut self) {
        if let Some(task) = self.start_task.take() {
            task.abort();
        }
    }
}

/// The messaging lifecycle for the session's main agent.
pub(crate) struct MessagingState {
    enabled: bool,
    active: Option<ActiveMessaging>,
    /// Publishes the active runtime to the model's messaging tools.
    slot: tokio::sync::watch::Sender<Option<Arc<hrdr_agent::messaging::Messaging>>>,
    /// Configured remote peers used for both outbound discovery/delivery and
    /// inbound Noise IK trust pinning when [`peer_listen_addr`] is set.
    peers: Vec<hrdr_agent::PeerConfig>,
    /// Optional TCP socket address for the opportunistic remote peer listener.
    peer_listen_addr: Option<std::net::SocketAddr>,
    /// Active or starting opportunistic TCP leader handle, shut down on rotation/exit.
    network_leader: Option<NetworkLeaderHandle>,
    /// Optional remote peer discovery service when `[[peers]]` is configured.
    peer_discovery: Option<Arc<hrdr_agent::messaging::PeerDiscovery>>,
    /// Optional remote peer delivery state (transport + paired peers + outbox).
    remote_messaging: Option<RemoteMessaging>,
    /// Background outbox retry loop handle, stopped cleanly on shutdown.
    outbox_retry: Option<hrdr_agent::messaging::OutboxRetryHandle>,
    /// The session id a start is in flight for.
    starting: Option<String>,
    /// The last start that failed. A session that is not published cannot be
    /// found, so the start is retried, backing off, rather than given up.
    failed: Option<FailedStart>,
    /// The wait before the first retry; a test shortens it.
    first_retry_delay: std::time::Duration,
    /// Starts to fail before trying, so a test can drive the retry.
    #[cfg(test)]
    pub(crate) fail_next_starts: usize,
    /// Peer messages dropped by the closing runtime at exit, reported once the
    /// terminal is restored.
    pub(crate) undelivered_on_exit: usize,
    /// When wake tracing is enabled, log the next `maybe_deliver_peer` decision
    /// even if the mailbox holds no peer message (e.g. right after `PeerReady` or
    /// `MessagingStarted`).
    trace_next_delivery: bool,
}

impl MessagingState {
    pub(crate) fn new(enabled: bool) -> Self {
        Self {
            enabled,
            active: None,
            slot: tokio::sync::watch::Sender::new(None),
            peers: Vec::new(),
            peer_listen_addr: None,
            network_leader: None,
            peer_discovery: None,
            remote_messaging: None,
            outbox_retry: None,
            starting: None,
            failed: None,
            first_retry_delay: START_RETRY_DELAY,
            #[cfg(test)]
            fail_next_starts: 0,
            undelivered_on_exit: 0,
            trace_next_delivery: false,
        }
    }

    /// Attach a remote [`hrdr_agent::messaging::PeerDiscovery`] service for
    /// `sessions` tool listings when `[[peers]]` entries are configured.
    pub(crate) fn with_peers(
        mut self,
        peers: Vec<hrdr_agent::PeerConfig>,
        cwd: &std::path::Path,
    ) -> Self {
        if !self.enabled || peers.is_empty() {
            return self;
        }
        self.peers = peers.clone();
        let Ok(key_path) = hrdr_agent::messaging::InstallKey::default_path() else {
            return self;
        };
        let Ok(install_key) = hrdr_agent::messaging::InstallKey::load_or_create(&key_path) else {
            return self;
        };
        let transport = Arc::new(hrdr_agent::messaging::NetworkTransport::new(
            Arc::new(install_key),
            provisional_session_id(),
            String::new(),
            cwd.display().to_string(),
            None,
        ));
        let peers_arc = Arc::new(peers);
        self.peer_discovery = Some(Arc::new(hrdr_agent::messaging::PeerDiscovery::new(
            Arc::clone(&transport),
            peers_arc.as_ref().clone(),
        )));
        if let Ok(outbox) = hrdr_agent::messaging::Outbox::open_default() {
            let outbox = Arc::new(outbox);
            if tokio::runtime::Handle::try_current().is_ok() {
                self.outbox_retry =
                    Some(outbox.spawn_retry_loop(Arc::clone(&transport), Arc::clone(&peers_arc)));
            }
            self.remote_messaging = Some(RemoteMessaging {
                transport,
                peers: peers_arc,
                outbox,
            });
        }
        self
    }

    /// Configure the optional TCP socket address for opportunistic remote peer
    /// leader election (`peer_listen_addr`).
    pub(crate) fn with_peer_listen_addr(mut self, addr: Option<&str>) -> Self {
        if !self.enabled {
            return self;
        }
        self.peer_listen_addr = addr.and_then(|raw| raw.parse::<std::net::SocketAddr>().ok());
        self
    }

    /// Build the cross-session messaging context shared with the main agent's
    /// messaging tools and granted sub-agents through
    /// [`hrdr_agent::AgentRegistry::set_cross_session_messaging`].
    pub(crate) fn cross_session_context(&self) -> Option<hrdr_agent::CrossSessionPeerContext> {
        self.enabled.then(|| hrdr_agent::CrossSessionPeerContext {
            messaging: self.slot.subscribe(),
            peer_discovery: self.peer_discovery.clone(),
            remote: self.remote_messaging.clone(),
        })
    }

    /// Subscribe to the live messaging runtime when session messaging is enabled.
    pub(crate) fn enabled_view(&self) -> Option<super::messaging_tools::MessagingView> {
        self.enabled.then(|| self.slot.subscribe())
    }

    /// Clone the remote peer messaging handle when `[[peers]]` is configured.
    pub(crate) fn remote_messaging(&self) -> Option<RemoteMessaging> {
        self.remote_messaging.clone()
    }

    fn set_active(&mut self, active: Option<ActiveMessaging>) {
        self.slot
            .send_replace(active.as_ref().map(|active| active.runtime.clone()));
        self.active = active;
    }

    fn take_active(&mut self) -> Option<ActiveMessaging> {
        let active = self.active.take();
        self.set_active(None);
        active
    }

    #[cfg(test)]
    pub(crate) fn is_active(&self) -> bool {
        self.active.is_some()
    }

    #[cfg(test)]
    pub(crate) fn is_starting(&self) -> bool {
        self.starting.is_some()
    }

    #[cfg(test)]
    pub(crate) fn set_first_retry_delay(&mut self, delay: std::time::Duration) {
        self.first_retry_delay = delay;
    }

    #[cfg(test)]
    pub(crate) fn view(&self) -> super::messaging_tools::MessagingView {
        self.slot.subscribe()
    }

    /// Accepted peer messages the agent has not been handed yet.
    #[cfg(test)]
    pub(crate) fn pending(&self) -> usize {
        self.active
            .as_ref()
            .map_or(0, |active| active.runtime.pending())
    }
}

impl App {
    pub(crate) fn messaging_trace_enabled() -> bool {
        messaging_trace_path().is_some()
    }

    pub(crate) fn trace_messaging_wake(event: impl std::fmt::Display) {
        trace_wake(event);
    }

    pub(crate) fn messaging_pending_count(&self) -> usize {
        self.messaging
            .active
            .as_ref()
            .map_or(0, |active| active.runtime.pending())
    }

    pub(crate) fn trace_messaging_turn_msg(&mut self, msg: &TurnMsg) -> bool {
        match msg {
            TurnMsg::MessagingStarted(published, provisional, result) => {
                self.messaging.trace_next_delivery = true;
                trace_wake(format_args!(
                    "run_loop wake MessagingStarted id={} provisional={provisional} ok={}",
                    published.id,
                    result.is_ok()
                ));
                true
            }
            TurnMsg::MessagingRefreshed(_, published, provisional, result) => {
                trace_wake(format_args!(
                    "run_loop wake MessagingRefreshed id={} provisional={provisional} ok={}",
                    published.id,
                    result.is_ok()
                ));
                true
            }
            TurnMsg::PeerReady | TurnMsg::MainMessageReady => {
                self.messaging.trace_next_delivery = true;
                trace_wake("run_loop wake PeerReady/MainMessageReady");
                true
            }
            TurnMsg::MessagingRetry => {
                self.messaging.trace_next_delivery = true;
                trace_wake("run_loop wake MessagingRetry");
                true
            }
            _ => false,
        }
    }

    /// What this session should be published as now, and whether that id is
    /// the provisional one.
    fn wanted_registration(&self) -> (Published, bool) {
        let (id, provisional) = match self.state().id.clone() {
            Some(id) => (id, false),
            None => (provisional_session_id(), true),
        };
        let published = Published {
            name: published_name(&self.state().name, &id),
            cwd: self.dir_cwd.display().to_string(),
            id,
        };
        (published, provisional)
    }

    /// Bring the published registration in line with the session: start it as
    /// the app opens, rotate it when the session is replaced, and refresh the id,
    /// name and working directory peers see when any of them changes.
    ///
    /// A session with no id yet is published under [`provisional_session_id`].
    /// When its first message mints the real id, the same registration is
    /// renamed rather than rotated: it is the same conversation, so the endpoint
    /// and any message already waiting on its mailbox carry over.
    pub(crate) fn sync_messaging(&mut self) {
        if !self.messaging.enabled {
            return;
        }
        if self.messaging.outbox_retry.is_none()
            && let Some(remote) = &self.messaging.remote_messaging
            && tokio::runtime::Handle::try_current().is_ok()
        {
            self.messaging.outbox_retry = Some(
                remote
                    .outbox
                    .spawn_retry_loop(Arc::clone(&remote.transport), Arc::clone(&remote.peers)),
            );
        }
        let (wanted, provisional) = self.wanted_registration();
        if self
            .messaging
            .active
            .as_ref()
            .is_some_and(|active| !active.provisional && active.published.id != wanted.id)
        {
            let previous = self.messaging.take_active().expect("checked above");
            trace_wake(format_args!(
                "sync_messaging rotate old_id={} new_id={}",
                previous.published.id, wanted.id
            ));
            self.close_messaging(previous);
        }
        if let Some(active) = self.messaging.active.as_mut() {
            if active.refreshing || active.published == wanted {
                return;
            }
            active.refreshing = true;
            trace_wake(format_args!(
                "sync_messaging refresh id={} provisional={provisional}",
                wanted.id
            ));
            let runtime = active.runtime.clone();
            let tx = self.tx.clone();
            tokio::spawn(async move {
                let Published { id, name, cwd } = wanted.clone();
                let result = runtime.refresh(id, name, cwd).await;
                let _ = tx
                    .send(TurnMsg::MessagingRefreshed(
                        runtime,
                        wanted,
                        provisional,
                        result.map_err(|error| error.to_string()),
                    ))
                    .await;
            });
            return;
        }
        let waiting_to_retry = self.messaging.failed.as_ref().is_some_and(|failed| {
            failed.id == wanted.id && std::time::Instant::now() < failed.retry_at
        });
        if self.messaging.starting.is_some() || waiting_to_retry {
            return;
        }
        self.messaging.starting = Some(wanted.id.clone());
        trace_wake(format_args!(
            "sync_messaging start id={} provisional={provisional}",
            wanted.id
        ));
        let tx = self.tx.clone();
        #[cfg(test)]
        if self.messaging.fail_next_starts > 0 {
            self.messaging.fail_next_starts -= 1;
            tokio::spawn(async move {
                let _ = tx
                    .send(TurnMsg::MessagingStarted(
                        wanted,
                        provisional,
                        Err("injected start failure".to_string()),
                    ))
                    .await;
            });
            return;
        }
        // The runtime delivers straight onto the session's own mailbox — the one
        // the registry's main entry holds — so a peer message lands on the same
        // queue a typed one does.
        let mailbox = self.mailbox.clone();
        tokio::spawn(async move {
            let Published { id, name, cwd } = wanted.clone();
            let result = async {
                let directory = hrdr_tools::local_ipc::UserDirectory::open()?;
                let runtime =
                    hrdr_agent::messaging::Messaging::start(directory, id, name, cwd, mailbox)
                        .await?;
                Ok::<_, std::io::Error>(runtime)
            }
            .await;
            let _ = tx
                .send(TurnMsg::MessagingStarted(
                    wanted,
                    provisional,
                    result.map(Arc::new).map_err(|error| error.to_string()),
                ))
                .await;
        });
    }

    pub(crate) fn on_messaging_started(
        &mut self,
        published: Published,
        provisional: bool,
        result: Result<Arc<hrdr_agent::messaging::Messaging>, String>,
    ) {
        if self.messaging.starting.as_ref() == Some(&published.id) {
            self.messaging.starting = None;
        }
        let trace_enabled = messaging_trace_path().is_some();
        if trace_enabled {
            self.messaging.trace_next_delivery = true;
        }
        match result {
            Ok(runtime) => {
                let active = ActiveMessaging {
                    runtime,
                    published,
                    provisional,
                    refreshing: false,
                };
                // The session moved on while the start was in flight. A
                // provisional start that the session's new id overtook is kept:
                // the next sync renames it.
                let moved_on =
                    !provisional && self.state().id.as_ref() != Some(&active.published.id);
                let had_active = self.messaging.active.is_some();
                if trace_enabled {
                    trace_wake(format_args!(
                        "on_messaging_started ok id={} provisional={provisional} moved_on={moved_on} had_active={had_active} pending={}",
                        active.published.id,
                        active.runtime.pending()
                    ));
                }
                if had_active {
                    // Another runtime is already live on `self.mailbox`: stop
                    // and shut down the redundant one without draining peer
                    // messages queued for the active session.
                    active.runtime.stop_accepting();
                    tokio::spawn(async move {
                        active.runtime.close().await;
                    });
                } else if moved_on {
                    self.close_messaging(active);
                } else {
                    let runtime = active.runtime.clone();
                    self.forward_arrivals(runtime.clone());
                    self.messaging.set_active(Some(active));
                    self.start_network_leader(runtime);
                }
            }
            Err(error) => {
                trace_wake(format_args!(
                    "on_messaging_started err id={} provisional={provisional} error={error}",
                    published.id
                ));
                // One notice per id: a retry that fails again backs off quietly.
                let repeat = self
                    .messaging
                    .failed
                    .as_ref()
                    .filter(|failed| failed.id == published.id);
                let delay = repeat.map_or(self.messaging.first_retry_delay, |failed| {
                    (failed.delay * 2).min(MAX_START_RETRY_DELAY)
                });
                if repeat.is_none() {
                    self.system(format!(
                        "session messaging unavailable: {error} (retrying in the background)"
                    ));
                }
                self.messaging.failed = Some(FailedStart {
                    id: published.id,
                    retry_at: std::time::Instant::now() + delay,
                    delay,
                });
                // An idle loop does not tick: wake it when the retry is due.
                let tx = self.tx.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(delay).await;
                    let _ = tx.send(TurnMsg::MessagingRetry).await;
                });
            }
        }
    }

    pub(crate) fn on_messaging_refreshed(
        &mut self,
        runtime: Arc<hrdr_agent::messaging::Messaging>,
        published: Published,
        provisional: bool,
        result: Result<(), String>,
    ) {
        let Some(active) = self
            .messaging
            .active
            .as_mut()
            .filter(|active| Arc::ptr_eq(&active.runtime, &runtime))
        else {
            return;
        };
        active.refreshing = false;
        // Recorded even on failure, so a value the registry refuses is reported
        // once rather than retried on every frame. A rename the registry refused
        // leaves the registration under its old id, so it stays provisional.
        if result.is_ok() {
            active.provisional = provisional;
        }
        active.published = published;
        if let Err(error) = result {
            self.system(format!(
                "session messaging: updating this session failed: {error}"
            ));
        }
    }

    /// Wake the loop for every arrival: an idle loop does not tick, so without
    /// this a message would wait for the next keypress. Ends once the runtime
    /// closes.
    fn forward_arrivals(&self, runtime: Arc<hrdr_agent::messaging::Messaging>) {
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let trace_enabled = messaging_trace_path().is_some();
            if trace_enabled {
                trace_wake(format_args!(
                    "forward_arrivals spawned open={} pending={}",
                    runtime.is_open(),
                    runtime.pending()
                ));
            }
            while runtime.is_open() {
                runtime.arrival().await;
                if trace_enabled {
                    trace_wake(format_args!(
                        "forward_arrivals arrival open={} pending={}",
                        runtime.is_open(),
                        runtime.pending()
                    ));
                }
                if tx.send(TurnMsg::PeerReady).await.is_err() {
                    if trace_enabled {
                        trace_wake("forward_arrivals channel closed");
                    }
                    return;
                }
                if trace_enabled {
                    trace_wake(format_args!(
                        "forward_arrivals sent PeerReady open={} pending={}",
                        runtime.is_open(),
                        runtime.pending()
                    ));
                }
            }
            if trace_enabled {
                trace_wake(format_args!(
                    "forward_arrivals loop exited open={} pending={}",
                    runtime.is_open(),
                    runtime.pending()
                ));
            }
        });
    }

    /// Close a runtime the session no longer publishes. A peer message addressed
    /// to a session being replaced has nowhere to go: admission is stopped first
    /// so no in-flight worker can enqueue another message after the drain, then
    /// the peer messages are taken off the mailbox the next runtime will share,
    /// so nothing is delivered under the new registration and nothing is counted
    /// twice at exit.
    fn close_messaging(&self, previous: ActiveMessaging) {
        previous.runtime.stop_accepting();
        let undelivered = self
            .mailbox
            .take_all(|envelope| {
                matches!(
                    &envelope.from,
                    hrdr_agent::Origin::Peer(_, kind)
                        if *kind != hrdr_agent::PeerKind::SubagentToMain
                )
            })
            .len();
        let tx = self.tx.clone();
        tokio::spawn(async move {
            previous.runtime.close().await;
            if undelivered > 0 {
                let _ = tx
                    .send(TurnMsg::System(format!(
                        "{undelivered} peer message(s) for the previous session were not delivered"
                    )))
                    .await;
            }
        });
    }

    /// Start the opportunistic TCP [`hrdr_agent::messaging::NetworkLeader`] when
    /// `peer_listen_addr` is configured, or swap its attached local runtime in
    /// place when rotating sessions so the TCP port stays bound without a gap.
    fn start_network_leader(&mut self, runtime: Arc<hrdr_agent::messaging::Messaging>) {
        let Some(addr) = self.messaging.peer_listen_addr else {
            return;
        };
        if !self.messaging.enabled {
            return;
        }
        if let Some(handle) = &self.messaging.network_leader {
            handle.set_local_messaging(runtime);
            return;
        }
        let mut trust = hrdr_agent::messaging::PeerTrust::new();
        for peer in &self.messaging.peers {
            if let Some(trusted) = peer.to_trusted_peer() {
                trust.insert(trusted);
            }
        }
        let slot = Arc::new(std::sync::Mutex::new(None));
        let slot_bg = Arc::clone(&slot);
        let pending_local = Arc::new(std::sync::Mutex::new(None));
        let pending_bg = Arc::clone(&pending_local);
        let tx = self.tx.clone();
        let start_task = tokio::spawn(async move {
            let result = async {
                let key_path = hrdr_agent::messaging::InstallKey::default_path()?;
                let install_key = hrdr_agent::messaging::InstallKey::load_or_create(&key_path)?;
                hrdr_agent::messaging::NetworkLeader::start(
                    addr,
                    install_key,
                    trust,
                    runtime,
                    hrdr_agent::messaging::DEFAULT_LEADER_RETRY_DELAY,
                )
                .await
            }
            .await;
            match result {
                Ok(leader) => {
                    let mut slot = slot_bg.lock().unwrap();
                    if let Some(newer) = pending_bg.lock().unwrap().take() {
                        leader.set_local_messaging(newer);
                    }
                    *slot = Some(leader);
                }
                Err(error) => {
                    let _ = tx
                        .send(TurnMsg::System(format!(
                            "peer network listener failed on {addr}: {error}"
                        )))
                        .await;
                }
            }
        });
        self.messaging.network_leader = Some(NetworkLeaderHandle {
            slot,
            pending_local,
            start_task: Some(start_task),
        });
    }

    /// Close the runtime as the app exits, counting the peer messages it leaves
    /// undelivered. The count is the mailbox's — one queue holds them all now, so
    /// nothing is added for a message already standing behind the cancelled turn.
    pub(crate) async fn shutdown_messaging(&mut self) {
        if let Some(retry) = self.messaging.outbox_retry.take() {
            retry.stop().await;
        }
        if let Some(leader) = self.messaging.network_leader.take() {
            leader.shutdown().await;
        }
        if let Some(active) = self.messaging.take_active() {
            self.messaging.undelivered_on_exit += active.runtime.close().await;
        }
    }

    /// Drain and apply any authenticated peer control envelopes (such as
    /// `CONTENT_TYPE_SESSION_RENAME`) without waking the model or injecting a
    /// peer chat turn into the transcript.
    fn process_peer_control_messages(&mut self) {
        let controls = self.mailbox.take_all(hrdr_agent::Envelope::is_peer_control);
        let mut rename_notices = Vec::new();
        for envelope in controls {
            if !envelope.is_session_rename() {
                continue;
            }
            let hrdr_agent::Origin::Peer(sender, _) = &envelope.from else {
                continue;
            };
            let Ok(payload) = serde_json::from_str::<serde_json::Value>(&envelope.body.sent) else {
                continue;
            };
            let Some(raw_name) = payload.get("name").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let name = hrdr_agent::sanitize_display_label(raw_name);
            if name.is_empty() {
                continue;
            }
            let from = peer_display_label(sender);
            if self.state().named_by_user {
                self.system(format!(
                    "peer {from} requested rename to '{name}' (ignored: session name is pinned)"
                ));
                continue;
            }
            self.state_mut().name = name.clone();
            {
                let mut cell = self
                    .session_name
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                cell.named_by_user = false;
                cell.pending = None;
            }
            rename_notices.push(format!("session renamed to '{name}' by peer {from}"));
        }
        if !rename_notices.is_empty() {
            self.sync_messaging();
            self.autosave();
            for notice in rename_notices {
                self.system(notice);
            }
        }
    }

    /// Wake the agent for a peer message waiting on its mailbox.
    ///
    /// An idle agent needs the turn launched; a busy one needs nothing, because
    /// its run loop drains the mailbox before each request. A turn whose `Done`
    /// is still in flight counts as running: the message stays queued, and that
    /// `Done` relaunches for what the mailbox holds.
    pub(crate) fn maybe_deliver_peer(&mut self) {
        let trace_enabled = messaging_trace_path().is_some();
        let pending = if trace_enabled {
            self.messaging
                .active
                .as_ref()
                .map_or(0, |active| active.runtime.pending())
        } else {
            0
        };
        let trace = trace_enabled
            && (std::mem::take(&mut self.messaging.trace_next_delivery) || pending > 0);
        // Once quitting, what is left stays on the mailbox for the exit report.
        if self.should_quit {
            if trace {
                trace_wake(format_args!(
                    "maybe_deliver_peer should_quit pending={pending}"
                ));
            }
            return;
        }
        // Handle authenticated peer control messages (e.g. session rename)
        // immediately, whether the agent is idle or busy, without waking the
        // model or injecting a transcript turn.
        self.process_peer_control_messages();
        if self.compacting() {
            if trace {
                trace_wake(format_args!(
                    "maybe_deliver_peer compacting pending={pending}"
                ));
            }
            return;
        }
        if self.user_command_running() {
            if trace {
                trace_wake(format_args!(
                    "maybe_deliver_peer user_shell pending={pending}"
                ));
            }
            return;
        }
        let running = self.running() || self.turn_handle.is_some();
        if running {
            if trace {
                trace_wake(format_args!(
                    "maybe_deliver_peer busy pending={pending} agent_running={} has_turn_handle={}",
                    self.running(),
                    self.turn_handle.is_some()
                ));
            }
            return;
        }
        // The runtime put the message on the mailbox already, so there is
        // nothing to move: the queued peer envelope only has to wake the agent.
        let Some((_, _, body)) = self.mailbox.first_peer() else {
            if trace {
                trace_wake(format_args!(
                    "maybe_deliver_peer no_peer_pending pending={pending} running={running}"
                ));
            }
            return;
        };
        // A message can now wake a session nobody has typed into yet. Claim its
        // id before the turn, as a typed first message does, so a sub-agent the
        // turn spawns has its transcript directory.
        self.reserve_session_id(&body);
        if trace_enabled {
            trace_wake(format_args!(
                "maybe_deliver_peer peer queued -> launch_turn pending={pending}"
            ));
        }
        self.launch_turn();
    }
}

fn peer_display_label(sender: &hrdr_agent::PeerIdentity) -> String {
    let base = hrdr_agent::sanitize_display_label(&sender.session_name);
    let base = if base.is_empty() {
        hrdr_agent::sanitize_display_label(&sender.session_id)
    } else {
        base
    };
    let base = if base.is_empty() {
        "unknown".to_string()
    } else {
        base
    };
    match sender
        .machine
        .as_deref()
        .map(hrdr_agent::sanitize_display_label)
    {
        Some(machine) if !machine.is_empty() => format!("{base}@{machine}"),
        _ => base,
    }
}

/// The name peers see: the session's own, or its id while it has none yet (a
/// session is named on its first save). The registry refuses an empty field and
/// caps its length, so a long name is cut to fit rather than unpublished.
pub(super) fn published_name(name: &str, id: &str) -> String {
    let name = name.trim();
    let name = if name.is_empty() { id } else { name };
    let max = hrdr_tools::local_ipc::MAX_SESSION_NAME_BYTES;
    let mut end = name.len().min(max);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    name[..end].replace('\0', "")
}

#[cfg(test)]
mod tests {
    use super::{published_name, trace_wake_to};

    #[test]
    fn an_unnamed_session_publishes_its_id_and_long_names_fit() {
        assert_eq!(published_name("  ", "session-1"), "session-1");
        assert_eq!(published_name(" release ", "session-1"), "release");
        let max = hrdr_tools::local_ipc::MAX_SESSION_NAME_BYTES;
        let long = "é".repeat(max);
        let published = published_name(&long, "id");
        assert!(published.len() <= max && published.len() > max - 2);
        assert!(published.chars().all(|c| c == 'é'));
    }

    #[test]
    fn wake_trace_writes_timestamped_lines_and_skips_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wake-trace.log");

        trace_wake_to(None, "ignored event");
        assert!(!path.exists());

        trace_wake_to(Some(&path), "sync_messaging start id=new-1");
        trace_wake_to(
            Some(&path),
            format_args!("maybe_deliver_peer pending={}", 1),
        );

        let contents = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = contents.lines().collect();
        assert_eq!(lines.len(), 2, "trace contents:\n{contents}");
        let pid_prefix = format!("pid={} +", std::process::id());
        assert!(lines[0].starts_with(&pid_prefix), "line 0: {}", lines[0]);
        assert!(
            lines[0].ends_with("ms sync_messaging start id=new-1"),
            "line 0: {}",
            lines[0]
        );
        assert!(lines[1].starts_with(&pid_prefix), "line 1: {}", lines[1]);
        assert!(
            lines[1].ends_with("ms maybe_deliver_peer pending=1"),
            "line 1: {}",
            lines[1]
        );
    }

    /// Concurrent writers to one trace file must land whole lines: a line
    /// split into several writes gets mixed with another's.
    #[test]
    fn concurrent_wake_traces_keep_each_line_whole() {
        use super::trace_wake_to;
        use std::collections::BTreeSet;

        let threads = 16;
        let events_per_thread = 4;
        let prefix = format!("pid={} +", std::process::id());
        // One race is timing-dependent; fresh synchronized attempts make the
        // old multi-write line fail here every run rather than by luck.
        for attempt in 0..50 {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("wake-trace.log");
            let barrier = std::sync::Barrier::new(threads);
            std::thread::scope(|scope| {
                let barrier = &barrier;
                let path = &path;
                for i in 0..threads {
                    scope.spawn(move || {
                        barrier.wait();
                        for j in 0..events_per_thread {
                            trace_wake_to(Some(path), format_args!("event-{i}-{j}"));
                        }
                    });
                }
            });

            let contents = std::fs::read_to_string(&path).unwrap();
            let lines: Vec<&str> = contents.lines().collect();
            assert_eq!(
                lines.len(),
                threads * events_per_thread,
                "attempt {attempt}: one line per event: {contents:?}"
            );
            let mut seen = BTreeSet::new();
            for line in &lines {
                assert!(
                    line.starts_with(&prefix),
                    "attempt {attempt}: whole line: {line:?}"
                );
                let event = line.rsplit_once("ms ").unwrap().1;
                assert!(
                    seen.insert(event),
                    "attempt {attempt}: duplicate event: {contents:?}"
                );
            }
        }
    }
}
