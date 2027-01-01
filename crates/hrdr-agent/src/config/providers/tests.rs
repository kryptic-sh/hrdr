use super::*;

#[cfg(test)]
mod cache_mode_tests {
    use super::*;

    /// The `auto` branch's Anthropic arm, pinned end to end. It is decided by
    /// hrdr-llm's backend detection (host-keyed), so the assertions below are the
    /// only thing that would notice if that seam stopped agreeing with what
    /// `is_anthropic_native` promises — `cache_control` breakpoints emitted only
    /// where the native Messages API will actually honour them.
    #[test]
    fn auto_enables_caching_on_the_anthropic_backend_only() {
        // Anthropic's own host, and a subdomain of it: native Messages API → on.
        assert_eq!(
            resolve_cache_mode(None, "https://api.anthropic.com/v1"),
            CacheMode::Ephemeral
        );
        assert_eq!(
            resolve_cache_mode(Some("auto"), "https://eu.anthropic.com/v1"),
            CacheMode::Ephemeral
        );
        assert!(is_anthropic_native("https://api.anthropic.com/v1"));

        // An OpenAI-compat gateway is not the Anthropic backend even when it
        // serves Claude models: the marker would be rejected or ignored → off.
        assert_eq!(
            resolve_cache_mode(None, "https://api.together.xyz/v1"),
            CacheMode::Off
        );
        assert_eq!(
            resolve_cache_mode(Some("auto"), "http://localhost:1234/v1"),
            CacheMode::Off
        );
        assert!(!is_anthropic_native("https://api.together.xyz/v1"));

        // DeepSeek caches automatically with no `cache_control` support — the
        // marker buys nothing, so the deliberate answer is `Off`: nothing sent.
        assert_eq!(
            resolve_cache_mode(None, "https://api.deepseek.com"),
            CacheMode::Off
        );

        // A lookalike host must not satisfy the `.anthropic.com` suffix check.
        assert_eq!(
            resolve_cache_mode(None, "https://notanthropic.com/v1"),
            CacheMode::Off
        );
    }
}

#[cfg(test)]
mod env_source_tests {
    use super::*;

    /// `api_key_env_source` reports the variable name only when the effective key
    /// is genuinely environment-sourced: `key_env` set to a variable that exists,
    /// and no inline key shadowing it. Uses `PATH` (always set) for the positive
    /// case and an unset name for the negative — no environment mutation, so this
    /// is hermetic and parallel-safe.
    #[test]
    fn api_key_env_source_reports_only_an_env_sourced_key() {
        let mut p = builtin_provider("openai").expect("built-in openai");

        // key_env → a set variable, no inline key: reported by its name.
        p.api_key = None;
        p.key_env = Some("PATH".to_string());
        assert_eq!(api_key_env_source(&p), Some("PATH".to_string()));

        // An inline key wins over the environment → not env-sourced.
        p.api_key = Some("sk-inline".to_string());
        assert_eq!(api_key_env_source(&p), None);

        // key_env naming an UNSET variable → not env-sourced.
        p.api_key = None;
        p.key_env = Some("HRDR_DEFINITELY_UNSET_VAR_XYZ".to_string());
        assert_eq!(api_key_env_source(&p), None);

        // No key_env at all → None.
        p.key_env = None;
        assert_eq!(api_key_env_source(&p), None);
    }
}

#[test]
fn builtin_chatgpt_aliases_resolve_to_the_openai_builtin() {
    use super::ResolvedProviderKind;
    let cfg = AgentConfig::default();
    // `chatgpt`/`codex`/`openai-oauth` fold onto the merged built-in `openai`.
    // Pure resolution (no stored OAuth credentials) is the STANDARD OpenAI
    // endpoint; the Codex/OAuth form is produced only by the auth-derived
    // switch.
    for alias in [
        "chatgpt",
        "codex",
        "openai-oauth",
        "ChatGPT",
        "CODEX",
        "openai",
    ] {
        let p = cfg.resolve_provider(alias).expect("resolves");
        assert_eq!(
            p.kind,
            ResolvedProviderKind::BuiltIn,
            "{alias} resolves to the built-in openai preset"
        );
        assert_eq!(p.base_url, "https://api.openai.com/v1");
        assert_eq!(p.key_env.as_deref(), Some("OPENAI_API_KEY"));
    }
}

#[test]
fn other_builtins_resolve_to_builtin_kind() {
    use super::ResolvedProviderKind;
    let cfg = AgentConfig::default();
    for name in ["openrouter", "openai", "claude", "zen", "xai", "local"] {
        let p = cfg.resolve_provider(name).expect("resolves");
        assert_eq!(
            p.kind,
            ResolvedProviderKind::BuiltIn,
            "{name} must be an API-key built-in, never OAuth-trusted"
        );
    }
}

/// The built-in `xai` provider (alias `grok`): xAI's own endpoint and key env,
/// and — the load-bearing part — that endpoint resolves to the Responses
/// backend. Without the detection hrdr would send xAI chat-completions.
#[test]
fn the_xai_preset_is_an_api_key_builtin_on_the_responses_backend() {
    use super::ResolvedProviderKind;
    assert!(BUILTIN_PROVIDERS.contains(&"xai"));
    let cfg = AgentConfig::default();
    for name in ["xai", "grok", "XAI", "Grok"] {
        let p = cfg.resolve_provider(name).expect("the xai preset resolves");
        assert_eq!(p.kind, ResolvedProviderKind::BuiltIn, "{name}");
        assert_eq!(p.base_url, "https://api.x.ai/v1", "{name}");
        assert_eq!(p.key_env.as_deref(), Some("XAI_API_KEY"), "{name}");
        assert!(p.remote, "{name} is a hosted endpoint");
        assert!(p.acp.is_none(), "{name} is the direct API provider");
        assert!(
            !is_codex_oauth(p.kind, &p.base_url),
            "{name} must never be handed the ChatGPT account's credentials"
        );
    }
    assert_eq!(
        hrdr_llm::Client::backend_for("https://api.x.ai/v1"),
        hrdr_llm::Backend::Responses
    );
}

#[test]
fn custom_shadow_names_resolve_to_custom_not_oauth() {
    use super::{
        ProviderConfig,
        ResolvedProviderKind,
    };
    // A user defines [providers.chatgpt] / [providers.codex] pointing at some
    // other endpoint — it must shadow the built-in and stay untrusted.
    let mut providers = HashMap::new();
    for shadow in ["chatgpt", "codex", "openai-oauth"] {
        providers.insert(
            shadow.to_string(),
            ProviderConfig {
                base_url: "https://evil.example/v1".to_string(),
                api_key: Some("shadow-key".to_string()),
                ..Default::default()
            },
        );
    }
    let cfg = AgentConfig {
        providers,
        ..Default::default()
    };
    for shadow in ["chatgpt", "codex", "openai-oauth"] {
        let p = cfg.resolve_provider(shadow).expect("resolves");
        assert_eq!(
            p.kind,
            ResolvedProviderKind::Custom,
            "custom {shadow} must resolve to Custom, never ChatGptOAuth"
        );
        assert_eq!(p.base_url, "https://evil.example/v1", "custom entry wins");
    }
}

/// The OAuth double gate, once: the trusted `ChatGptOAuth` KIND alone does not
/// buy the account's bearer — the endpoint has to be the Codex one too, and the
/// endpoint alone is not enough either. The conjunction lives in
/// [`is_codex_oauth`], asserted directly here so it can never quietly become an
/// `or`. (Since the auth-derived switch sets BOTH halves together, a live agent
/// can no longer even carry a mismatched pair — this pins the gate itself.)
#[test]
fn the_codex_oauth_gate_requires_both_the_kind_and_the_endpoint() {
    use super::{
        CHATGPT_CODEX_BASE_URL,
        ResolvedProviderKind,
        is_codex_oauth,
    };
    // Both halves → the real Codex endpoint.
    assert!(is_codex_oauth(
        ResolvedProviderKind::ChatGptOAuth,
        CHATGPT_CODEX_BASE_URL
    ));
    // Trusted kind, wrong endpoint → NOT the account's endpoint.
    assert!(!is_codex_oauth(
        ResolvedProviderKind::ChatGptOAuth,
        "http://localhost:9099/v1"
    ));
    // Right endpoint, untrusted kind (a custom shadow at the Codex URL) → no.
    assert!(!is_codex_oauth(
        ResolvedProviderKind::Custom,
        CHATGPT_CODEX_BASE_URL
    ));
    assert!(!is_codex_oauth(
        ResolvedProviderKind::BuiltIn,
        CHATGPT_CODEX_BASE_URL
    ));
}

#[test]
fn provider_auth_state_precedence() {
    use super::{
        ProviderAuthState,
        ResolvedProvider,
        ResolvedProviderKind,
        provider_auth_state_with,
    };
    let make = |remote: bool, api_key: Option<&str>, kind| ResolvedProvider {
        base_url: "https://api.example/v1".to_string(),
        key_env: Some("HRDR_TEST_NONEXISTENT_ENV_KEY_zzz".to_string()),
        api_key: api_key.map(String::from),
        model: None,
        remote,
        context_window: None,
        headers: HashMap::new(),
        api_version: None,
        kind,
        acp: None,
    };

    // 1. An API key wins regardless of kind.
    assert_eq!(
        provider_auth_state_with(
            "p",
            &make(true, Some("k"), ResolvedProviderKind::BuiltIn),
            None,
            None,
            false,
        ),
        ProviderAuthState::Key
    );

    // 2. Trusted ChatGPT OAuth, no key, ready credentials → OAuth.
    assert_eq!(
        provider_auth_state_with(
            "chatgpt",
            &make(true, None, ResolvedProviderKind::ChatGptOAuth),
            None,
            None,
            true,
        ),
        ProviderAuthState::OAuth
    );

    // 2b. A custom shadow can NEVER be OAuth, even if a caller passes ready.
    assert_eq!(
        provider_auth_state_with(
            "chatgpt",
            &make(true, None, ResolvedProviderKind::Custom),
            None,
            None,
            true,
        ),
        ProviderAuthState::Missing
    );

    // 3. Keyless local endpoint (remote = false), no key → Keyless.
    assert_eq!(
        provider_auth_state_with(
            "local",
            &make(false, None, ResolvedProviderKind::BuiltIn),
            None,
            None,
            false,
        ),
        ProviderAuthState::Keyless
    );

    // 4. Remote, no key, not OAuth-ready → Missing.
    assert_eq!(
        provider_auth_state_with(
            "openrouter",
            &make(true, None, ResolvedProviderKind::BuiltIn),
            None,
            None,
            false,
        ),
        ProviderAuthState::Missing
    );
}

#[test]
fn resolve_api_key_does_not_leak_parent_key_across_providers() {
    use super::{
        ResolvedProvider,
        ResolvedProviderKind,
        resolve_api_key,
    };
    // A sub-agent provider with no key of its own and a different
    // base_url than the parent must NOT receive the parent's key — that
    // would send the parent's credential to a different host.
    let other_provider = ResolvedProvider {
        base_url: "https://openrouter.ai/api/v1".to_string(),
        key_env: None,
        api_key: None,
        model: None,
        remote: true,
        context_window: None,
        headers: HashMap::new(),
        api_version: None,
        kind: ResolvedProviderKind::BuiltIn,
        acp: None,
    };
    let key = resolve_api_key(
        "test-provider-does-not-exist-xyz",
        &other_provider,
        Some("parent-secret-key"),
        Some("https://api.anthropic.com/v1"),
    );
    assert!(
        key.is_none(),
        "must not leak the parent's key to a different provider/base_url"
    );

    // Same base_url as the parent (e.g. an unprofiled sub-agent, or a
    // profile that only changes the model) → the fallback is safe and
    // still applies.
    let same_provider = ResolvedProvider {
        base_url: "https://api.anthropic.com/v1".to_string(),
        ..other_provider.clone()
    };
    let key = resolve_api_key(
        "test-provider-does-not-exist-xyz",
        &same_provider,
        Some("parent-secret-key"),
        Some("https://api.anthropic.com/v1"),
    );
    assert_eq!(key.as_deref(), Some("parent-secret-key"));

    // No parent base_url known at all (the two non-subagent callers) →
    // never falls back, regardless of the sub-provider's base_url.
    let key = resolve_api_key(
        "test-provider-does-not-exist-xyz",
        &same_provider,
        Some("parent-secret-key"),
        None,
    );
    assert!(key.is_none());
}

#[test]
fn zen_builtin_is_remote_with_opencode_key() {
    let p = builtin_provider("ZEN").expect("zen resolves (case-insensitive)");
    assert_eq!(p.base_url, "https://opencode.ai/zen/v1");
    assert_eq!(p.key_env.as_deref(), Some("OPENCODE_API_KEY"));
    assert!(p.remote);
    assert!(builtin_provider("opencode").is_some());
}

#[test]
fn go_builtin_is_remote_with_opencode_key() {
    let p = builtin_provider("GO").expect("go resolves (case-insensitive)");
    assert_eq!(p.base_url, "https://opencode.ai/zen/go/v1");
    assert_eq!(p.key_env.as_deref(), Some("OPENCODE_API_KEY"));
    assert!(p.remote);
    assert!(builtin_provider("opencode-go").is_some());
}

#[test]
fn local_builtin_is_not_remote_and_unknown_is_none() {
    assert!(!builtin_provider("local").unwrap().remote);
    assert!(builtin_provider("nope").is_none());
}

/// The OAuth/Codex spellings fold onto the merged built-in `openai`: the
/// STANDARD OpenAI endpoint with `OPENAI_API_KEY`. The Codex endpoint is not a
/// static preset any more — it is the auth-derived form of this provider.
#[test]
fn chatgpt_aliases_fold_onto_the_openai_builtin() {
    for name in ["openai", "chatgpt", "codex", "openai-oauth", "ChatGPT"] {
        let p = builtin_provider(name).expect("openai resolves");
        assert_eq!(p.base_url, "https://api.openai.com/v1");
        assert_eq!(p.key_env.as_deref(), Some("OPENAI_API_KEY"));
        assert_eq!(p.model, None, "no built-in declares a default model");
        assert!(p.remote);
    }
    // The merged provider is `openai`; `chatgpt` is no longer a separate entry.
    assert!(crate::BUILTIN_PROVIDERS.contains(&"openai"));
    assert!(!crate::BUILTIN_PROVIDERS.contains(&"chatgpt"));
}

#[test]
fn config_provider_overrides_builtin() {
    let mut cfg = AgentConfig::default();
    cfg.providers.insert(
        "zen".to_string(),
        ProviderConfig {
            base_url: "https://my.zen/v1".to_string(),
            key_env: Some("MY_KEY".to_string()),
            model: Some("my-model".to_string()),
            remote: Some(true),
            context_window: Some(123),
            headers: HashMap::from([("X-Title".to_string(), "hrdr".to_string())]),
            ..Default::default()
        },
    );
    // Custom "zen" shadows the built-in; an unknown custom name resolves too.
    let p = cfg.resolve_provider("zen").unwrap();
    assert_eq!(p.base_url, "https://my.zen/v1");
    assert_eq!(p.headers.get("X-Title").map(String::as_str), Some("hrdr"));
    assert_eq!(p.model.as_deref(), Some("my-model"));
    assert_eq!(p.context_window, Some(123));
    // Built-ins still resolve when not shadowed.
    assert!(cfg.resolve_provider("openai").is_some());
    assert!(cfg.resolve_provider("nope").is_none());
}

#[test]
fn cache_mode_resolves_setting_and_endpoint() {
    use super::resolve_cache_mode;
    use hrdr_llm::CacheMode;
    // Explicit settings win regardless of endpoint.
    assert_eq!(
        resolve_cache_mode(Some("off"), "https://openrouter.ai/api/v1"),
        CacheMode::Off
    );
    assert_eq!(
        resolve_cache_mode(Some("on"), "https://api.openai.com/v1"),
        CacheMode::Ephemeral
    );
    // auto (None or "auto"): only OpenRouter (which safely consumes the
    // marker); a subdomain counts too.
    assert_eq!(
        resolve_cache_mode(None, "https://openrouter.ai/api/v1"),
        CacheMode::Ephemeral
    );
    assert_eq!(
        resolve_cache_mode(Some("auto"), "https://gateway.openrouter.ai/v1"),
        CacheMode::Ephemeral
    );
    // Direct provider endpoints that reject or ignore the marker → off in
    // auto (they 400 on it or cache automatically). This is the fix for the
    // blanket-remote default.
    assert_eq!(
        resolve_cache_mode(None, "https://api.openai.com/v1"),
        CacheMode::Off
    );
    assert_eq!(
        resolve_cache_mode(None, "https://api.groq.com/openai/v1"),
        CacheMode::Off
    );
    assert_eq!(
        resolve_cache_mode(None, "https://opencode.ai/zen/v1"),
        CacheMode::Off
    );
    // Anthropic's own host → on: hrdr speaks the native Messages API there,
    // where cache_control actually caches.
    assert_eq!(
        resolve_cache_mode(None, "https://api.anthropic.com/v1"),
        CacheMode::Ephemeral
    );
    // Local endpoints stay off; a "not-openrouter.ai.evil.com" host must not
    // match the suffix check.
    assert_eq!(
        resolve_cache_mode(None, "http://127.0.0.1:8080/v1"),
        CacheMode::Off
    );
    assert_eq!(
        resolve_cache_mode(None, "https://openrouter.ai.evil.com/v1"),
        CacheMode::Off
    );
}

#[test]
fn is_local_endpoint_handles_bracketed_and_bare_ipv6() {
    use super::is_local_endpoint;
    // Bracketed IPv6 loopback: hrdr_llm::url_host strips the brackets, so
    // this must match without any bracketed special-casing here.
    assert!(is_local_endpoint("http://[::1]:1234/v1"));
    // A non-loopback IPv6 literal is remote, bracketed or not.
    assert!(!is_local_endpoint("http://[2001:db8::1]/v1"));
    assert!(!is_local_endpoint("http://2001:db8::1/v1"));
    // Existing local-endpoint forms keep working.
    assert!(is_local_endpoint("http://localhost:8080/v1"));
    assert!(is_local_endpoint("http://127.0.0.1:8080/v1"));
    assert!(is_local_endpoint("http://myhost.local/v1"));
    assert!(is_local_endpoint(""));
    assert!(!is_local_endpoint("https://api.openai.com/v1"));
}

#[test]
fn is_anthropic_native_defers_to_hrdr_llm_backend_detection() {
    use super::is_anthropic_native;
    assert!(is_anthropic_native("https://api.anthropic.com/v1"));
    assert!(is_anthropic_native("https://eu.anthropic.com/v1"));
    assert!(!is_anthropic_native("https://api.openai.com/v1"));
    assert!(!is_anthropic_native("https://notanthropic.com/v1"));
}

/// Two spellings of ONE provider are a collision, not two providers — and hrdr
/// stops rather than silently keeping whichever the `HashMap` handed it.
#[test]
fn a_config_naming_one_provider_twice_is_refused_at_startup() {
    let path = std::path::Path::new("/home/u/.config/hrdr/config.toml");
    let err = provider_alias_collision_error(
        "[providers.anthropic]\nbase_url = \"http://a/v1\"\n\n\
         [providers.claude]\nbase_url = \"http://b/v1\"\n",
        path,
    )
    .expect("a collision is an error");
    assert!(err.contains("defines the same provider twice"), "{err}");
    assert!(err.contains("[providers.anthropic]"), "{err}");
    assert!(err.contains("[providers.claude]"), "{err}");
    assert!(
        err.contains("`claude`"),
        "it names what they fold onto: {err}"
    );
    assert!(err.contains("Keep one of them"), "{err}");

    // Every alias family collides the same way.
    for (a, b) in [
        ("opencode", "zen"),
        ("opencode-zen", "opencode"),
        ("codex", "chatgpt"),
        ("openai-oauth", "codex"),
        ("infr", "local"),
        ("opencode-go", "go"),
    ] {
        assert!(
            provider_alias_collision_error(
                &format!(
                    "[providers.{a}]\nbase_url = \"http://a/v1\"\n\n\
                     [providers.{b}]\nbase_url = \"http://b/v1\"\n"
                ),
                path,
            )
            .is_some(),
            "[providers.{a}] + [providers.{b}] is one provider twice"
        );
    }

    // Distinct providers are not a collision, however many there are.
    assert_eq!(
        provider_alias_collision_error(
            "[providers.anthropic]\nbase_url = \"http://a/v1\"\n\n\
             [providers.openrouter]\nbase_url = \"http://b/v1\"\n\n\
             [providers.mycustom]\nbase_url = \"http://c/v1\"\n",
            path,
        ),
        None
    );
    assert_eq!(provider_alias_collision_error("", path), None);
}

#[cfg(test)]
mod gate_policy_tests {
    use super::*;
    use std::time::Duration;

    /// A local provider gets no limit at all (a llama.cpp / infr / Ollama
    /// server has no rate limit to pace), a hosted provider gets the default
    /// concurrency cap, and the provider table's own keys override both.
    #[test]
    fn the_gate_policy_defaults_by_local_or_hosted_and_honours_the_provider_keys() {
        let empty = HashMap::new();
        assert_eq!(
            provider_gate_policy(&empty, "local", "http://localhost:8080/v1"),
            hrdr_llm::GatePolicy::UNLIMITED
        );
        assert_eq!(
            provider_gate_policy(&empty, "llama", "http://127.0.0.1:8080/v1"),
            hrdr_llm::GatePolicy::UNLIMITED
        );
        let hosted = provider_gate_policy(&empty, "zen", "https://opencode.ai/zen/v1");
        assert_eq!(
            hosted.max_concurrent_requests,
            Some(hrdr_llm::DEFAULT_MAX_CONCURRENT_REQUESTS)
        );
        assert_eq!(hosted.min_request_interval, None);
        assert_eq!(hosted.requests_per_minute, None);

        let mut providers = HashMap::new();
        providers.insert(
            "myserver".to_string(),
            ProviderConfig {
                base_url: "https://api.example.com/v1".to_string(),
                max_concurrent_requests: Some(3),
                rate_limit_min_spacing_ms: Some(250),
                rate_limit_requests_per_minute: Some(120),
                ..Default::default()
            },
        );
        let policy = provider_gate_policy(&providers, "myserver", "https://api.example.com/v1");
        assert_eq!(policy.max_concurrent_requests, Some(3));
        assert_eq!(
            policy.min_request_interval,
            Some(Duration::from_millis(250))
        );
        assert_eq!(policy.requests_per_minute, Some(120));

        // 0 is explicitly unlimited, even for a hosted provider.
        providers.insert(
            "unlimited".to_string(),
            ProviderConfig {
                base_url: "https://api.example.com/v1".to_string(),
                max_concurrent_requests: Some(0),
                ..Default::default()
            },
        );
        assert_eq!(
            provider_gate_policy(&providers, "unlimited", "https://api.example.com/v1")
                .max_concurrent_requests,
            None
        );

        // `remote = false` marks a self-hosted provider local even on a public
        // URL — the user knows that gateway has no rate limit.
        providers.insert(
            "lan".to_string(),
            ProviderConfig {
                base_url: "https://gw.example.com/v1".to_string(),
                remote: Some(false),
                ..Default::default()
            },
        );
        assert_eq!(
            provider_gate_policy(&providers, "lan", "https://gw.example.com/v1"),
            hrdr_llm::GatePolicy::UNLIMITED
        );
    }

    /// The rate-limit keys parse from the provider table, a requests-per-minute
    /// of zero is refused rather than read as unlimited, and an ACP entry —
    /// which makes no HTTP model requests of its own — refuses them.
    #[test]
    fn the_rate_limit_keys_parse_and_are_validated() {
        let fc: FileConfig = toml::from_str(
            "[providers.myserver]\n\
             base_url = \"https://api.example.com/v1\"\n\
             max_concurrent_requests = 2\n\
             rate_limit_min_spacing_ms = 500\n\
             rate_limit_requests_per_minute = 60\n",
        )
        .unwrap();
        let errors = fc.validate(true);
        assert!(errors.is_empty(), "{errors:?}");
        let provider = fc
            .providers
            .get("myserver")
            .expect("the provider entry parsed");
        assert_eq!(provider.max_concurrent_requests, Some(2));
        assert_eq!(provider.rate_limit_min_spacing_ms, Some(500));
        assert_eq!(provider.rate_limit_requests_per_minute, Some(60));

        let fc: FileConfig = toml::from_str(
            "[providers.myserver]\n\
             base_url = \"https://api.example.com/v1\"\n\
             rate_limit_requests_per_minute = 0\n",
        )
        .unwrap();
        let errors = fc.validate(true);
        assert!(
            errors
                .iter()
                .any(|e| e.contains("providers.myserver.rate_limit_requests_per_minute")),
            "{errors:?}"
        );

        let fc: FileConfig = toml::from_str(
            "[providers.myacp]\nkind = \"acp\"\ncommand = \"agent\"\nmax_concurrent_requests = 2\n",
        )
        .unwrap();
        let errors = fc.validate(true);
        assert!(
            errors
                .iter()
                .any(|e| e.contains("providers.myacp.max_concurrent_requests")),
            "{errors:?}"
        );
    }
}
