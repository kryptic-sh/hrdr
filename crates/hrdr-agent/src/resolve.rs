//! The ONE seam from a [`ModelRef`] to a usable endpoint.
//!
//! "Which provider, which model" (a [`ModelRef`]) is an *identity*. Talking to it
//! needs a base URL, a key, an API version, headers, a trust kind and a context
//! window — all of which are **derived** from that identity plus the config.
//! Today that derivation is spread across `repoint_to_provider`,
//! `apply_task_overrides`, the `/model` picker, `subagent_usage`, the session
//! restore path… each re-composing `resolve_provider` + `resolve_api_key` +
//! `context_window_for` by hand, and each free to compose them slightly wrong.
//!
//! [`resolve`] is that composition, once. It reimplements none of the rules — it
//! calls the same primitives those call sites call — so it is a *seam*, not a
//! second implementation. Its output, [`ResolvedModel`], is derived state: never
//! persisted, recomputed whenever the [`ModelRef`] or the config changes.

use std::collections::HashMap;

use anyhow::{
    Result,
    anyhow,
};

use crate::chatgpt_sign_in;
use crate::model_ref::{
    ModelRef,
    catalog_provider_key,
};
use crate::{
    AgentConfig,
    BUILTIN_PROVIDERS,
    ProviderConfig,
    ResolvedProviderKind,
    is_chatgpt_plan,
    resolve_api_key_or_public,
    resolve_provider_in,
};

/// The key-inheritance context a *child* agent resolves against: the caller's
/// (parent's) own key and the endpoint that key belongs to.
///
/// Both halves are needed, never just the key: [`crate::resolve_api_key`] hands the
/// parent's credential down ONLY when the child resolves to the same `base_url`.
/// A sub-agent profile may name a different provider than its parent, and passing
/// the key without the endpoint it was minted for is exactly the cross-provider
/// key leak that guard exists to stop.
#[derive(Debug, Clone, Copy)]
pub struct AuthContext<'a> {
    /// The parent's resolved API key, if it has one.
    pub api_key: Option<&'a str>,
    /// The endpoint the parent is authenticated against.
    pub base_url: &'a str,
}

/// A [`ModelRef`] resolved against the config: everything needed to actually talk
/// to the model.
///
/// DERIVED state — never persisted. The `ModelRef` is the identity that goes on
/// disk; this is recomputed from it (and the current config) on every change. Two
/// consequences worth stating, because both are load-bearing:
///
/// * the trust [`kind`](Self::kind) comes from [`AgentConfig::resolve_provider`],
///   the sole trust gate — a `[providers.chatgpt]` entry shadows the built-in and
///   resolves `Custom`, so [`is_chatgpt_plan`](Self::is_chatgpt_plan) is `false`
///   for it however it is spelled;
/// * the [`context_window`](Self::context_window) is the window derived from
///   `(endpoint, model)` — NOT the final precedence answer. See that accessor. It
///   is derived on every read, not at resolve time, so a catalog that lands after
///   the identity was resolved is seen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedModel {
    reference: ModelRef,
    base_url: String,
    api_key: Option<String>,
    api_version: Option<String>,
    headers: Vec<(String, String)>,
    kind: ResolvedProviderKind,
    acp: Option<crate::acp::AcpServerSpec>,
}

impl ResolvedModel {
    /// The identity this was resolved from.
    pub fn reference(&self) -> &ModelRef {
        &self.reference
    }

    /// The endpoint to send requests to.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// The API key, if one is available (a keyless local endpoint, or a
    /// ChatGPT plan, whose token comes from the saved sign-in, resolves `None`).
    pub fn api_key(&self) -> Option<&str> {
        self.api_key.as_deref()
    }

    /// The Azure OpenAI API version, if this is an Azure endpoint.
    pub fn api_version(&self) -> Option<&str> {
        self.api_version.as_deref()
    }

    /// Extra HTTP headers to send with every request, sorted by name (a config
    /// `HashMap` has no order of its own; header order is not significant).
    pub fn headers(&self) -> &[(String, String)] {
        &self.headers
    }

    /// The trust identity — see [`ResolvedProviderKind`].
    pub fn kind(&self) -> ResolvedProviderKind {
        self.kind
    }

    /// ACP server launch specification when this model's provider is backed by
    /// an ACP subprocess.
    pub fn acp(&self) -> Option<&crate::acp::AcpServerSpec> {
        self.acp.as_ref()
    }

    /// Whether this model is served by an ACP subprocess rather than an HTTP API.
    pub fn is_acp(&self) -> bool {
        self.acp.is_some()
    }

    /// The context window DERIVED from `(endpoint, model)` — exactly what
    /// [`context_window_for`](crate::context_window_for) returns.
    ///
    /// Read from the cached catalogs on every call rather than stored at resolve
    /// time: a session that resolved its identity on a cold cache (the models.dev
    /// catalog is warmed in the background at startup) would otherwise keep a
    /// `None` window, or a stale one, for as long as it runs.
    ///
    /// This is **not** the final precedence answer. A user-configured window
    /// (`context_window` in `config.toml`, or `[providers.<name>].context_window`)
    /// still overrides it, and an endpoint-probed window (a local server's
    /// `max_model_len`/`n_ctx`) may too. That precedence lives in the callers
    /// today — `Agent::ensure_context_window` only derives when
    /// `context_window_probed` is false, and that flag is initialized from
    /// `config.context_window.is_some()` — and this slice deliberately does NOT
    /// move it here. A later slice wiring `resolve()` into those call sites must
    /// keep the configured value winning over this one.
    pub fn context_window(&self) -> Option<u32> {
        // The plan's endpoint is also the API key's, so only the login says
        // that the window is the account's own.
        if self.is_chatgpt_plan() {
            return crate::chatgpt_plan::cached_model(self.reference.model())
                .and_then(|model| model.context_window)
                .or(Some(crate::CHATGPT_DEFAULT_CONTEXT_WINDOW));
        }
        derived_context_window(
            Some(self.reference.provider().as_str()),
            &self.base_url,
            self.reference.model(),
        )
    }

    /// Whether this is the ChatGPT plan login: the gate of
    /// [`is_chatgpt_plan`](crate::is_chatgpt_plan), which its token needs.
    pub fn is_chatgpt_plan(&self) -> bool {
        is_chatgpt_plan(self.kind, &self.base_url)
    }

    /// Adopt the config's **cached derived** endpoint (`AgentConfig`'s `base_url` /
    /// `api_key` / `api_version` / `headers`) for its identity, rather than
    /// re-deriving it.
    ///
    /// Those fields are what an earlier [`resolve`] produced for this identity — at
    /// the CLI edge, in a `task` override, in the live endpoint a sub-agent inherits
    /// — and the config they were resolved against is not always the one in hand (a
    /// sub-agent may not carry the `[providers.*]` table that named its endpoint).
    /// So construction adopts and never re-resolves. The trust [`kind`](Self::kind)
    /// is still resolved from the config (the sole trust gate), and the window is
    /// still derived from the `(endpoint, model)` in force.
    pub fn from_config(cfg: &AgentConfig) -> Self {
        let name = cfg.model.provider().as_str();
        let resolved_provider = cfg.resolve_provider(name);
        let kind = resolved_provider
            .as_ref()
            .map_or(ResolvedProviderKind::BuiltIn, |p| p.kind);
        let acp = resolved_provider.and_then(|p| p.acp);
        Self {
            reference: cfg.model.clone(),
            base_url: cfg.base_url.clone(),
            api_key: cfg.api_key.clone(),
            api_version: cfg.api_version.clone(),
            headers: cfg.headers.clone(),
            kind,
            acp,
        }
    }
}

/// Resolve a [`ModelRef`] against the config into everything needed to talk to it.
///
/// Composed from the existing primitives, in the order the scattered call sites
/// compose them today:
///
/// 1. [`AgentConfig::resolve_provider`] — the sole trust gate; a
///    `[providers.<name>]` entry shadows a built-in of the same name and resolves
///    `Custom`.
/// 2. [`crate::resolve_api_key`] — inline key → `key_env` → the `/login` store → the
///    parent's key, and that last one ONLY when the base URLs match.
/// 3. base URL / API version / headers / kind, straight off the resolved preset.
/// 4. the derived context window — [`context_window_for`](crate::context_window_for),
///    from models.dev; a ChatGPT plan's comes from the account's model list.
///
/// `parent` is the caller's key-inheritance context (see [`AuthContext`]);
/// `None` for a top-level agent that inherits from nobody.
///
/// Errors when the provider names neither a built-in nor a `[providers.<name>]`.
pub fn resolve(
    reference: &ModelRef,
    cfg: &AgentConfig,
    parent: Option<&AuthContext<'_>>,
) -> Result<ResolvedModel> {
    resolve_in(&cfg.providers, reference, parent)
}

/// [`resolve`] against just the `[providers.*]` table — the only part of the
/// config it reads.
///
/// A live [`Agent`](crate::Agent) keeps that table (and not a whole `AgentConfig`,
/// which would be a second, drifting copy of settings it has already unpacked) so
/// [`Agent::set_model_ref`](crate::Agent::set_model_ref) can re-resolve a new
/// identity against the user's providers.
pub fn resolve_in(
    providers: &HashMap<String, ProviderConfig>,
    reference: &ModelRef,
    parent: Option<&AuthContext<'_>>,
) -> Result<ResolvedModel> {
    let name = reference.provider().as_str();
    let p = resolve_provider_in(providers, name).ok_or_else(|| {
        anyhow!(
            "unknown provider '{name}' (built-ins: {}, or define [providers.{name}])",
            BUILTIN_PROVIDERS.join(", ")
        )
    })?;
    // `_or_public`, not `resolve_api_key`: this value goes on the wire, and a
    // provider with an anonymous tier (Zen's `public`) is usable without a
    // credential. The credential *question* — "is this user logged in?" — is
    // `provider_auth_state`'s, and it deliberately asks the stricter function.
    let api_key = resolve_api_key_or_public(
        name,
        &p,
        parent.and_then(|c| c.api_key),
        parent.map(|c| c.base_url),
    );
    Ok(ResolvedModel {
        reference: reference.clone(),
        base_url: p.base_url,
        api_key,
        api_version: p.api_version,
        headers: sorted_headers(&p.headers),
        kind: p.kind,
        acp: p.acp,
    })
}

/// The auth-derived switch for the merged built-in `openai` provider — the ONE
/// impure adjustment that [`resolve_in`] cannot make.
///
/// [`resolve_in`] is deliberately PURE: it never reads the stored sign-in, so it
/// cannot know whether the built-in `openai` is on an API key or on a ChatGPT
/// plan. This runs at the layers that DO know — [`Agent::new`](crate::Agent) and
/// [`Agent::set_model_ref`](crate::Agent::set_model_ref) — and turns a resolved
/// `openai` into [`ResolvedProviderKind::ChatGptPlan`] when, and only when:
///
/// * it is the built-in `openai` ([`ResolvedProviderKind::BuiltIn`]) — a custom
///   `[providers.openai]` shadow (kind `Custom`) is left untouched;
/// * it resolved NO API key (an inline / `key_env` / stored key beats the
///   sign-in); and
/// * a ChatGPT plan account ([`crate::chatgpt_sign_in`]) is signed in.
///
/// Every other resolved model passes through unchanged.
pub fn oauth_derived(resolved: ResolvedModel) -> ResolvedModel {
    if takes_chatgpt_login(&resolved) && crate::chatgpt_plan_signed_in() {
        return plan_derived_with(resolved, true);
    }
    resolved
}

/// Whether `resolved` is what a ChatGPT login applies to: the built-in `openai`
/// with no API key.
fn takes_chatgpt_login(resolved: &ResolvedModel) -> bool {
    resolved.kind == ResolvedProviderKind::BuiltIn
        && resolved.reference.provider().as_str() == "openai"
        && resolved.api_key.is_none()
}

/// Pure core of [`oauth_derived`].
pub(crate) fn plan_derived_with(resolved: ResolvedModel, signed_in: bool) -> ResolvedModel {
    if !(signed_in && takes_chatgpt_login(&resolved)) {
        return resolved;
    }
    ResolvedModel {
        base_url: chatgpt_sign_in::RESOURCE.to_string(),
        kind: ResolvedProviderKind::ChatGptPlan,
        ..resolved
    }
}

/// A config `HashMap` of headers as a stable, ordered list. Header order carries
/// no meaning on the wire; sorting only makes the resolved value deterministic.
fn sorted_headers(headers: &HashMap<String, String>) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = headers
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    out.sort();
    out
}

/// The single implementation of the per-model context window, shared by
/// [`resolve`] and [`context_window_for`](crate::context_window_for) (which
/// delegates here — one implementation, two entry points).
///
/// The window comes from the models.dev catalog, through
/// [`catalog_provider_key`], since the catalog is keyed by ITS names (`opencode`,
/// `anthropic`), not hrdr's (`zen`, `claude`). A ChatGPT plan's is not derived
/// here: [`ResolvedModel::context_window`] reads the account's model list.
pub(crate) fn derived_context_window(
    provider: Option<&str>,
    base_url: &str,
    model: &str,
) -> Option<u32> {
    hrdr_llm::catalog::context_window_cached(catalog_provider_key(provider).as_deref(), model)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{
        cfg,
        cfg_with,
        provider_config,
    };
    use crate::model_ref::r;
    use crate::{
        builtin_provider,
        context_window_for,
        resolve_api_key,
    };

    /// PARITY: every built-in resolves to exactly what `builtin_provider` says —
    /// endpoint, trust kind, API version, headers. `resolve()` adds no opinion of
    /// its own.
    #[test]
    fn builtins_resolve_exactly_as_builtin_provider_does() {
        for name in BUILTIN_PROVIDERS {
            let want = builtin_provider(name).expect("a built-in resolves");
            let got = resolve(&r(&format!("{name}://some-model")), &cfg(), None).unwrap();
            assert_eq!(got.base_url(), want.base_url, "{name}: base_url");
            assert_eq!(got.kind(), want.kind, "{name}: kind");
            assert_eq!(got.api_version(), want.api_version.as_deref(), "{name}");
            assert_eq!(got.headers(), sorted_headers(&want.headers), "{name}");
            assert_eq!(got.reference().model(), "some-model", "{name}");
        }
        // The endpoints themselves, spelled out — a preset URL changing under us is
        // a behavior change, and this slice permits none.
        let url = |n: &str| {
            resolve(&r(&format!("{n}://m")), &cfg(), None)
                .unwrap()
                .base_url
        };
        assert_eq!(url("zen"), "https://opencode.ai/zen/v1");
        assert_eq!(url("go"), "https://opencode.ai/zen/go/v1");
        assert_eq!(url("openai"), "https://api.openai.com/v1");
        assert_eq!(url("openrouter"), "https://openrouter.ai/api/v1");
        assert_eq!(url("claude"), "https://api.anthropic.com/v1");
        assert_eq!(url("deepseek"), "https://api.deepseek.com");
        assert_eq!(url("xai"), "https://api.x.ai/v1");
        // `chatgpt`/`codex` fold onto the merged `openai` provider, which
        // resolves to the STANDARD OpenAI endpoint.
        assert_eq!(url("chatgpt"), "https://api.openai.com/v1");
        assert_eq!(url("codex"), "https://api.openai.com/v1");
        assert_eq!(url("local"), "http://localhost:8080/v1");
        // `resolve` is pure — it never reads the saved sign-in — so NO built-in
        // resolves to the plan on its own. The auth-derived switch
        // (`oauth_derived`) is what does that (exercised below).
        for name in BUILTIN_PROVIDERS {
            let m = resolve(&r(&format!("{name}://m")), &cfg(), None).unwrap();
            assert!(!m.is_chatgpt_plan(), "{name}");
        }
        // Aliases fold before resolution: `anthropic://` IS `claude://`.
        assert_eq!(
            resolve(&r("anthropic://m"), &cfg(), None).unwrap(),
            resolve(&r("claude://m"), &cfg(), None).unwrap()
        );
        // …and `codex://` IS `openai://`.
        assert_eq!(
            resolve(&r("codex://m"), &cfg(), None).unwrap(),
            resolve(&r("openai://m"), &cfg(), None).unwrap()
        );
        // …and `grok://` IS `xai://`.
        assert_eq!(
            resolve(&r("grok://m"), &cfg(), None).unwrap(),
            resolve(&r("xai://m"), &cfg(), None).unwrap()
        );
    }

    /// THE TRUST GATE: a `[providers.chatgpt]` entry shadows the built-in — the
    /// name buys nothing. It resolves `Custom`, so it can never be handed the
    /// account's token, however it is spelled.
    #[test]
    fn a_config_entry_named_chatgpt_shadows_the_builtin_and_is_never_oauth() {
        const URL: &str = "http://localhost:9099/v1";
        let cfg = cfg_with("chatgpt", provider_config(URL));
        let m = resolve(&r("chatgpt://gpt-5.5"), &cfg, None).unwrap();
        assert_eq!(m.kind(), ResolvedProviderKind::Custom, "user entry wins");
        assert_eq!(m.base_url(), URL);
        assert!(!m.is_chatgpt_plan(), "the double gate holds on the kind");
        // And it windows like any other endpoint: models.dev. Deterministic on a
        // slug no catalog knows.
        let fake = resolve(&r("chatgpt://totally-fake-model-xyz"), &cfg, None).unwrap();
        assert_eq!(fake.context_window(), None);
        assert_eq!(
            fake.context_window(),
            context_window_for(Some("chatgpt"), URL, "totally-fake-model-xyz"),
        );
        // The alias spellings fold onto `chatgpt`, so they hit the same shadow.
        assert!(
            !resolve(&r("codex://gpt-5.5"), &cfg, None)
                .unwrap()
                .is_chatgpt_plan()
        );
    }

    /// A `[providers.*]` entry spelled with an ALIAS is the same provider — and is
    /// found by the identity that folds onto it.
    ///
    /// Regression (the one this test exists for): `ProviderName` folded
    /// `anthropic` → `claude`, but the provider table was looked up by the raw key,
    /// so a `claude://…` identity never matched `[providers.anthropic]`. The
    /// built-in silently won — with the built-in's endpoint and the built-in's key —
    /// and the user's gateway `base_url`/`api_key` were discarded without a word.
    #[test]
    fn an_alias_spelled_provider_entry_is_the_provider_it_folds_onto() {
        const URL: &str = "http://localhost:9999/v1";
        for (spelling, canonical) in [
            ("anthropic", "claude"),
            ("opencode", "zen"),
            ("opencode-zen", "zen"),
            ("opencode-go", "go"),
            ("infr", "local"),
            ("openai-oauth", "openai"),
        ] {
            let mut p = provider_config(URL);
            p.api_key = Some("my-gateway-key".to_string());
            // Keyed exactly as the user wrote it: `resolve_provider_in` folds BOTH
            // sides, so the table need not have been rekeyed for the entry to be found.
            let cfg = cfg_with(spelling, p.clone());
            // …and every spelling of that provider reaches it — the one the user wrote,
            // and the one their `model = "…://…"` folded onto.
            for name in [spelling, canonical] {
                let m = resolve(&r(&format!("{name}://some-model")), &cfg, None).unwrap();
                assert_eq!(
                    m.base_url(),
                    URL,
                    "{name}: the user's endpoint, not the built-in's"
                );
                assert_eq!(
                    m.api_key(),
                    Some("my-gateway-key"),
                    "{name}: the user's key"
                );
                assert_eq!(
                    m.kind(),
                    ResolvedProviderKind::Custom,
                    "{name}: a user-defined entry is Custom"
                );
                assert!(!m.is_chatgpt_plan(), "{name}");
            }
        }
    }

    /// BUG 1c, pinned: `[providers.codex]` SHADOWS the `openai` built-in.
    ///
    /// The shadow the design leans on ("a user-defined entry is Custom — never
    /// OAuth-trusted, even when spelled `chatgpt`/`codex`/`openai-oauth`") held only
    /// for the literal spelling `chatgpt`. A `codex` entry folded to `chatgpt`, missed
    /// the raw-keyed map, and resolved the BUILT-IN preset — so the account's token
    /// was sent to an endpoint the user had configured as their own.
    #[test]
    fn a_config_entry_named_codex_shadows_the_builtin_and_is_never_oauth() {
        const URL: &str = "http://localhost:9099/v1";
        for spelling in ["codex", "openai-oauth", "chatgpt"] {
            let cfg = cfg_with(spelling, provider_config(URL));
            for name in ["codex", "openai-oauth", "chatgpt"] {
                let m = resolve(&r(&format!("{name}://gpt-5.5")), &cfg, None).unwrap();
                assert_eq!(
                    m.kind(),
                    ResolvedProviderKind::Custom,
                    "[providers.{spelling}] resolved via {name}"
                );
                assert_eq!(m.base_url(), URL, "the user's endpoint, not OpenAI's");
                assert!(
                    !m.is_chatgpt_plan(),
                    "[providers.{spelling}] must never earn the account's trust"
                );
                assert_eq!(m.api_key(), None, "and no key it was never given");
            }
        }
        // …while an UNSHADOWED `codex://` folds onto the built-in `openai`.
        // Pure `resolve` never reads the saved sign-in, so it lands on the
        // standard OpenAI endpoint (BuiltIn).
        let m = resolve(&r("codex://gpt-5.5"), &cfg(), None).unwrap();
        assert_eq!(m.kind(), ResolvedProviderKind::BuiltIn);
        assert_eq!(m.base_url(), "https://api.openai.com/v1");
        assert!(!m.is_chatgpt_plan());
    }

    /// KEY PRECEDENCE, in full: inline → `key_env` → (the `/login` store) → the
    /// parent's key, and the parent's ONLY across the same endpoint.
    #[test]
    fn key_precedence_matches_resolve_api_key() {
        const URL: &str = "http://localhost:9099/v1";
        // `PATH` is always set in a test process and is never our inline/parent key,
        // so `key_env` can be exercised without mutating the process environment.
        let path = std::env::var("PATH").expect("PATH is set for the test process");
        let parent = AuthContext {
            api_key: Some("parent-key"),
            base_url: URL,
        };

        // 1. inline beats key_env.
        let mut p = provider_config(URL);
        p.api_key = Some("inline-key".into());
        p.key_env = Some("PATH".into());
        let cfg = cfg_with("keytest", p);
        let m = resolve(&r("keytest://m"), &cfg, Some(&parent)).unwrap();
        assert_eq!(m.api_key(), Some("inline-key"));

        // 2. key_env beats the parent's key.
        let mut p = provider_config(URL);
        p.key_env = Some("PATH".into());
        let cfg = cfg_with("keytest", p);
        let m = resolve(&r("keytest://m"), &cfg, Some(&parent)).unwrap();
        assert_eq!(m.api_key(), Some(path.as_str()));
        assert_ne!(m.api_key(), Some("parent-key"));

        // 3. no inline, no key_env, no stored credential → the parent's key is
        //    inherited, because the base URLs match.
        let cfg = cfg_with("keytest", provider_config(URL));
        let m = resolve(&r("keytest://m"), &cfg, Some(&parent)).unwrap();
        assert_eq!(m.api_key(), Some("parent-key"));
        // Trailing-slash-insensitive, exactly as `resolve_api_key` compares.
        let slashed = AuthContext {
            api_key: Some("parent-key"),
            base_url: "http://localhost:9099/v1/",
        };
        assert_eq!(
            resolve(&r("keytest://m"), &cfg, Some(&slashed))
                .unwrap()
                .api_key(),
            Some("parent-key")
        );

        // 4. THE LEAK GUARD: a different endpoint never inherits the parent's key.
        let elsewhere = AuthContext {
            api_key: Some("parent-key"),
            base_url: "https://api.openai.com/v1",
        };
        let m = resolve(&r("keytest://m"), &cfg, Some(&elsewhere)).unwrap();
        assert_eq!(m.api_key(), None, "a key never crosses endpoints");
        // No parent at all → nothing to inherit.
        assert_eq!(
            resolve(&r("keytest://m"), &cfg, None).unwrap().api_key(),
            None
        );

        // PARITY: whatever the store/env say, `resolve()` says what `resolve_api_key`
        // says — it is the same call, not a second implementation.
        let p = cfg.resolve_provider("keytest").unwrap();
        assert_eq!(
            resolve(&r("keytest://m"), &cfg, Some(&parent))
                .unwrap()
                .api_key()
                .map(str::to_string),
            resolve_api_key("keytest", &p, Some("parent-key"), Some(URL)),
        );
    }

    /// The window goes through the models.dev CATALOG key (`zen` → `opencode`),
    /// never the raw app name.
    #[test]
    fn context_window_derives_from_the_endpoint_and_the_catalog_key() {
        // models.dev, keyed by the CATALOG name. Asserted against the
        // catalog directly, so it holds with or without a cached models.json.
        for (provider, catalog_key) in [
            ("zen", Some("opencode")),
            ("go", Some("opencode-go")),
            ("claude", Some("anthropic")),
            ("openai", Some("openai")),
            ("openrouter", Some("openrouter")),
            ("deepseek", Some("deepseek")),
            ("local", None),
        ] {
            assert_eq!(
                catalog_provider_key(Some(provider)).as_deref(),
                catalog_key,
                "{provider}: catalog key"
            );
            let m = resolve(&r(&format!("{provider}://kimi-k2")), &cfg(), None).unwrap();
            assert_eq!(
                m.context_window(),
                hrdr_llm::catalog::context_window_cached(catalog_key, "kimi-k2"),
                "{provider}: resolved through the catalog key, not the app name"
            );
            // …which is exactly what today's `context_window_for` returns.
            assert_eq!(
                m.context_window(),
                context_window_for(Some(provider), m.base_url(), "kimi-k2"),
                "{provider}: parity"
            );
        }
    }

    /// A name that is neither a built-in nor a `[providers.<name>]` is an error —
    /// the same message shape the call sites raise today.
    #[test]
    fn an_unknown_provider_is_an_error() {
        let err = resolve(&r("nosuchprovider://m"), &cfg(), None).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.starts_with("unknown provider 'nosuchprovider'"),
            "{msg}"
        );
        assert!(msg.contains("built-ins: zen, go, openai"), "{msg}");
        assert!(msg.contains("[providers.nosuchprovider]"), "{msg}");
        // …but a `[providers.*]` entry makes any name resolvable.
        let cfg = cfg_with("nosuchprovider", provider_config("http://x/v1"));
        assert!(resolve(&r("nosuchprovider://m"), &cfg, None).is_ok());
    }

    /// A custom entry's api_version and headers ride through untouched (Azure).
    #[test]
    fn custom_entries_carry_their_api_version_and_headers() {
        let mut p = provider_config("https://acme.openai.azure.com/openai/deployments/gpt5");
        p.api_version = Some("2024-08-01-preview".into());
        p.headers = HashMap::from([
            ("X-Title".to_string(), "hrdr".to_string()),
            ("HTTP-Referer".to_string(), "https://hrdr.dev".to_string()),
        ]);
        let cfg = cfg_with("azure", p);
        let m = resolve(&r("azure://gpt-5"), &cfg, None).unwrap();
        assert_eq!(m.api_version(), Some("2024-08-01-preview"));
        assert_eq!(
            m.headers(),
            [
                ("HTTP-Referer".to_string(), "https://hrdr.dev".to_string()),
                ("X-Title".to_string(), "hrdr".to_string()),
            ],
            "sorted by name, so the resolved value is deterministic"
        );
    }

    /// THE AUTH-DERIVED SWITCH: the built-in `openai` with no resolved key and a
    /// signed-in account is on the plan. Driven through the pure core
    /// (`plan_derived_with`) so it needs no HOME.
    #[test]
    fn a_sign_in_switches_keyless_openai_to_the_plan() {
        // A built-in `openai` that inherited a key (here from a same-endpoint
        // parent) never switches: a key beats the sign-in.
        let parent = AuthContext {
            api_key: Some("sk-parent"),
            base_url: "https://api.openai.com/v1",
        };
        let with_key = resolve(&r("openai://gpt-5.5"), &cfg(), Some(&parent)).unwrap();
        assert_eq!(with_key.kind(), ResolvedProviderKind::BuiltIn);
        assert_eq!(with_key.api_key(), Some("sk-parent"));
        let after = plan_derived_with(with_key.clone(), true);
        assert_eq!(after, with_key, "a resolved key blocks the switch");

        let keyless = resolve(&r("openai://gpt-5.5"), &cfg(), None).unwrap();
        assert_eq!(keyless.kind(), ResolvedProviderKind::BuiltIn);
        assert!(!keyless.is_chatgpt_plan());
        let switched = plan_derived_with(keyless.clone(), true);
        assert_eq!(switched.base_url(), "https://api.openai.com/v1");
        assert_eq!(switched.kind(), ResolvedProviderKind::ChatGptPlan);
        assert!(switched.is_chatgpt_plan(), "the double gate now passes");
        // The identity itself is untouched — same provider name and model.
        assert_eq!(switched.reference(), keyless.reference());

        // Not signed in → unchanged.
        assert_eq!(plan_derived_with(keyless.clone(), false), keyless);

        // The `codex://`/`chatgpt://` spellings fold onto `openai`, so they switch
        // the same way.
        for alias in ["codex", "chatgpt", "openai-oauth"] {
            let m = resolve(&r(&format!("{alias}://gpt-5.5")), &cfg(), None).unwrap();
            assert!(plan_derived_with(m, true).is_chatgpt_plan(), "{alias}");
        }
    }

    /// The switch never fires for a non-`openai` provider or a custom shadow, even
    /// if a caller hands the core a stray `true`.
    #[test]
    fn a_sign_in_never_switches_non_openai_or_a_custom_shadow() {
        // A different built-in.
        let claude = resolve(&r("claude://opus"), &cfg(), None).unwrap();
        assert_eq!(plan_derived_with(claude.clone(), true), claude);

        // A custom `[providers.openai]` shadow resolves `Custom` — never switched.
        let cfg = cfg_with("openai", provider_config("http://localhost:9099/v1"));
        let shadow = resolve(&r("openai://gpt-5.5"), &cfg, None).unwrap();
        assert_eq!(shadow.kind(), ResolvedProviderKind::Custom);
        assert_eq!(plan_derived_with(shadow.clone(), true), shadow);
    }
}
