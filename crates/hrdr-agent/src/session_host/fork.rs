//! Forking a saved session into an independent live host.

use std::path::Path;
use std::sync::{
    Arc,
    PoisonError,
};

use super::host::SessionHandle;
use super::service::SessionService;
use super::startup;
use super::types::{
    ResumeOptions,
    SessionError,
    SessionId,
};

impl SessionService {
    /// Fork session `id` (from `cwd`) into a new session with its own id and
    /// open lock, and start a live host for the fork.
    ///
    /// The source snapshot is read without taking its open lock, so a session
    /// already live — here or in another process — forks without disturbing it.
    /// The fork's display history is copied alongside its state. Trust and the
    /// persisted profile follow the same narrowing rules as [`Self::resume`].
    /// A non-blank `name` replaces the derived `"<source> (fork)"` name and
    /// pins the fork (`named_by_user = true`).
    ///
    /// # Errors
    ///
    /// Returns [`SessionError::Unknown`] when the source session does not
    /// exist, [`SessionError::Io`] when it cannot be read, copied or saved, and
    /// [`SessionError::Config`] when the fork's configuration cannot build.
    pub async fn fork(
        &self,
        id: &SessionId,
        cwd: &Path,
        name: Option<String>,
    ) -> Result<SessionHandle, SessionError> {
        let cwd_str = cwd.display().to_string();
        let writer_start = super::writers::lock_writer_start(&self.sessions, cwd)?;
        let json = self.sessions.session_json(&cwd_str, id.as_str());
        let source = if json.exists() {
            json
        } else {
            let compressed = json.with_extension("json.zst");
            if compressed.exists() {
                compressed
            } else {
                return Err(SessionError::Unknown);
            }
        };
        let unix_style_paths = self.config.config.unix_style_paths;
        let (new_id, mut session, lock) =
            crate::Session::fork_in(&self.sessions, &cwd_str, &source, unix_style_paths)
                .map_err(|error| SessionError::Io(format!("{error:#}")))?;
        if let Some(name) = name.filter(|name| !name.trim().is_empty()) {
            session.state.name = name;
            session.state.named_by_user = true;
            session
                .save_in(&self.sessions, &new_id, unix_style_paths)
                .map_err(|error| SessionError::Io(format!("{error:#}")))?;
        }
        let new_session_id = SessionId::new(new_id);
        let host = startup::start_restored(
            &self.config,
            &self.sessions,
            session.state,
            new_session_id.clone(),
            lock,
            writer_start,
            Arc::clone(&self.hosts),
            &ResumeOptions::default(),
        )
        .await?;
        {
            let mut hosts = self.hosts.lock().unwrap_or_else(PoisonError::into_inner);
            hosts.insert(host.live_key.clone(), Arc::clone(&host));
        }
        Ok(SessionHandle::from_host(host))
    }
}
