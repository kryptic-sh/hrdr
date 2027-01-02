//! The unified credential store: a single `$XDG_CONFIG_HOME/hrdr/auth.json`.
//!
//! One flat JSON map, provider name → a tagged [`AuthEntry`]: a raw API key, or
//! the OAuth tokens of the retired Codex login:
//!
//! ```json
//! {
//!   "openrouter": { "type": "key",   "key": "sk-or-..." },
//!   "openai":     { "type": "oauth", "access": "...", "refresh": "...",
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
//!   stale snapshot.

use std::collections::HashMap;
use std::path::{
    Path,
    PathBuf,
};
use std::sync::{
    LazyLock,
    Mutex,
};

use anyhow::{
    Context,
    Result,
};
use serde::{
    Deserialize,
    Serialize,
};
use tokio::sync::watch;

use crate::store_lock::StoreLock;

/// One stored credential for a provider: a raw API key, or the OAuth tokens of
/// the retired Codex login.
///
/// Internally tagged on `type` so the two shapes coexist in one flat map. Nothing
/// uses the tokens, and the variant stays all the same: [`load_map_at`] reads
/// the whole map or none of it, so a file that still holds them would lose every
/// key. `account_id` is `#[serde(default)]` for the entries saved without it.
///
/// Deliberately NO `Debug` derive: both variants hold live secrets, and a `{:?}`
/// (or `anyhow` context) must never leak them.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub(crate) enum AuthEntry {
    /// A raw API key.
    Key { key: String },
    /// The retired login's tokens.
    Oauth {
        access: String,
        refresh: String,
        /// Absolute expiry of `access`, in epoch milliseconds.
        expires_ms: u64,
        #[serde(default)]
        account_id: Option<String>,
    },
}

impl AuthEntry {
    /// The raw API key, if this is a [`AuthEntry::Key`].
    fn as_key(&self) -> Option<&str> {
        match self {
            AuthEntry::Key { key } => Some(key),
            AuthEntry::Oauth { .. } => None,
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
/// `false` when there is no such key.
pub(crate) fn remove_key_at(
    auth_json: &Path,
    provider: &str,
    expected: &str,
    unix_style_paths: bool,
) -> Result<bool> {
    let Some(held) = lock_for_removal(auth_json, unix_style_paths)? else {
        return Ok(false);
    };
    remove_entries(auth_json, &held, &[provider], unix_style_paths, |entry| {
        entry.as_key() == Some(expected)
    })
}

// ── The retired login ───────────────────────────────────────────────────────

/// Remove the OAuth tokens under any of `providers`, preserving other entries,
/// under the lock [`lock_for_removal`] gave: `false` when there are none. An API
/// key is never removed.
pub(crate) fn remove_oauth_at(
    auth_json: &Path,
    held: Option<StoreLock>,
    providers: &[&str],
    unix_style_paths: bool,
) -> Result<bool> {
    let Some(held) = held else {
        return Ok(false);
    };
    remove_entries(auth_json, &held, providers, unix_style_paths, |entry| {
        matches!(entry, AuthEntry::Oauth { .. })
    })
}

/// The lock a removal is made under, the same as a save's; `None` when there is
/// no file to remove from. Waiting for it blocks the thread.
pub(crate) fn lock_for_removal(
    auth_json: &Path,
    unix_style_paths: bool,
) -> Result<Option<StoreLock>> {
    if !auth_json.exists() {
        return Ok(None);
    }
    StoreLock::acquire(
        auth_json,
        crate::store_lock::StoreKind::SmallFileRewrite,
        unix_style_paths,
    )
    .map(Some)
}

/// Remove each of `providers`' entries that `doomed` picks, in one rewrite.
fn remove_entries(
    auth_json: &Path,
    _held: &StoreLock,
    providers: &[&str],
    unix_style_paths: bool,
    doomed: impl Fn(&AuthEntry) -> bool,
) -> Result<bool> {
    let shown = || hrdr_tools::display_path(auth_json, unix_style_paths);
    let text = std::fs::read_to_string(auth_json)
        .with_context(|| format!("reading credential store {}", shown()))?;
    let mut map: HashMap<String, AuthEntry> = serde_json::from_str(&text)
        .with_context(|| format!("parsing existing credential store {}", shown()))?;
    let removed: Vec<&str> = providers
        .iter()
        .copied()
        .filter(|provider| map.get(*provider).is_some_and(&doomed))
        .collect();
    if removed.is_empty() {
        return Ok(false);
    }
    for provider in &removed {
        map.remove(*provider);
    }
    let json = serde_json::to_vec_pretty(&map).context("serializing auth.json")?;
    crate::write_atomic(auth_json, &json).with_context(|| format!("writing {}", shown()))?;
    for provider in removed {
        bump_credential_epoch(provider);
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An entry of the retired login, as it was written.
    fn old_login() -> AuthEntry {
        AuthEntry::Oauth {
            access: r"access\untouched".to_string(),
            refresh: r"refresh\untouched".to_string(),
            expires_ms: 42,
            account_id: Some(r"account\untouched".to_string()),
        }
    }

    fn save_old_login(path: &Path, provider: &str) {
        save_entry_at(path, provider, old_login(), false).unwrap();
    }

    fn remove_old(path: &Path, providers: &[&str]) -> bool {
        let held = lock_for_removal(path, false).unwrap();
        remove_oauth_at(path, held, providers, false).unwrap()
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
        save_old_login(&path, "openai");
        assert!(!remove_key_at(&path, "openai", r"access\untouched", false).unwrap());
        assert!(load_map_at(&path)["openai"] == old_login());
    }

    #[test]
    fn removing_an_old_login_leaves_every_other_entry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        assert!(!remove_old(&path, &["openai"]));
        save_key_at(&path, "claude", "sk-claude", false).unwrap();
        save_old_login(&path, "xai");
        save_old_login(&path, "openai");
        save_old_login(&path, "chatgpt");
        save_key_at(&path, "codex", "sk-codex", false).unwrap();

        let names = ["openai", "chatgpt", "codex"];
        assert!(remove_old(&path, &names));
        let map = load_map_at(&path);
        assert!(!map.contains_key("openai"));
        assert!(!map.contains_key("chatgpt"));
        assert_eq!(map["codex"].as_key(), Some("sk-codex"));
        assert!(map["xai"] == old_login());
        assert_eq!(map["claude"].as_key(), Some("sk-claude"));
        assert!(!remove_old(&path, &names));

        // A key under the same name is not the old login.
        save_key_at(&path, "openai", "sk-openai", false).unwrap();
        assert!(!remove_old(&path, &names));
        assert_eq!(load_keys_at(&path)["openai"], "sk-openai");
    }

    /// Dropping the variant would empty a file that still holds such an entry.
    #[test]
    fn a_file_with_an_old_login_keeps_its_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        std::fs::write(
            &path,
            r#"{"openai":{"type":"oauth","access":"a","refresh":"r","expires_ms":9},
                "openrouter":{"type":"key","key":"sk-or"}}"#,
        )
        .unwrap();
        assert_eq!(load_keys_at(&path)["openrouter"], "sk-or");
        assert_eq!(load_keys_at(&path).get("openai"), None);
        save_key_at(&path, "claude", "sk-claude", false).unwrap();
        assert!(load_map_at(&path).contains_key("openai"));
    }

    fn save_fixture(path: &Path, style: bool) -> Result<()> {
        save_key_at(path, "opencode", r"key\untouched", style)
    }

    #[test]
    fn credential_save_failure_labels_follow_style() {
        for style in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let parent = dir.path().join("blocked");
            let original = b"not a directory";
            std::fs::write(&parent, original).unwrap();
            let path = parent.join("auth.json");
            let err = save_fixture(&path, style).unwrap_err();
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
                let err = save_fixture(&path, style).unwrap_err();
                assert_eq!(
                    err.to_string(),
                    format!("{reason} {}", hrdr_tools::display_path(&path, style))
                );
                assert_eq!(std::fs::read(&path).unwrap(), original);
                assert!(!format!("{err:#}").contains("untouched"));
            }

            let original = b"{}";
            std::fs::write(&path, original).unwrap();
            let lock =
                StoreLock::acquire(&path, crate::store_lock::StoreKind::SmallFileRewrite, style)
                    .unwrap();
            let lock_path = hrdr_llm::sibling_with_suffix(&path, ".lock");
            let lock_bytes = std::fs::read(&lock_path).unwrap();
            let err = save_fixture(&path, style).unwrap_err();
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

    #[cfg(windows)]
    #[test]
    fn credential_save_write_failure_labels_follow_style() {
        for style in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("auth.json");
            let original = b"{}";
            std::fs::write(&path, original).unwrap();
            let permissions = std::fs::metadata(&path).unwrap().permissions();
            let mut readonly = permissions.clone();
            readonly.set_readonly(true);
            std::fs::set_permissions(&path, readonly).unwrap();
            let result = save_fixture(&path, style);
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
                let map = load_map_at(&path);
                assert_eq!(
                    map.get("opencode").unwrap().as_key(),
                    Some(r"key\untouched")
                );
                assert!(!map.contains_key("zen"));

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
    fn an_old_login_entry_round_trips() {
        let json = serde_json::to_string(&old_login()).unwrap();
        assert!(serde_json::from_str::<AuthEntry>(&json).unwrap() == old_login());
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
    fn load_missing_file_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load_keys_at(&dir.path().join("auth.json")).is_empty());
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
        save_old_login(&path, "openai");
        remove_old(&path, &["openai"]);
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
