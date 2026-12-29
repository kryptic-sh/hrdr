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

/// Tools that always render in full, whatever the collapse state: they return
/// the patch they applied, so the diff is never hidden behind a summary.
fn is_always_full_tool(name: &str) -> bool {
    matches!(name, "edit" | "replace")
}

/// A tool call that participates in grouping — everything but the always-full
/// `edit`/`replace`, which always render and never group: they break the run
/// and show as their own full entries.
pub(super) fn is_groupable_tool(kind: &EntryKind) -> bool {
    matches!(kind, EntryKind::Tool { name, .. } if !is_always_full_tool(name))
}

/// The provider tool-call id of an entry, when it is a tool call (used by
/// tests to locate an entry by its call id).
#[cfg(test)]
pub(crate) fn tool_call_id(kind: &EntryKind) -> Option<&str> {
    match kind {
        EntryKind::Tool { id, .. } => Some(id),
        _ => None,
    }
}

/// Whether a tool run can absorb `entry`: another collapsible tool call, or an
/// entry that renders nothing of its own — an empty assistant turn (the marker
/// a tool-only turn leaves behind) or an empty thinking block, judged on the
/// display-cleaned text so a wrapper-only entry counts as empty. Anything
/// visible — a user prompt, rendered text or reasoning, stats, a notice, an
/// `edit`/`replace` call — ends the run.
pub(super) fn group_absorbs(entry: &Entry) -> bool {
    match entry.display() {
        DisplayEntry::Tool { name, .. } => !is_always_full_tool(name),
        DisplayEntry::Assistant(text) => text.trim().is_empty(),
        DisplayEntry::Reasoning { text, .. } => text.trim().is_empty(),
        _ => false,
    }
}

/// Where a tool group ends: one past the run beginning at `start` — the
/// collapsible tool calls plus the invisible entries between them, so a tool
/// call that arrives after an empty turn marker merges into the group already
/// open instead of starting a new one. A visible entry (`edit`/`replace`, a
/// user prompt, rendered text or reasoning, stats, a notice) ends the run.
pub(super) fn tool_group_end(transcript: &[Entry], start: usize) -> usize {
    let mut end = start + 1;
    while end < transcript.len() && group_absorbs(&transcript[end]) {
        end += 1;
    }
    end
}

/// The head index of the tool group `idx` belongs to. One expansion level
/// means every click on a grouped tool — the summary header or one of its
/// rendered children — toggles the whole group, so the click handler resolves
/// any member index back to its head. A group holds one call or many; only an
/// always-full call (`edit`/`replace`) has no head.
pub(crate) fn tool_group_head(transcript: &[Entry], idx: usize) -> Option<usize> {
    let entry = transcript.get(idx)?;
    if !is_groupable_tool(&entry.kind) {
        return None;
    }
    // The head is the FIRST tool of the contiguous absorbable stretch `idx`
    // sits in — the run's oldest call. Walk back through the absorbed entries
    // (turn markers included) and take the last tool found.
    (0..=idx)
        .rev()
        .take_while(|&i| group_absorbs(&transcript[i]))
        .filter(|&i| is_groupable_tool(&transcript[i].kind))
        .last()
}

/// The verb phrase for one tool's summary section: `(past, progressive, noun,
/// has-for)` — "ran 2 commands" once the group is done, "running 2 commands"
/// while any call is still going; `has-for` inserts the "for" in "searched for
/// 2 patterns". Unmapped tools fall back to their bare name + count.
fn tool_action(name: &str) -> Option<(&'static str, &'static str, &'static str, bool)> {
    match name {
        "shell" => Some(("ran", "running", "command", false)),
        "read" => Some(("read", "reading", "file", false)),
        "write" => Some(("wrote", "writing", "file", false)),
        // "loaded", not "used": `shell`'s own noun is also `command`, and the
        // verb is all that keeps "ran 2 commands" and this apart in one summary.
        "command" => Some(("loaded", "loading", "command", false)),
        "skill" => Some(("loaded", "loading", "skill", false)),
        "grep" | "find" => Some(("searched", "searching", "pattern", true)),
        "ls" | "tree" => Some(("listed", "listing", "directory", false)),
        _ => None,
    }
}

/// The noun pluralized for `n` (1 stays singular; `directory` → `directories`).
fn plural(noun: &str, n: usize) -> String {
    if n == 1 {
        return noun.to_string();
    }
    if let Some(stem) = noun.strip_suffix('y') {
        format!("{stem}ies")
    } else {
        format!("{noun}s")
    }
}

/// The summary for a tool group: one verb section per distinct tool name in
/// the order the calls appear (`ran 2 commands`, `loaded 1 command`, `searching
/// for 2 patterns`, `listing 3 directories`) — no `called N tools` total, the
/// sections themselves are the summary. The sections are ` · `-joined and
/// wrapped by [`pack_loader_segments`] exactly like the live loader, so a
/// narrow terminal wraps by section with indented continuation rows. Also
/// reports whether any call is still running and whether every finished call
/// succeeded.
pub(super) fn tool_group_summary(members: &[Entry]) -> (Vec<String>, bool, bool) {
    let mut counts: Vec<(String, usize)> = Vec::new();
    let mut running = false;
    let mut all_ok = true;
    for e in members {
        if let EntryKind::Tool { name, ok, done, .. } = &e.kind {
            running |= !done;
            all_ok &= ok;
            match counts.iter_mut().find(|(n, _)| n == name) {
                Some((_, c)) => *c += 1,
                None => counts.push((name.clone(), 1)),
            }
        }
    }
    let mut sections = Vec::new();
    for (name, n) in counts {
        let section = match tool_action(&name) {
            Some((past, prog, noun, for_)) => {
                let verb = if running { prog } else { past };
                let noun = plural(noun, n);
                if for_ {
                    format!("{verb} for {n} {noun}")
                } else {
                    format!("{verb} {n} {noun}")
                }
            }
            None => format!("{name} {n}"),
        };
        sections.push(section);
    }
    (sections, running, all_ok)
}

/// The summary block of a tool group: the packed `{mark} ran 2 commands · read
/// 1 file` line(s) on the page background, like a thought or the model's
/// output. Clicking it toggles the group — expanded, the calls render below it
/// as ordinary tool blocks; collapsed, they fold away. Built through the same
/// block path as every other entry; its body is dynamic because the mark and
/// the counts change every frame, but its height is stable at any width.
pub(super) fn tool_group_summary_block(
    app: &App,
    members: &[Entry],
    head_idx: usize,
    w: usize,
) -> PendingBlock {
    let (sections, running, all_ok) = tool_group_summary(members);
    // Hash the ordered member sequence so a call joining or settling re-measures
    // the (stable) height; the rows themselves are rebuilt every frame the block
    // is visible. The length keeps repeated equal hashes from cancelling out.
    let mut hasher = DefaultHasher::new();
    members.len().hash(&mut hasher);
    for member in members {
        member.content_hash.hash(&mut hasher);
    }
    let members_hash = hasher.finish();
    let body_key = (members_hash, w as u16, app.verbose, app.verbose, false);
    let body = BodySource::Dynamic(DynamicBody::ToolGroup {
        entry_idx: head_idx,
        entry_id: members
            .first()
            .expect("a tool group always has a head")
            .id(),
        sections: Rc::new(sections),
        running,
        all_ok,
    });
    PendingBlock {
        idx: head_idx,
        kind: BlockKind::Assistant,
        body,
        lent: Vec::new(),
        body_key,
        tool_idx: Some(head_idx),
        msgs: 0,
    }
}

/// One tool call's block — the same path every tool block uses (cached body →
/// [`tool_lines`] → the shared block chrome). A settled call renders in full;
/// a running one shows its live tail. Clicking the block folds the group back
/// to its summary; a described shell call's own row toggles its command
/// instead (its group summary still folds the group).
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
    // `/verbose` shows everything, so a described shell call's raw command
    // renders there too alongside the per-call fold.
    let entry_open = app.open_entries.contains(&member.id());
    let open = app.verbose || entry_open;
    let body_key = (member.content_hash, w as u16, app.verbose, open, entry_open);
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
                detail_open: open,
            },
            inner_width(w) as usize,
        )
    });
    PendingBlock {
        idx,
        kind: BlockKind::Tool,
        body: if done {
            BodySource::Cached(body)
        } else {
            BodySource::CachedAnimated { rows: body }
        },
        lent: Vec::new(),
        body_key,
        tool_idx: Some(idx),
        msgs: 0,
    }
}
