//! Per-watch persisted state: the saved spec, per-target cursors/ETags and
//! snapshots, rate-limit state, and the pending event journal.
//!
//! One JSON file per watch lives at `<state-root>/nurture/watches/<watch-id>.json`
//! (owner-only, atomically rewritten), with the per-watch lock as its sibling
//! `.lock`. A poll advances cursors and inserts new events into the journal in
//! the same atomic write, so a crash or failed save neither loses an event nor
//! advances past one that was never journaled.

use std::collections::{
    BTreeMap,
    BTreeSet,
};
use std::path::{
    Path,
    PathBuf,
};

use anyhow::{
    Context,
    Result,
    anyhow,
    bail,
};
use serde::{
    Deserialize,
    Serialize,
};

use crate::store_lock::{
    LockHolder,
    StoreKind,
    StoreLock,
};

use super::events::NurtureEvent;
use super::gh::HttpResponse;
use super::targets::NurtureTarget;

/// Schema version of a saved watch-state file.
pub(crate) const WATCH_STATE_VERSION: u32 = 1;

/// Subdirectory of the nurture state root holding watch files and their locks.
const WATCHES_DIR: &str = "watches";

/// Maximum random jitter added to a rate-limit or transient backoff pause, in
/// seconds.
const BACKOFF_JITTER_MAX_SECS: u64 = 5;

/// First transient-failure backoff delay, in seconds; doubles per consecutive
/// failure up to [`TRANSIENT_BACKOFF_MAX_SECS`].
const TRANSIENT_BACKOFF_BASE_SECS: u64 = 5;

/// Cap on transient-failure backoff, in seconds.
const TRANSIENT_BACKOFF_MAX_SECS: u64 = 300;

fn current_version() -> u32 {
    WATCH_STATE_VERSION
}

/// Default state root: `<user state dir>/hrdr/nurture`
/// (`$XDG_STATE_HOME/hrdr/nurture`, else the platform's user state dir).
pub(crate) fn default_state_dir() -> Option<PathBuf> {
    hjkl_xdg::state_dir("hrdr")
        .ok()
        .map(|dir| dir.join("nurture"))
}

/// Validate a watch id used as a file name and in tool arguments: 1–64 ASCII
/// letters, digits, `-`, `_` or `.`, starting with a letter or digit. No path
/// separators, so a watch id can never escape the watches directory.
pub(crate) fn validate_watch_id(watch_id: &str) -> Result<()> {
    let valid = (1..=64).contains(&watch_id.len())
        && watch_id
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
        && watch_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if !valid {
        bail!(
            "invalid watch_id {watch_id:?}: use 1-64 characters from letters, digits, `-`, `_` \
             or `.`, starting with a letter or digit (no path separators)"
        );
    }
    Ok(())
}

/// One saved watch: its spec plus every cursor and pending event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WatchState {
    #[serde(default = "current_version")]
    pub version: u32,
    pub watch_id: String,
    pub targets: Vec<NurtureTarget>,
    #[serde(default)]
    pub viewer_login: Option<String>,
    #[serde(default)]
    pub last_poll_at: Option<u64>,
    #[serde(default)]
    pub last_success_at: Option<u64>,
    #[serde(default)]
    pub last_error: Option<String>,
    /// Non-error status notes, such as target kinds kept in the spec but not
    /// polled yet, or a poll that stopped early on its request budget.
    #[serde(default)]
    pub notes: Vec<String>,
    /// Next target index for round-robin polling, so a tight request budget
    /// resumes at the following target instead of starving the tail.
    #[serde(default)]
    pub next_target_index: usize,
    #[serde(default)]
    pub rate_limit: RateLimitState,
    #[serde(default)]
    pub targets_state: BTreeMap<String, TargetState>,
    #[serde(default)]
    pub pending: Vec<NurtureEvent>,
}

impl WatchState {
    pub(crate) fn new(watch_id: &str, targets: Vec<NurtureTarget>) -> Self {
        Self {
            version: WATCH_STATE_VERSION,
            watch_id: watch_id.to_string(),
            targets,
            viewer_login: None,
            last_poll_at: None,
            last_success_at: None,
            last_error: None,
            notes: Vec::new(),
            next_target_index: 0,
            rate_limit: RateLimitState::default(),
            targets_state: BTreeMap::new(),
            pending: Vec::new(),
        }
    }

    /// Enter `event` in the pending journal unless an event with the same
    /// stable id is already pending. Returns whether it was added.
    pub(crate) fn insert_pending(&mut self, event: NurtureEvent) -> bool {
        if self.pending.iter().any(|pending| pending.id == event.id) {
            return false;
        }
        self.pending.push(event);
        true
    }

    /// Drop the acknowledged ids from the pending journal. Returns
    /// `(acknowledged, not_pending)`, both deduplicated in request order.
    pub(crate) fn ack(&mut self, ids: &[String]) -> (Vec<String>, Vec<String>) {
        let mut acknowledged = Vec::new();
        let mut not_pending = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        for id in ids {
            if !seen.insert(id.as_str()) {
                continue;
            }
            if let Some(index) = self.pending.iter().position(|event| &event.id == id) {
                self.pending.remove(index);
                acknowledged.push(id.clone());
            } else {
                not_pending.push(id.clone());
            }
        }
        (acknowledged, not_pending)
    }
}

/// Per-target cursors, ETags and last-seen snapshots. `None` means this target
/// has not had its baseline read yet; the first read records the baseline
/// without emitting events.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct TargetState {
    pub object_etag: Option<String>,
    pub html_url: Option<String>,
    pub comments_initialized: bool,
    pub comments_since: Option<String>,
    /// Latest comment timestamp seen on a partially fetched comments page,
    /// folded into `comments_since` once pagination completes.
    pub comments_pending_since: Option<String>,
    /// Poll time of the first baseline page; comments created later are emitted
    /// while the resumed baseline is still walking.
    pub comments_baseline_at: Option<u64>,
    pub comments_max_id: Option<u64>,
    pub comments_page: u64,
    pub review_comments_initialized: bool,
    pub review_comments_since: Option<String>,
    pub review_comments_pending_since: Option<String>,
    pub review_comments_baseline_at: Option<u64>,
    pub review_comments_max_id: Option<u64>,
    pub review_comments_page: u64,
    pub reviews_initialized: bool,
    pub reviews_max_id: Option<u64>,
    pub reviews_page: u64,
    /// Poll/response time of the first baseline reviews page; reviews submitted
    /// later are emitted while the resumed baseline is still walking.
    pub reviews_baseline_at: Option<u64>,
    pub review_states: BTreeMap<String, String>,
    pub events_initialized: bool,
    pub events_max_id: Option<u64>,
    /// Poll time of the first baseline events page; events created later are
    /// emitted while the resumed baseline is still walking.
    pub events_baseline_at: Option<u64>,
    /// Last timeline-events page fetched; the next poll resumes there because
    /// events are append-only and ascending by id.
    pub events_page: u64,
    /// Whether timeline events still need a fetch/reconcile even if the primary
    /// object returns 304.
    pub events_reconcile: bool,
    /// State derived from the primary object ("open", "closed", "merged").
    pub object_state: Option<String>,
    /// Event-derived PR state ("open", "closed", "merged") so a `merged` +
    /// `closed` pair for one merge emits at most one `pr.state` event and a
    /// missed event is reconciled on later 304s.
    pub pr_state: Option<String>,
    /// Event-derived issue state ("open", "closed") for the same reconciliation.
    pub issue_state: Option<String>,
    pub mergeable: Option<bool>,
    pub head_sha: Option<String>,
    pub head_author_sha: Option<String>,
    pub head_author: Option<String>,
    pub merged: Option<bool>,
    pub ci_sha: Option<String>,
    pub ci_conclusion: Option<String>,
    /// Latest item update timestamp seen by a `repo` listing; subsequent polls
    /// ask GitHub only for items updated since then.
    pub repo_since: Option<String>,
    /// Latest item timestamp seen on a partially fetched `repo` listing page,
    /// folded into `repo_since` once pagination completes.
    pub repo_pending_since: Option<String>,
    /// Poll time of the first baseline `repo` page; items created later are
    /// emitted while the resumed baseline is still walking.
    pub repo_baseline_at: Option<u64>,
    /// Page cursor for a `repo` listing (baseline or `since` scan).
    pub repo_page: u64,
    /// Whether the first full `repo` listing baseline has completed.
    pub repo_baseline_done: bool,
    pub known_items: Option<BTreeSet<u64>>,
    /// Round-robin index into an expanded target's children (org repositories,
    /// `mine_prs` pull requests); the child at this index is polled first next.
    pub child_index: usize,
    /// Next page of an in-progress `mine_prs` authored-PR listing; 1 when idle.
    pub mine_list_page: u64,
    /// Authored open pull requests accumulated across a partially fetched
    /// `mine_prs` listing, folded into `mine_open` once the listing completes.
    pub mine_list_pending: Option<BTreeSet<u64>>,
    /// Authored open pull requests from the last completed `mine_prs` listing.
    pub mine_open: Option<BTreeSet<u64>>,
    /// Pull requests open at an earlier listing but absent from the latest one,
    /// kept until they have been polled once for their close/merge transition.
    pub mine_dropping: BTreeSet<u64>,
}

/// GitHub rate-limit state and the pause/backoff a poll honours before making
/// another request.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct RateLimitState {
    pub limit: Option<u64>,
    pub remaining: Option<u64>,
    pub reset_at: Option<u64>,
    pub resource: Option<String>,
    pub retry_after_secs: Option<u64>,
    pub paused_until: Option<u64>,
    pub consecutive_failures: u32,
}

impl RateLimitState {
    /// Record the rate-limit headers of one response. Exhausting the remaining
    /// budget with a future reset pauses until that reset (plus jitter).
    pub(crate) fn observe_headers(&mut self, response: &HttpResponse, now: u64) {
        if let Some(value) = response.header_u64("x-ratelimit-limit") {
            self.limit = Some(value);
        }
        if let Some(value) = response.header_u64("x-ratelimit-remaining") {
            self.remaining = Some(value);
        }
        if let Some(value) = response.header_u64("x-ratelimit-reset") {
            self.reset_at = Some(value);
        }
        if let Some(value) = response.header_str("x-ratelimit-resource") {
            self.resource = Some(value.to_string());
        }
        if let Some(value) = response.header_u64("retry-after") {
            self.retry_after_secs = Some(value);
        }
        if self.remaining == Some(0)
            && let Some(reset) = self.reset_at.filter(|reset| *reset > now)
        {
            self.pause_for(now, reset - now);
        }
    }

    /// Mark a rate-limit response and pause until `retry_after` (or the reset
    /// time) plus jitter.
    pub(crate) fn mark_rate_limited(&mut self, now: u64, retry_after: Option<u64>) {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        let wait = retry_after
            .or(self.retry_after_secs)
            .or_else(|| self.reset_at.map(|reset| reset.saturating_sub(now)))
            .unwrap_or(1)
            .max(1);
        self.pause_for(now, wait);
    }

    /// Mark a transient failure (5xx, network, timeout) and back off with
    /// jitter, doubling per consecutive failure.
    pub(crate) fn mark_transient(&mut self, now: u64) {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        let base = transient_backoff_secs(self.consecutive_failures);
        self.paused_until = Some(now.saturating_add(base).saturating_add(jitter()));
    }

    /// Record a successful response. Clears the transient backoff; a pause for
    /// an exhausted rate-limit window stays until its reset.
    pub(crate) fn mark_success(&mut self, rate_limit_exhausted: bool) {
        self.consecutive_failures = 0;
        if !rate_limit_exhausted {
            self.retry_after_secs = None;
            self.paused_until = None;
        }
    }

    /// Whether a poll at `now` must wait before making a request.
    pub(crate) fn is_paused(&self, now: u64) -> bool {
        self.paused_until.is_some_and(|until| now < until)
    }

    fn pause_for(&mut self, now: u64, secs: u64) {
        let until = now.saturating_add(secs).saturating_add(jitter());
        self.paused_until = Some(self.paused_until.map_or(until, |old| old.max(until)));
    }
}

/// Backoff delay for the `failures`-th consecutive transient failure, before
/// jitter.
pub(crate) fn transient_backoff_secs(failures: u32) -> u64 {
    let exponent = failures.saturating_sub(1).min(6);
    TRANSIENT_BACKOFF_BASE_SECS
        .saturating_mul(1u64 << exponent)
        .min(TRANSIENT_BACKOFF_MAX_SECS)
}

fn jitter() -> u64 {
    rand::random_range(0..=BACKOFF_JITTER_MAX_SECS)
}

fn watches_dir(state_dir: &Path) -> PathBuf {
    state_dir.join(WATCHES_DIR)
}

/// Path of the saved state file for `watch_id`.
pub(crate) fn watch_path(state_dir: &Path, watch_id: &str) -> PathBuf {
    watches_dir(state_dir).join(format!("{watch_id}.json"))
}

/// Load the saved watch, or `None` when no state file exists for it.
pub(crate) fn load_watch(state_dir: &Path, watch_id: &str) -> Result<Option<WatchState>> {
    validate_watch_id(watch_id)?;
    let path = watch_path(state_dir, watch_id);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(err).with_context(|| format!("reading watch state {}", path.display()));
        }
    };
    let state: WatchState = serde_json::from_str(&text)
        .with_context(|| format!("parsing watch state {}", path.display()))?;
    if state.watch_id != watch_id {
        bail!(
            "watch state {} names watch {:?}, expected {watch_id:?}",
            path.display(),
            state.watch_id
        );
    }
    if state.version != WATCH_STATE_VERSION {
        bail!(
            "watch state {} has unsupported version {} (this hrdr reads version {})",
            path.display(),
            state.version,
            WATCH_STATE_VERSION
        );
    }
    Ok(Some(state))
}

/// Atomically persist a watch's state (owner-only on Unix).
pub(crate) fn save_watch(state_dir: &Path, state: &WatchState) -> Result<()> {
    validate_watch_id(&state.watch_id)?;
    ensure_state_dirs(state_dir)?;
    let mut bytes = serde_json::to_vec_pretty(state)?;
    bytes.push(b'\n');
    let path = watch_path(state_dir, &state.watch_id);
    crate::auth::write_atomic(&path, &bytes)
        .with_context(|| format!("writing watch state {}", path.display()))?;
    Ok(())
}

/// Create (and tighten owner-only) the nurture state root and its `watches`
/// subdirectory.
fn ensure_state_dirs(state_dir: &Path) -> Result<()> {
    crate::auth::create_dir_owner_only(state_dir)
        .with_context(|| format!("creating nurture state dir {}", state_dir.display()))?;
    let dir = watches_dir(state_dir);
    crate::auth::create_dir_owner_only(&dir)
        .with_context(|| format!("creating nurture watch dir {}", dir.display()))?;
    Ok(())
}

/// Every saved watch, sorted by watch id.
pub(crate) fn list_watches(state_dir: &Path) -> Result<Vec<WatchState>> {
    let dir = watches_dir(state_dir);
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => {
            return Err(err).with_context(|| format!("reading watch dir {}", dir.display()));
        }
    };
    let mut watches = Vec::new();
    for entry in entries {
        let entry = entry.with_context(|| format!("reading watch dir {}", dir.display()))?;
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        if let Some(state) = load_watch(state_dir, stem)? {
            watches.push(state);
        }
    }
    watches.sort_by(|a, b| a.watch_id.cmp(&b.watch_id));
    Ok(watches)
}

/// Take the per-watch lock, reaping a stale one and naming the live holder on
/// contention.
pub(crate) fn acquire_watch_lock(
    state_dir: &Path,
    watch_id: &str,
    unix_style_paths: bool,
) -> Result<StoreLock> {
    validate_watch_id(watch_id)?;
    ensure_state_dirs(state_dir)?;
    StoreLock::try_acquire(
        &watch_path(state_dir, watch_id),
        StoreKind::NurtureWatch,
        unix_style_paths,
    )
    .map_err(|err| anyhow!("locking nurture watch {watch_id:?}: {err}"))
}

/// The live lock owner recorded for `watch_id`, if a lock file exists and its
/// recorded process is still running.
pub(crate) fn lock_holder(state_dir: &Path, watch_id: &str) -> Option<LockHolder> {
    StoreLock::current_live_holder(&watch_path(state_dir, watch_id))
}
