//! Defaults for the `nurture` GitHub watch tools (`[nurture]` in `config.toml`).
//!
//! The structured table is parsed by `hrdr-agent`'s config loader and carried
//! on [`crate::ToolContext`] to the tools, which never write config.

use serde::{
    Deserialize,
    Serialize,
};

/// Default seconds between polls of an armed watch, with jitter.
pub const DEFAULT_NURTURE_POLL_INTERVAL_SECS: u64 = 60;

/// Default cap on targets in one watch spec. Each PR target costs several
/// requests, so this stays well under the request budget.
pub const DEFAULT_NURTURE_MAX_TARGETS_PER_WATCH: usize = 10;

/// Default cap on `gh` requests one poll may spend across every target.
pub const DEFAULT_NURTURE_MAX_REQUESTS: usize = 120;

/// Default age, in seconds, after which an org target's cached repository list
/// is refreshed from GitHub.
pub const DEFAULT_NURTURE_ORG_REPO_CACHE_REFRESH_SECS: u64 = 900;

/// Minimum accepted [`NurtureConfig::max_requests_per_poll`]: enough for the
/// worst-case PR poll — the PR object, the base head-commit lookup, a fork
/// head's commit lookup in its head repository, timeline events, issue
/// comments, review comments, reviews, check-runs and commit status — so later
/// stages are never permanently starved by a tight budget.
pub const MIN_NURTURE_MAX_REQUESTS: usize = 9;

/// The `[nurture]` table: defaults only. Watch specs, cursors and pending events
/// live in the user state directory under `nurture/`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NurtureConfig {
    /// Seconds between polls of an armed watch; a poll interval of `0` is
    /// invalid in config.
    pub poll_interval_secs: u64,
    /// Most targets one watch spec may carry.
    pub max_targets_per_watch: usize,
    /// Most `gh` requests one poll may spend across every target; at least
    /// [`MIN_NURTURE_MAX_REQUESTS`].
    pub max_requests_per_poll: usize,
    /// Seconds before an org target's cached repository list is fetched again;
    /// a `0` is invalid in config.
    pub org_repo_cache_refresh_secs: u64,
    /// Repositories (`owner/name`) the user owns, where the skill's playbooks
    /// allow triage actions. Empty by default: read and report only.
    pub owned_repos: Vec<String>,
}

impl Default for NurtureConfig {
    fn default() -> Self {
        Self {
            poll_interval_secs: DEFAULT_NURTURE_POLL_INTERVAL_SECS,
            max_targets_per_watch: DEFAULT_NURTURE_MAX_TARGETS_PER_WATCH,
            max_requests_per_poll: DEFAULT_NURTURE_MAX_REQUESTS,
            org_repo_cache_refresh_secs: DEFAULT_NURTURE_ORG_REPO_CACHE_REFRESH_SECS,
            owned_repos: Vec::new(),
        }
    }
}
