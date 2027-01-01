//! The `/model` selector's data: every model across the user's configured
//! providers, paired with user-facing friendly names from the models.dev
//! catalog. Pure and catalog-driven so the list (and its fuzzy filter) is
//! testable without a network or a live endpoint.

use std::collections::{
    HashMap,
    HashSet,
};
use std::path::PathBuf;

use anyhow::{
    Result,
    anyhow,
};
use serde_json::Value;

use crate::{
    AgentConfig,
    BUILTIN_PROVIDERS,
    ModelRef,
    ProviderName,
    builtin_provider,
    write_atomic,
};

/// One pickable model in the selector: the ids to switch to plus the friendly
/// labels to show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelChoice {
    /// App provider name — the provider the picker switches to.
    pub provider: String,
    /// Model id to set on the agent.
    pub model: String,
    /// Friendly provider name (e.g. "OpenCode Zen").
    pub provider_label: String,
    /// Friendly model name (e.g. "Claude Fable 5.0").
    pub model_label: String,
    /// The model's advertised context window, when known (currently only
    /// authenticated ChatGPT rows carry one). Preferred over an endpoint probe
    /// on switch. `None` for rows whose window is unknown until probed.
    pub context_window: Option<u32>,
}

/// The models.dev catalog key for a built-in preset (or a catalog-matching
/// alias). `local` self-hosted endpoints have no catalog entry. One source of
/// truth: [`ProviderName::catalog_key`].
pub fn builtin_catalog_key(name: &str) -> Option<&'static str> {
    ProviderName::new(name).catalog_key()
}

/// A provider the user can pick a model from.
struct ConfiguredProvider {
    /// App provider name — the provider the picker switches to.
    name: String,
    /// models.dev catalog key (a built-in mapping, else the name itself).
    catalog_key: String,
    /// The provider's own configured default model — a fallback list entry when
    /// the catalog carries nothing for it.
    configured_model: Option<String>,
    /// This provider is reachable only ANONYMOUSLY
    /// ([`ProviderAuthState::Anonymous`](crate::ProviderAuthState::Anonymous)), so
    /// only its free models are actually runnable — every priced one answers 401.
    /// The picker offers exactly the runnable subset.
    free_only: bool,
    /// This provider is backed by an ACP subprocess rather than an HTTP API, so
    /// `models.dev` and HTTP `/v1/models` caches must not supply rows for it.
    is_acp: bool,
}

/// The providers the user can switch a model to: every custom `[providers.*]`,
/// each built-in preset whose API key resolves (so it's actually set up), the
/// keyless `local` preset, and the active provider — deduped by name.
fn configured_providers(config: &AgentConfig, active: Option<&str>) -> Vec<ConfiguredProvider> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<ConfiguredProvider> = Vec::new();
    // Every name a row carries is CANONICAL — `[providers.anthropic]` offers rows
    // on `claude`, the same name `resolve_provider` looks the entry up by. A row
    // spelled with an alias would be validated against one endpoint (the auth gate
    // resolves it) and talked to on another (`ModelRef::new` folds it): the picker
    // is the one place both halves are composed, so it must not hold the split.
    let mut push = |name: String, model: Option<String>, free_only: bool, is_acp: bool| {
        let name = ProviderName::new(&name).as_str().to_string();
        if seen.insert(name.clone()) {
            let catalog_key = builtin_catalog_key(&name)
                .map_or_else(|| name.to_ascii_lowercase(), str::to_string);
            out.push(ConfiguredProvider {
                name,
                catalog_key,
                configured_model: model,
                free_only,
                is_acp,
            });
        }
    };

    // Custom providers are always in — the user defined them explicitly. A
    // preset override only changes a built-in preset's `billing` and
    // `auth_methods`: it defines no provider, so the preset is in only where it
    // is detected, as without it.
    for (name, c) in &config.providers {
        if c.is_preset_override(name) {
            continue;
        }
        push(
            name.clone(),
            c.model.clone(),
            false,
            c.protocol(name) == crate::ProviderProtocol::Acp,
        );
    }
    // Every built-in the machine is actually set up for. "Set up" is
    // [`provider_auth_state`], not "has an API key": a subscription login stores
    // OAuth credentials and no key at all, so gating on a key hid ChatGPT from
    // the picker for exactly the users who had signed in to it — unless it
    // happened to be the active provider, which is pushed unconditionally below.
    // That is what made the selector look like it only knew the current provider.
    // `Keyless` keeps `local` (a self-hosted endpoint needs no credential), and
    // `Anonymous` keeps OpenCode Zen for a user who has logged in to nothing —
    // narrowed to the free models it will actually serve them.
    for name in BUILTIN_PROVIDERS {
        if let Some(p) = builtin_provider(name) {
            match crate::provider_auth_state(name, &p, None, None) {
                crate::ProviderAuthState::Missing => {}
                state => push(
                    (*name).to_string(),
                    p.model,
                    state == crate::ProviderAuthState::Anonymous,
                    p.acp.is_some(),
                ),
            }
        }
    }
    // The active provider, even without a key (it's in use right now).
    if let Some(a) = active
        && let Some(p) = config.resolve_provider(a)
    {
        let free_only =
            crate::provider_auth_state(a, &p, None, None) == crate::ProviderAuthState::Anonymous;
        push(a.to_string(), p.model, free_only, p.acp.is_some());
    }
    out
}

/// A best-effort friendly name for a provider the catalog doesn't carry:
/// title-case the app name's words (`my-local` → `My Local`).
fn pretty_provider(name: &str) -> String {
    name.split(['-', '_', ' '])
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut cs = w.chars();
            match cs.next() {
                Some(f) => f.to_uppercase().collect::<String>() + cs.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Build the list of every model across the configured providers. Ordered by
/// **usage** (the most-often-selected first, from `usage`), then by model name
/// (case-insensitive) to break ties.
///
/// **Two sources, and which one wins what.** `live` is what each provider's own
/// `/v1/models` last reported ([`crate::provider_catalog`]); `catalog` is
/// models.dev. Existence comes from `live` when it is known, because it is the
/// only source that is *current* — models.dev listed 17 OpenCode Zen models that
/// the endpoint answers "not supported" for, and every one of them was an
/// offerable row here. Friendly names, and the free/priced split, come from the
/// catalog either way; a live id the catalog has never heard of is still offered,
/// labelled with its own id.
///
/// A provider neither source covers contributes its single configured model (or
/// `default`, the server's own pick, when it names none) — a keyless `local`
/// endpoint lands there.
///
/// Pure: the runtime entry point [`model_choices`] supplies both caches.
fn choices_from(
    providers: &[ConfiguredProvider],
    catalog: Option<&Value>,
    live: &HashMap<String, Vec<String>>,
    usage: &HashMap<String, u64>,
) -> Vec<ModelChoice> {
    let mut out: Vec<ModelChoice> = Vec::new();
    for p in providers {
        let from_catalog = (!p.is_acp)
            .then(|| catalog.and_then(|c| hrdr_llm::catalog::provider_models(c, &p.catalog_key)))
            .flatten();
        // A provider is only runnable-anonymously for its FREE models, and only
        // the catalog prices them — so an unpriced (or uncatalogued) id is not
        // offered to an anonymous caller at all. It would 401.
        let runnable = |id: &str| {
            !p.free_only
                || catalog.is_some_and(|c| hrdr_llm::catalog::is_free_model(c, &p.catalog_key, id))
        };
        let labels: HashMap<&str, &str> = from_catalog
            .iter()
            .flat_map(|(_, models)| models.iter().map(|(id, name)| (id.as_str(), name.as_str())))
            .collect();
        let ids: Option<Vec<String>> = (!p.is_acp)
            .then(|| {
                live.get(&p.name).cloned().or_else(|| {
                    from_catalog
                        .as_ref()
                        .map(|(_, models)| models.iter().map(|(id, _)| id.clone()).collect())
                })
            })
            .flatten();
        match ids {
            Some(ids) => {
                let provider_label = from_catalog
                    .as_ref()
                    .map_or_else(|| pretty_provider(&p.name), |(label, _)| label.clone());
                for id in ids.into_iter().filter(|id| runnable(id)) {
                    let model_label = labels
                        .get(id.as_str())
                        .map_or_else(|| id.clone(), |n| (*n).to_string());
                    out.push(ModelChoice {
                        provider: p.name.clone(),
                        model: id,
                        provider_label: provider_label.clone(),
                        model_label,
                        context_window: None,
                    });
                }
            }
            None => {
                let m = p
                    .configured_model
                    .clone()
                    .unwrap_or_else(|| "default".to_string());
                if runnable(&m) {
                    out.push(ModelChoice {
                        provider: p.name.clone(),
                        model: m.clone(),
                        provider_label: pretty_provider(&p.name),
                        model_label: m,
                        context_window: None,
                    });
                }
            }
        }
    }
    sort_choices(&mut out, usage);
    out
}

/// The global selector ordering: most-used first, then case-insensitive
/// `model_label` for ties. A single total order over ALL rows — the stable
/// `sort_by` then preserves insertion (server) order for exact ties, so ChatGPT
/// rows keep their upstream order relative to each other without a special-case
/// comparator (which would not be a strict weak ordering).
fn sort_choices(out: &mut [ModelChoice], usage: &HashMap<String, u64>) {
    let uses = |c: &ModelChoice| {
        usage
            .get(&usage_key(&c.provider, &c.model))
            .copied()
            .unwrap_or(0)
    };
    out.sort_by(|a, b| {
        uses(b).cmp(&uses(a)).then_with(|| {
            a.model_label
                .to_lowercase()
                .cmp(&b.model_label.to_lowercase())
        })
    });
}

/// Convert entitled ChatGPT catalog rows into selector choices, carrying each
/// model's context window.
///
/// The rows name `openai` — the CANONICAL provider, the one every other row in
/// the picker carries and the one `ModelRef` folds `chatgpt`/`codex` onto. A row
/// spelled `chatgpt` would be validated against one entry (the auth gate resolves
/// the raw name) and talked to as another, which is the split
/// `configured_providers` documents at length; it also made these rows fail to
/// supersede the base rows they are meant to replace.
pub fn chatgpt_model_choices(models: &[crate::ChatGptModel]) -> Vec<ModelChoice> {
    models
        .iter()
        .filter(|m| m.picker_visible)
        .map(|m| ModelChoice {
            provider: ProviderName::new("chatgpt").as_str().to_string(),
            model: m.slug.clone(),
            provider_label: "ChatGPT".to_string(),
            model_label: m.label.clone(),
            context_window: m.context_window,
        })
        .collect()
}

/// Merge authenticated ChatGPT rows into a base selector list, then re-sort by
/// the global ordering. Any existing ChatGPT row in `base` is replaced (the
/// authenticated catalog supersedes the static one); every other provider is
/// left untouched. ChatGPT rows retain their upstream order within equal
/// usage/label ties via the stable sort.
///
/// A superseded row is matched by **folding** its provider name, not by an alias
/// list: any spelling that `ProviderName` folds onto `openai` is the same
/// provider, so `chatgpt`, `codex`, `openai-oauth` and `openai` all match.
///
/// It used to ask [`crate::is_chatgpt_provider_name`], whose list is
/// `chatgpt`/`codex`/`openai-oauth` — every spelling except the canonical one.
/// Since the picker canonicalizes every row it builds, `openai` is the only name
/// a base row can actually carry, so nothing was ever replaced: the live rows
/// were appended beside the stale ones and the picker showed each entitled model
/// twice, once without a context window.
///
/// `usage` is passed in rather than loaded here: this runs on the UI thread when
/// the async catalog lands, and a pure merge keeps its test hermetic.
pub fn merge_chatgpt_choices(
    base: Vec<ModelChoice>,
    chatgpt: &[crate::ChatGptModel],
    usage: &HashMap<String, u64>,
) -> Vec<ModelChoice> {
    let chatgpt_provider = ProviderName::new("chatgpt");
    let mut out: Vec<ModelChoice> = base
        .into_iter()
        .filter(|c| ProviderName::new(&c.provider) != chatgpt_provider)
        .collect();
    out.extend(chatgpt_model_choices(chatgpt));
    sort_choices(&mut out, usage);
    out
}

/// Convert discovered ACP models for `provider` into selector choices.
///
/// Each row displays `<provider>://<modelId>` (with its human `name` from
/// [`crate::acp::AcpModelInfo::name`] appended when present and distinct, e.g.
/// `agy://gemini-4-neon-high — Gemini 4 Neon (High)`).
pub fn acp_model_choices(provider: &str, models: &[crate::acp::AcpModelInfo]) -> Vec<ModelChoice> {
    let canonical = ProviderName::new(provider).as_str().to_string();
    let provider_label = format!("{} (ACP)", pretty_provider(&canonical));
    models
        .iter()
        .filter(|m| !m.model_id.trim().is_empty())
        .map(|m| {
            let id = m.model_id.trim();
            let human = m.name.trim();
            let model_label = if !human.is_empty() && human != id {
                format!("{canonical}://{id} — {human}")
            } else {
                format!("{canonical}://{id}")
            };
            ModelChoice {
                provider: canonical.clone(),
                model: id.to_string(),
                provider_label: provider_label.clone(),
                model_label,
                context_window: None,
            }
        })
        .collect()
}

/// Merge dynamically discovered ACP models into a base selector list, replacing
/// any placeholder/stale rows for each ACP provider that returned at least one
/// model, then re-sort by the global ordering.
pub fn merge_acp_choices(
    mut base: Vec<ModelChoice>,
    discovered: &[(String, Vec<crate::acp::AcpModelInfo>)],
    usage: &HashMap<String, u64>,
) -> Vec<ModelChoice> {
    let mut changed = false;
    for (provider, models) in discovered {
        let rows = acp_model_choices(provider, models);
        if rows.is_empty() {
            continue;
        }
        let target = ProviderName::new(provider);
        base.retain(|c| ProviderName::new(&c.provider) != target);
        base.extend(rows);
        changed = true;
    }
    if changed {
        sort_choices(&mut base, usage);
    }
    base
}

/// The usage-count store's path, `<XDG data>/hrdr/model_usage.json`.
fn usage_path() -> Option<PathBuf> {
    Some(hjkl_xdg::data_dir("hrdr").ok()?.join("model_usage.json"))
}

/// The store key for a `(provider, model)` pick: the identity's own canonical
/// `provider://model` form, so the file reads as the identities it counts and
/// there is no second stringly encoding of the pair to keep in step.
fn usage_key(provider: &str, model: &str) -> String {
    format!("{provider}://{model}")
}

/// Load the per-model selection counts; empty when nothing has been picked yet
/// (or the file is missing/corrupt — usage stats are a nicety, never fatal).
pub fn load_model_usage() -> HashMap<String, u64> {
    usage_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// Record that the user selected `model` on `provider` in the `/model` selector,
/// bumping its count so it sorts higher next time. Best-effort: any I/O error is
/// swallowed.
pub fn record_model_use(provider: &str, model: &str) {
    let Some(path) = usage_path() else { return };
    let mut usage = load_model_usage();
    *usage.entry(usage_key(provider, model)).or_insert(0) += 1;
    let Ok(json) = serde_json::to_string(&usage) else {
        return;
    };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = write_atomic(&path, json.as_bytes());
}

/// The last-used-model store's path, `<XDG data>/hrdr/last_model.json`.
fn last_model_path() -> Option<PathBuf> {
    Some(hjkl_xdg::data_dir("hrdr").ok()?.join("last_model.json"))
}

/// What `last_model.json` remembers: the last identity used *overall*, and the
/// last model used **on each provider**.
///
/// The per-provider map is what makes a provider-only switch (`/login zen`, the
/// `/model` picker's provider rows) expressible at all: a provider names no model,
/// and the model
/// you were using on some *other* provider is exactly the one that must not follow
/// you there. "The model you last used on THIS provider" is the answer that both
/// exists and is right — see [`model_for_provider`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LastModels {
    /// The identity most recently switched to, whatever the provider.
    pub last: Option<ModelRef>,
    /// provider (canonical) → the model id last used on it.
    pub by_provider: HashMap<String, String>,
}

impl LastModels {
    /// The model last used on `provider`, as a complete identity.
    pub fn on(&self, provider: &ProviderName) -> Option<ModelRef> {
        let model = self.by_provider.get(provider.as_str())?;
        ModelRef::new(provider.clone(), model).ok()
    }

    /// Fold `r` in: it becomes the last identity, and the last model on ITS
    /// provider. Other providers' entries are untouched — that is the point.
    fn record(&mut self, r: &ModelRef) {
        self.by_provider
            .insert(r.provider().as_str().to_string(), r.model().to_string());
        self.last = Some(r.clone());
    }

    fn to_json(&self) -> Value {
        serde_json::json!({
            "last": self.last.as_ref().map(ToString::to_string),
            "by_provider": self.by_provider,
        })
    }
}

/// Everything the store remembers (empty when there is no file, or it is corrupt
/// — a last-used memory is a nicety, never fatal).
pub fn load_last_models() -> LastModels {
    last_model_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .map(|v| parse_last_model(&v))
        .unwrap_or_default()
}

/// The most recently switched-to identity, if one has been recorded. The startup
/// resolver falls back to this when neither a flag, env var, session, nor config
/// names an identity — so a fresh launch resumes where you left off.
pub fn load_last_model() -> Option<ModelRef> {
    load_last_models().last
}

/// The model last used on `provider`, if any — step (1) of [`model_for_provider`].
pub fn last_model_on(provider: &ProviderName) -> Option<ModelRef> {
    load_last_models().on(provider)
}

/// Parse the stored JSON. Pure, so the rules are testable without a file.
///
/// A malformed half (either side empty, or a `last` that doesn't parse) is
/// dropped rather than fabricated into a half-identity.
fn parse_last_model(v: &Value) -> LastModels {
    let mut out = LastModels {
        last: v
            .get("last")
            .and_then(Value::as_str)
            .and_then(|s| s.parse::<ModelRef>().ok()),
        by_provider: HashMap::new(),
    };
    if let Some(map) = v.get("by_provider").and_then(Value::as_object) {
        for (provider, model) in map {
            let Some(model) = model.as_str() else {
                continue;
            };
            // Route both halves through `ModelRef` so the stored key is canonical
            // (an `anthropic` entry answers a lookup for `claude`) and an empty
            // half is rejected rather than stored.
            if let Ok(r) = ModelRef::new(ProviderName::new(provider), model) {
                out.by_provider
                    .insert(r.provider().as_str().to_string(), r.model().to_string());
            }
        }
    }
    out
}

/// Record `r` as the most recently used identity — and as the last model used on
/// its provider. Best-effort: any I/O error is swallowed.
///
/// Read-modify-write: the other providers' entries are the whole value of the
/// store, so a write must never drop them.
pub fn record_last_model(r: &ModelRef) {
    let Some(path) = last_model_path() else {
        return;
    };
    let mut store = load_last_models();
    store.record(r);
    let Ok(json) = serde_json::to_string(&store.to_json()) else {
        return;
    };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = write_atomic(&path, json.as_bytes());
}

/// The identity to use when a provider is named but **no model is** — `/login
/// <provider>`, the `/model` picker switching provider.
///
/// A provider-only switch is not expressible as a [`ModelRef`], and that is the
/// point: the bug this refactor exists to kill was `repoint_to_provider` leaving
/// `cfg.model` alone when the new provider declared no default (6 of the 7
/// built-ins), so the model you were running on **silently followed you onto a
/// provider that has never heard of it**. The old model is never an answer here.
/// The answers, in order:
///
/// 1. the model you last used ON THAT PROVIDER ([`last_model_on`]);
/// 2. a model the provider itself declares — `[providers.<name>].model`, or a
///    built-in preset's default (only `chatgpt` has one);
/// 3. nothing: an error naming the flag that would settle it.
///
/// A caller with a UI may catch (3) and open a model picker filtered to that
/// provider instead of surfacing it.
pub fn model_for_provider(provider: &ProviderName, config: &AgentConfig) -> Result<ModelRef> {
    model_for_provider_in(&load_last_models(), provider, config)
}

/// [`model_for_provider`] against an explicit store — the pure core, so the
/// interactive chain is testable without the real `last_model.json` (and so a test
/// cannot silently stop testing anything the moment the developer uses that
/// provider for real).
pub fn model_for_provider_in(
    store: &LastModels,
    provider: &ProviderName,
    config: &AgentConfig,
) -> Result<ModelRef> {
    let resolved = config.resolve_provider(provider.as_str()).ok_or_else(|| {
        anyhow!(
            "unknown provider '{provider}' (built-ins: {}, or define [providers.{provider}])",
            BUILTIN_PROVIDERS.join(", ")
        )
    })?;
    model_for_resolved_provider_in(store, provider, &resolved)
}

/// [`model_for_provider`] for a provider that is already resolved (a caller
/// holding a [`crate::ResolvedProvider`] rather than the config it came from). One
/// implementation of the chain; this is it.
pub fn model_for_resolved_provider(
    provider: &ProviderName,
    resolved: &crate::ResolvedProvider,
) -> Result<ModelRef> {
    model_for_resolved_provider_in(&load_last_models(), provider, resolved)
}

/// [`model_for_resolved_provider`] against an explicit store — the pure core, so
/// the chain's rules are testable without the real `<XDG data>/hrdr/last_model.json`.
///
/// The store is deliberately a parameter rather than a global read: a test that
/// consults the developer's actual store is one that silently stops testing the
/// moment they use that provider (it would have to guard on "only assert when the
/// store happens to be empty"), and that guard passes green while asserting
/// nothing.
pub fn model_for_resolved_provider_in(
    store: &LastModels,
    provider: &ProviderName,
    resolved: &crate::ResolvedProvider,
) -> Result<ModelRef> {
    if let Some(r) = store.on(provider) {
        return Ok(r);
    }
    if let Some(model) = resolved.model.as_deref() {
        return ModelRef::new(provider.clone(), model).map_err(Into::into);
    }
    Err(anyhow!(
        "provider '{provider}' needs a model — pass --model '{provider}://<model>' \
         (or pick one with /model)"
    ))
}

/// Every model the user can pick, across their configured providers, with
/// friendly labels — the `/model` selector's list. Reads the models.dev catalog
/// synchronously from cache (no network); a provider the catalog doesn't cover
/// still contributes its configured model.
pub fn model_choices(config: &AgentConfig, active: Option<&str>) -> Vec<ModelChoice> {
    let providers = configured_providers(config, active);
    let catalog = hrdr_llm::catalog::load_cached();
    let live = live_models(&providers);
    let usage = load_model_usage();
    choices_from(&providers, catalog.as_deref(), &live, &usage)
}

/// What each provider was last seen serving, read from
/// [`crate::provider_catalog`]'s cache — synchronous, no network. A provider
/// with no entry is simply absent from the map, which `choices_from` reads as
/// "unknown, use the catalog", never as "serves nothing".
fn live_models(providers: &[ConfiguredProvider]) -> HashMap<String, Vec<String>> {
    providers
        .iter()
        .filter(|p| !p.is_acp)
        .filter_map(|p| {
            crate::provider_catalog::cached_models(&p.name).map(|ids| (p.name.clone(), ids))
        })
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelSource {
    AccountCatalog,
    /// The provider's own `/v1/models`, as of the last background refresh — the
    /// authority on what exists right now.
    ProviderListing,
    ModelsDev,
    Configured,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct AvailableModel {
    pub provider: String,
    pub model: String,
    pub label: String,
    pub source: ModelSource,
}

/// Discoverable configured/catalog models with provenance for agent introspection
/// and `hrdr models`.
///
/// Same two sources, same precedence and same anonymous narrowing as the `/model`
/// picker (`choices_from`) — this and the picker must not be able to disagree
/// about what is runnable, or `hrdr models` prints identities that `/model`
/// refuses to offer and the agent's `models` tool proposes ones that 401.
pub fn available_models(config: &AgentConfig, active: Option<&str>) -> Vec<AvailableModel> {
    let providers = configured_providers(config, active);
    let catalog = hrdr_llm::catalog::load_cached();
    let live = live_models(&providers);
    let mut rows = Vec::new();
    for provider in providers {
        let from_catalog = (!provider.is_acp)
            .then(|| {
                catalog
                    .as_ref()
                    .and_then(|c| hrdr_llm::catalog::provider_models(c, &provider.catalog_key))
            })
            .flatten();
        let runnable = |id: &str| {
            id != "default"
                && (!provider.free_only
                    || catalog.as_ref().is_some_and(|c| {
                        hrdr_llm::catalog::is_free_model(c, &provider.catalog_key, id)
                    }))
        };
        // The endpoint's own listing wins over models.dev for the same reason the
        // picker prefers it: it is the only source that is current.
        if let Some(ids) = live.get(&provider.name) {
            let labels: HashMap<&str, &str> = from_catalog
                .iter()
                .flat_map(|(_, m)| m.iter().map(|(id, n)| (id.as_str(), n.as_str())))
                .collect();
            rows.extend(ids.iter().filter(|id| runnable(id)).map(|id| {
                AvailableModel {
                    provider: provider.name.clone(),
                    model: id.clone(),
                    label: labels
                        .get(id.as_str())
                        .map_or_else(|| id.clone(), |n| (*n).to_string()),
                    source: ModelSource::ProviderListing,
                }
            }));
        } else if let Some((_, models)) = from_catalog {
            rows.extend(
                models
                    .into_iter()
                    .filter(|(id, _)| runnable(id))
                    .map(|(model, label)| AvailableModel {
                        provider: provider.name.clone(),
                        model,
                        label,
                        source: ModelSource::ModelsDev,
                    }),
            );
        } else if let Some(model) = provider.configured_model.filter(|m| runnable(m)) {
            rows.push(AvailableModel {
                provider: provider.name,
                label: model.clone(),
                model,
                source: ModelSource::Configured,
            });
        }
    }
    rows.sort_by(|a, b| (&a.provider, &a.model).cmp(&(&b.provider, &b.model)));
    rows.dedup_by(|a, b| a.provider == b.provider && a.model == b.model);
    // The active provider is always in `providers`, but its model may have no
    // row when the catalog is missing and the built-in provider carries no
    // configured model — a bare `[providers.openai]` entry, a keyless CI
    // runner.  Without a row, the `models` tool's `current: true` flag has
    // nothing to attach to.  Insert the session's actual model so the agent
    // can always identify the row it is running on.
    if let Some(active_provider) = active {
        let active_model = config.model.model();
        if !rows
            .iter()
            .any(|r| r.provider == active_provider && r.model == active_model)
        {
            rows.push(AvailableModel {
                provider: active_provider.to_string(),
                model: active_model.to_string(),
                label: active_model.to_string(),
                source: ModelSource::Configured,
            });
            rows.sort_by(|a, b| (&a.provider, &a.model).cmp(&(&b.provider, &b.model)));
        }
    }
    rows
}

/// The model ids hrdr knows **locally** that `provider` serves: the union of the
/// provider's own last-seen `/v1/models` listing ([`crate::provider_catalog`])
/// and the models.dev index for its catalog key, minus the
/// [`PLACEHOLDER_MODEL`](crate::PLACEHOLDER_MODEL).
///
/// A **union**, because this feeds a warning ([`preflight_model`]) and each source
/// is incomplete in the other's direction: models.dev carries ids a provider has
/// since retired, and a provider serves ids models.dev has never indexed (or
/// indexed this morning). Warning about a model that one of them knows about would
/// be crying wolf at exactly the id the user got right.
///
/// `None` means *unknowable from here*, which is a different thing from "serves
/// nothing": nothing cached from either source, the provider has no models.dev key
/// at all (`local`, a custom `[providers.*]`), or both come back empty. A caller
/// must read `None` as ignorance and say nothing — never as absence.
pub fn known_model_ids(catalog: Option<&Value>, provider: &ProviderName) -> Option<Vec<String>> {
    let from_catalog = provider
        .catalog_key()
        .zip(catalog)
        .and_then(|(key, c)| hrdr_llm::catalog::provider_models(c, key))
        .map(|(_, models)| models.into_iter().map(|(id, _)| id).collect::<Vec<_>>())
        .unwrap_or_default();
    let mut ids: Vec<String> =
        crate::provider_catalog::cached_models(provider.as_str()).unwrap_or_default();
    for id in from_catalog {
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    ids.retain(|id| id != crate::PLACEHOLDER_MODEL);
    (!ids.is_empty()).then_some(ids)
}

/// **Is this model even a model?** — the zero-network pre-flight run on every
/// identity hrdr adopts, so a typo is called out before the first request instead of
/// coming back as a provider error mid-turn.
///
/// `Some(notice)` in the one case a local catalog can actually judge: the provider's
/// model set IS known ([`known_model_ids`]) and this model is not in it. Deliberately
/// a **notice, not an error** — a proxy or gateway legitimately serves ids models.dev
/// has never indexed, and a model shipped this morning is in nobody's cache. Silence
/// everywhere else, because there is nothing to compare against.
pub fn preflight_model(
    catalog: Option<&Value>,
    provider: &ProviderName,
    model: &str,
) -> Option<String> {
    let ids = known_model_ids(catalog, provider)?;
    if ids.iter().any(|id| id == model) {
        return None;
    }
    let mut notice = format!(
        "⚠ model '{model}' isn't in provider '{provider}'s known catalog — \
         if this is a typo it will fail at the first request."
    );
    if let Some(closest) = closest_model(&ids, model) {
        notice.push_str(&format!(" Closest known: '{closest}'."));
    }
    Some(notice)
}

/// The known id most plausibly meant by `model`, in the order the guesses are worth
/// making:
///
/// 1. an id that **contains** what was typed — a truncated or half-typed name
///    (`gpt-5-min` → `gpt-5-mini`); the shortest such id wins, being the least padded.
/// 2. an id **contained by** what was typed — an id with something extra glued on;
///    the longest such id wins, since it explains the most of what was typed.
/// 3. the smallest edit distance, for a genuine misspelling (`sonet` → `sonnet`).
///
/// A "closest" match that shares almost nothing with what was typed is noise, not
/// help, so a distance over two thirds of the typed length suggests nothing at all.
fn closest_model<'a>(ids: &'a [String], model: &str) -> Option<&'a str> {
    let typed = model.to_lowercase();
    let extends = ids
        .iter()
        .filter(|id| id.to_lowercase().contains(&typed))
        .min_by_key(|id| (id.chars().count(), id.as_str()));
    if let Some(hit) = extends {
        return Some(hit.as_str());
    }
    let within = ids
        .iter()
        .filter(|id| typed.contains(&id.to_lowercase()))
        .max_by_key(|id| (id.chars().count(), id.as_str()));
    if let Some(hit) = within {
        return Some(hit.as_str());
    }
    let (best, distance) = ids
        .iter()
        .map(|id| (id.as_str(), edit_distance(&id.to_lowercase(), &typed)))
        .min_by_key(|(id, d)| (*d, *id))?;
    (distance * 3 <= typed.chars().count() * 2).then_some(best)
}

/// Levenshtein distance over `char`s, two rows at a time. Hand-rolled: a
/// suggestion in one warning string is not worth a dependency.
fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.is_empty() {
        return b.len();
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur: Vec<usize> = vec![0; b.len() + 1];
    for (i, ca) in a.iter().enumerate() {
        cur[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let substitute = prev[j] + usize::from(ca != cb);
            cur[j + 1] = substitute.min(prev[j + 1] + 1).min(cur[j] + 1);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

/// The per-row subsequence test against an already-joined, already-lowercased
/// haystack — what the pickers pay for when a choice's haystack is precomputed
/// once per picker open instead of per keystroke. Shared with the app-crate
/// picker filters, which precompute their own haystacks (see the `*_haystack`
/// builders in `hrdr-app`).
pub fn fuzzy_match_hay(q: &[char], haystack: &str) -> bool {
    let mut it = haystack.chars();
    q.iter().all(|&c| it.any(|h| h == c))
}

/// The shared shape of every picker's case-insensitive fuzzy filter: the
/// query's characters must appear in order somewhere within each haystack.
/// Returns the matching indices in their original order; an empty query
/// matches everything. The app-crate picker filters (`filter_effort_choices`,
/// `filter_themes`, …) all delegate here so one fix lands in one place.
pub fn fuzzy_filter(haystacks: &[String], query: &str) -> Vec<usize> {
    if query.trim().is_empty() {
        return (0..haystacks.len()).collect();
    }
    let q: Vec<char> = query.trim().to_lowercase().chars().collect();
    haystacks
        .iter()
        .enumerate()
        .filter_map(|(i, hay)| fuzzy_match_hay(&q, hay).then_some(i))
        .collect()
}

/// The lowercase haystack [`filter_model_choices`] matches against: the
/// space-joined `"model_label provider_label provider://model"`, precomputed
/// once per picker open so a keystroke's refilter never re-derives it.
///
/// The canonical `provider://model` id is part of the haystack because it is the
/// form the user is told the identity in everywhere else — the status bar, `hrdr
/// models`, `--model`. Filtering on the friendly labels alone meant typing the
/// thing you were looking at (`zen://kimi`) matched nothing. It is kept as ONE
/// part so the `://` separator survives the join and the id stays searchable as
/// typed.
pub fn model_choice_haystack(c: &ModelChoice) -> String {
    format!(
        "{} {} {}://{}",
        c.model_label, c.provider_label, c.provider, c.model
    )
    .to_lowercase()
}

/// Case-insensitive fuzzy filter over precomputed choice haystacks (built by
/// [`model_choice_haystack`]): the query's characters must appear in order
/// somewhere within the haystack. Returns the matching indices in their
/// original (sorted) order; an empty query matches everything. The haystacks
/// are a parallel array of the choices, so index `i` answers for choice `i`.
pub fn filter_model_choices(haystacks: &[String], query: &str) -> Vec<usize> {
    fuzzy_filter(haystacks, query)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    use crate::model_ref::r;

    /// The whole promise, tested the way it will be broken: a test that calls the real
    /// state-writing code with **no fixture, no harness, no helper** — exactly what a
    /// new contributor writes — and cannot reach the developer's files anyway.
    ///
    /// `record_last_model` rewrites `last_model.json`, the file this suite used to
    /// silently overwrite on the owner's machine. It still writes it. It just cannot
    /// write it anywhere but the sandbox `hrdr-test-support`'s ctor installed before
    /// `main` — no line in this test asks for that. The guard only keeps a sibling's
    /// `with_test_env` from swapping the root between the write and the reads below.
    #[test]
    fn a_test_that_asks_for_nothing_still_cannot_write_the_real_last_model_store() {
        let _roots = hrdr_test_support::hold_test_env();
        record_last_model(&r("zen://a-model-nobody-uses"));

        let path = last_model_path().expect("the store resolves to a path");
        assert!(path.exists(), "the write really happened");
        // It landed in the sandbox, and nowhere near the real home.
        hrdr_test_support::assert_sandboxed(&path);
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(written.contains("a-model-nobody-uses"));
    }

    fn catalog() -> Value {
        json!({
            "opencode": { "name": "OpenCode Zen", "models": {
                "claude-fable-5": { "name": "Claude Fable 5.0" },
                "gpt-5-6": { "name": "GPT-5.6" },
            }},
            "opencode-go": { "name": "OpenCode Go", "models": {
                "deepseek-v4-pro": { "name": "DeepSeek V4 Pro" },
            }},
        })
    }

    fn providers() -> Vec<ConfiguredProvider> {
        vec![
            ConfiguredProvider {
                name: "zen".into(),
                catalog_key: "opencode".into(),
                configured_model: None,
                free_only: false,
                is_acp: false,
            },
            ConfiguredProvider {
                name: "go".into(),
                catalog_key: "opencode-go".into(),
                configured_model: None,
                free_only: false,
                is_acp: false,
            },
        ]
    }

    #[test]
    fn choices_are_friendly_and_sorted_across_providers() {
        // With no usage recorded yet, the order is the model-name tie-break:
        // alphabetical by friendly model name across both providers.
        let out = choices_from(
            &providers(),
            Some(&catalog()),
            &HashMap::new(),
            &HashMap::new(),
        );
        let rows: Vec<(&str, &str, &str)> = out
            .iter()
            .map(|c| {
                (
                    c.model_label.as_str(),
                    c.provider_label.as_str(),
                    c.model.as_str(),
                )
            })
            .collect();
        assert_eq!(
            rows,
            vec![
                ("Claude Fable 5.0", "OpenCode Zen", "claude-fable-5"),
                ("DeepSeek V4 Pro", "OpenCode Go", "deepseek-v4-pro"),
                ("GPT-5.6", "OpenCode Zen", "gpt-5-6"),
            ]
        );
        // The switch targets are the app provider names, not the catalog keys.
        assert_eq!(out[0].provider, "zen");
        assert_eq!(out[1].provider, "go");
    }

    /// EXISTENCE comes from the provider, METADATA from the catalog.
    ///
    /// The bug this pins: models.dev is an index of the ecosystem and reliably
    /// behind. It listed 17 OpenCode Zen models the endpoint answers "Model … is
    /// not supported" for, and offered every one of them — while the ids Zen had
    /// actually just shipped were nowhere. A provider's own `/v1/models` settles
    /// what exists; the catalog keeps naming and pricing it.
    #[test]
    fn the_providers_own_listing_decides_what_exists_the_catalog_only_names_it() {
        let live = HashMap::from([(
            "zen".to_string(),
            // One id the catalog knows, one it has never heard of. The catalog's
            // `claude-fable-5` is absent: retired, so it must not be offered.
            vec!["gpt-5-6".to_string(), "brand-new-model".to_string()],
        )]);
        let out = choices_from(&providers(), Some(&catalog()), &live, &HashMap::new());
        let zen: Vec<(&str, &str)> = out
            .iter()
            .filter(|c| c.provider == "zen")
            .map(|c| (c.model.as_str(), c.model_label.as_str()))
            .collect();
        assert_eq!(
            zen,
            vec![
                ("brand-new-model", "brand-new-model"),
                ("gpt-5-6", "GPT-5.6"),
            ],
            "a live id the catalog knows keeps its friendly name; one it doesn't \
             is still offered, labelled with its id; a retired catalog id is gone"
        );
        // A provider with no live listing is untouched — "unknown" is not "empty".
        assert!(out.iter().any(|c| c.provider == "go"));
    }

    /// An anonymous provider is narrowed to its free models whichever source
    /// named them — a live id that the catalog prices above zero still 401s.
    #[test]
    fn an_anonymous_providers_live_listing_is_still_narrowed_to_the_free_models() {
        let catalog = json!({
            "opencode": { "name": "OpenCode Zen", "models": {
                "free-one": { "name": "Free One", "cost": { "input": 0, "output": 0 } },
                "priced": { "name": "Priced", "cost": { "input": 1, "output": 2 } },
            }},
        });
        let ps = vec![ConfiguredProvider {
            name: "zen".into(),
            catalog_key: "opencode".into(),
            configured_model: None,
            free_only: true,
            is_acp: false,
        }];
        let live = HashMap::from([(
            "zen".to_string(),
            vec![
                "free-one".to_string(),
                "priced".to_string(),
                "uncatalogued".to_string(),
            ],
        )]);
        let out = choices_from(&ps, Some(&catalog), &live, &HashMap::new());
        let ids: Vec<&str> = out.iter().map(|c| c.model.as_str()).collect();
        assert_eq!(
            ids,
            vec!["free-one"],
            "priced is unrunnable anonymously, and an uncatalogued id has no \
             known price — unknown is not free"
        );
        // The same provider WITH a credential offers all three.
        let keyed = vec![ConfiguredProvider {
            free_only: false,
            ..ConfiguredProvider {
                name: "zen".into(),
                catalog_key: "opencode".into(),
                configured_model: None,
                free_only: true,
                is_acp: false,
            }
        }];
        assert_eq!(
            choices_from(&keyed, Some(&catalog), &live, &HashMap::new()).len(),
            3
        );
    }

    #[test]
    fn usage_orders_the_list_most_used_first_then_by_name() {
        // GPT is used twice, DeepSeek once, Claude never.
        let usage = HashMap::from([
            (usage_key("zen", "gpt-5-6"), 2),
            (usage_key("go", "deepseek-v4-pro"), 1),
        ]);
        let out = choices_from(&providers(), Some(&catalog()), &HashMap::new(), &usage);
        let order: Vec<&str> = out.iter().map(|c| c.model.as_str()).collect();
        assert_eq!(order, vec!["gpt-5-6", "deepseek-v4-pro", "claude-fable-5"]);

        // A tie in usage falls back to the model name: give both the same count.
        let tied = HashMap::from([
            (usage_key("zen", "gpt-5-6"), 1),
            (usage_key("go", "deepseek-v4-pro"), 1),
            (usage_key("zen", "claude-fable-5"), 1),
        ]);
        let out = choices_from(&providers(), Some(&catalog()), &HashMap::new(), &tied);
        let order: Vec<&str> = out.iter().map(|c| c.model.as_str()).collect();
        assert_eq!(order, vec!["claude-fable-5", "deepseek-v4-pro", "gpt-5-6"]);
    }

    #[test]
    fn chatgpt_rows_merge_in_one_total_order_carrying_context_windows() {
        use crate::ChatGptModel;
        let cg = vec![
            ChatGptModel {
                slug: "z-model".into(),
                label: "z".into(),
                context_window: Some(400_000),
                ..ChatGptModel::default()
            },
            ChatGptModel {
                slug: "a-model".into(),
                label: "a".into(),
                context_window: Some(272_000),
                ..ChatGptModel::default()
            },
        ];
        let mut choices = chatgpt_model_choices(&cg);
        // A non-ChatGPT row whose label sorts BETWEEN the two ChatGPT rows.
        choices.push(ModelChoice {
            provider: "zen".into(),
            model: "m".into(),
            provider_label: "OpenCode Zen".into(),
            model_label: "m".into(),
            context_window: None,
        });
        // All usage zero → a single label order (no ChatGPT special-casing that
        // would let two ChatGPT rows straddle the middle row).
        sort_choices(&mut choices, &HashMap::new());
        let order: Vec<&str> = choices.iter().map(|c| c.model_label.as_str()).collect();
        assert_eq!(order, vec!["a", "m", "z"]);

        let a = choices.iter().find(|c| c.model == "a-model").unwrap();
        assert_eq!(a.context_window, Some(272_000));
        // The CANONICAL provider — the name every other row carries, and the one
        // `ModelRef` folds `chatgpt`/`codex` onto. Only the LABEL says "ChatGPT".
        assert_eq!(a.provider, "openai");
        assert_eq!(a.provider_label, "ChatGPT");
    }

    #[test]
    fn hidden_chatgpt_rows_are_not_picker_choices() {
        use crate::ChatGptModel;
        let models = vec![
            ChatGptModel {
                slug: "visible".into(),
                label: "Visible".into(),
                ..Default::default()
            },
            ChatGptModel {
                slug: "hidden-astra".into(),
                label: "Hidden Astra".into(),
                use_responses_lite: true,
                picker_visible: false,
                ..Default::default()
            },
        ];
        let choices = chatgpt_model_choices(&models);
        assert_eq!(choices.len(), 1);
        assert_eq!(choices[0].model, "visible");
        assert!(
            models[1].use_responses_lite,
            "hidden metadata remains usable explicitly"
        );
    }

    #[test]
    fn chatgpt_equal_label_ties_keep_upstream_server_order() {
        use crate::ChatGptModel;
        // Two rows sharing a label: the stable sort must preserve their inserted
        // (server) order — first-in stays first.
        let cg = vec![
            ChatGptModel {
                slug: "server-first".into(),
                label: "dup".into(),
                context_window: None,
                ..ChatGptModel::default()
            },
            ChatGptModel {
                slug: "server-second".into(),
                label: "dup".into(),
                context_window: None,
                ..ChatGptModel::default()
            },
        ];
        let mut choices = chatgpt_model_choices(&cg);
        sort_choices(&mut choices, &HashMap::new());
        let slugs: Vec<&str> = choices.iter().map(|c| c.model.as_str()).collect();
        assert_eq!(slugs, vec!["server-first", "server-second"]);
    }

    #[test]
    fn merge_replaces_existing_chatgpt_rows_and_leaves_others() {
        use crate::ChatGptModel;
        let base = vec![
            ModelChoice {
                provider: "chatgpt".into(),
                model: "stale".into(),
                provider_label: "ChatGPT".into(),
                model_label: "stale".into(),
                context_window: None,
            },
            ModelChoice {
                provider: "zen".into(),
                model: "keep".into(),
                provider_label: "OpenCode Zen".into(),
                model_label: "keep".into(),
                context_window: None,
            },
        ];
        let cg = vec![ChatGptModel {
            slug: "fresh".into(),
            label: "fresh".into(),
            context_window: Some(1),
            ..ChatGptModel::default()
        }];
        let out = merge_chatgpt_choices(base, &cg, &HashMap::new());
        let chatgpt: Vec<&str> = out
            .iter()
            .filter(|c| ProviderName::new(&c.provider) == ProviderName::new("chatgpt"))
            .map(|c| c.model.as_str())
            .collect();
        assert_eq!(chatgpt, vec!["fresh"], "stale chatgpt rows replaced");
        assert!(
            out.iter().any(|c| c.provider == "zen" && c.model == "keep"),
            "other providers untouched"
        );
    }

    /// The merge supersedes a base row under EVERY spelling of the provider —
    /// above all the canonical one.
    ///
    /// The regression: `configured_providers` canonicalizes, so the only name a
    /// base row can actually carry is `openai`. The filter asked
    /// `is_chatgpt_provider_name`, whose list is `chatgpt`/`codex`/`openai-oauth`
    /// — every spelling *except* the one that occurs. So the authenticated rows
    /// were added beside the base rows instead of replacing them, and the picker
    /// showed each entitled model twice: once as `openai://<slug>` with no
    /// context window, once as the live row. The old test looped over five
    /// aliases and omitted `openai`, so it asserted the property only for names
    /// that can never appear.
    #[test]
    fn merge_replaces_chatgpt_rows_spelled_with_any_alias() {
        use crate::ChatGptModel;
        // A base row carries the provider name as the user spelled it in config —
        // or, from the picker, the canonical name it folds onto.
        for alias in [
            "openai",
            "chatgpt",
            "codex",
            "openai-oauth",
            "ChatGPT",
            "CODEX",
            "OpenAI",
        ] {
            let base = vec![ModelChoice {
                provider: alias.into(),
                model: "stale".into(),
                provider_label: "ChatGPT".into(),
                model_label: "stale".into(),
                context_window: None,
            }];
            let cg = vec![ChatGptModel {
                slug: "fresh".into(),
                label: "fresh".into(),
                context_window: Some(400_000),
                ..ChatGptModel::default()
            }];
            let out = merge_chatgpt_choices(base, &cg, &HashMap::new());
            assert_eq!(
                out.len(),
                1,
                "{alias}: stale row must be replaced, not duplicated"
            );
            assert_eq!(out[0].model, "fresh");
            assert_eq!(out[0].context_window, Some(400_000));
        }
    }

    #[test]
    fn a_provider_without_a_catalog_entry_offers_its_configured_model() {
        let ps = vec![ConfiguredProvider {
            name: "mylocal".into(),
            catalog_key: "mylocal".into(),
            configured_model: Some("Qwen3-30B".into()),
            free_only: false,
            is_acp: false,
        }];
        let out = choices_from(&ps, Some(&catalog()), &HashMap::new(), &HashMap::new());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].provider, "mylocal");
        assert_eq!(out[0].model, "Qwen3-30B");
        assert_eq!(out[0].provider_label, "Mylocal"); // prettified fallback
        assert_eq!(out[0].model_label, "Qwen3-30B");
    }

    /// The picker's rows name providers CANONICALLY — `[providers.anthropic]` offers
    /// rows on `claude`.
    ///
    /// The row's name is used twice on a pick: once to resolve the provider (the auth
    /// gate, `host.resolve_provider`) and once to build the identity (`ModelRef::new`,
    /// which FOLDS it). An alias-spelled row made those two disagree — one endpoint
    /// validated, another talked to. Canonical rows leave nothing to disagree about.
    #[test]
    fn picker_rows_name_providers_canonically() {
        let mut cfg = crate::AgentConfig::default();
        cfg.providers.insert(
            "anthropic".to_string(),
            crate::ProviderConfig {
                base_url: "http://localhost:9999/v1".to_string(),
                api_key: Some("k".to_string()),
                model: Some("claude-x".to_string()),
                ..Default::default()
            },
        );
        let ps = configured_providers(&cfg, None);
        let claude = ps
            .iter()
            .find(|p| p.name == "claude")
            .expect("the entry is offered under the name it folds onto");
        assert_eq!(
            claude.catalog_key, "anthropic",
            "…and windows/labels via models.dev's key"
        );
        assert_eq!(claude.configured_model.as_deref(), Some("claude-x"));
        assert!(
            !ps.iter().any(|p| p.name == "anthropic"),
            "no row carries a name `ModelRef` would fold away underneath it"
        );
        // Both spellings resolve to that one entry, so the pick and the auth gate agree.
        for name in ["claude", "anthropic"] {
            assert_eq!(
                cfg.resolve_provider(name).map(|p| p.base_url),
                Some("http://localhost:9999/v1".to_string()),
                "{name}"
            );
        }
    }

    #[test]
    fn a_keyless_provider_without_a_model_offers_the_server_default() {
        // `local` has no catalog entry and no configured model; it still shows
        // up as a pickable "default" (the server's own pick) entry.
        let ps = vec![ConfiguredProvider {
            name: "local".into(),
            catalog_key: "local".into(),
            configured_model: None,
            free_only: false,
            is_acp: false,
        }];
        let out = choices_from(&ps, Some(&catalog()), &HashMap::new(), &HashMap::new());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].provider, "local");
        assert_eq!(out[0].model, "default");
        assert_eq!(out[0].provider_label, "Local");
        assert_eq!(out[0].model_label, "default");
    }

    #[test]
    fn filter_matches_model_and_provider_case_insensitively() {
        let out = choices_from(
            &providers(),
            Some(&catalog()),
            &HashMap::new(),
            &HashMap::new(),
        );
        let hay = out.iter().map(model_choice_haystack).collect::<Vec<_>>();
        let hits = |q: &str| filter_model_choices(&hay, q);
        // Matches on the model name.
        let deepseek = hits("deepseek");
        assert_eq!(deepseek.len(), 1);
        assert_eq!(out[deepseek[0]].model, "deepseek-v4-pro");
        // Matches on the provider name (case-insensitive) — both Zen models.
        let zen = hits("zen");
        assert_eq!(zen.len(), 2);
        // Fuzzy subsequence across the combined text.
        let fuzzy = hits("fable zen");
        assert_eq!(fuzzy.len(), 1);
        assert_eq!(out[fuzzy[0]].model, "claude-fable-5");
        // Empty query matches everything.
        assert_eq!(hits("  ").len(), out.len());
        // No match.
        assert!(hits("zzzzz").is_empty());

        // The CANONICAL identity is filterable too — the form the status bar,
        // `hrdr models` and `--model` all speak. Typing what you are looking at
        // used to match nothing, because only the friendly labels were searched
        // and neither carries a `://` or the raw model id.
        let by_id = hits("zen://gpt-5-6");
        assert_eq!(by_id.len(), 1);
        assert_eq!(out[by_id[0]].model, "gpt-5-6");
        // The filter is a fuzzy SUBSEQUENCE, so a bare `go://` legitimately also
        // matches rows whose text merely contains those characters in order —
        // the point here is only that the identity is searchable at all.
        assert!(hits("go://deepseek").len() == 1);
        // And the raw id, which no friendly label contains.
        assert_eq!(hits("claude-fable-5").len(), 1);
    }

    /// The store keeps a model PER PROVIDER, because that is the only honest answer
    /// to "you named a provider but no model". A half-written pair is not an
    /// identity and is dropped rather than fabricated.
    #[test]
    fn last_model_parses_the_per_provider_map() {
        let store = parse_last_model(&json!({
            "last": "openai://gpt-5.5",
            "by_provider": {
                "openai": "gpt-5.5",
                // Folded onto the canonical name on the way in, so a lookup for
                // `claude` finds a file written as `anthropic`.
                "anthropic": "sonnet",
                // Not identities: dropped, never half-stored.
                "zen": "",
                "": "grok-code",
            },
        }));
        assert_eq!(store.last, Some(r("openai://gpt-5.5")));
        assert_eq!(
            store.on(&ProviderName::new("openai")),
            Some(r("openai://gpt-5.5"))
        );
        assert_eq!(
            store.on(&ProviderName::new("claude")),
            Some(r("claude://sonnet"))
        );
        assert_eq!(store.on(&ProviderName::new("zen")), None);
        assert_eq!(store.by_provider.len(), 2);

        // A `last` that isn't a complete identity is not one.
        assert_eq!(parse_last_model(&json!({"last": "gpt-5.5"})).last, None);
        assert_eq!(parse_last_model(&json!({})), LastModels::default());
    }

    /// Recording an identity touches ITS provider's entry and no other — a store
    /// that dropped the rest would make the per-provider fallback useless after one
    /// switch.
    #[test]
    fn recording_a_model_leaves_the_other_providers_alone() {
        let mut store = parse_last_model(&json!({
            "last": "zen://grok-code",
            "by_provider": {"zen": "grok-code", "openai": "gpt-5.5"},
        }));
        store.record(&r("claude://opus-4-8"));
        assert_eq!(store.last, Some(r("claude://opus-4-8")));
        assert_eq!(
            store.on(&ProviderName::new("claude")),
            Some(r("claude://opus-4-8"))
        );
        assert_eq!(
            store.on(&ProviderName::new("zen")),
            Some(r("zen://grok-code"))
        );
        assert_eq!(
            store.on(&ProviderName::new("openai")),
            Some(r("openai://gpt-5.5"))
        );
        // Round-trips through the file shape.
        assert_eq!(parse_last_model(&store.to_json()), store);
    }

    /// The fallback chain for a provider-only switch: the model last used THERE,
    /// else one the provider declares, else an actionable error — and never the
    /// model you were running on somewhere else.
    #[test]
    fn model_for_a_provider_falls_back_and_never_carries_the_old_model_over() {
        // Driven against an EXPLICIT store, never the developer's real
        // `<XDG data>/hrdr/last_model.json`. A test that reads the real store has to
        // guard every assertion with "…only if the store happens to be empty", which
        // passes green while asserting nothing the moment you actually use that
        // provider. Injecting the store lets every branch be asserted outright.
        let empty = LastModels::default();
        let zen = builtin_provider("zen").unwrap();
        // `chatgpt`/`codex` fold onto the merged built-in `openai`.
        let openai = builtin_provider("openai").unwrap();

        // (1) The model last used ON THAT PROVIDER wins. The OAuth/Codex spellings
        //     fold onto `openai`, so a `chatgpt://` pick is remembered for `openai`.
        let mut remembered = LastModels::default();
        remembered.record(&r("zen://kimi-k2"));
        remembered.record(&r("chatgpt://gpt-5.6-sol"));
        assert_eq!(
            model_for_resolved_provider_in(&remembered, &ProviderName::new("zen"), &zen).unwrap(),
            r("zen://kimi-k2"),
        );
        assert_eq!(
            model_for_resolved_provider_in(&remembered, &ProviderName::new("codex"), &openai)
                .unwrap(),
            r("openai://gpt-5.6-sol"),
            "what you last used there wins, and the alias folds to `openai`",
        );

        // (2) No built-in declares a model of its own any more — the merged `openai`
        //     included (its Codex default lives in `CHATGPT_DEFAULT_MODEL`, not the
        //     preset). With nothing remembered, resolution falls through to (3).
        assert!(openai.model.is_none());

        // (3) Nothing remembered and none declared → an ERROR naming the flag that
        //     settles it. Emphatically NOT whatever model the caller was using
        //     elsewhere: the old model silently following you onto a new provider is
        //     the exact bug this whole refactor exists to kill.
        assert!(zen.model.is_none());
        let err = model_for_resolved_provider_in(&empty, &ProviderName::new("zen"), &zen)
            .unwrap_err()
            .to_string();
        assert!(err.contains("provider 'zen' needs a model"), "{err}");
        assert!(err.contains("--model 'zen://<model>'"), "{err}");
    }

    /// The models.dev index as cached, keyed the way models.dev keys it
    /// (`anthropic`, not hrdr's `claude`).
    fn dev_catalog() -> Value {
        json!({
            "anthropic": { "models": {
                "claude-sonnet-4-5": { "name": "Claude Sonnet 4.5" },
                "claude-opus-4-8": { "name": "Claude Opus 4.8" },
            }},
            "openai": { "models": {
                "gpt-5": { "name": "GPT-5" },
                "gpt-5-mini": { "name": "GPT-5 mini" },
            }},
        })
    }

    /// A typo on a provider whose model set we hold is called out **and the id the
    /// user probably meant is named** — the whole point: "isn't in the catalog" alone
    /// leaves them to guess the spelling a second time.
    #[test]
    fn a_typod_model_on_a_known_provider_is_flagged_with_the_closest_id() {
        let catalog = dev_catalog();
        let claude = ProviderName::new("claude");
        let notice = preflight_model(Some(&catalog), &claude, "claude-sonet-4-5")
            .expect("a known provider's known model set can judge this");
        assert!(
            notice.contains("model 'claude-sonet-4-5' isn't in provider 'claude's known catalog"),
            "{notice}"
        );
        assert!(
            notice.contains("it will fail at the first request"),
            "it says what happens next: {notice}"
        );
        assert!(
            notice.contains("Closest known: 'claude-sonnet-4-5'."),
            "and names the spelling that works: {notice}"
        );

        // A partial id the user half-remembered: containment beats edit distance,
        // and the shortest containing id wins.
        let openai = ProviderName::new("openai");
        let notice = preflight_model(Some(&catalog), &openai, "gpt-5-min").unwrap();
        assert!(notice.contains("Closest known: 'gpt-5-mini'."), "{notice}");

        // Nothing recognizable → no suggestion at all. A "closest" match that shares
        // almost nothing with what was typed is noise dressed as help.
        let notice = preflight_model(Some(&catalog), &openai, "zzzzzzzzzzzz").unwrap();
        assert!(!notice.contains("Closest known"), "{notice}");
    }

    /// Silence is the default: the model is real, or nothing local can judge it.
    #[test]
    fn the_preflight_says_nothing_it_cannot_know() {
        let catalog = dev_catalog();
        // (1) The model IS in the catalog.
        assert_eq!(
            preflight_model(
                Some(&catalog),
                &ProviderName::new("claude"),
                "claude-opus-4-8"
            ),
            None
        );
        // …and the provider is matched through its CATALOG key, so an alias spelling
        // reaches the same model set rather than falling into "unknown provider".
        assert_eq!(
            preflight_model(
                Some(&catalog),
                &ProviderName::new("anthropic"),
                "claude-opus-4-8"
            ),
            None
        );
        // (2) A provider with no models.dev key (`local`, a custom `[providers.*]`)
        //     and one this index simply doesn't carry: no model set, no opinion.
        for provider in ["local", "mygateway", "openrouter"] {
            assert_eq!(
                preflight_model(Some(&catalog), &ProviderName::new(provider), "whatever-v9"),
                None,
                "{provider}"
            );
        }
        // (3) No cached catalog at all → nothing to say about anyone.
        assert_eq!(
            preflight_model(None, &ProviderName::new("claude"), "claude-sonet-4-5"),
            None
        );
        // An empty model set is a fact about the index, not about the model.
        let empty = json!({ "anthropic": { "models": {} } });
        assert_eq!(
            known_model_ids(Some(&empty), &ProviderName::new("claude")),
            None
        );
    }

    #[test]
    fn edit_distance_counts_single_character_edits() {
        assert_eq!(edit_distance("", ""), 0);
        assert_eq!(edit_distance("", "abc"), 3);
        assert_eq!(edit_distance("abc", ""), 3);
        assert_eq!(edit_distance("abc", "abc"), 0);
        assert_eq!(edit_distance("sonnet", "sonet"), 1); // deletion
        assert_eq!(edit_distance("sonnet", "sonnett"), 1); // insertion
        assert_eq!(edit_distance("sonnet", "sonnat"), 1); // substitution
        assert_eq!(edit_distance("kitten", "sitting"), 3);
    }

    #[test]
    fn builtin_catalog_keys_map_the_presets() {
        assert_eq!(builtin_catalog_key("zen"), Some("opencode"));
        assert_eq!(builtin_catalog_key("go"), Some("opencode-go"));
        assert_eq!(builtin_catalog_key("claude"), Some("anthropic"));
        assert_eq!(builtin_catalog_key("deepseek"), Some("deepseek"));
        assert_eq!(builtin_catalog_key("OpenAI"), Some("openai")); // case-insensitive
        assert_eq!(builtin_catalog_key("command-code"), Some("commandcode"));
        assert_eq!(builtin_catalog_key("Command-Code"), Some("commandcode"));
        assert_eq!(builtin_catalog_key("local"), None);
        assert_eq!(builtin_catalog_key("mycustom"), None);
    }

    #[test]
    fn acp_model_choices_formats_provider_prefixed_labels_and_merges() {
        let acp_models = vec![
            crate::acp::AcpModelInfo {
                model_id: "gemini-4-neon-high".to_string(),
                name: "Gemini 4 Neon (High)".to_string(),
                description: None,
            },
            crate::acp::AcpModelInfo {
                model_id: "bare-id".to_string(),
                name: String::new(),
                description: None,
            },
        ];
        let rows = acp_model_choices("agy", &acp_models);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].provider, "agy");
        assert_eq!(rows[0].model, "gemini-4-neon-high");
        assert_eq!(
            rows[0].model_label,
            "agy://gemini-4-neon-high — Gemini 4 Neon (High)"
        );
        assert_eq!(rows[0].provider_label, "Agy (ACP)");
        assert_eq!(rows[1].model_label, "agy://bare-id");

        let base = vec![
            ModelChoice {
                provider: "agy".to_string(),
                model: "default".to_string(),
                provider_label: "Agy".to_string(),
                model_label: "default".to_string(),
                context_window: None,
            },
            ModelChoice {
                provider: "local".to_string(),
                model: "default".to_string(),
                provider_label: "Local".to_string(),
                model_label: "default".to_string(),
                context_window: None,
            },
        ];
        let merged = merge_acp_choices(base, &[("agy".to_string(), acp_models)], &HashMap::new());
        assert_eq!(merged.len(), 3, "replaces stale agy row and keeps local");
        assert!(merged.iter().any(|c| c.provider == "local"));
        assert!(
            merged
                .iter()
                .any(|c| c.provider == "agy" && c.model == "gemini-4-neon-high")
        );
        assert!(
            !merged
                .iter()
                .any(|c| c.provider == "agy" && c.model == "default"),
            "placeholder agy row was superseded"
        );
    }

    #[test]
    fn acp_provider_shadowing_http_builtin_skips_models_dev_and_live_http_rows() {
        let ps = vec![ConfiguredProvider {
            name: "zen".into(),
            catalog_key: "opencode".into(),
            configured_model: None,
            free_only: false,
            is_acp: true,
        }];
        let live = HashMap::from([("zen".to_string(), vec!["stale-http-model".to_string()])]);
        let out = choices_from(&ps, Some(&catalog()), &live, &HashMap::new());
        assert_eq!(out.len(), 1, "only fallback row, no HTTP catalog rows");
        assert_eq!(out[0].model, "default");
    }

    /// A preset override only changes a preset's billing, so it offers no row
    /// of its own: an uninstalled preset stays out of the picker.
    #[test]
    fn a_preset_override_offers_no_provider_row() {
        let mut cfg = crate::AgentConfig::default();
        cfg.providers.insert(
            "claude-acp".to_string(),
            crate::ProviderConfig {
                billing: Some(crate::acp::AcpBilling::Metered),
                ..Default::default()
            },
        );
        let ps = configured_providers(&cfg, None);
        assert!(
            !ps.iter().any(|p| p.name == "claude-acp"),
            "{:?}",
            ps.iter().map(|p| &p.name).collect::<Vec<_>>()
        );
    }
}
