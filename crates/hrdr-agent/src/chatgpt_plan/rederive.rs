//! Moving live agents onto or off a ChatGPT login after a sign-in, a sign-out,
//! or the removal of the saved `openai` API key.

use anyhow::Result;

use crate::chatgpt_sign_in::Secret;
use crate::{
    Agent,
    AgentHandle,
    AgentRegistry,
};

impl Agent {
    /// Derive an `openai` login again, reporting whether anything changed.
    ///
    /// Only an agent that moves onto or off a ChatGPT login changes, or one that
    /// holds `removed_key`. One holding any other key is left alone: a key from
    /// the launch config is not found again by resolving the model anew.
    ///
    /// # Errors
    ///
    /// When the model no longer resolves.
    pub fn rederive_openai_login(&mut self, removed_key: Option<&str>) -> Result<bool> {
        let old = self.resolved();
        if old.reference().provider().as_str() != "openai" {
            return Ok(false);
        }
        let held = old.api_key();
        let lost = held.is_some() && held == removed_key;
        if held.is_some() && !lost {
            return Ok(false);
        }
        let reference = old.reference().clone();
        let login = (old.is_chatgpt_plan(), old.is_codex_oauth());
        let new = crate::oauth_derived(crate::resolve_in(&self.providers, &reference, None)?);
        if !lost && login == (new.is_chatgpt_plan(), new.is_codex_oauth()) {
            return Ok(false);
        }
        // `/model`'s precedence for the window: the provider's, else the model's.
        let configured = crate::resolve_provider_in(&self.providers, "openai")
            .and_then(|provider| provider.context_window);
        self.set_model_ref(reference)?;
        let window = configured.or_else(|| self.resolved().context_window());
        self.set_context_window(window);
        Ok(true)
    }
}

impl AgentRegistry {
    /// Whether any live agent on `openai` is running.
    pub fn openai_agent_running(&self) -> bool {
        self.with(|entries| {
            entries.iter().any(|entry| {
                entry.running
                    && entry.agent.is_some()
                    && entry.provider.as_deref() == Some("openai")
            })
        })
    }

    /// [`Agent::rederive_openai_login`] on every live agent, queued for one
    /// that is busy.
    pub fn rederive_openai_logins(&self, removed_key: Option<&Secret>) {
        let agents: Vec<(u64, AgentHandle)> = self.with(|entries| {
            entries
                .iter()
                .filter_map(|entry| Some((entry.key, entry.agent.clone()?)))
                .collect()
        });
        for (key, agent) in agents {
            let removed = removed_key.cloned();
            let registry = self.clone();
            agent.mutate_process(move |a| {
                match a.rederive_openai_login(removed.as_ref().map(Secret::expose)) {
                    // The figures were the account's that the agent left.
                    Ok(true) => registry.update(key, |entry| {
                        entry.usage.rate_limits = None;
                        entry.usage.quota = None;
                    }),
                    Ok(false) => {}
                    Err(e) => tracing::warn!("could not derive an openai login again: {e:#}"),
                }
            });
        }
    }
}
