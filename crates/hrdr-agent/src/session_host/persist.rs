//! Session persistence and durable history for a [`super::host::SessionHost`].
//!
//! A `Persistence::Save` host owns its session's file state: it snapshots the
//! live agent and registry into a [`crate::SessionState`] and writes it through
//! [`crate::Session::save_in`] on turn end, cancel and close. The host holds the
//! session's open lock for its whole lifetime; `close` drops it last.

use std::sync::PoisonError;

use super::AgentRef;
use super::host::SessionHost;
use super::types::{
    PendingAsk,
    Persistence,
    SessionError,
};
use crate::{
    AgentEvent,
    MAIN_KEY,
    Session,
};

/// One live snapshot of the agent fields a session save carries.
struct AgentSnapshot {
    messages: Vec<crate::Message>,
    todos: Vec<hrdr_tools::TodoItem>,
    goal: Option<hrdr_tools::Goal>,
    acp_session: Option<crate::PersistedAcpSession>,
    model: crate::ModelRef,
    base_url: String,
    read_only: bool,
    jailed: bool,
    context_window: Option<u32>,
    active_background_tasks: Vec<crate::PersistedBackgroundTask>,
}

impl SessionHost {
    /// Write the current conversation to the session file. A no-op for an
    /// ephemeral session. `clean_shutdown` marks a deliberate close so a later
    /// resume does not report the deliberately stopped background work as dead.
    ///
    /// # Errors
    ///
    /// Returns [`SessionError::Io`] when the state cannot be serialized or
    /// written to disk.
    pub(super) async fn persist(&self, clean_shutdown: bool) -> Result<(), SessionError> {
        if !matches!(self.persistence, Persistence::Save) {
            return Ok(());
        }
        let snapshot = self.agent_snapshot().await;
        let usage = {
            let mut usage = self.registry.usage(MAIN_KEY).unwrap_or_default();
            if usage.context_window.is_none() {
                usage.context_window = snapshot.context_window;
            }
            usage
        };
        let subagent_runs = self.registry.subagent_runs();
        let last_id = self.registry.ids().last();
        let turn_in_progress = self.has_running_turns();
        let mut state = {
            let stored = self
                .session_state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            stored.clone()
        };
        state.sync_from(
            snapshot.messages,
            snapshot.todos,
            snapshot.goal,
            self.cwd.display().to_string(),
            self.naming,
            snapshot.acp_session,
        );
        state.profile.clone_from(&self.profile);
        state.model = snapshot.model;
        state.base_url = snapshot.base_url;
        state.read_only = snapshot.read_only;
        state.jailed |= snapshot.jailed;
        state.usage = usage;
        state.turn_in_progress = turn_in_progress;
        // `failed_turn` is written by the TUI turn-retry loop until turn retry moves into the host.
        state.failed_turn = None;
        state.active_background_tasks = snapshot.active_background_tasks;
        state.subagent_runs = subagent_runs;
        // The queued questions the user has not answered are saved with the
        // session and restored into the queue at the next resume.
        state.pending_asks = self
            .ask
            .pending()
            .iter()
            .filter_map(PendingAsk::persisted)
            .collect();
        state.last_id = last_id;
        state.clean_shutdown = clean_shutdown;
        Session::new(state.clone())
            .save_in(&self.sessions, self.id.as_str(), self.unix_style_paths)
            .map_err(|error| SessionError::Io(format!("{error:#}")))?;
        let mut stored = self
            .session_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *stored = state;
        Ok(())
    }

    /// Persist the session, surfacing a failure as a notice on the main agent's
    /// transcript rather than dropping it silently.
    pub(super) async fn persist_and_report(&self, clean_shutdown: bool) {
        if !matches!(self.persistence, Persistence::Save) {
            return;
        }
        if let Err(error) = self.persist(clean_shutdown).await {
            self.registry.record(
                MAIN_KEY,
                AgentEvent::Notice(format!("session save failed: {error}")),
            );
        }
    }

    async fn agent_snapshot(&self) -> AgentSnapshot {
        let guard = self.agent.lock().await;
        let goal = guard
            .goal()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let active_background_tasks = guard
            .background_tasks()
            .lock()
            .map(|tasks| {
                tasks
                    .iter()
                    .filter(|task| {
                        (!task.done && !task.cancelled)
                            || (task.repeat.is_some() && hrdr_tools::report_is_owed(task))
                    })
                    .map(crate::PersistedBackgroundTask::from_task)
                    .collect()
            })
            .unwrap_or_default();
        AgentSnapshot {
            messages: guard.messages_owned(),
            todos: guard.todos_owned(),
            goal,
            acp_session: guard.acp_session_binding(),
            model: guard.model_ref().clone(),
            base_url: guard.resolved().base_url().to_string(),
            read_only: guard.read_only(),
            jailed: guard.sandbox_policy().mode == hrdr_tools::SandboxMode::Jail,
            context_window: guard.context_window(),
            active_background_tasks,
        }
    }

    /// The durable (or, for an ephemeral session, recorded) canonical records
    /// for `agent`, in order. A torn line is skipped rather than truncating the
    /// history, matching the transcript fold a resume uses.
    pub(super) fn history(
        &self,
        agent: &AgentRef,
    ) -> Result<Vec<hrdr_transcript::Record>, SessionError> {
        if self.is_closed() {
            return Err(SessionError::Closed);
        }
        match self.persistence {
            Persistence::Save => {
                let cwd = self.cwd.display().to_string();
                let raw = match agent {
                    AgentRef::Main => self.sessions.session_jsonl(&cwd, self.id.as_str()),
                    AgentRef::Sub(subagent) => self
                        .sessions
                        .subagent_dir(&cwd, self.id.as_str())
                        .join(format!("{}.jsonl", subagent.as_str())),
                };
                let Some(path) = crate::transcript_log::resolve_transcript_path(&raw) else {
                    return Ok(Vec::new());
                };
                match crate::transcript_log::read_records(&path) {
                    Ok(records) => Ok(records),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
                    Err(error) => Err(SessionError::Io(format!("{}: {error}", path.display()))),
                }
            }
            Persistence::Ephemeral => Ok(self.events.recorded(agent)),
        }
    }
}
