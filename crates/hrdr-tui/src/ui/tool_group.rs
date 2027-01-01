use super::*;

use super::assembly::{
    BodySource,
    DynamicBody,
    PendingBlock,
    cached_body,
};
use super::tool_render::{
    ToolState,
    tool_lines,
};

use hrdr_transcript::ActivitySection;

/// The provider tool-call id of an entry, when it is a tool call (used by
/// tests to locate an entry by its call id).
#[cfg(test)]
pub(crate) fn tool_call_id(kind: &EntryKind) -> Option<&str> {
    match kind {
        EntryKind::Tool { id, .. } => Some(id),
        _ => None,
    }
}

/// The summary block of an activity section: the packed `{mark} Thought for 1m
/// 32s · ran 2 commands · read 1 file` line(s) on the page background, like a
/// thought or the model's output. Clicking it toggles the section — expanded,
/// its thoughts and calls render below it in original order; collapsed, they
/// fold away. Built through the same block path as every other entry; its body
/// is dynamic because the mark, the live thinking time and the counts change
/// every frame, and while a thought streams its wrapping is re-measured each
/// frame instead of cached as a fixed height.
pub(super) fn activity_summary_block(
    app: &App,
    transcript: &[Entry],
    section: &ActivitySection,
    w: usize,
) -> PendingBlock {
    // Hash the ordered member sequence and summary so a call joining, settling
    // or changing timing re-measures the height; the rows themselves are
    // rebuilt every frame the block is visible. The length keeps repeated equal
    // hashes from cancelling out.
    let mut hasher = DefaultHasher::new();
    section.members.len().hash(&mut hasher);
    for &member in &section.members {
        if let Some(entry) = transcript.get(member) {
            entry.content_hash.hash(&mut hasher);
        }
    }
    section.summary.hash(&mut hasher);
    let members_hash = hasher.finish();
    let body_key = (members_hash, w as u16, app.verbose, app.thinking, false);
    let head = transcript
        .get(section.head)
        .expect("an activity section always has a head entry");
    let body = BodySource::Dynamic(DynamicBody::Activity {
        entry_idx: section.head,
        entry_id: head.id(),
        summary: Rc::new(section.summary.clone()),
    });
    PendingBlock {
        idx: section.head,
        kind: BlockKind::Assistant,
        role: BlockRole::Summary,
        body,
        lent: Vec::new(),
        body_key,
        // Under `/verbose` every section is already fully expanded and a click
        // has nothing to toggle, so the summary is no click or hover target.
        hit_target: (!app.verbose).then_some(ChunkTarget::SectionSummary(section.head)),
        msgs: 0,
    }
}

/// One tool call's block — the same path every tool block uses (cached body →
/// [`tool_lines`] → the shared block chrome). A settled call renders in full;
/// a running one shows its live tail. It renders only while its activity
/// section is expanded (or `/verbose` shows everything), so an expanded section
/// reveals a described shell call's raw command too. Clicking the block folds an
/// activity section you expanded back to the summary (under `/verbose` the
/// section stays open).
pub(super) fn tool_call_block(app: &App, member: &Entry, idx: usize, w: usize) -> PendingBlock {
    let theme = &app.theme;
    let DisplayEntry::Tool {
        name,
        args,
        result,
        ok,
        done,
        ..
    } = member.display()
    else {
        unreachable!("only tool members render as tool blocks");
    };
    // `tool_lines` does not branch on `/verbose` for a tool call: the raw shell
    // command shows whenever the call renders, so the verbose, full-reasoning
    // and entry-open key fields stay false.
    let body_key = (member.content_hash, w as u16, false, false, false);
    let body = cached_body(app.render_cache_id, idx, body_key, || {
        tool_lines(
            theme,
            app.unix_style_paths(),
            name,
            &args,
            &result,
            ToolState {
                ok,
                done,
                frame: SPINNER[0],
            },
            inner_width(w) as usize,
        )
    });
    PendingBlock {
        idx,
        kind: BlockKind::Tool,
        role: BlockRole::Other,
        body: if done {
            BodySource::Cached(body)
        } else {
            BodySource::CachedAnimated { rows: body }
        },
        lent: Vec::new(),
        body_key,
        // A click on an expanded call folds its section back; under `/verbose`
        // the section stays open, so the call is neither click nor hover target.
        hit_target: (!app.verbose).then_some(ChunkTarget::Entry(idx)),
        msgs: 0,
    }
}
