//! Authenticated ChatGPT (Codex) model catalog: fetch the account's entitled
//! models, cache them per-account, and fall back to the built-in preset when the
//! endpoint is unreachable or the account is not entitled.
//!
//! The `/models` request declares a *client protocol* version
//! ([`CODEX_CATALOG_COMPAT_VERSION`]) — a compatibility pin, NOT a model
//! allowlist. Compatible new models arrive dynamically; the pin is bumped only
//! after validating the client protocol at the new version. Maintenance tracker:
//! `kryptic-sh/hrdr#2`.
//!
//! The exact wire schema mirrors opencode's `codex.ts`; the parser is tolerant
//! (unknown fields ignored, missing optional fields defaulted) so a schema drift
//! degrades to fewer fields rather than a hard failure. The field names are
//! validated end-to-end by the manual login smoke test, not by unit tests
//! (which run against local fixtures, no network).

use std::path::{
    Path,
    PathBuf,
};
use std::time::Duration;

use serde::{
    Deserialize,
    Serialize,
};
use serde_json::Value;

use crate::chatgpt_plan::{
    CatalogSource,
    ChatGptCatalogResult,
    ChatGptModel,
    ReadError,
    parse_catalog,
    read_body_capped,
};
use crate::{
    CHATGPT_CODEX_BASE_URL,
    CHATGPT_DEFAULT_CONTEXT_WINDOW,
    CHATGPT_DEFAULT_MODEL,
    OAuthAccess,
    write_atomic,
};

/// The Codex client-protocol version declared on the catalog request. A
/// compatibility pin (protocol declaration), not a model allowlist — compatible
/// new models arrive dynamically. Bump only after validating the client
/// protocol at the new version. Tracker: `kryptic-sh/hrdr#2`.
pub const CODEX_CATALOG_COMPAT_VERSION: &str = "0.153.4";

/// On-disk cache schema. Bump on any incompatible layout change (invalidates
/// older entries, which are then treated as absent).
const CATALOG_CACHE_SCHEMA: u32 = 2;

/// Fresh-cache window: 5 minutes.
const CATALOG_TTL_MS: u64 = 5 * 60 * 1000;

/// Total-request timeout for the catalog HTTP call. reqwest's default `Client`
/// has NO total-request timeout, so without this a network black-hole would hang
/// the caller and the "timeout" stale-cache trigger could never fire.
const CATALOG_HTTP_TIMEOUT: Duration = Duration::from_secs(30);

/// Hard cap on the catalog body, enforced while streaming so a hostile
/// endpoint cannot force an unbounded allocation before the check fires.
const MAX_CATALOG_BYTES: usize = 10 * 1024 * 1024;

/// The persisted per-account cache. Holds only sanitized rows — never tokens or
/// the raw account id (only its digest).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct CacheFile {
    schema: u32,
    /// Lowercase-hex SHA-256 of the account id — isolates one account's entitled
    /// rows from another's without storing the raw id.
    account_digest: String,
    compat_version: String,
    fetched_ms: u64,
    #[serde(default)]
    etag: Option<String>,
    models: Vec<ChatGptModel>,
}

/// Lowercase-hex SHA-256 of an account id.
fn account_digest(account_id: &str) -> String {
    crate::attachment_store::digest_hex(account_id.as_bytes())
}

/// The per-account catalog cache path, `<XDG cache>/hrdr/chatgpt_models.json`.
fn cache_path() -> Option<PathBuf> {
    Some(
        hjkl_xdg::cache_dir("hrdr")
            .ok()?
            .join("chatgpt_models.json"),
    )
}

// ── Fallback ────────────────────────────────────────────────────────────────

/// The default ChatGPT model as a single-row catalog — the fallback when the
/// endpoint is unreachable or the account is not entitled. Derived from the
/// [`CHATGPT_DEFAULT_MODEL`]/[`CHATGPT_DEFAULT_CONTEXT_WINDOW`] constants (the
/// Codex endpoint is no longer a static provider preset — it is the auth-derived
/// form of the built-in `openai`), never duplicated literals.
fn builtin_fallback() -> Vec<ChatGptModel> {
    vec![ChatGptModel {
        slug: CHATGPT_DEFAULT_MODEL.to_string(),
        label: CHATGPT_DEFAULT_MODEL.to_string(),
        context_window: Some(CHATGPT_DEFAULT_CONTEXT_WINDOW),
        input_modalities: default_input_modalities(),
        picker_visible: true,
        ..ChatGptModel::default()
    }]
}

/// Validated protocol metadata for explicit models that must work before the
/// account catalog cache can be read or written. The caller must additionally
/// gate this on the trusted Codex OAuth endpoint; catalog metadata wins whenever
/// a row is present.
fn gpt_6_bootstrap_metadata(slug: &str, label: &str, context_window: Option<u32>) -> ChatGptModel {
    ChatGptModel {
        slug: slug.to_string(),
        label: label.to_string(),
        context_window,
        use_responses_lite: true,
        tool_mode: Some("code_mode_only".to_string()),
        multi_agent_reasoning_effort: Some("xhigh".to_string()),
        supported_reasoning_efforts: [
            "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
        ]
        .into_iter()
        .map(str::to_string)
        .collect(),
        input_modalities: default_input_modalities(),
        picker_visible: false,
    }
}

pub fn builtin_protocol_metadata(slug: &str) -> Option<ChatGptModel> {
    match slug {
        "gpt-6-astra" => Some(gpt_6_bootstrap_metadata(slug, "GPT-6 Astra", Some(272_000))),
        "gpt-6-sol" => Some(gpt_6_bootstrap_metadata(slug, "GPT-6 Sol", None)),
        "gpt-6-luna" => Some(gpt_6_bootstrap_metadata(slug, "GPT-6 Luna", None)),
        _ => None,
    }
}

// ── Cache I/O (path-injectable cores) ───────────────────────────────────────

fn load_cache_at(path: &Path) -> Option<CacheFile> {
    if path.metadata().map(|m| m.len()).unwrap_or(0) > MAX_CATALOG_BYTES as u64 {
        return None;
    }
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

fn write_cache_at(path: &Path, entry: &CacheFile) -> std::io::Result<()> {
    // `write_atomic` (0600 on unix) requires the parent to exist.
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let json = serde_json::to_vec_pretty(entry)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    write_atomic(path, &json)
}

/// The advertised context window for `slug` in the catalog cache file at `path`,
/// network-free. Path-injectable so it is testable without the real XDG cache.
///
/// Only the cache SCHEMA is gated (a layout bump invalidates older files). The
/// account digest and TTL are deliberately not: a model's context window is a
/// property of the model, identical across every entitled account, so a slug
/// match is authoritative regardless of which account wrote the cache or how old
/// it is — unlike *entitlement* (which rows exist), which those checks guard on
/// the serve path.
fn cached_model_at(path: &Path, slug: &str) -> Option<ChatGptModel> {
    let cache = load_cache_at(path)?;
    if cache.schema != CATALOG_CACHE_SCHEMA {
        return None;
    }
    cache.models.into_iter().find(|model| model.slug == slug)
}

#[cfg(test)]
fn cached_context_window_at(path: &Path, slug: &str) -> Option<u32> {
    cached_model_at(path, slug).and_then(|model| model.context_window)
}

/// The cached metadata for a ChatGPT subscription model, network-free. The
/// schema gate ensures transport and capability fields have their current
/// meaning; account and age do not affect model-level protocol metadata.
pub fn cached_model(slug: &str) -> Option<ChatGptModel> {
    cached_model_at(&cache_path()?, slug)
}

/// The context window for ChatGPT model `slug` from the on-disk account catalog
/// cache (`chatgpt_models.json`), network-free. This is the only source that
/// knows per-model windows for ChatGPT *subscription* models: the endpoint's
/// `/v1/models` returns 401 and models.dev lists the differently-windowed API
/// models. `None` when there is no cache, the slug is absent, or the row
/// advertised no window.
pub fn cached_context_window(slug: &str) -> Option<u32> {
    cached_model(slug).and_then(|model| model.context_window)
}

/// The account's ENTITLED models, from the on-disk cache, network-free — the
/// authoritative "what may this account run" list, as opposed to
/// [`cached_context_window`]'s "how big is this model", which is a fact about the
/// model and therefore account-independent.
///
/// Every gate matters here, because a caller REFUSES on the strength of this list:
/// schema, compatibility version and account digest must all match, and the row set
/// must be non-empty. `None` means *we do not know* (cold cache, another account's
/// cache, a layout bump) — never "nothing is entitled". A caller that cannot tell
/// the difference would refuse an entitled model on a cold cache.
fn cached_entitlements_at(path: &Path, account_id: &str) -> Option<Vec<ChatGptModel>> {
    let cache = load_cache_at(path)?;
    if !cache_matches(&cache, &account_digest(account_id)) || cache.models.is_empty() {
        return None;
    }
    Some(cache.models)
}

/// [`cached_entitlements_at`] against the real per-account cache file. `None` when
/// there is no usable cache for `account_id` — see that function: not knowing and
/// knowing-nothing-is-entitled are different answers.
pub fn cached_entitlements(account_id: &str) -> Option<Vec<ChatGptModel>> {
    cached_entitlements_at(&cache_path()?, account_id)
}

/// A cache entry is usable — for fresh OR stale serve — only when its schema,
/// account digest, and compatibility version all match the current credential.
fn cache_matches(entry: &CacheFile, digest: &str) -> bool {
    entry.schema == CATALOG_CACHE_SCHEMA
        && entry.account_digest == digest
        && entry.compat_version == CODEX_CATALOG_COMPAT_VERSION
}

/// Fresh = matching AND within the TTL window.
fn cache_is_fresh(entry: &CacheFile, digest: &str, now: u64) -> bool {
    cache_matches(entry, digest) && now.saturating_sub(entry.fetched_ms) < CATALOG_TTL_MS
}

// ── Decision logic (pure) ───────────────────────────────────────────────────

/// The outcome of the network attempt, abstracted so the stale/fallback rules
/// are testable without HTTP.
enum FetchOutcome {
    /// A 2xx with a parsed (possibly empty) catalog.
    Fresh {
        models: Vec<ChatGptModel>,
        etag: Option<String>,
    },
    /// A 304 Not Modified.
    NotModified,
    /// A 401/403 — credentials rejected. NEVER serve stale after this.
    AuthFailed,
    /// Transport error, timeout, 5xx, 429, explicit disable, or a malformed/empty
    /// 2xx — stale cache may be served.
    Recoverable(String),
}

/// Apply the fresh/stale/fallback rules. Returns the result plus the cache entry
/// to persist (if any). `digest` is `None` when the credential has no account id
/// — persistent cache is then disabled so account-less credentials cannot share
/// another account's entitled rows.
fn resolve_catalog(
    outcome: FetchOutcome,
    cache: Option<CacheFile>,
    digest: Option<&str>,
    now: u64,
) -> (ChatGptCatalogResult, Option<CacheFile>) {
    let matching_cache = || -> Option<&CacheFile> {
        match (&cache, digest) {
            (Some(c), Some(d)) if cache_matches(c, d) => Some(c),
            _ => None,
        }
    };

    match outcome {
        FetchOutcome::Fresh { models, etag } => {
            let persist = digest.map(|d| CacheFile {
                schema: CATALOG_CACHE_SCHEMA,
                account_digest: d.to_string(),
                compat_version: CODEX_CATALOG_COMPAT_VERSION.to_string(),
                fetched_ms: now,
                etag,
                models: models.clone(),
            });
            (
                ChatGptCatalogResult {
                    models,
                    source: CatalogSource::Fresh,
                    warning: None,
                    credential_rejected: false,
                },
                persist,
            )
        }
        FetchOutcome::NotModified => match matching_cache() {
            Some(c) => (
                ChatGptCatalogResult {
                    models: c.models.clone(),
                    source: CatalogSource::Fresh,
                    warning: None,
                    credential_rejected: false,
                },
                // Refresh the fetched timestamp so the TTL restarts.
                digest.map(|d| CacheFile {
                    fetched_ms: now,
                    account_digest: d.to_string(),
                    ..c.clone()
                }),
            ),
            None => (fallback_result(None, false), None),
        },
        FetchOutcome::AuthFailed => (
            // Never serve stale after 401/403 — return fallback + auth warning.
            fallback_result(
                Some(
                    "ChatGPT authorization was rejected; showing built-in models. Run /login."
                        .to_string(),
                ),
                true,
            ),
            None,
        ),
        FetchOutcome::Recoverable(why) => match matching_cache() {
            Some(c) => (
                ChatGptCatalogResult {
                    models: c.models.clone(),
                    source: CatalogSource::Stale,
                    warning: Some(format!("Using cached ChatGPT models ({why}).")),
                    credential_rejected: false,
                },
                None,
            ),
            None => (
                fallback_result(
                    Some(format!("Showing built-in ChatGPT models ({why}).")),
                    false,
                ),
                None,
            ),
        },
    }
}

fn fallback_result(warning: Option<String>, credential_rejected: bool) -> ChatGptCatalogResult {
    ChatGptCatalogResult {
        models: builtin_fallback(),
        source: CatalogSource::BuiltInFallback,
        warning: warning.or_else(|| Some("Showing built-in ChatGPT models.".to_string())),
        credential_rejected,
    }
}

// ── Orchestration ───────────────────────────────────────────────────────────

/// Fetch the account's entitled ChatGPT models, using a 5-minute per-account
/// cache. `force` bypasses the fresh-cache short-circuit (e.g. just after login).
///
/// Never serves another account's rows: when the credential has no account id,
/// the persistent cache is disabled entirely.
pub async fn chatgpt_model_catalog(access: &OAuthAccess, force: bool) -> ChatGptCatalogResult {
    let digest = access.account_id.as_deref().map(account_digest);
    let path = cache_path();
    let cache = match (&path, &digest) {
        // Only load the cache when we can match it to this account.
        (Some(p), Some(_)) => load_cache_at(p),
        _ => None,
    };

    // Fresh cache short-circuit (skips the network entirely).
    if !force
        && let (Some(c), Some(d)) = (&cache, &digest)
        && cache_is_fresh(c, d, crate::unix_millis())
    {
        return ChatGptCatalogResult {
            models: c.models.clone(),
            source: CatalogSource::Fresh,
            warning: None,
            credential_rejected: false,
        };
    }

    // Only send `If-None-Match` when the cached entry actually matches the
    // current account/schema/compat. Sending another account's etag can draw a
    // 304 that then fails the match gate (NotModified → fallback, no persist) and
    // wedges the catalog on the built-in fallback until upstream content changes.
    let etag = match (&cache, &digest) {
        (Some(c), Some(d)) if cache_matches(c, d) => c.etag.clone(),
        _ => None,
    };
    let outcome = fetch_catalog(access, etag).await;
    let (result, persist) =
        resolve_catalog(outcome, cache, digest.as_deref(), crate::unix_millis());

    // Persist only when we have an account digest (account-less → no cache).
    if let (Some(entry), Some(p)) = (persist, &path) {
        let _ = write_cache_at(p, &entry);
    }
    result
}

/// Perform the catalog HTTP request and classify the outcome. Isolated so the
/// decision logic in [`resolve_catalog`] stays pure and testable.
async fn fetch_catalog(access: &OAuthAccess, etag: Option<String>) -> FetchOutcome {
    let client = match hrdr_llm::client_builder()
        .timeout(CATALOG_HTTP_TIMEOUT)
        // The catalog endpoint does not redirect. Refuse to follow one: reqwest
        // strips `Authorization` across origins, but NOT our custom
        // `ChatGPT-Account-Id`, so an open redirect on the host would hand the
        // account id to a third party.
        .redirect(reqwest::redirect::Policy::none())
        .build()
    {
        Ok(c) => c,
        Err(e) => return FetchOutcome::Recoverable(format!("client build failed: {e}")),
    };

    let url = format!("{CHATGPT_CODEX_BASE_URL}/models");
    let mut req = client
        .get(&url)
        .query(&[("client_version", CODEX_CATALOG_COMPAT_VERSION)])
        .bearer_auth(&access.access);
    if let Some(id) = &access.account_id {
        req = req.header("ChatGPT-Account-Id", id);
    }
    if let Some(tag) = &etag {
        req = req.header(reqwest::header::IF_NONE_MATCH, tag);
    }

    let resp = match req.send().await {
        Ok(r) => r,
        Err(e) if e.is_timeout() => return FetchOutcome::Recoverable("request timed out".into()),
        Err(e) => {
            // The cause says why: no route, a refused certificate, a processor
            // HTTPS cannot run on.
            let cause = anyhow::Error::new(e.without_url());
            return FetchOutcome::Recoverable(format!("endpoint unreachable: {cause:#}"));
        }
    };

    let status = resp.status();
    if status == reqwest::StatusCode::NOT_MODIFIED {
        return FetchOutcome::NotModified;
    }
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        return FetchOutcome::AuthFailed;
    }
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
        return FetchOutcome::Recoverable(format!("endpoint returned {status}"));
    }
    if !status.is_success() {
        return FetchOutcome::Recoverable(format!("endpoint returned {status}"));
    }

    let new_etag = resp
        .headers()
        .get(reqwest::header::ETAG)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let body = match read_body_capped(Box::pin(resp.bytes_stream()), MAX_CATALOG_BYTES).await {
        Ok(b) => String::from_utf8_lossy(&b).into_owned(),
        Err(ReadError::TooLarge) => {
            return FetchOutcome::Recoverable("catalog response too large".into());
        }
        Err(ReadError::Transport(_)) => {
            return FetchOutcome::Recoverable("could not read the catalog response".into());
        }
    };
    let value: Value = match serde_json::from_str(&body) {
        Ok(v) => v,
        Err(_) => return FetchOutcome::Recoverable("malformed catalog payload".into()),
    };
    match parse_catalog(&value) {
        Ok(models) if !models.is_empty() => FetchOutcome::Fresh {
            models,
            etag: new_etag,
        },
        // A structurally valid but empty catalog is treated as recoverable so a
        // prior good cache (or the fallback) is preferred over an empty list.
        Ok(_) => FetchOutcome::Recoverable("catalog was empty".into()),
        Err(_) => FetchOutcome::Recoverable("malformed catalog payload".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_protocol_metadata_bootstraps_current_gpt_6_codex_models() {
        let slugs = ["gpt-6-astra", "gpt-6-sol", "gpt-6-luna"];
        for slug in slugs {
            let model = builtin_protocol_metadata(slug).expect("GPT-6 Codex metadata");
            assert_eq!(model.slug, slug);
            assert!(model.use_responses_lite, "{slug}");
            assert_eq!(model.tool_mode.as_deref(), Some("code_mode_only"));
            assert_eq!(model.multi_agent_reasoning_effort.as_deref(), Some("xhigh"));
            assert!(
                model
                    .supported_reasoning_efforts
                    .iter()
                    .any(|effort| effort == "ultra"),
                "{slug} exposes the display-only ultra tier"
            );
            assert!(
                !model.picker_visible,
                "catalog rows decide picker visibility"
            );
        }
        assert_eq!(
            builtin_protocol_metadata("gpt-6-astra").and_then(|model| model.context_window),
            Some(272_000),
            "Astra's validated context window stays bootstrapped"
        );
        assert_eq!(
            builtin_protocol_metadata("gpt-6-sol").and_then(|model| model.context_window),
            None,
            "Sol uses the account catalog when a window is needed"
        );
        assert!(builtin_protocol_metadata("gpt-6-terra").is_none());
    }

    // ── Fallback ─────────────────────────────────────────────────────────────

    #[test]
    fn fallback_derives_from_the_chatgpt_default_constants_not_literals() {
        let fb = builtin_fallback();
        assert_eq!(fb.len(), 1);
        assert_eq!(fb[0].slug, CHATGPT_DEFAULT_MODEL);
        assert_eq!(fb[0].context_window, Some(CHATGPT_DEFAULT_CONTEXT_WINDOW));
    }

    // ── Cache freshness / matching ──────────────────────────────────────────

    fn entry(digest: &str, fetched_ms: u64) -> CacheFile {
        CacheFile {
            schema: CATALOG_CACHE_SCHEMA,
            account_digest: digest.to_string(),
            compat_version: CODEX_CATALOG_COMPAT_VERSION.to_string(),
            fetched_ms,
            etag: Some("etag-1".to_string()),
            models: vec![ChatGptModel {
                slug: "cached".to_string(),
                label: "Cached".to_string(),
                context_window: Some(100),
                ..ChatGptModel::default()
            }],
        }
    }

    #[test]
    fn cache_fresh_requires_match_and_ttl() {
        let d = account_digest("acct");
        let e = entry(&d, 1_000_000);
        assert!(cache_is_fresh(&e, &d, 1_000_000 + CATALOG_TTL_MS - 1));
        assert!(!cache_is_fresh(&e, &d, 1_000_000 + CATALOG_TTL_MS + 1));
        // Different account digest → not usable at all.
        assert!(!cache_matches(&e, &account_digest("other")));
        // Different compat version → not usable.
        let mut stale_compat = e.clone();
        stale_compat.compat_version = "0.0.0".to_string();
        assert!(!cache_matches(&stale_compat, &d));
    }

    #[test]
    fn cache_round_trips_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub").join("chatgpt_models.json");
        let d = account_digest("acct");
        let e = entry(&d, 42);
        write_cache_at(&path, &e).unwrap(); // creates the parent dir
        let loaded = load_cache_at(&path).unwrap();
        assert_eq!(loaded.account_digest, d);
        assert_eq!(loaded.models, e.models);
        // Cache holds no bearer token or raw account id.
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("bearer"));
        assert!(!raw.contains("acct"));
    }

    #[test]
    fn cached_window_reads_the_persisted_per_model_value() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chatgpt_models.json");
        let mut e = entry(&account_digest("acct"), 0);
        e.models = vec![
            ChatGptModel {
                slug: "gpt-6-astra".to_string(),
                label: "GPT-6 Astra".to_string(),
                context_window: Some(272_000),
                use_responses_lite: true,
                tool_mode: Some("code_mode_only".to_string()),
                multi_agent_reasoning_effort: Some("xhigh".to_string()),
                supported_reasoning_efforts: [
                    "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
                ]
                .into_iter()
                .map(str::to_string)
                .collect(),
                input_modalities: vec!["text".to_string(), "image".to_string()],
                picker_visible: true,
            },
            ChatGptModel {
                slug: "gpt-5.3-codex-spark".to_string(),
                label: "Spark".to_string(),
                context_window: Some(128_000),
                ..ChatGptModel::default()
            },
            ChatGptModel {
                slug: "no-window".to_string(),
                label: "x".to_string(),
                context_window: None,
                ..ChatGptModel::default()
            },
        ];
        write_cache_at(&path, &e).unwrap();

        // Each entitled model resolves to its OWN advertised window — not a
        // single provider-wide constant.
        assert_eq!(
            cached_context_window_at(&path, "gpt-6-astra"),
            Some(272_000)
        );
        let astra = cached_model_at(&path, "gpt-6-astra").unwrap();
        assert!(astra.use_responses_lite);
        assert_eq!(astra.tool_mode.as_deref(), Some("code_mode_only"));
        assert_eq!(astra.input_modalities, ["text", "image"]);
        assert_eq!(astra.supported_reasoning_efforts.last().unwrap(), "ultra");
        assert_eq!(
            cached_context_window_at(&path, "gpt-5.3-codex-spark"),
            Some(128_000)
        );
        // A row that advertised no window, and a slug not in the cache, are both
        // `None` — the caller falls back rather than inventing a number.
        assert_eq!(cached_context_window_at(&path, "no-window"), None);
        assert_eq!(cached_context_window_at(&path, "absent"), None);
        // A missing file is `None`, not an error.
        assert_eq!(
            cached_context_window_at(&dir.path().join("nope.json"), "gpt-5.5"),
            None
        );

        // A cache written under an incompatible schema is not trusted, even though
        // it deserializes — the row layout may mean something else.
        let mut bad = e.clone();
        bad.schema = CATALOG_CACHE_SCHEMA + 1;
        let bad_path = dir.path().join("bad_schema.json");
        write_cache_at(&bad_path, &bad).unwrap();
        assert_eq!(cached_context_window_at(&bad_path, "gpt-5.5"), None);
    }

    /// ENTITLEMENT is account-scoped, and a caller REFUSES on the strength of it —
    /// so every gate is load-bearing. `None` must mean "we do not know", never
    /// "nothing is entitled": a cold cache, another account's cache, or a layout bump
    /// would otherwise refuse a model the user is paying for.
    ///
    /// Contrast [`cached_context_window_at`], which is deliberately laxer: a model's
    /// window is the same for every account, so a slug match is authoritative there
    /// no matter who wrote the file.
    #[test]
    fn entitlements_are_only_read_from_this_accounts_own_cache() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chatgpt_models.json");
        let e = entry(&account_digest("acct"), 0);
        write_cache_at(&path, &e).unwrap();

        // The account that wrote it sees its rows — however old they are (entitlement
        // does not go stale in five minutes; the serve path refetches, this one only
        // needs to know what is on the list).
        let rows = cached_entitlements_at(&path, "acct").expect("this account's own cache");
        assert_eq!(
            rows.iter().map(|m| m.slug.as_str()).collect::<Vec<_>>(),
            ["cached"]
        );

        // ANOTHER account's cache says nothing about this one's entitlements.
        assert_eq!(cached_entitlements_at(&path, "other"), None);
        // A missing file is ignorance, not an empty entitlement list.
        assert_eq!(
            cached_entitlements_at(&dir.path().join("nope.json"), "acct"),
            None
        );
        // An incompatible schema, or a stale compat pin: the rows may not mean what
        // this build thinks they mean, so they are not trusted to refuse with.
        for mutate in [
            (|c: &mut CacheFile| c.schema = CATALOG_CACHE_SCHEMA + 1) as fn(&mut CacheFile),
            |c: &mut CacheFile| c.compat_version = "0.0.0".to_string(),
            // A structurally valid but EMPTY row set is not "nothing is entitled"
            // either — the serve path treats an empty catalog as recoverable.
            |c: &mut CacheFile| c.models.clear(),
        ] {
            let mut bad = e.clone();
            mutate(&mut bad);
            let bad_path = dir.path().join("bad.json");
            write_cache_at(&bad_path, &bad).unwrap();
            assert_eq!(cached_entitlements_at(&bad_path, "acct"), None);
        }
    }

    // ── Decision logic ──────────────────────────────────────────────────────

    fn some_models() -> Vec<ChatGptModel> {
        vec![ChatGptModel {
            slug: "fresh".to_string(),
            label: "Fresh".to_string(),
            context_window: Some(1),
            ..ChatGptModel::default()
        }]
    }

    #[test]
    fn fresh_persists_and_labels_fresh() {
        let d = account_digest("acct");
        let (res, persist) = resolve_catalog(
            FetchOutcome::Fresh {
                models: some_models(),
                etag: Some("e".to_string()),
            },
            None,
            Some(&d),
            5,
        );
        assert_eq!(res.source, CatalogSource::Fresh);
        assert_eq!(res.models[0].slug, "fresh");
        let persist = persist.expect("persists with a digest");
        assert_eq!(persist.account_digest, d);
        assert_eq!(persist.fetched_ms, 5);
    }

    #[test]
    fn fresh_without_account_does_not_persist() {
        let (_res, persist) = resolve_catalog(
            FetchOutcome::Fresh {
                models: some_models(),
                etag: None,
            },
            None,
            None, // account-less
            5,
        );
        assert!(
            persist.is_none(),
            "account-less credentials never write cache"
        );
    }

    #[test]
    fn auth_failed_never_serves_stale_returns_fallback_with_warning() {
        let d = account_digest("acct");
        let (res, persist) = resolve_catalog(
            FetchOutcome::AuthFailed,
            Some(entry(&d, 1)), // a matching cache exists...
            Some(&d),
            9,
        );
        // ...but 401/403 must NOT serve it.
        assert_eq!(res.source, CatalogSource::BuiltInFallback);
        assert!(res.credential_rejected);
        assert!(res.warning.unwrap().to_lowercase().contains("login"));
        assert!(persist.is_none());
    }

    #[test]
    fn recoverable_serves_matching_stale_cache() {
        let d = account_digest("acct");
        let (res, _) = resolve_catalog(
            FetchOutcome::Recoverable("endpoint unreachable".into()),
            Some(entry(&d, 1)),
            Some(&d),
            9,
        );
        assert_eq!(res.source, CatalogSource::Stale);
        assert_eq!(res.models[0].slug, "cached");
        assert!(!res.credential_rejected);
        assert!(res.warning.is_some());
    }

    #[test]
    fn recoverable_without_matching_cache_falls_back() {
        let d = account_digest("acct");
        // Cache belongs to a DIFFERENT account → must not be served.
        let other = entry(&account_digest("other"), 1);
        let (res, _) = resolve_catalog(
            FetchOutcome::Recoverable("timeout".into()),
            Some(other),
            Some(&d),
            9,
        );
        assert_eq!(res.source, CatalogSource::BuiltInFallback);
    }

    #[test]
    fn not_modified_requires_matching_cache_else_fallback() {
        let d = account_digest("acct");
        // Matching cache → served as Fresh, timestamp refreshed.
        let (res, persist) =
            resolve_catalog(FetchOutcome::NotModified, Some(entry(&d, 1)), Some(&d), 50);
        assert_eq!(res.source, CatalogSource::Fresh);
        assert_eq!(persist.unwrap().fetched_ms, 50);
        // No matching cache → fallback.
        let (res2, _) = resolve_catalog(FetchOutcome::NotModified, None, Some(&d), 50);
        assert_eq!(res2.source, CatalogSource::BuiltInFallback);
    }
}
