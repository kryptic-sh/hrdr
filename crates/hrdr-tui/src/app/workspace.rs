//! The working directory: `/cwd` changes, the path style, and discovering its
//! commands and skills.

use super::*;

impl App {
    /// Invalidate the memoized completion set: any site that mutates what
    /// [`Self::active_completions`] reads — `commands`, `skills`, the sub-agent
    /// names, or the `@file` index — must bump this, or a stale popup survives
    /// the change.
    pub(super) fn bump_completion_generation(&mut self) {
        self.completion_generation += 1;
    }

    /// Re-discover the project's commands and skills for `cwd` and invalidate the
    /// completion cache. Every site that moves the agent to a new directory (or
    /// reloads discovery) goes through this, so `:command` and `:skill`
    /// completion never serves a stale set — the callers are `cwd_changed`,
    /// `apply_cwd_view` and `reload_cmd`.
    pub(super) fn rediscover(&mut self, cwd: &std::path::Path) {
        self.extensions_generation = self.extensions_generation.wrapping_add(1);
        self.commands = hrdr_app::discover_commands(cwd, self.project_instructions).commands;
        let mut skills = hrdr_app::discover_skills(cwd, self.project_instructions);
        hrdr_app::retain_skills_for_tools(&mut skills, &self.agent.skill_tool_names());
        self.skills = skills;
        self.bump_completion_generation();
    }

    /// Discover `:command` templates and `SKILL.md` bundles for the current
    /// working directory on a background blocking task, delivering the result
    /// via [`TurnMsg::ExtensionsDiscovered`].
    pub(crate) fn spawn_discover_extensions(&mut self) {
        self.extensions_generation = self.extensions_generation.wrapping_add(1);
        let generation = self.extensions_generation;
        let cwd = self.dir_cwd.clone();
        let project_instructions = self.project_instructions;
        let tools = self.agent.skill_tool_names();
        let tx = self.tx.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let discovered = tokio::task::spawn_blocking(move || {
                    let commands = hrdr_app::discover_commands(&cwd, project_instructions).commands;
                    let mut skills = hrdr_app::discover_skills(&cwd, project_instructions);
                    hrdr_app::retain_skills_for_tools(&mut skills, &tools);
                    (commands, skills)
                })
                .await;
                if let Ok((commands, skills)) = discovered {
                    let _ = tx
                        .send(TurnMsg::ExtensionsDiscovered {
                            generation,
                            commands,
                            skills,
                        })
                        .await;
                }
            });
        } else {
            self.commands = hrdr_app::discover_commands(&cwd, project_instructions).commands;
            let mut skills = hrdr_app::discover_skills(&cwd, project_instructions);
            hrdr_app::retain_skills_for_tools(&mut skills, &tools);
            self.skills = skills;
            self.bump_completion_generation();
        }
    }

    /// The tools' current working directory: the agent's, or — while a turn
    /// holds the agent lock — the copy every cwd change keeps in `dir_cwd`. Not
    /// the process cwd: `/cwd` and resume move the tools without moving the
    /// process, so the `@file` index, a `!command`, a paste or a mid-turn save
    /// would otherwise land in the directory hrdr was started from.
    pub(crate) fn tools_cwd(&self) -> std::path::PathBuf {
        self.with_agent(|a| a.cwd())
            .unwrap_or_else(|| self.dir_cwd.clone())
    }

    /// [`Self::tools_cwd`] as the string a session is filed by.
    pub(super) fn current_cwd(&self) -> String {
        self.tools_cwd().display().to_string()
    }

    /// The status-bar half of a cwd change — what every directory switch has in
    /// common, whether the agent's cwd was set by `/cwd`/resume or the agent
    /// itself reported a change (see
    /// [`TuiHost::cwd_changed`](crate::app::commands::TuiHost)).
    pub(super) fn apply_cwd_view(&mut self, new: &std::path::Path) {
        self.cancel_pending_auto_resume();
        self.dir_cwd = new.to_path_buf();
        self.dir = display_dir_with_style(new, self.cfg.unix_style_paths);
        self.branch = git_branch(new, &self.agent.sandbox_policy(), self.cfg.unix_style_paths);
        self.file_index_cwd = None; // force a rebuild for the new directory
        self.file_watch.set_root(new.to_path_buf());
        self.file_watch
            .set_sandbox_policy(self.agent.sandbox_policy());
        self.arm_file_watcher(new);
        self.rediscover(new);
        self.sync_hub_registration();
        self.run_deferred_startup_work();
    }

    pub(crate) fn unix_style_paths(&self) -> bool {
        self.cfg.unix_style_paths
    }
}
