//! The config file at run time: watching, reloading and applying it, persisting
//! a setting, the icon set, and the repaint a display change asks for.

use super::*;

/// Modified time and byte length of the user config file from a single
/// `metadata` call, used by hot-reload change detection.
pub(super) fn current_config_stamp() -> (Option<SystemTime>, Option<u64>) {
    let Some(meta) = hrdr_agent::config_file_path().and_then(|p| std::fs::metadata(p).ok()) else {
        return (None, None);
    };
    (meta.modified().ok(), Some(meta.len()))
}

/// The chrome's icon set. An ASCII glyph decision forces `ascii` even when
/// `icons` names something richer: the icon set is a subset of the same
/// decision, and Nerd arrows in an ASCII frame are exactly what the user asked
/// to be rid of. With Unicode glyphs, `icons` decides (unset/`auto` is Nerd:
/// there is no portable terminal-font probe).
pub(super) fn icon_mode_for(
    ui: &hrdr_app::UiConfig,
    glyphs: hrdr_app::Glyphs,
) -> hjkl_icons::IconMode {
    if glyphs.is_ascii() {
        return hjkl_icons::IconMode::Ascii;
    }
    ui.icons
        .as_deref()
        .and_then(hjkl_icons::IconMode::from_config)
        .unwrap_or(hjkl_icons::IconMode::Nerd)
}

impl App {
    /// Start the shared config-file watch, piping change pings into the UI
    /// loop (dedup happens in [`Self::maybe_reload_config`]'s stamp guard).
    /// The returned guard must be kept alive for the watch to stay active.
    pub(crate) fn start_config_watch(&self) -> hrdr_app::ConfigWatcherGuard {
        let tx = self.tx.clone();
        hrdr_app::watch_config(move || {
            // Sync watcher callback — can't await. A dropped ping (channel
            // momentarily full) is harmless: the stamp guard in
            // `maybe_reload_config` re-checks on the next wake anyway.
            let _ = tx.try_send(TurnMsg::ConfigChanged);
        })
    }

    /// Apply the live-changeable settings from a (config, ui-config) pair. Does
    /// NOT touch the model/provider/endpoint (those are session-scoped).
    pub(super) fn apply_runtime_config(&mut self, cfg: &AgentConfig, ui: &hrdr_app::UiConfig) {
        // Re-layer explicit CLI UI flags onto the freshly loaded `UiConfig`
        // before applying any display or status-line setting, so a config edit
        // or `/reload` never silently replaces a launch flag.
        let mut ui = ui.clone();
        self.launch_overrides.ui.apply(&mut ui);
        self.theme = Theme::load(ui.theme.as_deref());
        self.dir = display_dir_with_style(&self.dir_cwd, cfg.unix_style_paths);
        self.file_watch.set_unix_style_paths(cfg.unix_style_paths);
        if self.cfg.unix_style_paths != cfg.unix_style_paths {
            self.bump_completion_generation();
            if let Some(mut sel) = self.session_selector.take() {
                let filter = sel.filter.clone();
                let selected_path = sel.current().map(|meta| meta.path.clone());
                while !sel.filter.is_empty() {
                    sel.backspace();
                }
                let sessions = sel
                    .rows()
                    .cloned()
                    .map(|mut meta| {
                        if meta.error.is_some() {
                            match hrdr_app::SessionMeta::read_path(&meta.path, cfg.unix_style_paths)
                            {
                                Ok(refreshed) => return refreshed,
                                Err(err) => meta.error = Some(format!("{err:#}")),
                            }
                        }
                        meta
                    })
                    .collect();
                let mut sel = session_selector(sessions);
                for c in filter.chars() {
                    sel.push_char(c);
                }
                let selected = sel
                    .rows()
                    .position(|meta| Some(&meta.path) == selected_path.as_ref())
                    .unwrap_or(0);
                sel.selected = selected;
                self.session_selector = Some(sel);
                self.session_rows = None;
            }
            if let Some(sel) = &mut self.theme_selector {
                sel.replace_theme_choices(hrdr_app::theme_choices(cfg.unix_style_paths));
            }
            if let Some(sel) = &mut self.command_selector {
                sel.restyle_sources(cfg.unix_style_paths);
            }
        }
        crate::ui::clear_transcript_cache();
        // Effort and the compaction thresholds are the *agent's* — it publishes them
        // back into the chrome. Updating a frontend copy instead was how a reload
        // could move the context gauge while the agent kept its old behaviour.
        let (effort, auto_compact, reserved, auto_compact_size, unix_style_paths) = (
            cfg.effort.clone(),
            cfg.auto_compact,
            cfg.compaction_reserved,
            cfg.auto_compact_size,
            cfg.unix_style_paths,
        );
        let agent = self.agent.clone();
        agent.mutate_process(move |a| {
            a.set_effort(effort);
            a.set_auto_compact(auto_compact);
            a.set_compaction_reserved(reserved);
            a.set_auto_compact_size(auto_compact_size);
            a.set_unix_style_paths(unix_style_paths);
        });
        self.bell = ui.bell;
        self.thinking = ui.thinking;
        self.todo_ttl = ui.todo_ttl;
        self.todo_panel_max_items = (ui.todo_panel_max_items as usize).max(1);
        self.statusbar_mode = StatusBarMode::from_config(ui.statusbar.as_deref());
        self.statusbar_renderer = StatusBarRenderer::from_config(ui.statusbar_renderer.as_deref());
        // The glyph and colour decisions are resolved again on every reload, so
        // a `glyph_mode`/`color` edit takes effect without a restart.
        let glyphs = ui.glyphs();
        let color_depth = ui.color_depth();
        if glyphs != self.glyphs || color_depth != self.color_depth {
            // ratatui only repaints cells a widget changed, and the previous
            // frame's substitutions are not things a widget knows about: a wide
            // rune's trailing cell and a style the old depth painted would stay
            // on screen. The driver clears before the next frame instead.
            self.repaint = true;
        }
        self.glyphs = glyphs;
        self.color_depth = color_depth;
        // crossterm's gate is process-global and memoised, so a reload that flips
        // between `never` and a depth has to re-apply it: `never -> always` would
        // otherwise stay monochrome until a restart.
        crate::apply_color_policy(color_depth);
        self.hudr_overrides =
            crate::hudr_status::overrides(ui.hudr.as_ref(), self.glyphs, self.color_depth);
        // A reload can also mean hudr's own config file changed: drop the cached
        // render, so the next frame draws the config that is loaded now.
        self.hudr_bar.reset();
        self.status_line
            .reconfigure(ui.statusline_command.clone(), ui.statusline_interval_secs);
        self.icon_mode = icon_mode_for(&ui, self.glyphs);
        if let Some(t) = cfg.temperature {
            self.agent
                .mutate_process(move |a| a.set_temperature(Some(t)));
        }
        // The save path reads the naming policy (and the rest) straight from
        // `self.cfg`, so a reload has to land here, not only in the caller.
        // The live sub-agent retention window is the ordinary purge setting too:
        // re-resolve it so the next settle, and the keep set the sweep is handed,
        // use the value the file now names. The retention worker keeps the policy
        // it captured at launch, so the sweep's own thresholds do not move here. A
        // wait already inside `await_steer` keeps the window it read when it
        // started, and a refusal reads this value only to tell the never-release
        // sentinel from an ordinary one for an entry that armed no wait.
        self.registry
            .set_retention_window(cfg.subagent_retention_window());
        // The finished-command window is resolved in the same place, and the
        // agent's `drain_background` reads it off this registry — so a reload
        // moves when a retained `/background` row is pruned, too. Nothing else
        // holds the value: the policy is read from the registry when the drain
        // runs.
        self.registry
            .set_command_retention_window(cfg.command_retention_window());
        self.cfg = cfg.clone();
    }

    /// Re-load config and apply it. On an invalid file, keep the current
    /// settings and warn instead of resetting.
    pub(super) fn apply_config_reload(&mut self, manual: bool) {
        // Capture `(mtime, len)` BEFORE reading so a write that lands during or
        // right after the read leaves a newer stamp on disk and is never
        // swallowed by the dedup guard on the follow-up watcher ping.
        let (mtime, len) = current_config_stamp();
        match AgentConfig::reload_checked(self.cfg.unix_style_paths) {
            Ok(mut cfg) => {
                // A CLI flag is an explicit choice for this run: a config edit
                // reloads the file's values but must not replace one. The
                // runtime-only sandbox flag is re-applied from launch overrides
                // before the jail branches so a forced jail clears it.
                self.launch_overrides.agent.apply(&mut cfg);
                cfg.sandbox_flag = self.launch_overrides.sandbox_flag;
                // The file's own `sandbox` BEFORE the running-mode branches
                // below overwrite `cfg.sandbox`: a restart reads the file, so
                // restart advice must compare against this, not the running
                // mode the live session is kept on.
                let file_sandbox = cfg.sandbox;
                let running = self.running_sandbox_mode();
                let requested = hrdr_agent::effective_sandbox(cfg.sandbox, cfg.read_only);
                let sandbox_config_changed = self.cfg.config_sandbox != requested;
                // The trust gate's answer — and, when it jailed the session,
                // the jail it applied — belongs to this session, not the file:
                // a reload must not turn an untrusted directory trusted or
                // unjail the session. A running agent keeps the sandbox it has
                // until restart; the config is left on that mode so the rest
                // of the app agrees with the agent.
                if !self.cfg.project_trusted {
                    cfg.apply_untrusted_jail();
                    self.launch_overrides.sandbox_flag = None;
                } else if self.session_jailed() || requested != running {
                    match running {
                        hrdr_tools::SandboxMode::Jail => {
                            cfg.apply_jail();
                            // Only an untrusted/forced jail clears the launch
                            // flag (and those clear `launch_overrides` above or
                            // in `force_jail_agent`). A session running `jail`
                            // from `--sandbox jail` keeps its flag.
                            cfg.sandbox_flag = self.launch_overrides.sandbox_flag;
                        }
                        hrdr_tools::SandboxMode::Read => {
                            cfg.sandbox = hrdr_tools::SandboxMode::Write;
                            cfg.session_sandbox = hrdr_tools::SandboxMode::Write;
                            cfg.declared_sandbox = None;
                            cfg.read_only = true;
                        }
                        mode => {
                            cfg.sandbox = mode;
                            cfg.session_sandbox = mode;
                            cfg.declared_sandbox = None;
                            cfg.read_only = false;
                        }
                    }
                }
                let restart_chosen = if self.launch_overrides.builtin_jail {
                    hrdr_tools::SandboxMode::Jail
                } else {
                    hrdr_agent::session_sandbox_after_profile(
                        file_sandbox,
                        self.launch_overrides.declared_sandbox,
                        self.launch_overrides.sandbox_flag,
                    )
                };
                let restart_requested =
                    hrdr_agent::effective_sandbox(restart_chosen, self.launch_read_only);
                let restart_notice = if self.cfg.project_trusted
                    && sandbox_config_changed
                    && restart_requested != running
                {
                    Some(format!(
                        "sandbox mode `{}` in the config needs a restart — this session \
                         stays under `{}`",
                        restart_requested.as_str(),
                        running.as_str()
                    ))
                } else {
                    None
                };
                self.apply_runtime_config(&cfg, &hrdr_app::UiConfig::load());
                self.cfg = cfg;
                self.acp_model_cache.clear();
                self.system(if manual {
                    hrdr_app::RELOAD_MANUAL_MSG.to_string()
                } else {
                    hrdr_app::reload_hot_message(self.unix_style_paths())
                });
                if let Some(notice) = restart_notice {
                    self.system(notice);
                }
            }
            Err(e) => self.system(hrdr_app::reload_invalid_message(&e)),
        }
        // Either way, record the pre-read stamp so this version stops
        // re-triggering while any concurrent write still triggers a reload.
        self.config_mtime = mtime;
        self.config_len = len;
    }

    /// Hot-reload: poll the config file's `(mtime, len)` stamp and apply
    /// changes when it's edited (manually or by another session).
    pub(crate) fn maybe_reload_config(&mut self) {
        if current_config_stamp() != (self.config_mtime, self.config_len) {
            self.apply_config_reload(false);
        }
    }

    /// Persist a single setting to the user config file, suppressing the
    /// resulting hot-reload (we already applied it in memory).
    pub(super) fn persist_setting(&mut self, key: &str, value: hrdr_agent::ConfigValue) {
        match hrdr_agent::persist_setting(key, value, self.cfg.unix_style_paths) {
            Ok(_) => {
                let (mtime, len) = current_config_stamp();
                self.config_mtime = mtime;
                self.config_len = len;
            }
            Err(e) => self.system(format!("couldn't save '{key}' to config: {e}")),
        }
    }

    /// Remove a setting from the user config file (e.g. resetting the theme).
    pub(super) fn unpersist_setting(&mut self, key: &str) {
        match hrdr_agent::remove_setting(key, self.cfg.unix_style_paths) {
            Ok(_) => {
                let (mtime, len) = current_config_stamp();
                self.config_mtime = mtime;
                self.config_len = len;
            }
            Err(e) => self.system(format!("couldn't update config: {e}")),
        }
    }

    /// True exactly once after the glyph set or colour depth changed: the
    /// terminal driver clears the screen before its next frame, so the previous
    /// frame's substitutions cannot survive ratatui's diff. Clears the flag.
    pub(crate) fn take_repaint(&mut self) -> bool {
        std::mem::take(&mut self.repaint)
    }
}
