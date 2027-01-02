//! The unified credential store: a single `$XDG_CONFIG_HOME/hrdr/auth.json`.
//!
//! One flat JSON map, provider name → a tagged [`AuthEntry`] that is *either* a
//! raw API key or a set of OAuth tokens:
//!
//! ```json
//! {
//!   "openrouter": { "type": "key",   "key": "sk-or-..." },
//!   "chatgpt":    { "type": "oauth", "access": "...", "refresh": "...",
//!                   "expires_ms": 1750000000000, "account_id": "..." }
//! }
//! ```
//!
//! ## Discipline
//!
//! * Writes go through [`crate::write_atomic`] — `0600` on unix, atomic rename,
//!   a reader never sees a partial write.
//! * The containing directory is tightened to `0700`
//!   ([`crate::auth::create_dir_owner_only`]).
//! * Every mutating operation holds the cross-process
//!   [`StoreLock`](crate::store_lock::StoreLock) on `auth.json` across the whole
//!   read-modify-write, so concurrent writers serialize instead of racing on a
//!   stale snapshot. One lock on `auth.json` serializes *all* credential
//!   writes (keys and OAuth alike).

use std::collections::HashMap;
use std::path::{
    Path,
    PathBuf,
};
use std::sync::{
    LazyLock,
    Mutex,
};
use std::time::SystemTime;

use anyhow::{
    Context,
    Result,
};
use serde::{
    Deserialize,
    Serialize,
};
use tokio::sync::watch;

use crate::OAuthCreds;
use crate::store_lock::StoreLock;

/// One stored credential for a provider: either a raw API key or OAuth tokens.
///
/// Internally tagged on `type` so the two shapes coexist in one flat map and a
/// reader can tell them apart. `account_id` is optional (`#[serde(default)]`) so
/// an OAuth entry saved without it still parses.
///
/// Deliberately NO `Debug` derive: both variants hold live secrets (the `Key`'s
/// raw API key, the `Oauth`'s bearer + refresh tokens), and a `{:?}` (or `anyhow`
/// context) must never leak them. Mirrors [`OAuthCreds`]/[`crate::oauth::OAuthAccess`],
/// which omit `Debug` for the same reason.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub(crate) enum AuthEntry {
    /// A raw API key.
    Key { key: String },
    /// OAuth tokens. Mirrors [`OAuthCreds`].
    Oauth {
        access: String,
        refresh: String,
        /// Absolute expiry of `access`, in epoch milliseconds.
        expires_ms: u64,
        #[serde(default)]
        account_id: Option<String>,
    },
}

impl From<OAuthCreds> for AuthEntry {
    fn from(c: OAuthCreds) -> Self {
        AuthEntry::Oauth {
            access: c.access,
            refresh: c.refresh,
            expires_ms: c.expires_ms,
            account_id: c.account_id,
        }
    }
}

impl AuthEntry {
    /// The raw API key, if this is a [`AuthEntry::Key`].
    fn as_key(&self) -> Option<&str> {
        match self {
            AuthEntry::Key { key } => Some(key),
            AuthEntry::Oauth { .. } => None,
        }
    }

    /// The OAuth credentials, if this is an [`AuthEntry::Oauth`].
    fn as_oauth(&self) -> Option<OAuthCreds> {
        match self {
            AuthEntry::Oauth {
                access,
                refresh,
                expires_ms,
                account_id,
            } => Some(OAuthCreds {
                access: access.clone(),
                refresh: refresh.clone(),
                expires_ms: *expires_ms,
                account_id: account_id.clone(),
            }),
            AuthEntry::Key { .. } => None,
        }
    }
}

/// Path to the unified credential store (`~/.config/hrdr/auth.json`), if `HOME`
/// is set.
pub(crate) fn store_path() -> Option<PathBuf> {
    Some(crate::config_dir()?.join("auth.json"))
}

// ── Credential-change notifications ─────────────────────────────────────────

/// Per-auth-store-key generation bumped after every successful save.
///
/// A `watch` channel rather than a bare counter so a waiter cannot miss a save
/// that lands between its failed request and the start of its wait: the watch
/// always retains the latest value, and [`wait_for_credential_change`] checks
/// the current value before waiting for the next change.
///
/// Only writes through this store bump the generation; an external edit of
/// `auth.json` is picked up by the next refresh or startup, not as a live
/// notification.
static CREDENTIAL_EPOCHS: LazyLock<Mutex<HashMap<String, watch::Sender<u64>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Subscribe to `key`'s generation, creating the channel on first use.
fn credential_watch(key: &str) -> watch::Receiver<u64> {
    let mut epochs = CREDENTIAL_EPOCHS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    epochs
        .entry(key.to_string())
        .or_insert_with(|| watch::channel(0).0)
        .subscribe()
}

/// The current credential-change generation for `key` (the auth-store key, e.g.
/// `"openai"` or `"opencode"`).
pub(crate) fn credential_epoch(key: &str) -> u64 {
    *credential_watch(key).borrow()
}

/// Wait until `key`'s credential generation differs from `since` and return the
/// new generation. Returns immediately when a save already happened after
/// `since` was read.
pub(crate) async fn wait_for_credential_change(key: &str, since: u64) -> u64 {
    let mut rx = credential_watch(key);
    *rx.wait_for(|epoch| *epoch != since)
        .await
        .unwrap_or_else(|_| unreachable!("the epoch sender lives for the process"))
}

/// Publish a successful credential save for `key` to every waiter.
fn bump_credential_epoch(key: &str) {
    let mut epochs = CREDENTIAL_EPOCHS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    epochs
        .entry(key.to_string())
        .or_insert_with(|| watch::channel(0).0)
        .send_modify(|epoch| *epoch = epoch.wrapping_add(1));
}

// ── Whole-map read/write ────────────────────────────────────────────────────

/// Load the whole `provider → AuthEntry` map at `auth_json`. Best-effort: an
/// empty map on a missing/unreadable/corrupt file — a load never fails.
fn load_map_at(auth_json: &Path) -> HashMap<String, AuthEntry> {
    std::fs::read_to_string(auth_json)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// Insert/replace one `key → entry` in the store at `auth_json` (atomic,
/// `0600`), preserving every other entry. The locked-RMW core that backs every
/// save.
///
/// Concurrent *writers* are serialized by the [`StoreLock`]: the read-modify-
/// write runs entirely under the lock, so a second process re-reads the merged
/// store the first one wrote rather than racing on a stale snapshot. Two writers
/// adding *different* providers both survive; two targeting the *same* provider
/// are last-writer-wins (the later login is the fresher credential).
///
/// Refuses to clobber a store it cannot parse: an existing but malformed
/// `auth.json` yields an error and is left byte-for-byte intact, so a corrupt
/// file is never silently overwritten.
fn save_entry_at(
    auth_json: &Path,
    key: &str,
    entry: AuthEntry,
    unix_style_paths: bool,
) -> Result<()> {
    let parent = auth_json.parent().unwrap_or(Path::new("."));
    crate::auth::create_dir_owner_only(parent).with_context(|| {
        format!(
            "creating {}",
            hrdr_tools::display_path(parent, unix_style_paths)
        )
    })?;
    // Acquire the write lock BEFORE the read and hold it across the whole
    // read-modify-write. `_lock` releases on drop (normal return, `?`, panic).
    let _lock = StoreLock::acquire(
        auth_json,
        crate::store_lock::StoreKind::SmallFileRewrite,
        unix_style_paths,
    )?;
    let mut map: HashMap<String, AuthEntry> = match std::fs::read_to_string(auth_json) {
        Ok(text) => serde_json::from_str(&text).with_context(|| {
            format!(
                "parsing existing credential store {}",
                hrdr_tools::display_path(auth_json, unix_style_paths)
            )
        })?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => HashMap::new(),
        Err(e) => {
            return Err(e).with_context(|| {
                format!(
                    "reading credential store {}",
                    hrdr_tools::display_path(auth_json, unix_style_paths)
                )
            });
        }
    };
    map.insert(key.to_string(), entry);
    let json = serde_json::to_vec_pretty(&map).context("serializing auth.json")?;
    crate::write_atomic(auth_json, &json).with_context(|| {
        format!(
            "writing {}",
            hrdr_tools::display_path(auth_json, unix_style_paths)
        )
    })?;
    bump_credential_epoch(key);
    Ok(())
}

// ── Key entries ─────────────────────────────────────────────────────────────

/// All `provider → api_key` pairs in the store (OAuth entries excluded).
pub(crate) fn load_keys_at(auth_json: &Path) -> HashMap<String, String> {
    load_map_at(auth_json)
        .iter()
        .filter_map(|(k, v)| Some((k.clone(), v.as_key()?.to_string())))
        .collect()
}

/// Store `provider`'s raw API `token`, preserving other entries.
pub(crate) fn save_key_at(
    auth_json: &Path,
    provider: &str,
    token: &str,
    unix_style_paths: bool,
) -> Result<()> {
    save_entry_at(
        auth_json,
        provider,
        AuthEntry::Key {
            key: token.to_string(),
        },
        unix_style_paths,
    )
}

/// Remove `provider`'s API key if it is `expected`, preserving other entries:
/// `false` when there is no such key. Compared and removed under the same lock
/// as a save.
pub(crate) fn remove_key_at(
    auth_json: &Path,
    provider: &str,
    expected: &str,
    unix_style_paths: bool,
) -> Result<bool> {
    let shown = || hrdr_tools::display_path(auth_json, unix_style_paths);
    if !auth_json.exists() {
        return Ok(false);
    }
    let _lock = StoreLock::acquire(
        auth_json,
        crate::store_lock::StoreKind::SmallFileRewrite,
        unix_style_paths,
    )?;
    let text = std::fs::read_to_string(auth_json)
        .with_context(|| format!("reading credential store {}", shown()))?;
    let mut map: HashMap<String, AuthEntry> = serde_json::from_str(&text)
        .with_context(|| format!("parsing existing credential store {}", shown()))?;
    if map.get(provider).and_then(AuthEntry::as_key) != Some(expected) {
        return Ok(false);
    }
    map.remove(provider);
    let json = serde_json::to_vec_pretty(&map).context("serializing auth.json")?;
    crate::write_atomic(auth_json, &json).with_context(|| format!("writing {}", shown()))?;
    bump_credential_epoch(provider);
    Ok(true)
}

// ── OAuth entries ───────────────────────────────────────────────────────────

/// The cached whole-map load, keyed by file path: each entry is the path's
/// `modified()` time at read time plus the parsed map it produced.
type OauthLoadCache = HashMap<PathBuf, (SystemTime, HashMap<String, AuthEntry>)>;

/// Process-local cache for [`load_oauth_entry_at`]: the last-read whole map (per
/// path) plus the `modified()` time of the file it came from. A hit skips the
/// per-round `read_to_string` + parse of the whole store, which otherwise runs
/// before every model call while ChatGPT OAuth is in force.
///
/// Keyed by path rather than a single global slot so the test harness's parallel
/// `#[test]`s cannot clobber each other's entries (each test writes and reads its
/// own tempdir `auth.json`). In production hrdr uses exactly one `auth.json`
/// path, so the map holds one entry.
///
/// Coarse-clock caveat, stated honestly: on a filesystem whose mtime granularity
/// is coarser than the write spacing, a write landing in the same tick as the
/// last read is missed and the cache serves the pre-write map. For this path
/// that degrades gracefully — a stale *expired* token triggers one extra
/// refresh, a stale *unexpired* token is used for at most one round — which is
/// why this cache does not need the `mtime_granularity_is_fine` probe that
/// `hrdr-tools/src/memory.rs` uses for its durability-critical cache.
static OAUTH_LOAD_CACHE: LazyLock<Mutex<OauthLoadCache>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// The stored OAuth credentials for `provider`, if the entry exists and is an
/// OAuth (not key) entry.
///
/// Cached by path + mtime (see [`OAUTH_LOAD_CACHE`]): unchanged file → the
/// cached map is served without re-reading disk. The locked read-modify-write
/// save paths must always read fresh disk state, so the cache lives HERE, only
/// on this read — [`load_map_at`] is never cached. A stat failure (a missing or
/// unreadable file) is a miss, exactly the pre-cache empty-map behaviour: a
/// deleted store means no credentials, and logout-by-delete must take effect
/// without a restart — the cache never serves a file that is gone.
pub(crate) fn load_oauth_entry_at(auth_json: &Path, provider: &str) -> Option<OAuthCreds> {
    let mtime = std::fs::metadata(auth_json).and_then(|m| m.modified()).ok();
    let mut cache = OAUTH_LOAD_CACHE.lock().unwrap_or_else(|p| p.into_inner());
    if let Some((cached_mtime, map)) = cache.get(auth_json)
        && mtime == Some(*cached_mtime)
    {
        return map.get(provider).and_then(AuthEntry::as_oauth);
    }
    let map = load_map_at(auth_json);
    if let Some(mtime) = mtime {
        cache.insert(auth_json.to_path_buf(), (mtime, map.clone()));
    }
    map.get(provider).and_then(AuthEntry::as_oauth)
}

/// Clear the process-local [`OAUTH_LOAD_CACHE`] — test isolation: a test that
/// writes `auth.json` and then loads it must start from an empty cache, or a
/// recycled tempdir path landing in the same coarse mtime tick as a previous
/// test's write could serve that test's map.
#[cfg(test)]
pub(crate) fn reset_oauth_cache_for_test() {
    OAUTH_LOAD_CACHE
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clear();
}

/// Serialize the tests that touch [`OAUTH_LOAD_CACHE`] against each other.
///
/// The harness runs `#[test]`s on parallel threads, and every affected test
/// starts with [`reset_oauth_cache_for_test`] — if two run at once, one test's
/// reset wipes the other's freshly cached entry mid-assertion. The cache test
/// notices first (it asserts the cache's own contents), but any of them would
/// be nondeterministic. Hold the returned guard for the whole test body so each
/// test's cache lifecycle is its own.
#[cfg(test)]
pub(crate) fn oauth_cache_test_guard() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|p| p.into_inner())
}

/// Store `provider`'s OAuth `creds`, preserving other entries.
pub(crate) fn save_oauth_entry_at(
    auth_json: &Path,
    provider: &str,
    creds: &OAuthCreds,
    unix_style_paths: bool,
) -> Result<()> {
    save_entry_at(
        auth_json,
        provider,
        AuthEntry::from(creds.clone()),
        unix_style_paths,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn oauth(access: &str, refresh: &str, expires_ms: u64, account: Option<&str>) -> OAuthCreds {
        OAuthCreds {
            access: access.to_string(),
            refresh: refresh.to_string(),
            expires_ms,
            account_id: account.map(str::to_string),
        }
    }

    #[test]
    fn removing_a_key_leaves_other_entries_and_an_oauth_login() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        assert!(!remove_key_at(&path, "openai", "sk-openai", false).unwrap());
        save_key_at(&path, "openai", "sk-openai", false).unwrap();
        save_key_at(&path, "claude", "sk-claude", false).unwrap();
        assert!(!remove_key_at(&path, "openai", "sk-older", false).unwrap());
        assert!(remove_key_at(&path, "openai", "sk-openai", false).unwrap());
        let keys = load_keys_at(&path);
        assert_eq!(keys.get("openai"), None);
        assert_eq!(keys["claude"], "sk-claude");
        save_oauth_entry_at(&path, "openai", &oauth("a", "r", 1, None), false).unwrap();
        assert!(!remove_key_at(&path, "openai", "a", false).unwrap());
        assert!(std::fs::read_to_string(&path).unwrap().contains("openai"));
    }

    fn save_fixture(path: &Path, oauth_entry: bool, style: bool) -> Result<()> {
        if oauth_entry {
            save_oauth_entry_at(
                path,
                "openai",
                &oauth(
                    r"access\untouched",
                    r"refresh\untouched",
                    42,
                    Some(r"account\untouched"),
                ),
                style,
            )
        } else {
            save_key_at(path, "opencode", r"key\untouched", style)
        }
    }

    #[test]
    fn credential_save_failure_labels_follow_style() {
        for style in [false, true] {
            for oauth_entry in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let parent = dir.path().join("blocked");
                let original = b"not a directory";
                std::fs::write(&parent, original).unwrap();
                let path = parent.join("auth.json");
                let err = save_fixture(&path, oauth_entry, style).unwrap_err();
                assert_eq!(
                    err.to_string(),
                    format!("creating {}", hrdr_tools::display_path(&parent, style))
                );
                assert_eq!(std::fs::read(&parent).unwrap(), original);

                let path = dir.path().join("auth.json");
                for (original, reason) in [
                    (&b"\xff\xfe"[..], "reading credential store"),
                    (
                        &b"{ not valid json\n"[..],
                        "parsing existing credential store",
                    ),
                ] {
                    std::fs::write(&path, original).unwrap();
                    let err = save_fixture(&path, oauth_entry, style).unwrap_err();
                    assert_eq!(
                        err.to_string(),
                        format!("{reason} {}", hrdr_tools::display_path(&path, style))
                    );
                    assert_eq!(std::fs::read(&path).unwrap(), original);
                    assert!(!format!("{err:#}").contains("untouched"));
                }

                let original = b"{}";
                std::fs::write(&path, original).unwrap();
                let lock = StoreLock::acquire(
                    &path,
                    crate::store_lock::StoreKind::SmallFileRewrite,
                    style,
                )
                .unwrap();
                let lock_path = hrdr_llm::sibling_with_suffix(&path, ".lock");
                let lock_bytes = std::fs::read(&lock_path).unwrap();
                let err = save_fixture(&path, oauth_entry, style).unwrap_err();
                assert_eq!(
                    err.to_string(),
                    format!(
                        "timed out acquiring lock {} (held by another process?)",
                        hrdr_tools::display_path(&lock_path, style)
                    )
                );
                assert_eq!(std::fs::read(&path).unwrap(), original);
                assert_eq!(std::fs::read(&lock_path).unwrap(), lock_bytes);
                drop(lock);
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn credential_save_write_failure_labels_follow_style() {
        for style in [false, true] {
            for oauth_entry in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("auth.json");
                let original = b"{}";
                std::fs::write(&path, original).unwrap();
                let permissions = std::fs::metadata(&path).unwrap().permissions();
                let mut readonly = permissions.clone();
                readonly.set_readonly(true);
                std::fs::set_permissions(&path, readonly).unwrap();
                let result = save_fixture(&path, oauth_entry, style);
                std::fs::set_permissions(&path, permissions).unwrap();
                let err = result.unwrap_err();
                assert_eq!(
                    err.to_string(),
                    format!("writing {}", hrdr_tools::display_path(&path, style))
                );
                assert_eq!(std::fs::read(&path).unwrap(), original);
                assert!(!format!("{err:#}").contains("untouched"));
            }
        }
    }

    #[test]
    fn credential_save_wrappers_preserve_values_and_canonical_keys() {
        const CHILD: &str = "HRDR_CREDENTIAL_SAVE_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "auth_store::tests::credential_save_wrappers_preserve_values_and_canonical_keys", "--nocapture"])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        {
            for style in [false, true] {
                let path = crate::save_auth_token("zen", r"key\untouched", style).unwrap();
                let creds = oauth(
                    r"access\untouched",
                    r"refresh\untouched",
                    42,
                    Some(r"account\untouched"),
                );
                assert_eq!(
                    crate::save_oauth_for(
                        crate::ResolvedProviderKind::ChatGptOAuth,
                        "codex",
                        &creds,
                        style
                    )
                    .unwrap(),
                    path
                );
                crate::save_oauth_for(
                    crate::ResolvedProviderKind::Custom,
                    "custom\\provider",
                    &creds,
                    style,
                )
                .unwrap();
                let map = load_map_at(&path);
                assert_eq!(
                    map.get("opencode").unwrap().as_key(),
                    Some(r"key\untouched")
                );
                assert!(map.get("openai").unwrap().as_oauth() == Some(creds.clone()));
                assert!(map.get("custom\\provider").unwrap().as_oauth() == Some(creds.clone()));
                assert!(!map.contains_key("zen"));
                assert!(!map.contains_key("codex"));

                // Aliases save under their canonical store key and read back
                // through that spelling alone.
                assert_eq!(
                    crate::save_auth_token("anthropic", "sk-claude", style).unwrap(),
                    path
                );
                assert_eq!(
                    crate::save_auth_token("chatgpt", "sk-chatgpt", style).unwrap(),
                    path
                );
                let map = load_map_at(&path);
                assert_eq!(map.get("claude").unwrap().as_key(), Some("sk-claude"));
                assert_eq!(map.get("openai").unwrap().as_key(), Some("sk-chatgpt"));
                assert!(!map.contains_key("anthropic"));
                assert!(!map.contains_key("chatgpt"));
                assert_eq!(crate::auth_token("anthropic").as_deref(), Some("sk-claude"));
                assert_eq!(crate::auth_token("claude").as_deref(), Some("sk-claude"));
                assert_eq!(crate::auth_token("chatgpt").as_deref(), Some("sk-chatgpt"));
                assert_eq!(crate::auth_token("openai").as_deref(), Some("sk-chatgpt"));

                // A store entry left under a raw alias spelling is not read: an
                // alias resolves through [`crate::auth_key`] alone.
                save_key_at(&path, "infr", "sk-legacy-local", false).unwrap();
                assert_eq!(
                    crate::auth_token("infr"),
                    None,
                    "a raw `infr` entry is not read through a raw-name fallback"
                );
                assert_eq!(
                    crate::auth_token("local"),
                    None,
                    "nor does an `infr` entry answer for `local`"
                );
            }
        }
    }

    // ── Schema round-trips ───────────────────────────────────────────────────

    #[test]
    fn key_entry_round_trips() {
        let e = AuthEntry::Key {
            key: "sk-abc".to_string(),
        };
        let json = serde_json::to_string(&e).unwrap();
        assert_eq!(json, r#"{"type":"key","key":"sk-abc"}"#);
        assert!(serde_json::from_str::<AuthEntry>(&json).unwrap() == e);
    }

    #[test]
    fn oauth_entry_round_trips() {
        let e = AuthEntry::from(oauth("acc", "ref", 123, Some("acct")));
        let json = serde_json::to_string(&e).unwrap();
        let back: AuthEntry = serde_json::from_str(&json).unwrap();
        assert!(back == e);
        assert!(back.as_oauth() == Some(oauth("acc", "ref", 123, Some("acct"))));
    }

    #[test]
    fn oauth_entry_without_account_id_still_parses() {
        // `account_id` is `#[serde(default)]` — an entry missing it deserializes
        // with `account_id: None`.
        let json = r#"{"type":"oauth","access":"a","refresh":"r","expires_ms":9}"#;
        let e: AuthEntry = serde_json::from_str(json).unwrap();
        assert!(e.as_oauth() == Some(oauth("a", "r", 9, None)));
    }

    #[test]
    fn mixed_map_round_trips() {
        let mut map: HashMap<String, AuthEntry> = HashMap::new();
        map.insert(
            "openrouter".to_string(),
            AuthEntry::Key {
                key: "sk-or".to_string(),
            },
        );
        map.insert(
            "chatgpt".to_string(),
            AuthEntry::from(oauth("acc", "ref", 1, Some("acct"))),
        );
        let json = serde_json::to_vec_pretty(&map).unwrap();
        let back: HashMap<String, AuthEntry> = serde_json::from_slice(&json).unwrap();
        assert!(back == map);
    }

    // ── Save / load ──────────────────────────────────────────────────────────

    #[test]
    fn save_and_load_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        save_key_at(&path, "openai", "sk-oai", false).unwrap();
        // A second key coexists; re-saving one preserves the other.
        save_key_at(&path, "openrouter", "sk-or", false).unwrap();
        save_key_at(&path, "openai", "sk-oai-2", false).unwrap();
        let keys = load_keys_at(&path);
        assert_eq!(keys.get("openai").map(String::as_str), Some("sk-oai-2"));
        assert_eq!(keys.get("openrouter").map(String::as_str), Some("sk-or"));
    }

    #[test]
    fn save_and_load_oauth() {
        let _guard = oauth_cache_test_guard();
        reset_oauth_cache_for_test();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        let creds = oauth("acc", "ref", 42, Some("acct"));
        save_oauth_entry_at(&path, "chatgpt", &creds, false).unwrap();
        assert!(load_oauth_entry_at(&path, "chatgpt") == Some(creds));
        // A key entry is not returned as OAuth, and vice-versa.
        save_key_at(&path, "openai", "sk-oai", false).unwrap();
        assert!(load_oauth_entry_at(&path, "openai").is_none());
        assert_eq!(load_keys_at(&path).get("chatgpt"), None);
    }

    #[test]
    fn keys_and_oauth_share_one_file() {
        let _guard = oauth_cache_test_guard();
        reset_oauth_cache_for_test();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        save_key_at(&path, "openrouter", "sk-or", false).unwrap();
        save_oauth_entry_at(&path, "chatgpt", &oauth("acc", "ref", 1, None), false).unwrap();
        // Both live in one map: the key survives an OAuth write and vice-versa.
        assert_eq!(
            load_keys_at(&path).get("openrouter").map(String::as_str),
            Some("sk-or")
        );
        assert_eq!(load_oauth_entry_at(&path, "chatgpt").unwrap().access, "acc");
    }

    #[test]
    fn load_missing_file_is_empty() {
        let _guard = oauth_cache_test_guard();
        reset_oauth_cache_for_test();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        assert!(load_keys_at(&path).is_empty());
        assert!(load_oauth_entry_at(&path, "chatgpt").is_none());
    }

    /// The cache serves only an existing, unchanged file. A rewrite (an mtime
    /// bump) must be picked up, never served stale; a missing file is a miss —
    /// a deleted store means no credentials (logout-by-delete must take effect
    /// without a restart); and the test-only reset empties the cache so a later
    /// same-path write is re-read.
    #[test]
    fn oauth_load_cache_hits_only_on_unchanged_files() {
        let _guard = oauth_cache_test_guard();
        reset_oauth_cache_for_test();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        let creds = oauth("acc", "ref", 42, Some("acct"));
        save_oauth_entry_at(&path, "chatgpt", &creds, false).unwrap();
        // First load reads disk and populates the cache.
        assert!(load_oauth_entry_at(&path, "chatgpt") == Some(creds.clone()));
        assert!(
            OAUTH_LOAD_CACHE.lock().unwrap().contains_key(&path),
            "the first load populated the cache"
        );
        assert!(
            load_oauth_entry_at(&path, "chatgpt") == Some(creds.clone()),
            "an unchanged file keeps resolving from the cache"
        );
        // A rewrite bumps the mtime: the new credentials must come through.
        let newer = oauth("acc2", "ref2", 43, Some("acct2"));
        save_oauth_entry_at(&path, "chatgpt", &newer, false).unwrap();
        assert!(
            load_oauth_entry_at(&path, "chatgpt") == Some(newer),
            "an mtime change invalidates the cache"
        );
        // A deleted store means no credentials — the cache must not serve a
        // file that is gone.
        std::fs::remove_file(&path).unwrap();
        assert!(
            load_oauth_entry_at(&path, "chatgpt").is_none(),
            "a deleted auth.json reads as no credentials, not as stale cache"
        );
        // ...and the reset empties the cache, so a later same-path write is
        // re-read rather than served from a recycled tempdir entry.
        reset_oauth_cache_for_test();
        assert!(OAUTH_LOAD_CACHE.lock().unwrap().is_empty());
        assert!(load_oauth_entry_at(&path, "chatgpt").is_none());
    }

    #[test]
    fn save_refuses_to_replace_a_malformed_store() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        let original = b"{ not valid json\n";
        std::fs::write(&path, original).unwrap();
        let err = save_key_at(&path, "openai", "sk", false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("parsing existing credential store"), "{err}");
        assert_eq!(std::fs::read(&path).unwrap(), original);
    }

    #[test]
    fn save_leaves_no_temp_or_lock_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        save_key_at(&path, "openai", "sk", false).unwrap();
        save_oauth_entry_at(&path, "chatgpt", &oauth("a", "r", 1, None), false).unwrap();
        let leftovers: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n != "auth.json")
            .collect();
        assert!(leftovers.is_empty(), "unexpected files left: {leftovers:?}");
    }

    // ── Permissions (unix) ───────────────────────────────────────────────────

    #[cfg(unix)]
    #[test]
    fn saved_file_is_owner_only_and_dir_is_0700() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        // A nested dir that does not exist yet, so the save creates it 0700.
        let cfg_dir = tmp.path().join("hrdr");
        let path = cfg_dir.join("auth.json");
        save_key_at(&path, "openai", "sk", false).unwrap();
        let file_mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(file_mode & 0o777, 0o600, "credential file must be 0600");
        let dir_mode = std::fs::metadata(&cfg_dir).unwrap().permissions().mode();
        assert_eq!(dir_mode & 0o777, 0o700, "credential dir must be 0700");
    }

    // ── Credential-change notifications ─────────────────────────────────────

    /// A save notifies only the key it changed: an unrelated provider's save
    /// must not wake (and retry) a waiter for another provider.
    #[tokio::test]
    async fn credential_changes_notify_only_the_saved_auth_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        let saved_since = credential_epoch("test-watch-saved");
        let other_since = credential_epoch("test-watch-other");

        save_key_at(&path, "test-watch-other", "sk-other", false).unwrap();
        assert_eq!(
            credential_epoch("test-watch-other"),
            other_since.wrapping_add(1)
        );
        assert_eq!(credential_epoch("test-watch-saved"), saved_since);

        let not_woken = tokio::time::timeout(
            std::time::Duration::from_millis(50),
            wait_for_credential_change("test-watch-saved", saved_since),
        )
        .await;
        assert!(
            not_woken.is_err(),
            "an unrelated key's save must not wake this waiter"
        );

        save_key_at(&path, "test-watch-saved", "sk-saved", false).unwrap();
        let next = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            wait_for_credential_change("test-watch-saved", saved_since),
        )
        .await
        .expect("saving the watched key wakes its waiter");
        assert_eq!(next, saved_since.wrapping_add(1));
    }

    // ── Concurrency ──────────────────────────────────────────────────────────

    #[test]
    fn concurrent_writers_different_providers_all_preserved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        save_key_at(&path, "seed", "sk-seed", false).unwrap();
        let n = 16;
        let handles: Vec<_> = (0..n)
            .map(|i| {
                let path = path.clone();
                std::thread::spawn(move || {
                    save_key_at(&path, &format!("p{i}"), &format!("sk-{i}"), false).unwrap();
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let keys = load_keys_at(&path);
        assert_eq!(keys.get("seed").map(String::as_str), Some("sk-seed"));
        for i in 0..n {
            assert_eq!(
                keys.get(&format!("p{i}")).map(String::as_str),
                Some(format!("sk-{i}").as_str()),
                "writer {i}'s entry survived"
            );
        }
    }
}
