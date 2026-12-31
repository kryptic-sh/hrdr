//! Listing live hosts and saved sessions as one newest-first list.

use std::collections::HashSet;
use std::path::{
    Path,
    PathBuf,
};
use std::sync::PoisonError;

use super::service::SessionService;
use super::types::{
    SessionError,
    SessionId,
    SessionSummary,
};

impl SessionService {
    /// Every session this service can see: live hosts it owns plus sessions
    /// saved on disk, deduplicated by `(cwd, id)` (a live entry wins) and sorted by
    /// `updated_at_ms` descending. `cwd` limits the result to sessions in that
    /// working directory.
    ///
    /// A saved session that could not be parsed is still listed with
    /// `model: None` and whatever metadata its file row carried; a live session
    /// always carries its snapshot's `status` and `model`.
    ///
    /// # Errors
    ///
    /// Never fails today; the live-table lock is recovered from poisoning.
    pub fn list(&self, cwd: Option<&Path>) -> Result<Vec<SessionSummary>, SessionError> {
        let unix_style_paths = self.config.config.unix_style_paths;
        let filter = cwd.map(super::host::cwd_key);
        let live: Vec<_> = {
            let hosts = self.hosts.lock().unwrap_or_else(PoisonError::into_inner);
            hosts.values().cloned().collect()
        };
        let mut summaries = Vec::new();
        let mut live_keys = HashSet::new();
        for host in live {
            let key = host.live_key.clone();
            if let Some(filter) = &filter
                && key.0 != *filter
            {
                continue;
            }
            let snapshot = host.snapshot();
            live_keys.insert(key);
            let name = {
                let state = host
                    .session_state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if state.name.trim().is_empty() {
                    Some(crate::default_session_name(&host.cwd.display().to_string()))
                } else {
                    Some(state.name.clone())
                }
            };
            summaries.push(SessionSummary {
                id: snapshot.id,
                cwd: snapshot.cwd,
                name,
                live: true,
                status: Some(snapshot.status),
                updated_at_ms: snapshot.updated_at_ms,
                model: Some(snapshot.model),
            });
        }
        let mut disk_keys = HashSet::new();
        for meta in crate::list_sessions_in(&self.sessions, unix_style_paths) {
            let id = SessionId::new(meta.id);
            let session_cwd = PathBuf::from(&meta.cwd);
            let key = (super::host::cwd_key(&session_cwd), id.clone());
            if live_keys.contains(&key) || !disk_keys.insert(key.clone()) {
                continue;
            }
            if let Some(filter) = &filter
                && key.0 != *filter
            {
                continue;
            }
            let name = (!meta.name.trim().is_empty()).then_some(meta.name);
            let updated_at_ms = i64::try_from(meta.updated)
                .unwrap_or(i64::MAX)
                .saturating_mul(1000);
            summaries.push(SessionSummary {
                id,
                cwd: session_cwd,
                name,
                live: false,
                status: None,
                updated_at_ms,
                model: meta.model,
            });
        }
        summaries.sort_by_key(|a| std::cmp::Reverse(a.updated_at_ms));
        Ok(summaries)
    }
}
