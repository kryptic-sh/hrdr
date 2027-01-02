//! An agent as it stands, and putting that back on a rebuilt one.

use super::*;
use crate::delegation::Reload;

impl Agent {
    /// This agent's conversation and settings, read from the agent itself, so a
    /// `/model` or effort change since it was spawned is in them. What names
    /// the run (its label, profile, folder and usage) is the caller's to fill.
    pub(crate) fn run_state(&self) -> SessionState {
        let params = self.client.params();
        SessionState {
            read_only: self.read_only,
            model: self.model_ref().clone(),
            base_url: self.endpoint_base_url(),
            messages: self.messages_owned(),
            todos: self
                .ctx
                .todos
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
            goal: self
                .ctx
                .goal
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
            acp_session: self.acp_session_binding(),
            run: Some(RunState {
                effort: self.client.effort().map(str::to_string),
                temperature: self.client.temperature,
                top_p: params.top_p,
                seed: params.seed,
                stop: params.stop.clone(),
                max_tokens: params.max_tokens,
                stream_usage: params.include_usage,
                max_steps: self.max_steps,
                context_window: self.context_window,
                agent_prompt: self.agent_prompt.clone(),
                prompt_cache_key: self.prompt_cache_key.clone(),
                sends_prompt_cache_key: self.client.prompt_cache_key().is_some(),
                session_id: self.session_id.clone(),
                system_cache_split: self.client.system_cache_split(),
                unsupported_params: self
                    .unsupported_params
                    .iter()
                    .map(|param| param.as_str().to_string())
                    .collect(),
            }),
            ..Default::default()
        }
    }

    /// Put a saved run back on this agent, which was built for the saved model.
    ///
    /// The history goes in as saved. `from` decides the system prompt: verbatim
    /// within the process that saved it, and otherwise rebuilt from the saved
    /// persona for what this agent may do now. So call this after the last thing
    /// that rebuilds the prompt. A state saved without [`RunState`] changes
    /// nothing.
    ///
    /// Sandbox, tools and credentials are the ones this agent was built with;
    /// the file has no say in them.
    pub(crate) fn restore_run(&mut self, state: &SessionState, from: &Reload) {
        let Some(run) = &state.run else {
            return;
        };
        self.agent_prompt = run.agent_prompt.clone();
        self.max_steps = run.max_steps;
        self.client.set_effort(run.effort.clone());
        self.client.temperature = run.temperature;
        self.client.set_params(hrdr_llm::RequestParams {
            max_tokens: run.max_tokens,
            top_p: run.top_p,
            seed: run.seed,
            stop: run.stop.clone(),
            include_usage: run.stream_usage,
        });
        self.prompt_cache_key = run.prompt_cache_key.clone();
        self.client.set_prompt_cache_key(
            run.sends_prompt_cache_key
                .then(|| run.prompt_cache_key.clone()),
        );
        self.set_session_id(run.session_id.clone());
        self.unsupported_params = hrdr_llm::UnsupportedParam::ALL
            .into_iter()
            .filter(|param| {
                run.unsupported_params
                    .iter()
                    .any(|name| name == param.as_str())
            })
            .collect();
        self.messages = Arc::new(state.messages.clone());
        self.set_acp_session_binding(state.acp_session.clone());
        *self
            .ctx
            .todos
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = state.todos.clone();
        *self
            .ctx
            .goal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = state.goal.clone();
        match from {
            Reload::SameProcess { .. } => {
                self.client.set_system_cache_split(run.system_cache_split);
                self.context_window = run.context_window;
                self.context_window_probed = run.context_window.is_some();
            }
            // Last: the prompt is built from everything set above.
            Reload::NewProcess => self.refresh_system_prompt_in_place(),
        }
    }

    /// Give a jailed agent the private folders its run had, in place of the
    /// empty ones it was just built with. The saved prompt and the history name
    /// them. Does nothing outside jail.
    pub(crate) fn adopt_jail_dirs(&mut self, (scratch, output): (PathBuf, PathBuf)) {
        let Some(built) = &mut self.isolated_dirs else {
            return;
        };
        let (empty_scratch, empty_output) =
            std::mem::replace(built, (scratch.clone(), output.clone()));
        // Only an empty folder goes; a failure leaves it for the sweep.
        let _ = std::fs::remove_dir(empty_scratch);
        let _ = std::fs::remove_dir(empty_output);
        self.ctx.scratch_dir = Some(scratch);
        self.ctx.output_dir = Some(output);
        self.rebuild_sandbox_policy(self.ctx.sandbox.mode);
    }
}
