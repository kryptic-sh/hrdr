//! What each provider **actually serves right now**, cached on disk so the
//! `/model` picker can read it synchronously.
//!
//! The picker's other source, models.dev, is a third party's index of the whole
//! ecosystem: excellent for friendly names, context windows and prices, and
//! reliably behind. At the time of writing it listed 24 free OpenCode Zen models
//! of which only 7 were still being served, and named several that answer "Model
//! … is not supported". A provider's own `GET /v1/models` is the authority on
//! *existence*; the catalog stays the authority on *metadata*. This module keeps
//! the first one, and [`crate::model_choices`] joins them.
//!
//! Two properties the design turns on:
//!
//! * **Reads never fetch.** The picker builds its list on a keypress. Every
//!   lookup here is a file read; the network lives in [`refresh_all`] (spawned
//!   once by [`Agent::new`](crate::Agent)), [`refresh_providers`] (spawned when
//!   the `/model` picker opens) and [`refresh_provider`] (spawned after a
//!   login), all in the background.
//! * **Per-provider files, freshness from the mtime.** One file per provider
//!   under `<XDG cache>/hrdr/providers/`, so a provider that is slow, down or
//!   newly-authenticated neither blocks nor invalidates any other, and no
//!   timestamp has to be written into (or trusted from) the content.
//!
//! `HRDR_DISABLE_MODELS_FETCH` suppresses the network here exactly as it does
//! for models.dev — the whole test suite runs under it.
//!
//! The exception to all of the above is [`list_provider_models`]: a direct fetch
//! the caller awaits, which neither reads nor writes these files (a ChatGPT
//! login goes through that account catalog's own cache) and does not check the
//! variable.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{
    AtomicU64,
    Ordering,
};
use std::sync::{
    LazyLock,
    Mutex,
};
use std::time::Duration;

use anyhow::Result;
use hrdr_llm::Client;

use crate::model_ref::ModelRef;
use crate::{
    AgentConfig,
    BUILTIN_PROVIDERS,
    ProviderAuthState,
    ResolvedModel,
    builtin_provider,
    chatgpt_model_catalog,
    coordinated_oauth_access,
    provider_auth_state,
};

/// How old a provider's model list may be before it is refetched. Short enough
/// that a model a provider retired or added shows up in `/model` without a
/// restart: opening the picker refreshes stale lists in the background.
const PROVIDER_MODELS_TTL: Duration = Duration::from_secs(5 * 60);

/// Give up on a slow provider rather than leave a background task pending for
/// the life of the session.
const LIST_TIMEOUT: Duration = Duration::from_secs(15);

/// A provider name folded onto its canonical form (`opencode` → `zen`), the
/// name every cache file, waiter key and resolve call must use.
fn canonical_provider(provider: &str) -> String {
    crate::ProviderName::new(provider).as_str().to_string()
}

/// The cache file for `provider`, `<XDG cache>/hrdr/providers/<name>.json`.
///
/// The provider name is canonicalized first (`opencode` and `zen` share one
/// file, the one the picker reads under its canonical provider name). The name
/// is slugged (`[a-z0-9._-]`, everything else `_`) because a provider name is
/// user-supplied — a `[providers."a/b"]` entry must not be able to name a path
/// outside the directory. Collisions between two slugged names are possible and
/// harmless: this is a cache, and the loser simply refetches.
fn cache_path(provider: &str) -> Option<PathBuf> {
    let provider = canonical_provider(provider);
    let slug: String = provider
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    if slug.is_empty() || slug.chars().all(|c| c == '.') {
        return None;
    }
    Some(
        hjkl_xdg::cache_dir("hrdr")
            .ok()?
            .join("providers")
            .join(format!("{slug}.json")),
    )
}

/// The model ids `provider` was last seen serving, from the cache — no network,
/// no `await`.
///
/// `None` means **unknown** (never fetched, unreadable, or the provider has no
/// listing endpoint), which a caller must not confuse with "serves nothing": the
/// picker falls back to the models.dev catalog for those, rather than showing an
/// empty provider. A cache older than `PROVIDER_MODELS_TTL` is still served —
/// a stale list beats none, and [`refresh_providers`] is already replacing it.
pub fn cached_models(provider: &str) -> Option<Vec<String>> {
    let path = cache_path(provider)?;
    let ids: Vec<String> = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    (!ids.is_empty()).then_some(ids)
}

/// Every provider this machine is set up to talk to: each built-in whose auth
/// state is anything but `Missing`, plus every `[providers.*]` the user defined.
///
/// Deliberately NOT "the provider in use". The whole point of the refresh is
/// that opening `/model` offers real, current models for every provider you
/// could switch to — the list used to be right only for the one you were on.
fn refreshable_providers(config: &AgentConfig) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    let mut push = |name: String| {
        if !names.contains(&name) {
            names.push(name);
        }
    };
    for name in BUILTIN_PROVIDERS {
        if let Some(p) = builtin_provider(name)
            && provider_auth_state(name, &p, None, None) != ProviderAuthState::Missing
        {
            push((*name).to_string());
        }
    }
    for (name, c) in &config.providers {
        if c.protocol(name) == crate::ProviderProtocol::Openai {
            push(canonical_provider(name));
        }
    }
    names
}

/// Refresh everything the `/model` picker reads: the models.dev catalog, then
/// every reachable provider's own model list, concurrently, skipping the ones
/// whose cache is still fresh.
///
/// models.dev comes first and unconditionally — it is a public index, needs no
/// credential, and is the one list that must land for a user who has logged in to
/// nothing (it is also where the provider listings get their friendly names).
/// Only the per-provider fetches depend on auth.
///
/// Best-effort and silent throughout: [`Agent::new`](crate::Agent) spawns this
/// and never awaits it, and a provider that is down, rate-limited or
/// misconfigured must cost the session nothing but a stale row in a picker.
pub async fn refresh_all(config: AgentConfig) {
    hrdr_llm::catalog::warm().await;
    refresh_providers(&config).await;
}

/// Refresh only the providers whose cached model lists are stale or missing,
/// without re-reading the models.dev catalog. Best-effort and silent like
/// [`refresh_all`]; the `/model` picker spawns this so a list that went stale
/// while the session ran is re-fetched in the background.
///
/// A provider that rejects its credential gets a detached retry waiting for the
/// credential store to change.
pub async fn refresh_providers(config: &AgentConfig) {
    if std::env::var_os("HRDR_DISABLE_MODELS_FETCH").is_some() {
        return;
    }
    let mut tasks = Vec::new();
    for name in refreshable_providers(config) {
        let config: AgentConfig = (*config).clone();
        tasks.push(tokio::spawn(async move {
            refresh_one(&config, &name).await;
        }));
    }
    for t in tasks {
        let _ = t.await;
    }
}

/// Force-refresh one provider's model list now, ignoring the freshness window.
/// Used after a login or key replacement, and by the internal auth-retry loop.
pub async fn refresh_provider(config: &AgentConfig, provider: &str) {
    if std::env::var_os("HRDR_DISABLE_MODELS_FETCH").is_some() {
        return;
    }
    let provider = canonical_provider(provider);
    if let RefreshOutcome::AuthFailed { epoch } =
        refresh_provider_inner(config, &provider, true).await
    {
        schedule_auth_retry((*config).clone(), provider, epoch);
    }
}

/// Whether the generic provider-list cache may suppress this refresh. Codex
/// OAuth has its own account catalog with its own freshness window, so its
/// generic cache must never prevent reaching that catalog's freshness decision.
fn should_refresh_provider_cache(generic_cache_fresh: bool, uses_account_catalog: bool) -> bool {
    uses_account_catalog || !generic_cache_fresh
}

fn uses_account_catalog(config: &AgentConfig, provider: &str) -> bool {
    let Ok(placeholder) =
        ModelRef::new(crate::ProviderName::new(provider), crate::PLACEHOLDER_MODEL)
    else {
        return false;
    };
    crate::resolve(&placeholder, config, None)
        .ok()
        .map(crate::oauth_derived)
        .is_some_and(|resolved| resolved.is_codex_oauth())
}

/// Whether one provider refresh still has retrying left in it, or failed with
/// a credential the provider rejected.
enum RefreshOutcome {
    /// Refreshed, skipped as fresh, or failed in a way a new key cannot fix.
    Done,
    /// The provider rejected the credential (401/403); a replaced credential
    /// may succeed. Carries the generation captured before the failed request.
    AuthFailed { epoch: u64 },
}

/// Result of fetching a provider's model list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ListFailure {
    /// HTTP 401/403 — the credential was rejected.
    Auth,
    /// Network error, timeout, 5xx, unknown provider, …
    Other,
}

/// Whether an HTTP status is a credential rejection.
fn is_auth_failure_status(status: u16) -> bool {
    status == 401 || status == 403
}

/// Classify a provider-list error: a typed `ChatError` carrying 401/403 is an
/// auth failure; anything else is not.
fn list_failure(err: &anyhow::Error) -> ListFailure {
    let rejected_credential = err
        .downcast_ref::<hrdr_llm::ChatError>()
        .and_then(|e| e.status)
        .is_some_and(is_auth_failure_status);
    if rejected_credential {
        ListFailure::Auth
    } else {
        ListFailure::Other
    }
}

/// Map the Codex account catalog's credential-rejection flag to a provider-list
/// failure.
fn codex_catalog_failure(credential_rejected: bool) -> Option<ListFailure> {
    credential_rejected.then_some(ListFailure::Auth)
}

/// One provider's waiter entry: `owner` identifies the single task that owns
/// it, while `generation` is bumped when a repeated auth failure re-arms that
/// same waiter (never a new task).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RetryWaiter {
    owner: u64,
    generation: u64,
}

/// What the owning waiter task should do after inspecting its entry.
#[derive(Debug, PartialEq, Eq)]
enum WaiterStatus {
    Active,
    Rearmed(u64),
    Retired,
}

/// What the owning waiter task should do after a `Done` attempt.
#[derive(Debug, PartialEq, Eq)]
enum WaiterFinish {
    Retire,
    Rearmed(u64),
}

/// Install a waiter, or re-arm an existing one in place (same owner task, new
/// generation). Returns `true` when a new task must be spawned.
fn arm_waiter(
    waiters: &mut HashMap<String, RetryWaiter>,
    provider: &str,
    owner: u64,
    generation: u64,
) -> bool {
    if let Some(active) = waiters.get_mut(provider) {
        active.generation = generation;
        false
    } else {
        waiters.insert(provider.to_string(), RetryWaiter { owner, generation });
        true
    }
}

fn waiter_status(
    waiters: &HashMap<String, RetryWaiter>,
    provider: &str,
    owner: u64,
    generation: u64,
) -> WaiterStatus {
    match waiters.get(provider) {
        Some(waiter) if waiter.owner != owner => WaiterStatus::Retired,
        Some(waiter) if waiter.generation != generation => WaiterStatus::Rearmed(waiter.generation),
        Some(_) => WaiterStatus::Active,
        None => WaiterStatus::Retired,
    }
}

/// Finish a `Done` attempt while holding the waiter lock: remove the entry
/// only when this owner and generation still own it; otherwise adopt a re-arm
/// or retire without touching another task's entry.
fn finish_waiter(
    waiters: &mut HashMap<String, RetryWaiter>,
    provider: &str,
    owner: u64,
    generation: u64,
) -> WaiterFinish {
    match waiter_status(waiters, provider, owner, generation) {
        WaiterStatus::Active => {
            waiters.remove(provider);
            WaiterFinish::Retire
        }
        WaiterStatus::Rearmed(next) => WaiterFinish::Rearmed(next),
        WaiterStatus::Retired => WaiterFinish::Retire,
    }
}

/// Active waiter's ownership and generation, keyed by canonical provider name.
static AUTH_RETRY_WAITERS: LazyLock<Mutex<HashMap<String, RetryWaiter>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static AUTH_RETRY_TOKEN: AtomicU64 = AtomicU64::new(0);

/// Clears a provider's waiter entry however the retry task ends — normal return,
/// `?`, panic or task cancellation — while it still owns the entry. Re-arming
/// changes only the generation, not ownership, so a dead waiter still cleans
/// up; a stale or disarmed guard never removes an entry owned by another task.
struct AuthRetryGuard<'a> {
    waiters: &'a Mutex<HashMap<String, RetryWaiter>>,
    provider: String,
    owner: u64,
    armed: bool,
}

impl<'a> AuthRetryGuard<'a> {
    fn new(waiters: &'a Mutex<HashMap<String, RetryWaiter>>, provider: String, owner: u64) -> Self {
        Self {
            waiters,
            provider,
            owner,
            armed: true,
        }
    }

    /// The task removed the entry itself, or found it gone/owned elsewhere.
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for AuthRetryGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut waiting = self
            .waiters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if waiting
            .get(&self.provider)
            .is_some_and(|waiter| waiter.owner == self.owner)
        {
            waiting.remove(&self.provider);
        }
    }
}

fn next_auth_retry_token() -> u64 {
    AUTH_RETRY_TOKEN
        .fetch_add(1, Ordering::Relaxed)
        .wrapping_add(1)
}

/// Wait for a credential change, then force-refresh `provider` (and again on
/// each further change) until it succeeds or fails non-auth.
///
/// Detached on purpose: `refresh_all` must return after the initial pass (the
/// `hrdr models` CLI awaits it), while the retry waits for however long it takes
/// the user to replace an expired key. Only saves through hrdr's credential
/// store wake the waiter; an external edit of `auth.json` is picked up by the
/// next refresh or startup.
fn schedule_auth_retry(config: AgentConfig, provider: String, since: u64) {
    let provider = canonical_provider(&provider);
    let generation = next_auth_retry_token();
    let owner = next_auth_retry_token();
    let spawned = {
        let mut waiting = AUTH_RETRY_WAITERS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        arm_waiter(&mut waiting, &provider, owner, generation)
    };
    if !spawned {
        return;
    }
    let guard = AuthRetryGuard::new(&AUTH_RETRY_WAITERS, provider.clone(), owner);
    let auth_key = crate::auth_key(&provider);
    tokio::spawn(async move {
        let mut guard = guard;
        let mut generation = generation;
        let mut since = since;
        loop {
            let _ = crate::auth_store::wait_for_credential_change(&auth_key, since).await;
            if std::env::var_os("HRDR_DISABLE_MODELS_FETCH").is_some() {
                break;
            }
            // A repeat failure may have re-armed this waiter with a newer
            // generation while this attempt was in flight or waiting.
            let status = {
                let waiting = AUTH_RETRY_WAITERS
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                waiter_status(&waiting, &provider, guard.owner, generation)
            };
            match status {
                WaiterStatus::Rearmed(next) => {
                    generation = next;
                    continue;
                }
                WaiterStatus::Retired => {
                    guard.disarm();
                    break;
                }
                WaiterStatus::Active => {}
            }
            match refresh_provider_inner(&config, &provider, true).await {
                RefreshOutcome::Done => {
                    // Remove and exit, or adopt a generation that re-armed us
                    // while this attempt was in flight. Both happen under the
                    // waiter lock so a new schedule cannot slip between the
                    // check and the removal.
                    let finish = {
                        let mut waiting = AUTH_RETRY_WAITERS
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        finish_waiter(&mut waiting, &provider, guard.owner, generation)
                    };
                    match finish {
                        WaiterFinish::Rearmed(next) => generation = next,
                        WaiterFinish::Retire => {
                            guard.disarm();
                            break;
                        }
                    }
                }
                RefreshOutcome::AuthFailed { epoch } => since = epoch,
            }
        }
    });
}

/// Refresh one provider, unless its cache is still fresh.
async fn refresh_one(config: &AgentConfig, provider: &str) {
    let provider = canonical_provider(provider);
    if let RefreshOutcome::AuthFailed { epoch } =
        refresh_provider_inner(config, &provider, false).await
    {
        schedule_auth_retry((*config).clone(), provider, epoch);
    }
}

/// Fetch one provider's list and write it to the cache. `force` bypasses the
/// freshness window.
async fn refresh_provider_inner(
    config: &AgentConfig,
    provider: &str,
    force: bool,
) -> RefreshOutcome {
    let provider = canonical_provider(provider);
    let Some(path) = cache_path(&provider) else {
        return RefreshOutcome::Done;
    };
    if !force {
        let generic_cache_fresh = hrdr_llm::catalog::is_fresh(&path, PROVIDER_MODELS_TTL);
        if !should_refresh_provider_cache(
            generic_cache_fresh,
            uses_account_catalog(config, &provider),
        ) {
            return RefreshOutcome::Done;
        }
    }
    // Captured before the request so a save landing while it is in flight is
    // seen as a change (wait_for_credential_change returns immediately).
    let auth_key = crate::auth_key(&provider);
    let epoch = crate::auth_store::credential_epoch(&auth_key);
    let ids = match list_models(config, &provider, force).await {
        Ok(ids) => ids,
        Err(ListFailure::Auth) => return RefreshOutcome::AuthFailed { epoch },
        Err(ListFailure::Other) => return RefreshOutcome::Done,
    };
    if ids.is_empty() {
        return RefreshOutcome::Done; // an empty answer is not evidence; keep whatever is cached.
    }
    write_cache(&path, &ids);
    RefreshOutcome::Done
}

fn visible_chatgpt_ids(models: Vec<crate::ChatGptModel>) -> Vec<String> {
    models
        .into_iter()
        .filter(|model| model.picker_visible)
        .map(|model| model.slug)
        .collect()
}

/// The ids `provider` serves, from the network.
///
/// The model half of the identity is a placeholder: `/v1/models` is a property
/// of the endpoint, and [`ModelRef`] refuses a half-identity — so one is
/// supplied purely to resolve the provider's endpoint, key and trust kind
/// through the ONE seam ([`crate::resolve`]) rather than re-deriving them here.
async fn list_models(
    config: &AgentConfig,
    provider: &str,
    force: bool,
) -> Result<Vec<String>, ListFailure> {
    let provider = canonical_provider(provider);
    let placeholder = ModelRef::new(
        crate::ProviderName::new(&provider),
        crate::PLACEHOLDER_MODEL,
    )
    .map_err(|_| ListFailure::Other)?;
    let reference = crate::oauth_derived(
        crate::resolve(&placeholder, config, None).map_err(|_| ListFailure::Other)?,
    );

    // The Codex backend 401s on `/v1/models`; the account's entitlements live
    // behind its OAuth token instead, and `chatgpt_model_catalog` keeps its own
    // per-account cache. Fan it out here anyway so a ChatGPT login's models are
    // current in the picker without having to be the provider in use.
    if reference.is_codex_oauth() {
        // A missing/expired/rejected OAuth credential is recoverable by a
        // credential save (`/login`), so treat it as an auth failure.
        let access = crate::coordinated_oauth_access(reference.kind(), reference.base_url())
            .await
            .map_err(|_| ListFailure::Auth)?;
        let catalog = crate::chatgpt_model_catalog(&access, force).await;
        if let Some(failure) = codex_catalog_failure(catalog.credential_rejected) {
            return Err(failure);
        }
        let mut ids = visible_chatgpt_ids(catalog.models);
        ids.sort();
        return Ok(ids);
    }

    let client = hrdr_llm::Client::new(
        reference.base_url().to_string(),
        reference.api_key().map(str::to_string),
        crate::PLACEHOLDER_MODEL.to_string(),
    );
    match tokio::time::timeout(LIST_TIMEOUT, client.list_models()).await {
        Ok(Ok(ids)) => Ok(ids),
        Ok(Err(err)) => Err(list_failure(&err)),
        Err(_) => Err(ListFailure::Other),
    }
}

/// Write `ids` to `path` atomically, so a crash or a concurrent hrdr cannot
/// leave a half-written list for the picker to parse. Failure is ignored — the
/// caller has nothing better to do with it.
fn write_cache(path: &std::path::Path, ids: &[String]) {
    let Some(dir) = path.parent() else { return };
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    let Ok(json) = serde_json::to_vec(ids) else {
        return;
    };
    let _ = crate::write_atomic(path, &json);
}

/// List the model ids available for `config`'s provider.
///
/// The trusted ChatGPT OAuth provider does not expose the OpenAI-compatible
/// `/v1/models` endpoint (a plain `GET` there returns `401 Unauthorized`), so it
/// is discovered through the account model catalog behind a coordinated —
/// refreshing — OAuth access token, the same source the agent's `models`
/// tool uses. Every other provider falls back to the OpenAI-compatible
/// `/v1/models` listing.
pub async fn list_provider_models(config: &AgentConfig) -> Result<Vec<String>> {
    // The identity resolved against this config, with the auth-derived switch
    // applied (`oauth_derived` reads the stored OAuth credentials) so a keyless
    // built-in `openai` with a stored OAuth credential reports the Codex
    // endpoint here — otherwise this would list `/v1/models` off
    // `api.openai.com` (401, no key) instead of the account catalog.
    let resolved = crate::oauth_derived(ResolvedModel::from_config(config));
    if resolved.is_codex_oauth() {
        let access = coordinated_oauth_access(resolved.kind(), resolved.base_url()).await?;
        let catalog = chatgpt_model_catalog(&access, false).await;
        let mut ids: Vec<String> = catalog
            .models
            .into_iter()
            .filter(|model| model.picker_visible)
            .map(|model| model.slug)
            .collect();
        ids.sort();
        return Ok(ids);
    }
    let client = Client::new(
        config.base_url.clone(),
        config.api_key.clone(),
        config.model.model().to_string(),
    );
    client.list_models().await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A provider name is user-supplied, so the cache filename it produces must
    /// stay inside the cache directory whatever it says.
    #[test]
    fn a_provider_name_cannot_escape_the_cache_directory() {
        let dir = |name: &str| cache_path(name).map(|p| p.parent().unwrap().to_path_buf());
        let home = dir("zen").expect("a cache path resolves");
        for hostile in ["../../etc/passwd", "a/b", "..", "/abs", "."] {
            match cache_path(hostile) {
                None => {}
                Some(p) => {
                    assert_eq!(p.parent().unwrap(), home, "{hostile} escaped: {p:?}");
                    assert!(
                        p.file_name()
                            .is_some_and(|f| !f.to_string_lossy().contains('/')),
                        "{hostile}"
                    );
                }
            }
        }
        // A name of nothing but dots names no file at all.
        assert!(cache_path("..").is_none());
        assert!(cache_path("").is_none());
    }

    /// Aliases fold onto the canonical provider name, so the cache file written
    /// for `zen` is the one `cached_models("opencode")` and the picker read, and
    /// the waiter/auth-key helpers line up with the canonical name.
    #[test]
    fn provider_aliases_use_the_canonical_cache_path_and_name() {
        assert_eq!(canonical_provider("opencode"), "zen");
        assert_eq!(canonical_provider("opencode-zen"), "zen");
        assert_eq!(canonical_provider("infr"), "local");
        assert_eq!(cache_path("opencode"), cache_path("zen"));
        assert_eq!(cache_path("opencode-zen"), cache_path("zen"));
        assert_eq!(cache_path("infr"), cache_path("local"));
        assert_eq!(crate::auth_key("zen"), "opencode");
        assert_eq!(crate::auth_key("opencode"), "opencode");
    }

    /// The auth-failure classification covers both the typed HTTP 401/403 path
    /// and the Codex account catalog's credential-rejection flag.
    #[test]
    fn auth_retry_classification_covers_http_and_codex_catalog_rejections() {
        let chat_error = |status: Option<u16>| {
            anyhow::Error::new(hrdr_llm::ChatError {
                status,
                retry_after: None,
                kind: hrdr_llm::ChatErrorKind::Other,
                message: "test".to_string(),
            })
        };
        assert_eq!(list_failure(&chat_error(Some(401))), ListFailure::Auth);
        assert_eq!(list_failure(&chat_error(Some(403))), ListFailure::Auth);
        assert_eq!(list_failure(&chat_error(Some(400))), ListFailure::Other);
        assert_eq!(list_failure(&chat_error(Some(500))), ListFailure::Other);
        assert_eq!(list_failure(&chat_error(None)), ListFailure::Other);
        assert_eq!(
            list_failure(&anyhow::anyhow!("plain error")),
            ListFailure::Other
        );
        assert!(is_auth_failure_status(401));
        assert!(is_auth_failure_status(403));
        assert!(!is_auth_failure_status(402));
        assert!(!is_auth_failure_status(500));
        assert_eq!(codex_catalog_failure(true), Some(ListFailure::Auth));
        assert_eq!(codex_catalog_failure(false), None);
    }

    /// Re-arming a provider's waiter keeps its single owner and bumps only the
    /// generation; the live task adopts it instead of a duplicate task spawning.
    #[test]
    fn rearming_a_waiter_keeps_one_owner_and_is_adopted_not_duplicated() {
        let mut waiters = HashMap::new();
        assert!(arm_waiter(&mut waiters, "gateway", 10, 1));
        assert_eq!(
            waiters.get("gateway"),
            Some(&RetryWaiter {
                owner: 10,
                generation: 1
            })
        );
        // A repeat failure re-arms in place rather than spawning another waiter.
        assert!(!arm_waiter(&mut waiters, "gateway", 99, 2));
        assert_eq!(waiters.len(), 1);
        assert_eq!(
            waiters.get("gateway"),
            Some(&RetryWaiter {
                owner: 10,
                generation: 2
            })
        );
        assert_eq!(
            waiter_status(&waiters, "gateway", 10, 1),
            WaiterStatus::Rearmed(2)
        );
        assert_eq!(
            waiter_status(&waiters, "gateway", 10, 2),
            WaiterStatus::Active
        );
        assert_eq!(
            waiter_status(&waiters, "gateway", 99, 2),
            WaiterStatus::Retired
        );
        // Done during an in-flight attempt adopts the re-arm rather than retiring.
        assert_eq!(
            finish_waiter(&mut waiters, "gateway", 10, 1),
            WaiterFinish::Rearmed(2)
        );
        assert_eq!(
            waiters.get("gateway"),
            Some(&RetryWaiter {
                owner: 10,
                generation: 2
            })
        );
    }

    /// `Done` removes the entry only for the task that owns it and only at the
    /// current generation; a stale task's finish leaves the live entry intact.
    #[test]
    fn done_removes_the_waiter_only_for_its_own_ownership() {
        let mut waiters = HashMap::new();
        assert!(arm_waiter(&mut waiters, "gateway", 10, 1));
        assert_eq!(
            finish_waiter(&mut waiters, "gateway", 99, 1),
            WaiterFinish::Retire
        );
        assert_eq!(
            waiters.get("gateway"),
            Some(&RetryWaiter {
                owner: 10,
                generation: 1
            }),
            "a different owner never removes the entry"
        );
        assert_eq!(
            finish_waiter(&mut waiters, "gateway", 10, 1),
            WaiterFinish::Retire
        );
        assert!(waiters.is_empty(), "the owning task removes its own entry");
    }

    /// A waiter cancelled after a re-arm still owns the dead entry and cleans it
    /// up on drop; a disarmed or stale guard never removes another task's entry.
    #[test]
    fn guard_drop_cleans_a_rearmed_dead_entry_and_never_removes_another_owners() {
        let waiters = Mutex::new(HashMap::new());
        {
            let mut map = waiters.lock().unwrap();
            assert!(arm_waiter(&mut map, "gateway", 10, 1));
            assert!(!arm_waiter(&mut map, "gateway", 99, 2)); // re-armed owner 10
        }
        let guard = AuthRetryGuard::new(&waiters, "gateway".to_string(), 10);
        drop(guard); // cancelled after re-arm: owner matches though generation moved
        assert!(waiters.lock().unwrap().is_empty());

        // A guard from a retired task must not remove a newer task's entry.
        {
            let mut map = waiters.lock().unwrap();
            assert!(arm_waiter(&mut map, "gateway", 20, 3));
        }
        drop(AuthRetryGuard::new(&waiters, "gateway".to_string(), 10));
        assert_eq!(
            waiters.lock().unwrap().get("gateway"),
            Some(&RetryWaiter {
                owner: 20,
                generation: 3
            })
        );

        // A disarmed guard (the Done path already removed its entry) does nothing.
        let mut guard = AuthRetryGuard::new(&waiters, "gateway".to_string(), 20);
        guard.disarm();
        drop(guard);
        assert_eq!(
            waiters.lock().unwrap().get("gateway"),
            Some(&RetryWaiter {
                owner: 20,
                generation: 3
            })
        );
    }

    /// A written list reads back; a missing or empty one is `None` — "unknown",
    /// which the picker reads as "fall back to the catalog", not "serves
    /// nothing".
    #[test]
    fn a_cached_list_round_trips_and_absence_is_unknown() {
        assert_eq!(cached_models("a-provider-never-fetched"), None);

        let path = cache_path("roundtrip").expect("a cache path");
        write_cache(&path, &["b".to_string(), "a".to_string()]);
        hrdr_test_support::assert_sandboxed(&path);
        assert_eq!(
            cached_models("roundtrip"),
            Some(vec!["b".to_string(), "a".to_string()]),
            "the provider's own order is kept — it is the authority"
        );

        // An empty list is not evidence of an empty provider.
        write_cache(&path, &[]);
        assert_eq!(cached_models("roundtrip"), None);
    }

    /// A just-written cache is fresh; a missing one never is.
    #[test]
    fn freshness_follows_the_file_mtime() {
        let path = cache_path("freshness").expect("a cache path");
        assert!(
            !hrdr_llm::catalog::is_fresh(&path, PROVIDER_MODELS_TTL),
            "a missing cache is never fresh"
        );
        write_cache(&path, &["m".to_string()]);
        assert!(hrdr_llm::catalog::is_fresh(&path, PROVIDER_MODELS_TTL));
    }

    #[test]
    fn hidden_chatgpt_rows_are_absent_from_provider_listings() {
        let ids = visible_chatgpt_ids(vec![
            crate::ChatGptModel {
                slug: "listed".to_string(),
                ..Default::default()
            },
            crate::ChatGptModel {
                slug: "hidden-astra".to_string(),
                use_responses_lite: true,
                picker_visible: false,
                ..Default::default()
            },
        ]);
        assert_eq!(ids, ["listed"]);
    }

    #[test]
    fn fresh_generic_cache_never_suppresses_account_catalog_refresh() {
        assert!(should_refresh_provider_cache(true, true));
        assert!(!should_refresh_provider_cache(true, false));
        assert!(should_refresh_provider_cache(false, true));
        assert!(should_refresh_provider_cache(false, false));
    }

    /// The refresh covers every provider the machine could switch to, not the
    /// one in use — `local` is keyless, so it always qualifies, and a custom
    /// entry is included by definition.
    #[test]
    fn every_reachable_provider_is_refreshed_not_just_the_active_one() {
        let mut cfg = AgentConfig::default();
        cfg.providers.insert(
            "mygateway".to_string(),
            crate::ProviderConfig {
                base_url: "http://localhost:9099/v1".to_string(),
                ..Default::default()
            },
        );
        let names = refreshable_providers(&cfg);
        assert!(names.contains(&"local".to_string()), "{names:?}");
        assert!(names.contains(&"mygateway".to_string()), "{names:?}");
        // Zen serves free models anonymously, so it is reachable with no login.
        assert!(names.contains(&"zen".to_string()), "{names:?}");
        // A remote built-in with no credential of any kind is not.
        assert!(!names.contains(&"openrouter".to_string()), "{names:?}");
    }

    /// A cached listing feeds the pre-flight, so hrdr stops warning about models
    /// that demonstrably exist.
    ///
    /// The regression: [`crate::models::preflight_model`] judged an id against models.dev
    /// alone. Pick a model a provider shipped this morning — or any of the ids Zen
    /// serves that the catalog has never indexed — and every turn opened with
    /// "⚠ model … isn't in provider 'zen's known catalog", about a model that
    /// works. The union of the two sources is what makes the warning mean
    /// something.
    #[test]
    fn a_cached_listing_stops_the_preflight_warning_about_a_model_that_exists() {
        let provider = crate::ProviderName::new("zen");
        let catalog = serde_json::json!({
            "opencode": { "models": { "an-indexed-model": {} } },
        });
        // Before: models.dev has never heard of it, so the warning fires.
        assert!(
            crate::models::preflight_model(Some(&catalog), &provider, "shipped-this-morning")
                .is_some()
        );

        write_cache(
            &cache_path("zen").expect("a cache path"),
            &["shipped-this-morning".to_string()],
        );

        // After: the provider itself says it serves it. No warning.
        assert_eq!(
            crate::models::preflight_model(Some(&catalog), &provider, "shipped-this-morning"),
            None
        );
        // …and the catalog's own ids are still known — it is a UNION, so a model
        // the listing missed is not suddenly suspect either.
        assert_eq!(
            crate::models::preflight_model(Some(&catalog), &provider, "an-indexed-model"),
            None
        );
        // Something neither source knows is still called out.
        assert!(crate::models::preflight_model(Some(&catalog), &provider, "typo-xyz").is_some());
    }

    /// The fetch honours `HRDR_DISABLE_MODELS_FETCH` — which the test harness
    /// sets for every binary — so no test can reach a provider's network.
    #[tokio::test]
    async fn the_refresh_is_disabled_by_the_same_switch_as_the_catalog() {
        assert!(
            std::env::var_os("HRDR_DISABLE_MODELS_FETCH").is_some(),
            "the sandbox ctor sets this for every test binary"
        );
        // Returns immediately, writing nothing.
        refresh_all(AgentConfig::default()).await;
        assert_eq!(cached_models("local"), None);
    }
}
