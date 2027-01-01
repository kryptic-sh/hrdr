use super::*;

use super::assembly::{
    BodySource,
    PendingBlock,
    cached_body,
};
use super::tool_render::{
    ToolState,
    tool_lines_on,
};

use hrdr_transcript::{
    ActivityMark,
    ActivitySection,
    ActivitySummary,
};

use super::assembly::{
    list_row_slot,
    summary_body_slot,
};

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
/// thought or the model's output. Clicking it toggles the section between
/// collapsed and listed (`ActivitySectionState`: collapsed → listed → member
/// body open); listed, one one-line row per member renders below it on the
/// section's own surface ([`BlockKind::ActivityBody`]), and a row opens its own
/// member's body there. The line reports only what has settled — its mark is
/// the settled outcome and its counts cover the finished members
/// (`ActivitySummary`) — so a member still in flight changes nothing on it; the
/// member's own row carries the live spinner, and the turn's working row says
/// what is running now. Built through the same block path as every other entry,
/// and cached like one: nothing on the line moves between frames, and the
/// summary, the member sequence and the width it wraps to are all in the body
/// key, so a member settling or a resize re-renders it and every other frame
/// reuses the rows.
pub(super) fn activity_summary_block(
    app: &App,
    transcript: &[Entry],
    section: &ActivitySection,
    w: usize,
) -> PendingBlock {
    // Hash the ordered member sequence and summary, so a call joining, settling
    // or changing timing re-renders the rows and re-measures the height. The
    // length keeps repeated equal hashes from cancelling out.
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
    let summary = section.summary.clone();
    let inner = usize::from(inner_width(w));
    let theme = &app.theme;
    let body = cached_body(
        app.render_cache_id,
        summary_body_slot(section.head),
        body_key,
        || summary_lines(&summary, theme, inner),
    );
    PendingBlock {
        idx: section.head,
        kind: BlockKind::Assistant,
        role: BlockRole::Summary,
        body: BodySource::Cached(body),
        lent: Vec::new(),
        body_key,
        // Under `/verbose` every section is already fully expanded and a click
        // has nothing to toggle, so the summary is no click or hover target.
        hit_target: (!app.verbose).then_some(ChunkTarget::SectionSummary(section.head)),
        msgs: 0,
    }
}

/// The summary line's rows: the settled mark, then the ` · `-joined segments of
/// what the section has finished, packed to `inner` columns. The mark is the
/// settled outcome (never the spinner — a running member shows its own spinner
/// in its row, and the working row says what the turn is doing now) and the
/// segments count the settled members alone.
fn summary_lines(summary: &ActivitySummary, theme: &Theme, inner: usize) -> Vec<Line<'static>> {
    let (mark, color) = match summary.mark() {
        ActivityMark::Ok => ("✓", theme.success),
        ActivityMark::Failed => ("✗", theme.error),
        ActivityMark::NothingSettled => ("·", theme.muted),
    };
    let muted = Style::default().fg(theme.muted);
    let mut packed = pack_loader_segments(&summary.sections(), inner);
    if packed.is_empty() {
        // Nothing settled yet: the row stays — it stands for the section and
        // carries the click that lists its members — wearing only its neutral
        // mark.
        packed.push(String::new());
    }
    packed
        .into_iter()
        .enumerate()
        .map(|(i, text)| {
            let mut spans = Vec::new();
            if i == 0 {
                let label = if text.is_empty() {
                    mark.to_string()
                } else {
                    format!("{mark} ")
                };
                spans.push(Span::styled(label, Style::default().fg(color)));
            }
            spans.push(Span::styled(text, muted));
            Line::from(spans)
        })
        .collect()
}

/// One tool call's block — the same path every tool block uses (cached body →
/// [`tool_lines`] → the shared block chrome). A settled call renders in full;
/// a running one shows its live tail. It renders as a listed activity
/// section's member body under that member's row (or under `/verbose`, which
/// shows every body in full), so the expansion reveals a described shell
/// call's raw command too. `section_bg` is the surface an open body wears when
/// it sits under a listed section's row ([`Theme::activity_bg`]) — the call's
/// own block background is the prompt's; `None` for a block outside a listed
/// section. Clicking the body closes that member's body, never the whole
/// list.
pub(super) fn tool_call_block(
    app: &App,
    member: &Entry,
    idx: usize,
    w: usize,
    section_bg: Option<Color>,
) -> PendingBlock {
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
    // `tool_lines_on` does not branch on `/verbose` for a tool call: the raw
    // shell command shows whenever the call renders, so the verbose,
    // full-reasoning and entry-open key fields stay false. The surface the
    // call renders on is part of the body's key: its spans carry it.
    let bg = section_bg.unwrap_or_else(|| BlockKind::Tool.bg(theme));
    let mut hasher = DefaultHasher::new();
    member.content_hash.hash(&mut hasher);
    section_bg.is_some().hash(&mut hasher);
    let body_key = (hasher.finish(), w as u16, false, false, false);
    let body = cached_body(app.render_cache_id, idx, body_key, || {
        tool_lines_on(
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
            bg,
            inner_width(w) as usize,
        )
    });
    PendingBlock {
        idx,
        kind: match section_bg {
            Some(_) => BlockKind::ActivityBody,
            None => BlockKind::Tool,
        },
        role: BlockRole::Other,
        body: if done {
            BodySource::Cached(body)
        } else {
            BodySource::CachedAnimated { rows: body }
        },
        lent: Vec::new(),
        body_key,
        // A click on an open body closes that member's body, never the whole
        // list; under `/verbose` the section shows everything, so the call is
        // neither click nor hover target.
        hit_target: (!app.verbose).then_some(ChunkTarget::Entry(idx)),
        msgs: 0,
    }
}

/// One member's row in a listed activity section: a single line naming the
/// member — a thought's first line, or a tool call's own one-line summary with
/// its status mark — indented behind an open/closed caret. Clicking the row
/// opens or closes that member's body alone; the list stays.
///
/// The row is built through the shared block path with [`BlockRole::ListRow`]
/// (no vertical pad rows), so it costs one screen row whatever it holds, and
/// cached under a slot of its own so it does not evict the body block that
/// shares its member's transcript index.
pub(super) fn activity_member_row_block(
    app: &App,
    member: &Entry,
    idx: usize,
    w: usize,
    body_open: bool,
    clickable: bool,
) -> PendingBlock {
    let theme = &app.theme;
    let unix_style_paths = app.unix_style_paths();
    // The settled duration a thought row carries (`took_ms` is outside the
    // content hash, and a running tool's glyph animates through
    // `CachedAnimated`, so neither belongs in the key).
    let took_ms = match &member.kind {
        EntryKind::Reasoning { took_ms, .. } => *took_ms,
        _ => None,
    };
    let running = matches!(&member.kind, EntryKind::Tool { done: false, .. });
    let mut hasher = DefaultHasher::new();
    member.content_hash.hash(&mut hasher);
    body_open.hash(&mut hasher);
    took_ms.hash(&mut hasher);
    unix_style_paths.hash(&mut hasher);
    let body_key = (hasher.finish(), w as u16, body_open, false, false);
    let inner = usize::from(inner_width(w));
    let rows = cached_body(app.render_cache_id, list_row_slot(idx), body_key, || {
        vec![member_row_line(
            theme,
            unix_style_paths,
            member,
            body_open,
            inner,
        )]
    });
    PendingBlock {
        idx,
        kind: BlockKind::ActivityBody,
        role: BlockRole::ListRow,
        body: if running {
            BodySource::CachedAnimated { rows }
        } else {
            BodySource::Cached(rows)
        },
        lent: Vec::new(),
        body_key,
        hit_target: clickable.then_some(ChunkTarget::ActivityMember(idx)),
        msgs: 0,
    }
}

/// The one line of a member row: caret, then either `thinking — first line`
/// (with the settled duration when known) or the tool's status mark and
/// `name: summary`. A failed call's summary wears the error colour, so a
/// failure reads apart from a settled success.
fn member_row_line(
    theme: &Theme,
    unix_style_paths: bool,
    member: &Entry,
    body_open: bool,
    width: usize,
) -> Line<'static> {
    let caret = if body_open { "▾ " } else { "▸ " };
    let caret_style = Style::default().fg(theme.faint);
    let muted = Style::default().fg(theme.muted);
    let mut spans: Vec<Span<'static>> = vec![Span::styled(caret, caret_style)];
    match member.display() {
        DisplayEntry::Reasoning { text, took_ms } => {
            spans.push(Span::styled("thinking", muted));
            spans.push(Span::styled(" — ", caret_style));
            let used: usize = spans.iter().map(Span::width).sum();
            let suffix = took_ms.map(|ms| format!(" · {}", human_duration(ms)));
            let reserved = suffix
                .as_deref()
                .map_or(0, |suffix| UnicodeWidthStr::width(suffix) + 1);
            let excerpt = first_line(&text);
            let room = width.saturating_sub(used + reserved);
            if room > 0 {
                spans.push(Span::styled(
                    truncate_label(&excerpt, room),
                    Style::default().fg(theme.muted),
                ));
            }
            if let Some(suffix) = suffix {
                spans.push(Span::styled(suffix, caret_style));
            }
        }
        DisplayEntry::Tool {
            name,
            args,
            ok,
            done,
            ..
        } => {
            let (mark, mark_color) = if !done {
                (SPINNER[0], theme.warn)
            } else if ok {
                ("✓", theme.success)
            } else {
                ("✗", theme.error)
            };
            spans.push(Span::styled(
                format!("{mark} "),
                Style::default().fg(mark_color),
            ));
            spans.push(Span::styled(
                name.to_string(),
                Style::default().fg(theme.warn).bold(),
            ));
            let summary = tool_row_summary(name, &args, unix_style_paths);
            if !summary.is_empty() {
                // The columns the caret, the mark, the name and the `: ` take.
                let used: usize = spans.iter().map(Span::width).sum::<usize>() + 2;
                let label_style = if done && !ok {
                    Style::default().fg(theme.error_text)
                } else {
                    muted
                };
                spans.push(Span::styled(": ", muted));
                let room = width.saturating_sub(used);
                if room > 0 {
                    spans.push(Span::styled(truncate_label(&summary, room), label_style));
                }
            }
        }
        _ => unreachable!("only thinking blocks and tool calls are activity members"),
    }
    Line::from(spans)
}

/// The one-line summary a tool member's row prints after its name: a shell
/// call's command line, the tool's own headline (`read`'s path, a grep
/// pattern, `git status --short`), or the first argument row of a tool that
/// has no headline.
fn tool_row_summary(name: &str, args: &str, unix_style_paths: bool) -> String {
    let display = hrdr_app::tool_display(name, args, unix_style_paths);
    if let hrdr_app::ToolBody::Shell { command } = &display.body {
        let line = first_line(command);
        if !line.is_empty() {
            return line;
        }
    }
    if !display.headline.is_empty() {
        return first_line(&display.headline);
    }
    if let hrdr_app::ToolBody::Details(rows) = &display.body
        && let Some((key, value)) = rows.iter().find(|(_, value)| !value.trim().is_empty())
    {
        let value = first_line(value);
        return if key.is_empty() {
            value
        } else {
            format!("{key} {value}")
        };
    }
    first_line(args)
}

/// The first non-empty line of `text`, trimmed — the piece of a thinking block
/// or command that names it on one row.
fn first_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default()
        .to_string()
}

/// `text` cut to `width` display columns, ending in `…` when it had to be
/// shortened; empty when `width` leaves no room for a single column.
fn truncate_label(text: &str, width: usize) -> String {
    if UnicodeWidthStr::width(text) <= width {
        return text.to_string();
    }
    if width == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0usize;
    for c in text.chars() {
        let w = UnicodeWidthChar::width(c).unwrap_or(0);
        if used + w + 1 > width {
            break;
        }
        out.push(c);
        used += w;
    }
    out.push('…');
    out
}

/// The blank row after a member row of a listed section: the line between two
/// list rows, or the gap that closes the section against the block below it.
/// The gap between two rows is a toggle target — clicking it folds the list
/// back to its summary (`SectionSummary`); the trailing one after the last
/// member holds nothing to toggle. Both wear the section's own surface
/// ([`BlockKind::ActivityBody`]), so the gap is part of the expanded region and
/// not a strip of the page through it. The compact layout style draws no blank
/// rows, so the assembly emits none for it.
pub(super) fn activity_list_separator_block(
    idx: usize,
    w: usize,
    close: Option<usize>,
) -> PendingBlock {
    let body_key = (0u64, w as u16, false, false, false);
    PendingBlock {
        idx,
        kind: BlockKind::ActivityBody,
        role: BlockRole::ListSeparator,
        body: BodySource::Cached(Rc::new(vec![Line::raw("")])),
        lent: Vec::new(),
        body_key,
        hit_target: close.map(ChunkTarget::ActivityListGap),
        msgs: 0,
    }
}
