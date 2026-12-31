//! Resuming a saved session into a live host, with a fresh trust decision and
//! only ever narrowing what the session had saved.

use std::path::{
    Path,
    PathBuf,
};
use std::sync::{
    Arc,
    PoisonError,
};

use super::host::{
    SessionHandle,
    live_key,
};
use super::service::SessionService;
use super::startup;
use super::types::{
    SessionError,
    SessionId,
    TrustMode,
};

impl SessionService {
    /// Resume saved session `id` from `cwd` into a live host.
    ///
    /// The session's open lock is taken through [`crate::Session::open_path_in`],
    /// so a session held by another live instance — this service included —
    /// refuses with [`SessionError::Busy`] instead of opening a second writer,
    /// and a stale lock left by a dead process is reaped. The resume re-checks
    /// trust from this service's config, keeps a jailed session jailed, and
    /// re-applies the persisted profile only where it narrows the active config.
    ///
    /// # Errors
    ///
    /// Returns [`SessionError::Unknown`] when no session file exists for `id`
    /// under `cwd`, [`SessionError::Busy`] when its open lock is held,
    /// [`SessionError::Io`] when the file cannot be read, and
    /// [`SessionError::Config`] when the restored configuration cannot build.
    pub async fn resume(
        &self,
        id: &SessionId,
        cwd: &Path,
        options: super::types::ResumeOptions,
    ) -> Result<SessionHandle, SessionError> {
        let live = {
            let hosts = self.hosts.lock().unwrap_or_else(PoisonError::into_inner);
            hosts.contains_key(&live_key(cwd, id))
        };
        if live {
            return Err(SessionError::Busy {
                holder: Some("a live session host in this service".to_string()),
            });
        }
        let cwd_str = cwd.display().to_string();
        let writer_start = super::writers::lock_writer_start(&self.sessions, cwd)?;
        let unix_style_paths = self.config.config.unix_style_paths;
        let json = self.sessions.session_json(&cwd_str, id.as_str());
        let path = if json.exists() {
            json
        } else {
            let compressed = json.with_extension("json.zst");
            if compressed.exists() {
                compressed
            } else {
                // A live session holds its open lock before its first save
                // writes a file; report that hold as Busy, not as unknown.
                if let Err(busy) =
                    crate::acquire_session_lock_in(&self.sessions, &cwd_str, id.as_str())
                {
                    return Err(busy_error(busy));
                }
                return Err(SessionError::Unknown);
            }
        };
        let (session, lock) = crate::Session::open_path_in(&self.sessions, &path, unix_style_paths)
            .map_err(open_error_to_session_error)?;
        let requested_cwd = std::fs::canonicalize(cwd).map_err(|error| {
            SessionError::Config(format!(
                "the requested working directory {} cannot be resolved: {error}",
                cwd.display()
            ))
        })?;
        let saved_cwd_raw = session.state.cwd.trim();
        if saved_cwd_raw.is_empty() {
            return Err(SessionError::Config(
                "the saved session has no working directory".to_string(),
            ));
        }
        let saved_cwd = PathBuf::from(saved_cwd_raw);
        let saved_canonical = std::fs::canonicalize(&saved_cwd).map_err(|error| {
            SessionError::Config(format!(
                "the saved session's working directory {} cannot be resolved: {error}",
                saved_cwd.display()
            ))
        })?;
        if saved_canonical != requested_cwd {
            return Err(SessionError::Config(format!(
                "the saved session belongs to {}, not the requested working directory {}",
                saved_canonical.display(),
                requested_cwd.display()
            )));
        }
        let trust = options.trust.unwrap_or(self.config.trust);
        if matches!(trust, TrustMode::Trusted)
            && !crate::trust::is_trusted_for_session(&saved_canonical)
        {
            return Err(SessionError::Untrusted);
        }
        let host = startup::start_restored(
            &self.config,
            &self.sessions,
            session.state,
            id.clone(),
            lock,
            writer_start,
            Arc::clone(&self.hosts),
            &options,
        )
        .await?;
        {
            let mut hosts = self.hosts.lock().unwrap_or_else(PoisonError::into_inner);
            hosts.insert(host.live_key.clone(), Arc::clone(&host));
        }
        Ok(SessionHandle::from_host(host))
    }
}

/// Map a session-open failure into the seam's error vocabulary, naming a live
/// lock holder with its PID and start time when known.
pub(super) fn open_error_to_session_error(error: crate::OpenError) -> SessionError {
    match error {
        crate::OpenError::Busy { pid, started } => busy_error(crate::SessionBusy { pid, started }),
        crate::OpenError::Load(error) => SessionError::Io(format!("{error:#}")),
    }
}

fn busy_error(busy: crate::SessionBusy) -> SessionError {
    SessionError::Busy {
        holder: (busy.pid != 0).then(|| format!("pid {} (started {})", busy.pid, busy.started)),
    }
}
