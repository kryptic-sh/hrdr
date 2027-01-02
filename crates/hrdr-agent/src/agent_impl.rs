//! `Agent`'s settings, tool registration and read accessors here;
//! `new` and the rest in the child modules.

mod acp_session;
mod construction;
mod context_window;
mod conversation;
mod live;
mod mcp;
mod model;
pub use model::SwitchOutcome;
mod notices;
mod refresh;
mod run_state;

use super::*;
#[cfg(test)]
pub(crate) use model::apply_chatgpt_model_capabilities_from;

impl Agent {
    /// Names of the sub-agents this agent can delegate to (for `@name` mention
    /// routing in the frontend). Empty when delegation is disabled.
    pub fn agent_names(&self) -> &[String] {
        &self.agent_names
    }

    /// The agent's registered tool names — what the built-in skill gate checks a
    /// built-in skill's required tools against, for the prompt listing, the
    /// `skill` tool and a frontend's `:name` surfaces.
    pub fn skill_tool_names(&self) -> Vec<String> {
        self.skill_tools
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// The shared cell behind [`Self::skill_tool_names`], cloned onto
    /// [`AgentHandle`] so a frontend reads the live tool names without taking
    /// the agent lock.
    pub(crate) fn skill_tools(&self) -> skills::SharedToolNames {
        Arc::clone(&self.skill_tools)
    }

    /// A clone of the current TODO list.
    pub fn todos_owned(&self) -> Vec<TodoItem> {
        self.todos().lock().map(|t| t.clone()).unwrap_or_default()
    }

    /// Status of the post-edit LSP layer for `/doctor`: the mode, the per-edit
    /// wait, the `auto` idle window, and one row per configured server, or `None`
    /// when the agent has no registry: diagnostics are off, or the effective
    /// sandbox mode is `jail`, which builds none whatever `lsp_mode` says.
    pub async fn lsp_statuses(
        &self,
    ) -> Option<(LspMode, u64, u64, Vec<hrdr_tools::LspServerReport>)> {
        let reg = self.ctx.lsp.as_ref()?;
        Some((
            self.lsp_mode,
            reg.wait_secs(),
            self.lsp_idle_secs,
            reg.statuses().await,
        ))
    }

    /// Working directory the tools operate in.
    pub fn cwd(&self) -> std::path::PathBuf {
        self.ctx.cwd.clone()
    }

    /// The resolved filesystem confinement this agent's tools are held to — the
    /// same `Arc` every tool call reads, so a frontend cannot be looking at a
    /// policy the tools do not have.
    pub fn sandbox_policy(&self) -> Arc<hrdr_tools::SandboxPolicy> {
        Arc::clone(&self.ctx.sandbox)
    }

    /// Whether this agent is read-only scoped — its registry was pruned to the
    /// read-only tool set, so it holds no writers.
    pub fn read_only(&self) -> bool {
        self.read_only
    }

    /// Active shell guardrails as `(pattern, message)` pairs — built-ins plus
    /// any `[[guardrails]]` config extras (for `/guardrails`) — followed by any
    /// config entry whose regex did not compile, marked as not active. A rule
    /// that silently failed to load looks exactly like one that was never
    /// written; listing it is what tells the two apart.
    pub fn guardrail_specs(&self) -> Vec<(String, String)> {
        self.ctx
            .guardrails
            .iter()
            .map(|g| (g.pattern.as_str().to_string(), g.message.clone()))
            .chain(
                self.invalid_guardrails
                    .iter()
                    .map(|(pattern, err)| (pattern.clone(), format!("NOT ACTIVE — {err}"))),
            )
            .collect()
    }

    /// Register a frontend-owned tool only for the trusted interactive main agent.
    ///
    /// Construction-time scoping remains authoritative: this cannot widen an
    /// allow-list, a read-only agent, or a jail.
    pub fn register_tool(&mut self, tool: Arc<dyn hrdr_tools::Tool>) -> bool {
        if self.delegated
            || self.read_only
            || self.sandbox_mode == hrdr_tools::SandboxMode::Jail
            || self
                .allowed_tools
                .as_ref()
                .is_some_and(|allowed| !allowed.iter().any(|name| name == tool.name()))
        {
            return false;
        }
        self.tools.register(tool);
        self.refresh_system_prompt_in_place();
        true
    }

    /// Registered tools as `(name, description)` pairs.
    pub fn tools(&self) -> Vec<(String, String)> {
        self.tools
            .defs()
            .into_iter()
            .map(|d| (d.function.name, d.function.description))
            .collect()
    }

    /// Sampling temperature, if set.
    pub fn temperature(&self) -> Option<f32> {
        self.client.temperature
    }

    /// Whether prompt caching is active for the current endpoint (see
    /// [`resolve_cache_mode`]).
    pub fn prompt_cache_active(&self) -> bool {
        resolve_cache_mode(self.prompt_cache.as_deref(), self.client.base_url())
            == hrdr_llm::CacheMode::Ephemeral
    }

    /// Set (or clear) the sampling temperature.
    pub fn set_temperature(&mut self, t: Option<f32>) {
        self.client.temperature = t;
    }

    /// Set (or clear) the reasoning-effort label. Sent as `reasoning_effort` on
    /// each request when it names a known level; other labels are display-only.
    pub fn set_effort(&mut self, effort: Option<String>) {
        self.client.set_effort(effort);
        self.publish_delegation_runtime();
    }

    /// Whether tool-result path labels use Unix-style separators.
    pub fn unix_style_paths(&self) -> bool {
        self.ctx.unix_style_paths
    }

    /// Set path-label presentation for subsequent tool calls and the system prompt.
    pub fn set_unix_style_paths(&mut self, enabled: bool) {
        if self.ctx.unix_style_paths != enabled {
            self.ctx.unix_style_paths = enabled;
            self.refresh_system_prompt_in_place();
        }
    }

    /// Shared TODO list, mutated by `todo_create` and `todo_update`.
    pub fn todos(&self) -> Arc<Mutex<Vec<TodoItem>>> {
        self.ctx.todos.clone()
    }

    /// The session's one goal, set by the goal tools, read by the goal
    /// reminders.
    pub fn goal(&self) -> Arc<Mutex<Option<Goal>>> {
        self.ctx.goal.clone()
    }

    /// The goal when it drives the goal reminders — `pending`, not paused —
    /// cloned out of the shared slot.
    pub(crate) fn active_goal(&self) -> Option<Goal> {
        self.ctx
            .goal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .filter(Goal::is_active)
    }

    /// Shared registry of detached background sub-agents (for the frontend's
    /// live panel). Mutated by the `task` tool's `background` mode.
    pub fn background_tasks(&self) -> Arc<Mutex<Vec<hrdr_tools::BackgroundTask>>> {
        self.ctx.background_tasks.clone()
    }

    /// The shared switch that decides what an aborted turn does with its
    /// in-flight tool calls: [`hrdr_tools::ParkIntent::Kill`] (the default) or
    /// [`hrdr_tools::ParkIntent::Park`]. A frontend stores `Park` immediately
    /// before aborting a turn so the detachable calls it has running finish in
    /// the background instead of dying with it; the agent stores `Kill` again
    /// when the next turn starts, so a stale switch can never park a later
    /// abort.
    pub fn park_intent(&self) -> Arc<std::sync::atomic::AtomicU8> {
        Arc::clone(&self.ctx.park_intent)
    }

    /// The calls a `Park` abort is letting finish instead of killing — see
    /// [`hrdr_tools::ParkWaitOuts`]. The frontend that issued the abort awaits
    /// them before it starts the turn it interrupted for.
    pub fn park_waitouts(&self) -> Arc<hrdr_tools::ParkWaitOuts> {
        Arc::clone(&self.ctx.park_waitouts)
    }

    /// Attach the frontend's interactive question queue so the `ask` tool can
    /// put questions in front of the user; each one is queued and the tool
    /// returns at once. Headless runs leave this unset (`None`), causing `ask`
    /// to fail immediately with a "no interactive user" error.
    pub fn set_ask_queue(&mut self, queue: Option<hrdr_tools::AskQueue>) {
        self.ctx.ask = queue;
    }

    /// Attach the interactive frontend's rebirth hook so the `rebirth` tool can
    /// ask it to restart the session in place. Headless runs and sub-agents
    /// leave this unset (`None`), causing `rebirth` to refuse immediately.
    pub fn set_rebirth_hook(&mut self, hook: Option<hrdr_tools::RebirthHook>) {
        self.ctx.rebirth = hook;
    }

    /// Set what happens after this agent's turn ends for a background report
    /// ([`hrdr_tools::ToolContext::after_turn_end`]). Only a frontend that wakes
    /// or waits for its main agent sets [`hrdr_tools::AfterTurnEnd::Woken`] or
    /// [`hrdr_tools::AfterTurnEnd::WaitedFor`].
    pub fn set_after_turn_end(&mut self, after_turn_end: hrdr_tools::AfterTurnEnd) {
        self.ctx.after_turn_end = after_turn_end;
    }

    /// See [`Self::set_after_turn_end`].
    pub fn after_turn_end(&self) -> hrdr_tools::AfterTurnEnd {
        self.ctx.after_turn_end
    }

    /// Set how long a completed TODO lingers before ageing out (a frontend may
    /// carry the user's preference for this).
    pub fn set_todo_ttl(&mut self, ttl: u64) {
        self.todo_ttl = ttl;
    }
}
