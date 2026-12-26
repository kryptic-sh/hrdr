//! Idle-wait timed nudges in the TUI: armed only while the session agent is
//! idle and waiting on running background work with an unfinished TODO or active
//! goal.

use std::time::Instant;

use super::App;

impl App {
    /// Poll the main agent's idle-wait timer at `now`, starting a turn with the
    /// nudge note when the interval has elapsed.
    pub(crate) fn maybe_idle_nudge_at(&mut self, now: Instant) {
        if self.running()
            || self.compacting()
            || self.turn_handle.is_some()
            || self.flush_in_flight
            || self.should_quit
            // The note would stay in the history beside the unanswered message, and
            // another would follow after every interval.
            || self.waits_for_provider()
        {
            self.idle_nudge.reset();
            self.idle_nudge_deadline = None;
            return;
        }
        let snapshot = self.registry.idle_nudge_snapshot(hrdr_agent::MAIN_KEY);
        let poll = self
            .idle_nudge
            .poll(now, self.cfg.idle_nudge_timeout_secs, snapshot);
        self.idle_nudge_deadline = poll.deadline;
        let Some(text) = poll.nudge else {
            return;
        };

        match self
            .registry
            .input_queue(hrdr_agent::MAIN_KEY)
            .submit_note(text)
        {
            Ok(hrdr_agent::Admitted::StartTurn) => {
                self.registry.record(
                    hrdr_agent::MAIN_KEY,
                    &hrdr_agent::AgentEvent::Notice(hrdr_agent::IDLE_NUDGE_NOTICE.to_string()),
                );
                self.sync_panes();
                self.launch_turn();
            }
            Ok(hrdr_agent::Admitted::Waiting) => {
                // Left queued behind whatever made the queue report busy;
                // `run_due_input` delivers it once the agent settles.
            }
            Err(_) => {
                // Queue full or unavailable: nothing was queued, and the
                // timer's post-fire reset still spaces the next attempt.
            }
        }
    }

    /// Next instant the idle-wait timer should be polled, if armed.
    pub(crate) fn idle_nudge_deadline(&self) -> Option<Instant> {
        self.idle_nudge_deadline
    }

    /// Reset the idle-wait timer on user input or activity (turn/compaction
    /// start and end), so the next full interval is measured from then.
    pub(crate) fn note_idle_nudge_activity(&mut self) {
        self.idle_nudge.reset();
        self.idle_nudge_deadline = None;
    }

    /// Earliest of the deferred frame, file-watch flush, idle-nudge and turn-retry
    /// deadlines — the `next_wake` instant passed to `wait_for_event_until`.
    pub(crate) fn next_event_wake(&self, deferred_frame: Option<Instant>) -> Option<Instant> {
        [
            deferred_frame,
            self.file_watch_deadline(),
            self.idle_nudge_deadline(),
            self.turn_retry_deadline(),
        ]
        .into_iter()
        .flatten()
        .min()
    }
}
