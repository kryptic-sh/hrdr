//! Rebuilding one run's agent from its saved state, under this agent as parent.

use super::*;

/// A jailed agent's private scratch and tool-output folders. It is made from a
/// live agent only, never from a path or a file, so a reload cannot be handed a
/// folder the run did not have.
#[derive(Debug, Clone)]
pub(crate) struct JailDirs {
    scratch: PathBuf,
    output: PathBuf,
}

impl JailDirs {
    /// What unloading takes from `agent` before dropping it; `None` outside
    /// jail.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "unloading, which calls it, is not built yet")
    )]
    pub(super) fn of(agent: &Agent) -> Option<Self> {
        agent
            .isolated_dirs
            .clone()
            .map(|(scratch, output)| Self { scratch, output })
    }

    /// [`Self::of`] for a test outside delegation that reloads by hand.
    #[cfg(test)]
    pub(crate) fn of_for_test(agent: &Agent) -> Option<Self> {
        Self::of(agent)
    }

    /// The scratch folder and the tool-output folder.
    pub(crate) fn paths(&self) -> (PathBuf, PathBuf) {
        (self.scratch.clone(), self.output.clone())
    }
}

/// Which process a run's saved state goes back into. There is no default, so
/// every rebuild says.
pub(crate) enum Reload {
    /// The one that saved it. The system prompt and its cache split go back
    /// verbatim, so the next request is the one the run would have sent.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "unloading, which constructs it, is not built yet")
    )]
    SameProcess {
        /// A jailed run's folders, taken from its agent before that was
        /// dropped, and `None` for any other run.
        jail_dirs: Option<JailDirs>,
    },
    /// Another one. The prompt is rebuilt from the saved persona and settings,
    /// for the sandbox, tools and folder the run has now.
    NewProcess,
}

/// What a rebuild takes from a run's parent, held apart from the parent agent
/// so a run can be rebuilt while that agent is busy or gone.
#[derive(Clone)]
pub(super) struct RunParent {
    /// The config the run's own is derived from.
    pub(super) cfg: AgentConfig,
    /// The folder the parent's session is in, resolved and as given.
    pub(super) resolved_cwd: PathBuf,
    pub(super) cwd: PathBuf,
    pub(super) cost_total: Arc<Mutex<f64>>,
    pub(super) cost_partial: Arc<std::sync::atomic::AtomicBool>,
    pub(super) lsp: Option<Arc<hrdr_tools::LspRegistry>>,
}

impl RunParent {
    /// A run's agent, rebuilt from `record` and `saved` under this parent.
    ///
    /// Endpoint, credentials and sandbox come from the parent, never from the
    /// file, and every check of [`rebuild_restored_agent`] applies. What a
    /// resume refuses on top (the retention window, a compressed transcript) is
    /// the resume's: a run reloaded within one process is not a stale one.
    ///
    /// A reload in the same process refuses a run it cannot continue as it was:
    /// one that would come back in another sandbox mode than it was spawned in,
    /// or whose folders and jail disagree.
    pub(super) fn rebuild(
        &self,
        record: &crate::PersistedSubagentRun,
        saved: &crate::Session,
        session_dir: &std::path::Path,
        from: Reload,
    ) -> std::result::Result<RebuiltRun, String> {
        // The fallback containment rule judges an uncanonical record against
        // the session's stored folder, which `/cwd` and resume move on the live
        // agent, not the config hrdr was launched with.
        let mut sub = rebuild_restored_agent(
            &self.cfg,
            &self.resolved_cwd,
            &self.cwd,
            session_dir,
            record,
            saved,
        )?;
        sub.cost_total = Arc::clone(&self.cost_total);
        sub.cost_partial = Arc::clone(&self.cost_partial);
        // A restored jailed sub-agent gets no language servers either.
        if sub.sandbox_mode != hrdr_tools::SandboxMode::Jail {
            sub.ctx.lsp = self.lsp.clone();
        }
        if let Reload::SameProcess { jail_dirs } = &from {
            if sub.sandbox_mode != record.sandbox {
                return Err(format!(
                    "the run was spawned in sandbox {:?} and would reload in {:?}",
                    record.sandbox, sub.sandbox_mode
                ));
            }
            if (sub.sandbox_mode == hrdr_tools::SandboxMode::Jail) != jail_dirs.is_some() {
                return Err(
                    "a jailed run reloads with its private folders, and no other run has them"
                        .to_string(),
                );
            }
            if let Some(dirs) = jail_dirs {
                sub.adopt_jail_dirs(dirs.paths());
            }
        }
        Ok(RebuiltRun { agent: sub, from })
    }
}

impl RebuiltRun {
    /// Give the rebuilt run its peer tools under `key` of registry `live`, then
    /// the saved state, last, since registering the tools rebuilds the system
    /// prompt.
    pub(super) fn ready(self, saved: &crate::Session, live: AgentRegistry, key: u64) -> Agent {
        let Self { mut agent, from } = self;
        register_subagent_peer_tools(&mut agent, live, key);
        agent.restore_run(&saved.state, &from);
        agent
    }
}

/// A run's agent between its rebuild and [`RebuiltRun::ready`].
pub(crate) struct RebuiltRun {
    pub(crate) agent: Agent,
    from: Reload,
}

impl Agent {
    /// What rebuilding a run takes from this agent as it is now, over
    /// `parent_cfg`.
    pub(super) fn run_parent(&self, parent_cfg: &AgentConfig) -> RunParent {
        // Overlay the parent agent's live resolved endpoint/credentials and
        // stricter sandbox onto `parent_cfg` so a `/model` switch before adopt
        // is reflected accurately.
        let mut effective_parent = parent_cfg.clone();
        effective_parent.model = self.resolved.reference().clone();
        effective_parent.base_url = self.resolved.base_url().to_string();
        effective_parent.api_key = self.resolved.api_key().map(str::to_string);
        effective_parent.api_version = self.resolved.api_version().map(str::to_string);
        effective_parent.headers = self.resolved.headers().to_vec();
        effective_parent.providers = self.providers.clone();
        effective_parent.read_only = effective_parent.read_only || self.read_only;
        if self.sandbox_mode.confinement_rank() > effective_parent.sandbox.confinement_rank() {
            effective_parent.sandbox = self.sandbox_mode;
        }
        // A spawned sub-agent shares its parent's project memory, not one
        // derived from its own folder.
        effective_parent.memory_roots = self
            .ctx
            .memory_project
            .clone()
            .zip(self.ctx.memory_global.clone());
        effective_parent.memory_legacy = self.ctx.memory_project_legacy.clone();
        effective_parent.memory_project_marker = self.ctx.memory_project_marker.clone();
        RunParent {
            cfg: effective_parent,
            resolved_cwd: self.ctx.resolved_cwd.clone(),
            cwd: self.ctx.cwd.clone(),
            cost_total: Arc::clone(&self.cost_total),
            cost_partial: Arc::clone(&self.cost_partial),
            lsp: self.ctx.lsp.clone(),
        }
    }

    /// [`RunParent::rebuild`] under this agent as parent. [`Self::ready_run`]
    /// then makes the result the agent to send the next request with.
    pub(crate) fn rebuild_run(
        &self,
        parent_cfg: &AgentConfig,
        record: &crate::PersistedSubagentRun,
        saved: &crate::Session,
        session_dir: &std::path::Path,
        from: Reload,
    ) -> std::result::Result<RebuiltRun, String> {
        self.run_parent(parent_cfg)
            .rebuild(record, saved, session_dir, from)
    }

    /// [`RebuiltRun::ready`] in this agent's registry.
    pub(crate) fn ready_run(&self, run: RebuiltRun, saved: &crate::Session, key: u64) -> Agent {
        run.ready(saved, self.registry.clone(), key)
    }
}
