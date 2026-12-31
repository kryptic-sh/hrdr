//! Timeline events for issue and PR targets: state, label, assignee, ready and
//! review-request transitions, each carrying the actor from GitHub so
//! self-authored transitions are filtered out.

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
    timestamp_after,
};
use super::state::TargetState;

/// Poll one issue's timeline events, recording the baseline on the first read
/// and emitting `issue.state` changes (closed/reopened/labeled/unlabeled/
/// assigned/unassigned) from later events. Returns whether the request budget
/// stopped the pagination mid-read, leaving the page cursor to resume from.
pub(super) async fn poll_issue_events(
    p: &mut PollCtx<'_>,
    viewer: &str,
    repo: &str,
    number: u64,
    ts: &mut TargetState,
) -> std::result::Result<bool, ApiError> {
    let path = format!("repos/{repo}/issues/{number}/events");
    let start_page = ts.events_page.max(1);
    let baseline = !ts.events_initialized;
    let batch = fetch_pages_from(p, &path, &[], start_page).await?;
    let baseline_at = if baseline {
        Some(ts.events_baseline_at.or(batch.first_date).unwrap_or(p.now))
    } else {
        None
    };
    let previous_max = ts.events_max_id;
    let mut max_id = previous_max;
    for item in &batch.items {
        let Some(id) = item.get("id").and_then(Value::as_u64) else {
            continue;
        };
        if !baseline && previous_max.is_some_and(|old| id <= old) {
            continue;
        }
        max_id = Some(max_id.map_or(id, |old| old.max(id)));
        let created = item.get("created_at").and_then(Value::as_str);
        if baseline && !timestamp_after(created, baseline_at) {
            continue;
        }
        let raw_event = item.get("event").and_then(Value::as_str).unwrap_or("");
        match raw_event {
            "closed" => ts.issue_state = Some("closed".to_string()),
            "reopened" => ts.issue_state = Some("open".to_string()),
            _ => {}
        }
        let actor = item.pointer("/actor/login").and_then(Value::as_str);
        if is_self_authored(actor, Some(viewer)) {
            continue;
        }
        let Some((action, summary)) = issue_event(item, raw_event) else {
            continue;
        };
        p.state.insert_pending(NurtureEvent {
            id: event_id(
                EventKind::IssueState,
                repo,
                number,
                &format!("event:{id}:{action}"),
            ),
            kind: EventKind::IssueState,
            repo: repo.to_string(),
            number,
            actor: actor.map(str::to_string),
            url: ts.html_url.clone(),
            timestamp: created.map(str::to_string),
            summary: short_summary(&summary),
        });
    }
    ts.events_initialized = if baseline { batch.complete } else { true };
    ts.events_max_id = max_id;
    ts.events_page = if batch.complete {
        batch.last_page
    } else {
        batch.resume_page
    };
    ts.events_baseline_at = if baseline && !batch.complete {
        baseline_at
    } else {
        None
    };
    Ok(batch.budget_stopped)
}

fn issue_event(item: &Value, raw_event: &str) -> Option<(String, String)> {
    match raw_event {
        "closed" => Some(("closed".to_string(), "issue closed".to_string())),
        "reopened" => Some(("reopened".to_string(), "issue reopened".to_string())),
        "labeled" => {
            let label = item.pointer("/label/name").and_then(Value::as_str)?;
            Some(("labeled".to_string(), format!("label added: {label}")))
        }
        "unlabeled" => {
            let label = item.pointer("/label/name").and_then(Value::as_str)?;
            Some(("unlabeled".to_string(), format!("label removed: {label}")))
        }
        "assigned" => {
            let assignee = item.pointer("/assignee/login").and_then(Value::as_str)?;
            Some(("assigned".to_string(), format!("assigned to {assignee}")))
        }
        "unassigned" => {
            let assignee = item.pointer("/assignee/login").and_then(Value::as_str)?;
            Some((
                "unassigned".to_string(),
                format!("unassigned from {assignee}"),
            ))
        }
        _ => None,
    }
}

/// A state-transition event the pull request timeline reported, kept even when
/// the event itself is not emitted (pre-baseline, self-authored or already
/// reflected in `pr_state`) so a `pr.state` the object shows can carry the same
/// actor, timestamp and stable id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PrStateEvent {
    /// The derived state: `"merged"`, `"closed"` or `"open"` (reopened).
    pub(super) state: String,
    /// The action the event maps to: `"merged"`, `"closed"` or `"reopened"`.
    pub(super) action: String,
    /// GitHub's timeline event id.
    pub(super) github_id: u64,
    pub(super) actor: Option<String>,
    pub(super) created_at: Option<String>,
}

/// The result of one pull request timeline events read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PrEventOutcome {
    /// Whether the request budget stopped pagination mid-read, leaving the page
    /// cursor to resume from.
    pub(super) budget_stopped: bool,
    /// The latest state-transition event the read saw for this pull request.
    pub(super) state_event: Option<PrStateEvent>,
}

/// Poll one pull request's timeline events, emitting `pr.state` (merged/
/// closed/reopened), `pr.ready_for_review` and `review_requested` transitions
/// from events after the baseline. At most one `pr.state` event is emitted per
/// derived state transition, so GitHub's `merged` + `closed` pair for one
/// merge emits once. The latest state event is returned even when it was not
/// emitted, so a `pr.state` the object shows can reuse its attribution.
pub(super) async fn poll_pr_events(
    p: &mut PollCtx<'_>,
    viewer: &str,
    repo: &str,
    number: u64,
    ts: &mut TargetState,
) -> std::result::Result<PrEventOutcome, ApiError> {
    let path = format!("repos/{repo}/issues/{number}/events");
    let start_page = ts.events_page.max(1);
    let baseline = !ts.events_initialized;
    let batch = fetch_pages_from(p, &path, &[], start_page).await?;
    let baseline_at = if baseline {
        Some(ts.events_baseline_at.or(batch.first_date).unwrap_or(p.now))
    } else {
        None
    };
    let previous_max = ts.events_max_id;
    let mut max_id = previous_max;
    let mut state_event: Option<PrStateEvent> = None;
    for item in &batch.items {
        let Some(id) = item.get("id").and_then(Value::as_u64) else {
            continue;
        };
        if !baseline && previous_max.is_some_and(|old| id <= old) {
            continue;
        }
        max_id = Some(max_id.map_or(id, |old| old.max(id)));
        let created = item.get("created_at").and_then(Value::as_str);
        let raw_event = item.get("event").and_then(Value::as_str).unwrap_or("");
        let actor = item.pointer("/actor/login").and_then(Value::as_str);
        let parsed = pr_event(item, raw_event, ts.merged, viewer);
        if baseline && !timestamp_after(created, baseline_at) {
            // A pre-baseline state transition emits nothing, but it is still
            // recorded so a `pr.state` the object shows can attribute the
            // transition this baseline skipped.
            if let Some(PrEvent::State { state, action, .. }) = &parsed {
                state_event = Some(PrStateEvent {
                    state: (*state).to_string(),
                    action: (*action).to_string(),
                    github_id: id,
                    actor: actor.map(str::to_string),
                    created_at: created.map(str::to_string),
                });
            }
            continue;
        }
        match parsed {
            Some(PrEvent::State {
                state,
                action,
                summary,
            }) => {
                state_event = Some(PrStateEvent {
                    state: state.to_string(),
                    action: action.to_string(),
                    github_id: id,
                    actor: actor.map(str::to_string),
                    created_at: created.map(str::to_string),
                });
                if ts.pr_state.as_deref() == Some(state) {
                    continue;
                }
                ts.pr_state = Some(state.to_string());
                if is_self_authored(actor, Some(viewer)) {
                    continue;
                }
                p.state.insert_pending(NurtureEvent {
                    id: event_id(
                        EventKind::PrState,
                        repo,
                        number,
                        &format!("event:{id}:{action}"),
                    ),
                    kind: EventKind::PrState,
                    repo: repo.to_string(),
                    number,
                    actor: actor.map(str::to_string),
                    url: ts.html_url.clone(),
                    timestamp: created.map(str::to_string),
                    summary: short_summary(summary),
                });
            }
            Some(PrEvent::Kind {
                kind,
                action,
                summary,
            }) => {
                if is_self_authored(actor, Some(viewer)) {
                    continue;
                }
                p.state.insert_pending(NurtureEvent {
                    id: event_id(kind, repo, number, &format!("event:{id}:{action}")),
                    kind,
                    repo: repo.to_string(),
                    number,
                    actor: actor.map(str::to_string),
                    url: ts.html_url.clone(),
                    timestamp: created.map(str::to_string),
                    summary: short_summary(summary),
                });
            }
            None => {}
        }
    }
    ts.events_initialized = if baseline { batch.complete } else { true };
    ts.events_max_id = max_id;
    ts.events_page = if batch.complete {
        batch.last_page
    } else {
        batch.resume_page
    };
    ts.events_baseline_at = if baseline && !batch.complete {
        baseline_at
    } else {
        None
    };
    Ok(PrEventOutcome {
        budget_stopped: batch.budget_stopped,
        state_event,
    })
}

enum PrEvent {
    State {
        state: &'static str,
        action: &'static str,
        summary: &'static str,
    },
    Kind {
        kind: EventKind,
        action: &'static str,
        summary: &'static str,
    },
}

fn pr_event(item: &Value, raw_event: &str, merged: Option<bool>, viewer: &str) -> Option<PrEvent> {
    match raw_event {
        "merged" => Some(PrEvent::State {
            state: "merged",
            action: "merged",
            summary: "pull request merged",
        }),
        "closed" if merged == Some(true) => Some(PrEvent::State {
            state: "merged",
            action: "merged",
            summary: "pull request merged",
        }),
        "closed" => Some(PrEvent::State {
            state: "closed",
            action: "closed",
            summary: "pull request closed",
        }),
        "reopened" => Some(PrEvent::State {
            state: "open",
            action: "reopened",
            summary: "pull request reopened",
        }),
        "ready_for_review" => Some(PrEvent::Kind {
            kind: EventKind::PrReadyForReview,
            action: "ready",
            summary: "pull request is ready for review",
        }),
        "review_requested" => {
            let requested = item
                .pointer("/requested_reviewer/login")
                .and_then(Value::as_str)?;
            if !requested.eq_ignore_ascii_case(viewer) {
                return None;
            }
            Some(PrEvent::Kind {
                kind: EventKind::ReviewRequested,
                action: "review_requested",
                summary: "your review was requested",
            })
        }
        _ => None,
    }
}
