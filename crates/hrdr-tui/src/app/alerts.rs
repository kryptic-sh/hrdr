//! What gets the user's attention: status toasts, the unseen-diagnostics toast
//! and the turn-end bell.

use super::*;
use std::time::Duration;

/// How often an unseen diagnostics batch may raise its toast. A build that
/// warns every frame would otherwise reset one toast for its whole duration.
pub(crate) const ERROR_TOAST_COOLDOWN: Duration = Duration::from_secs(30);

impl App {
    /// Whether the input pane should render masked (every char hidden) —
    /// while the `/login` wizard is waiting for the actual API key. The real
    /// value stays in the editor buffer untouched (`/login` reads it via
    /// `self.editor.content()` as usual); only the on-screen rendering
    /// changes, so the key isn't fully visible on screen as it's typed.
    /// Show a transient status toast: a command's output, a usage hint, a busy
    /// guard, a reload notice. These are chrome — regenerated on demand and
    /// never persisted, and they no longer live in the transcript at all: the
    /// toast stack is the transcript's `::Notice` replacement (see
    /// [`hrdr_app::EntryKind::Notice`]).
    ///
    /// Content that belongs to the conversation's history — a turn's error, a
    /// cancel, a compaction result, an agent warning — pushes `Entry::system`
    /// directly instead.
    pub(crate) fn system(&mut self, msg: impl Into<String>) {
        self.toasts.info(msg.into());
    }

    /// Ring the terminal bell when a turn finishes (shared gate: enabled +
    /// ran at least [`hrdr_app::BELL_MIN_SECS`], so quick replies stay silent).
    pub(super) fn maybe_bell(&self) {
        let elapsed = self
            .registry
            .turn(hrdr_agent::MAIN_KEY)
            .and_then(|t| t.started)
            .map(|t| t.elapsed().as_secs_f64());
        if hrdr_app::should_bell(self.bell, elapsed) {
            use std::io::Write;
            let mut out = std::io::stdout();
            let _ = out.write_all(b"\x07"); // BEL
            let _ = out.flush();
        }
    }

    /// Show the only on-screen hint a captured diagnostic gets: one warning
    /// toast per batch of unseen records, at most once per
    /// [`ERROR_TOAST_COOLDOWN`]. The TUI never prints a `tracing` record itself;
    /// `/errors` is where the detail lives. Returns `true` when a toast was
    /// pushed so the driver knows to redraw.
    pub(crate) fn poll_error_log(&mut self) -> bool {
        self.poll_error_log_from(hrdr_app::error_log::global())
    }

    pub(super) fn poll_error_log_from(&mut self, log: &hrdr_app::error_log::ErrorLog) -> bool {
        if log.latest_id() <= self.errors_seen {
            return false;
        }
        // Records stay unacknowledged while cooling down, so the toast that does
        // fire counts the whole batch rather than only the newest record.
        let now = Instant::now();
        if self
            .errors_toast_at
            .is_some_and(|at| now.duration_since(at) < ERROR_TOAST_COOLDOWN)
        {
            return false;
        }
        let fresh = log.newer_than(self.errors_seen);
        let Some(last) = fresh.last() else {
            return false;
        };
        self.errors_seen = last.id;
        self.errors_toast_at = Some(now);
        self.toasts.warn(hrdr_app::error_log::unseen_notice(&fresh));
        true
    }
}
