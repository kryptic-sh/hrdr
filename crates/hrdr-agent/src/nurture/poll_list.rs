//! The `repo` listing: watch a repository's items for newly opened issues/PRs
//! (`item.opened`), applying the repo target's author/label/kind/state filters.
//! An `org` target expands each of its repositories into the same listing with
//! the default filters.

use serde_json::Value;

use super::events::{
    EventKind,
    NurtureEvent,
    event_id,
    is_self_authored,
    short_summary,
};
use super::poll::{
    ApiError,
    PollCtx,
    fetch_pages_from,
    max_timestamp,
    target_state,
    timestamp_after,
    widened_since,
};
use super::targets::{
    ItemState,
    NurtureTarget,
};

/// The whole-repository filters a `repo` listing applies locally.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RepoFilters {
    pub include_issues: bool,
    pub include_prs: bool,
    pub authors: Vec<String>,
    pub labels: Vec<String>,
    pub state: ItemState,
}

impl Default for RepoFilters {
    /// The filters an `org` target's expanded repositories use: every open
    /// issue and PR, any author, any label.
    fn default() -> Self {
        Self {
            include_issues: true,
            include_prs: true,
            authors: Vec::new(),
            labels: Vec::new(),
            state: ItemState::Open,
        }
    }
}

/// Poll a `repo` target's listing under its own filters and state key.
pub(super) async fn poll_repo(
    p: &mut PollCtx<'_>,
    viewer: &str,
    target: &NurtureTarget,
) -> std::result::Result<(), ApiError> {
    let NurtureTarget::Repo {
        repo,
        include_issues,
        include_prs,
        authors,
        labels,
        state,
    } = target
    else {
        unreachable!("poll_repo is called only for a repo target");
    };
    let filters = RepoFilters {
        include_issues: *include_issues,
        include_prs: *include_prs,
        authors: authors.clone(),
        labels: labels.clone(),
        state: *state,
    };
    poll_repo_listing(p, viewer, repo, &target.id(), &filters).await
}

/// Poll one repository's item listing under `key`, applying `filters`.
pub(super) async fn poll_repo_listing(
    p: &mut PollCtx<'_>,
    viewer: &str,
    repo: &str,
    key: &str,
    filters: &RepoFilters,
) -> std::result::Result<(), ApiError> {
    let mut ts = target_state(p.state, key);
    let path = format!("repos/{repo}/issues");
    // Fetch every state so an item that later matches a state filter is still
    // remembered as already seen; the target's state filter applies locally.
    // After the baseline only items updated since the last seen timestamp are
    // requested, widened by one second so a same-second later update is not
    // missed.
    let mut query: Vec<(&str, &str)> = vec![("state", "all")];
    let widened = ts.repo_since.as_deref().map(widened_since);
    if let Some(since) = &widened {
        query.push(("since", since.as_str()));
    }
    let baseline = !ts.repo_baseline_done;
    let batch = fetch_pages_from(p, &path, &query, ts.repo_page.max(1)).await?;
    let baseline_at = if baseline {
        Some(ts.repo_baseline_at.or(batch.first_date).unwrap_or(p.now))
    } else {
        None
    };
    let mut known = ts.known_items.clone().unwrap_or_default();
    let mut latest_since = max_timestamp(ts.repo_pending_since.clone(), ts.repo_since.clone());
    let wanted_labels: Vec<String> = filters
        .labels
        .iter()
        .map(|label| label.to_lowercase())
        .collect();
    for item in &batch.items {
        let Some(number) = item.get("number").and_then(Value::as_u64) else {
            continue;
        };
        let created = item.get("created_at").and_then(Value::as_str);
        let updated = item
            .get("updated_at")
            .and_then(Value::as_str)
            .or(created)
            .map(str::to_string);
        latest_since = max_timestamp(latest_since, updated);
        if !known.insert(number) {
            continue;
        }
        if baseline && !timestamp_after(created, baseline_at) {
            continue;
        }
        if !matches_repo_filters(
            item,
            filters.include_issues,
            filters.include_prs,
            &filters.authors,
            &wanted_labels,
            filters.state,
        ) {
            continue;
        }
        let author = item.pointer("/user/login").and_then(Value::as_str);
        if is_self_authored(author, Some(viewer)) {
            continue;
        }
        emit_item_opened(p, repo, number, item, item.get("pull_request").is_some());
    }
    if batch.complete {
        ts.repo_since = latest_since;
        ts.repo_pending_since = None;
        ts.repo_baseline_at = None;
        ts.repo_baseline_done = true;
        ts.repo_page = 1;
    } else {
        ts.repo_pending_since = latest_since;
        ts.repo_baseline_at = baseline_at;
        ts.repo_page = batch.resume_page;
    }
    ts.known_items = Some(known);
    p.state.targets_state.insert(key.to_string(), ts);
    if batch.budget_stopped {
        return Err(ApiError::BudgetExhausted);
    }
    Ok(())
}

fn matches_repo_filters(
    item: &Value,
    include_issues: bool,
    include_prs: bool,
    authors: &[String],
    wanted_labels: &[String],
    state: ItemState,
) -> bool {
    let is_pr = item.get("pull_request").is_some();
    if (is_pr && !include_prs) || (!is_pr && !include_issues) {
        return false;
    }
    if state != ItemState::All {
        let item_state = item.get("state").and_then(Value::as_str).unwrap_or("open");
        if !item_state.eq_ignore_ascii_case(state.as_str()) {
            return false;
        }
    }
    let author = item.pointer("/user/login").and_then(Value::as_str);
    if !authors.is_empty()
        && !author.is_some_and(|login| {
            authors
                .iter()
                .any(|wanted| wanted.eq_ignore_ascii_case(login))
        })
    {
        return false;
    }
    if !wanted_labels.is_empty() {
        let present: Vec<String> = item
            .get("labels")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|label| label.get("name").and_then(Value::as_str))
            .map(str::to_lowercase)
            .collect();
        if !wanted_labels
            .iter()
            .all(|wanted| present.iter().any(|have| have == wanted))
        {
            return false;
        }
    }
    true
}

fn emit_item_opened(p: &mut PollCtx<'_>, repo: &str, number: u64, item: &Value, is_pr: bool) {
    let kind_label = if is_pr { "PR" } else { "issue" };
    let title = item.get("title").and_then(Value::as_str).unwrap_or("");
    let author = item.pointer("/user/login").and_then(Value::as_str);
    p.state.insert_pending(NurtureEvent {
        id: event_id(
            EventKind::ItemOpened,
            repo,
            number,
            &format!("opened:{kind_label}"),
        ),
        kind: EventKind::ItemOpened,
        repo: repo.to_string(),
        number,
        actor: author.map(str::to_string),
        url: item
            .get("html_url")
            .and_then(Value::as_str)
            .map(str::to_string),
        timestamp: item
            .get("created_at")
            .and_then(Value::as_str)
            .map(str::to_string),
        summary: short_summary(&format!("new {kind_label} opened: {title}")),
    });
}
