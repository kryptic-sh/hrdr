//! Rebuilding one run's agent from its saved state, under this agent as parent.

use super::*;

impl Agent {
    /// A run's agent, rebuilt from `record` and `saved` under this parent as
    /// it is now. [`Self::ready_run`] then makes it the agent to send the next
    /// request with.
    ///
    /// Endpoint, credentials and sandbox come from the parent, never from the
    /// file, and every check of [`rebuild_restored_agent`] applies. What a
    /// resume refuses on top (the retention window, a compressed transcript) is
    /// the resume's: a run reloaded within one process is not a stale one.
    pub(crate) fn rebuild_run(
        &self,
        parent_cfg: &AgentConfig,
        record: &crate::PersistedSubagentRun,
        saved: &crate::Session,
        session_dir: &std::path::Path,
    ) -> std::result::Result<Agent, String> {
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
        // The fallback containment rule judges an uncanonical record against
        // the session's stored folder, which `/cwd` and resume move on the live
        // agent, not the config hrdr was launched with.
        let mut sub = rebuild_restored_agent(
            &effective_parent,
            &self.ctx.resolved_cwd,
            &self.ctx.cwd,
            session_dir,
            record,
            saved,
        )?;
        sub.cost_total = Arc::clone(&self.cost_total);
        sub.cost_partial = Arc::clone(&self.cost_partial);
        // A restored jailed sub-agent gets no language servers either.
        if sub.sandbox_mode != hrdr_tools::SandboxMode::Jail {
            sub.ctx.lsp = self.ctx.lsp.clone();
        }
        Ok(sub)
    }

    /// Give a rebuilt run its peer tools under registry `key`, then the saved
    /// state, last, since registering the tools rebuilds the system prompt.
    pub(crate) fn ready_run(&self, sub: &mut Agent, saved: &crate::Session, key: u64) {
        register_subagent_peer_tools(sub, self.registry.clone(), key);
        sub.restore_run(&saved.state);
    }
}
