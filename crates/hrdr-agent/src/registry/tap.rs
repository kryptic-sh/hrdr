//! All-agent record observer: one tap sees every stamped event the registry
//! records, called outside the entries lock.

use std::sync::Arc;

use super::AgentRegistry;
use crate::StampedEvent;

/// Callback that observes each [`StampedEvent`] recorded on any agent, with the
/// registry key of the agent it was recorded on.
pub type EventTap = Arc<dyn Fn(u64, &StampedEvent) + Send + Sync>;

/// Hand `ev` to the installed tap, if any.
///
/// Callers invoke this only after releasing the registry's entries lock, so a
/// tap that acquires another lock of its own cannot deadlock with the registry.
pub(crate) fn notify(tap: Option<&EventTap>, key: u64, ev: &StampedEvent) {
    if let Some(tap) = tap {
        tap(key, ev);
    }
}

impl AgentRegistry {
    /// Install or clear the callback that observes every stamped event recorded
    /// on any agent — the session's own and every delegated one alike.
    ///
    /// The tap runs outside the registry's entries lock, so it may read the
    /// registry or take its own lock without deadlocking. Passing `None` stops
    /// further notifications.
    pub fn set_event_tap(&self, tap: Option<EventTap>) {
        *self.event_tap.lock().unwrap_or_else(|p| p.into_inner()) = tap;
    }

    /// The installed tap, cloned so the caller can invoke it after releasing the
    /// entries lock.
    pub(crate) fn event_tap(&self) -> Option<EventTap> {
        self.event_tap
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }
}
