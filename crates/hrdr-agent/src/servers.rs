//! What an agent keeps running beside its turns, its MCP servers, its ACP agent
//! and that one's tool bridge, and the signal that says it was retired.

use std::sync::{
    Arc,
    Mutex,
    PoisonError,
    Weak,
};

use tokio::sync::watch;
use tokio::task::AbortHandle;

use crate::acp::AcpClient;

/// Reachable without the agent's lock: a replaced agent is shut down while a
/// connect or a hook may still hold it.
#[derive(Clone, Default)]
pub(crate) struct Servers {
    retired: Arc<watch::Sender<bool>>,
    mcp: Arc<Mutex<Vec<Arc<hrdr_tools::McpClient>>>>,
    acp: Arc<Mutex<Weak<AcpClient>>>,
    bridge: Arc<Mutex<Option<AbortHandle>>>,
}

impl Servers {
    pub(crate) fn is_retired(&self) -> bool {
        *self.retired.borrow()
    }

    /// Resolves once the agent is retired.
    pub(crate) async fn retired(&self) {
        // The sender is `self`'s, so the wait cannot fail.
        let _ = self.retired.subscribe().wait_for(|retired| *retired).await;
    }

    /// Keep a connected MCP server, or shut it down and answer `false` when the
    /// agent is retired.
    pub(crate) fn hold_mcp(&self, client: Arc<hrdr_tools::McpClient>) -> bool {
        let mut held = self.mcp.lock().unwrap_or_else(PoisonError::into_inner);
        // Read under the list's lock, which `shut_down` takes after it signals.
        if self.is_retired() {
            drop(held);
            client.shutdown();
            return false;
        }
        held.push(client);
        true
    }

    pub(crate) fn has_mcp(&self) -> bool {
        !self
            .mcp
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
    }

    /// Keep the live ACP agent within reach, or stop it at once when the agent
    /// is retired.
    pub(crate) fn hold_acp(&self, client: &Arc<AcpClient>) {
        let mut held = self.acp.lock().unwrap_or_else(PoisonError::into_inner);
        if self.is_retired() {
            client.kill();
        }
        *held = Arc::downgrade(client);
    }

    /// Keep the accept task of the live ACP tool bridge within reach, or stop
    /// it at once when the agent is retired.
    pub(crate) fn hold_bridge(&self, accept: AbortHandle) {
        let mut held = self.bridge.lock().unwrap_or_else(PoisonError::into_inner);
        if self.is_retired() {
            accept.abort();
        }
        *held = Some(accept);
    }

    /// Signal the retirement and stop every server held.
    pub(crate) fn shut_down(&self) {
        self.retired.send_replace(true);
        let held = std::mem::take(&mut *self.mcp.lock().unwrap_or_else(PoisonError::into_inner));
        for client in held {
            client.shutdown();
        }
        let acp = self.acp.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(client) = acp.upgrade() {
            client.kill();
        }
        let bridge = self.bridge.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(accept) = bridge.as_ref() {
            accept.abort();
        }
    }
}
