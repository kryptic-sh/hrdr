//! Slash-command dispatch and the individual command handlers.

mod host;
mod login;
mod model_catalog;
mod pickers;
mod popup;
mod usage_view;

use super::*;
use hrdr_app::{
    is_known_command,
    resolve_alias,
};

pub(super) use host::TuiHost;

impl super::App {
    /// Dispatch a known slash command. Returns `true` if it was a recognized
    /// command (and thus shouldn't be sent to the model); unknown `/…` input
    /// returns `false` so it goes to the model (e.g. a literal path).
    pub(super) fn handle_slash(&mut self, input: &str) -> bool {
        self.handle_slash_origin(input, false).unwrap_or(true)
    }

    /// Dispatch a slash command from the authenticated hub. Returns an error for
    /// commands that would mutate the local composer or fail to launch/queue.
    pub(super) fn handle_hub_slash(&mut self, input: &str) -> Result<bool, String> {
        self.handle_slash_origin(input, true)
    }

    fn handle_slash_origin(&mut self, input: &str, from_hub: bool) -> Result<bool, String> {
        let Some(rest) = input.strip_prefix('/') else {
            return Ok(false);
        };
        let mut parts = rest.splitn(2, char::is_whitespace);
        // Canonical, case-folded name; the argument keeps its own case.
        let cmd = resolve_alias(parts.next().unwrap_or(""));
        let arg = parts.next().unwrap_or("").trim();
        if from_hub && cmd == "paste" {
            return Err(
                "`/paste` is not available from the remote hub: it edits the local composer"
                    .to_string(),
            );
        }
        // As in `hrdr_app::dispatch`: no arm runs under a name the registry lacks.
        if !is_known_command(&cmd) {
            return Ok(false);
        }
        // Commands with a richer TUI rendering or that touch terminal-only state
        // are handled here; everything else falls through to the shared
        // `hrdr_app` dispatcher (so every frontend runs one implementation).
        match cmd.as_str() {
            "reload" => self.reload_cmd(),
            "find" => self.find_cmd(arg),
            "next" => self.find_cycle(true),
            "prev" => self.find_cycle(false),
            // The shared dispatcher knows nothing about the registry, and an
            // unknown name there returns `false` — which would turn the input into
            // a model turn. The background list is a frontend view of state the
            // frontend holds, so it is handled here.
            "background" => self.background_cmd_origin(arg, from_hub)?,
            // The diagnostics ring lives in `hrdr-app`, but the page it opens is
            // the TUI's notice popup, so the command is handled here like
            // `/background`.
            "errors" => self.errors_cmd(),
            "usage" => self.usage_cmd(),
            "mode" => self.mode_cmd_origin(arg, from_hub)?,
            "acp" => self.acp_cmd_origin(arg, from_hub)?,
            "remote-control" => self.remote_control_cmd_origin(arg, from_hub)?,
            // help, clear, model, tools, diff, rename, thinking,
            // sessions, resume, export → shared dispatcher (TuiHost overrides
            // route /diff to the colored EntryKind::Diff rendering).
            _ => {
                let mut host = TuiHost {
                    app: self,
                    from_hub,
                    hub_error: None,
                };
                let handled = hrdr_app::dispatch(&mut host, input);
                let error = host.hub_error.take();
                drop(host);
                if let Some(error) = error {
                    return Err(error);
                }
                return Ok(handled);
            }
        }
        Ok(true)
    }

    /// `/background`: bare opens the interactive list of detached commands across
    /// the session (main + sub-agents); an id opens that command's live detail
    /// popup (the same view a panel row click or `Enter` in the list opens). An
    /// id matching nothing — or a bare call with an empty session — says so in a
    /// toast rather than opening an empty popup.
    pub(super) fn background_cmd(&mut self, arg: &str) {
        let _ = self.background_cmd_origin(arg, false);
    }

    fn background_cmd_origin(&mut self, arg: &str, from_hub: bool) -> Result<(), String> {
        let sources = self.background_task_sources();
        if arg.is_empty() {
            let entries = hrdr_app::command_tasks_across(&sources);
            if entries.is_empty() {
                // `background_list_text_entries` owns the empty-list line, so
                // the toast and the popup cannot drift.
                self.toasts
                    .info(hrdr_app::background_list_text_entries(&entries));
            } else {
                let items = entries
                    .iter()
                    .map(|e| (e.task.id, e.owner.clone()))
                    .collect();
                self.popup = Some(NoticePopup::background_list(
                    hrdr_app::background_list_text_entries(&entries),
                    items,
                ));
            }
            return Ok(());
        }
        let trimmed = arg.trim();
        let (owner_filter, id_part) = match trimmed.rsplit_once('/') {
            Some((owner, id)) if !owner.trim().is_empty() => (Some(Some(owner.trim())), id.trim()),
            _ => (None, trimmed),
        };
        let id = id_part.trim_start_matches('#').parse::<u64>();
        match id
            .ok()
            .and_then(|id| hrdr_app::background_command_across(&sources, id, owner_filter))
        {
            Some(entry) => {
                let text = hrdr_app::background_detail_text_with_owner(
                    &entry.task,
                    entry.owner.as_deref(),
                );
                self.popup = Some(NoticePopup::background_detail(
                    text,
                    entry.task.id,
                    entry.owner,
                    false,
                ));
                Ok(())
            }
            None => {
                let message = format!("no background command '{arg}'");
                if from_hub {
                    return Err(message);
                }
                self.toasts.info(message);
                Ok(())
            }
        }
    }

    /// `/errors` (alias `/log`): the process's recent warnings and errors in the
    /// same notice page as the other data commands. Opening it acknowledges them,
    /// so the unseen-warning toast does not repeat — but only the records it
    /// lists: a record that arrives between the snapshot and here stays unseen
    /// for the next toast instead of being swallowed unshown.
    pub(super) fn errors_cmd(&mut self) {
        let records = hrdr_app::error_log::global().snapshot();
        self.errors_seen = records.last().map_or(self.errors_seen, |record| record.id);
        self.popup = Some(NoticePopup::new(hrdr_app::error_log::records_text(
            &records,
            hrdr_app::error_log::opened_log(),
        )));
    }

    /// `/mode [mode_id]`: list available ACP modes (marking the active one) or
    /// switch the active ACP session mode via `session/set_mode`.
    pub(super) fn mode_cmd_origin(&mut self, arg: &str, from_hub: bool) -> Result<(), String> {
        if !self.panes.active().is_main() {
            let message = "switch to the main pane to use /mode".to_string();
            if from_hub {
                return Err(message);
            }
            self.system(message);
            return Ok(());
        }
        if self.running() {
            let message =
                "wait for the current turn to finish before switching ACP mode".to_string();
            if from_hub {
                return Err(message);
            }
            self.toasts.warn(message);
            return Ok(());
        }
        let Some(agent_guard) = self.agent.try_lock() else {
            let message = "agent is busy — try again in a moment".to_string();
            if from_hub {
                return Err(message);
            }
            self.toasts.warn(message);
            return Ok(());
        };
        if !agent_guard.is_acp() {
            drop(agent_guard);
            let message = "`/mode` is only available when using an ACP provider".to_string();
            if from_hub {
                return Err(message);
            }
            self.system(message);
            return Ok(());
        }
        if arg.is_empty() {
            let modes = agent_guard.acp_modes();
            drop(agent_guard);
            match modes {
                None => {
                    self.system(
                        "no ACP modes advertised yet (send a message first to start the ACP session)"
                            .to_string(),
                    );
                }
                Some(state) if state.available_modes.is_empty() => {
                    if let Some(cur) = state.current_mode_id {
                        self.system(format!("ACP mode: {cur} (no other modes advertised)"));
                    } else {
                        self.system("no ACP modes advertised by this provider".to_string());
                    }
                }
                Some(state) => {
                    let mut lines = vec!["ACP modes (switch with /mode <id>):".to_string()];
                    for mode in &state.available_modes {
                        let active = state.current_mode_id.as_deref() == Some(mode.id.as_str());
                        let marker = if active { "*" } else { " " };
                        let mut line = format!("{marker} {}", mode.id);
                        if !mode.name.is_empty() && mode.name != mode.id {
                            line.push_str(&format!(" — {}", mode.name));
                        }
                        if let Some(desc) =
                            mode.description.as_deref().filter(|d| !d.trim().is_empty())
                        {
                            line.push_str(&format!(": {}", desc.trim()));
                        }
                        lines.push(line);
                    }
                    self.system(lines.join("\n"));
                }
            }
            return Ok(());
        }
        // Validate against the advertised modes before spawning the switch so
        // invalid modes fail the command result (and the hub ack) immediately.
        let mode_id = arg.trim();
        let validation = match agent_guard.acp_modes() {
            None => Err(
                "no active ACP session yet (send a message first to start the session)".to_string(),
            ),
            Some(state) => {
                if !state.available_modes.is_empty()
                    && !state.available_modes.iter().any(|mode| mode.id == mode_id)
                {
                    let available: Vec<&str> = state
                        .available_modes
                        .iter()
                        .map(|mode| mode.id.as_str())
                        .collect();
                    Err(format!(
                        "unknown ACP mode `{mode_id}` (available: {})",
                        available.join(", ")
                    ))
                } else {
                    Ok(())
                }
            }
        };
        if let Err(error) = validation {
            drop(agent_guard);
            if from_hub {
                return Err(error);
            }
            self.system(format!("failed to set ACP mode `{mode_id}`: {error}"));
            return Ok(());
        }
        drop(agent_guard);
        let mode_id = mode_id.to_string();
        let agent = self.agent.clone();
        let tx = self.tx.clone();
        let agent_generation = self.agent_generation;
        let generation = agent.conversation();
        tokio::spawn(async move {
            let result = {
                let mut a = agent.lock().await;
                if !agent.is_current_conversation(generation) {
                    return;
                }
                let result = a.set_acp_mode(&mode_id).await;
                if !agent.is_current_conversation(generation) {
                    return;
                }
                result
            };
            let msg = match result {
                Ok(()) => format!("ACP mode set to `{mode_id}`"),
                Err(err) => format!("failed to set ACP mode `{mode_id}`: {err}"),
            };
            let _ = tx.send(TurnMsg::AgentNote(agent_generation, msg)).await;
        });
        Ok(())
    }

    /// `/acp <command...>`: explicitly forward an ACP-native slash command as a
    /// turn prompt (or list advertised ACP commands when invoked bare).
    fn acp_cmd_origin(&mut self, arg: &str, from_hub: bool) -> Result<(), String> {
        if !self.panes.active().is_main() {
            let message = "switch to the main pane to use /acp".to_string();
            if from_hub {
                return Err(message);
            }
            self.system(message);
            return Ok(());
        }
        let (is_acp, available) = match self.agent.try_lock() {
            Some(agent) => (agent.is_acp(), agent.acp_available_commands()),
            None => {
                // While a turn is running the agent lock is held; allow queuing
                // an explicit `/acp <cmd>` only when non-empty.
                if arg.is_empty() {
                    let message = "agent is busy — try again in a moment".to_string();
                    if from_hub {
                        return Err(message);
                    }
                    self.toasts.warn(message);
                    return Ok(());
                }
                (true, Vec::new())
            }
        };
        if !is_acp {
            let message = "`/acp` is only available when using an ACP provider".to_string();
            if from_hub {
                return Err(message);
            }
            self.system(message);
            return Ok(());
        }
        if arg.is_empty() {
            if available.is_empty() {
                self.system(
                    "usage: /acp <command>  (forwards a slash command to the active ACP provider)"
                        .to_string(),
                );
            } else {
                let mut lines =
                    vec!["ACP commands (forward with /acp <cmd> or /<cmd>):".to_string()];
                for cmd in &available {
                    let name = cmd.name.trim_start_matches('/');
                    let mut line = format!("  /{name}");
                    if let Some(hint) = cmd
                        .input
                        .as_ref()
                        .and_then(|input| sanitized_acp_hint(&input.hint))
                    {
                        line.push(' ');
                        line.push_str(&hint);
                    }
                    if !cmd.description.trim().is_empty() {
                        line.push_str(&format!(" — {}", cmd.description.trim()));
                    }
                    lines.push(line);
                }
                self.system(lines.join("\n"));
            }
            return Ok(());
        }
        let forwarded = if arg.starts_with('/') {
            arg.to_string()
        } else {
            format!("/{arg}")
        };
        if from_hub {
            self.send_main_ex(&forwarded, false)
        } else {
            self.send_main(&forwarded);
            Ok(())
        }
    }

    /// Whether `first_token` (e.g. `"/plan"`) matches a slash command advertised
    /// by the active ACP session via `available_commands_update`.
    pub(super) fn is_acp_available_command(&self, first_token: &str) -> bool {
        let needle = first_token.trim_start_matches('/');
        if needle.is_empty() {
            return false;
        }
        let Some(agent) = self.agent.try_lock() else {
            return false;
        };
        if !agent.is_acp() {
            return false;
        }
        agent.acp_available_commands().iter().any(|cmd| {
            cmd.name
                .trim_start_matches('/')
                .eq_ignore_ascii_case(needle)
        })
    }

    /// Full reset — as if a fresh session just opened. `Agent::clear` drops
    /// history and re-reads `AGENTS.md`; this resets the view + interaction
    /// state. The shared `/clear` command emits the confirmation line.
    pub(super) fn clear_all(&mut self) {
        self.clear_all_with(true);
    }

    pub(super) fn clear_all_with(&mut self, restore_queued: bool) {
        self.cancel_pending_auto_resume();
        // Saved to the session being left, which nothing will try again.
        self.forget_failed_turns();
        self.transcript_backfill_generation = self.transcript_backfill_generation.wrapping_add(1);
        // A `/clear` replaces the conversation, so a peer message accepted for
        // it has nowhere to go — and its sender was told `Accepted`. Count the
        // exact peer envelopes drained here and report them after the
        // transcript reset, which wipes the cancel path's own notice.
        //
        // A running turn holds the agent mutex for its whole duration, so a
        // try_lock clear would silently no-op — and the turn's autosave would
        // then write the old history into a brand-new session. Cancel the turn
        // first, then clear through an awaited lock (the abort releases it at
        // the task's next yield).
        // Queued commands (`/compact`) belong to the conversation being replaced;
        // counted before the cancel or the drain below drops them, and reported
        // after the reset like the peers.
        let dropped_commands = self.queued_commands();
        let mut discarded_peers = if restore_queued {
            if self.running() || self.turn_handle.is_some() {
                self.cancel_turn()
            } else {
                0
            }
        } else if self.running() || self.turn_handle.is_some() {
            self.cancel_model_turn(false).peer_count
        } else {
            0
        };
        // The aborted turn may hold the agent a moment longer, which defers
        // `Agent::clear`: until then a watch's unread report would open a turn on
        // the emptied session. The file of the session left still names the
        // watch, so its next resume reports it.
        hrdr_tools::stop_repeating_watches(&self.background_tasks);
        // The same window: a finished `!command` would land in the new
        // conversation.
        self.discard_user_commands("it was started in the conversation you left");
        // `Agent::clear` re-reads `AGENTS.md` from disk: a *new* conversation starts
        // from what the project says now. (A *running* one is not re-seeded by a
        // turn's own bookkeeping — the agent that edited the file already has the
        // change in its context; compaction, which can fire before any request, and
        // a `/cwd` switch are what re-seed it.) Say so when it actually changed.
        // The cell reset a `/clear` performs must not undo a name the user (or
        // an adopted session) sets before a deferred reset lands: capture the
        // generation and reset only if it is unchanged.
        let generation = self
            .session_name
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .generation;
        let session_name = self.session_name.clone();
        let queued_name = self.session_name.clone();
        let queued_tx = self.tx.clone();
        let agent_generation = self.agent_generation;
        let reloaded = self
            .agent
            .clear_or_queue(
                move |a| {
                    a.clear();
                    // Reset the rename tool's cell without the generation guard:
                    // this branch runs on the UI thread with no await between
                    // capturing the generation and this reset, so nothing can pin
                    // the name in between. The queued branch below is where the
                    // guard matters.
                    let mut cell = session_name
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    cell.named_by_user = false;
                    cell.pending = None;
                    a.project_docs_changed()
                },
                move |a| {
                    a.clear();
                    {
                        let mut cell = queued_name
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if cell.generation == generation {
                            cell.named_by_user = false;
                            cell.pending = None;
                        }
                    }
                    if a.project_docs_changed()
                        && let Ok(handle) = tokio::runtime::Handle::try_current()
                    {
                        handle.spawn(async move {
                            let _ = queued_tx
                                .send(TurnMsg::AgentNote(
                                    agent_generation,
                                    hrdr_app::PROJECT_DOCS_RELOADED_MSG.to_string(),
                                ))
                                .await;
                        });
                    }
                },
            )
            .unwrap_or(false);
        self.clear_transcript();
        // `/clear` starts a new session, so it opens with the banner again.
        self.push_entry(Entry::header());
        if reloaded {
            self.push_entry(Entry::notice(hrdr_app::PROJECT_DOCS_RELOADED_MSG));
        }
        discarded_peers += self
            .registry
            .drain_pending(hrdr_agent::MAIN_KEY)
            .into_iter()
            .filter(|envelope| envelope.from.is_peer())
            .count();
        // The same mailbox the registry's entry drains, emptied here too so a
        // `/clear` before that entry exists still leaves nothing queued.
        while let Some(envelope) = self.mailbox.try_recv() {
            if envelope.from.is_peer() {
                discarded_peers += 1;
            }
        }
        if discarded_peers > 0 {
            self.system(format!(
                "Discarded {discarded_peers} queued peer message(s) whose senders were told they were accepted"
            ));
        }
        if dropped_commands > 0 {
            self.system(format!(
                "Dropped {dropped_commands} queued command(s) with the cleared conversation."
            ));
        }
        if let Ok(mut todos) = self.todos.lock() {
            todos.clear();
        }
        self.todo_turn = 0;
        self.todo_completed_at.clear();
        self.scroll_offset = 0;
        self.max_scroll = 0;
        // Reset the counters, but keep the probed context window: it describes
        // the model/endpoint, not the conversation.
        let window = self.state().usage.context_window;
        self.state_mut().usage = hrdr_app::SessionUsage {
            context_window: window,
            ..Default::default()
        };
        // The registry is what the main pane is rebuilt from, so the reset has to
        // land there too (`Agent::clear` zeroes the agent's own cost counter).
        self.publish_main_agent();
        self.keep_saves_of_left_session();
        // Detach: the next message starts a new session, on the hub as well —
        // the next conversation registers under a fresh hub id of its own.
        self.state_mut().id = None;
        self.state_mut().hub_id = None;
        self.state_mut().failed_turn = None;
        // A fresh session mints a fresh sub-agent dir, whose runs number from
        // `000-` again. The pointers of the session we just left (and the
        // registry's copies of them) must not survive into it, or an old run's
        // stem would be read as the new session's own.
        self.registry.clear_subagent_runs();
        self.state_mut().subagent_runs.clear();
        // The rows those pointers restored are the same session's history: a new
        // session must not show them beside its own runs.
        self.registry.clear_restored();
        // Release the current session's open-lock, unless a save of it took it along:
        // we no longer own it. The next message mints a fresh session and takes a
        // new open-lock with it.
        self.active_lock = None;
        // Drop a first-save reservation that no queued save took along: the
        // `.id.lock` would linger until it ages out as stale.
        self.pending_reservation = None;
        // Drop any armed fork offer — it referred to the session we're leaving.
        self.pending_fork = None;
        self.pending_jailed_resume = None;
        // Detach the sub-agent transcript dir with it — otherwise a `task`
        // spawned early in the next session (before its first autosave assigns
        // an id) would resolve this now-abandoned session's dir and misfile its
        // transcript there. Cleared to `None` = not persisted until the new id
        // lands, matching the documented pre-first-save behavior.
        if let Ok(mut cell) = self.subagent_dir.lock() {
            *cell = None;
        }
        // Detach the main agent's transcript writer for the same reason: the next
        // session mints a fresh id and `refresh_subagent_dir` opens its own jsonl.
        // Without this the new conversation would append onto the one we just left.
        self.registry.detach_transcript(hrdr_agent::MAIN_KEY);
        self.state_mut().name.clear();
        // A fresh conversation belongs to the current process's confinement: an
        // unjailed session clears `jailed`, a jailed one keeps it.
        self.state_mut().jailed = self.session_jailed();
        // A fresh session's name is auto-derived again: the user's pin belonged
        // to the session we just left, and the `rename_session` tool must be
        // able to rename the new one.
        self.state_mut().named_by_user = false;
        self.find = hrdr_app::FindState::default();
        self.pending_goto = None;
        self.login_modal = None;
        self.command_selector = None;
        self.verbose = false;
        self.sync_hub_registration();
        self.run_deferred_startup_work();
    }

    /// Apply a `/verbose` mode (shared dispatch parses the arg), returning the
    /// status line. `verbose` is the sticky all-on flag for tool results;
    /// per-entry expansion lives on the tool groups. Off turns `verbose` off
    /// and clears `tool_groups`, folding every grouped tool expansion back
    /// behind its summary; `open_entries` is left alone, so a described shell
    /// call the reader opened stays open (its command is hidden anyway once its
    /// group folds). Reasoning blocks are controlled separately by `/thinking`.
    pub(super) fn apply_tool_expansion(&mut self, mode: hrdr_app::ExpandMode) -> String {
        match mode {
            hrdr_app::ExpandMode::All => {
                self.verbose = true;
                hrdr_app::expand_msg::ALL.to_string()
            }
            hrdr_app::ExpandMode::Off => {
                self.verbose = false;
                self.tool_groups.clear();
                hrdr_app::expand_msg::OFF.to_string()
            }
        }
    }

    /// Apply a `/thinking` toggle (shared dispatch parses the arg), returning
    /// the status line. `thinking` is the sticky all-on flag for reasoning
    /// blocks; off folds the reader's opened thoughts (the reasoning ids in
    /// `open_entries`) back behind their summaries. A described shell call the
    /// reader opened is not reasoning state and stays open.
    pub(super) fn apply_thinking(&mut self, on: bool) -> String {
        self.thinking = on;
        if on {
            hrdr_app::thinking_msg::ON.to_string()
        } else {
            let reasoning: std::collections::HashSet<_> = std::iter::once(self.panes.main())
                .chain(self.panes.subs())
                .flat_map(|pane| pane.transcript().iter())
                .filter(|entry| matches!(entry.kind, EntryKind::Reasoning { .. }))
                .map(|entry| entry.id())
                .collect();
            self.open_entries.retain(|id| !reasoning.contains(id));
            hrdr_app::thinking_msg::OFF.to_string()
        }
    }

    /// `/reload` — re-read config (and rediscover commands), applying the runtime bits
    /// that can change live; keeps the current settings if the config is invalid.
    ///
    /// It does **not** re-seed `AGENTS.md` into a running conversation. Project docs
    /// are part of the system prompt this conversation was started with; replacing
    /// them underneath it means the model has been told two different things about
    /// the project in one context. A changed `AGENTS.md` is picked up by the next
    /// conversation (`/new`) or by the next compaction, which rebuilds the prompt
    /// like a fresh session.
    fn reload_cmd(&mut self) {
        self.apply_config_reload(true);
        let cwd = std::path::PathBuf::from(self.current_cwd());
        self.rediscover(&cwd);
    }

    /// `/find <text>` — search the transcript and jump to the next match
    /// (case-insensitive). No arg cycles to the next match of the current query;
    /// `/find clear` (or `off`/`discard`) drops the search + highlight.
    fn find_cmd(&mut self, arg: &str) {
        let mut st = std::mem::take(&mut self.find);
        let act = st.find(arg, |q| {
            hrdr_app::find_hits(self.panes.active_transcript(), q)
        });
        self.find = st;
        self.apply_find_action(act);
    }

    /// Cycle to the next (`forward`) or previous match of the active query,
    /// wrapping around; used by `/next` and `/prev`.
    fn find_cycle(&mut self, forward: bool) {
        let mut st = std::mem::take(&mut self.find);
        let act = st.cycle(forward, |q| {
            hrdr_app::find_hits(self.panes.active_transcript(), q)
        });
        self.find = st;
        self.apply_find_action(act);
    }

    /// Route a resolved find action to the TUI's scroll primitives.
    fn apply_find_action(&mut self, act: hrdr_app::FindAction) {
        match act {
            hrdr_app::FindAction::Info(line) => self.system(line),
            hrdr_app::FindAction::Jump { msg, line } => {
                self.pending_goto = Some(msg);
                self.system(line);
            }
        }
    }
    // These read *the conversation on screen*, like every other command.
}

/// One line of an ACP command's `input.hint`: control characters become spaces
/// and whitespace runs collapse, so a multi-line or escaped hint cannot break
/// the command list.
fn sanitized_acp_hint(hint: &str) -> Option<String> {
    let cleaned: String = hint
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    (!collapsed.is_empty()).then_some(collapsed)
}
