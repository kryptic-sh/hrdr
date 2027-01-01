//! The expanded activity section's member blocks and the finalized-block
//! record the transcript assembly collects every block into.
//!
//! A member shown as a block is a thought (`reasoning_block`, its folded
//! summary line or its full text) or a tool call (`tool_call_block` in
//! `tool_group`), picked by `member_body_block`. `FinalizedBlock` and
//! `finalize_block` hold a pending block with its already-decided relationship
//! to the follower: the follower's background, and whether a listed section's
//! gap row sits below it.

use super::*;

use super::assembly::{
    BodyKey,
    BodySource,
    DynamicBody,
    PendingBlock,
    cached_body,
};
use super::tool_group::tool_call_block;

/// An owned block plus the already-decided relationship to its follower.
/// Assembly never builds frame-borrowed chunks or lazy closures.
#[derive(Clone)]
pub(super) struct FinalizedBlock {
    pub(super) block: PendingBlock,
    pub(super) next_bg: Option<Color>,
    /// The block below is a listed section's gap row, which is its own blank
    /// separation: this block drops its bottom pad for it and gets no separator
    /// row of its own.
    pub(super) next_list_gap: bool,
}

pub(super) fn finalize_block(
    blocks: &mut Vec<FinalizedBlock>,
    pending: Option<PendingBlock>,
    next_bg: Option<Color>,
    next_list_gap: bool,
) {
    if let Some(block) = pending {
        blocks.push(FinalizedBlock {
            block,
            next_bg,
            next_list_gap,
        });
    }
}

/// The block for one thinking member of an activity section: with `/thinking`
/// on, the thought's full text; otherwise a folded `✓ Thought for …` summary
/// line that opens its text on click (`open_entries`), or the open text once
/// the reader has opened it. `section_bg` is the surface an open body wears
/// when it sits under a listed section's row ([`Theme::activity_bg`]);
/// `None` for the block as the entry itself renders it.
fn reasoning_block(
    app: &App,
    entry: &Entry,
    idx: usize,
    width: u16,
    inner: u16,
    section_bg: Option<Color>,
) -> PendingBlock {
    let entry_open = app.open_entries.contains(&entry.id());
    let full = app.thinking || entry_open;
    let open = !app.thinking && full;
    let theme = &app.theme;
    let kind = match section_bg {
        Some(_) => BlockKind::ActivityBody,
        None => BlockKind::Reasoning,
    };
    let bg = section_bg.unwrap_or_else(|| BlockKind::Reasoning.bg(theme));
    // An open thought's markdown carries the background its code and inline
    // code spans sit on, so the surface is part of the body's cache key.
    let mut hasher = DefaultHasher::new();
    entry.content_hash.hash(&mut hasher);
    section_bg.is_some().hash(&mut hasher);
    let ck: BodyKey = (hasher.finish(), width, app.verbose, full, entry_open);
    if app.thinking {
        let body = cached_body(app.render_cache_id, idx, ck, || {
            let DisplayEntry::Reasoning { text, .. } = entry.display() else {
                unreachable!("only reasoning members render as reasoning blocks");
            };
            markdown_lines(&text, &theme.reasoning_md, bg, inner)
        });
        PendingBlock {
            idx,
            kind,
            role: BlockRole::ModelText,
            body: BodySource::Cached(body),
            lent: Vec::new(),
            body_key: ck,
            hit_target: None,
            msgs: 0,
        }
    } else {
        // A folded thought is a summary line; one opened in full is the
        // model's text.
        let role = if open {
            BlockRole::ModelText
        } else {
            BlockRole::Summary
        };
        PendingBlock {
            idx,
            kind,
            role,
            body: BodySource::Dynamic(DynamicBody::Reasoning {
                entry_idx: idx,
                entry_id: entry.id(),
                open,
                section: section_bg.is_some(),
            }),
            lent: Vec::new(),
            body_key: ck,
            hit_target: Some(ChunkTarget::Entry(idx)),
            msgs: 0,
        }
    }
}

/// The block for an activity member whose body is shown: a tool call's block,
/// or a thought's (its full text, or the folded `✓ Thought for …` line when it
/// is not open). `section_bg` is the surface a body opened under a listed
/// section's row wears ([`Theme::activity_bg`]); `None` for a member block the
/// section does not list (`/verbose`, a folded section's `/thinking` thought),
/// which keeps its own block background.
pub(super) fn member_body_block(
    app: &App,
    member: &Entry,
    idx: usize,
    width: u16,
    inner: u16,
    section_bg: Option<Color>,
) -> PendingBlock {
    if matches!(member.kind, EntryKind::Tool { .. }) {
        tool_call_block(app, member, idx, width as usize, section_bg)
    } else {
        reasoning_block(app, member, idx, width, inner, section_bg)
    }
}
