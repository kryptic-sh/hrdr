use super::*;

/// The context window a delegated sub-agent should run against, given the window
/// it would inherit from its parent and the sub-agent's own
/// `(provider, base_url, model)`.
///
/// The Codex endpoint's account catalog is authoritative and per-model, so a
/// Codex sub-agent ALWAYS re-derives and never carries a wrong inherited preset —
/// the reported overflow (a sub-agent told the old 400k, or a repoint's 272k
/// preset, for a 128k model). A ChatGPT plan's catalog is the same, but its
/// endpoint is also an API key's, so the caller settles it with
/// [`chatgpt_plan_window`] before this.
///
/// Every other endpoint keeps the pre-existing behaviour: prefer `inherited`,
/// which may be the parent's endpoint-probed value (a local server's
/// `max_model_len` / `n_ctx`) or a user-configured window — both more exact for
/// this model than a generic catalog — and fall back to the catalog only to fill
/// a gap, never blinding the agent. (A stale `inherited` after a cross-provider
/// `/model` switch is a pre-existing, separately-tracked limitation; correcting it
/// needs the parent's live window published on the delegation runtime.)
/// This is **config**, not display: whatever it returns becomes the child's
/// `AgentConfig::context_window`, which the child then treats as its configured
/// window. What a *running* agent shows comes from the agent itself
/// (`Agent::new` decides it, `publish_chrome` publishes it) — no caller
/// pre-computes a window on an agent's behalf.
pub(crate) fn child_context_window(
    inherited: Option<u32>,
    provider: Option<&str>,
    base_url: &str,
    model: &str,
) -> Option<u32> {
    if base_url == CHATGPT_CODEX_BASE_URL {
        return context_window_for(provider, base_url, model);
    }
    inherited.or_else(|| context_window_for(provider, base_url, model))
}

/// The window of an agent that `cfg` puts on the ChatGPT plan, or `None` for
/// any other. It is the account's and per model, so it replaces an inherited
/// one, and the endpoint does not tell it apart from an API key's.
pub(crate) fn chatgpt_plan_window(cfg: &AgentConfig) -> Option<Option<u32>> {
    let resolved = crate::oauth_derived(crate::ResolvedModel::from_config(cfg));
    resolved
        .is_chatgpt_plan()
        .then(|| resolved.context_window())
}

pub(crate) fn subagent_base_config(config: &AgentConfig) -> AgentConfig {
    let mut base = config.clone();
    base.subagents = false;
    base.mcp = Vec::new();
    // Sub-agents share the parent's language servers (`SubagentTool` hands
    // them its registry Arc) instead of spawning their own set.
    base.lsp = LspMode::Off;
    // The unnamed default sub-agent runs the main prompt with the full tool set;
    // profiles opt into a persona / read-only scope via `config_for_agent_profile`.
    base.agent_prompt = None;
    base.allowed_tools = None;
    base.read_only = base.narrowing.read_only;
    // The child inherits the parent's chosen mode (`base.sandbox`) as its
    // session mode, not its effective one (the write floor and read-only
    // lowering are re-derived per agent, and jail wins for every agent) and not
    // the parent's own profile declaration: its declaration stays empty until
    // its own profile makes one (`config_for_agent_profile`).
    base.session_sandbox = base.sandbox;
    base.declared_sandbox = None;
    // Sub-agents never spawn sub-agents, so they never write transcripts.
    base.child_transcript_dir = None;
    // ── The session/sub-agent seam ──────────────────────────────────────────
    // A sub-agent is an agent. It keeps every capability the main agent has;
    // what it may *do* is bounded by its type and permissions (`read_only`,
    // `allowed_tools`), never by the mere fact that it was
    // delegated. Only genuinely structural limits live here:
    //   - it cannot delegate (recursion is bounded to one level), and so
    //   - it writes no sub-agent transcripts of its own.
    // Everything else — memory, compaction, guardrails, hooks, the cost ceiling
    // — is inherited, and the agent works with no UI attached.
    base.delegated = true;
    // The sub-agent model. A bare id is a model on the SAME provider — "Opus
    // drives, Sonnet implements", same endpoint, same key, same bill. A whole
    // `provider://model` moves the sub-agents to another provider, and the endpoint
    // (key, headers, api-version) has to follow it, or they would be sent to the
    // parent's endpoint under another provider's model id.
    // A bare `provider://` takes that provider's DECLARED model — the strict,
    // store-free policy, because a sub-agent's model is not an interactive choice.
    if let Some(spec) = &config.subagent_model
        && let Ok(reference) = strict_spec_ref(config, spec, &config.model)
    {
        let (key, url) = (base.api_key.clone(), base.base_url.clone());
        let parent = AuthContext {
            api_key: key.as_deref(),
            base_url: &url,
        };
        if apply_model_ref(&mut base, reference.clone(), Some(&parent)).is_err() {
            // An unresolvable provider is reported when a `task` actually spawns
            // (where there is somewhere to report it); the identity still stands.
            base.model = reference;
        }
    }
    base
}

/// Move `cfg` onto the identity `reference`: re-derive its endpoint, key,
/// api-version and headers from the provider that identity names, atomically with
/// the identity itself. Endpoint/identity only — does NOT touch persona or tool
/// scope, so it is safe to layer on top of an already-resolved agent profile.
///
/// `parent` is the key-inheritance context (see [`AuthContext`]); passing the
/// caller's own endpoint + key lets a same-endpoint child inherit the credential,
/// and the `same_endpoint` guard inside [`resolve_api_key`] is what stops that key
/// from leaking to a different provider's host.
///
/// The endpoint is re-derived ONLY when the provider changes — because it is a
/// property OF the provider, and a same-provider model change cannot have moved it.
/// (This is now a shortcut rather than a load-bearing rule: re-deriving it would
/// produce the same URL.)
pub(crate) fn apply_model_ref(
    cfg: &mut AgentConfig,
    reference: ModelRef,
    parent: Option<&AuthContext<'_>>,
) -> Result<()> {
    if reference.provider() == cfg.model.provider() {
        cfg.model = reference;
        return Ok(());
    }
    let name = reference.provider().as_str();
    let resolved = resolve(&reference, cfg, parent)?;
    // The provider's CONFIGURED window (a `[providers.*].context_window`, or the
    // ChatGPT preset floor) — a user override, so it outranks the derived one, and
    // it is applied only when the preset actually declares one: most built-ins
    // carry `None`, and overwriting an inherited (probed) window with `None` would
    // blind the agent to how full it is, silently disabling its own compaction.
    if let Some(w) = cfg.resolve_provider(name).and_then(|p| p.context_window) {
        cfg.context_window = Some(w);
    }
    cfg.base_url = resolved.base_url().to_string();
    cfg.api_key = resolved.api_key().map(str::to_string);
    cfg.api_version = resolved.api_version().map(str::to_string);
    cfg.headers = resolved.headers().to_vec();
    cfg.model = reference;
    Ok(())
}

/// The identity a **model spec** names, against the identity `cfg` is already on.
/// This is the **programmatic** entry point — agent profiles (`[[subagent]]`,
/// `agents/*.md`) and the `task` tool's `model` argument.
///
/// The three shapes a source can spell, and only these:
/// - `provider://model` → that exact identity ([`ModelSpec::Full`]);
/// - a bare `model` → [`ModelSpec::ModelOnly`]: same provider, new model;
/// - `provider://` (a provider, no model) → the model that provider itself
///   DECLARES, else an error. NEVER `cfg`'s current model id, which belongs to the
///   provider being left — that silent carry-over is the bug this whole seam
///   exists to kill.
///
/// Note what is deliberately absent: the interactive last-used store
/// ([`model_for_provider`]). A profile is configuration, so it must resolve the
/// same way for everyone — folding in "whatever a human last picked on that
/// provider" would make the same sub-agent run a different model on each
/// developer's machine and a third one in CI. The store is consulted only by the
/// interactive switches (`/login`, the `/model` picker) and by the startup launch
/// fallback, where carrying on with what you were using is precisely the intent.
pub(crate) fn named_spec_ref(cfg: &AgentConfig, spec: Option<&str>) -> Result<Option<ModelRef>> {
    let Some(spec) = spec.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let spec: ModelSpec = spec.parse()?;
    strict_spec_ref(cfg, &spec, &cfg.model).map(Some)
}

/// **THE PROGRAMMATIC POLICY** for a [`ModelSpec::ProviderOnly`]: the model that
/// provider itself DECLARES (`[providers.<name>].model`, or a built-in preset's),
/// else an error.
///
/// [`ModelSpec::apply`] answers `None` for that shape precisely so this choice has
/// to be made explicitly, here, by the paths that need a *reproducible* answer.
/// `base` supplies the provider for a bare model id, and nothing else — a
/// `provider://` spec never inherits `base`'s model, which belongs to the provider
/// being LEFT.
pub(crate) fn strict_spec_ref(
    cfg: &AgentConfig,
    spec: &ModelSpec,
    base: &ModelRef,
) -> Result<ModelRef> {
    if let Some(reference) = spec.apply(base) {
        return Ok(reference);
    }
    let ModelSpec::ProviderOnly(p) = spec else {
        unreachable!("apply() answers None only for ProviderOnly");
    };
    let declared = cfg
        .resolve_provider(p.as_str())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "unknown provider '{p}' (built-ins: {}, or define [providers.{p}])",
                BUILTIN_PROVIDERS.join(", ")
            )
        })?
        .model;
    let Some(m) = declared else {
        bail!(
            "provider '{p}' needs a model — name one as '{p}://<model>' \
             (it declares no default)"
        );
    };
    Ok(ModelRef::new(p.clone(), &m)?)
}

/// Apply the `task` tool's ad-hoc `model` argument — a [`ModelSpec`] — on top of an
/// already-resolved config (post agent-profile). A bare model id overrides on the
/// provider in force; a `provider://model` (or a `provider://`, which takes the
/// provider's declared model) switches provider too, and that target is auth-gated
/// here — fail fast, before spawning.
pub(crate) fn apply_task_overrides(
    cfg: &mut AgentConfig,
    parent: &AgentConfig,
    spec: Option<&str>,
) -> Result<()> {
    // The identity this delegation runs on.
    //
    // A `task` must be REPRODUCIBLE. When it names a provider but no model, the
    // model comes from what the provider itself declares — never from the
    // interactive last-used store. Consulting that store would make the same
    // delegation resolve to a different model on a developer's machine than in CI,
    // depending on what a human last happened to pick. The last-used fallback is
    // for *interactive* switches (`/login`, the `/model` picker), where "carry on
    // with what I was using" is the whole point; a spawned sub-agent is not that.
    let reference = named_spec_ref(cfg, spec).map_err(|e| anyhow::anyhow!("task: {e:#}"))?;
    let Some(reference) = reference else {
        return Ok(());
    };
    // A change of PROVIDER is what needs gating: the sub-agent is about to be sent
    // to another endpoint, with another credential.
    let switching = reference.provider() != cfg.model.provider();
    if switching {
        let pname = reference.provider().as_str();
        let p = cfg.resolve_provider(pname).ok_or_else(|| {
            anyhow::anyhow!(
                "task: unknown provider '{pname}' (built-ins: {}, or define [providers.{pname}])",
                BUILTIN_PROVIDERS.join(", ")
            )
        })?;
        let current_auth = provider_auth_state(
            pname,
            &p,
            cfg.api_key.as_deref(),
            Some(cfg.base_url.as_str()),
        );
        let parent_auth = provider_auth_state(
            pname,
            &p,
            parent.api_key.as_deref(),
            Some(parent.base_url.as_str()),
        );
        if current_auth == ProviderAuthState::PlanUseOff
            && parent_auth == ProviderAuthState::PlanUseOff
        {
            bail!(
                "task: provider '{pname}' cannot be used — ChatGPT plan use is off; enable it \
                 with /login"
            );
        }
        if current_auth == ProviderAuthState::Missing && parent_auth == ProviderAuthState::Missing {
            // Only suggest an env var when the provider actually reads one;
            // key_env-less providers (chatgpt OAuth, a keyless [providers.*])
            // would be sent chasing a var that resolve_api_key never consults.
            let hint = match p.key_env.as_deref() {
                Some(env) => format!("set ${env}, or run /login"),
                None => format!(
                    "run /login, or add an `api_key`/`key_env` to a [providers.{pname}] entry"
                ),
            };
            bail!("task: provider '{pname}' is not configured — {hint}");
        }
    }
    // Key inheritance: the CHILD's own context first (it may already sit on this
    // endpoint), then the parent's. `AuthContext` carries the endpoint each key
    // belongs to, so `resolve_api_key`'s `same_endpoint` guard can refuse to hand
    // a credential to a different provider's host. Snapshotted (owned) because
    // `apply_model_ref` mutates the very config they borrow from.
    let (child_key, child_url) = (cfg.api_key.clone(), cfg.base_url.clone());
    let child_ctx = AuthContext {
        api_key: child_key.as_deref(),
        base_url: &child_url,
    };
    let parent_ctx = AuthContext {
        api_key: parent.api_key.as_deref(),
        base_url: parent.base_url.as_str(),
    };
    let inherited = resolve(&reference, cfg, Some(&child_ctx))
        .ok()
        .and_then(|r| r.api_key().map(str::to_string))
        .or_else(|| {
            resolve(&reference, cfg, Some(&parent_ctx))
                .ok()
                .and_then(|r| r.api_key().map(str::to_string))
        });
    apply_model_ref(cfg, reference, Some(&child_ctx))?;
    if switching {
        cfg.api_key = inherited;
    }
    Ok(())
}

/// Apply a named agent profile onto `base`: (if the profile names a provider)
/// switch the identity — endpoint, auth, headers, and `api-version` follow it — so
/// the agent can run on a **different provider**, then set the persona, tool
/// scope, and runtime knobs. Used both for delegated sub-agents (with a
/// `subagent_base_config` base) and for `--agent` primary mode (applied directly
/// onto the main config, keeping delegation + MCP).
pub fn config_for_agent_profile(
    base: &AgentConfig,
    profile: &SubagentProfile,
) -> Result<AgentConfig> {
    let mut cfg = base.clone();
    let spec = profile.model.as_ref().map(ModelSpec::to_string);
    if let Some(reference) = named_spec_ref(&cfg, spec.as_deref())? {
        // The profile's own endpoint inherits the parent's key only across the
        // SAME endpoint (`resolve_api_key`'s guard) — a profile naming another
        // provider must not be handed this one's credential. Snapshotted: the
        // apply below mutates the config these borrow from.
        let (key, url) = (cfg.api_key.clone(), cfg.base_url.clone());
        let parent_ctx = AuthContext {
            api_key: key.as_deref(),
            base_url: &url,
        };
        apply_model_ref(&mut cfg, reference, Some(&parent_ctx))?;
    }
    // Persona + tool scope: an explicit `tools` list wins; otherwise `read_only`
    // (resolved to the read-only tool set in `Agent::new`, which has the registry).
    // `read_only` is `profile.is_read_only()` even when `sandbox: jail` is later
    // overridden by a command-line flag, so the agent stays read-only (it has the
    // read-only tools, plus a shell outside `jail`). A profile declaring `read`
    // without `read_only: true` stays write-capable and floors at `write` (its
    // notice names what `read` resolved to).
    cfg.agent_prompt = profile.prompt.clone();
    cfg.allowed_tools = profile.tools.clone();
    cfg.read_only = profile.is_read_only() || cfg.narrowing.read_only;
    // Precedence: `docs/sandbox.md`. The built-in `prisoner` is applied here,
    // above any flag. A delegated child without a flag takes its own declaration
    // even over a `jail` baseline, so that `task_tool`'s jailed-parent gate
    // refuses it instead of quietly jailing it.
    let session = cfg.sandbox;
    let flag = cfg.sandbox_flag;
    cfg.declared_sandbox = profile.sandbox;
    (cfg.sandbox, cfg.session_sandbox) = if profile.keeps_builtin_jail() {
        (hrdr_tools::SandboxMode::Jail, session)
    } else {
        let chosen = if cfg.delegated && flag.is_none() {
            profile.sandbox.unwrap_or(session)
        } else {
            crate::config::session_sandbox_after_profile(session, profile.sandbox, flag)
        };
        (chosen, flag.unwrap_or(session))
    };
    // Per-agent runtime knobs, each inheriting the main agent's when omitted.
    if profile.temperature.is_some() {
        cfg.temperature = profile.temperature;
    }
    if profile.effort.is_some() {
        cfg.effort = profile.effort.clone();
    }
    if let Some(s) = profile.max_steps {
        cfg.max_steps = s;
    }
    Ok(cfg)
}
