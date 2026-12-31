//! Expanded targets: an `org` target's repositories and a `mine_prs` target's
//! authored pull requests, each polled as a child of its expanding target under
//! the same per-poll request budget and rate-limit pause.
//!
//! Child state lives in its own entry beside the parent's, keyed by the parent
//! target id plus [`CHILD_KEY_SEP`] and the child's own key, so a child keeps its
//! cursors and ETags between polls and is dropped when its parent target leaves
//! the spec. The parent's state carries the round-robin index so a budget that
//! stops mid-way resumes at the child it stopped on instead of starving the
//! tail.

use std::collections::BTreeSet;

use super::poll::{
    ApiError,
    PollCtx,
    target_state,
};
use super::poll_list::{
    RepoFilters,
    poll_repo_listing,
};
use super::poll_pr::poll_pr;

/// Separator between an expanding target's state key and a child's state key.
const CHILD_KEY_SEP: char = '|';

/// The state key of `child` under the expanding target keyed `parent_key`.
pub(super) fn child_state_key(parent_key: &str, child: &str) -> String {
    format!("{parent_key}{CHILD_KEY_SEP}{child}")
}

/// Whether `key` is a child state key of the expanding target `parent_key`.
pub(super) fn is_child_state_key(parent_key: &str, key: &str) -> bool {
    key.strip_prefix(parent_key)
        .is_some_and(|rest| rest.starts_with(CHILD_KEY_SEP))
}

/// One child of an expanded target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ExpandedChild {
    /// A repository watched for newly opened issues and PRs.
    Repo { full_name: String },
    /// One pull request watched for reviews, comments, CI and mergeability.
    Pr { repo: String, number: u64 },
}

impl ExpandedChild {
    fn state_key(&self, parent_key: &str) -> String {
        match self {
            Self::Repo { full_name } => child_state_key(parent_key, &format!("repo:{full_name}")),
            Self::Pr { repo, number } => {
                child_state_key(parent_key, &format!("pr:{repo}#{number}"))
            }
        }
    }

    fn label(&self) -> String {
        match self {
            Self::Repo { full_name } => format!("repo {full_name}"),
            Self::Pr { repo, number } => format!("pr {repo}#{number}"),
        }
    }
}

/// What one child round-robin pass did.
pub(super) struct ChildPass {
    /// The error that stopped the pass early, if any; every child after it was
    /// not polled this tick.
    pub(super) error: Option<ApiError>,
    /// Indices of the children polled successfully.
    pub(super) succeeded: Vec<usize>,
    /// Indices of the children GitHub answered 404 for (gone or not visible).
    pub(super) not_found: Vec<usize>,
}

/// Poll `children` round-robin from the parent's stored child index until all
/// are polled or the request budget stops the pass.
///
/// A child that GitHub answers 404 for on its primary fetch is skipped with a
/// status note rather than ending the watch, since one vanished repository or
/// pull request must not stop a whole org or authored-PR watch. Every other
/// failure stops the pass and is returned in [`ChildPass::error`], with the
/// child index left at the failing child so it is retried first next poll.
/// Child state for children no longer in `children` is reaped once a pass has
/// visited every child; a stopped pass keeps it so an in-flight child is never
/// dropped.
pub(super) async fn poll_children(
    p: &mut PollCtx<'_>,
    viewer: &str,
    parent_key: &str,
    children: &[ExpandedChild],
) -> ChildPass {
    let mut pass = ChildPass {
        error: None,
        succeeded: Vec::new(),
        not_found: Vec::new(),
    };
    let len = children.len();
    if len == 0 {
        reap_absent_children(p, parent_key, children);
        return pass;
    }
    let mut parent = target_state(p.state, parent_key);
    let start = parent.child_index % len;
    for offset in 0..len {
        let index = (start + offset) % len;
        if p.budget == 0 {
            parent.child_index = index;
            p.state.targets_state.insert(parent_key.to_string(), parent);
            pass.error = Some(ApiError::BudgetExhausted);
            return pass;
        }
        let key = children[index].state_key(parent_key);
        let result = match &children[index] {
            ExpandedChild::Repo { full_name } => {
                poll_repo_listing(p, viewer, full_name, &key, &RepoFilters::default()).await
            }
            ExpandedChild::Pr { repo, number } => poll_pr(p, viewer, repo, *number, &key).await,
        };
        match result {
            Ok(()) => {
                pass.succeeded.push(index);
                parent.child_index = (index + 1) % len;
            }
            Err(ApiError::BudgetExhausted) => {
                parent.child_index = index;
                p.state.targets_state.insert(parent_key.to_string(), parent);
                pass.error = Some(ApiError::BudgetExhausted);
                return pass;
            }
            Err(ApiError::NotFound(message)) => {
                pass.not_found.push(index);
                p.state
                    .notes
                    .push(format!("{} skipped: {message}", children[index].label()));
                parent.child_index = (index + 1) % len;
            }
            Err(err) => {
                parent.child_index = index;
                p.state.targets_state.insert(parent_key.to_string(), parent);
                pass.error = Some(err);
                return pass;
            }
        }
        p.state
            .targets_state
            .insert(parent_key.to_string(), parent.clone());
    }
    reap_absent_children(p, parent_key, children);
    pass
}

/// Remove the parent's child state entries whose child is no longer part of the
/// expansion, once a pass has visited every child.
fn reap_absent_children(p: &mut PollCtx<'_>, parent_key: &str, children: &[ExpandedChild]) {
    let present: BTreeSet<String> = children
        .iter()
        .map(|child| child.state_key(parent_key))
        .collect();
    p.state
        .targets_state
        .retain(|key, _| !is_child_state_key(parent_key, key) || present.contains(key));
}
