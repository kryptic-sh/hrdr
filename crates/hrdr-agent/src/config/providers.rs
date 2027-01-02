use super::*;

/// The canonical Codex OAuth endpoint for built-in ChatGPT subscription login.
/// Single owner of the endpoint literal — the auth-derived `openai` endpoint
/// switch, refresh trust gating, catalog requests, and tests all reference this
/// constant.
pub const CHATGPT_CODEX_BASE_URL: &str = "https://chatgpt.com/backend-api/codex";

/// The default ChatGPT (Codex) model slug — the one the account-catalog fallback
/// offers when the endpoint is unreachable or the account is not entitled.
pub const CHATGPT_DEFAULT_MODEL: &str = "gpt-5.5";

/// The account catalog's context window for the default ChatGPT model
/// ([`CHATGPT_DEFAULT_MODEL`]). A last-resort floor only: per-model windows are
/// resolved live from the account catalog cache
/// (`chatgpt_models::cached_context_window`) — the endpoint 401s on `/v1/models`
/// and models.dev lists the differently-windowed *API* models, so neither can be
/// trusted here.
pub const CHATGPT_DEFAULT_CONTEXT_WINDOW: u32 = 272_000;

/// Canonical built-in provider names, in the order the `/login` wizard offers
/// them. Each resolves through [`builtin_provider`]; `local` needs no API key.
/// `openai` is one provider: an API key talks to `api.openai.com`, an OpenAI
/// OAuth credential talks to the Codex endpoint (see the auth-derived switch in
/// [`resolve::oauth_derived`](crate::oauth_derived)).
pub const BUILTIN_PROVIDERS: &[&str] = &[
    "zen",
    "go",
    "openai",
    "openrouter",
    "claude",
    "deepseek",
    "command-code",
    "xai",
    "local",
];

/// The spellings that fold onto the built-in `openai` provider's OAuth/Codex
/// login. Sole owner of the alias set: the `/login` route and the `/model`
/// selector's catalog merge ask [`is_chatgpt_provider_name`] rather than
/// re-encoding the list, so they cannot drift apart. Resolution folds these onto
/// `openai` via [`ProviderName`](crate::ProviderName); this set only names the
/// spellings the OAuth-specific surfaces still recognise.
pub const CHATGPT_PROVIDER_ALIASES: &[&str] = &["chatgpt", "codex", "openai-oauth"];

// ── Provider resolution ─────────────────────────────────────────────────────

impl AgentConfig {
    /// Resolve a provider name to a preset: a `[providers.<name>]` entry from
    /// config takes precedence over the built-ins (`zen`/`openai`/`local`) and
    /// built-in ACP presets (`agy`/`opencode-acp`/`gemini-acp`/`claude-acp`/
    /// `codex-acp`).
    pub fn resolve_provider(&self, name: &str) -> Option<ResolvedProvider> {
        resolve_provider_in(&self.providers, name)
    }

    /// Resolve `provider_name` to an [`crate::acp::AcpServerSpec`] when it is
    /// backed by an ACP provider (configured or built-in).
    pub fn resolve_acp_provider(&self, provider_name: &str) -> Option<crate::acp::AcpServerSpec> {
        self.resolve_provider(provider_name).and_then(|p| p.acp)
    }

    /// Return all configured `[providers.<name>]` ACP providers plus detected
    /// installed built-in ACP presets on `PATH` (user `[providers.<name>]`
    /// entries shadow any built-in preset of the same canonical name).
    ///
    /// When `HRDR_DISABLE_ACP_AUTODETECT` is set (as in the test suite), only
    /// explicitly configured `[providers.<name>]` ACP entries are returned.
    pub fn acp_server_specs(&self) -> Vec<crate::acp::AcpServerSpec> {
        let path = if std::env::var_os("HRDR_DISABLE_ACP_AUTODETECT").is_some() {
            None
        } else {
            std::env::var_os("PATH")
        };
        self.acp_server_specs_in_path(path.as_deref())
    }

    /// Pure core of [`Self::acp_server_specs`], searching `path` for installed
    /// built-in ACP presets.
    pub fn acp_server_specs_in_path(
        &self,
        path: Option<&std::ffi::OsStr>,
    ) -> Vec<crate::acp::AcpServerSpec> {
        let mut out = Vec::new();
        let mut shadowed: std::collections::HashSet<String> = std::collections::HashSet::new();
        // Preset overrides change a detected preset instead of shadowing it.
        let mut overrides: HashMap<String, &ProviderConfig> = HashMap::new();

        let mut names: Vec<&String> = self.providers.keys().collect();
        names.sort();
        for name in names {
            let canonical = ProviderName::new(name).as_str().to_string();
            let c = &self.providers[name];
            if c.is_preset_override(name) {
                overrides.entry(canonical).or_insert(c);
                continue;
            }
            if !shadowed.insert(canonical.clone()) {
                continue;
            }
            if c.protocol(name) == ProviderProtocol::Acp
                && let Some(cmd) = c.command.as_deref().filter(|s| !s.trim().is_empty())
            {
                out.push(c.custom_acp_spec(&canonical, cmd.to_string()));
            }
        }

        for spec in crate::acp::detect_installed_acp_presets_in_path(path) {
            let canonical = ProviderName::new(&spec.name).as_str().to_string();
            if shadowed.insert(canonical.clone()) {
                out.push(match overrides.get(&canonical) {
                    Some(c) => c.override_preset(spec),
                    None => spec,
                });
            }
        }
        out
    }
}

/// [`AgentConfig::resolve_provider`] against a bare provider table — the form
/// [`crate::resolve_in`] and a live [`crate::Agent`] need (neither holds a whole config).
///
/// BOTH sides of the lookup go through [`ProviderName`], the one owner of what a
/// provider name *is*. The map is keyed canonically ([`canonical_providers`] rekeys
/// it at config load) and the name being looked up is folded here, so a
/// `[providers.anthropic]` entry is found by a `claude://…` identity — and, the
/// other way, a `[providers.codex]` entry SHADOWS the built-in ChatGPT preset
/// instead of missing the map and handing the user's own endpoint the account's
/// OAuth bearer. Folding on only one side is exactly that bug.
pub fn resolve_provider_in(
    providers: &HashMap<String, ProviderConfig>,
    name: &str,
) -> Option<ResolvedProvider> {
    let canonical = ProviderName::new(name);
    if let Some((_, c)) = providers
        .iter()
        .find(|(k, _)| ProviderName::new(k) == canonical)
    {
        if c.is_preset_override(canonical.as_str()) {
            // Not a replacement: the preset as built in, with this entry's
            // `billing` and `auth_methods`.
            let mut resolved = builtin_provider(canonical.as_str())?;
            resolved.acp = resolved.acp.map(|spec| c.override_preset(spec));
            return Some(resolved);
        }
        if c.protocol(canonical.as_str()) == ProviderProtocol::Acp {
            let spec = c.custom_acp_spec(canonical.as_str(), c.command.clone().unwrap_or_default());
            return Some(ResolvedProvider {
                base_url: String::new(),
                key_env: None,
                api_key: None,
                model: c.model.clone(),
                remote: false,
                context_window: c.context_window,
                headers: HashMap::new(),
                api_version: None,
                kind: ResolvedProviderKind::Custom,
                acp: Some(spec),
            });
        }
        return Some(ResolvedProvider {
            base_url: c.base_url.clone(),
            key_env: c.key_env.clone(),
            api_key: c.api_key.clone(),
            model: c.model.clone(),
            remote: c.remote.unwrap_or(true),
            context_window: c.context_window,
            headers: c.headers.clone(),
            api_version: c.api_version.clone(),
            // A user-defined entry is Custom — never OAuth-trusted, even when
            // spelled `chatgpt`/`codex`/`openai-oauth`. This branch runs
            // BEFORE `builtin_provider`, so it shadows the built-in name.
            kind: ResolvedProviderKind::Custom,
            acp: None,
        });
    }
    builtin_provider(name)
}

/// The admission policy for `name` at `base_url`, read from the provider table
/// beside the provider's other settings and applied to its shared gate in
/// `hrdr-llm`.
///
/// A provider that names none of `max_concurrent_requests`,
/// `rate_limit_min_spacing_ms` or `rate_limit_requests_per_minute` gets a
/// concurrency cap when it is hosted and no limit at all when it is local
/// (`remote = false`, the built-in `local`, or a loopback endpoint): a local
/// llama.cpp / infr / Ollama server has no rate limit and must not be
/// throttled. `max_concurrent_requests = 0` is explicitly unlimited.
pub fn provider_gate_policy(
    providers: &HashMap<String, ProviderConfig>,
    name: &str,
    base_url: &str,
) -> hrdr_llm::GatePolicy {
    let canonical = ProviderName::new(name);
    let entry = providers
        .iter()
        .find(|(key, _)| ProviderName::new(key) == canonical)
        .map(|(_, config)| config);
    let local = entry.and_then(|config| config.remote) == Some(false)
        || canonical.as_str() == "local"
        || is_local_endpoint(base_url);
    let max_concurrent_requests = match entry.and_then(|config| config.max_concurrent_requests) {
        Some(0) => None,
        Some(cap) => Some(cap),
        None if local => None,
        None => Some(hrdr_llm::DEFAULT_MAX_CONCURRENT_REQUESTS),
    };
    hrdr_llm::GatePolicy {
        max_concurrent_requests,
        min_request_interval: entry
            .and_then(|config| config.rate_limit_min_spacing_ms)
            .map(std::time::Duration::from_millis),
        requests_per_minute: entry.and_then(|config| config.rate_limit_requests_per_minute),
    }
}

/// Rekey a raw `[providers.*]` map by the CANONICAL provider name, so the table
/// and every lookup into it live in the same namespace.
///
/// The TOML keys are whatever the user typed (`anthropic`, `Codex`, `opencode`);
/// every identity that reaches the table is a [`ProviderName`], which has already
/// folded those onto `claude` / `chatgpt` / `zen`. Rekeying here is the other half
/// of the fold in [`resolve_provider_in`] — with both, no consumer of the map (the
/// `/model` picker, `subagent_usage`, the auth gate) can disagree with `resolve()`
/// about which entry a name means.
///
/// Two spellings of ONE provider are a collision, and are refused at startup by
/// [`provider_alias_collision_error`]; this function is total, so it settles them
/// deterministically (first by original key order) rather than by `HashMap` luck.
pub fn canonical_providers(
    raw: HashMap<String, ProviderConfig>,
) -> HashMap<String, ProviderConfig> {
    let mut keys: Vec<String> = raw.keys().cloned().collect();
    keys.sort();
    let mut out: HashMap<String, ProviderConfig> = HashMap::new();
    for k in keys {
        let canonical = ProviderName::new(&k).as_str().to_string();
        let Some(c) = raw.get(&k) else { continue };
        out.entry(canonical).or_insert_with(|| c.clone());
    }
    out
}

/// The startup refusal for a config naming ONE provider twice — `[providers.anthropic]`
/// beside `[providers.claude]`, `[providers.codex]` beside `[providers.chatgpt]`, and
/// so on. `Some(message)` names both spellings and the one name they fold onto.
///
/// The aliases are not two providers; they are two ways to write one. Before the
/// fold, a table could carry both and hrdr would pick whichever the `HashMap`
/// handed it. Now they are the same key — so the config is asking for two different
/// endpoints under one identity, and the only honest answer is to stop and say so.
pub fn provider_alias_collision_error(text: &str, path: &std::path::Path) -> Option<String> {
    // `toml::Table`, not `toml::Value`: since toml 1.0 a `Value`'s `FromStr`
    // parses a single VALUE, so a whole document fails at the first table header
    // ("unexpected content, expected nothing"). That failure is silent here — the
    // `.ok()?` would turn it into "no collision found" and this refusal would stop
    // refusing anything.
    let root = text.parse::<toml::Table>().ok()?;
    let providers = root.get("providers")?.as_table()?;
    let mut seen: HashMap<String, String> = HashMap::new();
    let mut names: Vec<&String> = providers.keys().collect();
    names.sort();
    for name in names {
        let canonical = ProviderName::new(name).as_str().to_string();
        if let Some(first) = seen.get(&canonical) {
            return Some(format!(
                "hrdr: {} defines the same provider twice.\n  \
                 [providers.{first}] and [providers.{name}] are both `{canonical}` — \
                 they are two spellings of one provider, not two providers.\n  \
                 Keep one of them (`[providers.{canonical}]` is the canonical spelling) \
                 and delete the other.",
                hrdr_tools::display_path(path, diagnostic_path_style(&root)),
            ));
        }
        seen.insert(canonical, name.clone());
    }
    None
}

/// **The** Codex OAuth gate: the trusted [`ResolvedProviderKind::ChatGptOAuth`]
/// kind AND the canonical [`CHATGPT_CODEX_BASE_URL`] endpoint.
///
/// Both halves are required, and this is the only place the conjunction is
/// written. The kind alone is not enough — a `chatgpt` identity sitting at any
/// other URL must not have the OAuth bearer or the `ChatGPT-Account-Id` header
/// injected into it. The URL alone is not enough — a `[providers.*]` entry aimed
/// at the Codex URL resolves `Custom` and never earns the account's credentials.
///
/// [`crate::ResolvedModel::is_codex_oauth`] is the same test, asked of a resolved model.
pub fn is_codex_oauth(kind: ResolvedProviderKind, base_url: &str) -> bool {
    kind == ResolvedProviderKind::ChatGptOAuth && base_url == CHATGPT_CODEX_BASE_URL
}

/// The ChatGPT plan gate: the trusted [`ResolvedProviderKind::ChatGptPlan`] kind
/// AND the one API its token is for. The conjunction is written only here, as
/// [`is_codex_oauth`]'s is.
///
/// The endpoint alone says nothing: an API key uses the same one.
pub fn is_chatgpt_plan(kind: ResolvedProviderKind, base_url: &str) -> bool {
    kind == ResolvedProviderKind::ChatGptPlan && base_url == crate::chatgpt_sign_in::RESOURCE
}

/// Resolve the API key for a provider: an inline key wins, then the provider's
/// `key_env` variable, then a credential saved by `/login`, then (only when
/// `parent_base_url` names the *same* endpoint as `p.base_url`) the calling
/// agent's own key. `None` when none is available (a keyless local endpoint, or
/// a remote that hasn't been set up).
///
/// The `parent_base_url` guard matters for sub-agent profiles: a profile can
/// name a *different* provider than the main agent's. Falling back to the
/// parent's key unconditionally would send that credential to a different
/// host's endpoint — a cross-provider key leak. The fallback is only safe when
/// the sub-agent resolves to the same base URL the parent is already
/// authenticated against (e.g. an unprofiled/default sub-agent, or a profile
/// that just changes the model on the same provider).
pub fn resolve_api_key(
    provider: &str,
    p: &ResolvedProvider,
    parent_key: Option<&str>,
    parent_base_url: Option<&str>,
) -> Option<String> {
    if p.acp.is_some() {
        return None;
    }
    p.api_key
        .clone()
        .or_else(|| p.key_env.as_ref().and_then(|e| std::env::var(e).ok()))
        .or_else(|| auth_token(provider))
        .or_else(|| {
            let same_endpoint = parent_base_url
                .is_some_and(|u| u.trim_end_matches('/') == p.base_url.trim_end_matches('/'));
            if same_endpoint {
                parent_key.map(String::from)
            } else {
                None
            }
        })
}

/// The key OpenCode Zen reads as "no account": the literal string `public`.
///
/// Zen's gateway maps this to an anonymous, IP-rate-limited caller and serves it
/// every model flagged for anonymous use — which is exactly its zero-cost ones
/// ([`hrdr_llm::catalog::is_free_model`]); a priced model answers 401 "Missing
/// API key". opencode's own client does the same thing (`if (!hasKey)
/// provider.request.body.apiKey = "public"`, then it disables the priced rows),
/// and this is hrdr's half of that arrangement.
pub(crate) const ZEN_PUBLIC_API_KEY: &str = "public";

/// The anonymous key `provider` accepts in place of a credential, if it accepts
/// one. `Some` only for the BUILT-IN `zen` preset: a user-defined
/// `[providers.zen]` shadow (kind `Custom`) points somewhere else entirely and
/// must never be handed a key it did not ask for, and `go` — which shares Zen's
/// account — has no anonymous tier.
pub fn public_api_key(provider: &str, p: &ResolvedProvider) -> Option<&'static str> {
    (p.kind == ResolvedProviderKind::BuiltIn && ProviderName::new(provider).as_str() == "zen")
        .then_some(ZEN_PUBLIC_API_KEY)
}

/// [`resolve_api_key`], falling back to the provider's anonymous key
/// ([`public_api_key`]) when no real credential resolves.
///
/// This is what goes ON THE WIRE; `resolve_api_key` stays "a credential this user
/// holds", which is what [`provider_auth_state`] must ask about (otherwise every
/// logged-out Zen session would report itself as authenticated and the picker
/// would offer it models it cannot run).
pub fn resolve_api_key_or_public(
    provider: &str,
    p: &ResolvedProvider,
    parent_key: Option<&str>,
    parent_base_url: Option<&str>,
) -> Option<String> {
    resolve_api_key(provider, p, parent_key, parent_base_url)
        .or_else(|| public_api_key(provider, p).map(str::to_string))
}

/// The environment variable the effective API key is drawn FROM, if any — i.e.
/// no inline preset key shadows it and `key_env`'s variable is set in the
/// environment. `None` when the key is inline, from the `/login` store, a
/// parent, or absent. Mirrors [`resolve_api_key`]'s precedence (inline beats
/// env beats store), so a `Some` here means the key hrdr will actually use came
/// from the environment — worth surfacing so a stray `OPENAI_API_KEY` silently
/// overriding a `/login` credential is visible rather than mysterious.
pub fn api_key_env_source(p: &ResolvedProvider) -> Option<String> {
    if p.api_key.is_some() {
        return None; // an inline key wins over the environment
    }
    let var = p.key_env.as_ref()?;
    std::env::var(var).ok().map(|_| var.clone())
}

/// Whether `(kind, name)` may authenticate with stored OpenAI OAuth (Codex)
/// credentials — the ONLY providers allowed to report
/// [`ProviderAuthState::OAuth`] or receive the auth-derived Codex endpoint
/// switch:
///
/// * a resolved [`ResolvedProviderKind::ChatGptOAuth`] (already the trusted kind,
///   e.g. after [`oauth_derived`](crate::oauth_derived) fired), or
/// * the built-in `openai` provider — [`ResolvedProviderKind::BuiltIn`] whose
///   canonical name is `openai` — BEFORE the switch has run.
///
/// A user-defined `[providers.*]` entry (kind `Custom`), however it is spelled
/// (`openai`, `chatgpt`, `codex`), is excluded: it can never read the account's
/// OAuth credential.
pub fn is_openai_oauth_capable(kind: ResolvedProviderKind, name: &str) -> bool {
    matches!(
        kind,
        ResolvedProviderKind::ChatGptOAuth | ResolvedProviderKind::ChatGptPlan
    ) || (kind == ResolvedProviderKind::BuiltIn && ProviderName::new(name).as_str() == "openai")
}

/// Unified readiness for a resolved provider: how it authenticates, or that it
/// is unconfigured. Precedence, matching the existing key resolution:
///
/// 1. an API key ([`resolve_api_key`]) → [`ProviderAuthState::Key`];
///    a ChatGPT sign-in with plan use declined →
///    [`ProviderAuthState::PlanUseOff`], which comes before 2;
/// 2. an OpenAI OAuth credential on an OAuth-capable provider
///    ([`is_openai_oauth_capable`] + [`has_oauth_credentials`]) →
///    [`ProviderAuthState::OAuth`];
/// 3. a keyless local endpoint (`remote = false`) → [`ProviderAuthState::Keyless`];
/// 4. otherwise → [`ProviderAuthState::Missing`].
///
/// A `key` beats `oauth`: a resolvable API key wins even if an OAuth credential
/// is also stored (the `/login` flow keeps them mutually exclusive). OAuth is
/// gated on [`is_openai_oauth_capable`], so a custom provider spelled `openai`
/// (kind `Custom`) can never report `OAuth`.
pub fn provider_auth_state(
    name: &str,
    resolved: &ResolvedProvider,
    parent_key: Option<&str>,
    parent_base_url: Option<&str>,
) -> ProviderAuthState {
    // The stored OAuth credentials are only consulted for an OAuth-capable
    // provider; passing the real store result into the pure core keeps the core
    // deterministically testable (no HOME dependency). The credential lives in
    // the fixed `openai` slot, so `has_oauth_credentials` is asked with the
    // trusted kind.
    let oauth_ready = is_openai_oauth_capable(resolved.kind, name)
        && (has_oauth_credentials(ResolvedProviderKind::ChatGptOAuth, name)
            || crate::chatgpt_plan_signed_in());
    let state = provider_auth_state_with(name, resolved, parent_key, parent_base_url, oauth_ready);
    // The plan sign-in is used before the Codex login, so its refusal is the
    // state whatever else is stored.
    if state == ProviderAuthState::OAuth && crate::chatgpt_plan_use() == Some(false) {
        return ProviderAuthState::PlanUseOff;
    }
    state
}

/// Pure core of [`provider_auth_state`]: `oauth_ready` is the caller-supplied
/// OpenAI-OAuth readiness bit (see [`has_oauth_credentials`]). Only honored when
/// [`is_openai_oauth_capable`], so a custom shadow can never report `OAuth` even
/// if a caller passed `true`.
pub(crate) fn provider_auth_state_with(
    name: &str,
    resolved: &ResolvedProvider,
    parent_key: Option<&str>,
    parent_base_url: Option<&str>,
    oauth_ready: bool,
) -> ProviderAuthState {
    if resolved.acp.is_some() {
        return ProviderAuthState::Keyless;
    }
    if resolve_api_key(name, resolved, parent_key, parent_base_url).is_some() {
        return ProviderAuthState::Key;
    }
    if is_openai_oauth_capable(resolved.kind, name) && oauth_ready {
        return ProviderAuthState::OAuth;
    }
    // Below a real credential, above "unconfigured": a provider that serves part
    // of its catalog to anonymous callers is *usable*, and saying `Missing` here
    // is what hid free Zen from a user who had not logged in to anything.
    if public_api_key(name, resolved).is_some() {
        return ProviderAuthState::Anonymous;
    }
    if !resolved.remote {
        return ProviderAuthState::Keyless;
    }
    ProviderAuthState::Missing
}

/// Whether `name` is one of the known ChatGPT-provider spellings (`chatgpt`,
/// `codex`, `openai-oauth`).
pub fn is_chatgpt_provider_name(name: &str) -> bool {
    CHATGPT_PROVIDER_ALIASES
        .iter()
        .any(|a| a.eq_ignore_ascii_case(name))
}

/// Resolve a built-in provider name (no config file) to its endpoint and env key.
///
/// `openai` (and its OAuth spellings, which fold onto it) resolves to the
/// STANDARD OpenAI endpoint: `api.openai.com` + `OPENAI_API_KEY` +
/// [`ResolvedProviderKind::BuiltIn`]. The Codex/OAuth endpoint and
/// [`ResolvedProviderKind::ChatGptOAuth`] kind are NOT a static preset any more —
/// they are produced by the auth-derived switch
/// [`oauth_derived`](crate::oauth_derived), which fires only when the built-in
/// `openai` has no resolvable API key but a stored OpenAI OAuth credential.
pub fn builtin_provider(name: &str) -> Option<ResolvedProvider> {
    let lowered = name.trim().to_ascii_lowercase();
    let Some(endpoint) = builtin_endpoint(&lowered) else {
        let spec = crate::acp::builtin_acp_preset(&lowered)?;
        return Some(ResolvedProvider {
            base_url: String::new(),
            key_env: None,
            api_key: None,
            model: None,
            remote: false,
            context_window: None,
            headers: HashMap::new(),
            api_version: None,
            kind: ResolvedProviderKind::BuiltIn,
            acp: Some(spec),
        });
    };
    Some(ResolvedProvider {
        base_url: endpoint.base_url.to_string(),
        key_env: Some(endpoint.key_env.to_string()),
        api_key: None,
        model: None,
        remote: endpoint.remote,
        context_window: None,
        headers: HashMap::new(),
        api_version: None,
        kind: ResolvedProviderKind::BuiltIn,
        acp: None,
    })
}

/// What `/usage` knows about a built-in provider hrdr reads no remote usage
/// from (sources in `docs/usage.md`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct BuiltinUsageFacts {
    /// Where the provider's own console shows the account's usage.
    pub console_url: Option<&'static str>,
    /// What the provider documents about a usage route hrdr does not read.
    pub route: Option<crate::provider_usage::UsageRoute>,
}

/// [`BuiltinUsageFacts`] for a built-in name or alias; the default (nothing
/// known) for every other name, an ACP preset included.
pub(crate) fn builtin_usage_facts(name: &str) -> BuiltinUsageFacts {
    builtin_endpoint(&name.trim().to_ascii_lowercase())
        .map(|endpoint| endpoint.usage)
        .unwrap_or_default()
}

/// The fixed facts of one built-in HTTP provider: the table behind
/// [`builtin_provider`] and [`builtin_usage_facts`].
struct BuiltinEndpoint {
    base_url: &'static str,
    key_env: &'static str,
    remote: bool,
    usage: BuiltinUsageFacts,
}

/// [`BuiltinEndpoint`] for a lowercased built-in name or alias; `None` for an
/// ACP preset or an unknown name.
fn builtin_endpoint(lowered: &str) -> Option<BuiltinEndpoint> {
    use crate::provider_usage::UsageRoute;
    use std::borrow::Cow;
    const OPENCODE_CONSOLE_URL: &str = "https://opencode.ai/console";
    let (base_url, key_env, remote, usage) = match lowered {
        "zen" | "opencode" | "opencode-zen" => (
            "https://opencode.ai/zen/v1",
            "OPENCODE_API_KEY",
            true,
            BuiltinUsageFacts {
                console_url: Some(OPENCODE_CONSOLE_URL),
                route: Some(UsageRoute::Unread {
                    url: Cow::Borrowed("https://opencode.ai/console/api/v2/usage/export"),
                    note: Some(Cow::Borrowed(
                        "needs a key with Usage › Read (owner, admin or service account)",
                    )),
                }),
            },
        ),
        "go" | "opencode-go" => (
            "https://opencode.ai/zen/go/v1",
            "OPENCODE_API_KEY",
            true,
            BuiltinUsageFacts {
                console_url: Some(OPENCODE_CONSOLE_URL),
                route: Some(UsageRoute::Unread {
                    url: Cow::Borrowed("https://opencode.ai/inference/go/v1/usage"),
                    note: None,
                }),
            },
        ),
        "openai" | "chatgpt" | "codex" | "openai-oauth" => (
            "https://api.openai.com/v1",
            "OPENAI_API_KEY",
            true,
            BuiltinUsageFacts::default(),
        ),
        "openrouter" => (
            "https://openrouter.ai/api/v1",
            "OPENROUTER_API_KEY",
            true,
            BuiltinUsageFacts::default(),
        ),
        // Anthropic's own host → hrdr uses the native Messages API (`x-api-key`),
        // which unlocks prompt caching (the OpenAI-compat endpoint can't cache).
        "claude" | "anthropic" => (
            "https://api.anthropic.com/v1",
            "ANTHROPIC_API_KEY",
            true,
            BuiltinUsageFacts::default(),
        ),
        "deepseek" => (
            "https://api.deepseek.com",
            "DEEPSEEK_API_KEY",
            true,
            BuiltinUsageFacts::default(),
        ),
        "command-code" => (
            "https://api.commandcode.ai/provider/v1",
            "COMMAND_CODE_API_KEY",
            true,
            BuiltinUsageFacts {
                console_url: Some("https://commandcode.ai/settings/usage"),
                route: Some(UsageRoute::NoneDocumented),
            },
        ),
        // xAI's API is implemented on the OpenAI Responses API; the host is
        // what selects that backend (`hrdr_llm::Client::backend_for`).
        "xai" | "grok" => (
            "https://api.x.ai/v1",
            "XAI_API_KEY",
            true,
            BuiltinUsageFacts::default(),
        ),
        "local" | "infr" => (
            "http://localhost:8080/v1",
            "HRDR_API_KEY",
            false,
            BuiltinUsageFacts::default(),
        ),
        _ => return None,
    };
    Some(BuiltinEndpoint {
        base_url,
        key_env,
        remote,
        usage,
    })
}

// ── Cache-mode / endpoint helpers ───────────────────────────────────────────

/// Resolve the prompt-cache `setting` (`off`/`on`/`ephemeral`/`auto`; `None` =
/// `auto`) against the endpoint into a concrete [`CacheMode`].
///
/// `auto` enables `cache_control` breakpoints **only for endpoints that consume
/// them safely**:
/// - **OpenRouter**, which normalizes the marker and strips it for models that
///   don't accept it.
/// - **Anthropic's own host** (`api.anthropic.com`), which hrdr talks to over the
///   **native Messages API** — where `cache_control` is the real caching lever.
///
/// Detection here is **host-only** (`is_anthropic_native`), so Command Code's
/// Claude models — routed per model to `/messages` — do **not** auto-enable
/// caching; set `prompt_cache = "on"` explicitly if desired.
///
/// It stays **off** for every other endpoint because sending an unknown
/// `cache_control` field is not universally safe:
/// - **OpenAI, Groq, xAI** reject it with a `400` (strict field validation), so
///   a blanket default would break every request.
/// - **DeepSeek, Gemini, OpenAI, Groq, xAI** already cache automatically, so the
///   marker buys nothing.
/// - local servers may reject the content-parts form.
///
/// Force it anywhere with `prompt_cache = "on"` (the caller's responsibility to
/// know the endpoint accepts it).
pub fn resolve_cache_mode(setting: Option<&str>, base_url: &str) -> CacheMode {
    use hrdr_llm::CacheMode;
    match setting.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("off") | Some("none") | Some("false") | Some("no") => CacheMode::Off,
        Some("on") | Some("ephemeral") | Some("true") | Some("yes") => CacheMode::Ephemeral,
        _ if is_openrouter(base_url) || is_anthropic_native(base_url) => CacheMode::Ephemeral,
        _ => CacheMode::Off,
    }
}

/// Whether `base_url` is Anthropic's own host — hrdr speaks the native Messages
/// API there, so `cache_control` breakpoints actually cache (unlike the
/// OpenAI-compat endpoint, which drops them). The host-matching itself belongs to
/// hrdr-llm, which decides the wire protocol; this only names what that decision
/// means for caching.
///
/// Host-only, not model-aware: Command Code's Claude models are routed to
/// `/messages` per model, but `auto` cache mode stays **off** there (an explicit
/// `prompt_cache = "on"` still works).
pub(crate) fn is_anthropic_native(base_url: &str) -> bool {
    is_anthropic_backend(base_url)
}

/// Whether `base_url` points at a server on this machine (or an explicitly
/// keyless one): a local `llama-server` / `infr serve` / vLLM needs no
/// credential, so having none there is normal and a probe is worth making.
///
/// A *remote* endpoint with no credential is the opposite: the request is
/// guaranteed to 401, and the 401 says nothing about whether the endpoint is up.
///
/// The host-matching itself belongs to hrdr-llm, which also uses it to decide
/// request shape (an OpenAI routing hint means nothing to a local server); this
/// only names what that decision means for credentials.
pub fn is_local_endpoint(base_url: &str) -> bool {
    hrdr_llm::is_local_host(base_url)
}

/// Whether `base_url` points at OpenRouter — the one endpoint hrdr enables
/// `cache_control` for in `auto` mode (it accepts the marker for the models that
/// benefit and strips it for the rest). Also matches a custom provider pointed
/// at OpenRouter.
pub(crate) fn is_openrouter(base_url: &str) -> bool {
    let host = url_host(base_url);
    host == "openrouter.ai" || host.ends_with(".openrouter.ai")
}

#[cfg(test)]
mod tests;
