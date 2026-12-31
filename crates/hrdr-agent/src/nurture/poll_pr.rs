//! The `pr` target: PR state, mergeability, draft/ready, review requests,
//! conversation comments, inline review comments, reviews and CI conclusion.

use std::collections::BTreeMap;

use serde_json::Value;

use super::events::{
    EventKind,
    NurtureEvent,
    event_id,
    is_self_authored,
    mentions_login,
    short_summary,
};
use super::poll::{
    ApiError,
    CommentStream,
    Got,
    PollCtx,
    poll_comment_stream,
    target_state,
    timestamp_after,
};
use super::poll_events::{
    PrStateEvent,
    poll_pr_events,
};
use super::state::TargetState;
use super::targets::is_repo_name;

/// How many per-review last-known states are retained for dismissal/state
/// transitions.
const REVIEW_STATE_MEMORY: usize = 100;

pub(super) async fn poll_pr(
    p: &mut PollCtx<'_>,
    viewer: &str,
    repo: &str,
    number: u64,
    key: &str,
) -> std::result::Result<(), ApiError> {
    let mut ts = target_state(p.state, key);
    let endpoint = format!("repos/{repo}/pulls/{number}");
    let mut object_changed = false;
    let mut object_updated_at: Option<String> = None;
    if let Got::Ok { value, etag, .. } = p.get_json(&endpoint, ts.object_etag.as_deref()).await? {
        let previous_head = ts.head_sha.clone();
        let head_sha = value
            .pointer("/head/sha")
            .and_then(Value::as_str)
            .map(str::to_string);
        // A fork pull request's head commit lives in its head repository, which
        // the object names; used only for the commit-author lookup below.
        let head_repo = value
            .pointer("/head/repo/full_name")
            .and_then(Value::as_str)
            .map(str::to_string);
        let head_changed =
            previous_head.is_some() && previous_head.as_deref() != head_sha.as_deref();
        if let Some(head) = &head_sha
            && ts.head_author_sha.as_deref() != Some(head.as_str())
        {
            let previous = ts.head_author.clone();
            ts.head_author =
                fetch_head_author(p, repo, head_repo.as_deref(), head, previous.as_deref()).await?;
            ts.head_author_sha = Some(head.clone());
        }
        object_updated_at = apply_pr(p, viewer, repo, number, &mut ts, &value, head_changed);
        ts.object_etag = etag;
        ts.events_reconcile = true;
        object_changed = true;
    }
    // A 304 only means the PR object did not change. Events are still read
    // while a previous events read was cut short or when the state derived
    // from events disagrees with the object (endpoint lag can show one before
    // the other), so a 304 cannot hide a missed transition.
    let needs_events = object_changed
        || ts.events_reconcile
        || (ts.object_state.is_some() && ts.pr_state != ts.object_state);
    let mut state_event: Option<PrStateEvent> = None;
    if needs_events {
        let outcome = match poll_pr_events(p, viewer, repo, number, &mut ts).await {
            Ok(outcome) => outcome,
            Err(err) => return Err(p.secondary(err)),
        };
        state_event = outcome.state_event;
        ts.events_reconcile = outcome.budget_stopped;
        p.state.targets_state.insert(key.to_string(), ts.clone());
        if outcome.budget_stopped {
            return Err(ApiError::BudgetExhausted);
        }
    } else {
        p.state.targets_state.insert(key.to_string(), ts.clone());
    }
    // A transition the object already shows while `pr_state` still lags: when
    // this poll's timeline read saw the state event (even one the baseline
    // skipped), reuse its actor, id and timestamp so a self-authored close or
    // merge stays ignored and a later timeline report cannot duplicate it. When
    // the read has not seen the event yet, wait: an ordinary `pr` target keeps
    // fetching events, and a dropped `mine_prs` child stays in the expansion
    // until a timeline read reports it.
    if let Some(object_state) = ts.object_state.clone()
        && ts.pr_state.as_deref() != Some(object_state.as_str())
        && let Some(event) = state_event
            .as_ref()
            .filter(|event| event.state == object_state)
    {
        let self_authored = is_self_authored(event.actor.as_deref(), Some(viewer));
        ts.pr_state = Some(object_state.clone());
        p.state.targets_state.insert(key.to_string(), ts.clone());
        if !self_authored {
            emit_state_event(
                p,
                &ts,
                repo,
                number,
                &StateTransition {
                    state: &object_state,
                    updated_at: object_updated_at.as_deref(),
                    event,
                },
            );
        }
    }

    // Conversation comments live on the issues endpoint; inline comments on
    // the pull request endpoint.
    let comments_prefix = format!("repos/{repo}/issues/{number}/comments");
    let outcome = match poll_comment_stream(
        p,
        viewer,
        repo,
        number,
        CommentStream {
            path: comments_prefix,
            kind: EventKind::PrComment,
            initialized: ts.comments_initialized,
            since: ts.comments_since.clone(),
            pending_since: ts.comments_pending_since.clone(),
            baseline_at: ts.comments_baseline_at,
            max_id: ts.comments_max_id,
            page: ts.comments_page,
        },
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(err) => return Err(p.secondary(err)),
    };
    ts.comments_initialized = outcome.initialized;
    ts.comments_since = outcome.since;
    ts.comments_pending_since = outcome.pending_since;
    ts.comments_baseline_at = outcome.baseline_at;
    ts.comments_max_id = outcome.max_id;
    ts.comments_page = outcome.page;
    p.state.targets_state.insert(key.to_string(), ts.clone());
    if outcome.budget_stopped {
        return Err(ApiError::BudgetExhausted);
    }

    let review_comments_path = format!("repos/{repo}/pulls/{number}/comments");
    let outcome = match poll_comment_stream(
        p,
        viewer,
        repo,
        number,
        CommentStream {
            path: review_comments_path,
            kind: EventKind::PrReviewComment,
            initialized: ts.review_comments_initialized,
            since: ts.review_comments_since.clone(),
            pending_since: ts.review_comments_pending_since.clone(),
            baseline_at: ts.review_comments_baseline_at,
            max_id: ts.review_comments_max_id,
            page: ts.review_comments_page,
        },
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(err) => return Err(p.secondary(err)),
    };
    ts.review_comments_initialized = outcome.initialized;
    ts.review_comments_since = outcome.since;
    ts.review_comments_pending_since = outcome.pending_since;
    ts.review_comments_baseline_at = outcome.baseline_at;
    ts.review_comments_max_id = outcome.max_id;
    ts.review_comments_page = outcome.page;
    p.state.targets_state.insert(key.to_string(), ts.clone());
    if outcome.budget_stopped {
        return Err(ApiError::BudgetExhausted);
    }

    let reviews_stopped = match poll_reviews(p, viewer, repo, number, &mut ts).await {
        Ok(stopped) => stopped,
        Err(err) => return Err(p.secondary(err)),
    };
    if reviews_stopped {
        p.state.targets_state.insert(key.to_string(), ts);
        return Err(ApiError::BudgetExhausted);
    }
    p.state.targets_state.insert(key.to_string(), ts.clone());

    if let Err(err) = poll_ci(p, viewer, repo, number, &mut ts).await {
        return Err(p.secondary(err));
    }
    p.state.targets_state.insert(key.to_string(), ts);
    Ok(())
}

/// The login that authored the pull request head: the base repository's commit
/// lookup first, then the pull request's head repository for a fork head the
/// base repository answers 404 for. `None` when neither resolves it, leaving
/// the head author unknown rather than treating the pull request as gone.
async fn fetch_head_author(
    p: &mut PollCtx<'_>,
    repo: &str,
    head_repo: Option<&str>,
    head: &str,
    previous: Option<&str>,
) -> std::result::Result<Option<String>, ApiError> {
    let mut endpoints = vec![format!("repos/{repo}/commits/{head}")];
    if let Some(head_repo) = head_repo
        && head_repo != repo
        && is_repo_name(head_repo)
    {
        endpoints.push(format!("repos/{head_repo}/commits/{head}"));
    }
    let last_index = endpoints.len() - 1;
    for (index, endpoint) in endpoints.iter().enumerate() {
        match p.get_json(endpoint, None).await {
            Ok(Got::Ok { value, .. }) => {
                return Ok(value
                    .pointer("/author/login")
                    .and_then(Value::as_str)
                    .map(str::to_string));
            }
            Ok(Got::NotModified) => return Ok(previous.map(str::to_string)),
            // A 404 on the base repository is expected for a fork head; try the
            // head repository, and stop treating the lookup as fatal.
            Err(ApiError::NotFound(_)) if index < last_index => {}
            Err(ApiError::NotFound(_)) => return Ok(None),
            Err(err) => return Err(err),
        }
    }
    Ok(None)
}

/// Apply one PR object read to `ts`, emitting mergeability transitions; returns
/// the object's `updated_at` for a caller that needs the read's timestamp.
fn apply_pr(
    p: &mut PollCtx<'_>,
    viewer: &str,
    repo: &str,
    number: u64,
    ts: &mut TargetState,
    value: &Value,
    head_changed: bool,
) -> Option<String> {
    let url = value.get("html_url").and_then(Value::as_str);
    let updated_at = value.get("updated_at").and_then(Value::as_str);
    let state = value.get("state").and_then(Value::as_str).unwrap_or("open");
    let merged = value
        .get("merged")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mergeable = value.get("mergeable").and_then(Value::as_bool);
    let object_state = if merged { "merged" } else { state };
    ts.html_url = url.map(str::to_string);
    ts.merged = Some(merged);
    ts.object_state = Some(object_state.to_string());
    if ts.pr_state.is_none() {
        ts.pr_state = Some(object_state.to_string());
    }
    ts.head_sha = value
        .pointer("/head/sha")
        .and_then(Value::as_str)
        .map(str::to_string);

    // GitHub reports `mergeable: null` while it computes; unknown first reads
    // and later nulls produce no event — only a change between known values.
    // Only a transition driven by our own push (a changed head) is ignored;
    // unchanged-head transitions such as a base-branch conflict still emit.
    if let Some(new_mergeable) = mergeable {
        if let Some(old) = ts.mergeable
            && old != new_mergeable
            && !(head_changed && is_self_authored(ts.head_author.as_deref(), Some(viewer)))
        {
            let label = if new_mergeable {
                "mergeable"
            } else {
                "conflicted"
            };
            p.state.insert_pending(NurtureEvent {
                id: event_id(
                    EventKind::PrMergeable,
                    repo,
                    number,
                    &format!(
                        "mergeable:{old}->{new_mergeable}:{}",
                        updated_at.unwrap_or("")
                    ),
                ),
                kind: EventKind::PrMergeable,
                repo: repo.to_string(),
                number,
                actor: None,
                url: url.map(str::to_string),
                timestamp: updated_at.map(str::to_string),
                summary: short_summary(&format!("pull request is now {label}")),
            });
        }
        ts.mergeable = Some(new_mergeable);
    }
    updated_at.map(str::to_string)
}

/// One `pr.state` transition derived from the object, attributed by the
/// timeline event the poll's events read saw for it.
struct StateTransition<'a> {
    state: &'a str,
    updated_at: Option<&'a str>,
    event: &'a PrStateEvent,
}

/// Emit a `pr.state` transition the object showed while the timeline read that
/// saw its event skipped emitting it (a baseline walk over the transition),
/// carrying the event's actor, timestamp and stable id so a later timeline
/// report of the same event dedupes.
fn emit_state_event(
    p: &mut PollCtx<'_>,
    ts: &TargetState,
    repo: &str,
    number: u64,
    transition: &StateTransition<'_>,
) {
    let summary = match transition.state {
        "merged" => "pull request merged".to_string(),
        "closed" => "pull request closed".to_string(),
        "open" => "pull request reopened".to_string(),
        other => format!("pull request is now {other}"),
    };
    let event = transition.event;
    p.state.insert_pending(NurtureEvent {
        id: event_id(
            EventKind::PrState,
            repo,
            number,
            &format!("event:{}:{}", event.github_id, event.action),
        ),
        kind: EventKind::PrState,
        repo: repo.to_string(),
        number,
        actor: event.actor.clone(),
        url: ts.html_url.clone(),
        timestamp: event
            .created_at
            .clone()
            .or_else(|| transition.updated_at.map(str::to_string)),
        summary: short_summary(&summary),
    });
}

async fn poll_reviews(
    p: &mut PollCtx<'_>,
    viewer: &str,
    repo: &str,
    number: u64,
    ts: &mut TargetState,
) -> std::result::Result<bool, ApiError> {
    let path = format!("repos/{repo}/pulls/{number}/reviews");
    let batch = super::poll::fetch_pages_from(p, &path, &[], ts.reviews_page.max(1)).await?;
    let baseline = !ts.reviews_initialized;
    let baseline_at = if baseline {
        Some(ts.reviews_baseline_at.or(batch.first_date).unwrap_or(p.now))
    } else {
        None
    };
    let previous_max_id = ts.reviews_max_id;
    let mut max_id = previous_max_id;
    let mut states = ts.review_states.clone();
    let initial_states = states.clone();
    for item in &batch.items {
        let Some(id) = item.get("id").and_then(Value::as_u64) else {
            continue;
        };
        let raw_state = item.get("state").and_then(Value::as_str).unwrap_or("");
        if raw_state.eq_ignore_ascii_case("PENDING") {
            // Not submitted yet: do not advance past it so its later submitted
            // state is still seen.
            continue;
        }
        let state_upper = raw_state.to_ascii_uppercase();
        let id_key = id.to_string();
        let submitted = item
            .get("submitted_at")
            .and_then(Value::as_str)
            .or_else(|| item.get("created_at").and_then(Value::as_str));
        let submitted_after_baseline = baseline && timestamp_after(submitted, baseline_at);
        if baseline && !submitted_after_baseline {
            max_id = Some(max_id.map_or(id, |old| old.max(id)));
            states.insert(id_key, state_upper);
            continue;
        }
        let is_new = previous_max_id.is_none_or(|old| id > old) || submitted_after_baseline;
        let previous = initial_states.get(&id_key).cloned();
        if is_new {
            max_id = Some(max_id.map_or(id, |old| old.max(id)));
        } else if previous.as_deref().is_none_or(|prev| prev == state_upper) {
            // A remembered review in the same state, or an older review being
            // learned for the first time: record it without an event.
            if previous.is_none() {
                states.insert(id_key, state_upper);
            }
            continue;
        }
        states.insert(id_key, state_upper.clone());
        let actor = item.pointer("/user/login").and_then(Value::as_str);
        if is_self_authored(actor, Some(viewer)) {
            continue;
        }
        let action = review_action(&state_upper);
        let body = item.get("body").and_then(Value::as_str).unwrap_or("");
        let url = item.get("html_url").and_then(Value::as_str);
        let actor_label = actor.unwrap_or("someone");
        let detail = if is_new {
            format!("review:{id}:{action}")
        } else {
            let from = previous.as_deref().unwrap_or("");
            format!("review:{id}:{from}->{state_upper}:{action}")
        };
        p.state.insert_pending(NurtureEvent {
            id: event_id(EventKind::PrReview, repo, number, &detail),
            kind: EventKind::PrReview,
            repo: repo.to_string(),
            number,
            actor: actor.map(str::to_string),
            url: url.map(str::to_string),
            timestamp: submitted.map(str::to_string),
            summary: short_summary(&format!("{actor_label} reviewed: {action} {body}")),
        });
        if is_new && mentions_login(body, viewer) {
            p.state.insert_pending(NurtureEvent {
                id: event_id(EventKind::Mention, repo, number, &format!("pr.review:{id}")),
                kind: EventKind::Mention,
                repo: repo.to_string(),
                number,
                actor: actor.map(str::to_string),
                url: url.map(str::to_string),
                timestamp: submitted.map(str::to_string),
                summary: short_summary(&format!("{actor_label} mentioned you: {body}")),
            });
        }
    }
    trim_review_states(&mut states);
    ts.reviews_initialized = if baseline { batch.complete } else { true };
    ts.reviews_max_id = max_id;
    ts.review_states = states;
    ts.reviews_page = if batch.complete { 1 } else { batch.resume_page };
    ts.reviews_baseline_at = if baseline && !batch.complete {
        baseline_at
    } else {
        None
    };
    Ok(batch.budget_stopped)
}

fn review_action(state_upper: &str) -> String {
    match state_upper {
        "APPROVED" => "approved".to_string(),
        "CHANGES_REQUESTED" => "changes-requested".to_string(),
        "COMMENTED" => "commented".to_string(),
        "DISMISSED" => "dismissed".to_string(),
        other => other.to_ascii_lowercase(),
    }
}

fn trim_review_states(states: &mut BTreeMap<String, String>) {
    if states.len() <= REVIEW_STATE_MEMORY {
        return;
    }
    let mut ids: Vec<(u64, String)> = states
        .keys()
        .filter_map(|key| Some((key.parse().ok()?, key.clone())))
        .collect();
    ids.sort_unstable_by_key(|(id, _)| *id);
    let drop_count = states.len() - REVIEW_STATE_MEMORY;
    for (_, key) in ids.into_iter().take(drop_count) {
        states.remove(&key);
    }
}

async fn poll_ci(
    p: &mut PollCtx<'_>,
    viewer: &str,
    repo: &str,
    number: u64,
    ts: &mut TargetState,
) -> std::result::Result<(), ApiError> {
    let Some(head) = ts.head_sha.clone() else {
        return Ok(());
    };
    let checks_endpoint = format!("repos/{repo}/commits/{head}/check-runs");
    let checks = match p.get_json(&checks_endpoint, None).await? {
        Got::Ok { value, .. } => value,
        Got::NotModified => return Ok(()),
    };
    let status_endpoint = format!("repos/{repo}/commits/{head}/status");
    let status = match p.get_json(&status_endpoint, None).await? {
        Got::Ok { value, .. } => value,
        Got::NotModified => return Ok(()),
    };
    let conclusion = aggregate_ci(&checks, &status);
    let ci_head_changed = ts.ci_sha.as_deref() != Some(head.as_str());
    if let Some(old) = ts.ci_conclusion.clone()
        && old != conclusion
        && !(ci_head_changed && is_self_authored(ts.head_author.as_deref(), Some(viewer)))
    {
        let timestamp = ci_timestamp(&checks, &status);
        let run_id = ci_run_identity(&checks, &status).unwrap_or(0);
        let short: String = head.chars().take(8).collect();
        p.state.insert_pending(NurtureEvent {
            id: event_id(
                EventKind::PrCi,
                repo,
                number,
                &format!(
                    "{head}:{old}->{conclusion}:{}:{run_id}",
                    timestamp.as_deref().unwrap_or("")
                ),
            ),
            kind: EventKind::PrCi,
            repo: repo.to_string(),
            number,
            actor: None,
            url: Some(ci_checks_url(ts.html_url.as_deref(), repo, &head)),
            timestamp,
            summary: format!("CI is now {conclusion} on {short}"),
        });
    }
    ts.ci_sha = Some(head);
    ts.ci_conclusion = Some(conclusion.to_string());
    Ok(())
}

/// The CI checks page for `head` on the same host as the PR's `html_url`.
fn ci_checks_url(html_url: Option<&str>, repo: &str, head: &str) -> String {
    let host = html_url
        .and_then(|url| {
            let (scheme, rest) = url.split_once("://")?;
            let host = rest.split('/').next().filter(|host| !host.is_empty())?;
            Some(format!("{scheme}://{host}"))
        })
        .unwrap_or_else(|| "https://github.com".to_string());
    format!("{host}/{repo}/commit/{head}/checks")
}

fn ci_run_identity(check_runs: &Value, status: &Value) -> Option<u64> {
    let mut latest: Option<u64> = None;
    for run in check_runs
        .get("check_runs")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        keep_latest_id(&mut latest, run.get("id").and_then(Value::as_u64));
    }
    keep_latest_id(&mut latest, status.get("id").and_then(Value::as_u64));
    for item in status
        .get("statuses")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        keep_latest_id(&mut latest, item.get("id").and_then(Value::as_u64));
    }
    latest
}

fn keep_latest_id(latest: &mut Option<u64>, candidate: Option<u64>) {
    if let Some(candidate) = candidate {
        *latest = Some(latest.map_or(candidate, |current| current.max(candidate)));
    }
}

/// Aggregate one commit's check runs and commit statuses into a single
/// conclusion: `failure` beats `pending`, which beats `success`; `none` when
/// nothing has reported.
pub(super) fn aggregate_ci(check_runs: &Value, status: &Value) -> &'static str {
    let mut failure = false;
    let mut pending = false;
    let mut success = false;
    for run in check_runs
        .get("check_runs")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let run_status = run.get("status").and_then(Value::as_str).unwrap_or("");
        let conclusion = run.get("conclusion").and_then(Value::as_str);
        if run_status != "completed" {
            pending = true;
            continue;
        }
        match conclusion {
            Some("success" | "neutral" | "skipped") => success = true,
            Some("failure" | "timed_out" | "cancelled" | "action_required" | "stale") => {
                failure = true;
            }
            _ => pending = true,
        }
    }
    let statuses = status.get("statuses").and_then(Value::as_array);
    let total = status
        .get("total_count")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let has_statuses = statuses.is_some_and(|items| !items.is_empty()) || total > 0;
    if has_statuses {
        if let Some(state) = status.get("state").and_then(Value::as_str) {
            match state {
                "failure" | "error" => failure = true,
                "pending" => pending = true,
                "success" => success = true,
                _ => {}
            }
        }
        for item in statuses.into_iter().flatten() {
            match item.get("state").and_then(Value::as_str) {
                Some("failure" | "error") => failure = true,
                Some("pending") => pending = true,
                Some("success") => success = true,
                _ => {}
            }
        }
    }
    if failure {
        "failure"
    } else if pending {
        "pending"
    } else if success {
        "success"
    } else {
        "none"
    }
}

fn ci_timestamp(check_runs: &Value, status: &Value) -> Option<String> {
    let mut latest: Option<String> = None;
    for run in check_runs
        .get("check_runs")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        keep_latest(&mut latest, run.get("completed_at").and_then(Value::as_str));
        keep_latest(&mut latest, run.get("updated_at").and_then(Value::as_str));
    }
    keep_latest(
        &mut latest,
        status.get("updated_at").and_then(Value::as_str),
    );
    for item in status
        .get("statuses")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        keep_latest(&mut latest, item.get("updated_at").and_then(Value::as_str));
    }
    latest
}

fn keep_latest(latest: &mut Option<String>, candidate: Option<&str>) {
    let Some(candidate) = candidate else {
        return;
    };
    if latest.as_deref().is_none_or(|current| candidate > current) {
        *latest = Some(candidate.to_string());
    }
}
