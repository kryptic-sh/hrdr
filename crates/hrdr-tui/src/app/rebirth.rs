//! Rebirth: the interactive frontend's half of the in-place restart.
//!
//! The `rebirth` tool sends a [`hrdr_tools::RebirthRequest`] through the hook
//! attached to the main agent. The driver wakes on it, answers the tool with a
//! refusal (naming what is still live) or acceptance, then runs the graceful
//! exit that saves the session, records the one-shot continuation marker and
//! releases the open-lock when the [`App`] drops. The explicit resume-by-id
//! startup path consumes that marker and returns the continuation note so the
//! driver can submit it through the ordinary startup-command path.

use super::*;
use crate::RebirthPlan;
use hrdr_tools::{
    RebirthPreconditions,
    RebirthReply,
    RebirthRequest,
    validate_rebirth_preconditions,
};
use tokio::sync::oneshot;

/// Why this platform cannot perform a rebirth yet, if it cannot.
///
/// Windows has no verified spawn-and-wait/exec path; any other non-Unix platform
/// lacks the exec implementation too, and both refuse before any save or quit
/// side effect rather than silently appearing to restart.
fn platform_refusal() -> Option<&'static str> {
    #[cfg(windows)]
    {
        Some("rebirth is not supported on Windows yet")
    }
    #[cfg(all(not(windows), not(unix)))]
    {
        Some("rebirth is not supported on this platform: no process-exec support")
    }
    #[cfg(unix)]
    {
        None
    }
}

/// The visible transcript notice a restarted process shows, naming the binary
/// it actually runs from and its version so a stale build is visible.
fn rebirth_notice(session_id: &str, exe: &str, version: &str) -> String {
    format!("rebirth: resumed session '{session_id}' on {exe} (hrdr {version})")
}

/// Answer the rebirth tool's reply channel with a refusal, if it is still
/// waiting. A dropped receiver means the tool call is gone and nothing can act
/// on the reply.
fn refuse_reply(reply: Option<oneshot::Sender<RebirthReply>>, reason: &str) {
    if let Some(reply) = reply {
        let _ = reply.send(RebirthReply::Refused {
            reason: reason.to_string(),
        });
    }
}

impl App {
    /// Take the pending rebirth request the hook forwarder delivered.
    pub(crate) fn take_pending_rebirth_request(&mut self) -> Option<RebirthRequest> {
        self.pending_rebirth_request.take()
    }

    /// The startup command a driver submits after startup setup: a rebirth
    /// target resumes that exact session and returns its continuation note
    /// (dropping the original command), while an ordinary launch keeps the
    /// original command and hands startup resume to the background lookup.
    pub(crate) fn startup_command(
        &mut self,
        original: Option<String>,
        rebirth_target: Option<&str>,
    ) -> Result<Option<String>, String> {
        match rebirth_target {
            Some(target) => self.resume_rebirth_session(target),
            None => {
                self.spawn_auto_resume();
                Ok(original)
            }
        }
    }

    /// Snapshot the live state a rebirth would discard, from this app's
    /// registry, queues, background work, unsent drafts, compaction flag, hub
    /// attachment and persisted session id.
    pub(crate) fn rebirth_preconditions(&self) -> RebirthPreconditions {
        let running_subagents = self.registry.running_subagents().len();
        let retained_subagents = self
            .registry
            .background_subagents()
            .len()
            .saturating_sub(running_subagents);
        RebirthPreconditions {
            running_subagents,
            retained_subagents,
            active_background: self.running_background_commands(),
            parked_waitouts: self.park_waitouts.len(),
            queued_user_prompts: self.registry.pending_humans(hrdr_agent::MAIN_KEY),
            queued_peer_input: self.registry.pending_peers(hrdr_agent::MAIN_KEY),
            held_commands: self.queued_commands(),
            composer_draft: !self.editor.content().trim().is_empty(),
            pending_attachments: self.pending_attachments.len(),
            stashed_drafts: self.stash.len(),
            pane_drafts: self.unsent_pane_drafts(),
            compacting: self.compacting(),
            hub_attached: self.hub_client.is_some(),
            session_id: self.state().id.clone(),
        }
    }

    /// Count panes other than the active one whose saved `PaneView::draft` is
    /// non-empty. The active pane's live draft is the composer, checked
    /// separately by the snapshot, so its older stowed copy is not counted.
    fn unsent_pane_drafts(&self) -> usize {
        let active = self.panes.active();
        std::iter::once(self.panes.main())
            .chain(self.panes.subs())
            .filter(|pane| pane.id != active && !pane.view.draft.trim().is_empty())
            .count()
    }

    /// Why a rebirth request must be refused right now, before any side effect:
    /// platform support and every live precondition, each named.
    pub(crate) fn rebirth_preflight(&self) -> Result<(), String> {
        if let Some(reason) = platform_refusal() {
            return Err(reason.to_string());
        }
        validate_rebirth_preconditions(&self.rebirth_preconditions())
            .map_err(|error| error.to_string())
    }

    /// Stop peer admission, then re-check the full precondition snapshot so a
    /// peer message accepted in the window before admission closed refuses the
    /// rebirth. A refusal restores messaging and leaves the queued messages on
    /// the mailbox for the still-live session.
    pub(crate) async fn stop_messaging_and_recheck_rebirth(&mut self) -> Result<(), String> {
        let undelivered_before = self.messaging.undelivered_on_exit;
        self.shutdown_messaging().await;
        let snapshot = self.rebirth_preconditions();
        if let Err(error) = validate_rebirth_preconditions(&snapshot) {
            let reason = error.to_string();
            self.restore_messaging_after_aborted_rebirth(undelivered_before);
            return Err(reason);
        }
        Ok(())
    }

    /// Undo the exit-time peer accounting and start messaging again after an
    /// aborted rebirth, so the live session keeps receiving peers.
    fn restore_messaging_after_aborted_rebirth(&mut self, undelivered_before: usize) {
        self.messaging.undelivered_on_exit = undelivered_before;
        self.sync_messaging();
    }

    /// Answer a rebirth request from the `rebirth` tool: refuse with the named
    /// blockers (no side effects), or accept once peer admission is closed and
    /// the graceful exit produces the plan.
    pub(crate) async fn handle_rebirth_request(
        &mut self,
        request: RebirthRequest,
    ) -> Option<RebirthPlan> {
        let RebirthRequest { note, reply } = request;
        self.perform_rebirth_exit(note, Some(reply)).await.ok()
    }

    /// Perform the rebirth graceful exit: validate, close peer admission and
    /// re-check the snapshot, cancel the current turn, reap it, record the
    /// one-shot continuation marker, save through the graceful-exit path
    /// (including the clean-shutdown marker), run the `session_end` hooks and
    /// return the plan. A save failure or a post-admission refusal restores
    /// messaging and leaves the session alive; no plan is returned. `reply`
    /// answers the tool before the turn is cancelled (accepted) or on a refusal;
    /// direct callers pass `None`.
    pub(crate) async fn perform_rebirth_exit(
        &mut self,
        note: String,
        mut reply: Option<oneshot::Sender<RebirthReply>>,
    ) -> Result<RebirthPlan, String> {
        if let Err(reason) = self.rebirth_preflight() {
            refuse_reply(reply.take(), &reason);
            return Err(reason);
        }
        let Some(session_id) = self.state().id.clone().filter(|id| !id.trim().is_empty()) else {
            let reason = "rebirth refused: the session has no persisted id to resume".to_string();
            refuse_reply(reply.take(), &reason);
            return Err(reason);
        };
        let undelivered_before = self.messaging.undelivered_on_exit;
        if let Err(reason) = self.stop_messaging_and_recheck_rebirth().await {
            refuse_reply(reply.take(), &reason);
            return Err(reason);
        }
        if let Some(reply) = reply.take()
            && reply.send(RebirthReply::Accepted).is_err()
        {
            self.restore_messaging_after_aborted_rebirth(undelivered_before);
            let message = "rebirth refused: the requesting tool call is gone".to_string();
            self.push_entry(Entry::system(message.clone()));
            return Err(message);
        }
        if self.running() || self.turn_handle.is_some() {
            self.cancel_model_turn(true);
        }
        self.reap_cancelled_turn().await;
        self.state_mut().continuation = Some(note.clone());
        if let Err(errors) = self.save_on_graceful_exit().await {
            self.restore_messaging_after_aborted_rebirth(undelivered_before);
            let state = self.state_mut();
            state.continuation = None;
            state.clean_shutdown = false;
            let message = format!(
                "rebirth failed — the session could not be saved: {}",
                errors.join("; ")
            );
            self.push_entry(Entry::system(message.clone()));
            return Err(message);
        }
        self.run_session_end_hooks().await;
        Ok(RebirthPlan { session_id, note })
    }

    /// The explicit same-session startup resume for a rebirth: open `target`
    /// by exact id under its open-lock, adopt it, show the rebirth notice and
    /// return its one-shot continuation note (if any) for the caller to submit
    /// through the ordinary startup-command path. Missing, busy or unreadable
    /// targets fail loudly and never fall back to a fresh or latest session.
    pub(crate) fn resume_rebirth_session(
        &mut self,
        target: &str,
    ) -> Result<Option<String>, String> {
        self.cancel_pending_auto_resume();
        let id = target.trim();
        if id.is_empty() {
            return Err(
                "rebirth: HRDR_REBIRTH_SESSION is empty — refusing to start a fresh \
                 session"
                    .to_string(),
            );
        }
        let meta = hrdr_app::list_sessions(self.unix_style_paths())
            .into_iter()
            .find(|meta| meta.id == id)
            .ok_or_else(|| {
                format!("rebirth: session '{id}' was not found — refusing to start a fresh session")
            })?;
        if let Some(error) = meta.error {
            return Err(format!(
                "rebirth: session '{id}' could not be read: {error}"
            ));
        }
        let (session, lock) = hrdr_app::Session::open_path(&meta.path, self.unix_style_paths())
            .map_err(|error| match error {
                hrdr_app::OpenError::Busy { pid, .. } => format!(
                    "rebirth: session '{id}' is open in another hrdr window (pid {pid}) — \
                     refusing to continue"
                ),
                hrdr_app::OpenError::Load(error) => {
                    format!("rebirth: session '{id}' could not be loaded: {error:#}")
                }
            })?;
        let continuation = session
            .state
            .continuation
            .as_deref()
            .map(str::trim)
            .filter(|note| !note.is_empty())
            .map(str::to_string);
        // Keep a jailed conversation jailed when no explicit outside-jail flag
        // says otherwise: a rebirth must not widen the session's sandbox.
        if let Err(error) = self.gate_jailed_resume(&session.state, false) {
            drop(lock);
            return Err(format!("rebirth: session '{id}' refused: {error}"));
        }
        self.active_lock = Some(lock);
        self.pending_fork = None;
        self.apply_session(id.to_string(), session);
        if continuation.is_some() {
            // The marker is one-shot: persist its consumption before the
            // continuation turn can run, so a second restart can never replay it.
            match hrdr_app::save_session(self.state(), self.unix_style_paths()) {
                Ok(Some(outcome)) => {
                    if let Some(lock) = outcome.open_lock {
                        self.active_lock = Some(lock);
                    }
                }
                Ok(None) => {
                    return Err(format!(
                        "rebirth: session '{id}' had no user message to save after clearing its \
                         continuation marker"
                    ));
                }
                Err(error) => {
                    return Err(format!(
                        "rebirth: clearing the continuation marker on session '{id}' failed: \
                         {error:#}"
                    ));
                }
            }
        }
        let exe = std::env::current_exe()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|error| format!("unknown ({error})"));
        self.push_entry(Entry::notice(rebirth_notice(
            id,
            &exe,
            env!("CARGO_PKG_VERSION"),
        )));
        Ok(continuation)
    }
}

#[cfg(test)]
mod tests {
    use super::platform_refusal;

    #[cfg(unix)]
    #[test]
    fn unix_supports_rebirth_preflight() {
        assert_eq!(platform_refusal(), None);
    }

    #[cfg(windows)]
    #[test]
    fn windows_rebirth_preflight_refuses_clearly() {
        let reason = platform_refusal().expect("Windows must refuse rebirth");
        assert!(
            reason.contains("Windows") && reason.contains("not supported"),
            "the refusal names Windows as unsupported: {reason}"
        );
    }
}
