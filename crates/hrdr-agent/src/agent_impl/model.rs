//! What the agent runs on: switching the model, validating and adopting an
//! identity, and reading it back, with the client handle and its credential.

use super::*;

pub(super) fn apply_chatgpt_model_capabilities(client: &mut Client, resolved: &ResolvedModel) {
    let model = resolved.reference().model();
    let metadata = if resolved.is_chatgpt_plan() {
        crate::chatgpt_plan::cached_model(model)
    } else {
        resolved
            .is_codex_oauth()
            .then(|| chatgpt_models::cached_model(model))
            .flatten()
    };
    apply_chatgpt_model_capabilities_from(client, resolved, metadata);
}

pub(crate) fn apply_chatgpt_model_capabilities_from(
    client: &mut Client,
    resolved: &ResolvedModel,
    metadata: Option<ChatGptModel>,
) {
    let metadata = if resolved.is_chatgpt_plan() {
        metadata
    } else {
        resolved
            .is_codex_oauth()
            .then(|| {
                metadata.or_else(|| {
                    chatgpt_models::builtin_protocol_metadata(resolved.reference().model())
                })
            })
            .flatten()
    };
    client.set_responses_lite(
        metadata
            .as_ref()
            .is_some_and(|model| model.use_responses_lite),
    );
    client.set_input_modalities(
        metadata
            .as_ref()
            .map(|model| model.input_modalities.clone()),
    );
    client.set_ultra_effort_override(metadata.and_then(|model| model.multi_agent_reasoning_effort));
}

pub(super) fn preflight_unnamed_model(resolved: &ResolvedModel) -> Result<()> {
    if resolved.reference().model() != UNNAMED_MODEL {
        return Ok(());
    }

    // The plan speaks Responses on an endpoint that is chat completions
    // for an API key.
    let detected = if resolved.is_chatgpt_plan() {
        Backend::Responses
    } else {
        Client::backend_for(resolved.base_url())
    };
    let backend = match detected {
        Backend::Anthropic => "Anthropic Messages",
        Backend::Responses => "OpenAI Responses",
        Backend::OpenAi => return Ok(()),
    };
    bail!(
        "provider `{}` uses the native {backend} backend; choose an explicit model instead of `{UNNAMED_MODEL}`",
        resolved.reference().provider()
    );
}

/// What an interactive switch did: adopted the identity, or gave up because a
/// resume superseded its conversation while it compacted or probed.
#[derive(Debug)]
pub enum SwitchOutcome {
    Adopted(Option<CompactionReport>),
    Superseded,
}

impl Agent {
    /// **Switch what this agent is running on.** The one mutator.
    ///
    /// A [`ModelRef`] is a complete identity, and everything downstream of it moves
    /// with it, in one step: the endpoint, the API key, the api-version, the
    /// headers, the client's model, the prompt-cache mode (an endpoint fact), the
    /// trust kind (which gates OAuth injection), the price card, the context window
    /// (invalidated — the old figure described a different model), and the runtime
    /// projection sub-agents inherit.
    ///
    /// There is deliberately no way to move one of those without the others. The
    /// five setters this replaces (`set_model`, `set_provider`, `set_endpoint`,
    /// `apply_provider_switch`, `set_provider_identity`) each moved a subset, and
    /// every caller had to remember the rest — which is how a model got to outlive
    /// the provider it belongs to.
    ///
    /// Errors (leaving the agent untouched) when the identity names a provider that
    /// is neither a built-in nor a `[providers.<name>]`.
    ///
    /// The endpoint always comes back from [`resolve_in`] — the provider's own, and
    /// there is no other kind. Nothing carried over from the endpoint in force can
    /// survive a switch, because nothing but a provider definition ever named it.
    /// Switch what this agent is running on immediately, without compacting.
    ///
    /// This is the administrative/programmatic switch primitive. Interactive
    /// callers that must protect a smaller incoming context window use
    /// [`Self::switch_model_ref`] instead.
    pub fn set_model_ref(&mut self, reference: ModelRef) -> Result<()> {
        let resolved = oauth_derived(resolve_in(&self.providers, &reference, None)?);
        preflight_unnamed_model(&resolved)?;
        self.adopt_resolved(resolved, false);
        Ok(())
    }

    /// Switch interactively, compacting with the outgoing provider when the
    /// incoming model cannot hold the current request.
    ///
    /// `target_window` is a caller-known window and takes precedence over the
    /// candidate identity's derived window. The candidate is fully resolved,
    /// including OAuth-derived routing, before its token target is used for the
    /// estimate, but neither it nor its client settings are adopted until any
    /// required outgoing-model compaction succeeds and fits the target.
    ///
    /// `still_current` is asked before anything is adopted — including again
    /// after the outgoing-model compaction has finished. A superseded switch
    /// restores the pre-compaction history, its window bookkeeping and the
    /// pending and announced notices, and adopts nothing, so a resume that
    /// landed while it compacted owns the agent.
    pub async fn switch_model_ref<F, K>(
        &mut self,
        reference: ModelRef,
        target_window: Option<u32>,
        on_event: &mut F,
        still_current: K,
    ) -> Result<SwitchOutcome>
    where
        F: FnMut(AgentEvent),
        K: Fn() -> bool,
    {
        let resolved = oauth_derived(resolve_in(&self.providers, &reference, None)?);
        preflight_unnamed_model(&resolved)?;
        let target_window = target_window.or_else(|| resolved.context_window());

        let mut candidate = self.client.clone();
        candidate.set_base_url(resolved.base_url().to_string());
        candidate.set_api_key(resolved.api_key().map(str::to_string));
        candidate.set_headers(resolved.headers().to_vec());
        candidate.set_api_version(resolved.api_version().map(str::to_string));
        candidate.set_chatgpt_plan(resolved.is_chatgpt_plan());
        candidate.set_model(resolved.reference().model());
        apply_chatgpt_model_capabilities(&mut candidate, &resolved);
        let target = candidate.token_target();

        let mut report = None;
        if self.auto_compact
            && resolved.reference() != self.resolved.reference()
            && let Some(window) = target_window
        {
            let trigger = compaction::compaction_trigger(window, self.compaction_reserved);
            let before = self.estimated_context_for(target);
            if before >= trigger {
                // Preparing an interactive switch is transactional conversation state.
                // Compaction may repair dangling tool calls before its request and, on
                // success, replaces history and clears prompt state. Keep the Arc
                // itself: every mutation goes through COW, so this snapshot remains
                // byte-for-byte the outgoing conversation without cloning its payload.
                let messages_before = Arc::clone(&self.messages);
                let last_prompt_tokens_before = self.last_prompt_tokens;
                let self_compact_failed_at_before = self.self_compact_failed_at;
                let compaction_memory_nudge_before = self.compaction_memory_nudge;
                let system_cache_split_before = self.client.system_cache_split();
                let pending_notices_before = self.pending_notices.clone();
                let announced_notices_before = self.announced_notices.clone();
                let restore = move |agent: &mut Self| {
                    agent.messages = messages_before;
                    agent.last_prompt_tokens = last_prompt_tokens_before;
                    agent.self_compact_failed_at = self_compact_failed_at_before;
                    agent.compaction_memory_nudge = compaction_memory_nudge_before;
                    agent
                        .client
                        .set_system_cache_split(system_cache_split_before);
                    agent.pending_notices = pending_notices_before;
                    agent.announced_notices = announced_notices_before;
                };
                let compacted = match self
                    .compact(CompactionReason::ModelSwitch, None, on_event)
                    .await
                {
                    Ok(compacted) => compacted,
                    Err(error) => {
                        restore(self);
                        if !still_current() {
                            return Ok(SwitchOutcome::Superseded);
                        }
                        return Err(error);
                    }
                };
                if !still_current() {
                    restore(self);
                    return Ok(SwitchOutcome::Superseded);
                }
                let after = self.estimated_context_for(target);
                if after >= trigger {
                    restore(self);
                    bail!(
                        "cannot switch to {reference}: compacted context is still {after} tokens, at or above the {trigger}-token trigger"
                    );
                }
                let mut compacted = compacted;
                compacted.context_after = after;
                report = Some(compacted);
            }
        }

        if !still_current() {
            return Ok(SwitchOutcome::Superseded);
        }
        self.adopt_resolved(resolved, true);
        self.set_context_window(target_window);
        Ok(SwitchOutcome::Adopted(report))
    }

    /// Would `reference` be a real identity on this agent's providers? — the
    /// network-free pass that runs BEFORE [`set_model_ref`](Self::set_model_ref)
    /// moves anything.
    ///
    /// `Err` only when the provider itself does not resolve. The *model* is never
    /// refused here: an unproven absence comes back as
    /// [`Identity::Unconfirmed`], which only
    /// [`confirm_identity`] — and its fresh fetch — may turn
    /// into a refusal.
    ///
    /// Resolves the candidate the same way `set_model_ref` will — same providers,
    /// same endpoint — so what is validated is what would be adopted, not an
    /// approximation of it.
    pub fn validate_ref(&self, reference: &ModelRef) -> Result<validate::Identity> {
        let resolved = resolve_in(&self.providers, reference, None)?;
        Ok(validate::validate_identity_in(&self.providers, &resolved))
    }

    /// Put this agent on the ChatGPT plan with a test's own sign-in, its
    /// requests going to `endpoint`.
    #[cfg(test)]
    pub(crate) fn use_chatgpt_plan_for_test(
        &mut self,
        sign_in: crate::chatgpt_sign_in::ChatGptSignIn,
        endpoint: String,
    ) {
        let resolved = crate::resolve::plan_derived_with(self.resolved.clone(), true);
        self.adopt_resolved(resolved, false);
        self.client.set_base_url(endpoint);
        self.plan_sign_in_for_test = Some(sign_in);
    }

    /// Apply an already OAuth-derived identity to the client and runtime,
    /// atomically. The single writer of `self.resolved`.
    ///
    /// `reannounce_preflight` is set by an explicit interactive model switch: a
    /// switch back to a model announces its pre-flight notice again (A, B, A), as
    /// before the announced set existed. Resume and the administrative
    /// [`Self::set_model_ref`] deduplicate against what was already announced.
    fn adopt_resolved(&mut self, resolved: ResolvedModel, reannounce_preflight: bool) {
        // Pre-flight the identity actually being adopted (post auth-switch), here in
        // the single writer — so every path that changes what this agent runs on gets
        // the check, not just the ones that remembered to ask for it.
        for notice in preflight_notices(&self.providers, &resolved) {
            if reannounce_preflight {
                // An explicit switch re-announces its notice even after it was
                // shown (A, B, A); only the current queue dedupes it, as at HEAD.
                if !self.pending_notices.contains(&notice) {
                    self.announced_notices.insert(notice.clone());
                    self.pending_notices.push(notice);
                }
            } else {
                self.announce(notice);
            }
        }
        let cache = resolve_cache_mode(self.prompt_cache.as_deref(), resolved.base_url());
        let provider_name = resolved.reference().provider().as_str().to_string();
        self.client.set_base_url(resolved.base_url().to_string());
        // Follow the switch for the shared admission gate too: the new
        // provider's name, endpoint and key are a different gate, with that
        // provider's own policy — the old provider's cool-down must not follow
        // this agent, and this one must not escape the new provider's limit.
        self.client.set_provider_pacing(
            Some(provider_name.clone()),
            provider_gate_policy(&self.providers, &provider_name, resolved.base_url()),
        );
        // Same for a rotating OAuth token: `/model` onto the ChatGPT login keys
        // the gate on provider and endpoint, not the token.
        self.client
            .set_oauth_key_rotates(resolved.is_codex_oauth() || resolved.is_chatgpt_plan());
        self.client.set_chatgpt_plan(resolved.is_chatgpt_plan());
        self.client
            .set_api_key(resolved.api_key().map(str::to_string));
        self.client.set_cache(cache);
        self.client.set_headers(resolved.headers().to_vec());
        apply_chatgpt_model_capabilities(&mut self.client, &resolved);
        // Re-assert the prompt-cache key here, in the single writer, with the
        // SAME value: the conversation did not change, only what it runs on, and
        // the requests after the switch still share their prefix with the ones
        // before it. Re-set rather than left alone so no future rework of this
        // function (which already rebuilds endpoint, key, headers and api-version
        // from scratch) can silently leave the client without one — on GPT-5.6 an
        // absent key means the cache stops matching, and nothing errors.
        self.client
            .set_prompt_cache_key(Some(self.prompt_cache_key.clone()));
        // Same for the gateway session id (OpenCode / Command Code), for the
        // same reason: the conversation did not change, only what it runs on,
        // and the requests after the switch must still identify it to the
        // gateway.
        self.client.set_session_id(Some(self.session_id.clone()));
        self.client
            .set_api_version(resolved.api_version().map(str::to_string));
        self.client.set_model(resolved.reference().model());
        if self
            .acp_session
            .as_ref()
            .is_some_and(|s| Some(&s.spec) != resolved.acp())
        {
            self.set_acp_session(None);
        }
        if self.pending_acp_resume.as_ref().is_some_and(|saved| {
            resolved.acp().map(|s| s.name.as_str()) != Some(saved.provider.as_str())
        }) {
            self.pending_acp_resume = None;
        }
        self.resolved = resolved;
        self.cost_rates = None;
        // A different model has a different window; the old figure is not ours.
        self.invalidate_context_window();
        self.publish_delegation_runtime();
    }

    /// What this agent is running on: provider AND model, as one value.
    pub fn model_ref(&self) -> &ModelRef {
        self.resolved.reference()
    }

    /// The identity resolved against the config — endpoint, key, headers, trust
    /// kind, window. Derived state; the [`ModelRef`] is what is authoritative.
    pub fn resolved(&self) -> &ResolvedModel {
        &self.resolved
    }

    /// The current provider's trust identity — lets callers (health probe,
    /// `/doctor`) special-case trusted ChatGPT OAuth without re-resolving.
    pub fn provider_kind(&self) -> ResolvedProviderKind {
        self.resolved.kind()
    }

    /// The provider this agent is on. Always a name: an agent without a provider
    /// is not a thing that can exist any more.
    pub fn provider_name(&self) -> &str {
        self.resolved.reference().provider().as_str()
    }

    /// The model this agent will actually send to.
    pub fn model_name(&self) -> String {
        self.client.model.clone()
    }

    /// The endpoint this agent will actually talk to.
    pub fn endpoint_base_url(&self) -> String {
        self.client.base_url().to_string()
    }

    /// Whether this agent can authenticate to its endpoint at all: it holds a
    /// resolved API key, or it is on trusted ChatGPT OAuth (whose bearer is
    /// injected into the client at request time rather than stored here).
    ///
    /// Callers use this to avoid *making a call they know will fail* — an
    /// unauthenticated request to a provider that requires auth returns 401,
    /// which says nothing about the endpoint and everything about the missing
    /// credential.
    pub fn has_credential(&self) -> bool {
        if matches!(
            self.resolved.kind(),
            ResolvedProviderKind::ChatGptOAuth | ResolvedProviderKind::ChatGptPlan
        ) || self.resolved.is_acp()
        {
            return true;
        }
        self.resolved.api_key().is_some()
    }

    /// A clone of the model client (for out-of-band calls like the startup
    /// endpoint health check's `list_models`).
    pub fn client(&self) -> Client {
        self.client.clone()
    }
}
