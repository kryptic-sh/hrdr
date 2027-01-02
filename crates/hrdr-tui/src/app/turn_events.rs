//! Handling each `TurnMsg` and the session agent's events in the UI loop.

use super::*;

impl App {
    pub(crate) fn on_turn_msg(&mut self, msg: TurnMsg) {
        match msg {
            TurnMsg::Event(ev) => {
                // Ignore buffered events after cancellation — and only then.
                // Neither signal answers this alone: the turn clears the agent's
                // `running` flag itself as it ends (`RunGuard`), so trailing messages
                // from a turn that finished *normally* would be dropped if that were
                // the test; and a turn driven without a handle (a queued message
                // waiting on the agent's own queue) still has events worth applying.
                // A cancelled turn is the one case where both are gone.
                if self.turn_handle.is_some() || self.running() {
                    self.apply_event(ev);
                }
            }
            TurnMsg::SwitchEvent(pane, ev) => {
                self.registry.record(pane.key(), &ev);
                self.sync_panes();
            }
            TurnMsg::SwitchComplete(pane, token, mut completion) => {
                let _ =
                    self.switches_in_flight
                        .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                            Some(n.saturating_sub(1))
                        });
                if let Some((_, label, reference)) =
                    self.chatgpt_switch.take_if(|switch| switch.0 == token)
                {
                    self.on_chatgpt_switched(completion.succeeded, &label, &reference);
                }
                if self.adoption_switch == Some(token) {
                    self.adoption_switch = None;
                    // The adoption wrote the saved session's identity into the
                    // chrome ahead of the switch; refused, the agent never left
                    // what it was on. Put that back before the held startup
                    // checks run: the context probe's answer names the agent's
                    // model, and is dropped while the chrome names another.
                    if let Some(identity) = completion.stayed_on.take() {
                        self.update_chrome(pane, |s| {
                            s.model = identity.model;
                            s.base_url = identity.base_url;
                            // `publish_chrome` lands the window on the entry too;
                            // this is the contract, not the only writer.
                            s.usage.context_window = identity.context_window;
                        });
                    }
                    self.run_deferred_startup_work();
                }
                if pane == hrdr_app::PaneId::MAIN {
                    if completion.usage_emitted || completion.history_changed {
                        self.autosave();
                    }
                    // A refused switch leaves the agent, and the timer, as they were.
                    if completion.succeeded {
                        self.retry_turn_after_switch();
                    }
                    self.sync_hub_registration();
                }
                // A launch message held behind the startup model picker was waiting
                // for exactly this: the switch it picked has landed (the agent is
                // no longer locked, so the turn queues behind nothing), or the pick
                // was refused — and then the words go back to the input box, never
                // out on the identity that was refused.
                if pane == hrdr_app::PaneId::MAIN && self.held_startup_input.is_some() {
                    if completion.succeeded {
                        if let Some(input) = self.held_startup_input.take() {
                            self.submit_input(input);
                        }
                    } else {
                        self.restore_held_startup_input();
                    }
                }
                // What was typed while the switch compacted waits for its end. A
                // flush starts the turn for the queue itself.
                if pane == hrdr_app::PaneId::MAIN && !self.flush_in_flight {
                    self.run_due_input();
                }
            }
            TurnMsg::System(text) => {
                // An async/passive line (e.g. a late `/models` result) is
                // transient session chrome: a toast, never a transcript entry.
                self.toasts.info(text);
                // Do NOT reset scroll_offset here: this is an async/passive line
                // (e.g. a late `/models` result). Resetting would yank the user's
                // view when they are scrolled up reading back-scroll. When the
                // user is already following (offset == 0), it stays 0 unchanged.
            }
            TurnMsg::AgentNote(generation, text) => {
                if generation == self.agent_generation {
                    self.toasts.info(text);
                }
            }
            TurnMsg::Popup(text) => {
                self.popup = Some(NoticePopup::new(text));
            }
            TurnMsg::ProviderUsageRefreshed(snapshots) => {
                self.provider_usage = snapshots;
                self.apply_refusal_quotas();
                self.publish_provider_usage();
                self.provider_usage_loading = false;
                if self
                    .popup
                    .as_ref()
                    .is_some_and(|p| p.kind == PopupKind::Usage)
                {
                    let text = self.render_usage_page();
                    if let Some(popup) = &mut self.popup {
                        popup.text = text;
                    }
                }
            }
            TurnMsg::Diff(text) => {
                self.push_entry(Entry::diff(text));
                // Same rationale as TurnMsg::System above: passive async output.
            }
            TurnMsg::Session(generation, event) => {
                if generation == self.session_generation && self.main_session.is_some() {
                    self.on_session_event(event);
                }
            }
            TurnMsg::SubmitAck(ack) => {
                if ack.generation != self.session_generation || self.main_session.is_none() {
                    return;
                }
                let SessionSubmitAck {
                    generation: _,
                    result,
                    sent,
                    display,
                    attachments,
                    notices,
                    restore_on_refusal,
                } = ack;
                let _ = self.finish_session_submit(
                    result,
                    &sent,
                    &display,
                    attachments,
                    notices,
                    restore_on_refusal,
                );
            }
            TurnMsg::LaunchAck(ack) => {
                if ack.generation != self.session_generation || self.main_session.is_none() {
                    return;
                }
                self.finish_session_launch(ack.result);
            }
            TurnMsg::HubCommand(cmd) => {
                self.handle_hub_command(cmd);
            }
            TurnMsg::HubDisconnect(generation) => {
                if self.hub_generation == generation
                    && matches!(
                        self.pending_hub_disconnect,
                        Some(HubDisconnectState::Flushing(flushing)) if flushing == generation
                    )
                {
                    self.pending_hub_disconnect = None;
                    self.disconnect_hub();
                }
            }
            TurnMsg::Done(outcome) => {
                // The turn cleared `running` before this was handled, and a
                // message submitted in between started the next one: ending that
                // turn here would mark it idle while it runs. This turn's error is
                // in the transcript as a notice, and the next one saves its
                // history. Its stats line, the bell and the hub's `TurnEnd` are
                // dropped: the hub would show the running session as idle.
                if outcome.generation != self.registry.turn_generation(hrdr_agent::MAIN_KEY) {
                    return;
                }
                if let Some(session) = &mut self.main_session {
                    session.turn_active = false;
                    session.turn_generation = None;
                }
                let (err, failure) = (outcome.error, outcome.failure);
                // A cancelled turn took the handle with it *and* marked the agent
                // idle; a `Done` arriving after that is stale. Both signals are
                // needed — see the `Event` arm above.
                if self.turn_handle.take().is_none() && !self.running() {
                    return;
                }
                self.note_idle_nudge_activity();
                self.compaction_turn = None;
                // An Esc armed against this turn is not for a failed one that waits.
                self.cancel_armed = false;
                self.drain_asks_cancelled();
                self.registry.end_turn(hrdr_agent::MAIN_KEY);
                // A refused token ends a sign-in inside a turn.
                self.refresh_chatgpt_plan();
                self.turn_unseen = true;
                // `refresh_subagent_dir` may have skipped this while the completed
                // turn held the mutex. Retry now, before saving or launching queued
                // steering, so every following request carries the durable id.
                self.reassert_session_id();
                // The agent lock is free again: the sub-agent list that
                // `agent_names` reads under `try_lock` is now the real one
                // (`agent_cwd` is lock-free via `agent.cwd()`), so the
                // completion popup cached while the turn held the lock
                // (empty sub-agent names) must be recomputed, not served stale.
                self.bump_completion_generation();
                // The turn is over — clear any sub-agents still in the live panel
                // (an interrupted turn may not have delivered their ToolEnd).
                // No error entry is pushed here: the turn driver already sends
                // the error as its `[error]` notice (`registry::turns`), and
                // the transcript replays that record — a second push would put
                // the same text in twice.
                match &err {
                    Some(e) => self.note_turn_failed(e, failure),
                    None => self.note_turn_succeeded(),
                }
                // Flush any remaining debounced watched-file changes before
                // closing the turn and appending its stats footer.
                self.end_watched_turn();
                // Append the final stats for the turn (before stats are reset by
                // any queued turn that spawns next).
                if let Some(stats) = self.turn_stats() {
                    self.push_entry(Entry::stats(stats));
                }
                // Age out completed TODOs once per turn.
                // NOTE: TODO ageing is the agent's now (`Agent::age_todos`, at turn
                // end). The list is agent state the model re-reads every turn, so
                // doing it only here meant a headless run — and every delegated
                // sub-agent — kept its finished items forever and paid for them in
                // context on every request.
                // Notify on completion of a non-trivial turn (if enabled).
                self.maybe_bell();
                // Persist the completed turn into the active session, if any.
                //
                // This save is what syncs `state.messages` (and `state.cwd`)
                // from the agent: a plain-text answer emits no `History` event —
                // that lands at the end of a tool round — so `persist_mid_turn`
                // never saw it.
                self.autosave();
                // The autosave above may have minted the real session id/name;
                // notify after it so the hub sees the final identity and idle state.
                self.notify_hub_turn_end(err);
                // NOTE: an `/init` turn does NOT re-seed the system prompt with the
                // `AGENTS.md` it just wrote. The agent wrote it — it has the content
                // in its context already, and injecting it again would say the same
                // thing twice. The next conversation (`/new`) starts from the file on
                // disk, which is where a change belongs — and so does the next
                // compaction, which rebuilds like a fresh session.
                // NOTE: no auto-compaction here any more. The agent compacts itself
                // when its context fills (`Agent::maybe_self_compact`), before each
                // request rather than only between turns — so it also protects a
                // long tool-calling turn, and it works identically with no UI
                // attached (headless, and every delegated sub-agent). A frontend
                // copy of the same threshold only re-compacted what the agent had
                // just compacted. `/compact` remains, as a deliberate user action.
                // The turn ended without draining what was queued (the model
                // answered instead of calling a tool), or with a `/compact` queued:
                // run what is due. Messages queued before the `/compact` get their
                // turn first (a compaction must see the whole conversation); the
                // ones after it wait for it.
                self.run_due_input();
            }
            TurnMsg::MessagingStarted(published, provisional, result) => {
                self.on_messaging_started(published, provisional, result);
            }
            TurnMsg::MessagingRefreshed(runtime, published, provisional, result) => {
                self.on_messaging_refreshed(runtime, published, provisional, result);
            }
            TurnMsg::PeerReady | TurnMsg::MainMessageReady | TurnMsg::MessagingRetry => {}
            TurnMsg::FileIndex(cwd, files) => {
                self.file_index = files;
                self.bump_completion_generation();
                self.file_index_building = false;
                if self.file_index_dirty {
                    // A filesystem change landed while the walk was running —
                    // this freshly built list is already stale. Keep the cache
                    // invalidated; the next `@` keystroke builds again.
                    self.file_index_dirty = false;
                    self.file_index_cwd = None;
                } else {
                    self.file_index_cwd = Some(cwd);
                }
            }
            TurnMsg::FileIndexDirty => self.on_file_index_dirty(),
            TurnMsg::FileWatchEvents(paths) => {
                self.on_file_index_dirty();
                self.file_watch.record_paths(paths, Instant::now());
            }
            TurnMsg::FileWatcherReady {
                generation,
                watcher,
            } => {
                if generation == self.file_watcher_generation {
                    self.file_watcher = Some(*watcher);
                }
            }
            TurnMsg::McpConnected(generation, notices) => {
                if generation != self.agent_generation {
                    // The servers of a replaced agent.
                } else if self.auto_resume_pending() || self.adoption_switch.is_some() {
                    self.deferred_mcp_notices.extend(notices);
                } else {
                    self.apply_mcp_connect_notices(notices);
                }
            }
            TurnMsg::ExtensionsDiscovered {
                generation,
                commands,
                skills,
            } => {
                if generation == self.extensions_generation {
                    self.commands = commands;
                    self.skills = skills;
                    self.bump_completion_generation();
                }
            }
            TurnMsg::AutoResumeLoaded { generation, loaded } => {
                if generation != self.auto_resume_generation {
                    drop(loaded);
                    return;
                }
                self.auto_resume_in_flight = false;
                if self.running() || self.state().id.is_some() || !self.state().messages.is_empty()
                {
                    drop(loaded);
                    self.run_deferred_startup_work();
                    return;
                }
                if let Some(loaded) = loaded {
                    let (id, session, lock, backfill) = *loaded;
                    self.adopt_auto_resume(id, session, lock, backfill);
                }
                self.run_deferred_startup_work();
            }
            TurnMsg::TranscriptBackfill {
                generation,
                session_id,
                mut older_entries,
            } => {
                if generation != self.transcript_backfill_generation
                    || self.state().id.as_deref() != Some(session_id.as_str())
                    || older_entries.is_empty()
                {
                    return;
                }
                hrdr_agent::settle_restored_entries(&mut older_entries);
                for entry in &mut older_entries {
                    entry.refresh_hash();
                }
                let tail_len = self.panes.main().transcript().len();
                self.panes.main_mut().prepend_transcript(older_entries);
                // Re-apply the scrollback cap: prepending the whole durable
                // history would otherwise hold every entry in memory. This
                // keeps the newest entries — the tail and the newest backfill
                // ahead of it — and the intro block.
                self.prune_scrollback();
                let prepended_len = self
                    .panes
                    .main()
                    .transcript()
                    .len()
                    .saturating_sub(tail_len);
                // `scroll_offset` is measured from the bottom, so prepending older
                // history above the viewport keeps the exact same visible lines
                // in view with zero jump. Only entry-index click/jump targets on
                // the main pane shift by `prepended_len` — the prepended entries
                // that survived the cap. A prune that evicted old tail entries
                // cleared them already.
                if self.panes.active().is_main() {
                    self.tool_hits.clear();
                    self.row_hits.clear();
                    self.pending_scroll_entry = self
                        .pending_scroll_entry
                        .map(|target| target.shifted(prepended_len));
                    self.skip_scroll_growth_pin = true;
                }
                self.invalidate_transcript_view();
            }
            TurnMsg::SaveDone { seq, result } => {
                self.on_save_done(seq, result);
            }
            TurnMsg::Identity(id, reference, base_url, window, report) => {
                // The agent has taken it; the chrome may now say so.
                self.update_chrome(id, |s| s.model = reference);
                if let Some(url) = base_url {
                    self.update_chrome(id, |s| s.base_url = url);
                }
                self.set_pane_context_window(id, window);
                // The endpoint changed, so its quota did too: clearing both
                // reports beside the window is what keeps a pane from going on
                // reporting the account it just left (Anthropic's rate limits,
                // a ChatGPT plan's windows) — and from keeping a fresh report
                // the switch's compaction may have stamped on the way through.
                self.update_chrome(id, |s| {
                    s.usage.rate_limits = None;
                    s.usage.quota = None;
                });
                if let Some(report) = report {
                    self.update_chrome(id, |s| s.usage.set_last(Some((report.context_after, 0))));
                }
                if id == hrdr_app::PaneId::MAIN {
                    self.sync_hub_registration();
                }
            }
            TurnMsg::ContextWindow(generation, id, model, tokens) => {
                if generation != self.agent_generation {
                    // The answer about a replaced agent: ask for the one here.
                    // Nothing is sent when a window is already known.
                    self.spawn_context_probe();
                    return;
                }
                // The endpoint was probed; honor its advertised max (drives
                // "X of Y" + the auto-compaction trigger) for the agent that was
                // probed — but only while it is still on the model that was asked
                // about. A startup auto-resume can swap a saved session (and its
                // model and window) in while the probe for the launch model is in
                // flight, and the late answer must not shrink the resumed window.
                //
                // A pane with no agent behind it — a run restored from a saved
                // session — has nothing to hand it to, and its chrome is the saved
                // record's: the probe's answer would describe a conversation that
                // no longer exists.
                let Some(agent) = self.agent_for(id) else {
                    return;
                };
                self.update_chrome(id, |s| {
                    if s.model == model {
                        s.usage.context_window = Some(tokens);
                    }
                });
                // Hand it to that agent as well. The probe is the only place this
                // figure exists, and keeping it in frontend state is what left the
                // agent unable to tell how full it was — so it could never compact
                // itself, and nor could any sub-agent that inherited from it.
                tokio::spawn(async move {
                    let mut a = agent.lock().await;
                    if *a.model_ref() == model {
                        a.set_context_window(Some(tokens));
                    }
                });
            }
            TurnMsg::BrowserLogin(outcome) => self.on_browser_login(outcome),
            TurnMsg::ChatGpt(event) => self.on_chatgpt_event(event),
            TurnMsg::ModelCatalog {
                generation,
                models,
                source,
                warning,
            } => self.apply_catalog_result(generation, models, source, warning),
            TurnMsg::AcpModelCatalog {
                generation,
                discovered,
                warning,
            } => self.apply_acp_catalog_result(generation, discovered, warning),
            TurnMsg::ProviderModelsRefreshed => self.rebuild_model_selector_choices(),
            TurnMsg::ConfigChanged => {
                // One ping for hrdr's own config and hudr's files alike:
                // hudr's renderer loads its config again on the next frame,
                // while hrdr's config is reloaded only when its own stamp
                // moved. The notice history stands — an automatic event says
                // nothing again, `/reload` does.
                self.hudr_bar.invalidate();
                self.maybe_reload_config();
            }
            TurnMsg::Rebirth(request) => {
                self.pending_rebirth_request = Some(*request);
            }
            TurnMsg::StatusLine(generation, result) => {
                // A failure the reader has not been told about becomes a notice:
                // a command that quietly paints nothing would otherwise look
                // like one that is simply not configured.
                if let Some(reason) = self.status_line.on_result(generation, result) {
                    self.system(reason);
                }
            }
            TurnMsg::Compacted {
                agent_generation,
                pane,
                generation,
                answered,
                result: res,
            } => {
                let Some(latest) = self.settle_compaction(pane, generation) else {
                    return;
                };
                if agent_generation != self.agent_generation {
                    // Of a replaced agent's sub-agent. Only the slot was still
                    // held, and what waited for it runs now.
                    self.run_due_input();
                    self.sync_hub_registration();
                    return;
                }
                self.note_idle_nudge_activity();
                if latest {
                    self.registry.end_turn(pane.key());
                }
                // The gauge's reading described the pre-compaction history.
                // When the pass actually shrank it, swap in the report's
                // post-compaction estimate so the bar shows how much room the
                // summary bought — clearing it to zero claimed the context was
                // empty. A no-op compaction leaves the reading alone: nothing
                // changed, so it is still accurate. Through `update_chrome`,
                // so it lands on the compacted agent's registry entry — which
                // is what every pane, main included, is rebuilt from each
                // frame; a write to the pane alone was undone at the next draw.
                if latest
                    && let Ok(report) = &res
                    && report.shrank()
                {
                    self.update_chrome(pane, |s| s.usage.set_last(Some((report.context_after, 0))));
                }
                if answered && pane == hrdr_app::PaneId::MAIN {
                    self.note_model_answered();
                }
                // Without an agent, the pass was of the session that was left.
                if self.agent_for(pane).is_some() {
                    self.push_entry(Entry::system(hrdr_app::compaction_message(&res)));
                    if res.is_ok() {
                        self.autosave();
                    }
                    self.scroll_offset = 0;
                }
                // Resume any queued work now that the context is compact: the
                // messages that waited for it, or another `/compact` typed while
                // this one ran. Not beside a turn that took the slot meanwhile,
                // which does it when it ends.
                self.run_due_input();
                self.sync_hub_registration();
            }
            TurnMsg::CacheExpiryCompacted { generation, report } => {
                let Some(latest) = self.settle_compaction(hrdr_app::PaneId::MAIN, generation)
                else {
                    return;
                };
                self.note_idle_nudge_activity();
                if latest {
                    self.registry.end_turn(hrdr_agent::MAIN_KEY);
                }
                if let Some(report) = report {
                    if report.shrank() {
                        self.update_chrome(hrdr_app::PaneId::MAIN, |s| {
                            s.usage.set_last(Some((report.context_after, 0)))
                        });
                    }
                    // The agent already emitted its Notice; the transcript
                    // renders it, and the summary is what must survive a resume.
                    self.autosave();
                }
                // A message or a `/compact` sent while the idle pass ran was
                // queued behind it (the pass marks the agent running); it runs
                // now, as after any other compaction.
                self.run_due_input();
                self.sync_hub_registration();
            }
        }
    }

    /// The compaction that ran as turn `generation` of `pane`'s agent is over: free
    /// the slot if it still holds it. `Some` of whether it is that agent's latest
    /// turn: a steer can have woken a sub-agent meanwhile, and a `/resume` can have
    /// removed it. `None` when it is neither, so that the end says nothing.
    fn settle_compaction(&mut self, pane: hrdr_app::PaneId, generation: u64) -> Option<bool> {
        let held = self.compaction_turn == Some((pane, generation));
        if held {
            self.compaction_turn = None;
            self.turn_handle = None;
            self.cancel_armed = false;
        }
        let latest = generation == self.registry.turn_generation(pane.key());
        (held || latest).then_some(latest)
    }

    /// Handle one of the **main agent's** events.
    ///
    /// The transcript is not built here. It is built by replaying the agent's own
    /// record ([`hrdr_app::PaneSet::sync`]) — the same way a sub-agent's is, by the
    /// same reducer, from the same kind of record. There is one implementation of
    /// "what does this event do to a conversation", and it does not live in a
    /// frontend.
    ///
    /// What is left here is what is genuinely the terminal's: writing the session
    /// file, and the wall-clock it holds for a reasoning block's duration.
    pub(super) fn apply_event(&mut self, ev: impl Into<hrdr_agent::StampedEvent>) {
        let ev = ev.into();
        self.forward_agent_event_to_hub(ev.event());
        // The agent already emits a steered message in the form the user typed it:
        // the queue carries both, so nothing here has to pair them up.
        // Mid-turn durability: the agent committed a round and sent its history.
        if let AgentEvent::History(messages) = ev.event() {
            self.persist_mid_turn(messages);
        }
        // One per answered request, so a turn that fails later has met a provider
        // that was back.
        if matches!(ev.event(), AgentEvent::Usage { .. }) {
            self.note_model_answered();
        }
        // The event is already recorded on the agent's own entry — its transcript,
        // its counters and its turn clock — by the turn that produced it
        // (`AgentRegistry::start_turn`), for every agent alike. Nothing is folded
        // here; this wake-up only brings the panes up to date with that record.
        self.sync_panes();
        if matches!(ev.event(), AgentEvent::Quota(_)) {
            self.on_refusal_quota();
        }
        // The event's own wall-clock `at_ms` stamp is separate from the
        // monotonic `Instant` the file watcher takes here from the UI loop.
        let changes = track_watched_tool_event(
            &mut self.file_watch,
            hrdr_app::PaneId::MAIN,
            ev.event(),
            Instant::now(),
        );
        self.emit_watched_file_changes(changes);
    }
}
