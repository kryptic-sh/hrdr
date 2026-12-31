//! The `issue` target: one issue's timeline events (state/labels/assignees)
//! plus its comment stream.

use super::events::EventKind;
use super::poll::{
    ApiError,
    CommentStream,
    Got,
    PollCtx,
    poll_comment_stream,
    target_state,
};
use super::poll_events::poll_issue_events;
use super::targets::NurtureTarget;

pub(super) async fn poll_issue(
    p: &mut PollCtx<'_>,
    viewer: &str,
    repo: &str,
    number: u64,
) -> std::result::Result<(), ApiError> {
    let key = NurtureTarget::Issue {
        repo: repo.to_string(),
        number,
    }
    .id();
    let mut ts = target_state(p.state, &key);
    let endpoint = format!("repos/{repo}/issues/{number}");
    let mut object_changed = false;
    if let Got::Ok { value, etag, .. } = p.get_json(&endpoint, ts.object_etag.as_deref()).await? {
        ts.html_url = value
            .get("html_url")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string);
        ts.object_etag = etag;
        ts.object_state = value
            .get("state")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string);
        if ts.issue_state.is_none() {
            ts.issue_state = ts.object_state.clone();
        }
        ts.events_reconcile = true;
        object_changed = true;
    }
    // A 304 only means the issue object did not change. Events are still read
    // while a previous events read was cut short or when the state derived
    // from events disagrees with the object (endpoint lag can show one before
    // the other), so a 304 cannot hide a missed transition.
    let needs_events = object_changed
        || ts.events_reconcile
        || (ts.object_state.is_some() && ts.issue_state != ts.object_state);
    if needs_events {
        let stopped = poll_issue_events(p, viewer, repo, number, &mut ts).await?;
        ts.events_reconcile = stopped;
        p.state.targets_state.insert(key.clone(), ts.clone());
        if stopped {
            return Err(ApiError::BudgetExhausted);
        }
    } else {
        p.state.targets_state.insert(key.clone(), ts.clone());
    }

    let path = format!("repos/{repo}/issues/{number}/comments");
    let outcome = poll_comment_stream(
        p,
        viewer,
        repo,
        number,
        CommentStream {
            path,
            kind: EventKind::IssueComment,
            initialized: ts.comments_initialized,
            since: ts.comments_since.clone(),
            pending_since: ts.comments_pending_since.clone(),
            baseline_at: ts.comments_baseline_at,
            max_id: ts.comments_max_id,
            page: ts.comments_page,
        },
    )
    .await?;
    ts.comments_initialized = outcome.initialized;
    ts.comments_since = outcome.since;
    ts.comments_pending_since = outcome.pending_since;
    ts.comments_baseline_at = outcome.baseline_at;
    ts.comments_max_id = outcome.max_id;
    ts.comments_page = outcome.page;
    p.state.targets_state.insert(key, ts);
    if outcome.budget_stopped {
        return Err(ApiError::BudgetExhausted);
    }
    Ok(())
}
