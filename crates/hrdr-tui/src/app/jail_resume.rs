//! Resuming a conversation that was held in jail: ask before running it outside
//! jail, defaulting to staying jailed.

use super::*;

/// The answer the interactive prompt asked for a jailed-session resume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum JailedResumeChoice {
    Cancel,
    StayJailed,
    AllowOutside,
}

impl App {
    /// Force this session's main agent into jail in place. Used when a jailed
    /// conversation is resumed without permission to run outside jail.
    pub(super) fn force_jail_agent(&mut self) -> Result<(), String> {
        let mut cfg = self.cfg.clone();
        cfg.apply_jail();
        // A forced jail outranks any launch sandbox flag, including across a
        // later config reload and `/resume` out-of-jail prompt.
        self.launch_overrides.sandbox_flag = None;
        cfg.cwd = self.dir_cwd.clone();
        let mut agent = match Agent::new(cfg.clone()) {
            Ok(agent) => agent,
            Err(error) => return Err(format!("could not build a jailed agent: {error:#}")),
        };
        agent.set_rebirth_hook(Some(self.rebirth_hook.clone()));
        session_name::register_tools(
            &mut agent,
            self.session_name.clone(),
            self.messaging.enabled_view(),
            self.messaging.remote_messaging(),
        );
        // They ran outside the jail, and `retire` stops them without a word.
        self.discard_user_commands("the session is now jailed");
        // Detach the old host and break the registry's event-tap cycle before
        // replacing the agent and registry.
        self.detach_main_session();
        self.registry.set_event_tap(None);
        // The registry goes with the agent it belongs to, so stop its work and
        // shut down its servers and hooks.
        self.agent.retire();
        // What its MCP connect already posted is about the servers just shut.
        self.agent_generation += 1;
        agent.set_after_turn_end(hrdr_tools::AfterTurnEnd::Woken);
        let registry = agent.registry();
        registry.set_cross_session_messaging(self.messaging.cross_session_context());
        registry.set_rebirth_hook(Some(self.rebirth_hook.clone()));
        let todos = agent.todos();
        let goal = agent.goal();
        let background_tasks = agent.background_tasks();
        let park_intent = agent.park_intent();
        let park_waitouts = agent.park_waitouts();
        let project_instructions = agent.project_instructions();
        let sandbox = agent.sandbox_policy();
        self.agent = hrdr_agent::AgentHandle::new(agent);
        self.registry = registry;
        // The session stays until the resume adopts its own: so do its runs.
        self.registry
            .set_subagent_runs(self.state().subagent_runs.clone());
        if let Some(handle) = self.main_wake_task.take() {
            handle.abort();
        }
        self.main_wake_task = super::startup::spawn_main_wake_forwarder(&self.registry, &self.tx);
        self.todos = todos;
        self.goal = goal;
        self.background_tasks = background_tasks;
        self.park_intent = park_intent;
        self.park_waitouts = park_waitouts;
        self.project_instructions = project_instructions;
        self.cfg = cfg;
        self.deferred_mcp_notices.clear();
        self.file_watch.set_sandbox_policy(sandbox);
        let dir_cwd = self.dir_cwd.clone();
        self.rediscover(&dir_cwd);
        self.publish_main_agent();
        self.sync_panes();
        self.attach_main_session();
        self.state_mut().jailed = true;
        Ok(())
    }

    /// Enforce the jailed-resume policy for `session`. Returns `true` when the
    /// caller may resume now, `false` when an interactive confirmation was
    /// armed in [`Self::pending_jailed_resume`] instead.
    pub(super) fn gate_jailed_resume(
        &mut self,
        session: &hrdr_app::SessionState,
        interactive: bool,
    ) -> Result<bool, String> {
        match hrdr_app::jailed_resume_action(
            session.jailed,
            self.session_jailed(),
            interactive,
            self.launch_overrides.explicit_outside_jail(),
        ) {
            hrdr_app::JailedResumeAction::Proceed => Ok(true),
            hrdr_app::JailedResumeAction::Ask => {
                self.system(hrdr_app::JAILED_RESUME_PROMPT.to_string());
                Ok(false)
            }
            hrdr_app::JailedResumeAction::StayJailed => {
                self.force_jail_agent()?;
                Ok(true)
            }
        }
    }

    /// Adopt a startup auto-resume session, gating a jailed conversation.
    pub(super) fn adopt_auto_resume(
        &mut self,
        id: String,
        session: hrdr_app::Session,
        lock: hrdr_app::SessionLock,
        backfill: Option<hrdr_app::BackfillSpec>,
    ) {
        match self.gate_jailed_resume(&session.state, true) {
            Ok(true) => self.finish_auto_resume(id, session, lock, backfill),
            Ok(false) => {
                self.pending_jailed_resume = Some(PendingJailedResume::Auto {
                    id,
                    session,
                    lock,
                    backfill,
                });
            }
            Err(error) => {
                self.system(format!("resume refused: {error}"));
                self.run_deferred_startup_work();
            }
        }
    }

    pub(super) fn finish_auto_resume(
        &mut self,
        id: String,
        session: hrdr_app::Session,
        lock: hrdr_app::SessionLock,
        backfill: Option<hrdr_app::BackfillSpec>,
    ) {
        self.active_lock = Some(lock);
        self.auto_resume_state(session.state, id.clone());
        if let Some(spec) = backfill
            && spec.end_offset > 0
        {
            self.spawn_transcript_backfill(id, spec);
        }
    }

    /// Route one key to an armed jailed-resume confirmation. Returns `true`
    /// when the key was consumed.
    pub(super) fn jailed_resume_key(&mut self, key: KeyEvent) -> bool {
        if self.pending_jailed_resume.is_none() {
            return false;
        }
        let is_ctrl_c =
            key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c');
        let choice = if is_ctrl_c || key.code == KeyCode::Esc {
            JailedResumeChoice::Cancel
        } else if (key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT)
            && matches!(key.code, KeyCode::Char('y') | KeyCode::Char('Y'))
        {
            JailedResumeChoice::AllowOutside
        } else if key.modifiers.is_empty() && key.code == KeyCode::Enter {
            JailedResumeChoice::StayJailed
        } else {
            return true;
        };
        let pending = self
            .pending_jailed_resume
            .take()
            .expect("checked pending_jailed_resume is some");
        self.resolve_pending_jailed_resume(pending, choice);
        true
    }

    fn resolve_pending_jailed_resume(
        &mut self,
        pending: PendingJailedResume,
        choice: JailedResumeChoice,
    ) {
        if !matches!(choice, JailedResumeChoice::Cancel)
            && let Some(message) = self.resume_refusal()
        {
            self.system(message);
            self.run_deferred_startup_work();
            return;
        }
        match choice {
            JailedResumeChoice::Cancel => {
                self.system("resume cancelled — the session stays as saved".to_string());
                self.run_deferred_startup_work();
            }
            JailedResumeChoice::StayJailed => match pending {
                PendingJailedResume::Fork { source_id, path } => {
                    self.stay_jailed_fork(source_id, &path);
                }
                pending => match self.force_jail_agent() {
                    Ok(()) => self.complete_pending_jailed_resume(pending),
                    Err(error) => {
                        self.system(format!("resume refused: {error}"));
                        self.run_deferred_startup_work();
                    }
                },
            },
            JailedResumeChoice::AllowOutside => self.complete_pending_jailed_resume(pending),
        }
    }

    /// Fork a busy jailed source and force the fork into jail. The fork is
    /// minted before the live agent is replaced, so a failed fork leaves the
    /// active session's agent, config and `jailed` state untouched.
    fn stay_jailed_fork(&mut self, source_id: String, path: &std::path::Path) {
        self.cancel_pending_auto_resume();
        match hrdr_app::Session::fork_in(
            &self.sessions,
            &self.current_cwd(),
            path,
            self.unix_style_paths(),
        ) {
            Ok((new_id, session, lock)) => match self.force_jail_agent() {
                Ok(()) => {
                    self.active_lock = Some(lock);
                    self.pending_fork = None;
                    self.apply_session(new_id.clone(), session);
                    self.system(format!(
                        "session {source_id} is open elsewhere — opened a copy as {new_id}"
                    ));
                }
                Err(error) => {
                    let cwd = self.current_cwd();
                    let _ = std::fs::remove_file(self.sessions.session_json(&cwd, &new_id));
                    let transcript = self.sessions.session_jsonl(&cwd, &new_id);
                    let _ = std::fs::remove_file(&transcript);
                    let _ = std::fs::remove_file(transcript.with_extension("jsonl.zst"));
                    drop(lock);
                    self.system(format!("resume refused: {error}"));
                    self.run_deferred_startup_work();
                }
            },
            Err(e) => {
                self.system(format!("couldn't fork session {source_id}: {e:#}"));
                self.run_deferred_startup_work();
            }
        }
    }

    fn complete_pending_jailed_resume(&mut self, pending: PendingJailedResume) {
        match pending {
            PendingJailedResume::Auto {
                id,
                session,
                lock,
                backfill,
            } => self.finish_auto_resume(id, session, lock, backfill),
            PendingJailedResume::Locked { id, session, lock } => {
                self.active_lock = Some(lock);
                self.pending_fork = None;
                self.apply_session(id, session);
            }
            PendingJailedResume::Fork { source_id, path } => {
                self.fork_session_ungated(source_id, &path);
            }
        }
        self.run_deferred_startup_work();
    }
}
