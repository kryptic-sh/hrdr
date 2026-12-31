use super::super::*;
use crate::model_ref::{
    r,
    spec,
};

/// The session/sub-agent seam. A sub-agent answers one delegated question and
/// is released, so anything scoped to the *session* must not follow it in.
/// The converse matters just as much: machinery that constrains **tool calls**
/// must still apply, because a sub-agent makes tool calls too — dropping that
/// would be the more dangerous leak.
#[test]
fn session_scoped_features_do_not_leak_into_a_sub_agent() {
    use super::{
        AutoCompactSize,
        subagent_base_config,
    };
    let parent = AgentConfig {
        memory: true,
        auto_compact: true,
        auto_compact_size: Some(AutoCompactSize::Percent(50)),
        max_cost: Some(5.0),
        ..Default::default()
    };
    let sub = subagent_base_config(&parent);

    // Session-scoped: stays behind.
    assert!(sub.delegated, "the sub-agent knows what it is");
    assert!(!sub.subagents, "no nesting");
    assert!(
        sub.child_transcript_dir.is_none(),
        "a sub-agent writes no sub-agent transcripts"
    );

    // Safety-scoped: comes along.
    assert_eq!(sub.max_cost, Some(5.0), "the cost ceiling still applies");
    // And so does context management: compaction is a *window* concern, not a
    // session one. A sub-agent reading a codebase on a 64k local model fills
    // its window like anything else, and nothing is watching it.
    assert!(
        sub.auto_compact,
        "a sub-agent still compacts when it fills up"
    );
    assert_eq!(
        sub.auto_compact_size,
        Some(AutoCompactSize::Percent(50)),
        "and at the size the user configured, not the context-full default"
    );
}

/// A provider preset that declares no window must not erase one the agent
/// already knows.
///
/// Most built-ins carry `context_window: None`, and the old
/// `repoint_to_provider` assigned it unconditionally — so a sub-agent repointed
/// to one had its inherited (probed) window clobbered to `None`.
/// `should_auto_compact` is `false` whenever the window is unknown, so
/// self-compaction became dead code precisely where it was needed: a small local
/// model. Now guarded by `apply_model_ref`, which this exercises.
#[test]
fn switching_identity_does_not_erase_a_known_context_window() {
    use super::{
        CompactionPolicy,
        apply_model_ref,
        auto_compact_floor,
        builtin_provider,
        should_auto_compact,
    };
    let mut cfg = AgentConfig {
        base_url: "http://localhost:8080/v1".to_string(),
        model: r("local://local-64k"),
        // Probed at startup: this agent knows it has a small window.
        context_window: Some(64_000),
        ..Default::default()
    };
    // `local`, like most built-ins, declares no window of its own.
    assert!(builtin_provider("local").unwrap().context_window.is_none());

    apply_model_ref(&mut cfg, r("local://other-local"), None).unwrap();
    assert_eq!(
        cfg.context_window,
        Some(64_000),
        "a preset with no opinion must not blind the agent to its own window"
    );
    let policy = CompactionPolicy {
        enabled: true,
        size: None,
        window: cfg.context_window,
        reserved: 16_384,
        floor: auto_compact_floor(cfg.preserve_recent_tokens),
    };
    assert!(
        should_auto_compact(Some(60_000), &policy),
        "so it can still tell that it is nearly full"
    );

    // A provider that *does* declare a window still wins over the inherited one.
    // (No built-in declares one now — the merged `openai` included — so this is
    // shown with a `[providers.*]` entry that sets `context_window`.)
    cfg.providers.insert(
        "big".to_string(),
        ProviderConfig {
            base_url: "https://big.example/v1".to_string(),
            api_key: Some("k".to_string()),
            context_window: Some(272_000),
            ..Default::default()
        },
    );
    apply_model_ref(&mut cfg, r("big://some-model"), None).unwrap();
    assert_eq!(cfg.context_window, Some(272_000));
    assert_eq!(cfg.base_url, "https://big.example/v1");
}

#[test]
fn subagent_window_on_codex_endpoint_always_rederives_never_inheriting() {
    use super::{
        CHATGPT_CODEX_BASE_URL,
        child_context_window,
    };
    // On the Codex endpoint the per-model catalog is authoritative and total, so
    // an inherited window is ALWAYS dropped — the "per-model wins over inherited"
    // branch, deterministic via the preset floor. This is the whole fix: a stale
    // 400k inherited from the parent never reaches the sub-agent.
    assert_eq!(
        child_context_window(
            Some(400_000),
            Some("chatgpt"),
            CHATGPT_CODEX_BASE_URL,
            "totally-fake-model-xyz"
        ),
        Some(272_000),
        "the Codex endpoint re-derives, never inherits"
    );
}

#[test]
fn subagent_window_off_codex_prefers_inherited() {
    use super::child_context_window;
    // Off the Codex endpoint, an inherited window is ALWAYS preferred — this is
    // the pre-existing behaviour, kept intact so the fix regresses nothing.
    //
    // Anti-regression (local server): a served id that models.dev happens to know
    // (`gpt-4o`) must NOT override the parent's endpoint-probed window. The real
    // server window (8k) wins over the catalog figure — inheriting short-circuits
    // before any catalog lookup, so this holds with or without a models.dev cache.
    assert_eq!(
        child_context_window(
            Some(8_000),
            Some("openai"),
            "http://localhost:1234/v1",
            "gpt-4o"
        ),
        Some(8_000),
        "a local server's probed window is never overridden by models.dev"
    );
    // Off-catalog with an inherited value → inherited survives (never blinded).
    assert_eq!(
        child_context_window(
            Some(50_000),
            Some("zen"),
            "https://opencode.ai/zen/v1",
            "totally-fake-model-xyz"
        ),
        Some(50_000)
    );
    // REGRESSION (name-vs-endpoint): a provider named "chatgpt" pointed at a
    // local URL is NOT the Codex endpoint — its explicitly-configured window is
    // preserved, not overwritten by the 272k preset floor.
    assert_eq!(
        child_context_window(
            Some(32_768),
            Some("chatgpt"),
            "http://localhost:9099/v1",
            "totally-fake-model-xyz"
        ),
        Some(32_768),
        "a chatgpt-named non-Codex endpoint keeps its own window"
    );
    // Off-catalog with NO inherited value → falls to the catalog (here None),
    // never inventing a number.
    assert_eq!(
        child_context_window(
            None,
            Some("zen"),
            "https://opencode.ai/zen/v1",
            "totally-fake-model-xyz"
        ),
        None
    );
}

#[test]
fn subagent_base_bounds_recursion_and_picks_model() {
    use super::subagent_base_config;
    let cfg = AgentConfig {
        model: r("claude://opus"),
        subagent_model: Some(spec("sonnet")),
        ..Default::default()
    };
    let base = subagent_base_config(&cfg);
    assert!(!base.subagents, "sub-agents can't spawn sub-agents");
    assert!(base.mcp.is_empty());
    assert_eq!(
        base.model,
        r("claude://sonnet"),
        "the configured sub-agent model, on the parent's PROVIDER — a bare model \
             id never moves the endpoint"
    );
    // No subagent model → reuse the main identity, whole.
    let cfg = AgentConfig {
        model: r("claude://opus"),
        ..Default::default()
    };
    assert_eq!(subagent_base_config(&cfg).model, r("claude://opus"));
}

#[test]
fn subagent_profile_repoints_to_a_different_provider() {
    use super::{
        SubagentProfile,
        config_for_agent_profile,
        subagent_base_config,
    };
    let cfg = AgentConfig {
        base_url: "https://api.anthropic.com/v1".to_string(),
        api_key: Some("main-key".to_string()),
        model: r("claude://claude-opus"),
        ..Default::default()
    };
    let base = subagent_base_config(&cfg);
    // A profile pinning a built-in provider repoints endpoint + model.
    let prof = SubagentProfile {
        name: "implementer".to_string(),
        model: Some(spec("openrouter://moonshotai/kimi-k2")),
        description: None,
        prompt: Some("Implement precisely.".to_string()),
        read_only: None,
        sandbox: None,
        builtin_only: false,
        tools: None,
        temperature: None,
        effort: None,
        max_steps: None,
        proactive: None,
    };
    let sub = config_for_agent_profile(&base, &prof).unwrap();
    assert_eq!(sub.base_url, "https://openrouter.ai/api/v1");
    // Identity: the sub is now *on* openrouter, with openrouter's model — one
    // value, so the endpoint below cannot disagree with it.
    assert_eq!(sub.model, r("openrouter://moonshotai/kimi-k2"));
    assert!(!sub.subagents); // still can't nest
    assert_eq!(sub.agent_prompt.as_deref(), Some("Implement precisely."));
    // THE LEAK GUARD: the parent's Anthropic key does not follow the profile to
    // another provider's host (`resolve_api_key`'s `same_endpoint` check).
    assert_eq!(sub.api_key, None);
    // No provider → stays on the main endpoint, just the profile's model.
    let same = config_for_agent_profile(
        &base,
        &SubagentProfile {
            name: "x".to_string(),
            model: Some(spec("claude-haiku")),
            description: None,
            prompt: None,
            read_only: None,
            sandbox: None,
            builtin_only: false,
            tools: None,
            temperature: None,
            effort: None,
            max_steps: None,
            proactive: None,
        },
    )
    .unwrap();
    assert_eq!(same.base_url, "https://api.anthropic.com/v1");
    // A bare model id on the profile is a `ModelSpec::ModelOnly`: same provider,
    // new model — it never moves the endpoint or the key.
    assert_eq!(same.model, r("claude://claude-haiku"));
    assert_eq!(same.api_key.as_deref(), Some("main-key"));
    // Unknown provider → error.
    assert!(
        config_for_agent_profile(
            &base,
            &SubagentProfile {
                name: "y".to_string(),
                model: Some(spec("nope://m")),
                description: None,
                prompt: None,
                read_only: None,
                sandbox: None,
                builtin_only: false,
                tools: None,
                temperature: None,
                effort: None,
                max_steps: None,
                proactive: None,
            },
        )
        .is_err()
    );
}

/// Moving a config onto a new identity re-derives its endpoint and key WITH it.
/// (Was `repoint_to_provider_sets_identity_and_model`.)
#[test]
fn applying_an_identity_rederives_the_endpoint_with_it() {
    use super::apply_model_ref;
    // Start on the Anthropic endpoint; switch to the `local` built-in.
    let mut cfg = AgentConfig {
        base_url: "https://api.anthropic.com/v1".to_string(),
        api_key: Some("parent-key".to_string()),
        model: r("claude://claude-opus"),
        ..Default::default()
    };
    apply_model_ref(&mut cfg, r("local://my-local-model"), None).unwrap();
    assert_eq!(cfg.base_url, "http://localhost:8080/v1");
    assert_eq!(cfg.model, r("local://my-local-model"));
    // The identity IS the provider — the kind `Agent::new` will derive follows
    // from it, and cannot name a provider the endpoint doesn't belong to.
    assert_eq!(
        cfg.resolve_provider(cfg.model.provider().as_str())
            .map(|p| p.kind),
        Some(super::ResolvedProviderKind::BuiltIn)
    );
    // Unknown provider errors, leaving the config where it was.
    assert!(apply_model_ref(&mut cfg, r("nope://m"), None).is_err());
    assert_eq!(cfg.model, r("local://my-local-model"));
}

/// THE BUG THIS EXISTS TO KILL: a provider named with no model must never keep
/// the model you were running on somewhere else.
///
/// Six of the seven built-ins declare no default model. `repoint_to_provider`
/// left `cfg.model` untouched for every one of them — so `--provider openai`
/// while on `zen://kimi-k2` sent `kimi-k2` to api.openai.com, which has never
/// heard of it. There is no longer a way to even express that: naming a provider
/// without a model goes through the fallback chain, and when the chain has no
/// answer it is an ERROR, not a silent carry-over.
#[test]
fn a_provider_with_no_model_never_inherits_the_previous_providers_model() {
    use super::named_spec_ref;
    let cfg = AgentConfig {
        model: r("zen://kimi-k2"),
        ..Default::default()
    };
    // `openai` declares no default model, so a profile naming it without one
    // cannot be answered — and says so, naming what would settle it.
    //
    // Unconditional. An earlier revision guarded this on "…only if the last-used
    // store has no `openai` entry", which meant that for any developer who had
    // actually used openai, THE test protecting the central invariant of this
    // refactor quietly asserted nothing at all and still reported green.
    let err = named_spec_ref(&cfg, Some("openai://"))
        .unwrap_err()
        .to_string();
    assert!(err.contains("provider 'openai' needs a model"), "{err}");
    assert!(err.contains("openai://<model>"), "{err}");
    assert!(
        !err.contains("kimi-k2"),
        "the model from the provider being LEFT is never an answer: {err}"
    );
    // A provider that DOES declare one answers with it — never with kimi-k2.
    // (No built-in declares a model now, so this is shown with a `[providers.*]`
    // entry that sets `model`.)
    let mut cfg_declares = cfg.clone();
    cfg_declares.providers.insert(
        "declares".to_string(),
        ProviderConfig {
            base_url: "https://declares.example/v1".to_string(),
            model: Some("its-own-model".to_string()),
            ..Default::default()
        },
    );
    assert_eq!(
        named_spec_ref(&cfg_declares, Some("declares://")).unwrap(),
        Some(r("declares://its-own-model"))
    );
    // And a whole `provider://model` is always taken as given.
    assert_eq!(
        named_spec_ref(&cfg, Some("openai://gpt-5.5")).unwrap(),
        Some(r("openai://gpt-5.5"))
    );
    // A bare model stays on the provider in force (`ModelSpec::ModelOnly`).
    assert_eq!(
        named_spec_ref(&cfg, Some("grok-code")).unwrap(),
        Some(r("zen://grok-code"))
    );
    // Nothing named → nothing to change.
    assert_eq!(named_spec_ref(&cfg, None).unwrap(), None);
}

#[test]
fn apply_task_overrides_provider_repoints_and_gates() {
    use super::{
        ProviderConfig,
        apply_task_overrides,
    };
    let mut base = AgentConfig {
        base_url: "https://chatgpt.com/backend-api/codex".to_string(),
        api_key: None,
        model: r("chatgpt://gpt-5.6-sol"),
        ..Default::default()
    };
    // A custom remote provider with NO key anywhere → Missing → gate errors.
    base.providers.insert(
        "ghost".to_string(),
        ProviderConfig {
            base_url: "https://ghost.example/v1".to_string(),
            remote: Some(true),
            ..Default::default()
        },
    );

    // (a) un-authenticated provider → fail fast, no repoint.
    let mut cfg = base.clone();
    let err = apply_task_overrides(&mut cfg, &base, Some("ghost://m"))
        .unwrap_err()
        .to_string();
    assert!(err.contains("not configured"), "got: {err}");
    assert_eq!(cfg.base_url, base.base_url); // unchanged on error

    // (b) keyless `local` (built-in) with a model → switches the whole identity.
    let mut cfg = base.clone();
    apply_task_overrides(&mut cfg, &base, Some("local://deepseek-x")).unwrap();
    assert_eq!(cfg.base_url, "http://localhost:8080/v1");
    assert_eq!(cfg.model, r("local://deepseek-x"));

    // (c) provider without a default model and no model arg → error.
    //
    // Unconditional, because a delegation never consults the interactive
    // last-used store: the same `task` call must resolve to the same model on a
    // developer's machine as in CI, not to whatever a human last picked. (An
    // earlier revision guarded this on "…only if the store has no `local` entry",
    // which passes green while asserting nothing for anyone who has used it.)
    let mut cfg = base.clone();
    let err = apply_task_overrides(&mut cfg, &base, Some("local://"))
        .unwrap_err()
        .to_string();
    assert!(err.contains("provider 'local' needs a model"), "got: {err}");
    assert!(err.contains("local://<model>"), "got: {err}");
    assert_eq!(cfg.model, r("chatgpt://gpt-5.6-sol"), "unchanged on error");

    // (d) unknown provider → error.
    let mut cfg = base.clone();
    assert!(apply_task_overrides(&mut cfg, &base, Some("nope://m")).is_err());

    // (e) a BARE model id → override on the current provider, same endpoint.
    let mut cfg = base.clone();
    apply_task_overrides(&mut cfg, &base, Some("gpt-5.5")).unwrap();
    assert_eq!(cfg.base_url, base.base_url); // still chatgpt endpoint
    assert_eq!(cfg.model, r("chatgpt://gpt-5.5"));
    // …including a bare id with a SLASH in it: `://` is the only separator, so an
    // OpenRouter-style id never gets mistaken for a provider.
    let mut cfg = base.clone();
    apply_task_overrides(&mut cfg, &base, Some("moonshotai/kimi-k2")).unwrap();
    assert_eq!(cfg.base_url, base.base_url);
    assert_eq!(cfg.model, r("chatgpt://moonshotai/kimi-k2"));

    // (f) nothing named → no-op.
    let mut cfg = base.clone();
    apply_task_overrides(&mut cfg, &base, None).unwrap();
    assert_eq!(cfg.model, r("chatgpt://gpt-5.6-sol"));
}

// Spec Testing #4 — precedence: an ad-hoc provider/model override layered on
// a resolved agent profile wins on endpoint + model, while the profile's
// persona survives (repoint is persona-preserving).
#[test]
fn apply_task_overrides_wins_over_profile_but_keeps_persona() {
    use super::{
        SubagentProfile,
        apply_task_overrides,
        config_for_agent_profile,
        subagent_base_config,
    };
    let parent = AgentConfig {
        base_url: "https://api.anthropic.com/v1".to_string(),
        api_key: Some("parent-key".to_string()),
        model: r("claude://claude-opus"),
        ..Default::default()
    };
    // Resolve a profile with a persona + its own model, no provider (stays
    // on the parent endpoint).
    let prof = SubagentProfile {
        name: "reviewer".to_string(),
        model: Some(spec("claude-sonnet")),
        description: None,
        prompt: Some("Review only.".to_string()),
        read_only: Some(true),
        sandbox: None,
        builtin_only: false,
        tools: None,
        temperature: None,
        effort: None,
        max_steps: None,
        proactive: None,
    };
    let mut cfg = config_for_agent_profile(&subagent_base_config(&parent), &prof).unwrap();
    // Ad-hoc override to a different provider + model.
    apply_task_overrides(&mut cfg, &parent, Some("local://adhoc-model")).unwrap();
    // Endpoint + model come from the ad-hoc override, together.
    assert_eq!(cfg.base_url, "http://localhost:8080/v1");
    assert_eq!(cfg.model, r("local://adhoc-model"));
    // Persona from the profile survives the override.
    assert_eq!(cfg.agent_prompt.as_deref(), Some("Review only."));
    assert!(cfg.read_only);
}

#[test]
fn apply_task_overrides_can_return_to_original_parent_provider_auth() {
    use super::{
        ProviderConfig,
        SubagentProfile,
        apply_task_overrides,
        config_for_agent_profile,
        subagent_base_config,
    };

    let parent_endpoint = "https://parent-a.invalid/v1";
    let profile_endpoint = "https://profile-b.invalid/v1";
    let mut parent = AgentConfig {
        base_url: parent_endpoint.to_string(),
        api_key: Some("parent-a-key".to_string()),
        model: r("test-parent-a://parent-a-model"),
        ..Default::default()
    };
    parent.providers.insert(
        "test-parent-a".to_string(),
        ProviderConfig {
            base_url: parent_endpoint.to_string(),
            remote: Some(true),
            ..Default::default()
        },
    );
    parent.providers.insert(
        "test-profile-b".to_string(),
        ProviderConfig {
            base_url: profile_endpoint.to_string(),
            api_key: Some("profile-b-key".to_string()),
            model: Some("profile-b-model".to_string()),
            remote: Some(true),
            ..Default::default()
        },
    );
    // `test-profile-b://` — the provider, at ITS OWN declared model.
    let profile = SubagentProfile {
        name: "reviewer".to_string(),
        model: Some(spec("test-profile-b://profile-b-model")),
        description: None,
        prompt: Some("Preserve this persona.".to_string()),
        read_only: Some(true),
        sandbox: None,
        builtin_only: false,
        tools: None,
        temperature: None,
        effort: None,
        max_steps: None,
        proactive: None,
    };

    let base = subagent_base_config(&parent);
    let mut cfg = config_for_agent_profile(&base, &profile).unwrap();
    apply_task_overrides(&mut cfg, &base, Some("test-parent-a://adhoc-a-model")).unwrap();

    assert_eq!(cfg.base_url, parent_endpoint);
    assert_eq!(cfg.model, r("test-parent-a://adhoc-a-model"));
    assert_eq!(cfg.api_key.as_deref(), Some("parent-a-key"));
    assert_eq!(cfg.agent_prompt.as_deref(), Some("Preserve this persona."));
    assert!(cfg.read_only);
}

/// An ad-hoc `provider` override must not carry the parent's credential to a
/// different host. Key inheritance is endpoint-matched, so a target on another
/// base_url gets no key — and, having none of its own, is refused by the gate
/// rather than spawned with the wrong one.
#[test]
fn ad_hoc_provider_never_sends_the_parent_key_to_another_host() {
    use super::{
        ProviderConfig,
        apply_task_overrides,
    };

    let mut parent = AgentConfig {
        base_url: "https://parent.invalid/v1".to_string(),
        api_key: Some("parent-secret".to_string()),
        model: r("parent-p://parent-model"),
        ..Default::default()
    };
    // A remote provider on a DIFFERENT host that declares no credential of its
    // own — the only way it could get one is by inheriting the parent's.
    parent.providers.insert(
        "elsewhere".to_string(),
        ProviderConfig {
            base_url: "https://elsewhere.invalid/v1".to_string(),
            model: Some("some-model".to_string()),
            remote: Some(true),
            ..Default::default()
        },
    );

    let mut cfg = parent.clone();
    let err = apply_task_overrides(&mut cfg, &parent, Some("elsewhere://m"))
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("not configured"),
        "a cross-host target with no key of its own must be refused, got: {err}"
    );
    // And nothing moved — the parent's key never travelled.
    assert_eq!(cfg.base_url, "https://parent.invalid/v1");
    assert_eq!(cfg.api_key.as_deref(), Some("parent-secret"));
    assert_eq!(cfg.model, r("parent-p://parent-model"));
}

/// The ad-hoc auth gate must judge the target against the parent's **live**
/// endpoint, not the one the session launched on.
///
/// `SubagentTool.base` is the startup config; since the delegation runtime
/// landed, `cfg` is overlaid with the live endpoint before this runs. Passing
/// `self.base` as the auth context would judge a provider against an endpoint
/// a `/model` switch left long ago — so delegating to the provider you are
/// *currently on* could be rejected as "not configured".
#[tokio::test]
async fn ad_hoc_gate_judges_against_the_live_parent_endpoint() {
    use super::{
        ProviderConfig,
        SubagentProfile,
        SubagentTool,
        new_delegation_runtime,
        subagent_base_config,
    };
    use hrdr_tools::Tool;

    const LIVE: &str = "https://live-b.invalid/v1";
    let cwd = tempfile::tempdir().unwrap();

    let mut parent = AgentConfig {
        base_url: "https://startup-a.invalid/v1".to_string(),
        api_key: Some("key-a".to_string()),
        model: r("startup-a://m-a"),
        cwd: cwd.path().to_path_buf(),
        ..Default::default()
    };
    // Authenticated only by inheritance from a parent sitting on the same
    // endpoint — which the LIVE parent is, and the startup parent is not.
    parent.providers.insert(
        "b-alias".to_string(),
        ProviderConfig {
            base_url: LIVE.to_string(),
            remote: Some(true),
            ..Default::default()
        },
    );
    // A third provider, with a key of its own, that the agent profile repoints
    // to. This is what makes the parent context load-bearing: once the profile
    // has moved `cfg` to C, only the parent's endpoint can authenticate
    // `b-alias`, and the parent must be the LIVE one.
    parent.providers.insert(
        "c-other".to_string(),
        ProviderConfig {
            base_url: "https://c-other.invalid/v1".to_string(),
            api_key: Some("key-c".to_string()),
            model: Some("m-c".to_string()),
            remote: Some(true),
            ..Default::default()
        },
    );

    let profile = SubagentProfile {
        name: "reviewer".to_string(),
        model: Some(spec("c-other://m-c")),
        description: None,
        prompt: Some("Review.".to_string()),
        // Read-only, so the sub-agent changes nothing in the shared cwd:
        // this test exercises the auth gate, which runs before the spawn
        // regardless of capability.
        read_only: Some(true),
        sandbox: None,
        builtin_only: false,
        tools: None,
        temperature: None,
        effort: None,
        max_steps: None,
        proactive: None,
    };

    let base = subagent_base_config(&parent);
    let runtime = new_delegation_runtime(&base, &super::ResolvedModel::from_config(&base));
    // The session switched to provider B after launch (as `/model` would): the
    // live endpoint is published as ONE resolved identity, so what a sub-agent
    // inherits is a provider and a model that agree with each other.
    {
        let mut rt = runtime.lock().unwrap();
        // `b-alias` IS the live endpoint; the key is the one the session holds
        // for it after the switch — inherited, since the switch happened on that
        // very endpoint (the `same_endpoint` rule in `resolve_api_key`).
        let live = super::resolve(
            &r("b-alias://m-b"),
            &parent,
            Some(&super::AuthContext {
                api_key: Some("key-b"),
                base_url: LIVE,
            }),
        )
        .unwrap();
        assert_eq!(live.base_url(), LIVE);
        assert_eq!(live.api_key(), Some("key-b"));
        rt.endpoint.resolved = live;
    }

    let tool = SubagentTool::new(
        base,
        runtime,
        vec![profile],
        Arc::new(std::sync::Mutex::new(Vec::new())),
        Arc::new(std::sync::Mutex::new(0.0f64)),
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
        None,
        None,
        super::AgentRegistry::new(),
    );
    let ctx = hrdr_tools::ToolContext::new(cwd.path());
    // The profile repoints to `c-other`; the ad-hoc override then asks for
    // `b-alias`, which only the parent's live endpoint can authenticate.
    // `background` returns as soon as the sub-agent is spawned, so this asserts
    // the gate's verdict without waiting on the (unreachable) endpoint.
    let res = tool
        .execute(
            serde_json::json!({
                "prompt": "p",
                "description": "d",
                "agent": "reviewer",
                "provider": "b-alias",
                "model": "m",
            }),
            &ctx,
        )
        .await;
    assert!(
        res.is_ok(),
        "b-alias sits on the parent's LIVE endpoint and must pass the gate, got: {:?}",
        res.err()
    );
}

#[test]
fn subagent_base_config_clears_the_transcript_cell() {
    use std::sync::{
        Arc,
        Mutex,
    };
    let cfg = AgentConfig {
        child_transcript_dir: Some(Arc::new(Mutex::new(Some(
            crate::ChildTranscriptDir::resolve(
                std::path::Path::new("/x"),
                crate::SessionRelativePath::default(),
            ),
        )))),
        ..AgentConfig::default()
    };
    let base = subagent_base_config(&cfg);
    assert!(base.child_transcript_dir.is_none());
}

/// Matrix over `subagent_base_config` + `config_for_agent_profile`: a session's
/// command-line flag reaches delegated sub-agents and overrides their profile
/// declaration in both directions (`E(flag, read_only)`), except built-in
/// `prisoner`, which stays jailed. Without a flag, a delegated child's own
/// declaration still applies as-is over its parent's non-jail mode.
#[test]
fn delegated_children_follow_the_flag_matrix_except_builtin_prisoner() {
    use super::{
        SubagentProfile,
        config_for_agent_profile,
        subagent_base_config,
    };
    use crate::{
        builtin_subagent_profiles,
        effective_sandbox,
    };

    let builtins = builtin_subagent_profiles();
    let builtin = |name: &str| {
        builtins
            .iter()
            .find(|p| p.name == name)
            .expect("built-in exists")
            .clone()
    };
    let custom_jail = SubagentProfile {
        name: "warden".to_string(),
        read_only: Some(false),
        sandbox: Some(hrdr_tools::SandboxMode::Jail),
        ..Default::default()
    };
    let custom_none = SubagentProfile {
        name: "loose".to_string(),
        read_only: Some(false),
        sandbox: Some(hrdr_tools::SandboxMode::None),
        ..Default::default()
    };

    let flags = [
        None,
        Some(hrdr_tools::SandboxMode::None),
        Some(hrdr_tools::SandboxMode::Write),
        Some(hrdr_tools::SandboxMode::Jail),
    ];
    let sessions = [
        hrdr_tools::SandboxMode::Write,
        hrdr_tools::SandboxMode::Jail,
        hrdr_tools::SandboxMode::None,
    ];
    for session in sessions {
        for flag in flags {
            let parent = AgentConfig {
                sandbox: session,
                session_sandbox: session,
                sandbox_flag: flag,
                ..Default::default()
            };
            let base = subagent_base_config(&parent);
            assert_eq!(base.sandbox_flag, flag);
            assert_eq!(base.session_sandbox, base.sandbox);

            for profile in [
                custom_jail.clone(),
                custom_none.clone(),
                builtin("generalist"),
                builtin("explorer"),
                builtin("prisoner"),
            ] {
                let mut cfg = config_for_agent_profile(&base, &profile).unwrap();
                assert_eq!(cfg.sandbox_flag, flag, "{}: flag carried", profile.name);
                assert_eq!(
                    cfg.read_only,
                    profile.is_read_only(),
                    "{}: read_only follows the profile, never widens by flag",
                    profile.name
                );
                let expected_chosen = if profile.keeps_builtin_jail() {
                    hrdr_tools::SandboxMode::Jail
                } else if let Some(f) = flag {
                    f
                } else {
                    profile.sandbox.unwrap_or(base.sandbox)
                };
                assert_eq!(
                    cfg.sandbox, expected_chosen,
                    "{} session={session:?} flag={flag:?}",
                    profile.name
                );
                cfg.delegated = true;
                let agent = crate::Agent::new(cfg).unwrap();
                assert_eq!(
                    agent.sandbox_policy().mode,
                    effective_sandbox(expected_chosen, profile.is_read_only()),
                    "{} effective mode (session={session:?} flag={flag:?})",
                    profile.name
                );
            }
        }
    }

    // Built-in `prisoner` keeps `jail` under no flag, `--yolo` and
    // `--sandbox write`, even from a `none` session.
    for flag in [
        None,
        Some(hrdr_tools::SandboxMode::None),
        Some(hrdr_tools::SandboxMode::Write),
    ] {
        let base = subagent_base_config(&AgentConfig {
            sandbox: hrdr_tools::SandboxMode::None,
            sandbox_flag: flag,
            ..Default::default()
        });
        let cfg = config_for_agent_profile(&base, &builtin("prisoner")).unwrap();
        assert_eq!(cfg.sandbox, hrdr_tools::SandboxMode::Jail);
        assert_eq!(
            effective_sandbox(cfg.sandbox, cfg.read_only),
            hrdr_tools::SandboxMode::Jail
        );
    }
}

/// Only hrdr's built-in `prisoner` (`builtin_only: true` + `sandbox: jail`)
/// keeps its `jail` under a command-line sandbox flag:
/// - a `[[subagent]]` overlay on built-in `prisoner` that does not change
///   `sandbox` inherits the marker and stays jailed;
/// - an overlay that replaces `sandbox` drops the exemption (`keeps_builtin_jail`
///   requires `sandbox: jail`) and follows the flag / declared mode;
/// - a hand-constructed custom profile (even named `prisoner`, or declaring
///   `jail` with `builtin_only: false`) never gets the exemption, and
///   `resolve_agent_profiles` never lets config transfer `builtin_only` onto
///   another profile.
#[test]
fn only_the_builtin_prisoner_keeps_its_jail_under_flags() {
    use super::{
        SubagentProfile,
        config_for_agent_profile,
        subagent_base_config,
    };
    use crate::{
        builtin_subagent_profiles,
        resolve_agent_profiles,
    };

    let builtin_prisoner = builtin_subagent_profiles()
        .into_iter()
        .find(|p| p.name == "prisoner")
        .unwrap();
    assert!(builtin_prisoner.keeps_builtin_jail());

    let flag_base = subagent_base_config(&AgentConfig {
        sandbox: hrdr_tools::SandboxMode::None,
        sandbox_flag: Some(hrdr_tools::SandboxMode::None),
        ..Default::default()
    });

    // 1. A model-only `[[subagent]]` overlay inherits the built-in's jail marker.
    let resolved = resolve_agent_profiles(&AgentConfig {
        subagent_profiles: vec![SubagentProfile {
            name: "prisoner".to_string(),
            model: Some(crate::ModelSpec::ModelOnly("other-model".to_string())),
            ..Default::default()
        }],
        ..Default::default()
    })
    .unwrap();
    let overlaid = resolved.iter().find(|p| p.name == "prisoner").unwrap();
    assert!(overlaid.keeps_builtin_jail());
    let cfg = config_for_agent_profile(&flag_base, overlaid).unwrap();
    assert_eq!(
        cfg.sandbox,
        hrdr_tools::SandboxMode::Jail,
        "model-only overlay stays jailed"
    );

    // 2. An overlay replacing `sandbox` loses `keeps_builtin_jail` — and a
    //    flag overrides the newly declared mode.
    for replacement in [
        Some(hrdr_tools::SandboxMode::Write),
        Some(hrdr_tools::SandboxMode::None),
    ] {
        let resolved = resolve_agent_profiles(&AgentConfig {
            subagent_profiles: vec![SubagentProfile {
                name: "prisoner".to_string(),
                sandbox: replacement,
                ..Default::default()
            }],
            ..Default::default()
        })
        .unwrap();
        let overlaid = resolved.iter().find(|p| p.name == "prisoner").unwrap();
        assert!(!overlaid.keeps_builtin_jail());
        assert!(
            !overlaid.builtin_only,
            "overlay cannot smuggle the marker back in"
        );
        let cfg = config_for_agent_profile(&flag_base, overlaid).unwrap();
        assert_eq!(
            cfg.sandbox,
            hrdr_tools::SandboxMode::None,
            "a profile that replaced prisoner's `sandbox` is no longer exempt"
        );
    }

    // 3. A non-built-in profile named `prisoner` (or declaring `jail`) never
    //    gets `keeps_builtin_jail` from its name or its `sandbox` alone.
    for name in ["prisoner", "warden"] {
        let custom = SubagentProfile {
            name: name.to_string(),
            sandbox: Some(hrdr_tools::SandboxMode::Jail),
            builtin_only: false,
            ..Default::default()
        };
        assert!(!custom.keeps_builtin_jail());
        let cfg = config_for_agent_profile(&flag_base, &custom).unwrap();
        assert_eq!(cfg.sandbox, hrdr_tools::SandboxMode::None);
    }
}

#[tokio::test]
async fn subagent_tool_and_registry_refuse_delegation_under_no_background() {
    let dir = tempfile::tempdir().unwrap();
    let base = AgentConfig {
        model: r("local://m"),
        cwd: dir.path().to_path_buf(),
        ..Default::default()
    };
    let runtime = crate::new_delegation_runtime(&base, &crate::ResolvedModel::from_config(&base));
    let tool = SubagentTool::new(
        base,
        runtime,
        Vec::new(),
        std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
        std::sync::Arc::new(std::sync::Mutex::new(0.0_f64)),
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        None,
        None,
        AgentRegistry::new(),
    );
    let mut ctx = hrdr_tools::ToolContext::new(dir.path().to_path_buf());
    ctx.narrowing.no_background = true;
    let args = serde_json::json!({"prompt": "do it", "description": "test"});
    let err = hrdr_tools::Tool::execute(&tool, args.clone(), &ctx)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("sub-agent delegation is disabled"), "{err}");

    let mut registry = hrdr_tools::ToolRegistry::new();
    registry.register(std::sync::Arc::new(tool));
    let err = registry
        .execute("agent", args, &ctx)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("sub-agent delegation is disabled"), "{err}");
}
