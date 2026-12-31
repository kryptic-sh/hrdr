//! Nurture's event taxonomy and the stable event record it emits.
//!
//! Each event carries a stable id derived from its source (a comment id, a
//! review id, or a content-derived transition key) so re-discovering the same
//! change dedupes in the pending journal instead of being emitted twice.

use serde::{
    Deserialize,
    Serialize,
};

/// One kind in nurture's event taxonomy. Serialized as its dotted name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) enum EventKind {
    #[serde(rename = "issue.comment")]
    IssueComment,
    #[serde(rename = "issue.state")]
    IssueState,
    #[serde(rename = "pr.comment")]
    PrComment,
    #[serde(rename = "pr.review")]
    PrReview,
    #[serde(rename = "pr.review_comment")]
    PrReviewComment,
    #[serde(rename = "pr.ci")]
    PrCi,
    #[serde(rename = "pr.mergeable")]
    PrMergeable,
    #[serde(rename = "pr.ready_for_review")]
    PrReadyForReview,
    #[serde(rename = "pr.state")]
    PrState,
    #[serde(rename = "item.opened")]
    ItemOpened,
    #[serde(rename = "mention")]
    Mention,
    #[serde(rename = "review_requested")]
    ReviewRequested,
}

impl EventKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::IssueComment => "issue.comment",
            Self::IssueState => "issue.state",
            Self::PrComment => "pr.comment",
            Self::PrReview => "pr.review",
            Self::PrReviewComment => "pr.review_comment",
            Self::PrCi => "pr.ci",
            Self::PrMergeable => "pr.mergeable",
            Self::PrReadyForReview => "pr.ready_for_review",
            Self::PrState => "pr.state",
            Self::ItemOpened => "item.opened",
            Self::Mention => "mention",
            Self::ReviewRequested => "review_requested",
        }
    }
}

/// One event emitted by a poll, as one JSON object in the JSONL report and as
/// entered in the pending journal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct NurtureEvent {
    pub id: String,
    pub kind: EventKind,
    pub repo: String,
    pub number: u64,
    pub actor: Option<String>,
    pub url: Option<String>,
    pub timestamp: Option<String>,
    pub summary: String,
}

/// Longest summary kept for one event, in characters including an ellipsis.
pub(crate) const SUMMARY_MAX_CHARS: usize = 200;

/// Collapse whitespace and cap `text` to [`SUMMARY_MAX_CHARS`] for a short
/// one-line event summary.
pub(crate) fn short_summary(text: &str) -> String {
    let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= SUMMARY_MAX_CHARS {
        return flat;
    }
    let head: String = flat.chars().take(SUMMARY_MAX_CHARS - 1).collect();
    format!("{head}…")
}

/// A stable event id: the kind, the item, and a deterministic detail key from
/// the source object or transition.
pub(crate) fn event_id(kind: EventKind, repo: &str, number: u64, detail: &str) -> String {
    format!("{}:{repo}#{number}:{detail}", kind.as_str())
}

fn is_login_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '-' | '_')
}

/// Whether `body` mentions `login` as an `@login` token (case-insensitive, with
/// a boundary on both sides so `@me` does not match `@me-too`).
pub(crate) fn mentions_login(body: &str, login: &str) -> bool {
    if login.is_empty() {
        return false;
    }
    let lower = body.to_lowercase();
    let needle = format!("@{}", login.to_lowercase());
    lower.match_indices(&needle).any(|(start, _)| {
        let end = start + needle.len();
        let before_ok = lower[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !is_login_char(c));
        let after_ok = lower[end..]
            .chars()
            .next()
            .is_none_or(|c| !is_login_char(c));
        before_ok && after_ok
    })
}

/// Whether an event whose actor is `actor` was authored by our own login and
/// must be ignored by default.
pub(crate) fn is_self_authored(actor: Option<&str>, viewer: Option<&str>) -> bool {
    matches!((actor, viewer), (Some(actor), Some(viewer)) if actor.eq_ignore_ascii_case(viewer))
}
