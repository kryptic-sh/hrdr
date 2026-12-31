//! The org repo-list cache: `<state-dir>/orgs/<org>.json` (owner-only),
//! refreshed when older than `nurture.org_repo_cache_refresh_secs`.
//!
//! The cache holds the last complete repository list plus the progress of an
//! interrupted refresh, so a refresh cut short by the per-poll request budget
//! resumes at its stored page instead of restarting and never starving the
//! repositories it already listed. A cache file that is missing, unreadable,
//! unparsable, of another schema version or naming an invalid repository is
//! discarded and rewritten by the next refresh; a valid but stale list is kept
//! and served while a refresh fails.

use std::path::{
    Path,
    PathBuf,
};

use anyhow::{
    Context,
    Result,
    bail,
};
use serde::{
    Deserialize,
    Serialize,
};
use serde_json::Value;

use super::targets::{
    is_org_name,
    is_repo_name,
};

/// Schema version of a saved org repo-list cache file.
const ORG_CACHE_VERSION: u32 = 1;

/// Subdirectory of the nurture state root holding cached org repo lists.
const ORGS_DIR: &str = "orgs";

/// One repository entry of an org's cached list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct OrgRepo {
    pub full_name: String,
    #[serde(default)]
    pub archived: bool,
    #[serde(default)]
    pub fork: bool,
}

impl OrgRepo {
    /// Parse one repository object from GitHub's org repos listing, refusing an
    /// entry whose `full_name` is not an `owner/name` slug.
    pub(super) fn from_json(item: &Value) -> Option<Self> {
        let full_name = item.get("full_name").and_then(Value::as_str)?.trim();
        if !is_repo_name(full_name) {
            return None;
        }
        Some(Self {
            full_name: full_name.to_string(),
            archived: item
                .get("archived")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            fork: item.get("fork").and_then(Value::as_bool).unwrap_or(false),
        })
    }
}

/// One org's cached repository list and refresh progress.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct OrgRepoCache {
    #[serde(default = "current_version")]
    pub version: u32,
    pub org: String,
    /// When the last complete refresh finished (Unix seconds); `None` until one
    /// has.
    #[serde(default)]
    pub fetched_at: Option<u64>,
    /// The last complete repository list, kept as a stale fallback while a
    /// refresh fails.
    #[serde(default)]
    pub repos: Vec<OrgRepo>,
    /// Next page of an interrupted refresh; `1` when no refresh is in progress.
    #[serde(default = "one")]
    pub next_page: u64,
    /// Repositories accumulated by an interrupted refresh.
    #[serde(default)]
    pub pending: Vec<OrgRepo>,
}

impl OrgRepoCache {
    /// An empty cache for `org`, with no repository list fetched yet.
    pub(super) fn new(org: &str) -> Self {
        Self {
            version: ORG_CACHE_VERSION,
            org: org.to_string(),
            fetched_at: None,
            repos: Vec::new(),
            next_page: 1,
            pending: Vec::new(),
        }
    }

    /// Whether an interrupted refresh left pages to resume from.
    pub(super) fn refresh_in_progress(&self) -> bool {
        self.next_page > 1 || !self.pending.is_empty()
    }
}

fn current_version() -> u32 {
    ORG_CACHE_VERSION
}

fn one() -> u64 {
    1
}

/// Path of the cache file for `org`, validated as a single slug so an org name
/// can never escape the orgs directory.
pub(super) fn org_cache_path(state_dir: &Path, org: &str) -> Result<PathBuf> {
    if !is_org_name(org) {
        bail!("invalid org name {org:?} for the org repo cache");
    }
    Ok(state_dir.join(ORGS_DIR).join(format!("{org}.json")))
}

/// Load `org`'s cache; `None` when the file is missing, unreadable, unparsable,
/// names another org or schema version, or holds an entry whose `full_name` is
/// not an `owner/name` slug.
pub(super) fn load_org_cache(state_dir: &Path, org: &str) -> Option<OrgRepoCache> {
    let path = org_cache_path(state_dir, org).ok()?;
    let text = std::fs::read_to_string(&path).ok()?;
    let cache: OrgRepoCache = serde_json::from_str(&text).ok()?;
    if cache.version != ORG_CACHE_VERSION || !cache.org.eq_ignore_ascii_case(org) {
        return None;
    }
    // Re-validate persisted repository names: the file is on disk, so a
    // hand-edited or corrupted entry must not reach request paths.
    if cache
        .repos
        .iter()
        .chain(cache.pending.iter())
        .any(|repo| !is_repo_name(&repo.full_name))
    {
        return None;
    }
    Some(cache)
}

/// Atomically persist `cache` (owner-only on Unix, in an owner-only `orgs`
/// directory).
pub(super) fn save_org_cache(state_dir: &Path, cache: &OrgRepoCache) -> Result<()> {
    let path = org_cache_path(state_dir, &cache.org)?;
    crate::auth::create_dir_owner_only(state_dir)
        .with_context(|| format!("creating nurture state dir {}", state_dir.display()))?;
    let dir = state_dir.join(ORGS_DIR);
    crate::auth::create_dir_owner_only(&dir)
        .with_context(|| format!("creating org cache dir {}", dir.display()))?;
    let mut bytes = serde_json::to_vec_pretty(cache)?;
    bytes.push(b'\n');
    crate::auth::write_atomic(&path, &bytes)
        .with_context(|| format!("writing org cache {}", path.display()))?;
    Ok(())
}
