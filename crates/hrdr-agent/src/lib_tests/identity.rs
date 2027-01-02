use super::*;

/// A provider switch publishes the whole endpoint — a sub-agent spawned after
/// one must not be pointed at the endpoint the session left.
///
/// ASSERTION CHANGED (provider/model coupling): this was
/// `individual_setters_publish_the_delegation_runtime`, and it drove the three
/// setters (`set_endpoint` + `set_provider_identity` + `set_api_version`) that
/// could each move a piece of the endpoint on their own. Those are gone: the
/// pieces move together or not at all. The one mutator left is `set_model_ref`,
/// and the same guarantee is asserted of it.
#[test]
fn a_provider_switch_publishes_the_whole_endpoint() {
    use super::ProviderConfig;
    let mut cfg = AgentConfig {
        model: r("local://old"),
        ..Default::default()
    };
    cfg.providers.insert(
        "new".to_string(),
        ProviderConfig {
            base_url: "https://new.example/v1".to_string(),
            api_key: Some("new-key".to_string()),
            remote: Some(true),
            ..Default::default()
        },
    );
    let mut agent = Agent::new(cfg).unwrap();
    agent.set_model_ref(r("new://m")).unwrap();

    let runtime = agent
        .delegation_runtime
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let e = &runtime.endpoint.resolved;
    // The endpoint is the PROVIDER'S — the only place one can come from — and the
    // key, the kind and the identity moved with it, in one step.
    assert_eq!(e.base_url(), "https://new.example/v1");
    assert_eq!(e.api_key(), Some("new-key"));
    assert_eq!(e.reference(), &r("new://m"));
    assert_eq!(e.kind(), super::ResolvedProviderKind::Custom);
}

/// `validate_ref` asks about a CANDIDATE and moves nothing — that is the whole
/// point: the `/model` switch path calls it *before* `set_model_ref`, so a refusal
/// leaves the agent on the identity it already has.
///
/// It also resolves the candidate exactly as `set_model_ref` would — same
/// providers, same endpoints — so what is validated is what would be adopted, not
/// an approximation of it.
#[test]
fn validate_ref_judges_a_candidate_without_moving_the_agent() {
    let agent = Agent::new(AgentConfig {
        model: r("local://old"),
        ..Default::default()
    })
    .unwrap();

    // A provider that is neither a built-in nor a `[providers.*]` cannot even be
    // resolved, let alone validated — and the agent does not budge.
    assert!(agent.validate_ref(&r("nosuchprovider://m")).is_err());
    // A real one validates. Note what it CANNOT return: the pass is network-free,
    // and nothing network-free is allowed to refuse a model — an unproven absence
    // comes back as `Unconfirmed` for the edge to settle, never as an `Err`.
    assert_eq!(
        agent.validate_ref(&r("local://qwen3")).unwrap(),
        crate::validate::Identity::Known(Vec::new()),
    );
    assert_eq!(
        agent.model_ref(),
        &r("local://old"),
        "asking a question moves nothing",
    );
    assert_eq!(
        agent.endpoint_base_url(),
        crate::DEFAULT_BASE_URL,
        "and the agent is still on its provider's endpoint",
    );
}

#[test]
fn delegation_runtime_initialized_from_agent_config() {
    let cfg = AgentConfig {
        base_url: "https://custom.example/v1".to_string(),
        model: r("local://primary-model"),
        effort: Some("low".to_string()),
        subagents: false,
        headers: vec![("X-Test".to_string(), "value".to_string())],
        subagent_model: Some(spec("subagent-model")),
        ..Default::default()
    };

    let agent = Agent::new(cfg.clone()).unwrap();
    let runtime = agent
        .delegation_runtime
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    assert_eq!(runtime.public.reference, cfg.model);
    assert_eq!(runtime.public.effort, cfg.effort);
    assert_eq!(runtime.public.delegation_enabled, cfg.subagents);
    assert_eq!(runtime.explicit_subagent_model, cfg.subagent_model);

    // The endpoint is the config's — ADOPTED, not re-resolved: it is what an
    // earlier `resolve()` produced (against a provider table this agent may no
    // longer hold), and construction must talk to what it was handed.
    let e = &runtime.endpoint.resolved;
    assert_eq!(e.reference(), &cfg.model);
    assert_eq!(e.base_url(), "https://custom.example/v1");
    assert_eq!(e.api_key(), cfg.api_key.as_deref());
    assert_eq!(e.api_version(), cfg.api_version.as_deref());
    assert_eq!(e.headers(), cfg.headers.as_slice());
    assert_eq!(e.kind(), super::ResolvedProviderKind::BuiltIn);
    assert_eq!(runtime.endpoint.effort, Some("low".to_string()));
}

#[test]
fn unnamed_model_rejects_native_backends_but_not_openai_compatible_ones() {
    for (provider, expected_provider, base_url, backend) in [
        (
            "anthropic",
            "claude",
            "https://api.anthropic.com/v1",
            "Anthropic Messages",
        ),
        (
            "chatgpt",
            "openai",
            "https://chatgpt.com/backend-api/codex",
            "OpenAI Responses",
        ),
    ] {
        let error = Agent::new(AgentConfig {
            model: r(&format!("{provider}://default")),
            base_url: base_url.to_string(),
            ..Default::default()
        })
        .err()
        .expect("native backends require a model");
        let message = error.to_string();
        assert!(message.contains(expected_provider), "{message}");
        assert!(message.contains(backend), "{message}");
        assert!(message.contains("explicit model"), "{message}");
    }

    Agent::new(AgentConfig {
        model: r("local://default"),
        base_url: "http://gpu-box.lan:8000/v1".to_string(),
        ..Default::default()
    })
    .expect("OpenAI-compatible endpoints retain unnamed-model support");
}

#[test]
fn set_model_ref_rejects_unnamed_native_identity_without_mutating() {
    let mut cfg = AgentConfig {
        model: r("local://old"),
        ..Default::default()
    };
    cfg.providers.insert(
        "native".to_string(),
        ProviderConfig {
            base_url: "https://api.anthropic.com/v1".to_string(),
            remote: Some(true),
            ..Default::default()
        },
    );
    let mut agent = Agent::new(cfg).unwrap();
    let before = agent.model_ref().clone();
    let endpoint_before = agent.endpoint_base_url();
    let history_before = Arc::clone(&agent.messages);

    let error = agent
        .set_model_ref(r("native://default"))
        .expect_err("the native backend requires an explicit model");
    assert!(error.to_string().contains("explicit model"), "{error:#}");
    assert_eq!(agent.model_ref(), &before);
    assert_eq!(agent.endpoint_base_url(), endpoint_before);
    assert!(Arc::ptr_eq(&agent.messages, &history_before));
}

/// THE ONE MUTATOR: a switch moves the identity AND everything derived from it
/// — endpoint, key, api-version, headers, trust kind, the client's model — in
/// one step. There is no way to move one without the others, which is what the
/// five setters this replaces made possible.
#[test]
fn set_model_ref_moves_the_whole_identity_at_once() {
    use super::{
        ProviderConfig,
        ResolvedProviderKind,
    };
    let mut cfg = AgentConfig {
        model: r("local://old"),
        ..Default::default()
    };
    cfg.providers.insert(
        "next".to_string(),
        ProviderConfig {
            base_url: "https://next.example/v1".to_string(),
            api_key: Some("secret".to_string()),
            remote: Some(true),
            headers: HashMap::from([("X-Route".to_string(), "next".to_string())]),
            api_version: Some("2025-01-01".to_string()),
            ..Default::default()
        },
    );
    let mut agent = Agent::new(cfg).unwrap();
    agent.set_model_ref(r("next://new")).unwrap();

    // The client — what actually talks — moved with it.
    assert_eq!(agent.client.model, "new");
    assert_eq!(agent.client.base_url(), "https://next.example/v1");
    assert!(agent.client.has_api_key());

    let runtime = agent
        .delegation_runtime
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    assert_eq!(runtime.public.reference, r("next://new"));
    let e = &runtime.endpoint.resolved;
    assert_eq!(e.base_url(), "https://next.example/v1");
    assert_eq!(e.api_key(), Some("secret"));
    assert_eq!(e.api_version(), Some("2025-01-01"));
    assert_eq!(e.kind(), ResolvedProviderKind::Custom);
    assert_eq!(e.headers()[0].0, "X-Route");
    drop(runtime);

    // An unknown provider is refused, and the agent is left exactly as it was —
    // a failed switch must not strand it half-moved.
    assert!(agent.set_model_ref(r("nosuchprovider://m")).is_err());
    assert_eq!(agent.model_ref(), &r("next://new"));
    assert_eq!(agent.client.base_url(), "https://next.example/v1");
}

#[test]
fn chatgpt_model_capabilities_enable_astra_and_clear_on_switch() {
    use crate::ChatGptModel;
    use hrdr_llm::Client;

    let cfg = AgentConfig {
        model: r("openai://gpt-6-astra"),
        ..Default::default()
    };
    let astra_resolved =
        super::resolve::oauth_derived_with(super::resolve(&cfg.model, &cfg, None).unwrap(), true);
    let astra = ChatGptModel {
        slug: "gpt-6-astra".to_string(),
        use_responses_lite: true,
        multi_agent_reasoning_effort: Some("xhigh".to_string()),
        input_modalities: vec!["text".to_string(), "image".to_string()],
        ..Default::default()
    };
    let mut client = Client::new(
        astra_resolved.base_url(),
        None,
        astra_resolved.reference().model(),
    );
    crate::agent_impl::apply_chatgpt_model_capabilities_from(&mut client, &astra_resolved, None);
    assert!(
        client.responses_lite(),
        "built-in fallback must protect a cold cache"
    );
    assert_eq!(client.input_modalities().unwrap(), ["text", "image"]);
    assert_eq!(client.ultra_effort_override(), Some("xhigh"));
    let notices = super::preflight_notices(&cfg.providers, &astra_resolved);
    assert!(
        notices
            .iter()
            .any(|notice| notice.contains("does not provide Codex's code-mode interpreter")),
        "{notices:?}"
    );

    crate::agent_impl::apply_chatgpt_model_capabilities_from(
        &mut client,
        &astra_resolved,
        Some(ChatGptModel {
            slug: "gpt-6-astra".to_string(),
            input_modalities: Vec::new(),
            ..Default::default()
        }),
    );
    assert!(
        !client.responses_lite(),
        "present catalog metadata is authoritative"
    );
    assert!(client.input_modalities().unwrap().is_empty());
    assert_eq!(client.ultra_effort_override(), None);

    crate::agent_impl::apply_chatgpt_model_capabilities_from(
        &mut client,
        &astra_resolved,
        Some(astra),
    );
    assert!(client.responses_lite());
    assert_eq!(client.input_modalities().unwrap(), ["text", "image"]);
    assert_eq!(client.ultra_effort_override(), Some("xhigh"));

    let local = super::resolve(&r("local://other"), &cfg, None).unwrap();
    crate::agent_impl::apply_chatgpt_model_capabilities_from(&mut client, &local, None);
    assert!(!client.responses_lite());
    assert_eq!(client.input_modalities(), None);
    assert_eq!(client.ultra_effort_override(), None);
}

/// **THE ENDPOINT BELONGS TO THE PROVIDER.** A `/model` switch always lands on
/// the endpoint the identity's provider defines — there is no session-local
/// address that can outlive the resolve, because nothing but a provider
/// definition (a built-in preset, or a `[providers.*]` table) can name one.
#[test]
fn a_model_change_always_lands_on_the_providers_endpoint() {
    let mut agent = Agent::new(AgentConfig {
        model: r("local://old"),
        ..Default::default()
    })
    .unwrap();
    agent.set_model_ref(r("local://new")).unwrap();
    assert_eq!(agent.client.model, "new");
    assert_eq!(
        agent.client.base_url(),
        crate::DEFAULT_BASE_URL,
        "`local` is its preset endpoint, and a model switch cannot move it"
    );

    agent.set_model_ref(r("openai://gpt-5")).unwrap();
    assert_eq!(
        agent.client.base_url(),
        "https://api.openai.com/v1",
        "…and a provider switch lands on that provider's own endpoint"
    );
}

/// Every agent gets an opaque `prompt_cache_key`, it is the same for the life
/// of the agent, it survives a `/model` switch, and two agents never share
/// one. Without it, GPT-5.6 does not reliably match OpenAI's prompt cache —
/// and the failure mode is silent, so only a test catches a dropped key.
#[test]
fn every_agent_gets_its_own_stable_opaque_prompt_cache_key() {
    let mut agent = Agent::new(AgentConfig {
        model: r("openai://gpt-5-6"),
        ..Default::default()
    })
    .unwrap();
    let key = agent
        .client
        .prompt_cache_key()
        .expect("an agent must always carry a key")
        .to_string();
    // Opaque: 16 random bytes as hex. Nothing about the machine — no path, no
    // project name, no hostname — may ride to OpenAI on every request.
    assert_eq!(key.len(), 32, "expected 16 hex-encoded random bytes: {key}");
    assert!(key.chars().all(|c| c.is_ascii_hexdigit()));

    // A `/model` switch rebuilds endpoint, key, headers and api-version; the
    // cache key must come through unchanged, because the conversation did.
    agent.set_model_ref(r("openrouter://some-model")).unwrap();
    assert_eq!(agent.client.prompt_cache_key(), Some(key.as_str()));
    agent.set_model_ref(r("openai://gpt-5-6")).unwrap();
    assert_eq!(agent.client.prompt_cache_key(), Some(key.as_str()));

    // A second agent — a delegated sub-agent is built through this same
    // constructor — gets its own. Its prompt prefix differs (persona, cwd),
    // so sharing a key would point two prefixes at one cache slot and pool
    // traffic OpenAI asks be kept near 15 requests per minute per key.
    let other = Agent::new(AgentConfig {
        model: r("openai://gpt-5-6"),
        ..Default::default()
    })
    .unwrap();
    assert_ne!(other.client.prompt_cache_key(), Some(key.as_str()));
}

/// `/clear` starts a new conversation, and the key is the conversation's: it
/// also goes out as the `session-id` header, which routes to a prompt cache.
#[test]
fn clear_mints_a_new_prompt_cache_key() {
    let mut agent = Agent::new(AgentConfig {
        model: r("openai://gpt-5-6"),
        ..Default::default()
    })
    .unwrap();
    let before = agent.client.prompt_cache_key().unwrap().to_string();
    agent.clear();
    let after = agent.client.prompt_cache_key().unwrap().to_string();
    assert_ne!(after, before);
    // And it is the one a later switch re-asserts.
    agent.set_model_ref(r("openrouter://some-model")).unwrap();
    assert_eq!(agent.client.prompt_cache_key(), Some(after.as_str()));
}

#[test]
fn set_model_ref_and_effort_refresh_delegation_runtime() {
    let mut agent = Agent::new(AgentConfig {
        model: r("openai://m"),
        effort: Some("off".to_string()),
        ..Default::default()
    })
    .unwrap();

    agent.set_model_ref(r("openrouter://new-model")).unwrap();
    agent.set_effort(Some("high".to_string()));

    let runtime = agent
        .delegation_runtime
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    assert_eq!(runtime.public.reference, r("openrouter://new-model"));
    assert_eq!(
        runtime.endpoint.resolved.reference(),
        &r("openrouter://new-model")
    );
    assert_eq!(runtime.public.effort, Some("high".to_string()));
    assert_eq!(runtime.endpoint.effort, Some("high".to_string()));
}

#[test]
fn context_window_for_is_gated_on_the_codex_endpoint_not_the_name() {
    use super::{
        CHATGPT_CODEX_BASE_URL,
        context_window_for,
    };
    // The real Codex endpoint resolves an uncached slug to the preset floor —
    // models.dev is never consulted for it (an API model of the same id would
    // carry the wrong window). Deterministic: the slug is absent from any cache.
    assert_eq!(
        context_window_for(
            Some("chatgpt"),
            CHATGPT_CODEX_BASE_URL,
            "totally-fake-model-xyz"
        ),
        Some(272_000),
        "the Codex endpoint falls back to its preset floor, never to models.dev"
    );
    // The same unknown slug on a non-Codex endpoint has no models.dev entry → None.
    assert_eq!(
        context_window_for(
            Some("zen"),
            "https://opencode.ai/zen/v1",
            "totally-fake-model-xyz"
        ),
        None
    );
    // REGRESSION (name-vs-endpoint): a provider *named* "chatgpt" but pointed at
    // some other URL is a Custom endpoint — it must NOT hit the account cache /
    // preset floor. It resolves via models.dev (here: None), never 272k.
    assert_eq!(
        context_window_for(
            Some("chatgpt"),
            "http://localhost:9099/v1",
            "totally-fake-model-xyz"
        ),
        None,
        "a chatgpt-named provider off the Codex URL is not the Codex endpoint"
    );
}

/// An agent knows the window it works against from the moment it is built —
/// not after its first reply, and not because a caller computed one for it.
/// That is what lets one code path fill every agent's gauge: `Agent::new`
/// decides it, `publish_chrome` publishes it into whatever registry entry the
/// agent is attached to, session's own or delegated alike.
#[test]
fn an_agent_knows_its_window_before_its_first_turn() {
    let cfg = AgentConfig {
        base_url: super::CHATGPT_CODEX_BASE_URL.into(),
        model: r("chatgpt://totally-fake-model-xyz"),
        // Nothing configured → the identity must answer. A ChatGPT agent's
        // gauge reads the account-catalog window (the preset floor for an
        // uncached slug), not the models.dev `None` this used to give.
        context_window: None,
        ..Default::default()
    };
    let agent = Agent::new(cfg).expect("an agent builds");
    assert_eq!(agent.context_window, Some(272_000));
}

/// The agent publishes the exact token count its own policy compacts at, so
/// a frontend's gauge turns red where compaction actually fires — including
/// a configured `auto_compact_size`, which the raw `window − reserved`
/// figure knows nothing about.
#[test]
fn publish_chrome_carries_the_agents_resolved_compaction_threshold() {
    use crate::{
        AgentUsage,
        AutoCompactSize,
    };

    let published = |size: Option<AutoCompactSize>| -> Option<u32> {
        let agent = Agent::new(AgentConfig {
            context_window: Some(200_000),
            auto_compact_size: size,
            ..Default::default()
        })
        .unwrap();
        let shared = AgentHandle::new(agent);
        let live = AgentRegistry::new();
        live.register_session(
            shared.clone(),
            crate::Mailbox::new(),
            "m".to_string(),
            None,
            String::new(),
            AgentUsage::default(),
        );
        shared
            .try_lock()
            .expect("the agent is not locked")
            .attach_live(live.clone(), MAIN_KEY);
        live.with(|v| {
            v.iter()
                .find(|e| e.key == MAIN_KEY)
                .and_then(|e| e.auto_compact_at)
        })
    };

    // A share resolves against the model's own window: 50% of 200k.
    assert_eq!(published(Some(AutoCompactSize::Percent(50))), Some(100_000));

    // A reload that changes only the size republishes the threshold: without
    // it the gauge would keep drawing the old red line.
    let agent = Agent::new(AgentConfig {
        context_window: Some(200_000),
        ..Default::default()
    })
    .unwrap();
    let shared = AgentHandle::new(agent);
    let live = AgentRegistry::new();
    live.register_session(
        shared.clone(),
        crate::Mailbox::new(),
        "m".to_string(),
        None,
        String::new(),
        AgentUsage::default(),
    );
    let published_at = |live: &AgentRegistry| {
        live.with(|v| {
            v.iter()
                .find(|e| e.key == MAIN_KEY)
                .and_then(|e| e.auto_compact_at)
        })
    };
    {
        let mut agent = shared.try_lock().expect("the agent is not locked");
        agent.attach_live(live.clone(), MAIN_KEY);
        assert_eq!(
            published_at(&live),
            Some(140_000),
            "control: the unconfigured default publishes 70% of the 200k window"
        );
        agent.set_auto_compact_size(Some(AutoCompactSize::Percent(50)));
    }
    assert_eq!(
        published_at(&live),
        Some(100_000),
        "the setter republishes the resolved threshold for the gauge"
    );
    // An unconfigured size publishes the default share of the window.
    assert_eq!(
        published(None),
        Some(140_000),
        "70% of the 200k window, the default the gauge draws"
    );
}

/// Compacting must clear the last prompt reading, whoever triggered it.
///
/// The reading describes the history that was just replaced. Left in place, a
/// frontend-driven `/compact` (or the TUI's threshold pass) hands the agent a
/// stale, over-the-trigger figure — and on its very next round the agent
/// compacts the history it just compacted: a second summarising model call and
/// a second notice, for nothing.
#[tokio::test]
async fn compacting_clears_the_stale_prompt_reading() {
    use super::{
        CompactionPolicy,
        auto_compact_floor,
        should_auto_compact,
    };
    let mut agent = Agent::new(AgentConfig {
        context_window: Some(64_000),
        ..Default::default()
    })
    .unwrap();
    let policy = |agent: &Agent| CompactionPolicy {
        enabled: true,
        size: None,
        window: agent.context_window,
        reserved: agent.compaction_reserved,
        floor: auto_compact_floor(agent.preserve_recent_tokens),
    };
    agent.last_prompt_tokens = Some(60_000);
    assert!(should_auto_compact(
        agent.last_prompt_tokens,
        &policy(&agent)
    ));

    // Nothing to summarise (system prompt only), so this is a no-op compaction
    // — but it must still retire the reading.
    let _ = agent
        .compact(crate::CompactionReason::UserRequested, None, &mut |_| {})
        .await;
    assert_eq!(
        agent.last_prompt_tokens, None,
        "the reading described a history that no longer exists"
    );
    assert!(
        !should_auto_compact(agent.last_prompt_tokens, &policy(&agent)),
        "so the agent does not immediately re-compact"
    );
}

/// `clear()` (a `/new` conversation) must forget a recorded self-compaction
/// failure — otherwise a summarizer failure in one conversation silently
/// suppresses proactive compaction in the conversation that follows it in
/// the same session, even though `clear()` starts from a blank history that
/// has nothing to do with why the summarizer failed.
#[test]
fn clear_resets_the_self_compact_failure_record() {
    let mut agent = Agent::new(AgentConfig::default()).unwrap();
    agent.self_compact_failed_at = Some(100_000);
    agent.clear();
    assert_eq!(
        agent.self_compact_failed_at, None,
        "a fresh conversation gets a fresh chance at proactive compaction"
    );
}

// ── Trusted provider identity (Task 1) ───────────────────────────────────

/// The OAuth bearer must never outlive the provider it belongs to. The bearer
/// and `ChatGPT-Account-Id` header live only on the client (a completed OAuth
/// injection writes them straight there, never into the resolved identity), so
/// an identity switch to a provider that doesn't have them must clear them —
/// otherwise we would send a ChatGPT subscription token to an unrelated host.
///
/// Hermetic: the switched-from ChatGPT state is simulated on the client rather
/// than built by logging in (the auth-derived switch reads the global OAuth
/// store, which a parallel test must not seed).
#[tokio::test]
async fn switching_identity_leaves_no_stale_bearer_or_account_header() {
    let mut agent = Agent::new(AgentConfig {
        model: r("openrouter://some-model"),
        api_key: Some("or-key".to_string()),
        ..Default::default()
    })
    .unwrap();
    // Stand in for a completed ChatGPT OAuth injection: bearer + account header,
    // exactly as `refresh_oauth_if_needed` writes them — on the client only.
    agent.client.set_api_key(Some("oauth-bearer".to_string()));
    agent.client.set_headers(vec![(
        "ChatGPT-Account-Id".to_string(),
        "acct-123".to_string(),
    )]);
    assert!(agent.client().has_api_key());

    // Switch to the keyless `local` provider — ONE call, because there is one
    // identity: the endpoint, the key, the headers and the trust kind move with
    // it or not at all.
    agent.set_model_ref(r("local://small")).unwrap();
    assert!(!agent.resolved().is_codex_oauth());
    agent.refresh_oauth_if_needed().await;

    assert!(
        !agent.client().has_api_key(),
        "the ChatGPT bearer must not survive a switch to a keyless provider"
    );
    assert!(
        !agent.client().extra_headers_contains("ChatGPT-Account-Id"),
        "the account header must not survive a switch away from ChatGPT"
    );
}
