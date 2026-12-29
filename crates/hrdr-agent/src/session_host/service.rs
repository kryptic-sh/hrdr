//! The session service: the one entry point that mints a session id and starts
//! a host through startup.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use super::host::{LiveHosts, SessionHandle};
use super::startup;
use super::types::{SessionError, SessionServiceConfig, SessionSpec};

/// Owns the live hosts this process started through it.
pub struct SessionService {
    config: SessionServiceConfig,
    hosts: LiveHosts,
}

impl SessionService {
    /// Create a service with the base config and policy every session inherits.
    pub fn new(config: SessionServiceConfig) -> Self {
        Self {
            config,
            hosts: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Start a new session from `spec`.
    ///
    /// # Errors
    ///
    /// Returns [`SessionError::Config`] when the model does not resolve, the
    /// session is jailed with an ACP provider, or the agent cannot be built, and
    /// [`SessionError::Refused`] when a persisted session's open lock is already
    /// held by another instance.
    pub async fn start(&self, spec: SessionSpec) -> Result<SessionHandle, SessionError> {
        let minted = startup::mint_session_id(spec.persistence, &spec.cwd)?;
        let id = minted.id.clone();
        let host =
            startup::start_session(&self.config, &spec, minted, Arc::clone(&self.hosts)).await?;
        {
            let mut hosts = self.hosts.lock().unwrap_or_else(PoisonError::into_inner);
            hosts.retain(|_, weak| weak.strong_count() > 0);
            hosts.insert(id, Arc::downgrade(&host));
        }
        Ok(SessionHandle::from_host(host))
    }
}
