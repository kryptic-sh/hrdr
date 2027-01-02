//! The account's model list, `GET /v1/models`, and its cache.
//!
//! Only rows with `visibility: "list"` exist here, in the server's order. The
//! cache belongs to one account: the issued client id and the subject.

use std::path::{
    Path,
    PathBuf,
};
use std::time::Duration;

use anyhow::{
    Result,
    anyhow,
};
use serde::{
    Deserialize,
    Serialize,
};
use serde_json::{
    Value,
    json,
};

use super::{
    TurnAccount,
    plan_access,
    plan_allowed,
    signed_in_account,
};
use crate::chatgpt_models::{
    CatalogSource,
    ChatGptCatalogResult,
    ChatGptModel,
    ReadError,
    parse_catalog,
    read_body_capped,
};
use crate::chatgpt_sign_in::{
    ChatGptSignIn,
    Secret,
};

const CACHE_SCHEMA: u32 = 1;
const CACHE_TTL: Duration = Duration::from_secs(5 * 60);
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const RESPONSE_MAX_BYTES: usize = 10 * 1024 * 1024;

#[derive(Debug, Serialize, Deserialize)]
struct CacheFile {
    schema: u32,
    account_digest: String,
    fetched_ms: u64,
    models: Vec<ChatGptModel>,
}

fn account_digest(client_id: &str, sub: &str) -> String {
    crate::attachment_store::digest_hex(format!("{client_id}\0{sub}").as_bytes())
}

/// Keep `models` as the account's list, as a fetch would.
#[cfg(test)]
pub(super) fn cache_for_test(client_id: &str, sub: &str, models: Vec<ChatGptModel>) {
    let cache = CacheFile {
        schema: CACHE_SCHEMA,
        account_digest: account_digest(client_id, sub),
        fetched_ms: crate::unix_millis(),
        models,
    };
    write_cache(&cache_path().expect("a cache directory"), &cache).expect("writes the cache");
}

pub(super) fn cache_path() -> Option<PathBuf> {
    Some(
        hjkl_xdg::cache_dir("hrdr")
            .ok()?
            .join("chatgpt_plan_models.json"),
    )
}

fn load_cache(path: &Path) -> Option<CacheFile> {
    if path.metadata().ok()?.len() > RESPONSE_MAX_BYTES as u64 {
        return None;
    }
    let cache: CacheFile = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    (cache.schema == CACHE_SCHEMA).then_some(cache)
}

fn write_cache(path: &Path, cache: &CacheFile) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let json = serde_json::to_vec_pretty(cache)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    crate::write_atomic(path, &json)
}

/// What is cached about the plan model `slug`, whichever account listed it: its
/// window and capabilities are the model's own.
pub(crate) fn cached_model(slug: &str) -> Option<ChatGptModel> {
    load_cache(&cache_path()?)?
        .models
        .into_iter()
        .find(|model| model.slug == slug)
}

/// The account's cached list. `None` is "not known", never "nothing listed".
pub(crate) fn cached_listed(client_id: &str, sub: &str) -> Option<Vec<ChatGptModel>> {
    let cache = load_cache(&cache_path()?)?;
    (cache.account_digest == account_digest(client_id, sub) && !cache.models.is_empty())
        .then_some(cache.models)
}

/// The listed models of a `/v1/models` answer, in its order.
fn parse_listed(payload: &Value) -> Result<Vec<ChatGptModel>> {
    let rows = payload["models"]
        .as_array()
        .ok_or_else(|| anyhow!("the model list has no models array"))?;
    let listed: Vec<&Value> = rows
        .iter()
        .filter(|row| row["visibility"] == "list")
        .collect();
    parse_catalog(&json!({ "models": listed }))
}

/// The model to use where none was chosen: [`crate::CHATGPT_DEFAULT_MODEL`] if
/// the account lists it, else the first it lists.
pub(crate) fn chatgpt_plan_default_model(listed: &[String]) -> Option<&str> {
    listed
        .iter()
        .find(|slug| *slug == crate::CHATGPT_DEFAULT_MODEL)
        .or_else(|| listed.first())
        .map(String::as_str)
}

/// The active account's models, from a cache younger than five minutes unless
/// `force`. With no list to give, `models` is empty and `warning` says why.
pub async fn chatgpt_plan_model_catalog(force: bool) -> ChatGptCatalogResult {
    match ChatGptSignIn::from_user_dirs() {
        Ok(sign_in) => catalog(&sign_in, cache_path().as_deref(), force).await,
        Err(e) => without_a_list(None, format!("{e:#}"), false),
    }
}

/// The last good list, if there is one, else none.
fn without_a_list(
    cached: Option<CacheFile>,
    why: String,
    credential_rejected: bool,
) -> ChatGptCatalogResult {
    let (models, source) = match cached {
        Some(cache) if !credential_rejected => (cache.models, CatalogSource::Stale),
        _ => (Vec::new(), CatalogSource::BuiltInFallback),
    };
    ChatGptCatalogResult {
        models,
        source,
        warning: Some(format!("ChatGPT model list unavailable: {why}")),
        credential_rejected,
    }
}

fn fresh(models: Vec<ChatGptModel>) -> ChatGptCatalogResult {
    ChatGptCatalogResult {
        models,
        source: CatalogSource::Fresh,
        warning: None,
        credential_rejected: false,
    }
}

pub(super) async fn catalog(
    sign_in: &ChatGptSignIn,
    path: Option<&Path>,
    force: bool,
) -> ChatGptCatalogResult {
    catalog_as(sign_in, path, force, &TurnAccount::default()).await
}

/// [`catalog`] asked with the account `turn` pins, if it pins one.
pub(super) async fn catalog_as(
    sign_in: &ChatGptSignIn,
    path: Option<&Path>,
    force: bool,
    turn: &TurnAccount,
) -> ChatGptCatalogResult {
    let cached_for = |digest: &str| {
        path.and_then(load_cache)
            .filter(|cache| cache.account_digest == digest)
    };
    let access = match plan_access(sign_in, turn).await {
        Ok(access) => access,
        Err(e) => {
            // Nothing to send with: the active account's own last list.
            let cached = signed_in_account(sign_in)
                .ok()
                .flatten()
                .and_then(|a| cached_for(&account_digest(&a.client_id, a.sub.as_deref()?)));
            return without_a_list(cached, format!("{e:#}"), false);
        }
    };
    // The account of the token used, whichever is active by now.
    let digest = account_digest(&access.client_id, &access.sub);
    let cached = cached_for(&digest);
    let ttl_ms = CACHE_TTL.as_millis() as u64;
    if !force
        && let Some(cache) = &cached
        && crate::unix_millis().saturating_sub(cache.fetched_ms) < ttl_ms
    {
        return fresh(cache.models.clone());
    }
    let url = format!("{}/models", sign_in.api_base());
    let mut answer = fetch(&url, &access.token).await;
    if matches!(answer, Fetched::Refused(401)) {
        let renewed = sign_in
            .refresh_refused(&access.client_id, &access.token)
            .await
            .map_err(anyhow::Error::new)
            .and_then(plan_allowed);
        match renewed {
            Ok(access) => answer = fetch(&url, &access.token).await,
            Err(e) => return without_a_list(None, format!("{e:#}"), true),
        }
    }
    match answer {
        Fetched::Listed(models) if !models.is_empty() => {
            if let Some(path) = path {
                let cache = CacheFile {
                    schema: CACHE_SCHEMA,
                    account_digest: digest,
                    fetched_ms: crate::unix_millis(),
                    models: models.clone(),
                };
                // The list is good whether or not it could be kept.
                let _ = write_cache(path, &cache);
            }
            fresh(models)
        }
        Fetched::Listed(_) => without_a_list(cached, "it was empty".into(), false),
        Fetched::Refused(status) => {
            without_a_list(None, format!("OpenAI refused the sign-in ({status})"), true)
        }
        Fetched::Failed(why) => without_a_list(cached, why, false),
    }
}

enum Fetched {
    Listed(Vec<ChatGptModel>),
    /// `401` or `403`.
    Refused(u16),
    Failed(String),
}

async fn fetch(url: &str, token: &Secret) -> Fetched {
    // No redirect: the endpoint has none, and the token goes to it alone.
    let client = match hrdr_llm::client_builder()
        .timeout(HTTP_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
    {
        Ok(client) => client,
        Err(e) => return Fetched::Failed(format!("client build failed: {e}")),
    };
    let response = match client.get(url).bearer_auth(token.expose()).send().await {
        Ok(response) => response,
        Err(e) => return Fetched::Failed(format!("{:#}", anyhow::Error::new(e.without_url()))),
    };
    let status = response.status();
    if matches!(status.as_u16(), 401 | 403) {
        return Fetched::Refused(status.as_u16());
    }
    if !status.is_success() {
        return Fetched::Failed(format!("endpoint returned {status}"));
    }
    let body = match read_body_capped(Box::pin(response.bytes_stream()), RESPONSE_MAX_BYTES).await {
        Ok(body) => body,
        Err(ReadError::TooLarge) => return Fetched::Failed("the response was too large".into()),
        Err(ReadError::Transport(_)) => {
            return Fetched::Failed("the response could not be read".into());
        }
    };
    match serde_json::from_slice(&body)
        .ok()
        .and_then(|payload| parse_listed(&payload).ok())
    {
        Some(models) => Fetched::Listed(models),
        None => Fetched::Failed("malformed model list".into()),
    }
}
