//! A turn run by an ACP-backed provider instead of the built-in loop.

use super::*;
use crate::acp;
use crate::budget::acp_budget_unenforceable_notice;

impl Agent {
    /// Refuse to start anything more for a retired agent.
    fn ensure_not_retired(&self) -> Result<()> {
        if self.servers.is_retired() {
            anyhow::bail!("the agent was replaced: no ACP session is started for it");
        }
        Ok(())
    }

    /// Under `max_cost` on metered billing: refuse (or, under `allow_unpriced`,
    /// warn once and allow) an ACP agent known to report no cost. The
    /// cap-exhausted check runs first.
    fn acp_metered_budget_preflight<F>(
        &mut self,
        spec: &acp::AcpServerSpec,
        reported_no_cost: bool,
        on_event: &mut F,
    ) -> Result<()>
    where
        F: FnMut(AgentEvent),
    {
        self.budget_cap_check()?;
        if spec.reports_cost && !reported_no_cost {
            return Ok(());
        }
        let model = self.resolved.reference().to_string();
        if !self.allow_unpriced {
            return Err(UnpricedBudgetRefusal { model }.into());
        }
        self.announce(acp_budget_unenforceable_notice(&model));
        for notice in self.take_pending_notices() {
            on_event(AgentEvent::Notice(notice));
        }
        Ok(())
    }

    /// Lazily spawn (or reuse) the live ACP session for `spec` and `self.ctx.cwd`.
    /// When only the requested model ID changed on the same ACP provider, switch
    /// the model on the existing session instead of recreating it: through
    /// `session/set_config_option` when the session advertised no `models` state
    /// and has a `category: "model"` config option, otherwise `session/set_model`
    /// with a `-32601` fallback to the config option. The model state prefers the
    /// legacy `models` state and falls back to a `category: "model"`
    /// `configOptions` entry; the mode state prefers a `category: "mode"`
    /// `configOptions` entry and falls back to the legacy `modes` state. When a
    /// persisted ACP session binding is pending for `spec.name`, tries
    /// `session/resume` (preferred) or `session/load` before
    /// falling back to `session/new`. The last of what it returns is whether the
    /// session is new, so that the agent has seen nothing of the conversation.
    async fn ensure_acp_session<F>(
        &mut self,
        spec: &acp::AcpServerSpec,
        on_event: &mut F,
    ) -> Result<(Arc<acp::AcpClient>, String, bool)>
    where
        F: FnMut(AgentEvent),
    {
        if self.servers.is_retired() {
            // The session kept from before goes, its tool bridge with it.
            self.set_acp_session(None);
        }
        self.ensure_not_retired()?;
        let requested_model = self.resolved.reference().model().to_string();
        if let Some(session) = self.acp_session.as_mut()
            && session.spec == *spec
            && session.cwd == self.ctx.cwd
        {
            if requested_model != DEFAULT_MODEL
                && session.model_id.as_deref() != Some(requested_model.as_str())
            {
                let switched = switch_acp_model(
                    &session.client,
                    &session.session_id,
                    session.models_advertised,
                    &session.config_options,
                    &requested_model,
                )
                .await
                .map_err(|err| acp::acp_auth_required_error(spec, &session.auth_methods, err));
                match switched {
                    Ok(updated) => {
                        session.model_id = Some(requested_model);
                        if let Some(updated) = updated {
                            // A reply that carries a model option's current value
                            // wins over the requested id; `apply_config_options`
                            // takes it from `updated`.
                            session.apply_config_options(updated);
                        }
                    }
                    // An authRequired reply leaves the live session alive so
                    // the caller can authenticate and retry; any other error
                    // drops the broken session.
                    Err(err @ acp::AcpError::AuthRequired { .. }) => return Err(err.into()),
                    Err(err) => {
                        self.set_acp_session(None);
                        return Err(err.into());
                    }
                }
            }
            return Ok((
                Arc::clone(&session.client),
                session.session_id.clone(),
                false,
            ));
        }

        // Different provider spec or cwd: tear down any prior session before
        // starting a new one.
        self.set_acp_session(None);
        let client = match self.acp_client_override.take() {
            Some(injected) => injected,
            None => Arc::new(acp::AcpClient::spawn(
                spec,
                &self.ctx.cwd,
                self.sandbox_mode,
            )?),
        };
        self.servers.hold_acp(&client);
        let init = client.initialize().await?;
        let auth_methods = init.parsed_auth_methods();
        acp::authenticate_acp_client(&client, spec, &init)
            .await
            .map_err(|err| acp::acp_auth_required_error(spec, &auth_methods, err))?;
        // The reply lands in the connection's quota snapshot; the session does
        // not wait for it. Sent only when the agent advertised `quota`.
        client.request_quota_status().await?;
        // With no configured `billing`, read the auth kind once now that the
        // agent has advertised (or not) the `auth.status` capability.
        if !spec.billing_configured {
            client.request_auth_status().await;
        }

        let mut mcp_servers = Vec::new();
        self.ensure_not_retired()?;
        // The bridge backs whichever transport the agent supports: direct HTTP
        // when it advertises `mcpCapabilities.http`, else the stdio
        // `hrdr __acp-mcp-proxy` fallback (stdio MCP is mandatory in ACP).
        let mut mcp_bridge = match acp::mcp_bridge::AcpMcpBridge::start(
            &self.tools,
            self.ctx.clone(),
            self.servers.clone(),
        )
        .await
        {
            Ok(bridge) => bridge,
            Err(err) => {
                on_event(AgentEvent::Notice(format!(
                    "ACP hrdr MCP bridge failed to start ({err}); continuing without bridged hrdr tools"
                )));
                None
            }
        };
        let stdio_program = if mcp_bridge.is_some() && !init.supports_http_mcp() {
            match hrdr_tools::resolve_current_exe() {
                Ok(program) => Some(program),
                Err(err) => {
                    on_event(AgentEvent::Notice(format!(
                        "ACP agent does not support HTTP MCP and hrdr could not resolve its own \
                         executable ({err}); continuing without bridged hrdr tools"
                    )));
                    mcp_bridge = None;
                    None
                }
            }
        } else {
            None
        };
        if let Some(bridge) = &mcp_bridge {
            if init.supports_http_mcp() {
                mcp_servers.push(bridge.acp_server_entry());
            } else if let Some(program) = &stdio_program {
                mcp_servers.push(bridge.acp_stdio_server_entry(program));
            }
        }
        if let Some(bridge) = &mcp_bridge {
            self.servers.hold_bridge(bridge.accept_handle());
        }
        for entry in acp::mcp_bridge::forward_user_mcp_servers(
            &self.mcp_configs,
            init.supports_http_mcp(),
            init.supports_sse_mcp(),
        ) {
            if mcp_bridge.is_some()
                && entry.get("name").and_then(serde_json::Value::as_str) == Some("hrdr")
            {
                continue;
            }
            mcp_servers.push(entry);
        }
        let session_meta = if init.supports_antigravity_system_prompt_append() {
            mcp_bridge.as_ref().map(|bridge| {
                serde_json::json!({
                    "antigravity": {
                        "systemPrompt": {
                            "append": bridge.system_prompt_append_hint(),
                        }
                    }
                })
            })
        } else {
            None
        };

        self.ensure_not_retired()?;
        let resumed = match self.pending_acp_resume.take() {
            Some(saved) if saved.provider == spec.name => {
                if init.supports_resume_session() {
                    match client
                        .session_resume_with_options(
                            &saved.session_id,
                            &self.ctx.cwd,
                            mcp_servers.clone(),
                            session_meta.clone(),
                        )
                        .await
                    {
                        Ok(loaded) => {
                            let tier = loaded.acp_tier();
                            Some((
                                saved.session_id,
                                loaded.models,
                                loaded.modes,
                                loaded.config_options,
                                tier,
                                saved.reported_cost,
                            ))
                        }
                        Err(acp::AcpError::Rpc(rpc)) if rpc.code == acp::ACP_AUTH_REQUIRED_CODE => {
                            // The session was not missing: the user is not
                            // authenticated, so keep the binding and surface
                            // the auth error instead of starting a fresh
                            // session.
                            self.pending_acp_resume = Some(saved);
                            return Err(acp::acp_auth_required_error(
                                spec,
                                &auth_methods,
                                acp::AcpError::Rpc(rpc),
                            )
                            .into());
                        }
                        Err(acp::AcpError::Rpc(err)) => {
                            on_event(AgentEvent::Notice(format!(
                                "ACP session/resume failed for `{}` ({err}); starting a fresh session",
                                saved.session_id
                            )));
                            None
                        }
                        Err(err) => {
                            self.pending_acp_resume = Some(saved);
                            return Err(err.into());
                        }
                    }
                } else if init.supports_load_session() {
                    match client
                        .session_load_with_options(
                            &saved.session_id,
                            &self.ctx.cwd,
                            mcp_servers.clone(),
                            session_meta.clone(),
                        )
                        .await
                    {
                        Ok(loaded) => {
                            let tier = loaded.acp_tier();
                            Some((
                                saved.session_id,
                                loaded.models,
                                loaded.modes,
                                loaded.config_options,
                                tier,
                                saved.reported_cost,
                            ))
                        }
                        Err(acp::AcpError::Rpc(rpc)) if rpc.code == acp::ACP_AUTH_REQUIRED_CODE => {
                            // As for session/resume: a missing login is not a
                            // missing session, so keep the binding.
                            self.pending_acp_resume = Some(saved);
                            return Err(acp::acp_auth_required_error(
                                spec,
                                &auth_methods,
                                acp::AcpError::Rpc(rpc),
                            )
                            .into());
                        }
                        Err(acp::AcpError::Rpc(err)) => {
                            on_event(AgentEvent::Notice(format!(
                                "ACP session/load failed for `{}` ({err}); starting a fresh session",
                                saved.session_id
                            )));
                            None
                        }
                        Err(err) => {
                            self.pending_acp_resume = Some(saved);
                            return Err(err.into());
                        }
                    }
                } else {
                    None
                }
            }
            Some(_) | None => None,
        };

        self.ensure_not_retired()?;
        let is_new = resumed.is_none();
        // A reattached session counts on from the cost saved with its binding.
        let (session_id, models_state, modes_state, config_options, tier, reported_cost) =
            match resumed {
                Some(resumed) => resumed,
                None => {
                    let created = client
                        .session_new_with_options(&self.ctx.cwd, mcp_servers, session_meta)
                        .await
                        .map_err(|err| acp::acp_auth_required_error(spec, &auth_methods, err))?;
                    let tier = created.acp_tier();
                    (
                        created.session_id,
                        created.models,
                        created.modes,
                        created.config_options,
                        tier,
                        std::collections::BTreeMap::new(),
                    )
                }
            };

        let models_advertised = models_state.is_some();
        let models = models_state.or_else(|| acp::config_options_model_state(&config_options));
        let mut modes = acp::config_options_mode_state(&config_options).or(modes_state);
        let mut config_options = config_options;
        let mut model_id = models
            .as_ref()
            .and_then(|models| models.current_model_id.clone());
        if requested_model != DEFAULT_MODEL && model_id.as_deref() != Some(requested_model.as_str())
        {
            let set_model = switch_acp_model(
                &client,
                &session_id,
                models_advertised,
                &config_options,
                &requested_model,
            )
            .await
            .map_err(|err| acp::acp_auth_required_error(spec, &auth_methods, err));
            match set_model {
                Ok(updated) => {
                    model_id = updated
                        .as_deref()
                        .and_then(acp::config_options_model_state)
                        .and_then(|state| state.current_model_id)
                        .filter(|id| !id.trim().is_empty())
                        .or(Some(requested_model));
                    if let Some(updated) = updated {
                        if let Some(synced) = acp::config_options_mode_state(&updated) {
                            modes = Some(synced);
                        }
                        config_options = updated;
                    }
                }
                // The resume binding is already taken from the pending slot and
                // the session is not live yet, so an authRequired reply gives
                // the binding back before the turn fails.
                Err(err @ acp::AcpError::AuthRequired { .. }) => {
                    self.pending_acp_resume = Some(PersistedAcpSession {
                        provider: spec.name.clone(),
                        session_id,
                        reported_cost,
                    });
                    return Err(err.into());
                }
                Err(err) => return Err(err.into()),
            }
        }
        self.set_acp_session(Some(acp::session::AcpSession {
            spec: spec.clone(),
            cwd: self.ctx.cwd.clone(),
            client: Arc::clone(&client),
            session_id: session_id.clone(),
            model_id,
            modes,
            config_options,
            models_advertised,
            tier,
            available_commands: Vec::new(),
            auth_methods,
            cost: Arc::new(std::sync::Mutex::new(acp::cost::AcpCostTracker::seeded(
                reported_cost,
            ))),
            reported_no_cost: false,
            supports_image_prompt: init.supports_image_prompt(),
            reopenable: init.supports_resume_session() || init.supports_load_session(),
            _mcp_bridge: mcp_bridge,
        }));
        // The mode an unloaded agent's session was in.
        if let Some(mode) = self.pending_acp_mode.take()
            && let Err(e) = self.set_acp_mode(&mode).await
        {
            on_event(AgentEvent::Notice(format!(
                "could not restore ACP mode `{mode}`: {e:#}"
            )));
        }
        Ok((client, session_id, is_new))
    }

    /// What a turn sends to an ACP agent, which keeps its own history: the turn's
    /// message (`prompt_start` on), with the unsent notes pushed between turns ahead
    /// of it. A turn that brings no message answers the last one, if that is a user
    /// message. A `new_session` has seen none, so it is sent all since the last
    /// message that is not the user's; one that goes on, or is resumed, has the
    /// earlier ones.
    fn acp_prompt(&self, prompt_start: usize, new_session: bool) -> Vec<acp::ContentBlock> {
        let prompt_start = if prompt_start < self.messages.len() {
            prompt_start
        } else {
            let unanswered = self
                .messages
                .iter()
                .rev()
                .take_while(|m| m.role == Role::User)
                .count();
            prompt_start
                - if new_session {
                    unanswered
                } else {
                    unanswered.min(1)
                }
        };
        let fresh: Vec<ChatMessage> = self.messages[..prompt_start]
            .iter()
            .filter(|m| m.origin == MessageOrigin::Note)
            .chain(&self.messages[prompt_start..])
            .cloned()
            .collect();
        acp::session::messages_to_acp_blocks(&fresh)
    }

    /// Execute one turn against an ACP-backed provider, mapping streaming
    /// `session/update` notifications and `session/request_permission` callbacks
    /// onto `hrdr`'s standard [`AgentEvent`] and [`hrdr_tools::AskQueue`] seams.
    pub(super) async fn run_acp_turn<F>(
        &mut self,
        spec: &acp::AcpServerSpec,
        prompt_start: usize,
        on_event: &mut F,
    ) -> Result<()>
    where
        F: FnMut(AgentEvent),
    {
        struct AcpToolState {
            id: String,
            name: String,
            started: bool,
            ended: bool,
        }

        // Looked at first, so that a turn with nothing to send opens no session.
        if self.acp_prompt(prompt_start, false).is_empty() {
            self.fire_turn_end_hooks(on_event).await;
            self.release_finished_subagents();
            self.age_todos();
            self.reset_park_intent();
            on_event(AgentEvent::TurnDone);
            return Ok(());
        }

        // A retired agent answers this before any budget check, so a
        // replaced metered agent never reports a cost error for a turn it will
        // not run.
        self.ensure_not_retired()?;

        // A metered agent's cost is real spend on the shared counter, so the
        // session's cap stops it like any priced call. A subscription's cost
        // is never counted, so the cap does not apply to it. A configured
        // `metered` is checked before any session opens; with `billing` unset
        // the effective billing is known only once the connection reports it.
        if self.max_cost.is_some()
            && spec.billing_configured
            && spec.billing == acp::AcpBilling::Metered
        {
            let reported_no_cost = self.acp_session.as_ref().is_some_and(|session| {
                session.spec == *spec && session.cwd == self.ctx.cwd && session.reported_no_cost
            });
            self.acp_metered_budget_preflight(spec, reported_no_cost, on_event)?;
        }

        let (client, session_id, new_session) = self.ensure_acp_session(spec, on_event).await?;
        let billing = acp::cost::AcpBillingResolver::new(Arc::clone(&client), spec);
        if self.max_cost.is_some()
            && !spec.billing_configured
            && billing.effective() == acp::AcpBilling::Metered
        {
            let reported_no_cost = self
                .acp_session
                .as_ref()
                .is_some_and(|session| session.reported_no_cost);
            self.acp_metered_budget_preflight(spec, reported_no_cost, on_event)?;
        }
        let mut prompt_blocks = self.acp_prompt(prompt_start, new_session);
        if !self
            .acp_session
            .as_ref()
            .is_none_or(|session| session.supports_image_prompt)
        {
            let before = prompt_blocks.len();
            prompt_blocks.retain(|block| !matches!(block, acp::ContentBlock::Image { .. }));
            let dropped = before - prompt_blocks.len();
            if dropped > 0 {
                let noun = if dropped == 1 {
                    "attachment"
                } else {
                    "attachments"
                };
                on_event(AgentEvent::Notice(format!(
                    "ACP agent does not advertise image prompt support; omitted {dropped} image {noun}"
                )));
                prompt_blocks.push(acp::ContentBlock::text(format!(
                    "[{dropped} image {noun} omitted: this ACP agent does not advertise image prompt support]"
                )));
            }
        }
        // Marked before the prompt is awaited, so one stopped there (Esc) is not
        // sent twice.
        let carried = self.mark_notes_carried();
        let auto_approve = self.sandbox_mode == hrdr_tools::SandboxMode::None;
        let ask_queue = self.ctx.ask.clone();
        let todos_arc = Arc::clone(&self.ctx.todos);
        let session_ids = self.ctx.ids.clone();

        let mut cancel_guard = acp::session::AcpCancelGuard {
            client: Arc::clone(&client),
            session_id: session_id.clone(),
            completed: false,
        };

        let mut assistant_text = String::new();
        let mut assistant_reasoning = String::new();
        let mut tool_states: Vec<AcpToolState> = Vec::new();
        let mut first_payload: Option<std::time::Instant> = None;
        let mut latest_context_window: Option<u32> = None;
        let mut latest_used_tokens: Option<u32> = None;
        let mut latest_turn_usage: Option<acp::AcpUsage> = None;
        let mut turn_cost = acp::cost::AcpTurnCost::new(
            self.acp_session
                .as_ref()
                .map(|session| Arc::clone(&session.cost))
                .unwrap_or_default(),
            Arc::clone(&self.cost_total),
            billing.clone(),
            self.provider_name().to_string(),
            self.model_ref().model().to_string(),
        );
        let mut latest_mode_id: Option<String> = None;
        let mut latest_available_commands: Option<Vec<acp::AcpCommandInfo>> = None;
        let mut latest_config_options: Option<Vec<acp::AcpConfigOption>> = None;
        // Whether the latest mode or config option update arrived last on the
        // wire, so a later `config_option_update` with a mode option wins over
        // an earlier `current_mode_update` (and vice versa).
        let mut mode_update_after_config = false;
        let max_cost = self.max_cost;
        let cost_total = Arc::clone(&self.cost_total);
        let cancel_client = Arc::clone(&client);
        let cancel_session_id = session_id.clone();
        let mut mid_turn_cap_hit: Option<BudgetCapReached> = None;

        let prompt_result = client
            .session_prompt(
                &session_id,
                prompt_blocks,
                |notification| match notification.update {
                    acp::SessionUpdate::AgentMessageChunk {
                        content: acp::ContentBlock::Text { text },
                    } => {
                        if !text.is_empty() {
                            first_payload.get_or_insert_with(std::time::Instant::now);
                            assistant_text.push_str(&text);
                            on_event(AgentEvent::Text(text));
                        }
                    }
                    acp::SessionUpdate::AgentThoughtChunk {
                        content: acp::ContentBlock::Text { text },
                    } => {
                        if !text.is_empty() {
                            first_payload.get_or_insert_with(std::time::Instant::now);
                            assistant_reasoning.push_str(&text);
                            on_event(AgentEvent::Reasoning(text));
                        }
                    }
                    acp::SessionUpdate::ToolCall {
                        tool_call_id,
                        title,
                        kind,
                        status,
                        raw_input,
                        locations,
                    } => {
                        first_payload.get_or_insert_with(std::time::Instant::now);
                        let name = acp::tools::canonical_tool_kind(kind.as_deref());

                        let state = if let Some(existing) =
                            tool_states.iter_mut().find(|t| t.id == tool_call_id)
                        {
                            existing
                        } else {
                            tool_states.push(AcpToolState {
                                id: tool_call_id.clone(),
                                name,
                                started: false,
                                ended: false,
                            });
                            tool_states.last_mut().expect("just pushed")
                        };

                        if !state.started {
                            state.started = true;
                            let args = acp::tools::format_acp_tool_args(
                                &state.name,
                                title.as_deref(),
                                raw_input.as_ref(),
                                &locations,
                            );
                            on_event(AgentEvent::ToolStart {
                                id: tool_call_id.clone(),
                                name: state.name.clone(),
                                args,
                            });
                        }
                        if matches!(
                            status.as_deref(),
                            Some("completed" | "failed" | "error" | "cancelled")
                        ) && !state.ended
                        {
                            state.ended = true;
                            on_event(AgentEvent::ToolEnd {
                                id: tool_call_id,
                                name: state.name.clone(),
                                result: String::new(),
                                ok: matches!(status.as_deref(), Some("completed")),
                            });
                        }
                    }
                    acp::SessionUpdate::ToolCallUpdate {
                        tool_call_id,
                        title,
                        kind,
                        status,
                        raw_input,
                        raw_output,
                        content,
                        locations,
                    } => {
                        first_payload.get_or_insert_with(std::time::Instant::now);
                        let state = if let Some(existing) =
                            tool_states.iter_mut().find(|t| t.id == tool_call_id)
                        {
                            existing
                        } else {
                            let name = acp::tools::canonical_tool_kind(kind.as_deref());
                            tool_states.push(AcpToolState {
                                id: tool_call_id.clone(),
                                name,
                                started: false,
                                ended: false,
                            });
                            tool_states.last_mut().expect("just pushed")
                        };

                        if !state.started {
                            state.started = true;
                            let args = acp::tools::format_acp_tool_args(
                                &state.name,
                                title.as_deref(),
                                raw_input.as_ref(),
                                &locations,
                            );
                            on_event(AgentEvent::ToolStart {
                                id: tool_call_id.clone(),
                                name: state.name.clone(),
                                args,
                            });
                        }

                        let output = acp::session::format_acp_tool_output(
                            raw_output.as_ref(),
                            content.as_ref(),
                        );
                        if matches!(
                            status.as_deref(),
                            Some("completed" | "failed" | "error" | "cancelled")
                        ) {
                            if !state.ended {
                                state.ended = true;
                                on_event(AgentEvent::ToolEnd {
                                    id: tool_call_id,
                                    name: state.name.clone(),
                                    result: output,
                                    ok: matches!(status.as_deref(), Some("completed")),
                                });
                            }
                        } else if !output.is_empty() && !state.ended {
                            on_event(AgentEvent::ToolOutput {
                                id: tool_call_id,
                                chunk: output,
                            });
                        }
                    }
                    update @ acp::SessionUpdate::UsageUpdate { used, size, .. } => {
                        if let Some(sz) = size
                            && sz > 0
                        {
                            latest_context_window = Some(sz.min(u32::MAX as u64) as u32);
                        }
                        if let Some(u) = used {
                            latest_used_tokens = Some(u.min(u32::MAX as u64) as u32);
                        }
                        if let Some(turn_usage) = update.usage_update_turn_usage() {
                            latest_turn_usage = Some(turn_usage);
                        }
                        if let acp::SessionUpdate::UsageUpdate {
                            cost: Some(cost), ..
                        } = update
                        {
                            turn_cost.report(&cost);
                            if let Some(cap) = max_cost
                                && billing.effective() == acp::AcpBilling::Metered
                                && mid_turn_cap_hit.is_none()
                            {
                                let spent = *cost_total.lock().unwrap_or_else(|p| p.into_inner());
                                if spent >= cap {
                                    mid_turn_cap_hit = Some(BudgetCapReached {
                                        spent_usd: spent,
                                        cap_usd: cap,
                                    });
                                    if let Ok(handle) = tokio::runtime::Handle::try_current() {
                                        let client = Arc::clone(&cancel_client);
                                        let session_id = cancel_session_id.clone();
                                        handle.spawn(async move {
                                            let _ = client.session_cancel(&session_id).await;
                                        });
                                    }
                                }
                            }
                        }
                    }
                    acp::SessionUpdate::Plan { entries } => {
                        let todos = {
                            let mut guard = todos_arc
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            let todos = acp::tools::acp_plan_entries_to_todos(
                                &entries,
                                guard.as_slice(),
                                &session_ids,
                            );
                            *guard = todos.clone();
                            todos
                        };
                        on_event(AgentEvent::TodoUpdated(todos));
                    }
                    acp::SessionUpdate::CurrentModeUpdate { current_mode_id } => {
                        if !current_mode_id.trim().is_empty() {
                            latest_mode_id = Some(current_mode_id);
                            mode_update_after_config = true;
                        }
                    }
                    acp::SessionUpdate::ConfigOptionUpdate { config_options } => {
                        latest_config_options = Some(config_options);
                        mode_update_after_config = false;
                    }
                    acp::SessionUpdate::AvailableCommandsUpdate { available_commands } => {
                        latest_available_commands = Some(available_commands);
                    }
                    acp::SessionUpdate::AgentMessageChunk { .. }
                    | acp::SessionUpdate::AgentThoughtChunk { .. }
                    | acp::SessionUpdate::SessionInfoUpdate { .. }
                    | acp::SessionUpdate::Notice { .. }
                    | acp::SessionUpdate::SubagentUpdate { .. }
                    | acp::SessionUpdate::SessionMessage { .. }
                    | acp::SessionUpdate::SessionMessageChunk { .. }
                    | acp::SessionUpdate::CompactionUpdate { .. }
                    | acp::SessionUpdate::CompactionSummaryChunk { .. }
                    | acp::SessionUpdate::PlanUpdate { .. }
                    | acp::SessionUpdate::PlanRemoved { .. }
                    | acp::SessionUpdate::Unknown => {}
                },
                |params| {
                    let ask = ask_queue.clone();
                    acp::session::resolve_acp_permission(params, auto_approve, ask)
                },
            )
            .await;

        cancel_guard.completed = true;
        // A budget-cancelled turn ran, so its carried notes were delivered.
        if prompt_result.is_err() && mid_turn_cap_hit.is_none() {
            self.unmark_notes(&carried);
        }
        // The turn's cost was charged as it was reported; whatever the outcome,
        // it is recorded below. A metered turn that succeeded, or streamed any
        // text, thought or tool call, without reporting a USD cost ran
        // uncounted, so the session total is only a floor from here on. One
        // that failed before streaming anything spent nothing.
        let cost_usd = turn_cost.settle();
        let did_work = prompt_result.is_ok() || first_payload.is_some();
        if billing.effective() == acp::AcpBilling::Metered && cost_usd.is_none() && did_work {
            self.cost_partial
                .store(true, std::sync::atomic::Ordering::Relaxed);
            if let Some(session) = self.acp_session.as_mut() {
                session.reported_no_cost = true;
            }
        }
        // A spent quota (`-32003`) is the agent's answer, not a broken
        // transport: the session and its quota snapshot stay for the next turn,
        // so the turn's session state is applied and its tools settled before
        // the error is returned.
        let quota_exceeded = match &prompt_result {
            Err(acp::AcpError::Rpc(rpc)) => acp::quota::quota_exceeded(rpc).map(|data| {
                let pools = client.quota_snapshot().map(|s| s.pools).unwrap_or_default();
                acp::quota::describe_quota_exceeded(&rpc.message, &data, &pools)
            }),
            _ => None,
        };
        let prompt_result = match prompt_result {
            Ok(result) => Ok(result),
            Err(err) if mid_turn_cap_hit.is_some() || quota_exceeded.is_some() => Err(err),
            Err(err) => {
                let err = acp::acp_auth_required_error(
                    spec,
                    self.acp_session
                        .as_ref()
                        .map(|session| session.auth_methods.as_slice())
                        .unwrap_or_default(),
                    err,
                );
                // An authRequired reply is the agent's answer, not a broken
                // transport: keep the live session so the persisted binding
                // survives and the caller can authenticate and retry. Any
                // other error drops the transport/subprocess so the next turn
                // starts fresh instead of reusing a dead handle.
                if !matches!(err, acp::AcpError::AuthRequired { .. }) {
                    self.set_acp_session(None);
                }
                self.record_failed_acp_turn_cost(cost_usd, on_event);
                return Err(err.into());
            }
        };
        if mid_turn_cap_hit.is_none()
            && let Ok(result) = &prompt_result
            && let Some(notice) = acp_stop_reason_notice(&result.stop_reason)
        {
            on_event(AgentEvent::Notice(notice));
        }

        if let Some(session) = self.acp_session.as_mut() {
            let config_mode_wins = !mode_update_after_config
                && latest_config_options
                    .as_ref()
                    .is_some_and(|options| acp::config_options_mode_state(options).is_some());
            if let Some(config_options) = latest_config_options {
                session.apply_config_options(config_options);
            }
            if let Some(mode_id) = latest_mode_id
                && !config_mode_wins
            {
                session.set_current_mode(&mode_id);
            }
            if let Some(commands) = latest_available_commands {
                session.available_commands = commands;
            }
        }

        // Ensure every started tool call is settled so UIs never leave a
        // spinner running after the turn completes (or fails on its quota or
        // the mid-turn budget cap).
        let turn_ok = prompt_result.is_ok() && mid_turn_cap_hit.is_none();
        for state in tool_states {
            if state.started && !state.ended {
                on_event(AgentEvent::ToolEnd {
                    id: state.id,
                    name: state.name,
                    result: String::new(),
                    ok: turn_ok,
                });
            }
        }

        if let Some(window) = latest_context_window {
            self.set_context_window(Some(window));
        }

        if let Some(quota_exceeded) = quota_exceeded
            && mid_turn_cap_hit.is_none()
        {
            self.record_failed_acp_turn_cost(cost_usd, on_event);
            bail!(quota_exceeded)
        }

        let usage = match &prompt_result {
            Ok(result) => result.usage.clone(),
            Err(_) => None,
        }
        .or(latest_turn_usage);
        let prompt_tokens = usage
            .as_ref()
            .filter(|u| u.input_tokens > 0)
            .map(|u| u.input_tokens.min(u32::MAX as u64) as u32)
            .or(latest_used_tokens)
            .unwrap_or(0);
        let completion_tokens = usage
            .as_ref()
            .map(|u| u.output_tokens.min(u32::MAX as u64) as u32)
            .unwrap_or(0);
        let cached_prompt_tokens = usage
            .as_ref()
            .filter(|u| u.cached_read_tokens > 0)
            .map(|u| u.cached_read_tokens.min(u32::MAX as u64) as u32);
        let cache_creation_tokens = usage
            .as_ref()
            .filter(|u| u.cached_write_tokens > 0)
            .map(|u| u.cached_write_tokens.min(u32::MAX as u64) as u32);
        let reasoning_tokens = usage
            .as_ref()
            .filter(|u| u.thought_tokens > 0)
            .map(|u| u.thought_tokens.min(u32::MAX as u64) as u32);
        let decode_ms = first_payload
            .map(|t| t.elapsed().as_millis().min(u32::MAX as u128) as u32)
            .unwrap_or(0);
        let session_cost = self.session_cost();

        self.last_prompt_tokens = Some(prompt_tokens);
        self.record_usage_ledger(
            prompt_tokens,
            completion_tokens,
            cached_prompt_tokens,
            cache_creation_tokens,
            reasoning_tokens,
            cost_usd,
        );
        on_event(AgentEvent::Usage {
            prompt_tokens,
            completion_tokens,
            decode_ms,
            cached_prompt_tokens,
            cache_creation_tokens,
            reasoning_tokens,
            cost_usd,
            session_cost_usd: (session_cost > 0.0).then_some(session_cost),
            cost_partial: self.session_cost_partial(),
            rate_limits: None,
            quota: None,
        });

        let has_partial = !assistant_text.is_empty() || !assistant_reasoning.is_empty();
        let mut assistant = ChatMessage::assistant(assistant_text);
        if !assistant_reasoning.is_empty() {
            assistant.reasoning_content = Some(assistant_reasoning);
        }
        ensure_assistant_has_content(&mut assistant);
        assistant.shrink_to_fit();
        if let Some(cap_err) = mid_turn_cap_hit {
            if has_partial {
                Arc::make_mut(&mut self.messages).push(assistant);
                if let Some(event) = self.commit_history() {
                    on_event(event);
                }
            }
            return Err(cap_err.into());
        }
        Arc::make_mut(&mut self.messages).push(assistant);
        if let Some(event) = self.commit_history() {
            on_event(event);
        }

        self.fire_turn_end_hooks(on_event).await;
        self.release_finished_subagents();
        self.age_todos();
        self.reset_park_intent();
        on_event(AgentEvent::TurnDone);
        Ok(())
    }

    /// Record the cost a failed ACP turn's agent reported before it failed
    /// (`cost_usd`, already charged to the session counter): a ledger entry and
    /// a `Usage` event with no tokens, so the agent's own cost counts it too.
    fn record_failed_acp_turn_cost<F>(&self, cost_usd: Option<f64>, on_event: &mut F)
    where
        F: FnMut(AgentEvent),
    {
        let Some(cost_usd) = cost_usd else {
            return;
        };
        self.record_usage_ledger(0, 0, None, None, None, Some(cost_usd));
        let session_cost = self.session_cost();
        on_event(AgentEvent::Usage {
            prompt_tokens: 0,
            completion_tokens: 0,
            decode_ms: 0,
            cached_prompt_tokens: None,
            cache_creation_tokens: None,
            reasoning_tokens: None,
            cost_usd: Some(cost_usd),
            session_cost_usd: (session_cost > 0.0).then_some(session_cost),
            cost_partial: self.session_cost_partial(),
            rate_limits: None,
            quota: None,
        });
    }
}

/// Switch an ACP session to `model_id`, preferring `session/set_config_option`
/// when the session advertised no `models` state and has a `category: "model"`
/// config option; otherwise `session/set_model`, falling back to
/// `session/set_config_option` when the agent answers `-32601` (Method Not
/// Found). Returns the updated config options when the switch went through
/// `session/set_config_option` and the agent returned any; `None` otherwise.
async fn switch_acp_model(
    client: &acp::AcpClient,
    session_id: &str,
    models_advertised: bool,
    config_options: &[acp::AcpConfigOption],
    model_id: &str,
) -> Result<Option<Vec<acp::AcpConfigOption>>, acp::AcpError> {
    let model_config_id = acp::config_option_id_by_category(config_options, "model");
    if !models_advertised && let Some(config_id) = model_config_id {
        return set_model_config_option(client, session_id, config_id, model_id).await;
    }
    match client.session_set_model(session_id, model_id).await {
        Ok(()) => Ok(None),
        Err(acp::AcpError::Rpc(rpc))
            if rpc.code == hrdr_tools::mcp::protocol::JSONRPC_METHOD_NOT_FOUND =>
        {
            let Some(config_id) = model_config_id else {
                return Err(acp::AcpError::Rpc(rpc));
            };
            set_model_config_option(client, session_id, config_id, model_id).await
        }
        Err(err) => Err(err),
    }
}

/// Switch the model through the session's `category: "model"` config option;
/// `None` when the agent's reply carried no config options.
async fn set_model_config_option(
    client: &acp::AcpClient,
    session_id: &str,
    config_id: &str,
    model_id: &str,
) -> Result<Option<Vec<acp::AcpConfigOption>>, acp::AcpError> {
    let updated = client
        .session_set_config_option(session_id, config_id, model_id)
        .await?;
    Ok((!updated.is_empty()).then_some(updated))
}

/// The notice for an ACP `stopReason` that stopped a turn short, or `None` for
/// a normal completion (`end_turn` or a blank reason). `stop_reason` is
/// sanitized before it is matched, so format-only characters cannot turn a
/// normal `end_turn` into a notice or leave a notice with an empty label.
fn acp_stop_reason_notice(stop_reason: &str) -> Option<String> {
    let clean = hrdr_tools::sanitize_display_label(stop_reason);
    match clean.as_str() {
        "" | "end_turn" => None,
        "max_tokens" => Some("ACP turn stopped early: max_tokens".to_string()),
        "max_turn_requests" => Some("ACP turn stopped early: max_turn_requests".to_string()),
        "refusal" => Some("ACP turn stopped: agent refused the request".to_string()),
        "cancelled" => Some("ACP turn stopped: cancelled by agent".to_string()),
        other => Some(format!("ACP turn stopped: {other}")),
    }
}
