//! `TuiHost`, the TUI's `CommandHost` for the shared slash-command dispatcher.

use super::*;
use crate::theme::Theme;
use hrdr_app::CommandHost;

/// Keys listed in `/help` under the input discipline's own hint. One line per
/// place the key acts: composing, the drafts and clipboard, stopping, reading
/// the transcript, and the mouse. The engine's own keys come first, from
/// [`hrdr_editor::EditorEngine::keybind_hint`], so vim and plain mode each
/// advertise their own.
const HELP_TIPS: &str = "  @path attaches a file · Up/Down recalls history\n  Ctrl+S stashes the draft (pops on an empty box)\n  Ctrl+C stashes it too · Ctrl+] pastes the clipboard · Ctrl+L redraws\n  Esc Esc stops the turn · Ctrl+Q quits at once\n  F3 lists background commands · !cmd runs a shell command\n  PgUp/PgDn scrolls · Home/End jumps · End follows new output\n  Shift+Up/Down jumps between user messages\n  click a tool block to expand it\n  click a sub-agent to jump to its agent call";

/// The TUI's [`hrdr_app::CommandHost`] — a thin adapter over `App` so the shared
/// slash-command dispatcher can drive it. Commands with a richer TUI rendering
/// stay in [`App::handle_slash`] and never reach here.
pub(in crate::app) struct TuiHost<'a> {
    pub(in crate::app) app: &'a mut super::App,
    /// True while a remote hub command drives the shared slash dispatcher:
    /// composer/attachment-mutating commands are refused instead of touching
    /// the local draft.
    pub(in crate::app) from_hub: bool,
    /// Error captured by a hub-originated command for the hub acknowledgement.
    pub(in crate::app) hub_error: Option<String>,
}

impl TuiHost<'_> {
    /// Refuse a composer-editing command that came from the remote hub, recording
    /// the error for the command acknowledgement.
    fn refuse_hub_input(&mut self) -> bool {
        if !self.from_hub {
            return false;
        }
        self.hub_error.get_or_insert_with(|| {
            "this command is not available from the remote hub: it edits the local composer"
                .to_string()
        });
        true
    }

    /// Open the unfiltered `/model` picker for `choices`, queueing a background
    /// provider-list refresh first — even when the sync list is empty, which is
    /// exactly the cold-cache case the refresh is meant to fill. `chatgpt_ready`
    /// and `acp_ready` let the picker open with an empty sync list because those
    /// rows arrive asynchronously.
    pub(super) fn open_model_selector(
        &mut self,
        choices: Vec<hrdr_agent::ModelChoice>,
        chatgpt_ready: bool,
        acp_ready: bool,
    ) {
        self.app.spawn_provider_models_refresh();
        if choices.is_empty() && !chatgpt_ready && !acp_ready {
            self.error(
                "no models to choose from yet — refreshing provider model lists; configure a \
                 provider (or run a turn so the models.dev catalog is cached), then try /model \
                 again"
                    .to_string(),
            );
            return;
        }
        // A fresh generation for this picker session; a prior load's late result
        // is then rejected.
        self.app.model_gen = self.app.model_gen.wrapping_add(1);
        self.app.model_source = None;
        self.app.model_selector = Some(super::model_selector(choices));
        self.app.spawn_model_catalog_load(false);
        self.app.spawn_acp_model_probe();
    }

    /// The agent behind the pane on screen, refusing with the reason when there is
    /// none — a run **restored** from a saved session is view-only history, and a
    /// live agent can be released while it is being read.
    ///
    /// Every conversation-scoped command a frontend can reach from a focused pane
    /// goes through this: the agent you are looking at is the only one it may act
    /// on, so there is no fallback to substitute.
    fn agent_or_refuse(&mut self) -> Option<hrdr_agent::AgentHandle> {
        let agent = self.app.active_agent();
        if agent.is_none() {
            let notice = self.app.no_agent_notice();
            self.error(notice);
        }
        agent
    }
}

impl hrdr_app::CommandHost for TuiHost<'_> {
    fn info(&mut self, line: String) {
        // A command's status line (a setting change, a toggle, a usage hint)
        // is transient session chrome: it goes to the toast stack, not the
        // transcript — the transcript belongs to the conversation.
        self.app.toasts.info(line);
    }
    fn error(&mut self, line: String) {
        if self.from_hub {
            self.hub_error.get_or_insert(line.clone());
        }
        self.app.toasts.info(line);
    }
    fn is_hub_origin(&self) -> bool {
        self.from_hub
    }
    fn popup(&mut self, text: String) {
        // A slash command's data output (`/status`, `/cost`, `/help`, …)
        // renders in an Esc-dismissible popup instead of the transcript.
        self.app.popup = Some(crate::app::NoticePopup::new(text));
    }
    fn line_poster(&self) -> Box<dyn Fn(hrdr_app::LineKind, String) + Send> {
        let tx = self.app.tx.clone();
        Box::new(move |kind, line| {
            let msg = match kind {
                hrdr_app::LineKind::Diff => TurnMsg::Diff(line),
                hrdr_app::LineKind::System => TurnMsg::System(line),
                hrdr_app::LineKind::Popup => TurnMsg::Popup(line),
            };
            // Sync poster callback — can't await; these are one-shot command
            // results into an otherwise-idle channel, so `try_send` is enough.
            let _ = tx.try_send(msg);
        })
    }
    fn identity_poster(
        &self,
        pane: hrdr_app::PaneId,
    ) -> Box<
        dyn Fn(
                hrdr_agent::ModelRef,
                Option<String>,
                Option<u32>,
                Option<hrdr_agent::CompactionReport>,
            ) + Send,
    > {
        let tx = self.app.tx.clone();
        // Bind the pane *now*, when the command is issued: the switch lands
        // later, and the identity belongs to the agent that was switched, not to
        // whatever the reader happens to be looking at when it arrives.
        Box::new(move |reference, base_url, window, report| {
            let _ = tx.try_send(TurnMsg::Identity(pane, reference, base_url, window, report));
        })
    }
    fn agent_event_poster(
        &self,
        pane: hrdr_app::PaneId,
    ) -> Box<dyn Fn(hrdr_agent::AgentEvent) + Send + Sync> {
        let tx = self.app.tx.clone();
        Box::new(move |event| {
            let _ = tx.try_send(TurnMsg::SwitchEvent(pane, event));
        })
    }
    fn switch_completion_poster(
        &self,
        pane: hrdr_app::PaneId,
    ) -> Box<dyn Fn(hrdr_app::SwitchCompletion) + Send + Sync> {
        let tx = self.app.tx.clone();
        let token = self.app.switch_tokens.fetch_add(1, Ordering::Relaxed) + 1;
        self.app.switches_in_flight.fetch_add(1, Ordering::Relaxed);
        Box::new(move |completion| {
            let msg = TurnMsg::SwitchComplete(pane, token, completion);
            // Fast path: the queue usually has room. A full queue must DELAY the
            // completion, never lose it — `SwitchComplete` is the only thing that
            // releases a launch message held behind the picker, so dropping it
            // leaves the user's words waiting behind a switch that already landed.
            let msg = match tx.try_send(msg) {
                Ok(()) => return,
                Err(err) => err.into_inner(),
            };
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let tx = tx.clone();
                handle.spawn(async move {
                    let _ = tx.send(msg).await;
                });
            }
        })
    }
    fn agent(&self) -> Option<hrdr_agent::AgentHandle> {
        // Commands act on the agent you are looking at — the same rule as the
        // input box. A sub-agent is an agent: `/compact`, `/tools`, `/prompt`,
        // `/status`, `/doctor` and friends all mean *this conversation*.
        //
        // `None` is a pane with nothing behind it — a run restored from a saved
        // session. The shared dispatcher refuses a conversation-scoped command
        // there, because the session's own agent is a different conversation.
        self.app.active_agent()
    }
    fn agent_pane(&self) -> hrdr_app::PaneId {
        self.app.panes.active()
    }

    fn no_agent_notice(&self) -> String {
        // A restored (view-only) pane and one whose agent was released are
        // different reasons for the same absence; the app knows which it is.
        self.app.no_agent_notice()
    }

    fn cwd(&self) -> std::path::PathBuf {
        self.app.tools_cwd()
    }
    fn viewing_sub_agent(&self) -> bool {
        self.app.panes.active() != hrdr_app::PaneId::MAIN
    }
    fn unix_style_paths(&self) -> bool {
        self.app.unix_style_paths()
    }
    fn sessions(&self) -> hrdr_agent::SessionStore {
        self.app.sessions.clone()
    }
    fn project_instructions(&self) -> hrdr_agent::ProjectInstructions {
        self.app.project_instructions
    }
    // Chrome — model, provider, endpoint, context window — belongs to whichever
    // agent is on screen, and is read back from it. `/model` on a sub-agent's view
    // switches *that* agent's model, and the status bar (which reads the active
    // pane) shows it, because they are the same piece of state.
    fn base_url(&self) -> String {
        self.app.panes.active_pane().state().base_url.clone()
    }
    fn model_ref(&self) -> hrdr_agent::ModelRef {
        self.app.active_model_ref()
    }
    fn set_model_ref(&mut self, reference: hrdr_agent::ModelRef) {
        // Chrome describes the agent on screen. A pane with no agent behind it —
        // a run restored from a saved session — shows the identity its record
        // carries, which nothing here may overwrite.
        if self.agent_or_refuse().is_none() {
            return;
        }
        self.app.set_active_model_ref(reference);
        self.app.sync_hub_registration();
    }
    fn tool_expansion_on(&self) -> bool {
        self.app.verbose
    }
    fn thinking(&self) -> bool {
        self.app.thinking
    }
    fn clear_conversation(&mut self) {
        if self.from_hub {
            self.app.clear_all_with(false);
        } else {
            self.app.clear_all();
        }
    }
    fn session_id(&self) -> Option<String> {
        self.app.state().id.clone()
    }
    fn set_session_label(&mut self, name: String) {
        {
            let st = self.app.state_mut();
            st.name = name;
            // The user named this session explicitly (`/rename` or `/new <name>`), so
            // retention must never purge it. The auto-name path does not come through
            // here, so it stays `named_by_user == false`.
            st.named_by_user = true;
        }
        let mut cell = self
            .app
            .session_name
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cell.named_by_user = true;
        // A rename the model asked for is moot once the user names the session.
        cell.pending = None;
        // A deferred `/clear` reset that captured the old generation must not
        // undo this pin.
        cell.generation = cell.generation.wrapping_add(1);
        drop(cell);
        self.app.sync_hub_registration();
    }
    fn autosave(&mut self) {
        self.app.autosave();
    }
    fn resume(&mut self, id: String, session: hrdr_app::Session) {
        // `resolve_session` already located + loaded the file (unlocked); take
        // its open-lock now via the same locked path the picker uses. The loaded
        // copy is discarded — `resume_locked_path` re-loads under the lock so we
        // never adopt a session we couldn't own.
        let path = self.app.sessions.session_json(&session.state.cwd, &id);
        if self.from_hub {
            if let Err(error) = self.app.resume_locked_path_origin(id, &path, true) {
                self.hub_error.get_or_insert(error);
            }
        } else {
            self.app.resume_locked_path(id, &path);
        }
    }
    fn supports_command(&self, _cmd: &str) -> bool {
        true // the TUI implements the full registry
    }
    fn is_busy(&self) -> bool {
        self.app.turn_unsettled() || self.app.compacting()
    }
    fn send_prompt(&mut self, prompt: String, show_as_user: bool) {
        if show_as_user {
            if self.from_hub {
                if let Err(error) = self.app.send_main_ex(&prompt, false) {
                    self.hub_error.get_or_insert(error);
                }
            } else {
                self.app.send_main(&prompt);
            }
        } else {
            self.app.scroll_offset = 0;
            self.app.launch_hidden(prompt);
        }
    }
    /// Showing, pausing, resuming and clearing act on the *visible* pane's goal,
    /// while `/goal <text>` sets the main agent's and tells it — the asymmetry
    /// is deliberate: reading and clearing are views of what is on screen,
    /// while setting a goal is a conversation with the session's agent.
    ///
    /// Both read and change the goal under its own mutex, and neither blocks on
    /// the agent lock, so they work while a turn runs.
    fn goal(&self) -> Option<hrdr_agent::Goal> {
        let goal = self.app.panes.active_pane().goal.clone();
        let slot = goal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        slot.clone()
    }
    /// Only the main agent's goal is session state, so a change to it is saved;
    /// the save `try_lock`s the agent and is skipped mid-turn, which is fine
    /// because the turn-end autosave persists the already-changed goal.
    fn apply_goal(&mut self, op: hrdr_agent::GoalOp) -> hrdr_agent::GoalOutcome {
        let (goal, main) = if matches!(op, hrdr_agent::GoalOp::Set(_)) {
            (self.app.goal.clone(), true)
        } else {
            let main = self.app.panes.active() == hrdr_app::PaneId::MAIN;
            (self.app.panes.active_pane().goal.clone(), main)
        };
        let outcome = hrdr_agent::apply_goal_op(&goal, op);
        if outcome.changed() && main {
            self.autosave();
        }
        outcome
    }
    fn send_goal_note(&mut self, goal: String) -> Result<(), String> {
        self.app.scroll_offset = 0;
        self.app.send_goal_note(&goal)
    }
    fn set_input(&mut self, text: String) {
        if self.refuse_hub_input() {
            return;
        }
        self.app.editor.set_content(&text);
    }
    fn prepend_input(&mut self, text: String) {
        if self.refuse_hub_input() {
            return;
        }
        let existing = self.app.editor.content();
        self.app.editor.set_content(&format!("{text}{existing}"));
    }
    fn insert_input(&mut self, text: String) {
        if self.refuse_hub_input() {
            return;
        }
        self.app.editor.paste(&text);
    }
    fn read_clipboard(&self) -> Option<String> {
        hrdr_app::clipboard_read_text(&self.app.clipboard)
    }
    fn set_tool_expansion(&mut self, mode: hrdr_app::ExpandMode) -> String {
        self.app.apply_tool_expansion(mode)
    }
    fn set_thinking(&mut self, on: bool) -> String {
        self.app.apply_thinking(on)
    }
    fn start_compaction(&mut self, instructions: Option<String>) {
        self.app.spawn_compaction(instructions);
    }
    fn queue_compaction(&mut self, instructions: Option<String>) {
        self.app.queue_compaction(instructions);
    }

    fn persist_setting(&mut self, key: &str, value: hrdr_agent::ConfigValue) {
        // The TUI version also suppresses the config hot-reload it would cause.
        self.app.persist_setting(key, value);
    }
    fn effort(&self) -> Option<String> {
        self.app.panes.active_pane().effort.clone()
    }
    fn session_label(&self) -> Option<String> {
        Some(self.app.state().name.clone()).filter(|n| !n.is_empty())
    }
    // Usage reads the conversation on screen too: `/status` in a sub-agent's
    // view reports what *that* agent has used. Its tokens, cache and context
    // are its own; there is no session-wide token total to show instead, since
    // a delivered run's entry is pruned and a restored run's saved counts
    // would add twice.
    fn context_usage(&self) -> Option<(u32, u32)> {
        self.app.panes.active_pane().state().usage.last()
    }
    fn context_window(&self) -> Option<u32> {
        self.app.panes.active_pane().state().usage.context_window
    }
    fn session_tokens(&self) -> (usize, usize) {
        let u = &self.app.panes.active_pane().state().usage;
        (u.tokens_in, u.tokens_out)
    }
    fn session_cache(&self) -> Option<(f64, usize, usize)> {
        let u = &self.app.panes.active_pane().state().usage;
        Some((
            u.cache_hit_rate()?,
            u.cache_read_tokens,
            u.cache_write_tokens,
        ))
    }
    // The cost is the session's, whichever pane is focused: the main entry
    // carries the live total every agent adds to (`AgentRegistry::record`).
    fn session_cost(&self) -> f64 {
        self.app.panes.main().state().usage.cost_usd
    }
    fn session_cost_partial(&self) -> bool {
        self.app.panes.main().state().usage.cost_partial
    }
    fn set_effort(&mut self, label: Option<String>) {
        // Effort is the agent's; it publishes the change back into the chrome. A
        // pane with no agent behind it — a run restored from a saved session —
        // has no conversation to set it on. Process-scoped: queued behind a busy
        // lock in the user's order, so the next turn sees it.
        let Some(agent) = self.agent_or_refuse() else {
            return;
        };
        agent.mutate_process(move |a| a.set_effort(label));
    }
    fn cwd_changed(&mut self, new: &std::path::Path) {
        self.app.apply_cwd_view(new);
    }
    fn todo_ttl(&self) -> u64 {
        self.app.todo_ttl
    }
    fn statusbar_mode(&self) -> hrdr_app::StatusBarMode {
        self.app.statusbar_mode
    }
    fn set_statusbar_mode(&mut self, mode: hrdr_app::StatusBarMode) {
        self.app.statusbar_mode = mode;
    }
    fn set_theme(&mut self, path: Option<String>) {
        self.app.theme = Theme::load(path.as_deref(), self.app.color_depth);
        self.app.theme_spec = path;
        crate::ui::clear_transcript_cache();
        // An explicit `/theme <spec>` outranks following the model: stop it for
        // this session and say so.
        self.app.stop_following_model_theme();
    }
    fn unpersist_setting(&mut self, key: &str) {
        // The TUI version also suppresses the config hot-reload it would cause.
        self.app.unpersist_setting(key);
    }
    fn set_todo_ttl(&mut self, turns: u64) {
        self.app.todo_ttl = turns;
    }
    fn resolve_provider(&self, name: &str) -> Option<hrdr_agent::ResolvedProvider> {
        self.app.cfg.resolve_provider(name)
    }
    fn set_base_url(&mut self, url: String) {
        if self.agent_or_refuse().is_none() {
            return;
        }
        self.app.set_active_base_url(url);
    }
    fn set_context_window(&mut self, tokens: Option<u32>) {
        if tokens.is_some() {
            // The window describes the conversation on screen; a restored pane has
            // none, and its chrome is the saved record's.
            if self.agent_or_refuse().is_none() {
                return;
            }
            self.app.set_active_context_window(tokens);
        }
    }
    fn begin_login(&mut self) {
        // One from the hub must not leave a browser sign-in waiting unseen.
        self.app.close_login_modal();
        self.app.login_modal = Some(super::LoginModal::Providers(
            super::login_provider_selector(hrdr_app::login_provider_choices()),
        ));
    }
    fn begin_chatgpt_login(&mut self) {
        self.app.begin_chatgpt();
    }
    fn begin_logout(&mut self) {
        if self.from_hub {
            self.error("`/logout` is not available from the remote hub".to_string());
            return;
        }
        self.app.logout_chatgpt();
    }
    fn refresh_provider_models(&mut self, provider: &str) {
        self.app.spawn_provider_models_refresh_for(provider);
    }
    fn begin_command_selector(&mut self) {
        // `discover_commands` always returns hrdr's built-ins (`:commit`,
        // `:release`, `:review`) even in a cwd with no command files of its own,
        // so the list is never empty — no "no commands yet" fallback needed here.
        // Skills join them: one `:name` namespace, one picker.
        let cwd = std::path::PathBuf::from(self.app.current_cwd());
        let project = self.app.project_instructions;
        let commands = hrdr_app::discover_commands(&cwd, project).commands;
        let mut skills = hrdr_app::discover_skills(&cwd, project);
        // Same gate as the completion popup and the send path: a built-in skill
        // the agent's tool set cannot load is not offered in the picker either.
        hrdr_app::retain_skills_for_tools(&mut skills, &self.app.agent.skill_tool_names());
        let entries = hrdr_app::prompt_entries(&commands, &skills, self.app.unix_style_paths());
        self.app.command_selector = Some(super::command_selector(entries));
    }
    fn begin_model_selector(&mut self) {
        // `/model` switches the conversation on screen, and a run restored from a
        // saved session has none: refuse before opening a picker whose pick would
        // have to be thrown away.
        if self.agent_or_refuse().is_none() {
            return;
        }
        self.app.model_chatgpt.clear();
        self.app.model_filter_provider = None;
        let choices = self.app.build_model_choices();
        // A ChatGPT (Codex) OAuth login or an ACP provider contributes rows
        // asynchronously (their models aren't in the sync catalog), so the
        // picker may open even when the sync list is empty — the async load
        // fills it.
        let chatgpt_ready = self.app.on_chatgpt_oauth();
        let acp_ready = !self.app.cfg.acp_server_specs().is_empty();
        self.open_model_selector(choices, chatgpt_ready, acp_ready);
    }
    /// The picker, restricted to one provider's models — what `/login <provider>`
    /// opens when the provider declares no model and none was ever used on it.
    /// Naming a provider is a question ("which of its models?"), and this is the
    /// UI asking it, rather than reporting an error the user can't act on.
    fn begin_model_selector_for(&mut self, provider: &str) {
        // Same rule as `begin_model_selector`: no agent on screen, no picker.
        if self.agent_or_refuse().is_none() {
            return;
        }
        let name = hrdr_agent::ProviderName::new(provider);
        self.app.model_chatgpt.clear();
        self.app.model_filter_provider = Some(name.clone());
        let choices = self.app.build_model_choices();
        let acp_provider = self.app.cfg.resolve_acp_provider(name.as_str()).is_some();
        // No rows for it (a provider the catalog doesn't cover, before its first
        // turn caches one) → the unfiltered picker is still better than nothing.
        if choices.is_empty() && !acp_provider {
            self.begin_model_selector();
            return;
        }
        // Queue the refresh before opening the picker; the empty-choice fallback
        // above delegates to `begin_model_selector`, which queues it too.
        self.app.spawn_provider_models_refresh();
        self.app.model_gen = self.app.model_gen.wrapping_add(1);
        self.app.model_source = None;
        self.app.model_selector = Some(super::model_selector(choices));
        self.app.spawn_model_catalog_load(true);
        self.app.spawn_acp_model_probe();
    }
    fn begin_session_selector(&mut self) {
        // Every directory's sessions, newest first — the cwd column tells them
        // apart, and the fuzzy filter narrows by it too.
        let sessions = hrdr_app::list_sessions_in(&self.app.sessions, self.app.unix_style_paths());
        if sessions.is_empty() {
            self.error(format!(
                "no saved sessions yet in {}",
                hrdr_tools::display_path(self.app.sessions.root(), self.app.unix_style_paths())
            ));
            return;
        }
        self.app.session_selector = Some(super::session_selector(sessions));
        // A fresh listing must never be hidden behind the previous open's
        // cached rows (the memo is keyed by filter + width only).
        self.app.session_rows = None;
    }
    fn begin_effort_selector(&mut self) {
        // Effort belongs to the conversation on screen; a restored transcript has
        // none to set it on.
        if self.agent_or_refuse().is_none() {
            return;
        }
        let reference = self.app.state().model.clone();
        let choices =
            hrdr_app::effort_choices(Some(reference.provider().as_str()), reference.model());
        self.app.effort_selector = Some(super::effort_selector(choices));
    }
    fn begin_theme_selector(&mut self) {
        self.app.theme_selector = Some(super::theme_selector(hrdr_app::theme_choices(
            self.app.unix_style_paths(),
        )));
    }
    fn help_tips(&self) -> Option<String> {
        // The footer no longer repeats these, so `/help` is where they live.
        Some(format!(
            "Keys:\n  {}\n{HELP_TIPS}",
            self.app.editor.keybind_hint()
        ))
    }
}
