use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{
    AtomicU64,
    AtomicUsize,
    Ordering,
};
use std::sync::{
    Arc,
    Mutex,
};
use std::time::Duration;

use tokio::net::TcpListener;
use tokio::sync::{
    Notify,
    watch,
};
use tokio::task::JoinHandle;
use tokio::time::timeout;

use super::config::{
    HubHttpAuth,
    HubServerConfig,
};
use super::durable::HubDurableStore;
use super::http::http_accept_loop;
use super::node::node_accept_loop;
use super::state::{
    HubServerMetricCounters,
    HubServerMetrics,
    HubServerState,
};
use crate::hub::protocol::HUB_EVENT_MAX_BYTES;
use crate::messaging::identity::InstallKey;

pub(super) struct AbortTaskOnDrop(pub(super) Option<JoinHandle<()>>);

impl Drop for AbortTaskOnDrop {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

/// Resolves when hub shutdown is signaled (or the shutdown channel closes).
pub(super) async fn wait_for_shutdown(shutdown_rx: &mut watch::Receiver<bool>) {
    loop {
        if *shutdown_rx.borrow() {
            return;
        }
        if shutdown_rx.changed().await.is_err() {
            return;
        }
    }
}

/// Factory namespace for starting a [`HubServerHandle`].
pub struct HubServer;

impl HubServer {
    /// Bind the Noise IK node listener and HTTP/1.1 + SSE client API listener
    /// and spawn their accept loops.
    pub async fn start(
        install_key: InstallKey,
        mut config: HubServerConfig,
    ) -> io::Result<HubServerHandle> {
        config.http_auth = match config.http_auth {
            HubHttpAuth::Bearer(token) => HubHttpAuth::Bearer(token.trim().to_string()),
            HubHttpAuth::Tailscale { allowed_user } => HubHttpAuth::Tailscale {
                allowed_user: allowed_user.trim().to_string(),
            },
            HubHttpAuth::TailscaleAnyUser => HubHttpAuth::TailscaleAnyUser,
        };
        if config.node_idle_timeout.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "hub node_idle_timeout must be greater than zero",
            ));
        }
        if config.max_connected_sessions == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "hub max_connected_sessions must be greater than zero",
            ));
        }
        if config.replay_capacity == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "hub replay_capacity must be greater than zero",
            ));
        }
        if config.replay_max_bytes < HUB_EVENT_MAX_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("hub replay_max_bytes must be at least {HUB_EVENT_MAX_BYTES}"),
            ));
        }
        match &config.http_auth {
            HubHttpAuth::Bearer(tok) if tok.trim().is_empty() => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "hub bearer token must not be empty",
                ));
            }
            HubHttpAuth::Tailscale { allowed_user } if allowed_user.trim().is_empty() => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "hub tailscale allowed_user must not be empty",
                ));
            }
            HubHttpAuth::Tailscale { .. } | HubHttpAuth::TailscaleAnyUser
                if !config.http_listen_addr.ip().is_loopback() =>
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "tailscale auth requires a loopback http_listen_addr",
                ));
            }
            HubHttpAuth::Tailscale { .. } | HubHttpAuth::TailscaleAnyUser
                if config.allow_insecure_http =>
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "--allow-insecure-http cannot be combined with tailscale auth",
                ));
            }
            HubHttpAuth::Bearer(_)
                if !config.http_listen_addr.ip().is_loopback() && !config.allow_insecure_http =>
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "bearer auth over cleartext HTTP requires a loopback http_listen_addr behind a TLS reverse proxy, or explicit --allow-insecure-http",
                ));
            }
            _ => {}
        }

        let node_listener = TcpListener::bind(config.node_listen_addr).await?;
        let node_addr = node_listener.local_addr()?;

        let http_listener = TcpListener::bind(config.http_listen_addr).await?;
        let http_addr = http_listener.local_addr()?;

        let hub_fingerprint = install_key.fingerprint();
        let hub_public_key_b64 = install_key.public_key_b64();
        let hub_noise_keypair = install_key.noise_keypair();
        let hub_noise_public_key_b64 = hub_noise_keypair.public_key_b64();

        let durable = match config.state_dir.as_deref() {
            Some(state_dir) => Some(Arc::new(
                HubDurableStore::open(state_dir)
                    .map_err(|err| io::Error::new(err.kind(), format!("hub state_dir: {err}")))?,
            )),
            None => None,
        };

        let state = Arc::new(HubServerState {
            install_key,
            hub_noise_keypair,
            http_auth: config.http_auth,
            allowed_node_fingerprints: config.allowed_node_fingerprints,
            node_idle_timeout: config.node_idle_timeout,
            max_connected_sessions: config.max_connected_sessions,
            replay_capacity: config.replay_capacity,
            replay_max_bytes: config.replay_max_bytes,
            durable,
            build_version: config.build_version,
            metrics: HubServerMetricCounters::default(),
            active_connections: AtomicUsize::new(0),
            connections_drained: Notify::new(),
            sessions: Mutex::new(HashMap::new()),
            pending_acks: Mutex::new(HashMap::new()),
            next_connection_id: AtomicU64::new(1),
        });

        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let node_state = Arc::clone(&state);
        let node_shutdown = shutdown_rx.clone();
        let node_accept_task = AbortTaskOnDrop(Some(tokio::spawn(async move {
            node_accept_loop(node_listener, node_state, node_shutdown).await;
        })));

        let http_state = Arc::clone(&state);
        let http_shutdown = shutdown_rx;
        let http_accept_task = AbortTaskOnDrop(Some(tokio::spawn(async move {
            http_accept_loop(http_listener, http_state, http_shutdown).await;
        })));

        Ok(HubServerHandle {
            node_addr,
            http_addr,
            hub_fingerprint,
            hub_public_key_b64,
            hub_noise_public_key_b64,
            state,
            shutdown_tx,
            _node_accept_task: node_accept_task,
            _http_accept_task: http_accept_task,
        })
    }
}

/// Handle to a running [`HubServer`].
///
/// Dropping this handle signals shutdown to all active node and HTTP/SSE
/// connections and aborts both listener accept loops.
pub struct HubServerHandle {
    node_addr: SocketAddr,
    http_addr: SocketAddr,
    hub_fingerprint: String,
    hub_public_key_b64: String,
    hub_noise_public_key_b64: String,
    pub(super) state: Arc<HubServerState>,
    shutdown_tx: watch::Sender<bool>,
    _node_accept_task: AbortTaskOnDrop,
    _http_accept_task: AbortTaskOnDrop,
}

impl HubServerHandle {
    /// Bound socket address of the Noise IK node listener.
    pub fn node_addr(&self) -> SocketAddr {
        self.node_addr
    }

    /// Bound socket address of the HTTP/1.1 + SSE client API listener.
    pub fn http_addr(&self) -> SocketAddr {
        self.http_addr
    }

    /// SHA-256 fingerprint (`sha256:<hex>`) of the hub's Ed25519 [`InstallKey`].
    pub fn hub_fingerprint(&self) -> &str {
        &self.hub_fingerprint
    }

    /// Base64-encoded 32-byte Ed25519 public key of the hub.
    pub fn hub_public_key_b64(&self) -> &str {
        &self.hub_public_key_b64
    }

    /// Base64-encoded 32-byte X25519 Noise static public key of the hub.
    pub fn hub_noise_public_key_b64(&self) -> &str {
        &self.hub_noise_public_key_b64
    }

    /// Snapshot of hub server counters (replay, registration, SSE controls,
    /// idle timeouts, and command queue/pending-ack rejections).
    pub fn metrics(&self) -> HubServerMetrics {
        self.state.snapshot_metrics()
    }

    /// Stop accepting new connections, signal active connections to close, and
    /// wait up to `grace` for them to finish before returning.
    pub async fn shutdown(mut self, grace: Duration) {
        let _ = self.shutdown_tx.send(true);
        let node_accept_task = self._node_accept_task.0.take();
        let http_accept_task = self._http_accept_task.0.take();
        if let Some(task) = node_accept_task {
            let _ = task.await;
        }
        if let Some(task) = http_accept_task {
            let _ = task.await;
        }
        if timeout(grace, self.state.wait_for_connections())
            .await
            .is_err()
        {
            let remaining_connections = self.state.active_connections.load(Ordering::Acquire);
            tracing::warn!(
                remaining_connections,
                "hub shutdown grace period elapsed with connections still active"
            );
        }
    }
}

impl Drop for HubServerHandle {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
    }
}
