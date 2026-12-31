//! One-shot polling: request budget, rate-limit pause, pagination and the
//! per-target event extraction that feeds the pending journal.
//!
//! A poll owns the per-watch lock, reads or creates the saved spec, advances
//! cursors/ETags only as each endpoint succeeds, and saves the whole state
//! (cursors plus newly journaled events) in one atomic write before returning
//! the pending events.

use std::path::Path;

use anyhow::{
    Result,
    anyhow,
    bail,
};
use jiff::ToSpan;
use serde_json::Value;

use hrdr_tools::ToolContext;

use super::events::{
    EventKind,
    NurtureEvent,
    event_id,
    is_self_authored,
    mentions_login,
    short_summary,
};
use super::gh::{
    GhRequest,
    GhRunner,
    GhUnavailable,
    GhVerdict,
    HttpResponse,
    classify,
    parse_http_response,
};
use super::poll_issue::poll_issue;
use super::poll_list::poll_repo;
use super::poll_mine::poll_mine_prs;
use super::poll_org::poll_org;
use super::poll_pr::poll_pr;
use super::state::{
    TargetState,
    WatchState,
    acquire_watch_lock,
    load_watch,
    save_watch,
    validate_watch_id,
};
use super::targets::NurtureTarget;

/// Why one poll stopped early.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ApiError {
    /// Authentication, scope, request or config failure: stop clearly.
    Fatal(String),
    /// GitHub answered 404: fatal for a watch's own target, skipped for one
    /// child of an expanded target.
    NotFound(String),
    /// Transient failure: stay quiet and back off.
    Transient(String),
    /// Rate limit: pause and go quiet.
    RateLimited(String),
    /// The poll's request budget is spent; stop quietly with partial progress.
    BudgetExhausted,
}

impl ApiError {
    pub(super) fn message(&self) -> Option<&str> {
        match self {
            Self::Fatal(message)
            | Self::NotFound(message)
            | Self::Transient(message)
            | Self::RateLimited(message) => Some(message),
            Self::BudgetExhausted => None,
        }
    }
}

/// A parsed JSON reply from GitHub, or a 304 Not Modified.
pub(super) enum Got {
    Ok {
        value: Value,
        etag: Option<String>,
        has_next: bool,
        date: Option<u64>,
    },
    NotModified,
}

/// Shared state for one poll's requests.
pub(super) struct PollCtx<'a> {
    pub(super) runner: &'a dyn GhRunner,
    pub(super) ctx: &'a ToolContext,
    pub(super) state: &'a mut WatchState,
    /// The nurture state root, for polls that keep their own cache beside the
    /// watch state (the org repo list).
    pub(super) state_dir: &'a Path,
    pub(super) now: u64,
    pub(super) budget: usize,
}

impl PollCtx<'_> {
    /// Reclassify a 404 from a secondary endpoint as a transient failure: only
    /// the primary fetch of a child resource (the PR object or a repository
    /// listing) means the child itself is gone. A secondary endpoint such as
    /// comments, reviews or check runs answering 404 must never look like a
    /// vanished child, so it becomes a transient error and records the poll's
    /// transient backoff like any other transient failure.
    pub(super) fn secondary(&mut self, error: ApiError) -> ApiError {
        match error {
            ApiError::NotFound(message) => {
                self.state.rate_limit.mark_transient(self.now);
                ApiError::Transient(message)
            }
            other => other,
        }
    }

    /// Make one rate-limit-aware request, updating the stored rate-limit state.
    pub(super) async fn request(
        &mut self,
        request: &GhRequest,
    ) -> std::result::Result<HttpResponse, ApiError> {
        if self.budget == 0 {
            return Err(ApiError::BudgetExhausted);
        }
        if self.state.rate_limit.is_paused(self.now) {
            return Err(ApiError::RateLimited(format!(
                "nurture poll paused until {} by an earlier rate limit or transient backoff",
                self.state.rate_limit.paused_until.unwrap_or(self.now)
            )));
        }
        self.budget -= 1;
        let output = match self.runner.run(request, self.ctx).await {
            Ok(output) => output,
            Err(err) => {
                if err.downcast_ref::<GhUnavailable>().is_some() {
                    return Err(ApiError::Fatal(format!("cannot run `gh`: {err}")));
                }
                self.state.rate_limit.mark_transient(self.now);
                return Err(ApiError::Transient(format!("`gh` failed: {err}")));
            }
        };
        let response = parse_http_response(&output.stdout);
        let exhausted = response
            .as_ref()
            .is_some_and(|resp| resp.header_u64("x-ratelimit-remaining") == Some(0));
        if let Some(resp) = &response {
            self.state.rate_limit.observe_headers(resp, self.now);
        }
        let verdict = classify(&output, response.as_ref());
        match verdict {
            GhVerdict::Ok | GhVerdict::NotModified => {
                self.state.rate_limit.mark_success(exhausted);
                Ok(response.expect("OK/NotModified verdict requires an HTTP response"))
            }
            GhVerdict::RateLimited(message) => {
                let retry_after = response
                    .as_ref()
                    .and_then(|resp| resp.header_u64("retry-after"));
                self.state
                    .rate_limit
                    .mark_rate_limited(self.now, retry_after);
                Err(ApiError::RateLimited(message))
            }
            GhVerdict::Transient(message) => {
                self.state.rate_limit.mark_transient(self.now);
                Err(ApiError::Transient(message))
            }
            GhVerdict::Fatal(message) => {
                // A 404 is typed so an expanded target's child poll can tell a
                // gone child from a failure; primary callers propagate it and
                // secondary endpoints reclassify it through `secondary`.
                if response.as_ref().is_some_and(|resp| resp.status == 404) {
                    Err(ApiError::NotFound(message))
                } else {
                    Err(ApiError::Fatal(message))
                }
            }
        }
    }

    /// GET one JSON resource, honouring `If-None-Match` when `etag` is known.
    pub(super) async fn get_json(
        &mut self,
        endpoint: &str,
        etag: Option<&str>,
    ) -> std::result::Result<Got, ApiError> {
        let request = GhRequest::get(endpoint).if_none_match(etag);
        let response = self.request(&request).await?;
        if response.status == 304 {
            return Ok(Got::NotModified);
        }
        let etag = response.header_str("etag").map(str::to_string);
        let has_next = has_next_link(&response);
        let date = response.date_seconds();
        let value: Value = serde_json::from_str(&response.body).map_err(|err| {
            ApiError::Transient(format!(
                "invalid JSON from GitHub endpoint {endpoint}: {err}"
            ))
        })?;
        Ok(Got::Ok {
            value,
            etag,
            has_next,
            date,
        })
    }
}

/// One paginated fetch: the items collected so far, the page to resume at
/// when the request budget stopped it, and the last page when it completed.
pub(super) struct PageBatch {
    pub items: Vec<Value>,
    pub last_page: u64,
    pub resume_page: u64,
    pub complete: bool,
    pub budget_stopped: bool,
    /// GitHub's `Date` response header from the first page fetched, in Unix
    /// seconds; a baseline walk uses it for its start time.
    pub first_date: Option<u64>,
}

/// Fetch list pages starting at `start_page`, following `Link: rel="next"`.
///
/// A request budget exhaustion inside the pages returns the pages fetched so
/// far with `complete = false` and `resume_page` pointing at the next page, so
/// the caller can persist a page cursor and resume on the next poll. Other
/// failures propagate.
pub(super) async fn fetch_pages_from(
    p: &mut PollCtx<'_>,
    path: &str,
    query: &[(&str, &str)],
    start_page: u64,
) -> std::result::Result<PageBatch, ApiError> {
    let mut page = start_page.max(1);
    let mut items = Vec::new();
    let mut first_date = None;
    loop {
        let page_text = page.to_string();
        let mut params: Vec<(&str, &str)> = query.to_vec();
        params.push(("per_page", "100"));
        params.push(("page", &page_text));
        let endpoint = endpoint_with_query(path, &params);
        match p.get_json(&endpoint, None).await {
            Ok(Got::Ok {
                value,
                has_next,
                date,
                ..
            }) => {
                if first_date.is_none() {
                    first_date = date;
                }
                let array = value.as_array().ok_or_else(|| {
                    ApiError::Transient(format!(
                        "expected a JSON array from GitHub endpoint {endpoint}"
                    ))
                })?;
                items.extend(array.iter().cloned());
                if !has_next {
                    return Ok(PageBatch {
                        items,
                        last_page: page,
                        resume_page: page,
                        complete: true,
                        budget_stopped: false,
                        first_date,
                    });
                }
                page = page.checked_add(1).ok_or_else(|| {
                    ApiError::Transient("GitHub pagination page counter overflowed".to_string())
                })?;
            }
            Ok(Got::NotModified) => {
                return Err(ApiError::Transient(format!(
                    "unexpected 304 from unpaginated list endpoint {endpoint}"
                )));
            }
            Err(ApiError::BudgetExhausted) => {
                return Ok(PageBatch {
                    items,
                    last_page: page.saturating_sub(1).max(1),
                    resume_page: page,
                    complete: false,
                    budget_stopped: true,
                    first_date,
                });
            }
            Err(err) => return Err(err),
        }
    }
}

/// `timestamp` moved one second earlier, so a `since` query overlaps the exact
/// second of the stored cursor (GitHub's `since` means "updated after" and
/// would otherwise miss a same-second later update). Unknown formats are kept
/// verbatim so a malformed cursor does not drop the filter.
pub(super) fn widened_since(timestamp: &str) -> String {
    let Ok(parsed) = timestamp.parse::<jiff::Timestamp>() else {
        return timestamp.to_string();
    };
    parsed
        .checked_sub(1.second())
        .map_or_else(|_| timestamp.to_string(), |ts| ts.to_string())
}

/// Whether an ISO-8601 timestamp is later than a baseline start recorded as
/// Unix seconds. Unknown or malformed timestamps are treated as pre-baseline,
/// so a fixture or odd cursor cannot emit a spurious event.
pub(super) fn timestamp_after(timestamp: Option<&str>, baseline_at: Option<u64>) -> bool {
    let Some(timestamp) = timestamp else {
        return false;
    };
    let Some(baseline_at) = baseline_at else {
        return false;
    };
    let Ok(parsed) = timestamp.parse::<jiff::Timestamp>() else {
        return false;
    };
    let Ok(secs) = i64::try_from(baseline_at) else {
        return false;
    };
    let Ok(start) = jiff::Timestamp::from_second(secs) else {
        return false;
    };
    parsed > start
}

/// Build `path?key=value&…` with RFC 3986 percent-encoding of every key/value.
pub(super) fn endpoint_with_query(path: &str, query: &[(&str, &str)]) -> String {
    if query.is_empty() {
        return path.to_string();
    }
    let mut out = String::with_capacity(path.len() + 32);
    out.push_str(path);
    out.push('?');
    for (index, (key, value)) in query.iter().enumerate() {
        if index > 0 {
            out.push('&');
        }
        out.push_str(&percent_encode(key));
        out.push('=');
        out.push_str(&percent_encode(value));
    }
    out
}

fn percent_encode(raw: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(raw.len());
    for byte in raw.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(*byte, b'-' | b'_' | b'.' | b'~') {
            out.push(*byte as char);
        } else {
            out.push('%');
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    out
}

fn has_next_link(response: &HttpResponse) -> bool {
    response.header_str("link").is_some_and(|link| {
        link.split(',')
            .any(|part| part.to_ascii_lowercase().contains("rel=\"next\""))
    })
}

/// One comment stream's saved cursor.
pub(super) struct CommentStream {
    pub path: String,
    pub kind: EventKind,
    pub initialized: bool,
    pub since: Option<String>,
    pub pending_since: Option<String>,
    pub baseline_at: Option<u64>,
    pub max_id: Option<u64>,
    pub page: u64,
}

/// The cursor after one comment-stream poll, complete or budget-stopped.
pub(super) struct CommentStreamOutcome {
    pub initialized: bool,
    pub since: Option<String>,
    pub pending_since: Option<String>,
    pub baseline_at: Option<u64>,
    pub max_id: Option<u64>,
    pub page: u64,
    pub budget_stopped: bool,
}

/// Poll a comments list: the first read records the baseline silently, later
/// reads emit one event per new comment (plus a `mention` when it @-mentions
/// us), and self-authored comments advance the cursor without an event. A
/// budget stop persists the page cursor and resumes there next poll.
pub(super) async fn poll_comment_stream(
    p: &mut PollCtx<'_>,
    viewer: &str,
    repo: &str,
    number: u64,
    stream: CommentStream,
) -> std::result::Result<CommentStreamOutcome, ApiError> {
    let mut query: Vec<(&str, &str)> = Vec::new();
    let widened = stream.since.as_deref().map(widened_since);
    if let Some(since) = &widened {
        query.push(("since", since.as_str()));
    }
    let batch = fetch_pages_from(p, &stream.path, &query, stream.page).await?;
    let baseline = !stream.initialized;
    let baseline_at = baseline.then(|| stream.baseline_at.or(batch.first_date).unwrap_or(p.now));
    let previous_max = stream.max_id;
    let mut max_id = previous_max;
    let mut latest_since = max_timestamp(stream.pending_since.clone(), stream.since.clone());
    for item in &batch.items {
        let Some(id) = item.get("id").and_then(Value::as_u64) else {
            continue;
        };
        let created = item
            .get("created_at")
            .and_then(Value::as_str)
            .map(str::to_string);
        let updated = item
            .get("updated_at")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| created.clone());
        // Edited old comments still advance the `since` cursor even though
        // they produce no new event, so the next poll does not redownload an
        // ever-growing page set.
        latest_since = max_timestamp(latest_since, updated);
        if !baseline && previous_max.is_some_and(|old| id <= old) {
            continue;
        }
        max_id = Some(max_id.map_or(id, |old| old.max(id)));
        if baseline && !timestamp_after(created.as_deref(), baseline_at) {
            continue;
        }
        let actor = item.pointer("/user/login").and_then(Value::as_str);
        if is_self_authored(actor, Some(viewer)) {
            continue;
        }
        let body = item.get("body").and_then(Value::as_str).unwrap_or("");
        let url = item.get("html_url").and_then(Value::as_str);
        let actor_label = actor.unwrap_or("someone");
        p.state.insert_pending(NurtureEvent {
            id: event_id(stream.kind, repo, number, &format!("comment:{id}")),
            kind: stream.kind,
            repo: repo.to_string(),
            number,
            actor: actor.map(str::to_string),
            url: url.map(str::to_string),
            timestamp: created.clone(),
            summary: short_summary(&format!("{actor_label} commented: {body}")),
        });
        if mentions_login(body, viewer) {
            p.state.insert_pending(NurtureEvent {
                id: event_id(
                    EventKind::Mention,
                    repo,
                    number,
                    &format!("{}:comment:{id}", stream.kind.as_str()),
                ),
                kind: EventKind::Mention,
                repo: repo.to_string(),
                number,
                actor: actor.map(str::to_string),
                url: url.map(str::to_string),
                timestamp: created,
                summary: short_summary(&format!("{actor_label} mentioned you: {body}")),
            });
        }
    }
    Ok(CommentStreamOutcome {
        initialized: if baseline { batch.complete } else { true },
        since: if batch.complete {
            latest_since.clone()
        } else {
            stream.since
        },
        pending_since: if batch.complete { None } else { latest_since },
        baseline_at: if baseline && !batch.complete {
            baseline_at
        } else {
            None
        },
        max_id,
        page: if batch.complete { 1 } else { batch.resume_page },
        budget_stopped: batch.budget_stopped,
    })
}

/// The later of two ISO-8601 timestamps (UTC timestamps sort lexicographically).
pub(super) fn max_timestamp(current: Option<String>, candidate: Option<String>) -> Option<String> {
    match (current, candidate) {
        (Some(a), Some(b)) => Some(if b > a { b } else { a }),
        (current, None) => current,
        (None, candidate) => candidate,
    }
}

/// One JSON object per event (JSONL), the shared shape of a `nurture_poll`
/// result and an armed watch's `WatchRun` report body.
pub(crate) fn events_jsonl(events: &[NurtureEvent]) -> Result<String> {
    let mut out = String::new();
    for event in events {
        out.push_str(&serde_json::to_string(event)?);
        out.push('\n');
    }
    Ok(out)
}

/// Run one poll of `watch_id`'s saved spec, creating/updating it when
/// `requested_targets` is given. Returns the watch's pending unacknowledged
/// events after the state was saved.
pub(crate) async fn poll_watch(
    runner: &dyn GhRunner,
    ctx: &ToolContext,
    state_dir: &Path,
    watch_id: &str,
    requested_targets: Option<Vec<NurtureTarget>>,
    now: u64,
) -> Result<Vec<NurtureEvent>> {
    validate_watch_id(watch_id)?;
    let _lock = acquire_watch_lock(state_dir, watch_id, ctx.unix_style_paths)?;
    poll_watch_locked(runner, ctx, state_dir, watch_id, requested_targets, now).await
}

/// [`poll_watch`] with the per-watch lock already held by the caller, for an
/// armed watcher that owns the lock for its lifetime.
pub(crate) async fn poll_watch_locked(
    runner: &dyn GhRunner,
    ctx: &ToolContext,
    state_dir: &Path,
    watch_id: &str,
    requested_targets: Option<Vec<NurtureTarget>>,
    now: u64,
) -> Result<Vec<NurtureEvent>> {
    validate_watch_id(watch_id)?;
    let mut state = match load_watch(state_dir, watch_id)? {
        Some(state) => state,
        None => {
            let targets = requested_targets.clone().ok_or_else(|| {
                anyhow!("no saved watch {watch_id:?}; pass `targets` to create it")
            })?;
            WatchState::new(watch_id, targets)
        }
    };
    if let Some(targets) = requested_targets {
        apply_targets(&mut state, targets)?;
    }
    if state.targets.is_empty() {
        bail!("watch {watch_id:?} has no targets; pass at least one target");
    }
    let max_targets = ctx.nurture.max_targets_per_watch;
    if state.targets.len() > max_targets {
        bail!(
            "watch {watch_id:?} has {} targets, over the configured \
             nurture.max_targets_per_watch cap of {max_targets}; split it into smaller watches",
            state.targets.len()
        );
    }
    state.notes.clear();
    state.last_poll_at = Some(now);
    if state.rate_limit.is_paused(now) {
        save_watch(state_dir, &state)?;
        return Ok(state.pending);
    }
    let budget = ctx.nurture.max_requests_per_poll;
    let outcome = {
        let mut poll_ctx = PollCtx {
            runner,
            ctx,
            state: &mut state,
            state_dir,
            now,
            budget,
        };
        poll_all_targets(&mut poll_ctx).await
    };
    match outcome {
        Ok(None) => {
            state.last_error = None;
            state.last_success_at = Some(now);
        }
        Ok(Some(target)) => {
            state.last_error = None;
            state.notes.push(format!(
                "poll stopped early: request budget exhausted at {target}; it resumes first on \
                 the next poll"
            ));
        }
        Err(error) => {
            if let ApiError::Fatal(message) | ApiError::NotFound(message) = &error {
                state.last_error = Some(message.clone());
                save_watch(state_dir, &state)?;
                return Err(anyhow!("{message}"));
            }
            state.last_error = error.message().map(str::to_string);
        }
    }
    save_watch(state_dir, &state)?;
    Ok(state.pending)
}

fn apply_targets(state: &mut WatchState, targets: Vec<NurtureTarget>) -> Result<()> {
    if targets.is_empty() {
        bail!("nurture_poll needs at least one target");
    }
    let mut seen = std::collections::BTreeSet::new();
    for target in &targets {
        if !seen.insert(target.id()) {
            bail!("duplicate target in watch spec: {}", target.label());
        }
    }
    state.targets = targets;
    let keep: std::collections::BTreeSet<String> =
        state.targets.iter().map(NurtureTarget::id).collect();
    state.targets_state.retain(|key, _| {
        keep.contains(key)
            || keep
                .iter()
                .any(|parent| super::poll_expand::is_child_state_key(parent, key))
    });
    Ok(())
}

async fn poll_all_targets(p: &mut PollCtx<'_>) -> std::result::Result<Option<String>, ApiError> {
    let viewer = match ensure_viewer_login(p).await {
        Ok(viewer) => viewer,
        Err(ApiError::BudgetExhausted) => return Ok(Some("viewer login".to_string())),
        Err(err) => return Err(err),
    };
    let targets = p.state.targets.clone();
    let len = targets.len();
    if len == 0 {
        return Ok(None);
    }
    if p.budget == 0 {
        let index = p.state.next_target_index % len;
        p.state.next_target_index = index;
        return Ok(Some(targets[index].label()));
    }
    let start = p.state.next_target_index % len;
    for offset in 0..len {
        let index = (start + offset) % len;
        let target = &targets[index];
        if p.budget == 0 {
            p.state.next_target_index = index;
            return Ok(Some(target.label()));
        }
        let budget_before = p.budget;
        let result = match target {
            NurtureTarget::Issue { repo, number } => poll_issue(p, &viewer, repo, *number).await,
            NurtureTarget::Pr { repo, number } => {
                poll_pr(p, &viewer, repo, *number, &target.id()).await
            }
            NurtureTarget::MinePrs { repo } => poll_mine_prs(p, &viewer, repo, &target.id()).await,
            NurtureTarget::Repo { .. } => poll_repo(p, &viewer, target).await,
            NurtureTarget::Org { .. } => poll_org(p, &viewer, target).await,
        };
        if p.budget < budget_before {
            p.state.next_target_index = (index + 1) % len;
        }
        match result {
            Ok(()) => {}
            Err(ApiError::BudgetExhausted) => {
                p.state.next_target_index = index;
                return Ok(Some(target.label()));
            }
            Err(err) => return Err(err),
        }
    }
    Ok(None)
}

async fn ensure_viewer_login(p: &mut PollCtx<'_>) -> std::result::Result<String, ApiError> {
    if let Some(login) = &p.state.viewer_login {
        return Ok(login.clone());
    }
    let value = match p.get_json("user", None).await? {
        Got::Ok { value, .. } => value,
        Got::NotModified => {
            return Err(ApiError::Transient(
                "unexpected 304 from GitHub `/user`".to_string(),
            ));
        }
    };
    let login = value
        .get("login")
        .and_then(Value::as_str)
        .filter(|login| !login.is_empty())
        .ok_or_else(|| ApiError::Transient("GitHub `/user` response named no login".to_string()))?
        .to_string();
    p.state.viewer_login = Some(login.clone());
    Ok(login)
}

/// Parse a target's saved state, defaulting to baseline-empty.
pub(super) fn target_state(state: &WatchState, key: &str) -> TargetState {
    state.targets_state.get(key).cloned().unwrap_or_default()
}
