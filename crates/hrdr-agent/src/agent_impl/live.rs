//! The agent's ties to the registry: its own entry, the chrome and delegation
//! runtime it publishes, and the sub-agents it holds.

use super::*;

impl Agent {
    /// Adopt this agent's entry in the registry a frontend reads, and publish its
    /// chrome into it.
    ///
    /// From here on, **the agent is the source of what it is running on**. Whatever
    /// the display shows for this agent — model, provider, endpoint — is what the
    /// agent published, so the two cannot disagree. A frontend that kept its own
    /// copy could adopt a session's model and provider label into the status bar
    /// while the agent went on talking to the endpoint it launched with, and the bar
    /// would confidently name a provider the request never went to.
    pub fn attach_live(&mut self, live: AgentRegistry, key: u64) {
        // Every id this agent's tools mint (a background command, a detached
        // call) comes from the session it now belongs to, so a sub-agent's ids
        // never collide with its parent's or a sibling's.
        self.ctx.ids = live.ids();
        // A session host installs its one ask queue on the registry; every agent
        // attaching to it inherits that queue so delegated asks reach the same
        // broker as the main agent's.
        if let Some(queue) = live.ask_queue() {
            self.ctx.ask = Some(match live.agent_ref(key) {
                Some(owner) => queue.with_owner(owner),
                None => queue,
            });
        }
        // The agent's own TODO, goal and background-task lists, so a frontend
        // showing this agent (or aggregating session-wide background commands)
        // reads *its* live state rather than only the main agent's.
        let todos = Arc::clone(&self.ctx.todos);
        let goal = Arc::clone(&self.ctx.goal);
        let background_tasks = Arc::clone(&self.ctx.background_tasks);
        live.update(key, |e| {
            e.todos = todos;
            e.goal = goal;
            e.background_tasks = background_tasks;
        });
        if key != crate::MAIN_KEY {
            live.hold_delegated_background((
                Arc::clone(&self.ctx.background_tasks),
                self.ctx.background_gate.clone(),
            ));
        }
        self.live_home = Some((live, key));
        self.publish_delegation_runtime();
    }

    pub(super) fn publish_delegation_runtime(&self) {
        {
            let mut runtime = self
                .delegation_runtime
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            // The whole resolved identity, in one assignment — a sub-agent spawned
            // after any switch inherits an endpoint that agrees with itself.
            runtime.public.reference = self.resolved.reference().clone();
            runtime.public.effort = self.client.effort().map(str::to_string);
            runtime.endpoint.resolved = self.resolved.clone();
            runtime.endpoint.effort = self.client.effort().map(str::to_string);
        }
        self.publish_chrome();
    }

    /// Push what this agent is running on into its registry entry — the thing a
    /// frontend renders. Called from every path that changes the model, the
    /// provider, or the endpoint, so a display copy can never go stale.
    pub(crate) fn publish_chrome(&self) {
        let Some((live, key)) = &self.live_home else {
            return; // headless / not displayed: nothing to publish to
        };
        let model = self.client.model.clone();
        let provider = Some(self.provider_name().to_string());
        let base_url = self.client.base_url().to_string();
        let effort = self.client.effort().map(str::to_string);
        let chatgpt_plan = self.resolved.is_chatgpt_plan();
        let window = self.context_window;
        let (auto_compact, reserved) = (self.auto_compact, self.compaction_reserved);
        // The same policy the agent decides with (`maybe_self_compact`), so the
        // gauge's red line cannot drift from where compaction actually fires.
        let auto_compact_at = CompactionPolicy {
            enabled: auto_compact,
            size: self.auto_compact_size,
            window,
            reserved,
            floor: auto_compact_floor(self.preserve_recent_tokens),
        }
        .fire_at();
        live.update(*key, |e| {
            e.model = model;
            e.provider = provider;
            e.base_url = base_url;
            e.chatgpt_plan = chatgpt_plan;
            e.effort = effort;
            e.auto_compact = auto_compact;
            e.compaction_reserved = reserved;
            e.auto_compact_at = auto_compact_at;
            e.usage.context_window = window;
        });
    }

    /// The sub-agents this agent is holding — the frontend steers, displays, and
    /// drives further turns on them through this handle. See [`AgentRegistry`].
    pub fn registry(&self) -> AgentRegistry {
        self.registry.clone()
    }

    /// This agent's canonical-event counter, shared with its registry entry so
    /// turn events and out-of-band records count in one sequence.
    pub fn stamp_source(&self) -> Arc<StampSource> {
        Arc::clone(&self.stamp)
    }
}
