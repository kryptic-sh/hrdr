//! Port-holder election among the sessions of one machine sharing a listen
//! address.

use std::io;
use std::net::SocketAddr;
use std::sync::{
    Arc,
    Mutex,
};
use std::time::Duration;

use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use super::{
    NetworkListener,
    PeerTrust,
};
use crate::messaging::Messaging;
use crate::messaging::identity::InstallKey;

/// Default interval between standby leader-election TCP bind attempts.
pub const DEFAULT_LEADER_RETRY_DELAY: Duration = Duration::from_secs(2);

/// Opportunistic TCP port-holder leader election with `local_ipc` fan-out.
///
/// Multiple `hrdr` sessions on the same machine can share a single configured
/// `peer_listen_addr` without a daemon: the first instance to bind the port
/// becomes the leader and fans out remote probes, messages, and attachment
/// chunks to sibling sessions over kernel-authenticated `local_ipc`. Subsequent
/// instances observe `AddrInUse` and enter standby, retrying every
/// `retry_delay` until the current leader exits and they take over.
pub struct NetworkLeader {
    trust: Arc<Mutex<PeerTrust>>,
    local_messaging: Arc<Mutex<Arc<Messaging>>>,
    listener: Arc<Mutex<Option<NetworkListener>>>,
    shutdown: Mutex<Option<oneshot::Sender<()>>>,
    watcher: Mutex<Option<JoinHandle<()>>>,
}

impl NetworkLeader {
    /// Start leader election on `addr`.
    ///
    /// - If `addr` binds immediately, enters leader mode (`is_leader() == true`).
    /// - If `addr` is already held (`AddrInUse`), enters standby mode
    ///   (`is_leader() == false`) and retries every `retry_delay` until the
    ///   port becomes free or [`Self::shutdown`] / `Drop` runs.
    /// - Any other bind error (e.g. `PermissionDenied`, `AddrNotAvailable`) is
    ///   returned immediately.
    pub async fn start(
        addr: SocketAddr,
        install_key: InstallKey,
        trust: PeerTrust,
        local_messaging: Arc<Messaging>,
        retry_delay: Duration,
    ) -> io::Result<Self> {
        let install_key = Arc::new(install_key);
        let trust = Arc::new(Mutex::new(trust));
        let local_slot = Arc::new(Mutex::new(Arc::clone(&local_messaging)));
        match NetworkListener::bind_with_local_fanout(
            addr,
            None,
            Arc::clone(&install_key),
            Arc::clone(&trust),
            local_messaging,
            None,
        )
        .await
        {
            Ok(bound) => Ok(Self {
                trust,
                local_messaging: local_slot,
                listener: Arc::new(Mutex::new(Some(bound))),
                shutdown: Mutex::new(None),
                watcher: Mutex::new(None),
            }),
            Err(err) if err.kind() == io::ErrorKind::AddrInUse => {
                let listener = Arc::new(Mutex::new(None));
                let listener_bg = Arc::clone(&listener);
                let trust_bg = Arc::clone(&trust);
                let local_bg = Arc::clone(&local_slot);
                let (shutdown_tx, mut stopping) = oneshot::channel();
                let watcher = tokio::spawn(async move {
                    loop {
                        tokio::select! {
                            _ = &mut stopping => break,
                            _ = tokio::time::sleep(retry_delay) => {}
                        }
                        let current_local = Arc::clone(&local_bg.lock().unwrap());
                        match NetworkListener::bind_with_local_fanout(
                            addr,
                            None,
                            Arc::clone(&install_key),
                            Arc::clone(&trust_bg),
                            Arc::clone(&current_local),
                            None,
                        )
                        .await
                        {
                            Ok(bound) => {
                                // Lock `listener` before `local_bg` (same order as
                                // `set_local_messaging`) and reconcile if a swap
                                // happened while `bind_with_local_fanout` was in flight.
                                let mut listener_guard = listener_bg.lock().unwrap();
                                let latest = Arc::clone(&local_bg.lock().unwrap());
                                if !Arc::ptr_eq(&latest, &current_local) {
                                    bound.set_local_messaging(latest);
                                }
                                *listener_guard = Some(bound);
                                break;
                            }
                            Err(err) if err.kind() == io::ErrorKind::AddrInUse => continue,
                            Err(_) => break,
                        }
                    }
                });
                Ok(Self {
                    trust,
                    local_messaging: local_slot,
                    listener,
                    shutdown: Mutex::new(Some(shutdown_tx)),
                    watcher: Mutex::new(Some(watcher)),
                })
            }
            Err(err) => Err(err),
        }
    }

    /// Swap the attached local [`Messaging`] runtime in place without releasing
    /// the TCP listener port (e.g. across session rotation). Both an active
    /// leader listener and a standby watcher pick up the new runtime.
    pub fn set_local_messaging(&self, local_messaging: Arc<Messaging>) {
        // Lock `listener` before `local_messaging` (matching the standby watcher)
        // so the swap is atomic with respect to standby takeover.
        let listener_guard = self.listener.lock().unwrap();
        *self.local_messaging.lock().unwrap() = Arc::clone(&local_messaging);
        if let Some(listener) = listener_guard.as_ref() {
            listener.set_local_messaging(local_messaging);
        }
    }

    /// Whether this instance currently holds the TCP listener port.
    pub fn is_leader(&self) -> bool {
        self.listener.lock().unwrap().is_some()
    }

    /// Bound socket address when this instance is currently the leader.
    pub fn local_addr(&self) -> Option<SocketAddr> {
        self.listener
            .lock()
            .unwrap()
            .as_ref()
            .map(NetworkListener::local_addr)
    }

    /// Shared handle to the pinned peer trust registry.
    pub fn trust(&self) -> &Arc<Mutex<PeerTrust>> {
        &self.trust
    }

    /// Stop any standby retry watcher and release the active TCP listener.
    pub async fn shutdown(&self) {
        if let Some(shutdown) = self.shutdown.lock().unwrap().take() {
            let _ = shutdown.send(());
        }
        let watcher = self.watcher.lock().unwrap().take();
        if let Some(watcher) = watcher {
            let _ = watcher.await;
        }
        let listener = self.listener.lock().unwrap().take();
        if let Some(listener) = listener {
            listener.close().await;
        }
    }
}

impl Drop for NetworkLeader {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.lock().unwrap().take() {
            let _ = shutdown.send(());
        }
        if let Some(watcher) = self.watcher.lock().unwrap().take() {
            watcher.abort();
        }
        let _ = self.listener.lock().unwrap().take();
    }
}
