//! Building an `App`, the render-cache id, publishing the main agent, and what
//! a session starts and ends with: startup checks, deferred work, MCP, hooks.

use super::config_reload::{
    current_config_stamp,
    icon_mode_for,
};
use super::*;
use hrdr_editor::{
    PlainEngine,
    VimEngine,
};

fn fresh_render_cache_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.try_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
        next.checked_add(1)
    })
    .expect("TUI render cache ID exhausted")
}

impl App {
    #[cfg(test)]
    pub(crate) fn new(
        config: AgentConfig,
        ui: hrdr_app::UiConfig,
        logo: &'static str,
    ) -> Result<Self> {
        Self::new_with_explicit_model(config, ui, logo, false)
    }

    #[cfg(test)]
    pub(crate) fn new_with_explicit_model(
        config: AgentConfig,
        ui: hrdr_app::UiConfig,
        logo: &'static str,
        explicit_model: bool,
    ) -> Result<Self> {
        Self::new_with_options(
            config,
            ui,
            logo,
            explicit_model,
            false,
            super::e2e::test_clipboard,
        )
    }

    /// `make_clipboard` builds each clipboard the app owns (the field, and the
    /// vim host's when the vim engine is made) — the real one in production,
    /// a test's own empty mock in tests, so a test run never opens the
    /// machine's clipboard.
    pub(crate) fn new_with_options(
        mut config: AgentConfig,
        ui: hrdr_app::UiConfig,
        logo: &'static str,
        explicit_model: bool,
        defer_startup_io: bool,
        make_clipboard: impl Fn() -> Option<Clipboard>,
    ) -> Result<Self> {
        // A new app starts a distinct set of panes but shares this thread's render
        // caches with the prior instance (notably in in-process test/preview hosts).
        crate::ui::clear_transcript_cache();
        // The interactive TUI is the one frontend that can perform a rebirth;
        // its main agent gets the `rebirth` tool.
        config.rebirth = true;
        let identity = config.model.clone();
        // Compute the env-sourced-key warning while `config` is still whole
        // (it is consumed later building the agent); pushed into the transcript
        // below alongside the other startup notices.
        let env_auth_warning = {
            let prov = config.model.provider().as_str().to_string();
            config.resolve_provider(&prov).and_then(|p| {
                hrdr_agent::api_key_env_source(&p).map(|var| {
                    format!(
                        "⚠ using the API key from ${var} (environment) for '{prov}' — \
                         this overrides any /login credential"
                    )
                })
            })
        };
        let vim_mode = ui.vim_mode;
        let dir = display_dir_with_style(&config.cwd, config.unix_style_paths);
        let cwd_for_commands = config.cwd.clone();
        let context_window = config.context_window;
        let auto_resume = ui.auto_resume;
        let bell = ui.bell;
        let thinking = ui.thinking;
        let todo_ttl = ui.todo_ttl;
        let todo_panel_max_items = (ui.todo_panel_max_items as usize).max(1);
        let scrollback = ui.scrollback;
        let statusbar_mode = StatusBarMode::from_config(ui.statusbar.as_deref());
        let statusbar_renderer = StatusBarRenderer::from_config(ui.statusbar_renderer.as_deref());
        let statusline_padded = ui.statusline_padded;
        let layout = LayoutStyle::from_config(ui.layout.as_deref());
        let status_line =
            statusline::StatusLine::new(ui.statusline_command.clone(), ui.statusline_interval_secs);
        let glyphs = ui.glyphs();
        let color_depth = ui.color_depth();
        // The theme's derived colours are measured at the depth the frame is
        // painted at, so both are resolved together.
        let theme = Theme::load(ui.theme.as_deref(), color_depth);
        let icon_mode = icon_mode_for(&ui, glyphs);
        let hudr_overrides = ui.hudr.clone().map(Arc::new);
        let base_url = config.base_url.clone();
        // Shared transcript-dir cell: handed to the agent (so the `task` tool
        // can persist sub-agent runs) and kept here to repoint at the session's
        // dir once an id is assigned (`refresh_subagent_dir`).
        let subagent_dir = Arc::new(std::sync::Mutex::new(None));
        config.child_transcript_dir = Some(subagent_dir.clone());
        let provider_usage_cache = config.provider_usage_cache.clone();
        // The user's TODO-lifetime preference lives in the UI config, but the
        // ageing itself is the agent's — hand the preference over.
        config.todo_ttl = todo_ttl;
        let launch_read_only = config.read_only;
        let cfg = config.clone();
        let messaging = messaging::MessagingState::new(cfg.session_messaging)
            .with_peers(cfg.peers.clone(), &cfg.cwd)
            .with_peer_listen_addr(cfg.peer_listen_addr.as_deref());
        let session_name = session_name::shared();
        let (rebirth_hook, rebirth_rx) = hrdr_tools::RebirthHook::channel();
        let mut agent = Agent::new(config)?;
        agent.set_rebirth_hook(Some(rebirth_hook.clone()));
        let branch = git_branch(
            &cwd_for_commands,
            &agent.sandbox_policy(),
            cfg.unix_style_paths,
        );
        session_name::register_tools(
            &mut agent,
            session_name.clone(),
            messaging.enabled_view(),
            messaging.remote_messaging(),
        );
        let pending_asks = Arc::new(Mutex::new(std::collections::VecDeque::new()));
        let ask_arrived = Arc::new(tokio::sync::Notify::new());
        let todos = agent.todos();
        let goal = agent.goal();
        let registry = agent.registry();
        registry.set_cross_session_messaging(messaging.cross_session_context());
        registry.set_rebirth_hook(Some(rebirth_hook.clone()));
        let background_tasks = agent.background_tasks();
        let park_intent = agent.park_intent();
        let park_waitouts = agent.park_waitouts();
        let project_docs_loaded = agent.project_docs().is_some();
        // The agent has already answered "may this directory's files steer this
        // session" (it is jailed, or it is not). Take that answer rather than
        // asking the trust store a second time: two derivations of one rule are
        // two answers waiting to disagree, and the frontend's is the one the
        // user types `:name` into.
        let project_instructions = agent.project_instructions();
        let (tx, rx) = mpsc::channel(TUI_EVENT_CAP);
        let main_wake_task = spawn_main_wake_forwarder(&registry, &tx);
        spawn_rebirth_forwarder(&tx, rebirth_rx);
        let editor: Box<dyn TuiEditorEngine> = if vim_mode {
            Box::new(VimEngine::with_clipboard(make_clipboard()))
        } else {
            Box::new(PlainEngine::new())
        };
        let welcome = if vim_mode {
            "hrdr ready (vim mode). Insert to type, Esc for Normal, Enter in Normal sends, \
             Ctrl+G opens $EDITOR. Type @path to attach a file. /login sets up a provider \
             and its key; /model switches model or provider. /help for commands; /exit \
             (Ctrl+C twice, or Ctrl+Q) to quit."
        } else {
            "hrdr ready. Type a message; Enter sends. Newline: Alt+Enter, Shift+Enter (on \
             terminals that report it), or a trailing backslash then Enter. Ctrl+G opens \
             $EDITOR. Type @path to attach a file. /login sets up a provider and its key; \
             /model switches model or provider. /help for commands; /exit (Ctrl+C twice, \
             or Ctrl+Q) to quit. Submit while a reply runs to queue follow-ups; Up on an \
             empty box takes the last one back to edit."
        };
        // The banner opens every new session; the welcome text follows it.
        // Both are chrome: a resumed session gets a fresh pair, not the saved one.
        let mut transcript = vec![Entry::header(), Entry::notice(welcome)];
        // Warn (but don't fail) if the config file exists but is invalid — the
        // running config has already fallen back to defaults + env in that case.
        if let Some(warning) = hrdr_app::startup_config_warning(&ui) {
            transcript.push(Entry::notice(warning));
        }
        // Surface when the API key hrdr will use is coming from an environment
        // variable (rather than `/login` or config): a stray `OPENAI_API_KEY`
        // silently overriding a stored credential should be visible. Computed
        // early (see `env_auth_warning` above) so `config` is still un-moved.
        if let Some(warning) = env_auth_warning {
            transcript.push(Entry::notice(warning));
        }
        if project_docs_loaded {
            transcript.push(Entry::notice(hrdr_app::PROJECT_DOCS_LOADED_MSG));
        }
        // The main agent's state *is* its pane's state — its model, its endpoint,
        // its counters and its transcript, held exactly the way a sub-agent's are.
        // The opening chrome (banner + welcome) is seeded straight into it.
        let state = hrdr_app::SessionState {
            model: identity,
            base_url,
            read_only: cfg.is_read_only(),
            transcript,
            usage: hrdr_app::SessionUsage {
                context_window,
                ..Default::default()
            },
            ..Default::default()
        };
        let (commands, skills) = if defer_startup_io {
            (Vec::new(), hrdr_app::DiscoveredSkills::default())
        } else {
            let mut skills = hrdr_app::discover_skills(&cwd_for_commands, project_instructions);
            // The built-in skill gate, against the tool set the new agent holds.
            hrdr_app::retain_skills_for_tools(&mut skills, &agent.skill_tool_names());
            (
                hrdr_app::discover_commands(&cwd_for_commands, project_instructions).commands,
                skills,
            )
        };
        let config_stamp = current_config_stamp();
        let file_watch = hrdr_app::FileWatchTracker::new(
            cwd_for_commands.clone(),
            cfg.unix_style_paths,
            agent.sandbox_policy(),
        );
        let mut app = Self {
            agent: hrdr_agent::AgentHandle::new(agent),
            subagent_dir,
            sessions: hrdr_app::SessionStore::at_default(),
            session_name,
            registry,
            active_subagent_identity: None,
            panes: {
                let mut panes = hrdr_app::PaneSet::new();
                panes.set_scrollback(scrollback);
                *panes.main_mut().state_mut() = state;
                panes
            },
            panes_synced: false,
            session_notice_pending: false,
            session_save_error: None,
            pending_save: None,
            left_saves: Vec::new(),
            saving_id: None,
            left_lock: None,
            pending_full: false,
            round_cursor: None,
            save_in_flight: false,
            save_gen: 0,
            save_done_rx: None,
            exit_save_errors: Vec::new(),
            active_lock: None,
            pending_reservation: None,
            editor,
            theme,
            theme_spec: None,
            follow_model_theme: false,
            follow_model_theme_stopped: false,
            model_themes: Default::default(),
            logo,
            header_anchor: Instant::now(),
            logo_visible: false,
            statusbar_mode,
            statusbar_renderer,
            statusline_padded,
            layout,
            hudr_overrides,
            hudr_bar: statusline::HudrBar::default(),
            status_line,
            terminal_width: 0,
            vim_mode,
            dir,
            dir_cwd: cwd_for_commands.clone(),
            branch,
            icon_mode,
            glyphs,
            color_depth,
            // The first frame is drawn from scratch, so nothing needs clearing.
            repaint: false,
            cfg,
            launch_read_only,
            launch_overrides: hrdr_app::LaunchOverrides::default(),
            explicit_model,
            defer_startup_io,
            auto_resume_generation: 0,
            transcript_backfill_generation: 0,
            auto_resume_in_flight: false,
            pending_auto_resume: auto_resume && defer_startup_io,
            deferred_startup_checks: false,
            adoption_switch: None,
            switch_tokens: AtomicU64::new(0),
            switches_in_flight: AtomicU64::new(0),
            config_stamp,
            clipboard: make_clipboard(),
            pending_attachments: Vec::new(),
            paste_seq: 0,
            completion_idx: 0,
            suppress_completions: false,
            history: hrdr_app::HistoryBrowser::load(),
            file_index: Vec::new(),
            file_index_cwd: None,
            file_index_building: false,
            file_index_dirty: false,
            file_watcher: None,
            file_watcher_generation: 0,
            file_watch,
            verbose: false,
            thinking,
            pending_edit: None,
            model_selector: None,
            model_gen: 0,
            model_loading: false,
            acp_model_loading: false,
            model_source: None,
            model_chatgpt: Vec::new(),
            model_filter_provider: None,
            acp_model_cache: std::collections::HashMap::new(),
            provider_usage: Vec::new(),
            provider_usage_cache,
            provider_usage_loading: false,
            held_startup_input: None,
            session_selector: None,
            session_rows: None,
            theme_selector: None,
            theme_original: None,
            effort_selector: None,
            command_selector: None,
            login_modal: None,
            next_login_id: 0,
            browser_login_task: None,
            chatgpt: hrdr_agent::chatgpt_sign_in::ChatGptSignIn::from_user_dirs().ok(),
            chatgpt_plan_use: None,
            chatgpt_switch: None,
            openai_config_key: false,
            user_shell: None,
            user_shell_save_owed: false,
            commands,
            skills,
            extensions_generation: 0,
            completion_cache: None,
            completion_generation: 0,
            project_instructions,
            pending_goto: None,
            pending_scroll_entry: None,
            pending_scroll_row: None,
            find: hrdr_app::FindState::default(),
            bell,
            turn_handle: None,
            compaction_turn: None,
            quit_reap: None,
            scroll_offset: 0,
            skip_scroll_growth_pin: false,
            home_button: None,
            transcript_height: 24,
            max_scroll: 0,
            todos,
            goal,
            todo_turn: 0,
            todo_completed_at: HashMap::new(),
            todo_ttl,
            todo_panel_max_items,
            mailbox: hrdr_agent::Mailbox::new(),
            rebirth_hook,
            pending_rebirth_request: None,
            messaging,
            turn_unseen: false,
            popup: None,
            errors_seen: 0,
            errors_toast_at: None,
            end_button: None,
            background_button: None,
            modal_close: None,
            pending_asks,
            ask_arrived,
            main_session: None,
            session_generation: 0,
            ask: None,
            ask_hits: Vec::new(),
            tool_hits: Vec::new(),
            tool_groups: HashMap::new(),
            open_entries: std::collections::HashSet::new(),
            activity_cursor: None,
            render_cache_id: fresh_render_cache_id(),
            transcript_view_revision: 0,
            transcript_rect: HitRect {
                x: 0,
                y: 0,
                w: 0,
                h: 0,
            },
            scrollbar_rect: HitRect {
                x: 0,
                y: 0,
                w: 0,
                h: 0,
            },
            scrollbar_dragging: false,
            input_rect: HitRect {
                x: 0,
                y: 0,
                w: 0,
                h: 0,
            },
            status_rect: HitRect {
                x: 0,
                y: 0,
                w: 0,
                h: 0,
            },
            selection: None,
            hover: None,
            pending_copy: false,
            toasts: HollerBus::new(),
            background_tasks,
            park_intent,
            park_waitouts,
            flush_in_flight: false,
            idle_nudge: hrdr_agent::IdleNudgeTracker::default(),
            idle_nudge_deadline: None,
            turn_retry: Default::default(),
            row_hits: Vec::new(),
            panel_hits: Vec::new(),
            panel_scroll: [PanelScroll::default(); crate::ui::PanelId::COUNT],
            sticky_hit: None,
            user_marks: Vec::new(),
            show_done_todos: false,
            show_all_todos: false,
            quit_armed: false,
            cancel_armed: false,
            stash: Vec::new(),
            pending_fork: None,
            pending_jailed_resume: None,
            tx,
            main_wake_task,
            rx: Some(rx),
            hub_client: None,
            hub_forwarder: None,
            hub_generation: 0,
            pending_hub_disconnect: None,
            hub_synced: None,
            hub_asks_synced: None,
            hub_link_status: None,
            deferred_hub_connect: false,
            deferred_mcp_notices: Vec::new(),
            agent_generation: 0,
            should_quit: false,
            terminal_lost: Arc::new(AtomicBool::new(false)),
        };
        // Take the model-theme settings (`follow_model_theme`, the fallback
        // `theme` and `[model_themes]`) the one way every reload does, then
        // make the theme: with following on, the focused agent's model picks it
        // for the very first frame; with it off this is the configured theme.
        app.set_model_theme_config(&ui);
        app.apply_focused_theme();
        app.note_openai_config_key();
        app.refresh_chatgpt_plan();
        // The session's agent joins the registry alongside every delegated one, so
        // the frontend can build its view the same way for all of them.
        app.publish_main_agent();
        app.attach_main_session();
        // Watch the working tree so a change to it (a new file, a `git pull`)
        // invalidates the `@file` completion index instead of leaving the cached
        // snapshot stale forever. Re-armed on every cwd change.
        app.arm_file_watcher(&cwd_for_commands);
        if auto_resume && !defer_startup_io {
            app.auto_resume_latest();
        }
        if app.cfg.hub.auto_connect && !defer_startup_io {
            app.auto_connect_hub();
        }
        Ok(app)
    }

    /// Carry the launch command line's explicit overrides into every later
    /// config reload; a flag the user typed outranks the file's value.
    ///
    /// The `--agent` profile arrives here too — the overrides are installed after
    /// the app is built, so the main row's type is set from them here, and a
    /// fresh session records the profile it runs as. A resume keeps the record
    /// its file already carries (see `adopt_state_inner`).
    pub(crate) fn set_launch_overrides(&mut self, overrides: hrdr_app::LaunchOverrides) {
        self.panes.main_mut().profile = overrides.profile.clone();
        if let Some(profile) = &overrides.profile {
            self.state_mut().profile = Some(profile.clone());
        }
        self.launch_overrides = overrides;
    }

    /// Show the launch-time notices (for example lines from the startup
    /// legacy-folder migration) as status toasts. They go to the toast stack
    /// rather than the transcript: an auto-resume replaces the transcript, and
    /// a line pushed into it would be lost without the user ever seeing it.
    pub(crate) fn show_startup_notices(&mut self, notices: &[String]) {
        for notice in notices {
            self.system(notice.clone());
        }
    }

    /// Put the session's agent in the registry, and keep its chrome there in step
    /// with the pane's state.
    ///
    /// The registry is what a pane is built from — for the main agent as much as a
    /// delegated one — so a `/model` switch, a resume, or a `/clear` has to land
    /// there, or the next frame would quietly restore the old values.
    pub(crate) fn publish_main_agent(&mut self) {
        let (reference, base_url, usage) = {
            let s = self.state();
            (s.model.clone(), s.base_url.clone(), s.usage.clone())
        };
        // The live registry still carries the identity as two values (it is shared
        // with the agent side, which has its own reasons); it is taken apart here, at
        // the edge, and nowhere else.
        self.registry.register_session(
            self.agent.clone(),
            self.mailbox.clone(),
            reference.model().to_string(),
            Some(reference.provider().to_string()),
            base_url,
            usage.clone(),
        );
        // The *counters* are the frontend's to seed (a resumed session carries them,
        // a `/clear` resets them). What the agent is **running on** — model,
        // provider, endpoint — is not: the agent publishes that itself, from what it
        // is actually pointed at (`Agent::attach_live`). A copy kept here is a copy
        // that can be wrong, and one that was: a resumed session's provider label
        // reached the status bar while the agent kept talking to the endpoint it
        // launched with.
        self.registry
            .update(hrdr_agent::MAIN_KEY, |e| e.usage = usage);
        // Adopt the entry (idempotent) so every later change republishes into it.
        let agent = self.agent.clone();
        let live = self.registry.clone();
        if let Some(mut a) = agent.try_lock() {
            a.attach_live(live, hrdr_agent::MAIN_KEY);
        } else {
            tokio::spawn(async move {
                agent.lock().await.attach_live(live, hrdr_agent::MAIN_KEY);
            });
        }
    }

    /// Start the checks a session opens with — the endpoint health check, the
    /// context-window probe and the `session_start` hooks — once startup
    /// `auto_resume` has decided which session this is.
    ///
    /// Each one asks about the session in place when it starts: the model, the
    /// endpoint, the cwd. While the auto-resume lookup is pending or in flight
    /// that is still the launch config's fresh session, which a resume is about
    /// to replace, and while the resumed session's identity switch is in flight
    /// the agent is still on the launch model. So they wait, and
    /// [`Self::run_deferred_startup_work`] starts them against the session that
    /// is in place once both have settled.
    pub(crate) fn spawn_startup_checks(&mut self) {
        if self.auto_resume_pending() || self.adoption_switch.is_some() {
            self.deferred_startup_checks = true;
            return;
        }
        self.deferred_startup_checks = false;
        self.spawn_health_check();
        self.spawn_context_probe();
        self.spawn_session_start_hooks();
    }

    /// Run the startup work held back while startup `auto_resume` was pending or
    /// in flight — the startup checks, a deferred hub connect and the MCP
    /// connect's notices (shown after any resumed transcript replaced the
    /// startup one) — and once an adopted session's identity switch lands.
    /// Called wherever it settles: the lookup's result was applied or dropped,
    /// or user input, `/new`, a resume, a fork or a `/cwd` change cancelled it.
    /// A no-op while either is still outstanding, and when nothing was held
    /// back.
    pub(crate) fn run_deferred_startup_work(&mut self) {
        if self.deferred_startup_checks {
            self.spawn_startup_checks();
        }
        if !self.auto_resume_pending() && self.adoption_switch.is_none() {
            let notices = std::mem::take(&mut self.deferred_mcp_notices);
            if !notices.is_empty() {
                self.apply_mcp_connect_notices(notices);
            }
        }
        self.maybe_connect_deferred_hub();
    }

    /// Probe the session agent's endpoint (list its models) on a background task
    /// and post a warning if it's unreachable or doesn't advertise the agent's
    /// model. Stays silent on success so it doesn't clutter the transcript.
    pub(crate) fn spawn_health_check(&self) {
        let agent = self.agent.clone();
        let generation = self.agent_generation;
        let tx = self.tx.clone();
        tokio::spawn(async move {
            if let Some(warning) = hrdr_app::endpoint_health_warning(agent).await {
                let _ = tx.send(TurnMsg::AgentNote(generation, warning)).await;
            }
        });
    }

    /// Ask the endpoint what the model's context window is, on a background task.
    ///
    /// Only when nothing has already supplied one — a `context_window` in the
    /// config, on the provider entry, or restored from the session all pin it,
    /// and the user chose those deliberately. Without this the status bar's
    /// gauge had no "of Y" side on any endpoint that doesn't declare a window
    /// up front, because the only other probe ran on a `/model` switch.
    pub(crate) fn spawn_context_probe(&self) {
        if self.state().usage.context_window.is_some() {
            return;
        }
        let agent = self.agent.clone();
        let generation = self.agent_generation;
        let tx = self.tx.clone();
        tokio::spawn(async move {
            // Name the model under the same lock as the probe, so the answer says
            // which model it is about.
            let probed = {
                let a = agent.lock().await;
                let model = a.model_ref().clone();
                a.probe_context_window().await.map(|w| (model, w))
            };
            if let Some((model, w)) = probed {
                // The startup probe is the *session* agent's, whatever is on screen.
                let _ = tx
                    .send(TurnMsg::ContextWindow(
                        generation,
                        hrdr_app::PaneId::MAIN,
                        model,
                        w,
                    ))
                    .await;
            }
        });
    }

    /// Fire the `session_start` lifecycle hooks on a background task; any
    /// failures surface as system lines. A no-op without configured hooks.
    pub(crate) fn spawn_session_start_hooks(&self) {
        let agent = self.agent.clone();
        let generation = self.agent_generation;
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let notes = agent
                .lock()
                .await
                .run_session_hooks(hrdr_tools::HookEvent::SessionStart)
                .await;
            for note in notes {
                let _ = tx.send(TurnMsg::AgentNote(generation, note)).await;
            }
        });
    }

    /// Run the `session_end` lifecycle hooks on the quit path. Awaited — the
    /// process is about to exit, so a spawned task would be killed mid-hook;
    /// each hook's own timeout bounds the wait. Their output has nowhere to
    /// go (the terminal is being restored), so notes are dropped.
    pub(crate) async fn run_session_end_hooks(&self) {
        // The quit path reaped any turn first, so the lock should be free; if
        // something still holds it, skipping beats hanging the exit.
        if let Some(a) = self.agent.try_lock() {
            let _ = a.run_session_hooks(hrdr_tools::HookEvent::SessionEnd).await;
        }
    }

    /// Connect the configured MCP servers on a background task, posting their
    /// status notices back to the UI loop via [`TurnMsg::McpConnected`]. Keeps
    /// the connection off the startup path: spawned at launch without waiting
    /// for auto-resume. All of its notices are held while auto-resume is pending
    /// or an adoption switch runs, and shown once both have settled (see
    /// [`TurnMsg::McpConnected`]'s arm in [`Self::on_turn_msg`]). Skipped when
    /// no enabled `[[mcp]]` server is configured and no hook notice needs
    /// connecting for, since `connect_mcp` still carries the jailed-hooks notice
    /// to the session's agent.
    pub(crate) fn spawn_connect_mcp(&self) {
        let jailed_hooks = self.cfg.is_jailed() && !self.cfg.hooks.is_empty();
        if self.cfg.mcp.iter().all(|c| c.disabled) && !jailed_hooks {
            return;
        }
        let agent = self.agent.clone();
        let generation = self.agent_generation;
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let notices = agent.lock().await.connect_mcp().await;
            if !notices.is_empty() {
                let _ = tx.send(TurnMsg::McpConnected(generation, notices)).await;
            }
        });
    }

    /// Surface the status lines returned by [`hrdr_agent::Agent::connect_mcp`].
    pub(super) fn apply_mcp_connect_notices(&mut self, notices: Vec<String>) {
        for notice in notices {
            self.push_entry(Entry::system(notice));
        }
    }
}

/// Forward the frontend's rebirth hook requests to the UI channel, so the
/// event loop wakes on them. A no-op outside a tokio runtime.
pub(super) fn spawn_rebirth_forwarder(
    tx: &mpsc::Sender<TurnMsg>,
    mut rx: mpsc::UnboundedReceiver<hrdr_tools::RebirthRequest>,
) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let tx = tx.clone();
    handle.spawn(async move {
        while let Some(request) = rx.recv().await {
            if tx.send(TurnMsg::Rebirth(Box::new(request))).await.is_err() {
                break;
            }
        }
    });
}

/// Forward the main agent's message wake to the UI channel, so a queued peer or
/// sub-agent message starts a turn even while no local input arrives. Shared by
/// initial startup and replacing the agent after a jailed resume; a no-op
/// outside a tokio runtime. Returns the spawned task's handle so a replacement
/// forwarder can abort the previous one.
pub(super) fn spawn_main_wake_forwarder(
    registry: &hrdr_agent::AgentRegistry,
    tx: &mpsc::Sender<TurnMsg>,
) -> Option<tokio::task::JoinHandle<()>> {
    let handle = tokio::runtime::Handle::try_current().ok()?;
    let main_wake = registry.main_wake();
    let wake_tx = tx.clone();
    Some(handle.spawn(async move {
        loop {
            let notified = main_wake.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            notified.await;
            if wake_tx.send(TurnMsg::MainMessageReady).await.is_err() {
                break;
            }
        }
    }))
}
