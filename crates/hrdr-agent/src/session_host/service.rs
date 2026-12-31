//! The session service: the one entry point that mints a session id and starts
//! a host through startup, and the table of live hosts this process owns.

use std::collections::HashMap;
use std::sync::{
    Arc,
    Mutex,
    PoisonError,
};

use super::host::{
    LiveHosts,
    SessionHandle,
    SessionHost,
};
use super::startup;
use super::types::{
    Persistence,
    SessionError,
    SessionId,
    SessionServiceConfig,
    SessionSpec,
};

/// Owns the live hosts this process started through it.
pub struct SessionService {
    pub(super) config: SessionServiceConfig,
    pub(super) hosts: LiveHosts,
    /// The session store every file read, write, list, resume and lock under
    /// this service's hosts goes through.
    pub(super) sessions: crate::SessionStore,
}

impl SessionService {
    /// Create a service with the base config and policy every session inherits,
    /// reading and writing sessions under the default sessions root.
    pub fn new(config: SessionServiceConfig) -> Self {
        Self::with_store(config, crate::SessionStore::at_default())
    }

    /// Create a service whose sessions live under `sessions`' root: every
    /// session file, lock, transcript and listing this service touches stays
    /// under it.
    pub fn with_store(config: SessionServiceConfig, sessions: crate::SessionStore) -> Self {
        Self {
            config,
            hosts: Arc::new(Mutex::new(HashMap::new())),
            sessions,
        }
    }

    /// Start a new session from `spec`.
    ///
    /// # Errors
    ///
    /// Returns [`SessionError::Config`] when the model or profile does not
    /// resolve, the session is jailed with an ACP provider, or the agent cannot
    /// be built, and [`SessionError::Busy`] when a persisted session's open lock
    /// is already held by another instance.
    pub async fn start(&self, spec: SessionSpec) -> Result<SessionHandle, SessionError> {
        self.start_with_trust(spec, self.config.trust).await
    }

    /// Start a new session with a per-session trust decision from the frontend
    /// instead of the service-wide default.
    ///
    /// # Errors
    ///
    /// As [`Self::start`].
    pub async fn start_with_trust(
        &self,
        spec: SessionSpec,
        trust: super::types::TrustMode,
    ) -> Result<SessionHandle, SessionError> {
        // Ephemeral sessions write no session files and hold no open lock or
        // reservation, so they take no writer-start lock either.
        let writer_start = match spec.persistence {
            Persistence::Save => Some(super::writers::lock_writer_start(
                &self.sessions,
                &spec.cwd,
            )?),
            Persistence::Ephemeral => None,
        };
        let minted = startup::mint_session_id(
            &self.sessions,
            spec.persistence,
            &spec.cwd,
            spec.name.as_deref(),
        )?;
        let host = startup::start_session(
            &self.config,
            &self.sessions,
            &spec,
            trust,
            minted,
            writer_start,
            Arc::clone(&self.hosts),
        )
        .await?;
        {
            let mut hosts = self.hosts.lock().unwrap_or_else(PoisonError::into_inner);
            hosts.insert(host.live_key.clone(), Arc::clone(&host));
        }
        Ok(SessionHandle::from_host(host))
    }

    /// Return a handle to an already-live session this service owns.
    ///
    /// Live hosts are keyed by working directory and id, since session ids are
    /// unique only within a directory. `attach` matches a live host by id; when
    /// several live hosts share an id across working directories, an open one
    /// with the smallest normalized cwd key (and failing that the same order)
    /// is returned.
    ///
    /// # Errors
    ///
    /// Returns [`SessionError::Unknown`] when no live host has that id, and
    /// [`SessionError::Closed`] when every matching host has closed.
    pub fn attach(&self, id: &SessionId) -> Result<SessionHandle, SessionError> {
        let matching: Vec<Arc<SessionHost>> = {
            let hosts = self.hosts.lock().unwrap_or_else(PoisonError::into_inner);
            let mut matching: Vec<Arc<SessionHost>> = hosts
                .values()
                .filter(|host| host.id == *id)
                .cloned()
                .collect();
            matching.sort_by(|a, b| a.live_key.0.cmp(&b.live_key.0));
            matching
        };
        if matching.is_empty() {
            return Err(SessionError::Unknown);
        }
        if let Some(host) = matching.into_iter().find(|host| !host.is_closed()) {
            return Ok(SessionHandle::from_host(host));
        }
        Err(SessionError::Closed)
    }

    /// Close every live session cleanly and return the collected `SessionEnd`
    /// hook notes.
    pub async fn shutdown(&self) -> Vec<String> {
        let hosts: Vec<Arc<SessionHost>> = {
            let mut hosts = self.hosts.lock().unwrap_or_else(PoisonError::into_inner);
            hosts.drain().map(|(_, host)| host).collect()
        };
        let mut notes = Vec::new();
        for host in hosts {
            match SessionHandle::from_host(host).close().await {
                Ok(mut session_notes) => notes.append(&mut session_notes),
                Err(error) => notes.push(format!("close failed: {error}")),
            }
        }
        notes
    }
}

impl Drop for SessionService {
    /// Dropping the service drops the live hosts it owned, so each host's
    /// `Drop` releases its open lock and retires its agent.
    fn drop(&mut self) {
        let hosts: Vec<Arc<SessionHost>> = {
            let mut hosts = self.hosts.lock().unwrap_or_else(PoisonError::into_inner);
            hosts.drain().map(|(_, host)| host).collect()
        };
        drop(hosts);
    }
}
