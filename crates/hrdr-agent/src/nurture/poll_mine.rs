//! The `mine_prs` target: pull requests our login authored in one repository,
//! each polled like a `pr` target for reviews, comments, CI, review comments and
//! mergeability from others.
//!
//! No `item.opened` is emitted: the subject pull requests are our own. Our own
//! comments, reviews, pushes and state changes are filtered by the shared
//! self-authored rules inside the `pr` poll, so only activity from others
//! surfaces. The listing is every open pull request authored by our login; a
//! pull request that drops out of that listing while it was open is polled once
//! more so its close or merge is seen. When its object and timeline still
//! disagree after that poll (the timeline has not reported the close or merge
//! yet), it stays in the expansion until a later poll reconciles them.

use std::collections::BTreeSet;

use serde_json::Value;

use super::poll::{
    ApiError,
    PollCtx,
    fetch_pages_from,
    target_state,
};
use super::poll_expand::{
    ExpandedChild,
    child_state_key,
    poll_children,
};

/// List and poll the pull requests our login authored in `repo`, storing
/// cursors under `key`.
pub(super) async fn poll_mine_prs(
    p: &mut PollCtx<'_>,
    viewer: &str,
    repo: &str,
    key: &str,
) -> std::result::Result<(), ApiError> {
    let mut ts = target_state(p.state, key);
    let start_page = ts.mine_list_page.max(1);
    let mut pending = if start_page > 1 {
        ts.mine_list_pending.clone().unwrap_or_default()
    } else {
        BTreeSet::new()
    };
    let path = format!("repos/{repo}/pulls");
    let query = [
        ("state", "open"),
        ("sort", "updated"),
        ("direction", "desc"),
    ];
    let batch = match fetch_pages_from(p, &path, &query, start_page).await {
        Ok(batch) => batch,
        Err(err) => {
            // Earlier pages stay accumulated, but pages this call read before
            // failing are dropped: the next poll restarts at the page this poll
            // began with, so a failing page is fetched again rather than skipped.
            ts.mine_list_page = start_page;
            ts.mine_list_pending = Some(pending);
            p.state.targets_state.insert(key.to_string(), ts);
            return Err(err);
        }
    };
    for item in &batch.items {
        let Some(number) = item.get("number").and_then(Value::as_u64) else {
            continue;
        };
        let author = item.pointer("/user/login").and_then(Value::as_str);
        if !author.is_some_and(|login| login.eq_ignore_ascii_case(viewer)) {
            continue;
        }
        pending.insert(number);
    }
    if batch.complete {
        let open = pending;
        let previous = ts.mine_open.clone().unwrap_or_default();
        let mut dropping = ts.mine_dropping.clone();
        dropping.extend(previous.difference(&open).copied());
        for number in &open {
            dropping.remove(number);
        }
        ts.mine_open = Some(open);
        ts.mine_dropping = dropping;
        ts.mine_list_page = 1;
        ts.mine_list_pending = None;
    } else {
        ts.mine_list_page = batch.resume_page;
        ts.mine_list_pending = Some(pending);
    }
    p.state.targets_state.insert(key.to_string(), ts.clone());
    if batch.budget_stopped {
        return Err(ApiError::BudgetExhausted);
    }

    // A dropped pull request was listed as open before it vanished from that
    // listing, so it is known open even when the budget never let its first
    // `pr` poll run. Seeding that known-open state makes a close or merge the
    // object shows an unresolved disagreement until a timeline read reports the
    // transition, which keeps the child in the expansion (see the retention
    // check below) so the timeline's own attributed event can still emit.
    let open_now = ts.mine_open.clone().unwrap_or_default();
    for number in &ts.mine_dropping {
        if open_now.contains(number) {
            continue;
        }
        let key = child_state_key(key, &format!("pr:{repo}#{number}"));
        let mut child = target_state(p.state, &key);
        if child.pr_state.is_none() {
            child.pr_state = Some("open".to_string());
            p.state.targets_state.insert(key, child);
        }
    }

    let mut numbers: BTreeSet<u64> = ts.mine_open.clone().unwrap_or_default();
    numbers.extend(ts.mine_dropping.iter().copied());
    let children: Vec<ExpandedChild> = numbers
        .into_iter()
        .map(|number| ExpandedChild::Pr {
            repo: repo.to_string(),
            number,
        })
        .collect();
    let pass = poll_children(p, viewer, key, &children).await;
    let finished: Vec<&ExpandedChild> = pass
        .succeeded
        .iter()
        .chain(pass.not_found.iter())
        .filter_map(|index| children.get(*index))
        .collect();
    if !finished.is_empty() {
        // Reload the parent state so the child index the pass advanced is kept.
        let mut ts = target_state(p.state, key);
        for child in finished {
            let ExpandedChild::Pr { number, .. } = child else {
                continue;
            };
            // A dropped pull request stays in the expansion while its object and
            // timeline still disagree (or an earlier events read was cut short),
            // so a later poll can reconcile a close or merge the timeline has
            // not reported yet. Once reconciled — or when GitHub answers 404 —
            // it leaves the expansion and is reaped.
            let child_key = child_state_key(key, &format!("pr:{repo}#{number}"));
            let child_state = target_state(p.state, &child_key);
            let unresolved = child_state.events_reconcile
                || (child_state.object_state.is_some()
                    && child_state.pr_state != child_state.object_state);
            let still_open = ts
                .mine_open
                .as_ref()
                .is_some_and(|open| open.contains(number));
            let gone = pass.not_found.iter().any(|index| {
                matches!(&children[*index], ExpandedChild::Pr { number: n, .. } if n == number)
            });
            if gone || (!still_open && !unresolved) {
                ts.mine_dropping.remove(number);
            }
            if gone && let Some(open) = ts.mine_open.as_mut() {
                open.remove(number);
            }
        }
        p.state.targets_state.insert(key.to_string(), ts);
    }
    match pass.error {
        Some(err) => Err(err),
        None => Ok(()),
    }
}
