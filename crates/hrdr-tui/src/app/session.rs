//! Session persistence and restore.
//!
//! The app's [`hrdr_app::SessionState`] *is* the session file's payload, so
//! saving is "refresh the mirrors, serialize" and resuming is "assign". There is
//! no conversion layer, and nothing to keep in sync by hand.

use super::*;

impl super::App {
    fn record_session_save(
        &mut self,
        result: anyhow::Result<Option<hrdr_app::SaveOutcome>>,
    ) -> Option<hrdr_app::SaveOutcome> {
        match result {
            Ok(outcome) => {
                self.session_save_error = None;
                outcome
            }
            Err(error) => {
                let error = error.to_string();
                self.note_save_error(error);
                None
            }
        }
    }

    /// Surface a session-save failure once per distinct error: warn via the
    /// toast stack and remember the error so a retry failing the same way
    /// stays silent (the warning is already on screen).
    fn note_save_error(&mut self, error: String) {
        if self.session_save_error.as_deref() != Some(&error) {
            self.toasts.warn(format!(
                "session autosave failed — conversation is not safely stored: {error}"
            ));
            self.session_save_error = Some(error);
        }
    }

    /// The agent's TODO list, copied under its lock for a session write. Two
    /// save paths (mid-turn persist and the turn-end autosave) need the same
    /// snapshot; a poisoned lock degrades to empty rather than erroring a save.
    fn todos_snapshot(&self) -> Vec<hrdr_agent::Todo> {
        self.todos.lock().map(|t| t.clone()).unwrap_or_default()
    }

    /// The agent's goal, copied under its lock for a session write — the goal
    /// persists so a resume keeps the standing intention the turn-end nudge
    /// reads back.
    fn goal_snapshot(&self) -> Option<hrdr_agent::Goal> {
        // Recover the data from a poisoned lock, as every other goal reader does:
        // writing no goal would delete the row the panel still shows.
        self.goal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Whether the main agent's turn is actively in flight right now.
    fn turn_in_progress(&self) -> bool {
        self.turn_handle.is_some() || self.running()
    }

    /// Snapshot of currently running (`!done && !cancelled`) background tasks
    /// for session persistence, so a resume after a restart can report which
    /// background work died with the old process. A repeating watch that ended
    /// stays in it until its last report is read, since nothing else says so.
    fn active_background_tasks_snapshot(&self) -> Vec<hrdr_agent::PersistedBackgroundTask> {
        self.background_tasks
            .lock()
            .map(|tasks| {
                tasks
                    .iter()
                    .filter(|t| {
                        (!t.done && !t.cancelled)
                            || (t.repeat.is_some() && hrdr_tools::report_is_owed(t))
                    })
                    .map(hrdr_agent::PersistedBackgroundTask::from_task)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The delegated sub-agent runs this session should record: the registry's
    /// list, which holds the runs the adopted session carried (set as it is
    /// adopted) with those this process spawned laid over them. A run it has
    /// dropped since the last save goes from the session too.
    fn subagent_runs_snapshot(&self) -> Vec<hrdr_agent::PersistedSubagentRun> {
        self.registry.subagent_runs()
    }

    /// The queued questions nobody has answered yet, as the session file saves
    /// them: what [`hrdr_agent::PendingAsk::persisted`] keeps — a queued question
    /// to the main agent, never a blocking ask whose tool call dies with this
    /// process. A resume puts them back in the queue.
    fn pending_asks_snapshot(&self) -> Vec<hrdr_agent::PersistedAsk> {
        self.pending_asks
            .lock()
            .map(|queue| {
                queue
                    .iter()
                    .filter_map(hrdr_agent::PendingAsk::persisted)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Mark the session as having a turn in progress and enqueue a save when
    /// the session already has an id, so even a restart mid-stream (before any
    /// tool round completes) leaves `turn_in_progress: true` on disk.
    pub(super) fn mark_turn_in_progress(&mut self) {
        let active_background_tasks = self.active_background_tasks_snapshot();
        let subagent_runs = self.subagent_runs_snapshot();
        let pending_asks = self.pending_asks_snapshot();
        let last_id = self.registry.ids().last();
        let jailed = self.session_jailed();
        let read_only = self.cfg.is_read_only();
        let state = self.state_mut();
        let changed = !state.turn_in_progress
            || state.active_background_tasks != active_background_tasks
            || state.subagent_runs != subagent_runs
            || state.pending_asks != pending_asks
            || state.last_id != last_id
            || (jailed && !state.jailed)
            || state.read_only != read_only;
        state.turn_in_progress = true;
        state.clean_shutdown = false;
        state.jailed |= jailed;
        state.read_only = read_only;
        state.active_background_tasks = active_background_tasks;
        state.subagent_runs = subagent_runs;
        state.pending_asks = pending_asks;
        state.last_id = last_id;
        if changed && self.state().id.is_some() {
            self.enqueue_save();
        }
    }

    /// Ensure `turn_in_progress` is cleared on `state` and persisted when a
    /// preceding `autosave()` skipped because the agent lock was still busy
    /// (e.g. an aborted turn whose task has not dropped the mutex yet).
    pub(super) fn clear_turn_in_progress(&mut self) {
        let active_background_tasks = self.active_background_tasks_snapshot();
        let subagent_runs = self.subagent_runs_snapshot();
        let pending_asks = self.pending_asks_snapshot();
        let last_id = self.registry.ids().last();
        let jailed = self.session_jailed();
        let read_only = self.cfg.is_read_only();
        let state = self.state_mut();
        let changed = state.turn_in_progress
            || state.active_background_tasks != active_background_tasks
            || state.subagent_runs != subagent_runs
            || state.pending_asks != pending_asks
            || state.last_id != last_id
            || (jailed && !state.jailed)
            || state.read_only != read_only;
        state.turn_in_progress = false;
        state.clean_shutdown = false;
        state.jailed |= jailed;
        state.read_only = read_only;
        state.active_background_tasks = active_background_tasks;
        state.subagent_runs = subagent_runs;
        state.pending_asks = pending_asks;
        state.last_id = last_id;
        if changed && self.state().id.is_some() {
            self.enqueue_save();
        }
    }

    /// The cwd this session's files are filed under: its stored
    /// `SessionState.cwd` when set (an adopted or resumed session's own
    /// folder), else the live agent's — which a pending handover may not have
    /// moved yet.
    pub(super) fn session_file_cwd(&self) -> String {
        let stored = &self.state().cwd;
        if stored.trim().is_empty() {
            self.current_cwd()
        } else {
            stored.clone()
        }
    }

    /// Point the shared sub-agent transcript cell at the current session's dir,
    /// and attach the MAIN agent's own durable transcript writer at its sibling
    /// `<id>.jsonl`. Called after the session id is assigned; anything spawned or
    /// emitted before this (a brand-new session's first turn) is simply not
    /// persisted — matching the documented pre-first-save behavior.
    ///
    /// Attaching is idempotent (a no-op once the writer is open), so calling this
    /// on every save is cheap; a session *switch* detaches first
    /// (`detach_transcript`, in `clear_all` and `adopt_state`) so the writer then
    /// re-opens against the new session's file.
    pub(super) fn refresh_subagent_dir(&self) {
        if let Some(id) = &self.state().id {
            let cwd = self.session_file_cwd();
            let dir = self.sessions.child_transcript_dir(&cwd, id);
            if let Ok(mut cell) = self.subagent_dir.lock() {
                *cell = Some(dir);
            }
            let jsonl = self.sessions.session_jsonl(&cwd, id);
            self.registry
                .attach_transcript(hrdr_agent::MAIN_KEY, &jsonl);
            // Hand the conversation's id to the main agent so its requests to
            // the OpenCode gateway carry it as `x-opencode-session` — the
            // gateway requires the header and groups a conversation by it for
            // session affinity and caching.
            self.reassert_session_id();
        }
    }

    /// Restore the delegated runs a resumed session carried: rebuild each run
    /// into a live, retained, steerable sub-agent when its recorded scope can be
    /// verified verbatim, and fail closed to a **view-only** row with the exact
    /// reason otherwise ([`hrdr_agent::RestoredRun`]).
    ///
    /// Runs after the adopted session's run list and sub-agent dir are in place: a
    /// row names a transcript in *this* session's sub-agent dir, and one registered
    /// before the swap would point at the session just left.
    ///
    /// A row survives whatever becomes of its transcript. A run whose saved state is
    /// missing (never written, purged by retention) or unreadable opens onto a line
    /// saying so; dropping the row instead would read as "this run never happened",
    /// which is a different story — and a false one, since its pointer is right
    /// there in the session file.
    ///
    /// Idempotent: it clears the previous view-only rows first and the registry
    /// refuses a pointer for a run it still has live, so adopting the same session
    /// twice shows the same rows rather than two of each.
    pub(super) fn restore_subagent_rows(&self) {
        let runs: Vec<_> = self
            .state()
            .subagent_runs
            .iter()
            .filter(|run| !run.released)
            .cloned()
            .collect();
        // The view-only rows and any live rebuilt restored runs from the
        // session just left are not this one's.
        self.registry.clear_restored();
        // Needs no agent lock, so a busy agent does not keep them.
        self.agent.prune_stale_restored_runs(&runs);
        if runs.is_empty() {
            return;
        }
        let unix_style_paths = self.unix_style_paths();
        // The adopted session's stored cwd, which its file is filed under — not
        // the live agent's, which a pending handover may not have moved yet.
        let session_dir = self.sessions.cwd_dir(&self.session_file_cwd());
        let current_subagent_dir = self.subagent_dir.lock().ok().and_then(|g| g.clone());
        for run in runs {
            match run.load(&session_dir, unix_style_paths) {
                Ok(Some(mut saved)) => {
                    // Only the newest entries are ever shown; cap the saved
                    // history once so the registry's restored copy stays bounded.
                    if let Some(range) = hrdr_agent::scrollback_eviction(
                        &saved.state.transcript,
                        self.panes.scrollback(),
                    ) {
                        saved.state.transcript.drain(range);
                    }
                    let rebuild_error = match self.agent.try_lock() {
                        Some(parent) => match parent.restore_subagent_run(
                            &self.cfg,
                            &run,
                            &saved,
                            current_subagent_dir
                                .as_ref()
                                .map(hrdr_agent::ChildTranscriptDir::dir),
                            &session_dir,
                        ) {
                            Ok(_) => continue,
                            Err(reason) => Some(reason),
                        },
                        None => Some("main agent is busy during restore".to_string()),
                    };
                    self.registry.register_restored_run_with_reason(
                        run,
                        saved.state.transcript,
                        saved.state.usage,
                        rebuild_error,
                        &session_dir,
                    );
                }
                // Gone and unreadable open the same way; the reason is kept because
                // a purged file and a corrupt one are different problems.
                Ok(None) => {
                    self.registry.register_restored_run_with_reason(
                        run,
                        vec![hrdr_agent::Entry::system(
                            "transcript gone — this run's saved state is no longer on disk, so its \
                             history cannot be shown",
                        )],
                        hrdr_agent::AgentUsage::default(),
                        Some("saved state is no longer on disk".to_string()),
                        &session_dir,
                    );
                }
                Err(e) => {
                    let reason = format!("saved state could not be read: {e:#}");
                    self.registry.register_restored_run_with_reason(
                        run,
                        vec![hrdr_agent::Entry::system(format!(
                            "transcript gone — this run's {reason}"
                        ))],
                        hrdr_agent::AgentUsage::default(),
                        Some(reason),
                        &session_dir,
                    );
                }
            }
        }
    }

    /// Reassert the durable session id on the main agent.
    ///
    /// This deliberately only updates the live agent: it neither persists state
    /// nor attaches transcripts. It goes through the handle's pending handover,
    /// so a busy lock never drops it: whoever takes the agent next applies it
    /// before using the agent.
    pub(super) fn reassert_session_id(&self) {
        if let Some(id) = self.state().id.clone() {
            self.agent.patch_session_id(id);
        }
    }

    /// On startup, resume the most recent saved session for the current
    /// directory (if any). No match → leave the fresh session as-is.
    pub(super) fn auto_resume_latest(&mut self) {
        let cwd = self.current_cwd();
        // Shared lookup, taking the session's open-lock (skips empty/system-only).
        //
        // Anything other than a resumable, ownable session — nothing saved here
        // yet, a corrupt newest file, OR (the `Err`) a session already open in
        // another hrdr window — falls through to a fresh start. Auto-resume never
        // hard-errors on a busy candidate: a jarring startup error is the wrong
        // UX; only an explicit `/resume` refuses.
        if let Ok(Some((id, session, lock))) =
            hrdr_app::open_latest_session_for_cwd_in(&self.sessions, &cwd, self.unix_style_paths())
        {
            self.adopt_auto_resume(id, session, lock, None);
        }
    }

    /// Launch the deferred startup `auto_resume` lookup on a background
    /// blocking task, delivering the result via [`TurnMsg::AutoResumeLoaded`].
    ///
    /// No-op when `pending_auto_resume` is false (either `auto_resume` is
    /// disabled, startup ran synchronously, or it was already spawned or
    /// cancelled). Outside a Tokio runtime, falls back to the synchronous
    /// [`Self::auto_resume_latest`].
    pub(crate) fn spawn_auto_resume(&mut self) {
        if !self.pending_auto_resume {
            return;
        }
        self.pending_auto_resume = false;
        self.auto_resume_generation = self.auto_resume_generation.wrapping_add(1);
        self.auto_resume_in_flight = true;
        let generation = self.auto_resume_generation;
        let cwd = self.current_cwd();
        let unix_style_paths = self.unix_style_paths();
        let sessions = self.sessions.clone();
        let tx = self.tx.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let found = tokio::task::spawn_blocking(move || {
                    hrdr_app::open_latest_session_for_cwd_tail_first_in(
                        &sessions,
                        &cwd,
                        unix_style_paths,
                        hrdr_app::DEFAULT_TAIL_RESUME_TURNS,
                    )
                    .ok()
                    .flatten()
                })
                .await
                .ok()
                .flatten();
                let _ = tx
                    .send(TurnMsg::AutoResumeLoaded {
                        generation,
                        loaded: found.map(Box::new),
                    })
                    .await;
            });
        } else {
            self.auto_resume_in_flight = false;
            self.auto_resume_latest();
        }
    }

    /// Spawn a background task to decode the skipped older prefix of a
    /// tail-first resumed transcript and deliver it via
    /// [`TurnMsg::TranscriptBackfill`].
    pub(super) fn spawn_transcript_backfill(
        &mut self,
        session_id: String,
        spec: hrdr_app::BackfillSpec,
    ) {
        self.transcript_backfill_generation = self.transcript_backfill_generation.wrapping_add(1);
        let generation = self.transcript_backfill_generation;
        let tx = self.tx.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let older_entries = tokio::task::spawn_blocking(move || {
                    hrdr_app::read_transcript_prefix(&spec.path, spec.end_offset)
                        .unwrap_or_default()
                })
                .await
                .unwrap_or_default();
                if !older_entries.is_empty() {
                    let _ = tx
                        .send(TurnMsg::TranscriptBackfill {
                            generation,
                            session_id,
                            older_entries,
                        })
                        .await;
                }
            });
        }
    }

    /// Cancel any pending or in-flight startup `auto_resume` so a late
    /// [`TurnMsg::AutoResumeLoaded`] cannot clobber user input, `/new`,
    /// an explicit `/resume`/fork, or a `/cwd` change.
    pub(crate) fn cancel_pending_auto_resume(&mut self) {
        self.pending_auto_resume = false;
        self.auto_resume_in_flight = false;
        self.auto_resume_generation = self.auto_resume_generation.wrapping_add(1);
    }

    /// Open `path`'s session under its open-lock and swap it in as the active
    /// session — the shared body of an **explicit** resume (the `/resume` picker
    /// and the `/resume <arg>` text path). `id` is the file id, shown in messages.
    ///
    /// Ordering is acquire-new-before-release-old: [`hrdr_app::Session::open_path`]
    /// takes the new lock first, so a session held open elsewhere (`Busy`) leaves
    /// the current session and its lock untouched. On success the old lock is
    /// dropped as the new one is stored.
    pub(super) fn resume_locked_path(&mut self, id: String, path: &std::path::Path) {
        let _ = self.resume_locked_path_origin(id, path, false);
    }

    /// Resume with explicit origin. Hub-originated resumes report refusals as
    /// `Err` (for the command ack) and never arm the local fork picker.
    pub(super) fn resume_locked_path_origin(
        &mut self,
        id: String,
        path: &std::path::Path,
        from_hub: bool,
    ) -> Result<(), String> {
        // Refuse before cancelling the pending auto-resume or taking a lock: a
        // refused resume leaves the current session and startup state alone.
        if let Some(message) = self.resume_refusal() {
            if from_hub {
                self.run_deferred_startup_work();
                return Err(message);
            }
            self.system(message);
            self.run_deferred_startup_work();
            return Ok(());
        }
        self.cancel_pending_auto_resume();
        match hrdr_app::Session::open_path_in(&self.sessions, path, self.unix_style_paths()) {
            Ok((session, lock)) => {
                match self.gate_jailed_resume(&session.state, !from_hub) {
                    Ok(true) => {
                        self.active_lock = Some(lock); // releases the previous session's lock
                        self.pending_fork = None; // a normal resume clears any stale offer
                        self.apply_session(id, session);
                        Ok(())
                    }
                    Ok(false) => {
                        self.pending_jailed_resume =
                            Some(PendingJailedResume::Locked { id, session, lock });
                        Ok(())
                    }
                    Err(error) => {
                        let message = format!("can't resume session {id}: {error}");
                        if from_hub {
                            self.run_deferred_startup_work();
                            return Err(message);
                        }
                        self.system(message);
                        self.run_deferred_startup_work();
                        Ok(())
                    }
                }
            }
            // Our own save of a session that `/new` has just left
            // ([`Self::keep_saves_of_left_session`]).
            Err(hrdr_app::OpenError::Busy { pid, .. })
                if pid == std::process::id()
                    && self.state().id.as_deref() != Some(id.as_str())
                    && (self.saving_id.as_ref() == Some(&id)
                        || self.left_saves.iter().any(|left| left.id == id)) =>
            {
                let message = format!("session {id} is still being saved — try again in a moment");
                if from_hub {
                    self.run_deferred_startup_work();
                    return Err(message);
                }
                self.system(message);
                self.run_deferred_startup_work();
                Ok(())
            }
            Err(hrdr_app::OpenError::Busy { pid, .. }) => {
                let message = format!(
                    "session {id} is open in another hrdr window (pid {pid}) — \
                     press f to open a copy, or Esc to cancel"
                );
                if from_hub {
                    self.run_deferred_startup_work();
                    return Err(message);
                }
                // Can't take the session (a live instance owns it) — but the user
                // can open a forked copy instead. Arm the offer for the next key.
                self.pending_fork = Some((id.clone(), path.to_path_buf()));
                self.system(message);
                self.run_deferred_startup_work();
                Ok(())
            }
            Err(hrdr_app::OpenError::Load(e)) => {
                let message = format!("can't load session {id}: {e}");
                if from_hub {
                    self.run_deferred_startup_work();
                    return Err(message);
                }
                self.system(message);
                self.run_deferred_startup_work();
                Ok(())
            }
        }
    }

    /// Open a forked copy of the session at `path` (the busy-`/resume` escape
    /// hatch): copy the source's current snapshot into a fresh, independently
    /// locked session and swap it in exactly like a successful resume — set
    /// [`Self::active_lock`] to the fork's guard (dropping the old one) and
    /// [`Self::apply_session`]. `source_id` names the busy original in messages.
    ///
    /// Gated on no running turn, matching [`Self::resume_locked_path`]: a running
    /// turn holds the agent lock and `apply_session` would reject the swap, so
    /// refuse up front rather than mint a fork we can't use.
    pub(super) fn fork_session(&mut self, source_id: String, path: &std::path::Path) {
        if let Some(message) = self.resume_refusal() {
            self.system(message);
            self.run_deferred_startup_work();
            return;
        }
        let source_jailed = match hrdr_app::Session::load_path(path, self.unix_style_paths()) {
            Ok(session) => session.state.jailed,
            Err(e) => {
                self.system(format!(
                    "couldn't fork session {source_id}: reading {}: {e:#}",
                    hrdr_tools::display_path(path, self.unix_style_paths())
                ));
                self.run_deferred_startup_work();
                return;
            }
        };
        match hrdr_app::jailed_resume_action(
            source_jailed,
            self.session_jailed(),
            true,
            self.launch_overrides.explicit_outside_jail(),
        ) {
            hrdr_app::JailedResumeAction::Proceed => self.fork_session_ungated(source_id, path),
            hrdr_app::JailedResumeAction::Ask => {
                self.system(hrdr_app::JAILED_RESUME_PROMPT.to_string());
                self.pending_jailed_resume = Some(PendingJailedResume::Fork {
                    source_id,
                    path: path.to_path_buf(),
                });
            }
            hrdr_app::JailedResumeAction::StayJailed => {
                // `jailed_resume_action` with `interactive = true` yields only
                // `Proceed` or `Ask`; staying jailed is the prompt's answer.
                unreachable!("an interactive jailed-resume check never stays jailed without asking")
            }
        }
    }

    /// [`Self::fork_session`] after the jailed-resume decision has allowed it.
    pub(super) fn fork_session_ungated(&mut self, source_id: String, path: &std::path::Path) {
        if let Some(message) = self.resume_refusal() {
            self.system(message);
            self.run_deferred_startup_work();
            return;
        }
        self.cancel_pending_auto_resume();
        match hrdr_app::Session::fork_in(
            &self.sessions,
            &self.current_cwd(),
            path,
            self.unix_style_paths(),
        ) {
            Ok((new_id, session, lock)) => {
                self.active_lock = Some(lock); // releases the previous session's lock
                self.apply_session(new_id.clone(), session);
                self.system(format!(
                    "session {source_id} is open elsewhere — opened a copy as {new_id}"
                ));
            }
            Err(e) => {
                self.system(format!("couldn't fork session {source_id}: {e:#}"));
            }
        }
        self.run_deferred_startup_work();
    }

    /// The state-swap half of [`Self::auto_resume_latest`], split out so it can
    /// be driven without a session file on disk.
    pub(super) fn auto_resume_state(&mut self, state: hrdr_app::SessionState, id: String) {
        let name = state.name.clone();
        let messages = state.messages.len();
        self.adopt_state_inner(state, Some(id), self.explicit_model, None);
        self.sync_hub_registration();
        self.system(format!(
            "resumed most recent session '{name}' ({messages} messages) — /new to start fresh"
        ));
    }

    /// Mid-turn durability: the agent just committed its history, said so
    /// ([`hrdr_agent::AgentEvent::History`]) and left a snapshot of it in its
    /// [`hrdr_agent::HistorySlot`]. The turn task holds the agent lock, so
    /// [`Self::autosave`]'s try_lock read would skip — adopt the snapshot taken
    /// from the slot and persist that instead. With this, a crash mid-turn
    /// loses at most the round in flight.
    ///
    /// The state mutation stays on the UI thread; the serialize + atomic write
    /// move to a spawned task once the session has an id (the mint — id +
    /// open-lock — is synchronous and only ever runs here on the UI thread).
    pub(super) fn persist_mid_turn(&mut self, messages: &[hrdr_agent::Message]) {
        let todos = self.todos_snapshot();
        let goal = self.goal_snapshot();
        let turn_in_progress = self.turn_in_progress();
        let active_background_tasks = self.active_background_tasks_snapshot();
        let subagent_runs = self.subagent_runs_snapshot();
        let pending_asks = self.pending_asks_snapshot();
        let last_id = self.registry.ids().last();
        let jailed = self.session_jailed();
        let read_only = self.cfg.is_read_only();
        // `state.cwd` is only synced by the turn-end autosave; on the very
        // first turn it is still empty, which would file the session under the
        // wrong cwd slug.
        let cwd = self.current_cwd();
        let state = self.state_mut();
        let in_flight_changed = state.turn_in_progress != turn_in_progress
            || state.active_background_tasks != active_background_tasks
            || state.subagent_runs != subagent_runs
            || state.pending_asks != pending_asks
            || state.last_id != last_id
            || (jailed && !state.jailed);
        let read_only_changed = state.read_only != read_only;
        // A round only appends to the history: copy just what it added. A
        // history it rewrote (a compaction) is copied whole.
        let held = state.messages.len();
        if held <= messages.len()
            && hrdr_agent::journal_anchor(&messages[..held])
                == hrdr_agent::journal_anchor(&state.messages)
        {
            state.messages.extend_from_slice(&messages[held..]);
        } else {
            state.messages = messages.to_vec();
        }
        state.todos = todos;
        state.goal = goal;
        state.cwd = cwd;
        state.jailed |= jailed;
        state.read_only = read_only;
        state.turn_in_progress = turn_in_progress;
        state.clean_shutdown = false;
        state.active_background_tasks = active_background_tasks;
        state.subagent_runs = subagent_runs;
        state.pending_asks = pending_asks;
        state.last_id = last_id;
        if self.state().id.is_some() {
            // The id (and its open-lock) was minted synchronously — at turn
            // start by `reserve_session_id`, or by the first sync save below.
            // Only the write goes off-thread, and it is a round-journal append
            // when the history only grew and the in-flight metadata is unchanged
            // (a change to `turn_in_progress`, `active_background_tasks` or
            // `read_only` forces a full `.json` write so a crash/restart sees
            // the updated state).
            self.enqueue_save_as(in_flight_changed || read_only_changed);
            return;
        }
        // No id yet (near-unreachable — `reserve_session_id` runs at turn
        // start): mint + write synchronously, exactly as before.
        let saved =
            hrdr_app::save_session_in(&self.sessions, self.state(), self.unix_style_paths());
        if let Some(mut o) = self.record_session_save(saved) {
            // On the first save this session's id is minted and its open-lock is
            // taken — hold it. `None` on every later save, so this never clobbers.
            if let Some(lock) = o.open_lock.take() {
                self.active_lock = Some(lock);
            }
            if o.first_save {
                self.system(hrdr_app::session_saved_notice(&o.id));
            }
            self.state_mut().id = Some(o.id);
            self.refresh_subagent_dir();
            self.note_full_save();
            self.sync_hub_registration();
        }
    }

    /// A synchronous full save just wrote the current state: the next round's
    /// journal starts on top of it.
    fn note_full_save(&mut self) {
        if let Some(id) = self.state().id.clone() {
            self.round_cursor = Some(RoundCursor::after_full_save(&id, &self.state().messages));
        }
    }

    /// Claim this session's id — and with it the sub-agent transcript dir —
    /// *before* the turn runs, when it does not have one yet.
    ///
    /// The id is otherwise assigned only when the agent emits its first `History`
    /// event, and that lands **after** the round's tool batch has already
    /// executed. So on a brand-new session the first delegated `task` spawned
    /// while the transcript dir cell was still empty and its transcript was
    /// silently dropped — precisely the crash the transcript exists to survive.
    ///
    /// The id must be *reserved*, not merely computed: [`unique_session_id`]
    /// establishes uniqueness by looking for an existing file, so a second hrdr
    /// started in the same cwd would mint the same id until one of them writes.
    /// Saving here also means a crash during the very first turn no longer loses
    /// the user's message.
    ///
    /// `sent` is the prepared outgoing message — the same text the agent is about
    /// to push — so the mirror we save matches the history the agent will build.
    ///
    /// [`unique_session_id`]: hrdr_app::unique_session_id
    pub(crate) fn reserve_session_id(&mut self, sent: &str) {
        self.reserve_session_id_with_turn(sent, false);
    }

    pub(super) fn reserve_session_id_with_turn(&mut self, sent: &str, starting_turn: bool) {
        if self.state().id.is_some() {
            return;
        }
        // An *empty* turn carries no message of its own: it exists to hand the agent
        // something already in its history, such as a finished background task.
        // Seeding the mirror with an empty user message would create a session
        // whose first turn is blank, named after nothing (`session.json`). The
        // turn still runs; its autosave names the session from the agent's real
        // history once the note is in it.
        if sent.trim().is_empty() {
            return;
        }
        // `state.cwd` is only synced by the turn-end autosave; on the very first
        // turn it is still empty, which would mint the id — and file the first
        // save — under the wrong cwd slug. Set it from the agent before minting.
        let cwd = self.current_cwd();
        let turn_in_progress = starting_turn || self.turn_in_progress();
        let active_background_tasks = self.active_background_tasks_snapshot();
        let subagent_runs = self.subagent_runs_snapshot();
        let pending_asks = self.pending_asks_snapshot();
        let last_id = self.registry.ids().last();
        let jailed = self.session_jailed();
        let read_only = self.cfg.is_read_only();
        let state = self.state_mut();
        state.cwd = cwd;
        state.jailed |= jailed;
        state.read_only = read_only;
        state.turn_in_progress = turn_in_progress;
        state.clean_shutdown = false;
        state.active_background_tasks = active_background_tasks;
        state.subagent_runs = subagent_runs;
        state.pending_asks = pending_asks;
        state.last_id = last_id;
        // `save_session` skips a conversation with no user message, and the agent
        // does not push this one until the turn starts — so seed the mirror. The
        // next autosave replaces it with the agent's own history.
        state.messages.push(hrdr_agent::Message::user(sent));
        // Mint the id + open-lock synchronously — cheap — but defer the serialize
        // and the two-fsync atomic write to the off-thread save task
        // (`enqueue_save` below). Running the full `save_session` here put the
        // whole write on the UI thread, freezing the first Enter for the duration
        // of the disk I/O. The id must still be claimed now, not merely computed:
        // [`unique_session_id`] establishes uniqueness by looking for an existing
        // file, so a second hrdr started in the same cwd would mint the same id
        // until one of them writes — and the id is what names the sub-agent
        // transcript dir the turn is about to use.
        //
        // [`unique_session_id`]: hrdr_app::unique_session_id
        match hrdr_app::mint_session_in(&self.sessions, self.state()) {
            Ok(Some(mut o)) => {
                // Hold the freshly-minted session's open-lock (see `autosave`).
                if let Some(lock) = o.open_lock.take() {
                    self.active_lock = Some(lock);
                }
                // Stay silent here: the notice belongs *after* the turn, not ahead of
                // the reply. Hand it to the first autosave, which would otherwise see
                // an id already set and conclude this was not a first save.
                self.session_notice_pending = o.first_save;
                self.state_mut().id = Some(o.id);
                self.refresh_subagent_dir();
                // The reservation must live until the first write lands; the save
                // task takes it (see `enqueue_save`).
                self.pending_reservation = o.reservation;
            }
            Ok(None) => {
                // Not saveable — near-unreachable: we just pushed a user message.
            }
            Err(error) => {
                // Mint failed (a filesystem error): surface it exactly like the
                // sync path did and leave the id unset — the first autosave
                // retries the mint + write.
                let error = format!("{error:#}");
                self.note_save_error(error);
            }
        }
        // The write itself goes off-thread; without a minted id there is nothing
        // to write yet and the next autosave retries.
        if self.state().id.is_some() {
            self.enqueue_save();
        }
    }

    /// Persist the conversation. Sessions auto-save continuously: any non-empty
    /// conversation is written to disk, with a stable file id assigned (from the
    /// name) on first save. Called after every completed turn, `/rename`, a
    /// cancelled turn, and right before the app quits — so the visible user
    /// message + any partial reply from a turn that never finished isn't lost.
    pub(crate) fn autosave(&mut self) {
        let _ = self.autosave_checked();
        // The save can mint the session id/name or apply a pending rename;
        // publish the resulting registration snapshot to the hub.
        self.sync_hub_registration();
    }

    /// Persist the conversation, returning an error if the synchronous
    /// first-save mint/write path fails. Off-thread writes enqueue a save task
    /// whose outcome is observed through [`Self::on_save_done`] or
    /// [`Self::await_saves`].
    fn autosave_checked(&mut self) -> Result<(), String> {
        // A running turn holds the agent lock; skip this save rather than block
        // the UI thread (the next one will catch up).
        let Some((msgs, cwd, acp_session)) = self.agent.try_lock().map(|a| {
            (
                a.messages_owned(),
                a.cwd().display().to_string(),
                a.acp_session_binding(),
            )
        }) else {
            return Ok(());
        };
        if self.sync_and_enqueue_turn_save(msgs, cwd, acp_session) {
            return Ok(());
        }
        // No id yet: mint + write synchronously, unchanged.
        let jailed = self.session_jailed();
        self.state_mut().jailed |= jailed;
        let saved =
            hrdr_app::save_session_in(&self.sessions, self.state(), self.unix_style_paths());
        let err = saved.as_ref().err().map(ToString::to_string);
        if let Some(mut o) = self.record_session_save(saved) {
            // Hold the freshly-minted session's open-lock, if this was the mint.
            if let Some(lock) = o.open_lock.take() {
                self.active_lock = Some(lock);
            }
            // Notify once, when the session is first created — including when
            // `reserve_session_id` created it at turn start and deferred the
            // notice to here (it sees `first_save` as false by then).
            if o.first_save || std::mem::take(&mut self.session_notice_pending) {
                self.system(hrdr_app::session_saved_notice(&o.id));
            }
            self.state_mut().id = Some(o.id);
            self.refresh_subagent_dir();
            self.note_full_save();
        }
        match err {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// Sync the turn's agent-owned state into `state` and enqueue the full save
    /// that persists it, handing over the "session saved" notice the mint
    /// deferred.
    ///
    /// Returns whether a save was enqueued. Without a session id there is
    /// nothing to write yet: the caller's synchronous mint path handles it, and
    /// the notice stays pending for that path.
    pub(super) fn sync_and_enqueue_turn_save(
        &mut self,
        messages: Vec<hrdr_agent::Message>,
        cwd: String,
        acp_session: Option<hrdr_agent::PersistedAcpSession>,
    ) -> bool {
        // Apply a rename the model asked for before the snapshot is taken, so
        // the save that follows persists the new name. A name the user set is
        // never replaced, even if the tool was somehow reached.
        let pending = {
            let mut cell = self
                .session_name
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let pending = cell.pending.take();
            cell.named_by_user = self.state().named_by_user;
            pending
        };
        if let Some(name) = pending.filter(|_| !self.state().named_by_user) {
            self.state_mut().name = name;
        }
        let todos = self.todos_snapshot();
        let goal = self.goal_snapshot();
        let turn_in_progress = self.turn_in_progress();
        let active_background_tasks = self.active_background_tasks_snapshot();
        let subagent_runs = self.subagent_runs_snapshot();
        let pending_asks = self.pending_asks_snapshot();
        let last_id = self.registry.ids().last();
        let naming = self.cfg.session_naming;
        let jailed = self.session_jailed();
        let read_only = self.cfg.is_read_only();
        let state = self.state_mut();
        state.sync_from(messages, todos, goal, cwd, naming, acp_session);
        state.jailed |= jailed;
        state.read_only = read_only;
        state.turn_in_progress = turn_in_progress;
        state.clean_shutdown = false;
        state.active_background_tasks = active_background_tasks;
        state.subagent_runs = subagent_runs;
        state.pending_asks = pending_asks;
        state.last_id = last_id;
        if self.state().id.is_none() {
            return false;
        }
        // The mint happened synchronously (at turn start, or on the very first
        // save); only the write goes off-thread. Hand the notice the mint
        // deferred over at the same point as always — here, turn end — so it
        // lands once the first save of the session succeeds.
        if std::mem::take(&mut self.session_notice_pending) {
            let notice =
                hrdr_app::session_saved_notice(self.state().id.as_deref().unwrap_or_default());
            self.system(notice);
        }
        self.enqueue_save();
        true
    }

    /// Queue a save of the current session state. Called only once the session
    /// has an id — the mint stays synchronous, only the write is off-thread.
    ///
    /// The snapshot is captured HERE on the UI thread, so a `/rename` or
    /// `/clear` after this point cannot corrupt an in-flight write; the next
    /// enqueue supersedes it (latest-wins: at most one save task runs, and a
    /// newer snapshot is always what it writes next).
    pub(super) fn enqueue_save(&mut self) {
        self.enqueue_save_as(true);
    }

    /// [`Self::enqueue_save`], saying whether the save must rewrite the whole
    /// `.json` (`full`) or may append the round to the journal. Coalesced saves
    /// keep the strongest request: one full save among them makes the next
    /// write full.
    fn enqueue_save_as(&mut self, full: bool) {
        // `read_only` is derived from the active config/sandbox: keep the
        // persisted flag current, and force a full `.json` rewrite when it
        // changed so a round-journal append cannot leave the old flag on disk.
        let read_only = self.cfg.is_read_only();
        let read_only_changed = self.state().read_only != read_only;
        self.state_mut().read_only = read_only;
        let full = full || read_only_changed;
        if self.save_in_flight {
            self.pending_save = Some(self.state().clone());
            self.pending_full |= full;
            return;
        }
        // A pending first-save reservation rides into the task: it must stay
        // alive until the write attempt ends (its drop removes the `.id.lock`
        // a failed first write would otherwise leave behind).
        let reservation = self.pending_reservation.take();
        // A round append needs only the round's messages, not a copy of the
        // whole state.
        if !full
            && reservation.is_none()
            && let Some(plan) = self.plan_round(&self.state().messages, &self.state().cwd)
        {
            self.spawn_round(plan);
            return;
        }
        let snapshot = self.state().clone();
        self.spawn_save(snapshot, reservation, full);
    }

    /// The round-journal append that would bring the files on disk up to
    /// `messages`, or `None` when they need a full save (see [`journal_tail`]).
    fn plan_round(&self, messages: &[hrdr_agent::Message], cwd: &str) -> Option<RoundAppend> {
        let id = self.state().id.clone()?;
        let cursor = self.round_cursor.clone()?;
        let tail = journal_tail(&cursor, &id, messages)?;
        Some(RoundAppend {
            next: RoundCursor {
                written: messages.len(),
                written_anchor: hrdr_agent::journal_anchor(messages),
                ..cursor.clone()
            },
            cursor,
            id,
            cwd: cwd.to_string(),
            tail,
        })
    }

    /// Spawn the journal append `plan` describes, through the same single-writer
    /// slot as a full save.
    fn spawn_round(&mut self, plan: RoundAppend) {
        if plan.tail.is_empty() {
            // Nothing new since the last write: the files already hold it.
            self.promote_pending_save();
            return;
        }
        let RoundAppend {
            cursor,
            next,
            id,
            cwd,
            tail,
        } = plan;
        self.round_cursor = Some(next);
        self.saving_id = Some(id.clone());
        self.save_gen = self.save_gen.wrapping_add(1);
        let seq = self.save_gen;
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        self.save_in_flight = true;
        self.save_done_rx = Some(done_rx);
        let tx = self.tx.clone();
        let unix_style_paths = self.unix_style_paths();
        let sessions = self.sessions.clone();
        let fresh = cursor.written == cursor.base;
        tokio::spawn(async move {
            let res = hrdr_app::Session::append_journal_in(
                &sessions,
                &cwd,
                &id,
                cursor.base,
                &cursor.base_anchor,
                fresh,
                &tail,
                unix_style_paths,
            );
            let result = res.map(|()| id).map_err(|e| e.to_string());
            let _ = done_tx.send(result.clone());
            let _ = tx.send(TurnMsg::SaveDone { seq, result }).await;
        });
    }

    /// Spawn the serialize + atomic-write for `snapshot`. The id is captured
    /// from the CURRENT state at spawn time — the pending snapshot belongs to
    /// whatever session is current (see the guard in
    /// [`Self::promote_pending_save`]). [`Self::keep_saves_of_left_session`]
    /// moves the one of a session that `/new` leaves to `left_saves`.
    fn spawn_save(
        &mut self,
        snapshot: hrdr_app::SessionState,
        reservation: Option<hrdr_agent::Reservation>,
        full: bool,
    ) {
        let id = self
            .state()
            .id
            .clone()
            .expect("a save is only spawned after the id exists");
        if !full
            && reservation.is_none()
            && let Some(plan) = self.plan_round(&snapshot.messages, &snapshot.cwd)
        {
            self.spawn_round(plan);
            return;
        }
        // A full save puts the whole history in the `.json` and drops the
        // journal: the next round starts a fresh one on top of it.
        self.round_cursor = Some(RoundCursor::after_full_save(&id, &snapshot.messages));
        self.spawn_full_save(id, snapshot, (reservation, None));
    }

    /// Write `snapshot` whole as session `id`, holding `locks` until it is written.
    fn spawn_full_save(
        &mut self,
        id: String,
        snapshot: hrdr_app::SessionState,
        locks: (
            Option<hrdr_agent::Reservation>,
            Option<hrdr_app::SessionLock>,
        ),
    ) {
        self.saving_id = Some(id.clone());
        self.save_gen = self.save_gen.wrapping_add(1);
        let seq = self.save_gen;
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        self.save_in_flight = true;
        self.save_done_rx = Some(done_rx);
        let tx = self.tx.clone();
        let unix_style_paths = self.unix_style_paths();
        let sessions = self.sessions.clone();
        tokio::spawn(async move {
            // Drop the reservation after the write attempt and before signaling
            // completion, so on failure the `.id.lock` cleanup has already
            // happened by the time `await_saves` returns.
            let res = hrdr_app::Session::new(snapshot.persisted()).save_in(
                &sessions,
                &id,
                unix_style_paths,
            );
            drop(locks);
            let result = res
                .map(|p| p.display().to_string())
                .map_err(|e| e.to_string());
            let _ = done_tx.send(result.clone());
            let _ = tx.send(TurnMsg::SaveDone { seq, result }).await;
        });
    }

    /// An off-thread save finished: clear the in-flight flag, surface a failure
    /// exactly as the sync path does, and write the newest pending snapshot
    /// next. The snapshot captured at enqueue time is what was written, so a
    /// `/rename`/`/clear` that landed since cannot have interleaved with it.
    pub(super) fn on_save_done(&mut self, seq: u64, result: Result<String, String>) {
        if !self.save_in_flight || seq != self.save_gen {
            return;
        }
        self.save_done_rx = None;
        self.finish_save(result);
    }

    fn finish_save(&mut self, result: Result<String, String>) {
        self.save_in_flight = false;
        self.saving_id = None;
        self.left_lock = None;
        match result {
            Ok(_) => self.session_save_error = None,
            Err(error) => {
                // The files may not hold what the cursor says: the next save
                // rewrites the `.json` whole.
                self.round_cursor = None;
                self.note_save_error(error);
            }
        }
        self.promote_pending_save();
    }

    /// `/new` is about to leave the session: a save of it that waits for the one
    /// being written still goes to its own file. Its lock is held until the last of
    /// its saves is written, so that nobody opens the file before.
    pub(super) fn keep_saves_of_left_session(&mut self) {
        let Some(id) = self.state().id.clone() else {
            return;
        };
        if let Some(snapshot) = self.pending_save.take()
            && snapshot.id.as_ref() == Some(&id)
        {
            self.pending_full = false;
            self.left_saves.push(LeftSave {
                id,
                snapshot,
                reservation: self.pending_reservation.take(),
                lock: self.active_lock.take(),
            });
        } else if self.saving_id.as_ref() == Some(&id) {
            self.left_lock = self.active_lock.take();
        }
    }

    /// Write the oldest save of a session left by `/new` next, else the pending
    /// snapshot (if any). The latter must belong to the CURRENT session: a
    /// `/resume` since it was captured changes the id, and the old session's
    /// snapshot must never be written under the new one's filename — drop it
    /// instead.
    fn promote_pending_save(&mut self) {
        if !self.left_saves.is_empty() {
            let left = self.left_saves.remove(0);
            self.spawn_full_save(left.id, left.snapshot, (left.reservation, left.lock));
            return;
        }
        let full = std::mem::take(&mut self.pending_full);
        if let Some(next) = self.pending_save.take()
            && next.id.as_deref() == self.state().id.as_deref()
        {
            let reservation = self.pending_reservation.take();
            self.spawn_save(next, reservation, full);
        }
    }

    /// Wait for every save the coalescer has queued (in-flight or pending) to
    /// land, consuming each task's result and updating the coalescer state.
    ///
    /// Each save task gets its own oneshot channel so an earlier save can never
    /// leave a stale wakeup behind. Returns `Err` with the error message(s) of
    /// any save that failed.
    pub(crate) async fn await_saves(&mut self) -> Result<(), Vec<String>> {
        let mut errors = Vec::new();
        loop {
            if let Some(done_rx) = self.save_done_rx.take() {
                let result = match done_rx.await {
                    Ok(result) => result,
                    Err(_) => Err("session save task terminated unexpectedly".to_string()),
                };
                if let Err(ref error) = result {
                    errors.push(error.clone());
                }
                self.finish_save(result);
            } else if self.pending_save.is_some() || !self.left_saves.is_empty() {
                self.save_in_flight = false;
                self.promote_pending_save();
                if self.save_done_rx.is_none() {
                    break;
                }
            } else {
                self.save_in_flight = false;
                break;
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }

    /// The quit path's last write: abort the background work this process owns,
    /// then persist the session with [`hrdr_app::SessionState::clean_shutdown`]
    /// set, so a resume can tell a deliberate exit from a crash.
    ///
    /// Order matters twice. The ordinary save runs FIRST because only it folds
    /// this process's sub-agent run pointers into the session (the marker write
    /// clones the already-updated state and never re-snapshots). The marker
    /// lands on the LAST write, after the abort has emptied the background
    /// list, because every normal save clears it again — a turn save after the
    /// marker would put `false` back on disk.
    ///
    /// Any failed save (including a failed clean-shutdown marker write) is
    /// recorded in [`Self::exit_save_errors`] for [`crate::run`] to print after
    /// restoring the terminal, and returned as `Err`.
    pub(crate) async fn save_on_graceful_exit(&mut self) -> Result<(), Vec<String>> {
        self.exit_save_errors.clear();
        // A command that ended during the last turn is still undelivered. A
        // resume still pending would hold it, and will not happen now.
        self.cancel_pending_auto_resume();
        self.pending_jailed_resume = None;
        self.deliver_user_shell_results();
        // The agent's own history, cwd and lists live only in its lock, and the
        // quit path is the last chance to write them. The quit path reaped a
        // cancelled turn first, so the lock should be free; if something still
        // holds it this save skips rather than blocking the exit.
        if let Err(err) = self.autosave_checked() {
            self.exit_save_errors
                .push(format!("session save on exit failed: {err}"));
        }
        if let Err(errs) = self.await_saves().await {
            for err in errs {
                self.exit_save_errors
                    .push(format!("session save on exit failed: {err}"));
            }
        }
        // Taken before the abort empties the registry: the history says that a
        // repeating watch is still listening, so the next resume has to correct it.
        let stopped_watches: Vec<_> = self
            .active_background_tasks_snapshot()
            .into_iter()
            .filter(|t| t.repeat.is_some())
            .collect();
        // The exit is deliberate: stop the background work it is about to end,
        // instead of leaving it to die with the process.
        self.with_agent(|agent| agent.abort_background_tasks());
        if self.state().id.is_none() {
            // nothing was ever saved, so there is no file to mark
            return if self.exit_save_errors.is_empty() {
                Ok(())
            } else {
                Err(self.exit_save_errors.clone())
            };
        }
        let jailed = self.session_jailed();
        let state = self.state_mut();
        state.jailed |= jailed;
        state.clean_shutdown = true;
        state.turn_in_progress = false;
        state.failed_turn = None;
        // The abort just emptied the live registry; the file says the same, but
        // for the watches.
        state.active_background_tasks = stopped_watches;
        self.enqueue_save();
        if let Err(errs) = self.await_saves().await {
            for err in errs {
                self.exit_save_errors.push(format!(
                    "failed to write clean-shutdown marker on exit: {err}"
                ));
            }
        }
        if self.exit_save_errors.is_empty() {
            Ok(())
        } else {
            Err(self.exit_save_errors.clone())
        }
    }

    /// Why a resume or a fork is refused right now: a running turn or a compaction,
    /// as the typed `/resume` command's `is_busy` has it, or a queued command. That
    /// waits for a sub-agent's compaction while this agent is idle, and would run,
    /// with the messages behind it, on the session switched to.
    pub(super) fn resume_refusal(&self) -> Option<String> {
        if self.turn_unsettled() {
            Some(hrdr_app::RESUME_BUSY_MSG.to_string())
        } else if self.compacting() {
            Some(hrdr_app::busy_generic())
        } else if self.queued_commands() > 0 {
            Some("a /compact is queued — wait for it before switching sessions".to_string())
        } else {
            None
        }
    }

    /// Restore a resolved session (the shared `/resume` command calls this via
    /// [`hrdr_app::CommandHost::resume`]): adopt its state and follow its
    /// working directory.
    pub(super) fn apply_session(&mut self, id: String, session: hrdr_app::Session) {
        // A running turn or a compaction holds the agent lock: the message swap
        // below would silently no-op while the transcript + session id still
        // switched, and the in-flight work's autosave would then overwrite the
        // resumed session's file with the old conversation.
        if let Some(message) = self.resume_refusal() {
            // Defense in depth: the shared dispatcher and the picker both guard.
            self.system(message);
            self.run_deferred_startup_work();
            return;
        }
        self.cancel_pending_auto_resume();
        // Its output belongs to the session being left. Not done on the startup
        // auto-resume, which continues the session the user just typed into.
        self.discard_user_commands("it was started in the session you left");
        let plan = hrdr_app::resume_plan(
            &session.state,
            std::path::Path::new(&self.current_cwd()),
            &self.state().base_url,
            self.unix_style_paths(),
        );
        // Point the registration's cwd at the resumed directory before the
        // adoption sync, so no intermediate registration names the old cwd.
        if let Some(target) = &plan.new_cwd {
            self.dir_cwd = target.clone();
        }
        self.adopt_state_inner(session.state, Some(id), false, plan.new_cwd.clone());
        self.scroll_offset = 0;
        // Switch hrdr's tools to the session's working directory (in-process
        // only — the parent shell is untouched). The handover already carries
        // the directory and applies it before the ACP binding, so the view is
        // all that is left here.
        if let Some(target) = plan.new_cwd {
            self.apply_cwd_view(&target);
        }
        for line in plan.lines {
            self.system(line);
        }
        self.sync_hub_registration();
        self.run_deferred_startup_work();
    }

    /// Swap in a loaded session's state wholesale, pushing the parts whose
    /// runtime owners live elsewhere (chat history → the agent, TODOs → the
    /// shared list) back out to them.
    ///
    /// Two fields are not simply overwritten:
    ///
    /// * `context_window` — a saved one is a stand-in until the endpoint is
    ///   re-probed, so it never clobbers a window this process already knows.
    /// * `model` / `provider` — the session's identity WINS by default. A
    ///   conversation carries the model and the provider it ran on, and resuming
    ///   it brings both back (`$HRDR_MODEL` / config.toml / last-used settle the
    ///   identity a **new** session starts on). The one exception is startup
    ///   `auto_resume` when the user explicitly passed `--model` on the CLI
    ///   (`preserve_model = true`), which resumes the conversation while keeping
    ///   the CLI-specified model. Manual `/resume` always adopts the session's
    ///   saved model.
    ///
    /// And when the session supplies the provider, the agent is **repointed to it**
    /// ([`hrdr_app::restore_session_provider`]) — endpoint, key and model together.
    ///
    /// Regression: the endpoint used to be treated as the process's, and a resume
    /// only printed "note: session endpoint was X". So a session saved on one
    /// provider, resumed in a process configured for another, adopted the session's
    /// model *name* and provider *label* into the status bar while the agent kept
    /// talking to the launch endpoint — where that model does not exist and the key
    /// is not valid. The bar said one thing; the socket did another. A conversation's
    /// provider is part of the conversation.
    pub(super) fn adopt_state_inner(
        &mut self,
        state: hrdr_app::SessionState,
        id: Option<String>,
        preserve_model: bool,
        new_cwd: Option<std::path::PathBuf>,
    ) {
        let before_identity = self.active_model_ref();
        self.detach_main_session();
        // Not saved to the session being left: its open-lock is released already.
        self.drop_turn_retry();
        // The session being left keeps its repeating watches in its file, and
        // hears on its own next resume that they stopped.
        hrdr_tools::stop_repeating_watches(&self.background_tasks);
        // Attachments the load could not restore. Taken before the state is
        // adopted, and reported below once the swap is done — a resumed message
        // still carries the "--- Attached files ---" block naming the file, so a
        // drop the user is not told about leaves them (and the model) reading a
        // label for something that is not there. Every resume path lands here.
        let losses = state.attachment_losses.clone();
        let saved_model = state.model.clone();
        let saved_read_only = state.read_only;
        let saved_window = state.usage.context_window;
        let probed_window = self.state().usage.context_window;
        let registry_window = self.registry.with(|v| {
            v.iter()
                .find(|e| e.key == hrdr_agent::MAIN_KEY)
                .and_then(|e| e.usage.context_window)
        });
        let active_window = probed_window.or(registry_window);
        let base_url = std::mem::take(&mut self.state_mut().base_url);
        // The identity in force right now: what the launch model session kept
        // when `preserve_model` is set, and what a context-window probe is
        // measured against.
        let in_force = self.state().model.clone();

        // Every new id this session mints must name nothing the file already
        // does — of any kind — so the counter is seeded above all of them. Read
        // before `restored` takes the dead background tasks out of the state.
        self.registry.ids().seed_above(state.highest_persisted_id());
        // The state *is* the main pane's — transcript, counters and all — so
        // adopting a session is one assignment. There is nothing left to hand back.
        let mut state = state.restored();
        let (cost_usd, cost_partial) =
            hrdr_agent::trusted_spend(state.usage.cost_usd, state.usage.cost_partial);
        state.usage.cost_usd = cost_usd;
        state.usage.cost_partial = cost_partial;
        state.goal = state.goal.and_then(|mut goal| {
            goal.content = hrdr_tools::normalize_goal_content(&goal.content);
            (!goal.content.is_empty()).then_some(goal)
        });
        let transcript = std::mem::take(&mut state.transcript);
        let jailed_now = self.session_jailed();
        // `read_only` is a property of the active profile/config and the
        // effective sandbox (jail is always read-only), never of the saved
        // conversation: re-derive it so a tampered `read_only: false` in the
        // session file cannot describe a resumed read-only session as
        // write-capable, and a write-capable profile is not narrowed by a stale
        // flag.
        let resumed_read_only = self.cfg.is_read_only();
        let read_only_changed = saved_read_only != resumed_read_only;
        *self.state_mut() = state;
        self.state_mut().read_only = resumed_read_only;
        self.state_mut().jailed |= jailed_now;
        // A resumed session brings the profile it was saved under as its *record*,
        // which stays on the state untouched — but the row's type is what this run
        // is: the `--agent` this process launched with, or the built-in main agent.
        self.panes.main_mut().profile = self.launch_overrides.profile.clone();
        self.panes.main_mut().replace_transcript(transcript);
        self.transcript_backfill_generation = self.transcript_backfill_generation.wrapping_add(1);
        // The run list belongs to the session being adopted, not to this process:
        // the runs of the session just left would otherwise be merged into the
        // adopted file by the next save (their pointers name a dir and stems that
        // are not this session's).
        self.registry
            .set_subagent_runs(self.state().subagent_runs.clone());
        // A first-save reservation pending for the session we just left is
        // stale: `promote_pending_save`'s id guard drops that snapshot, so its
        // `.id.lock` must go too (dropping the reservation removes it).
        self.pending_reservation = None;
        let state = self.state_mut();
        state.id = id;
        state.base_url = base_url;
        // `known` is a window this process derived (configured, catalog or probed)
        // for the identity the session ends up on; `fallback` is the saved one, which
        // only stands in until the window is re-derived, and is kept only when
        // nothing derives one.
        let (known, fallback) = if preserve_model {
            // Explicit CLI `--model` outranks the saved session's model on
            // startup auto-resume: keep the launch identity and its context
            // window (falling back to the saved window only when the session
            // was already on the same model).
            state.model = in_force.clone();
            let same = saved_model == in_force;
            (active_window, saved_window.filter(|_| same))
        } else {
            // A probe belongs to the identity it measured. It survives a resume only
            // when that identity survives.
            let known = probed_window.filter(|_| state.model == in_force);
            (known, saved_window)
        };
        state.usage.context_window = known.or(fallback);
        // The resumed session's spend is seeded into the session's shared counter,
        // so the agent counts on from there — rather than the frontend keeping a
        // second tally and adding it to the agent's on the way to the screen. It
        // is seeded before the adopted session's transcript attaches below: every
        // call by any agent writes the counter's reading into that transcript,
        // and one landing in between must not record the session we just left.
        let (spent, partial) = (self.state().usage.cost_usd, self.state().usage.cost_partial);
        self.agent.note_spend_seeded();
        self.registry.seed_session_spend(spent, partial);
        // Drop the outgoing session's transcript writer before pointing the dirs
        // at the incoming one: `refresh_subagent_dir` then re-attaches against the
        // adopted id (append mode — a resume continues that session's jsonl).
        // Without this a resumed/switched session would append onto the file we
        // just left.
        self.registry.detach_transcript(hrdr_agent::MAIN_KEY);
        self.refresh_subagent_dir();
        // The pane is rebuilt from the registry every frame, main agent included —
        // so a resumed session's model/endpoint/counters have to land there too, or
        // the next draw quietly restores the ones we just replaced.
        self.publish_main_agent();

        let (messages, todos, goal, acp_session, session_id) = {
            let s = self.state();
            let acp_session = s
                .acp_session
                .clone()
                .filter(|binding| binding.provider == s.model.provider().as_str());
            (
                s.messages.clone(),
                s.todos.clone(),
                s.goal.clone(),
                acp_session,
                s.id.clone(),
            )
        };
        // The lock may be held by something that started at launch (MCP server
        // connections) or by a model switch. Queue the handover rather than
        // skipping it: whoever takes the agent next applies it before using it.
        let mut handover = hrdr_agent::AgentHandover::new()
            .with_messages(messages)
            .with_acp_session(acp_session)
            .with_spend(spent, partial);
        if let Some(cwd) = new_cwd {
            handover = handover.with_cwd(cwd);
        }
        if let Some(id) = session_id {
            handover = handover.with_session_id(id);
        }
        self.agent.hand_over(handover);

        // The conversation's IDENTITY comes back with it — provider and model
        // together, which is the only way either of them means anything: resuming a
        // conversation and then talking to a different provider's endpoint is not the
        // same conversation. The agent is switched with it, so the thing doing the
        // talking is the thing being displayed. (The model alone used to be handed
        // over here, leaving the agent on the launch endpoint.)
        //
        // One thing stops it: an identity the agent is **already on** needs no switch.
        let reference = self.state().model.clone();
        let current = self.registry.with(|v| {
            v.iter()
                .find(|e| e.key == hrdr_agent::MAIN_KEY)
                .map(|e| (e.provider.clone().unwrap_or_default(), e.model.clone()))
        });
        let unchanged = current.as_ref()
            == Some(&(
                reference.provider().to_string(),
                reference.model().to_string(),
            ));
        // The registry entry is not proof while a switch is unsettled: an
        // adoption wrote the resumed identity into the chrome before the agent
        // took it, and a user's pick or another resume's switch may be between
        // its last check and its adoption. Start this resume's own switch then
        // (a switch to the current identity is harmless).
        let any_switch_unsettled = self.switch_in_flight();
        let switching = !preserve_model
            && !reference.model().is_empty()
            && (!unchanged || any_switch_unsettled);
        if switching {
            let name = reference.provider().to_string();
            let model = reference.model().to_string();
            // The provider the AGENT is on — the one whose endpoint (relocated or not)
            // it is currently talking to, and the one a switch moves it off.
            let from = current
                .as_ref()
                .map(|(p, _)| p.clone())
                .unwrap_or_else(|| in_force.provider().to_string());
            let tokens_before = self.switch_tokens.load(Ordering::Relaxed);
            let agent = self.agent.clone();
            let mut host = commands::TuiHost {
                app: self,
                from_hub: false,
                hub_error: None,
            };
            if let Err(e) = hrdr_app::restore_session_provider(
                &mut host,
                agent,
                hrdr_app::PaneId::MAIN,
                &name,
                model,
                fallback,
            ) {
                self.system(format!(
                    "this session ran on provider '{name}', which isn't usable here ({e}) — \
                     staying on the current endpoint; /model to switch"
                ));
            } else {
                // The switch took the next token when it made its completion
                // poster; that completion is the one the startup checks wait for.
                let token = self.switch_tokens.load(Ordering::Relaxed);
                debug_assert_eq!(
                    token,
                    tokens_before + 1,
                    "a started switch makes exactly one completion poster"
                );
                self.adoption_switch = Some(token);
                if from != name {
                    // A change of PROVIDER moves the endpoint. This is a placeholder
                    // until the switch's `Identity` posts the endpoint the agent really
                    // adopted. It is the config's URL, without the OAuth rewrite, so an
                    // OAuth resume onto `openai` briefly shows the API-key endpoint. A
                    // refused switch puts back what the agent stayed on
                    // (`SwitchCompletion::stayed_on`).
                    let now = self
                        .cfg
                        .resolve_provider(&name)
                        .map(|p| p.base_url)
                        .unwrap_or_default();
                    if !now.is_empty() {
                        self.update_chrome(hrdr_app::PaneId::MAIN, |s| s.base_url = now);
                    }
                }
            }
        }

        // With no switch to re-derive it, a saved window shown as a stand-in is
        // re-derived here — the switch does it for the identity it adopts.
        if !switching && known.is_none() && fallback.is_some() {
            self.spawn_restored_window_probe(reference, fallback);
        }

        // Restore the adopted session's delegated runs AFTER the provider
        // switch above so `effective_parent` reflects the resumed session's
        // active endpoint and credentials.
        self.restore_subagent_rows();

        if let Ok(mut t) = self.todos.lock() {
            *t = todos;
        }
        if let Ok(mut g) = self.goal.lock() {
            *g = goal;
        }
        // A resumed session is a different transcript — every index-based view
        // state (opened thoughts and tools) from the session we left is meaningless here.
        self.tool_groups.clear();
        self.open_entries.clear();
        self.clear_transcript_hits();
        // A fresh session's panels open on their own active rows rather than at
        // whatever offset the session we left was scrolled to.
        self.panel_scroll = [PanelScroll::default(); crate::ui::PanelId::COUNT];
        crate::ui::clear_transcript_cache();

        for loss in &losses {
            self.system(format!(
                "attachment not restored — {loss}; the message now says so, \
                 re-attach the file if the model still needs it"
            ));
        }
        // The `rename_session` tool reads this policy: the adopted session's
        // pin comes with it, and a rename requested for the session we left
        // does not carry over. Done here because both `/resume` and startup
        // auto-resume come through this one function.
        {
            let named = self.state().named_by_user;
            let mut cell = self
                .session_name
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cell.named_by_user = named;
            cell.pending = None;
            cell.generation = cell.generation.wrapping_add(1);
        }
        // A saved `read_only` that disagrees with this process's effective
        // policy must be corrected on disk before adoption returns: the open
        // lock is already held, so another writer's check would trust the stale
        // flag until the next save. Write it synchronously through the same
        // full-save path as a first save.
        if read_only_changed && self.state().id.is_some() {
            let saved =
                hrdr_app::save_session_in(&self.sessions, self.state(), self.unix_style_paths());
            if let Some(outcome) = self.record_session_save(saved) {
                if let Some(lock) = outcome.open_lock {
                    self.active_lock = Some(lock);
                }
                self.note_full_save();
            }
        }
        self.attach_main_session();
        // A question the previous process left open comes back into the queue,
        // so the page shows the front one again and answering it still reaches
        // the agent that asked.
        self.restore_pending_asks();
        // The adopted session's identity is on the main pane now: following the
        // model re-themes on the spot rather than waiting for a focus change.
        self.retheme_if_model_changed(&before_identity);
    }

    /// Re-derive the window of a resumed session that kept the agent's identity,
    /// on a background task: what the agent already knows (configured or
    /// catalog), else a probe of its endpoint, else `saved` — and hand the answer
    /// to the pane and the agent as a [`TurnMsg::ContextWindow`] about `reference`,
    /// which both drop if they have moved on by then.
    pub(super) fn spawn_restored_window_probe(
        &self,
        reference: hrdr_agent::ModelRef,
        saved: Option<u32>,
    ) {
        let agent = self.agent.clone();
        let generation = self.agent_generation;
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let window = {
                let a = agent.lock().await;
                if *a.model_ref() != reference {
                    return;
                }
                match a.context_window().or_else(|| a.resolved().context_window()) {
                    Some(known) => Some(known),
                    None => a.probe_context_window().await.or(saved),
                }
            };
            if let Some(window) = window {
                let _ = tx
                    .send(TurnMsg::ContextWindow(
                        generation,
                        hrdr_app::PaneId::MAIN,
                        reference,
                        window,
                    ))
                    .await;
            }
        });
    }
}

/// The messages a round-journal append would write: those `messages` hold past
/// what `cursor` says is on disk — or `None` when the history did not simply
/// grow (another session; a compaction rewrote it; it shrank) or a new message
/// carries attachments, whose bytes only a full save stores. `None` means
/// "rewrite the `.json`".
fn journal_tail(
    cursor: &RoundCursor,
    id: &str,
    messages: &[hrdr_agent::Message],
) -> Option<Vec<hrdr_agent::Message>> {
    if cursor.id != id || messages.len() < cursor.written {
        return None;
    }
    if hrdr_agent::journal_anchor(&messages[..cursor.written]) != cursor.written_anchor {
        return None;
    }
    let tail = &messages[cursor.written..];
    if tail.iter().any(|m| !m.attachments.is_empty()) {
        return None;
    }
    Some(tail.to_vec())
}

/// The queued save of a session that `/new` left, with what keeps other processes
/// out of it until it is written.
pub(super) struct LeftSave {
    id: String,
    snapshot: hrdr_app::SessionState,
    reservation: Option<hrdr_agent::Reservation>,
    lock: Option<hrdr_app::SessionLock>,
}

#[cfg(test)]
impl LeftSave {
    pub(super) fn reserved(&self) -> bool {
        self.reservation.is_some()
    }
}

/// A planned round-journal append: the cursor the journal is at, the one it
/// moves to, and the messages that take it there.
struct RoundAppend {
    cursor: RoundCursor,
    next: RoundCursor,
    id: String,
    cwd: String,
    tail: Vec<hrdr_agent::Message>,
}
