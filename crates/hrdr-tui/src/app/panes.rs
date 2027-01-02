//! Agent panes: the main pane's state, syncing and focusing panes, the agent
//! behind a pane, the locked-agent accessor, model and chrome, and jail state.

use super::*;

/// The line a conversation-scoped action says when the agent it names is gone:
/// it finished and was released while the action waited its turn, so there is
/// nothing left to act on.
pub(crate) const RELEASED_AGENT_NOTICE: &str =
    "that agent has finished and been released, so there is nothing to act on";

impl App {
    /// The main agent's state: its name, model, endpoint, history, transcript and
    /// token counters — and the payload the session file stores.
    ///
    /// It lives on the main *pane*, because it is the main agent's state and every
    /// agent has one. The status bar reads whichever pane is active
    /// ([`hrdr_app::PaneSet::active_pane`]); this is simply the main one by name.
    pub(crate) fn state(&self) -> &hrdr_app::SessionState {
        self.panes.main().state()
    }

    pub(crate) fn state_mut(&mut self) -> &mut hrdr_app::SessionState {
        self.panes.main_mut().state_mut()
    }

    /// Look up the durable pointer for a sub-agent run by its `(transcript_dir,
    /// transcript_stem)` identity across both live-recorded runs and the
    /// session's saved list.
    fn find_persisted_subagent_run(
        &self,
        relative: &hrdr_agent::SessionRelativePath,
        stem: &str,
    ) -> Option<hrdr_agent::PersistedSubagentRun> {
        self.registry
            .subagent_runs()
            .into_iter()
            .chain(self.state().subagent_runs.iter().cloned())
            .find(|r| &r.transcript_dir == relative && r.transcript_stem == stem)
    }

    /// Reconcile the pane list against the agent's live sub-agents, and refresh
    /// the main pane's row. Called each frame: `sync` is also what *pins* the pane
    /// being viewed, which is the only thing keeping the agent from releasing it.
    ///
    /// When the sub-agent currently on screen is released explicitly (e.g. via
    /// `task_release`), its live entry is gone from the registry; if it has a
    /// durable run pointer, fall back to the view-only restored-row path so the
    /// visible transcript stays open instead of vanishing mid-read.
    pub(crate) fn sync_panes(&mut self) {
        self.panes_synced = true;
        // The registry drives every pane's status, main included — so tell it
        // whether the session's agent is working.
        let running = self.running();
        self.registry
            .update(hrdr_agent::MAIN_KEY, |e| e.running = running);
        let prev_active = self.panes.active();
        let prev_identity = self.active_model_ref();

        let mut fallback_target: Option<(hrdr_app::PaneId, hrdr_app::PaneView)> = None;
        if !prev_active.is_main() {
            let still_present = self
                .registry
                .with(|entries| entries.iter().any(|e| e.key == prev_active.key()));
            if !still_present
                && let Some((key, dir, stem)) = self.active_subagent_identity.as_ref()
                && *key == prev_active.key()
            {
                let existing_restored = self.registry.with(|entries| {
                    entries
                        .iter()
                        .find(|e| {
                            e.is_view_only()
                                && e.transcript_dir.as_ref() == Some(dir)
                                && e.transcript_stem.as_ref() == Some(stem)
                        })
                        .map(|e| e.key)
                });
                let restored_key = existing_restored.or_else(|| {
                    let run = self.find_persisted_subagent_run(dir.relative(), stem.as_str())?;
                    let fallback_transcript = self.panes.active_pane().transcript().clone();
                    let fallback_usage = self.panes.active_pane().state().usage.clone();
                    let session_dir = self.sessions.cwd_dir(&self.session_file_cwd());
                    let (mut history, usage) = match run.load(&session_dir, self.unix_style_paths())
                    {
                        Ok(Some(saved)) => (saved.state.transcript, saved.state.usage),
                        _ => (fallback_transcript, fallback_usage),
                    };
                    // Only the newest entries are ever shown; cap the restored
                    // history once so its registry copy stays bounded.
                    if let Some(range) =
                        hrdr_agent::scrollback_eviction(&history, self.panes.scrollback())
                    {
                        history.drain(range);
                    }
                    self.registry
                        .register_restored_run(run, history, usage, &session_dir)
                });
                if let Some(restored_key) = restored_key {
                    let view = hrdr_app::PaneView {
                        scroll: self.scroll_offset,
                        draft: self.editor.content(),
                    };
                    fallback_target = Some((hrdr_app::PaneId(restored_key), view));
                }
            }
        }

        self.sync_pane_records();

        if let Some((restored_id, view)) = fallback_target {
            self.panes.focus(restored_id);
            self.scroll_offset = view.scroll;
            self.editor.set_content(&view.draft);
            self.panes.active_pane_mut().view = view;
            self.sync_pane_records();
            self.clear_transcript_hits();
            crate::ui::clear_transcript_cache();
        } else if self.panes.active() != prev_active {
            self.clear_transcript_hits();
        }
        // The focus can move without a keypress: a pane released under the
        // reader falls back to main (`PaneSet::sync`) or to a restored row.
        // That is a focus change like any other, so following the model takes
        // it — `focus_pane` has already moved the focus by the time it syncs,
        // so this only fires on the synchronous fallbacks.
        if self.follow_model_theme && self.panes.active() != prev_active {
            self.apply_focused_theme();
        }
        // The sync also refreshes the focused pane's model/provider from the
        // registry — where the agent publishes its own chrome — so an identity
        // change lands without a focus move.
        if self.panes.active() == prev_active {
            self.retheme_if_model_changed(&prev_identity);
        }

        let active = self.panes.active();
        self.active_subagent_identity = if active.is_main() {
            None
        } else {
            self.registry.with(|entries| {
                entries
                    .iter()
                    .find(|e| e.key == active.key())
                    .and_then(|e| {
                        if e.is_view_only() {
                            return None;
                        }
                        Some((e.key, e.transcript_dir.clone()?, e.transcript_stem.clone()?))
                    })
            })
        };
        self.sync_hub_queued();
    }

    /// Replay every agent's new events into its pane, and show the sub-agents'
    /// tool calls to the file watcher, so a change one of them makes is put
    /// down to it and shown in its pane rather than the session's.
    ///
    /// The session agent's own calls reach the watcher in [`Self::apply_event`],
    /// as its turn streams them; observing them here as well would count each
    /// twice. A sub-agent that is no longer running has no call in flight, so
    /// any it left open (a cancelled run) are forgotten.
    fn sync_pane_records(&mut self) {
        let mut changes = Vec::new();
        let file_watch = &mut self.file_watch;
        self.panes
            .sync_observing(&self.registry, |pane, ev, recorded_at| {
                if !pane.is_main() {
                    changes.extend(track_watched_tool_event(file_watch, pane, ev, recorded_at));
                }
            });
        let evicted = self.panes.take_transcript_evictions();
        if evicted.contains(&self.panes.active()) {
            // A sub-agent pane's own cap evicted entries, shifting every index
            // after them: index-keyed view state (a pending click-scroll pin,
            // hit targets, the activity cursor) is stale and must not be
            // consumed against the shifted transcript. The main pane's prune
            // clears the same state at prune time (`App::prune_scrollback`),
            // so it reports no deferred eviction. `open_entries`/`tool_groups`
            // are `EntryId`-keyed and need no re-anchoring.
            self.clear_transcript_hits();
        }
        let panes = &self.panes;
        changes.extend(self.file_watch.forget_tool_calls_unless(|pane| {
            pane.is_main()
                || panes
                    .subs()
                    .iter()
                    .any(|p| p.id == pane && p.status == hrdr_app::PaneStatus::Running)
        }));
        self.emit_watched_file_changes(changes);
    }

    /// Switch the view to `id`: the transcript, the reader's place in it, and the
    /// half-written message all follow.
    ///
    /// The place and the draft belong to the *conversation*, so they are stowed on
    /// the pane being left and restored from the one being entered — glance at the
    /// main agent and come back, and you are where you were with what you were
    /// typing still in the box.
    pub(crate) fn focus_pane(&mut self, id: hrdr_app::PaneId) {
        if self.panes.active() == id {
            return;
        }
        self.stow_view();
        self.panes.focus(id);
        let view = self.panes.active_pane().view.clone();
        self.scroll_offset = view.scroll;
        self.editor.set_content(&view.draft);
        // The pin follows the view: `sync` marks the newly active pane, so the
        // agent keeps it alive, and releases the one we just left.
        self.sync_panes();
        self.clear_transcript_hits();
        crate::ui::clear_transcript_cache();
        // Following the model: the focused agent's theme comes with the focus.
        if self.follow_model_theme {
            self.apply_focused_theme();
        }
    }

    /// Run `f` with the locked agent, returning its result — or `None` if a turn
    /// currently holds the lock. For fire-and-forget mutations (ignore the
    /// `None`) or optional reads.
    pub(super) fn with_agent<T>(&self, f: impl FnOnce(&mut Agent) -> T) -> Option<T> {
        self.agent.try_lock().map(|mut a| f(&mut a))
    }

    /// The agent behind the pane on screen. `/compact` and anything else that acts
    /// on *a conversation* uses this, so it acts on the one you are looking at —
    /// the same rule as the input box. (Session-scoped commands still use the main
    /// agent: `self.agent`.)
    ///
    /// `None` when the pane has no agent behind it: a run **restored** from a
    /// saved session is view-only history. Callers refuse rather than act, and
    /// none may fall back to the session's agent — that is a different
    /// conversation.
    pub(crate) fn active_agent(&self) -> Option<hrdr_agent::AgentHandle> {
        self.agent_for(self.panes.active())
    }

    /// The agent behind a given pane, when there is one.
    ///
    /// Every agent is in the registry, the session's own included, so this is one
    /// lookup with no pane-kind branch in it. A restored row has no `Agent` at all
    /// ([`hrdr_agent::AgentEntry::agent`] is `None`) and a released one is gone
    /// from the registry: both answer `None`, and the caller says so instead of
    /// substituting another conversation's agent. An unloaded sub-agent is
    /// loaded, which blocks for as long as its state takes to read.
    pub(crate) fn agent_for(&self, id: hrdr_app::PaneId) -> Option<hrdr_agent::AgentHandle> {
        self.registry.handle(id.key()).map(|(a, _)| a)
    }

    /// The line a conversation-scoped action says when `id`'s pane has no agent
    /// behind it.
    ///
    /// Two things make a pane agentless, and they are different stories: a run
    /// **restored** from a saved session is history shown view-only, while a live
    /// agent can be released while it is being read (its work finished and was
    /// delivered, and the prune got there before the next sync dropped the pane).
    pub(crate) fn no_agent_notice_for(&self, id: hrdr_app::PaneId) -> String {
        if self.registry.restored(id.key()) {
            match self.registry.restored_rebuild_error(id.key()) {
                Some(reason) => format!("this is a restored transcript — view-only: {reason}"),
                None => hrdr_app::VIEW_ONLY_PANE_MSG.to_string(),
            }
        } else if let Some(reason) = self.registry.load_error(id.key()) {
            format!("this sub-agent could not be loaded again: {reason}")
        } else {
            RELEASED_AGENT_NOTICE.to_string()
        }
    }

    /// [`Self::no_agent_notice_for`] the pane on screen.
    pub(crate) fn no_agent_notice(&self) -> String {
        self.no_agent_notice_for(self.panes.active())
    }

    /// Repoint the **active** agent's chrome — the model/provider/endpoint/window
    /// the status bar shows for it.
    ///
    /// For the main agent that is the session's state, which is what gets saved.
    /// For a sub-agent it is its **registry entry**: the pane is rebuilt from the
    /// registry every frame ([`hrdr_app::PaneSet::sync`]), so a write only to the
    /// pane would be silently overwritten on the next draw. The registry is the
    /// agent's own record of what it is running on, so that is where it belongs.
    pub(super) fn update_chrome(
        &mut self,
        id: hrdr_app::PaneId,
        f: impl FnOnce(&mut hrdr_app::SessionState),
    ) {
        let key = id.key();
        let before_identity = (id == self.panes.active()).then(|| self.active_model_ref());
        let Some(pane) = self.panes.pane_mut(id) else {
            return; // released while we were switching it
        };
        let state = pane.state_mut();
        // Apply to the pane's state, then push the fields the registry owns back
        // onto the entry. The registry is what the pane is rebuilt from every
        // frame, main agent included — a pane-only write would be undone at the
        // next draw. All under the registry's lock, starting from the entry's
        // usage: the agent counts its own usage onto the entry
        // (`AgentRegistry::record`), and the pane's copy can be a frame behind it.
        let mut f = Some(f);
        self.registry.update(key, |entry| {
            state.usage = entry.usage.clone();
            if let Some(f) = f.take() {
                f(state);
            }
            entry.model = state.model.model().to_string();
            entry.provider = Some(state.model.provider().to_string());
            entry.base_url = state.base_url.clone();
            entry.usage = state.usage.clone();
        });
        // No entry: the pane is all there is to write to.
        if let Some(f) = f {
            f(state);
        }
        if let Some(before) = before_identity {
            self.retheme_if_model_changed(&before);
        }
    }

    fn update_active_chrome(&mut self, f: impl FnOnce(&mut hrdr_app::SessionState)) {
        self.update_chrome(self.panes.active(), f);
    }

    /// Record the context window a switched agent adopted against its pane (see
    /// [`TurnMsg::Identity`]).
    pub(super) fn set_pane_context_window(&mut self, id: hrdr_app::PaneId, tokens: Option<u32>) {
        self.update_chrome(id, |s| s.usage.context_window = tokens);
    }

    /// What the agent being viewed is running on, as ONE value — read back out of
    /// the ONE value the pane's display state holds it in.
    pub(crate) fn active_model_ref(&self) -> hrdr_agent::ModelRef {
        self.panes.active_pane().model_ref().clone()
    }

    /// `/model` (and `/login`'s provider switch) set the identity of the agent
    /// being viewed — the same agent the input box talks to and `/compact`
    /// compacts. Provider and model land together: the display can no more show a
    /// mismatched pair than the agent can run one.
    pub(crate) fn set_active_model_ref(&mut self, reference: hrdr_agent::ModelRef) {
        self.update_active_chrome(|s| s.model = reference);
    }

    pub(crate) fn set_active_base_url(&mut self, url: String) {
        self.update_active_chrome(|s| s.base_url = url);
    }

    pub(crate) fn set_active_context_window(&mut self, tokens: Option<u32>) {
        self.update_active_chrome(|s| s.usage.context_window = tokens);
    }

    /// Stow the reader's place and their unsent draft on the pane they are leaving.
    fn stow_view(&mut self) {
        let scroll = self.scroll_offset;
        let draft = self.editor.content();
        let view = &mut self.panes.active_pane_mut().view;
        view.scroll = scroll;
        view.draft = draft;
    }

    /// The sandbox mode the running **main agent** actually has: its pane's
    /// mode, or the config's effective mode only before the first pane sync. A
    /// config reload does not move a running agent's sandbox.
    pub(crate) fn running_sandbox_mode(&self) -> hrdr_tools::SandboxMode {
        if self.panes_synced {
            self.panes.main().sandbox
        } else {
            hrdr_agent::effective_sandbox(self.cfg.sandbox, self.cfg.read_only)
        }
    }

    /// Whether the session's **main** pane is jailed: its effective mode, or
    /// the config's effective mode only before the first pane sync. A framed
    /// sub-agent in a trusted session does not jail the session, and a config
    /// reload does not move a running agent's jail, so this is what the status
    /// line and the editor follow.
    pub(crate) fn session_jailed(&self) -> bool {
        self.running_sandbox_mode() == hrdr_tools::SandboxMode::Jail
    }

    /// The sandbox mode the **active** pane (the one being viewed) actually
    /// runs in: its own effective mode, or the config's effective mode only
    /// before the first pane sync. The status bar's sandbox badge follows this
    /// pane, as its model, provider and context gauge do.
    pub(crate) fn active_pane_sandbox_mode(&self) -> hrdr_tools::SandboxMode {
        if self.panes_synced {
            self.panes.active_pane().sandbox
        } else {
            hrdr_agent::effective_sandbox(self.cfg.sandbox, self.cfg.read_only)
        }
    }

    /// Whether the **active** pane (the one being viewed) is jailed — its own
    /// effective mode, or the config's effective mode only before the first
    /// pane sync. The `/model` ACP probe is about that pane's confinement, not
    /// the session's main pane.
    pub(crate) fn active_pane_jailed(&self) -> bool {
        self.active_pane_sandbox_mode() == hrdr_tools::SandboxMode::Jail
    }

    /// Apply a `/model` pick without driving the picker's UI — the same
    /// `apply_choice` call its confirm makes.
    #[cfg(test)]
    pub(crate) fn apply_model_choice_for_test(
        &mut self,
        provider: &str,
        model: &str,
        window: Option<u32>,
    ) {
        let mut host = commands::TuiHost {
            app: self,
            from_hub: false,
            hub_error: None,
        };
        hrdr_app::apply_choice(&mut host, provider, model.to_string(), window)
            .expect("the model switch is applied");
    }
}
