//! Notices raised outside a turn: queueing them without repeats and draining them.

use super::*;

/// Queue `notice` once per conversation: an exact text already announced is not
/// repeated, while a changed notice (another folder, another size) is new.
pub(super) fn queue_notice_once(
    pending: &mut Vec<String>,
    announced: &mut HashSet<String>,
    notice: String,
) {
    if announced.insert(notice.clone()) {
        pending.push(notice);
    }
}

impl Agent {
    /// Take the notices queued outside a turn (see the `pending_notices` field).
    /// [`Agent::run`] drains this at the top of a turn into
    /// [`AgentEvent::Notice`]; a frontend that just applied a `/model` switch
    /// drains it there instead, so the notice lands with the switch rather than
    /// one turn later.
    pub fn take_pending_notices(&mut self) -> Vec<String> {
        std::mem::take(&mut self.pending_notices)
    }

    /// Queue `notice` unless this exact text is already queued or has already
    /// been announced in this conversation. The set survives draining the queue, so
    /// a re-gather after a server connect, a resume or a switch to another identity
    /// cannot repeat a notice the user has already read. It is emptied by
    /// [`Self::clear`], and entries for a skipped doc are forgotten when that doc
    /// is no longer skipped or the cwd moves, taking any stale queued line with
    /// them; an explicit model switch re-announces its pre-flight notices instead
    /// of going through here. A changed text is a new notice.
    pub(crate) fn announce(&mut self, notice: String) {
        let fresh = self.announced_notices.insert(notice.clone());
        if fresh && !self.pending_notices.contains(&notice) {
            self.pending_notices.push(notice);
        }
    }
}
