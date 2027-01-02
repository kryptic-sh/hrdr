//! Rendering: transcript + TODO panel + vim input pane + status line.

use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{
    Constraint,
    Layout,
    Position,
    Rect,
};
use ratatui::style::{
    Color,
    Modifier,
    Style,
};
use ratatui::text::{
    Line,
    Span,
};
use ratatui::widgets::{
    Paragraph,
    Scrollbar,
    ScrollbarOrientation,
    ScrollbarState,
    Wrap,
};
use std::cell::RefCell;
use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{
    Hash,
    Hasher,
};
use std::rc::Rc;
use unicode_width::{
    UnicodeWidthChar,
    UnicodeWidthStr,
};

use crate::app::{
    App,
    DisplayEntry,
    Entry,
    EntryKind,
    HitRect,
    PanelScroll,
    SelectionSpan,
    StatusBarMode,
};
use crate::theme::{
    Theme,
    hover_colors,
    lighten_block_bg,
};
use hrdr_app::ColorDepth;
use hrdr_app::HighlightTheme;
use hrdr_app::LayoutStyle;
use hrdr_transcript::human_duration;

mod assembly;
mod block;
mod diff_block;
mod modals;
mod panels;
mod peer;
mod pulse;
mod section;
mod status;
mod sticky;
mod tool_group;
mod tool_render;
mod working_line;

use assembly::{
    cached_assembly,
    materialize_transcript,
    queued_chunks,
};
use modals::{
    draw_ask_modal,
    draw_command_selector,
    draw_completion,
    draw_effort_selector,
    draw_login_modal,
    draw_model_selector,
    draw_notice_popup,
    draw_session_selector,
    draw_theme_selector,
};
use panels::{
    Above,
    live_panel_chunks,
    working_row_chunks,
};
use status::{
    StatusSection,
    build_status_sections,
    draw_statusbar,
    header_lines,
    status_wrap_rows,
    statusline_pad_rows,
};

#[cfg(test)]
pub(crate) use assembly::block_cache_ptr;
pub(crate) use assembly::clear_transcript_cache;
pub(crate) use block::{
    BLOCK_PAD_X,
    BORDER_BAR,
    BlockKind,
    BlockRole,
    VerticalPad,
    inner_width,
    layout_pad,
    pad_line,
    render_block,
    render_block_flush,
    render_block_padded,
    wrap_spans,
};
pub(crate) use modals::{
    SessionRows,
    truncate_chars,
};
pub(crate) use panels::{
    PanelId,
    todo_is_finished,
};
pub(crate) use status::{
    splash_lines,
    status_inputs,
};
pub(crate) use sticky::{
    UserMark,
    next_user_message,
    previous_user_message,
};
#[cfg(test)]
pub(crate) use tool_group::tool_call_id;

#[cfg(test)]
use status::custom_status_spans;

#[cfg(test)]
mod tests;

pub(crate) fn draw(f: &mut Frame, app: &mut App) {
    let area = f.area();
    app.logo_visible = false;
    // The status-line payload carries the width the command should render for:
    // the row's content width, not the terminal's, because the block chrome
    // takes its padding columns out of what the line can use.
    app.terminal_width = inner_width(area.width as usize);

    // Bring every pane up to date with its agent *before* anything reads one: the
    // loader's height, the status bar and the transcript must all describe the same
    // frame. (This is also what pins the pane being viewed, so the agent does not
    // release it out from under the reader.)
    app.sync_panes();

    // Input pane auto-grows 1..=INPUT_MAX_ROWS text rows with the content.
    // Inner width = full width minus the horizontal padding on both sides; the
    // extra two rows are the blank padding above and below.
    let input_inner_w = area.width.saturating_sub(INPUT_PAD_X as u16 * 2);
    let input_height = app
        .editor
        .desired_rows(input_inner_w, hrdr_app::INPUT_MAX_ROWS)
        + 2;

    // Build the row stack dynamically, remembering each section's index. Every
    // section of the input area carries a blank row above itself, so none butts
    // up against the one above it (the scrollback's last block no longer trails
    // a separator of its own) — and that row costs nothing when the section
    // isn't rendered. Each section's own blank is the previous one's blank below.
    //
    // The working status row, the queued prompts, the TODO list and the agent
    // switcher are *not* sections here: they close the transcript instead (see
    // [`working_row_chunks`], [`queued_chunks`] and [`live_panel_chunks`]), so
    // the rows they would have reserved from every frame belong to the
    // scrollback.
    let mut constraints = vec![Constraint::Min(3)];
    let section = |constraints: &mut Vec<Constraint>, height: u16| {
        (height > 0).then(|| {
            constraints.push(Constraint::Length(1));
            constraints.push(Constraint::Length(height));
            constraints.len() - 1
        })
    };
    // A full-page modal (the ask page, a selector, the login modal, a notice
    // popup) owns the page: the input pane and its separator are neither laid
    // out nor drawn, so the modal takes their rows. The status bar stays — its
    // running-command count is a live control under the notice popup.
    let modal_owns_page = app.modal_owns_page();
    let input_idx = if modal_owns_page {
        None
    } else {
        Some(section(&mut constraints, input_height).expect("the input pane always renders"))
    };
    // Status bar: hidden (0 rows), one row (truncate or any custom line), or
    // wrapped (≤4 rows). It renders as a block, so it carries the same
    // horizontal padding as the transcript's — two columns either side — and,
    // in the padded style only (`statusline_padded`), a blank row above and
    // below. That top row is what separates it from the tinted input pane
    // above; the snug default sits flush against it and the screen's bottom.
    //
    // A custom status-line command, once it has something to say, and the
    // embedded hudr bar both own the row on their own terms and are one row
    // tall: the built-in sections are not built at all then, since nothing
    // would draw them.
    let custom_row = app.status_line.line().is_some() || app.status_line.shows_error();
    let hudr_row = app.hudr_bar_active();
    let (sb_left, sb_right, sb_background) = if custom_row || hudr_row {
        (Vec::new(), Vec::new(), None)
    } else {
        build_status_sections(app)
    };
    let sb_inner = inner_width(area.width as usize);
    let sb_rows: u16 = match app.statusbar_mode {
        StatusBarMode::None => 0,
        _ if custom_row || hudr_row => 1,
        StatusBarMode::Truncate => 1,
        StatusBarMode::Wrap => {
            // Wrap packs both sides into the flow; size for the combined set.
            let combined: Vec<StatusSection> = sb_left.iter().chain(&sb_right).cloned().collect();
            status_wrap_rows(&combined, sb_inner as usize, &app.theme).clamp(1, 4)
        }
    };
    let sb_height = if sb_rows > 0 {
        sb_rows + statusline_pad_rows(app) * 2
    } else {
        0
    };
    let statusbar_idx = (sb_height > 0).then(|| {
        constraints.push(Constraint::Length(sb_height));
        constraints.len() - 1
    });
    // With no status bar there's nothing to separate the tinted input pane from
    // the bottom of the screen, so supply the blank row directly. A modal page
    // with no status bar below it takes the whole screen.
    if sb_height == 0 && !modal_owns_page {
        constraints.push(Constraint::Length(1));
    }

    let chunks = Layout::vertical(constraints).split(area);

    app.logo_visible = draw_transcript(f, app, chunks[0]);
    if let Some(i) = input_idx {
        draw_input(f, app, chunks[i]);
    } else {
        // No composer on this frame: drop the previous frame's rects so a click
        // cannot select text nothing painted.
        app.input_rect = HitRect {
            x: 0,
            y: 0,
            w: 0,
            h: 0,
        };
        app.end_button = None;
        app.home_button = None;
    }
    if let Some(i) = statusbar_idx {
        draw_statusbar(f, app, chunks[i], &sb_left, &sb_right, sb_background);
        // Ask the status-line command for a fresh line when the document it
        // would draw has moved (or a turn is running and the interval is due).
        // Spawns nothing on a frame that changed nothing, and never waits on the
        // child: the result arrives as a `TurnMsg` and the next frame paints it.
        // A hidden bar (`statusbar = "none"`) runs nothing at all.
        app.refresh_statusline();
    } else {
        // No bar to click: drop the previous frame's count rect.
        app.background_button = None;
        // Nothing is painted while the bar is hidden, so the payload the runner
        // remembers is one no reader saw: forget it, and the first visible frame
        // runs the command again instead of trusting a stale line.
        app.status_line.invalidate();
    }

    // The `/model` selector, the `/resume` picker and the notice popup are full
    // modals: when one is open it owns the transcript page (and every key), so
    // the completion popup stands down. Each returns the screen rect of its
    // `[X]`, which the mouse handler closes it with.
    // The `ask` question page outranks every other modal; when open it owns the
    // transcript page (and every key), even if a selector or notice popup is
    // open beneath it. Clear `ask_hits` unconditionally before dispatch so a
    // closed or too-small ask never leaves stale rects from the previous frame.
    app.ask_hits.clear();
    app.modal_close = if app.ask_open() {
        draw_ask_modal(f, app, chunks[0])
    } else if let Some(sel) = &app.model_selector {
        draw_model_selector(
            f,
            &app.theme,
            chunks[0],
            sel,
            app.model_loading,
            app.acp_model_loading,
            app.model_source,
        )
    } else if let Some(sel) = &app.session_selector {
        let unix_style_paths = app.unix_style_paths();
        draw_session_selector(
            f,
            &app.theme,
            chunks[0],
            sel,
            &mut app.session_rows,
            unix_style_paths,
        )
    } else if let Some(sel) = &app.theme_selector {
        draw_theme_selector(f, &app.theme, chunks[0], sel)
    } else if let Some(sel) = &app.effort_selector {
        draw_effort_selector(f, &app.theme, chunks[0], sel)
    } else if let Some(sel) = &app.command_selector {
        draw_command_selector(f, &app.theme, chunks[0], sel)
    } else if let Some(modal) = &app.login_modal {
        draw_login_modal(f, &app.theme, chunks[0], modal)
    } else if app.popup.is_some() {
        // Refresh live background popups before borrowing `app.popup` for draw
        // so new command output / completions appear without holding any lock
        // while rendering.
        app.refresh_live_popup();
        let popup = app.popup.as_mut().expect("popup just checked as Some");
        // A slash command's data output (`/status`, `/cost`, `/help`, `/background`, …).
        draw_notice_popup(f, &app.theme, popup, chunks[0])
    } else {
        if let Some(comp) = app.active_completions() {
            // Completion popup (slash command or `@file`), overlaid above the input.
            app.completion_idx = app.completion_idx.min(comp.items.len() - 1);
            if let Some(i) = input_idx {
                draw_completion(f, app, chunks[i], &comp);
            }
        }
        None
    };

    // Last, over everything: the hover highlight on the clickable target under
    // the pointer, the mouse selection (which reads the cells the rest of the
    // frame just painted), and the toast stack.
    draw_hover(f, app);
    draw_selection(f, app);
    hjkl_holler_tui::render_active(
        f,
        area,
        &app.toasts,
        &hjkl_holler_tui::HollerLayout::default(),
        std::time::SystemTime::now(),
    );

    // Last, after the selection has read the real cells into the clipboard and
    // the toasts are on the page: what reaches the terminal is the resolved
    // glyph set and colour depth, never the rich frame the widgets painted.
    crate::glyphs::sanitize(f.buffer_mut(), app.glyphs, app.color_depth);
}

/// Paint the hover state onto whichever clickable rectangle the pointer
/// currently rests on, and the keyboard cursor onto the activity list row it is
/// on, if any. Runs after every widget has published its hit rects for this
/// frame and before [`crate::glyphs::sanitize`] so the shifted background is
/// lowered to the terminal's colour depth with the rest of the frame.
fn draw_hover(f: &mut Frame, app: &App) {
    if let Some(rect) = app.hovered_rect() {
        paint_hover(f.buffer_mut(), rect, &app.theme, app.color_depth);
    }
    if let Some(rect) = app.list_cursor_rect() {
        paint_hover(f.buffer_mut(), rect, &app.theme, app.color_depth);
    }
}

/// Paint the hover highlight onto every cell in `rect`: each cell's background
/// moves one small step away from its resting colour (darker on a light
/// surface, lighter on a dark one) while its symbol and other modifiers stay
/// untouched. A readable foreground stays readable where its colours can be
/// measured (truecolour and 256 colours) — [`hover_colors`] raises it back to
/// the AA line only if the shift would cost that — and the ASCII glyph pass
/// leaves the highlight alone.
///
/// Resolved once per distinct `(fg, bg)` pair the rect holds: a hovered block
/// is mostly one styled run over hundreds of cells, and each resolution costs
/// a contrast measurement and a palette mapping at quantized depths.
pub(crate) fn paint_hover(buf: &mut Buffer, rect: HitRect, theme: &Theme, depth: ColorDepth) {
    let mut cache: HashMap<(Color, Color), (Color, Color)> = HashMap::new();
    for row in rect.y..rect.y.saturating_add(rect.h) {
        for col in rect.x..rect.x.saturating_add(rect.w) {
            let Some(cell) = buf.cell_mut(Position::new(col, row)) else {
                continue;
            };
            let (fg, bg) = *cache
                .entry((cell.fg, cell.bg))
                .or_insert_with(|| hover_colors(cell.fg, cell.bg, theme.background, depth));
            cell.set_style(Style::default().fg(fg).bg(bg));
        }
    }
}

/// Highlight the cells under the mouse selection and, once the drag has ended,
/// hand their text to the clipboard.
///
/// The selection lives in screen coordinates and is resolved against the frame
/// that has just been painted — what the reader sees selected is exactly what is
/// copied, whatever produced those cells (a wrapped reply, a diff, a tool
/// block). Selecting flows through the ends of the rows it crosses, like a
/// terminal's own selection, rather than cutting a rectangular block.
fn draw_selection(f: &mut Frame, app: &mut App) {
    let Some(sel) = app.selection else {
        // The selection went away before its frame (a key, a scroll): there is
        // nothing to read the text out of, so the copy goes with it rather than
        // firing against whatever is selected next.
        app.pending_copy = false;
        return;
    };
    let Some(span) = app.selection_span() else {
        app.pending_copy = false;
        return;
    };
    let text = paint_selection(f.buffer_mut(), app.area_rect(sel.area()), span);
    // The copy waits for this frame because only a painted frame has the text.
    if std::mem::take(&mut app.pending_copy) {
        app.copy_selection(&text);
    }
}

/// Reverse-video the cells the selection covers and return their text, one row
/// per line with trailing blanks trimmed. Split out from [`draw_selection`] so
/// the geometry can be tested against a rendered buffer.
pub(crate) fn paint_selection(buf: &mut Buffer, rect: HitRect, span: SelectionSpan) -> String {
    let ((from_col, from_row), (to_col, to_row)) = span;
    let last_col = (rect.x + rect.w).saturating_sub(1);
    let mut text = String::new();
    for row in from_row..=to_row {
        let first = if row == from_row { from_col } else { rect.x };
        let last = if row == to_row { to_col } else { last_col };
        let mut line = String::new();
        for col in first..=last {
            let Some(cell) = buf.cell_mut(Position::new(col, row)) else {
                continue;
            };
            cell.set_style(Style::default().add_modifier(Modifier::REVERSED));
            line.push_str(cell.symbol());
        }
        text.push_str(line.trim_end());
        if row != to_row {
            text.push('\n');
        }
    }
    text
}

/// Saturate a `usize` row/column count down to `u16`, for the handful of
/// places a `usize` accumulator (kept wide to avoid overflow on a long
/// transcript) finally has to cross into ratatui's `u16`-only APIs
/// (`Paragraph::scroll`, `Rect` fields). A raw `as u16` truncates instead of
/// saturating, wrapping a >65535-row transcript's offset back down near 0.
fn clamp_u16(n: usize) -> u16 {
    n.min(u16::MAX as usize) as u16
}

/// The selectable content band of a pane: two columns in from its left edge
/// (the block padding — and a user row's `┃`) and one short of its right edge
/// (the scrollbar column, or the pane's own right padding). Like the scrollbar,
/// what is outside the band is not text and is not selectable: a press there
/// starts no selection, and a drag's head clamps to the band. Copies therefore
/// never begin with the `┃` or the padding, and never harvest the scrollbar's
/// `│`; whatever right padding the band still includes is trimmed by
/// `paint_selection`.
fn content_rect(area: Rect) -> crate::app::HitRect {
    crate::app::HitRect::from(Rect {
        x: area.x + BLOCK_PAD_X as u16,
        width: area.width.saturating_sub(BLOCK_PAD_X as u16 + 1),
        ..area
    })
}

fn draw_transcript(f: &mut Frame, app: &mut App, area: Rect) -> bool {
    // Reserve the rightmost column for the scrollbar. Left padding is applied
    // per-block via pad_line's leading bg-coloured space.
    let text_area = Rect {
        width: area.width.saturating_sub(1),
        ..area
    };

    // Publish the height so key handlers can compute half-page offsets, and the
    // TEXT rect — not `area` — so a mouse drag can only select cells that hold
    // text. Both edges are chrome-free: the right edge stops before the
    // scrollbar column (see `text_area` above), and the left edge starts at the
    // first CONTENT column, past the block's `┃` border and its padding.
    //
    // The two used to be worked out separately and drifted by exactly the
    // scrollbar column: a selection harvested one column further right than
    // anything was ever drawn, so every copied line ended in the scrollbar's
    // `│`; and a selection starting at the block's left edge copied the user
    // row's `┃` into every line it crossed. A box-drawing character is not
    // whitespace, so the trailing-blank trim stopped at it and kept every space
    // behind it — and there is no leading trim at all, so the border came
    // through verbatim.
    app.transcript_height = area.height;
    app.transcript_rect = content_rect(area);

    // A block is laid out against `app` (the header reads live session state), so
    // the frame *reads* everything it needs here and hands the writes back below —
    // the chunks borrow the app until they are painted.
    let pending_goto = app.pending_goto.take();
    let pending_entry = app.pending_scroll_entry.take();
    let pending_row = app.pending_scroll_row.take();
    let skip_growth_pin = std::mem::take(&mut app.skip_scroll_growth_pin);
    let frame = draw_chunks(
        f,
        app,
        area,
        text_area,
        pending_goto,
        pending_entry,
        pending_row,
        skip_growth_pin,
    );

    // scroll_offset is rows scrolled UP from the bottom; 0 == follow newest. Write
    // it back so "scrolled up" state (and the follow button) is accurate even after
    // the content shrinks.
    app.scroll_offset = frame.scroll_offset;
    app.max_scroll = frame.max_scroll;
    app.tool_hits = frame.tool_hits;
    app.row_hits = frame.row_hits;
    app.panel_hits = frame.panel_hits;
    app.panel_scroll = frame.panel_scroll;
    app.sticky_hit = frame.sticky_hit;
    app.user_marks = frame.user_marks;
    draw_scrollbar(f, app, area, frame.max_scroll, frame.scroll_offset);
    frame.logo_visible
}

/// Stable identity of a clickable or pinnable transcript chunk.
///
/// An activity section's summary block and its first rendered child share a
/// transcript index (the section head), so the index alone cannot tell them
/// apart. Keeping the two identities distinct stops a scrolled-off summary
/// resolving to a child's rect and a pinned child resolving to the summary.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) enum ChunkTarget {
    /// An activity section's summary block — or one of the blank separators
    /// between its member rows, which folds the list — keyed by the section
    /// head's transcript index.
    SectionSummary(usize),
    /// One member's row in a listed activity section, keyed by the member
    /// entry's transcript index. Clicking it opens or closes that member's body
    /// alone, and the keyboard cursor reuses it as the row's identity.
    ActivityMember(usize),
    /// The blank separator row between two member rows of a listed section,
    /// keyed by the section head's transcript index. Clicking it folds the list
    /// back to its summary; the trailing separator after the last member holds
    /// no target.
    ActivityListGap(usize),
    /// A rendered entry block, keyed by its transcript index.
    Entry(usize),
    /// A large `edit`/`replace` diff block middle-truncated to the transcript
    /// viewport, keyed by its transcript index and entry id. Clicking it opens
    /// the full-diff popup; a diff that fits the viewport publishes no target.
    Diff(usize, hrdr_transcript::EntryId),
}

impl ChunkTarget {
    /// Shift the target's transcript index by `offset` when older history is
    /// prepended ahead of it.
    pub(crate) fn shifted(self, offset: usize) -> Self {
        match self {
            Self::SectionSummary(index) => Self::SectionSummary(index.saturating_add(offset)),
            Self::ActivityMember(index) => Self::ActivityMember(index.saturating_add(offset)),
            Self::ActivityListGap(index) => Self::ActivityListGap(index.saturating_add(offset)),
            Self::Entry(index) => Self::Entry(index.saturating_add(offset)),
            Self::Diff(index, id) => Self::Diff(index.saturating_add(offset), id),
        }
    }
}

/// What laying the transcript out told the frame: where the reader ended up, how
/// far there is to scroll, and where a click would land on something.
struct TranscriptFrame {
    logo_visible: bool,
    scroll_offset: usize,
    max_scroll: usize,
    /// Visible tool blocks → the chunk target each one toggles.
    tool_hits: Vec<(HitRect, ChunkTarget)>,
    /// Visible live-panel rows → what clicking one does.
    row_hits: Vec<(HitRect, RowHit)>,
    /// Visible live panels → which panel each one is, for the wheel.
    panel_hits: Vec<(HitRect, PanelId)>,
    /// The per-panel scroll state this frame laid out, for the app to write
    /// back once the chunks are gone.
    panel_scroll: [PanelScroll; PanelId::COUNT],
    /// The sticky excerpt band's row → the message clicking it jumps to.
    sticky_hit: Option<(HitRect, usize)>,
    /// Where each user message sits in the framed transcript.
    user_marks: Vec<UserMark>,
}

/// Lay the transcript out, place the viewport in it, and paint the rows it lands
/// on.
#[allow(clippy::too_many_arguments)]
fn draw_chunks(
    f: &mut Frame,
    app: &mut App,
    area: Rect,
    text_area: Rect,
    pending_goto: Option<usize>,
    pending_entry: Option<ChunkTarget>,
    pending_row: Option<u16>,
    skip_growth_pin: bool,
) -> TranscriptFrame {
    let queued = app.panes.active_pane().pending.clone();
    let assembly = cached_assembly(app, text_area.width, !queued.is_empty());
    let (mut chunks, msg_at, panel_above) = materialize_transcript(&assembly, app, text_area.width);
    // The live blocks close the transcript, below the last block: they scroll
    // with it instead of holding rows of every frame for themselves.
    //
    // The working status row heads them, above the queued prompts: a queued
    // message always sits below what the turn is doing. The todo, sub-agent and
    // background panels stay below the queued prompts.
    let above = panel_above.map_or(Above::Nothing, Above::Block);
    let working = working_row_chunks(app, text_area.width, above);
    let above = if working.is_empty() {
        above
    } else {
        Above::WorkingRow
    };
    chunks.extend(working);
    chunks.extend(queued_chunks(app, text_area.width, &queued, above));
    // The panels sit off the queued prompts' trailing separator when there are
    // any, and off the working row (or the transcript) otherwise.
    let above = if queued.is_empty() {
        above
    } else {
        Above::Block(Color::Reset)
    };
    let (panel_chunks, panel_scroll) = live_panel_chunks(app, text_area.width, above);
    chunks.extend(panel_chunks);
    // The screen row each block starts at. A block's rows come out of
    // `render_block` already wrapped and padded to the render width, so a row is a
    // row: no measuring, no re-wrapping, just a running total.
    //
    // Use usize throughout to avoid u16 overflow on long transcripts; only the
    // final Paragraph::scroll cast (u16) is clamped at the last moment.
    let mut cum = Vec::with_capacity(chunks.len() + 1);
    let mut acc: usize = 0;
    cum.push(0usize);
    for c in &chunks {
        acc = acc.saturating_add(c.rows.height());
        cum.push(acc);
    }
    // Resolve a pending /goto to a from-top row offset.
    let goto_top: Option<u16> = pending_goto.and_then(|num| {
        let at = (*msg_at.get(num.checked_sub(1)?)?).min(chunks.len());
        Some(clamp_u16(cum[at]))
    });
    // A tool block that was just expanded or collapsed changed height. While the
    // reader is scrolled up, hold the block's top on the SCREEN ROW it was on
    // when clicked (see `pending_scroll_row`): the offset is measured from the
    // bottom, so the block would otherwise slide by however many rows it gained
    // or lost. Following the newest output is left alone — the bottom is already
    // pinned.
    let entry_pin: Option<u16> = pending_entry.zip(pending_row).and_then(|(target, row)| {
        let at = chunks.iter().position(|c| c.hit_target == Some(target))?;
        // The from-top row that puts the chunk's top at screen row `row`.
        (app.scroll_offset > 0).then(|| clamp_u16(cum[at]).saturating_sub(row))
    });
    let goto_top = goto_top.or(entry_pin);
    // Total rows at this width.
    // Clamped (not truncated) to u16::MAX: ratatui's `Paragraph::scroll` only
    // takes a u16, and a long enough transcript would otherwise wrap the raw
    // `as u16` cast past 65535 back down near 0, snapping the view to the top.
    let total = clamp_u16(*cum.last().unwrap_or(&0));
    let max_scroll = total.saturating_sub(area.height);
    // Pin the view to the same content while scrolled up. `scroll_offset` is
    // measured from the bottom, so as streaming appends rows `max_scroll` grows
    // and the rendered `scroll = max_scroll - offset` would drift downward. Bump
    // the offset by however much `max_scroll` grew since the last draw (held in
    // `app.max_scroll`) so the from-top position stays put. `offset == 0`
    // (following the newest output) is left untouched — it stays pinned to the
    // bottom by design.
    let mut scroll_offset = app.scroll_offset;
    if scroll_offset > 0 && !skip_growth_pin {
        let grown = max_scroll.saturating_sub(clamp_u16(app.max_scroll));
        scroll_offset = scroll_offset.saturating_add(grown as usize);
    }
    // A /goto puts the target message at the top of the viewport; a toggled
    // chunk keeps its top at the screen row it was clicked on.
    if let Some(from_top) = goto_top {
        scroll_offset = max_scroll.saturating_sub(from_top) as usize;
    }
    let offset = clamp_u16(scroll_offset).min(max_scroll);
    let scroll = max_scroll.saturating_sub(offset);

    let scroll_us = scroll as usize;
    let view_end = scroll_us.saturating_add(area.height as usize);

    // Follow the header's real wrapping, not just its block bounds: padding,
    // details-only rows and clipped whitespace do not animate. The logo is the
    // glyph prefix of each header body line, before the details column. The
    // header's first body row sits below its top pad row in the comfy style and
    // at the block's own first row in the compact one.
    let mut logo_visible = false;
    'logo: for (i, _) in chunks.iter().enumerate().filter(|(_, c)| c.logo) {
        if cum[i] >= view_end || cum[i + 1] <= scroll_us {
            continue;
        }
        let mut row = cum[i] + usize::from(layout_pad(app.layout).top);
        for (line, art) in header_lines(app, app.header_anchor, text_area.width)
            .into_iter()
            .zip(app.logo.lines())
        {
            let mut remaining = art.chars().count();
            for spans in wrap_spans(line.spans, inner_width(text_area.width as usize) as usize) {
                let mut col = BLOCK_PAD_X;
                for ch in spans.iter().flat_map(|span| span.content.chars()) {
                    let width = ch.width().unwrap_or(0);
                    if remaining > 0 {
                        if (scroll_us..view_end).contains(&row)
                            && col + width <= text_area.width as usize
                            && width > 0
                            && !ch.is_whitespace()
                        {
                            logo_visible = true;
                            break 'logo;
                        }
                        remaining -= 1;
                    }
                    col += width;
                }
                row += 1;
            }
        }
    }

    // Map each tool block's row span to the visible screen rows (clipped to the
    // viewport) so a left click can toggle that tool's expansion. Arithmetic is in
    // usize (cum values) to avoid overflow; only the final HitRect fields are cast
    // back to u16.
    let mut tool_hits = Vec::new();
    let mut row_hits = Vec::new();
    let mut panel_hits = Vec::new();
    for (i, c) in chunks.iter().enumerate() {
        // A live panel's rows: each one is a single screen row, below the
        // block's top pad row in the comfy style (the compact style has none).
        let base = cum[i] + usize::from(layout_pad(app.layout).top);
        for (row, hit) in &c.row_hits {
            let at = base + row;
            if (scroll_us..view_end).contains(&at) {
                row_hits.push((
                    HitRect {
                        x: text_area.x,
                        y: text_area.y + (at - scroll_us) as u16,
                        w: text_area.width,
                        h: 1,
                    },
                    hit.clone(),
                ));
            }
        }
        // A live panel's whole block — pads and all — is what the wheel over it
        // scrolls, so its rect is the chunk's own visible span.
        if let Some(id) = c.panel {
            let vis_start = cum[i].max(scroll_us);
            let vis_end = cum[i + 1].min(view_end);
            if vis_end > vis_start {
                panel_hits.push((
                    HitRect {
                        x: text_area.x,
                        y: text_area.y + (vis_start - scroll_us) as u16,
                        w: text_area.width,
                        h: (vis_end - vis_start) as u16,
                    },
                    id,
                ));
            }
        }
        let Some(target) = c.hit_target else {
            continue;
        };
        let vis_start = cum[i].max(scroll_us);
        let vis_end = cum[i + 1].min(view_end);
        if vis_end > vis_start {
            tool_hits.push((
                HitRect {
                    x: text_area.x,
                    y: text_area.y + (vis_start - scroll_us) as u16,
                    w: text_area.width,
                    h: (vis_end - vis_start) as u16,
                },
                target,
            ));
        }
    }

    // Paint only what the viewport can show.
    //
    // `Paragraph` lays out from its first row every frame and throws away
    // everything above `scroll`, so handing it the whole transcript makes every
    // frame cost the *whole session* — at a thousand entries that was ~24ms of a
    // ~26ms frame, and it grows without bound. Each block is self-contained, so the
    // same pixels come out of the blocks the viewport overlaps, with the scroll
    // rebased to the first of them.
    //
    // `cum` is nondecreasing, so binary-search it: `first` is the block that owns
    // row `scroll`, `last` the one past the final visible row.
    let first = cum.partition_point(|&c| c <= scroll_us).saturating_sub(1);
    let last = cum.partition_point(|&c| c < view_end).min(chunks.len());
    // …and only the ROWS it can show, not every row of the blocks it overlaps. A
    // block is not a screenful: one `read` of a large file or one big diff is a
    // single block tens of thousands of rows tall, and copying all of them so
    // `Paragraph` could scroll past them cost ~2µs per row on EVERY frame — a
    // 20,000-row result was ~39ms a frame with 25 of its rows on screen, which is
    // felt as lag on every keystroke while it is in view.
    //
    // The window is exact rather than approximate: `render_block` emits rows
    // already wrapped and padded to the render width, which is what lets the
    // heights above be a plain row count, and lets this skip and take by row.
    // Rows of the first visible block that sit above the viewport.
    let skip = scroll_us.saturating_sub(cum[first.min(chunks.len())]);
    let mut visible = viewport_rows(
        chunks.get(first..last.max(first)).unwrap_or_default(),
        skip,
        area.height as usize,
    );

    // Highlight the active /find query. Only the rows about to be painted need it,
    // and it only restyles them — the blocks in the cache stay as they were.
    if let Some(needle) = app
        .find
        .query
        .as_deref()
        .map(str::to_ascii_lowercase)
        .filter(|q| !q.is_empty())
    {
        let hl = Style::default()
            .fg(Color::Black)
            .bg(app.theme.warn)
            .add_modifier(Modifier::BOLD);
        for line in visible.iter_mut() {
            *line = highlight_line(std::mem::take(line), &needle, hl);
        }
    }

    // No `scroll` here: the rows handed over ARE the viewport's, starting at its
    // first one.
    let para = Paragraph::new(visible).wrap(Wrap { trim: false });
    f.render_widget(para, text_area);

    // The user messages of the framed transcript, and the sticky excerpt: the
    // last one scrolled wholly above the viewport, painted over the transcript's
    // first row rather than given a row of its own — the viewport height, and
    // every row and hit rect placed against it, stays put. It is hidden while
    // following the newest output (the prompt being answered is the newest one)
    // and whenever no user message has ended above the viewport's first row.
    let marks = sticky::user_marks(&assembly.user_msgs, &msg_at, &cum);
    let sticky_mark = if offset > 0 && text_area.height > 0 && text_area.width > 0 {
        sticky::excerpt_target(&marks, scroll_us)
    } else {
        None
    };
    let sticky_hit = sticky_mark.and_then(|mark| {
        let transcript = app.panes.active_transcript();
        let DisplayEntry::User(text) = transcript.get(mark.entry)?.display() else {
            return None;
        };
        let band = Rect {
            height: 1,
            ..text_area
        };
        f.render_widget(
            Paragraph::new(sticky::band_line(&text, band.width as usize, &app.theme)),
            band,
        );
        Some((HitRect::from(band), mark.number))
    });

    TranscriptFrame {
        logo_visible,
        scroll_offset: offset as usize,
        max_scroll: max_scroll as usize,
        tool_hits,
        row_hits,
        panel_hits,
        panel_scroll,
        sticky_hit,
        user_marks: marks,
    }
}

/// One viewport of rows out of `chunks`: at most `take`, starting `skip` rows
/// into the first one.
///
/// The bound is the point. A chunk is a whole block, and a block can be far
/// taller than the screen — one `read` of a large file, one big diff — so
/// copying every row of the blocks the viewport overlaps made a frame cost the
/// size of the CONTENT rather than the size of the screen, on every frame the
/// block stayed in view.
fn viewport_rows(chunks: &[Chunk<'_>], skip: usize, take: usize) -> Vec<Line<'static>> {
    let mut out: Vec<Line<'static>> = Vec::with_capacity(take);
    let mut skip = skip;
    for c in chunks {
        if out.len() == take {
            break;
        }
        let rows = c.rows.rows();
        let from = skip.min(rows.len());
        skip -= from;
        let room = take - out.len();
        out.extend(rows[from..].iter().take(room).cloned());
    }
    out
}

/// The scrollbar: total session length, and where the reader is within it.
fn draw_scrollbar(f: &mut Frame, app: &mut App, area: Rect, max_scroll: usize, offset: usize) {
    // ratatui maps `position` over `0..=content_length-1`, so content_length is the
    // number of scroll positions (max_scroll + 1) — not the raw row total, or the
    // thumb never reaches the bottom when following.
    let scroll = max_scroll.saturating_sub(offset);
    let mut sb_state = ScrollbarState::new(max_scroll + 1)
        .viewport_content_length(area.height as usize)
        .position(scroll);
    let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
        .begin_symbol(Some("↑"))
        .end_symbol(Some("↓"))
        .track_symbol(Some("│"))
        .thumb_symbol("█")
        .style(Style::default().fg(app.theme.faint));
    // Scrollbar lives in the rightmost 1-column strip so it never overlaps the
    // transcript content (important for markdown tables whose right-border
    // characters — ┐, ┤, ┘, │ — would otherwise get clobbered by the track).
    let sb_area = Rect {
        x: area.x + area.width.saturating_sub(1),
        width: 1,
        ..area
    };
    // Publish the strip the click handler hit-tests against, only when it is a
    // real column on screen.
    app.scrollbar_rect = if area.width > 0 && area.height > 0 {
        HitRect::from(sb_area)
    } else {
        HitRect {
            x: area.x,
            y: area.y,
            w: 0,
            h: 0,
        }
    };
    f.render_stateful_widget(scrollbar, sb_area, &mut sb_state);
}

/// The transcript scroll position (rows from the top of the session: `0` is
/// the top, `max_scroll` the bottom) that a pointer on screen row `row` picks
/// on the scrollbar laid out in `rect`. The first and last rows are the `↑`/`↓`
/// arrow heads and jump to the ends; the track rows between them map linearly
/// across `0..=max_scroll`.
pub(crate) fn scrollbar_scroll_for_row(rect: HitRect, row: u16, max_scroll: usize) -> usize {
    if max_scroll == 0 || rect.h == 0 {
        return 0;
    }
    let last_row = rect.y.saturating_add(rect.h).saturating_sub(1);
    let offset = row.clamp(rect.y, last_row) - rect.y;
    if offset == 0 {
        return 0;
    }
    if offset >= rect.h - 1 {
        return max_scroll;
    }
    // The track sits between the two arrow rows (ratatui reserves one row per
    // arrow head), so its last row is `h - 3` from the top.
    let track_length = usize::from(rect.h - 2);
    if track_length <= 1 {
        return 0;
    }
    let track_row = u64::from(offset - 1);
    let last_track = (track_length - 1) as u64;
    let scroll = (track_row * max_scroll as u64 + last_track / 2) / last_track;
    (scroll as usize).min(max_scroll)
}

/// The 4-of-8-dot braille spinner: a four-dot window sliding one dot at a time
/// around the ring of all eight dots — light (half lit), not the heavy
/// 7-of-8 disk of the earlier frames.
pub(crate) const SPINNER: [&str; 8] = ["⠹", "⢸", "⣰", "⣤", "⣆", "⡇", "⠏", "⠛"];
const SPINNER_PADDED: [&str; 8] = ["⠹ ", "⢸ ", "⣰ ", "⣤ ", "⣆ ", "⡇ ", "⠏ ", "⠛ "];
/// Spinner frame period in milliseconds. The redraw ticker in [`tui`] uses the
/// same value so the animation and the draw loop stay in sync.
pub(crate) const SPINNER_FRAME_MS: u64 = 120;

/// The spinner frame for `elapsed`: one step per [`SPINNER_FRAME_MS`], wrapping
/// around [`SPINNER`]'s length.
pub(crate) fn spinner_frame(elapsed: std::time::Duration) -> &'static str {
    SPINNER[animation_tick(elapsed) % SPINNER.len()]
}

/// The animation's tick for `elapsed`: a counter stepping once per
/// [`SPINNER_FRAME_MS`], unwrapped. The braille spinner takes it modulo
/// [`SPINNER`]'s length, and the loader row's colour pulse sweeps on it so the
/// band and the spinner move on one clock.
pub(crate) fn animation_tick(elapsed: std::time::Duration) -> usize {
    (elapsed.as_millis() / SPINNER_FRAME_MS as u128) as usize
}

/// Paint a pane wearing the chrome of the user's own surfaces: the prompt's
/// background, a transcript block's padding (two columns either side, one blank
/// row above and below), and a `bar`-colored rule down the left edge. Returns
/// the inner rect for the caller's content.
///
/// The chrome is built from the same primitive every transcript block uses
/// ([`pad_line`] with the shared [`BORDER_BAR`] and [`BLOCK_PAD_X`]), so the
/// input pane cannot drift from the blocks above it. The input pane is the one
/// surface wearing this chrome (the todo/task panels render through
/// [`render_block`] directly); the bar's color is what tells the surfaces
/// apart.
fn draw_pane(f: &mut Frame, theme: &Theme, area: Rect, bar: Color) -> Rect {
    let bg = theme.user_bg;
    let inner = Rect {
        x: area.x + BLOCK_PAD_X as u16,
        y: area.y + 1,
        width: area.width.saturating_sub(2 * BLOCK_PAD_X as u16),
        height: area.height.saturating_sub(2),
    };
    let rows: Vec<Line> = (0..area.height)
        .map(|_| pad_line(Vec::new(), area.width as usize, bg, Some(bar)))
        .collect();
    f.render_widget(Paragraph::new(rows), area);
    inner
}

fn draw_input(f: &mut Frame, app: &mut App, area: Rect) {
    // Publish the pane rect so a mouse press here starts a select-to-copy drag
    // instead of doing nothing — inset to the content band like the transcript,
    // so a copy never begins with the prompt's `┃` or the padding.
    app.input_rect = content_rect(area);
    let inner = draw_pane(f, &app.theme, area, app.theme.prompt_border);
    app.editor.render(f, inner);

    // The pane's top padding row doubles as a status line: while drafts are
    // stashed (Ctrl+S, Ctrl+C) or history is being browsed (Up/Down), it says
    // so here instead of staying blank, and the session name sits on the right
    // of the same row. Nothing to report — the row carries only the name.
    let mut bits: Vec<String> = Vec::new();
    if let Some(plan_use) = app.pane_chatgpt_plan() {
        bits.push(chatgpt_plan_bit(plan_use, inner.width));
    }
    // What the message is carrying beside its text — the only place a pasted
    // image is visible before it is sent, since it has no path in the box.
    match app.pending_attachments.as_slice() {
        [] => {}
        [one] => bits.push(format!("attached {}", hrdr_app::attachment_summary(one))),
        many => bits.push(format!("{} files attached", many.len())),
    }
    let stashed = app.stash.len();
    if stashed > 0 {
        bits.push(format!(
            "{stashed} draft{} stashed",
            if stashed == 1 { "" } else { "s" }
        ));
    }
    if let Some((selected, total)) = app.history.browsing() {
        bits.push(format!("history {selected}/{total}"));
    }
    // The row's content band is the editor's own: the same horizontal padding
    // either side, so the name mirrors the bits on the left.
    draw_input_pad_row(
        f,
        app,
        Rect {
            x: inner.x,
            y: area.y,
            width: inner.width,
            height: 1,
        },
        &bits,
    );

    // The banners all share the one row above the pane; a pending confirmation
    // takes it when more than one would apply. Only the scroll buttons are
    // clickable.
    let bold = |fg, bg| Style::default().fg(fg).bg(bg).add_modifier(Modifier::BOLD);
    let (end, home) = match confirmation_label(app) {
        // `●` (U+25CF) is neutral-width and lives in the same geometric-shapes
        // block as the bars and blocks the TUI already draws, so it can't be
        // emoji-substituted or rendered double-wide the way `⚠` was.
        Some(label) => {
            let pill = (
                format!(" ● {label} ● "),
                bold(app.theme.error_banner_fg, app.theme.error),
            );
            banner_row(f, area, &[pill]);
            (None, None)
        }
        // Two buttons, same color, side by side: END jumps back to the newest
        // output (down), HOME to the top of the session (up) — each arrow points
        // where its button goes.
        None if app.scroll_offset > 0 => {
            let style = bold(Color::Black, app.theme.warn);
            let rects = banner_row(
                f,
                area,
                &[
                    (" ↓ Press END ↓ ".to_string(), style),
                    (" ↑ Press HOME ↑ ".to_string(), style),
                ],
            );
            match rects[..] {
                [end, home] => (Some(end.into()), Some(home.into())),
                _ => unreachable!("two pills in, two rects out"),
            }
        }
        None => {
            if let Some(label) = app.turn_retry_label() {
                let pill = (format!(" ● {label} ● "), bold(Color::Black, app.theme.warn));
                banner_row(f, area, &[pill]);
            }
            (None, None)
        }
    };
    app.end_button = end;
    app.home_button = home;
}

/// What the pad row says of a ChatGPT plan sign-in: that requests use the plan,
/// with the "Manage usage" link where `width` takes it whole.
fn chatgpt_plan_bit(plan_use: bool, width: u16) -> String {
    if !plan_use {
        return format!("{} · /login to enable", hrdr_app::CHATGPT_PLAN_USE_OFF);
    }
    let using = hrdr_app::CHATGPT_PLAN_IN_USE;
    let linked = format!("{using} · Manage usage: {}", hrdr_agent::CHATGPT_USAGE_URL);
    if UnicodeWidthStr::width(linked.as_str()) <= usize::from(width) {
        linked
    } else {
        format!("{using} · Manage usage: /usage")
    }
}

/// Draw the input pane's top padding row across `band`: the status `bits` from
/// the left and the session name right-aligned on the same row.
///
/// The bits keep the columns they ask for. The name takes what remains after one
/// blank column between them, so a narrow pane shortens the name with `…`
/// instead of the bits; a band the bits already fill leaves no room and the name
/// is not drawn. No bits leaves the name the whole band, and an unnamed session
/// draws nothing on the right.
fn draw_input_pad_row(f: &mut Frame, app: &App, band: Rect, bits: &[String]) {
    let style = Style::default().fg(app.theme.muted).bg(app.theme.user_bg);
    let left = bits.join(" · ");
    let bits_w = UnicodeWidthStr::width(left.as_str());
    if !left.is_empty() {
        f.render_widget(Paragraph::new(Line::from(Span::styled(left, style))), band);
    }
    let Some((rect, name)) = pad_row_name(band, bits_w, &app.state().name) else {
        return;
    };
    f.render_widget(Paragraph::new(Line::from(Span::styled(name, style))), rect);
}

/// The session name's rect inside the pad row's `band` and the text to draw
/// there, given the columns `bits_w` the left-hand status bits take.
///
/// `None` for an unnamed session, and when the bits plus their trailing blank
/// column leave the name no columns at all.
fn pad_row_name(band: Rect, bits_w: usize, name: &str) -> Option<(Rect, String)> {
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    let band_w = band.width as usize;
    let gap = usize::from(bits_w > 0);
    let budget = band_w
        .saturating_sub(bits_w.min(band_w))
        .saturating_sub(gap);
    if budget == 0 {
        return None;
    }
    let name = modals::truncate_columns(name, budget);
    let width = UnicodeWidthStr::width(name.as_str()) as u16;
    let rect = Rect {
        x: band.x + (band.width - width),
        y: band.y,
        width,
        height: 1,
    };
    Some((rect, name))
}

/// What a pending double-press confirmation should tell the user, if one is
/// armed. Quit wins when both are — it is the one that ends the session. The
/// interrupt offer is only shown while there is still something to interrupt: a
/// turn that ended on its own leaves the arm behind, but nothing to say about it.
fn confirmation_label(app: &App) -> Option<&'static str> {
    if app.quit_armed {
        Some("Press Ctrl+C again to quit")
    } else if app.cancel_armed && app.in_flight() {
        Some("Press Esc again to interrupt")
    } else if app.cancel_armed && app.waits_for_provider() {
        Some("Press Esc again to stop trying the failed turn")
    } else {
        None
    }
}

/// Rows above the input pane that a banner floats on: the blank spacer row the
/// layout keeps between the scrollback and the pane, so a banner sits right on
/// top of the input without covering either.
const BANNER_LIFT: u16 = 1;

/// Paint `pills` side by side on the banner row above `input` — centered as a
/// group, one blank column between them — and return each one's rect, in order,
/// for click hit-testing.
///
/// Every banner goes through here (the scroll buttons, the quit confirmation,
/// the interrupt confirmation), so they can't drift apart: same row, same
/// centering, same single-row height. They differ only in their text and colors.
fn banner_row(f: &mut Frame, input: Rect, pills: &[(String, Style)]) -> Vec<Rect> {
    /// Blank columns between two pills.
    const GAP: u16 = 1;

    let widths: Vec<u16> = pills.iter().map(|(t, _)| t.width() as u16).collect();
    let total: u16 = widths.iter().sum::<u16>() + GAP * widths.len().saturating_sub(1) as u16;
    let mut x = input.x + input.width.saturating_sub(total.min(input.width)) / 2;
    let y = input.y.saturating_sub(BANNER_LIFT);

    pills
        .iter()
        .zip(widths)
        .map(|((text, style), width)| {
            let rect = Rect {
                x,
                y,
                width: width.min(input.width),
                height: 1,
            };
            let line = Line::from(Span::styled(text.clone(), *style));
            f.render_widget(Paragraph::new(line), rect);
            x += width + GAP;
            rect
        })
        .collect()
}

/// Resolve a shared theme slot to this theme's concrete color.
fn slot_color(slot: hrdr_app::ThemeSlot, t: &Theme) -> Color {
    use hrdr_app::ThemeSlot;
    match slot {
        ThemeSlot::User => t.user,
        ThemeSlot::Assistant => t.assistant,
        ThemeSlot::Muted => t.muted,
        ThemeSlot::Faint => t.faint,
        ThemeSlot::Warn => t.warn,
        ThemeSlot::Success => t.success,
        ThemeSlot::Error => t.error,
        ThemeSlot::Accent => t.accent,
        ThemeSlot::Accent2 => t.accent2,
    }
}

/// Restyle every (ASCII case-insensitive) occurrence of `needle` within `line`
/// with `hl`, preserving each span's original style elsewhere. `needle` must be
/// lowercase. Operates on byte indices (safe because `to_ascii_lowercase`
/// preserves length).
fn highlight_line(line: Line<'static>, needle: &str, hl: Style) -> Line<'static> {
    if needle.is_empty() {
        return line;
    }
    let mut spans: Vec<Span<'static>> = Vec::new();
    for span in line.spans {
        let content = span.content.into_owned();
        let lower = content.to_ascii_lowercase();
        let style = span.style;
        let mut start = 0;
        let mut search = 0;
        while let Some(rel) = lower[search..].find(needle) {
            let at = search + rel;
            if at > start {
                spans.push(Span::styled(content[start..at].to_string(), style));
            }
            let end = at + needle.len();
            spans.push(Span::styled(content[at..end].to_string(), hl));
            start = end;
            search = end;
        }
        if start < content.len() {
            spans.push(Span::styled(content[start..].to_string(), style));
        }
    }
    Line::from(spans)
}

/// Rows shared between the cache and the frames that paint them.
type Rows = Rc<Vec<Line<'static>>>;

thread_local! {
    // Incremental syntect state: a streaming block's content grows every token,
    // so only pay for the new lines. (The rendered rows are cached per entry by
    // BLOCK_CACHE below.)
    static INC_HL: RefCell<hrdr_app::HighlightCache> =
        RefCell::new(hrdr_app::HighlightCache::new(HighlightTheme::Dark));
}

/// Syntax-highlight `content` into unpadded lines on `bg` — the raw text, one
/// `Line` per source line, no gutter and no width fill. Callers that want a
/// solid code rectangle (fenced markdown blocks) pad it themselves; callers
/// rendering into an already-padded block (the `write` tool body) use it as-is.
fn highlight_lines(lang: &str, content: &str, bg: Color) -> Vec<Line<'static>> {
    // Incremental: a streaming block only highlights its new lines per frame
    // (the shared cache resumes syntect state from the last call).
    let mut lines = Vec::new();
    INC_HL.with(|c| {
        c.borrow_mut().highlight_each(lang, content, |ranges| {
            let spans: Vec<Span<'static>> = ranges
                .iter()
                .filter_map(|span| {
                    let piece = span.text.trim_end_matches(['\n', '\r']);
                    if piece.is_empty() {
                        return None;
                    }
                    // Tab-indented source is the common case here, and a raw
                    // `\t` renders as nothing — see `expand_tabs`.
                    let fg = Color::Rgb(span.fg.r, span.fg.g, span.fg.b);
                    Some(Span::styled(
                        expand_tabs(piece),
                        Style::default().fg(fg).bg(bg),
                    ))
                })
                .collect();
            lines.push(Line::from(spans));
        });
    });
    lines
}

// Every transcript entry is a *block*; its chrome lives in [`block`].

/// The input pane wears the same horizontal padding as a transcript block.
const INPUT_PAD_X: usize = BLOCK_PAD_X;

/// Truncate `spans` to at most `max_w` display columns, dropping whole characters
/// (never half a wide glyph) from the end. The status row is one line tall, so a
/// custom status line is cut to it rather than wrapped into rows nobody sees.
fn truncate_spans(spans: Vec<Span<'static>>, max_w: usize) -> Vec<Span<'static>> {
    let mut out: Vec<Span<'static>> = Vec::new();
    let mut used = 0usize;
    'spans: for span in spans {
        let mut content = String::new();
        for c in span.content.chars() {
            let w = UnicodeWidthChar::width(c).unwrap_or(0);
            if used + w > max_w {
                if !content.is_empty() {
                    out.push(Span::styled(content, span.style));
                }
                break 'spans;
            }
            content.push(c);
            used += w;
        }
        if !content.is_empty() {
            out.push(Span::styled(content, span.style));
        }
    }
    out
}

/// One painted transcript block, held by the frame that assembles the transcript.
///
/// Its rows come out of [`render_block`], which has already wrapped every body
/// line to the block's inner width and padded it out to the full render width —
/// so **each row is exactly one screen row**, and a chunk's height is just
/// `rows.len()`. That invariant is what lets a frame place the viewport by
/// counting rows instead of re-wrapping the session
/// (`every_block_row_is_exactly_one_screen_row` holds it in place).
struct Chunk<'a> {
    rows: ChunkRows<'a>,
    logo: bool,
    /// The click/pin identity when this chunk is a tool, thought or activity
    /// summary block.
    hit_target: Option<ChunkTarget>,
    /// What a click on one of this chunk's *body* rows does, by row index
    /// (0 = the first row inside the block's padding). Only the live panels use
    /// this — they ride in the transcript, so their click targets scroll like
    /// everything else.
    row_hits: Vec<(usize, RowHit)>,
    /// Which live panel this chunk draws, when it is one: the frame publishes
    /// the chunk's screen rect so the wheel over the panel scrolls its own list.
    panel: Option<PanelId>,
}

impl<'a> Chunk<'a> {
    /// A chunk with nothing clickable in it — every block but the live panels.
    fn plain(rows: ChunkRows<'a>, hit_target: Option<ChunkTarget>) -> Self {
        Self {
            rows,
            logo: false,
            hit_target,
            row_hits: Vec::new(),
            panel: None,
        }
    }
}

/// What clicking a live panel's row does.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) enum RowHit {
    /// Switch the view to this agent.
    Agent(hrdr_app::PaneId),
    /// Show the agent's goal in the notice popup (`/goal`).
    ShowGoal,
    /// Reveal (or fold back) the active TODO items past the panel's cap.
    ToggleAllTodos,
    /// Unfold (or fold) the finished TODO items.
    ToggleDoneTodos,
    /// Open background command `(id, owner)`'s live detail popup (`/background <id>`).
    Background(u64, Option<String>),
}

/// A chunk's rows — laid out already, or laid out only if they are looked at.
enum ChunkRows<'a> {
    /// Shared with the cache: an unchanged block is a refcount bump per frame.
    Ready(Rows),
    /// A cached block whose static rows are reused while a running tool's spinner
    /// changes. Painting clones only the already-laid-out rows to replace the
    /// marker; it never re-highlights or re-wraps the body.
    AnimatedChrome { rows: Rows, mark: &'static str },
    /// The session header, whose logo animates: it cannot be cached (the frame it
    /// would serve is the one before), and it paints a span per glyph, which is the
    /// single most expensive block in the transcript. In any session long enough to
    /// scroll it off the top, that is a hundred-odd microseconds a frame spent on
    /// rows nobody is looking at. Its *height* doesn't animate, so it is cached the
    /// first time the block is built and the rows come back only when the viewport
    /// reaches them.
    Lazy {
        height: usize,
        build: Box<dyn Fn() -> Rows + 'a>,
    },
}

impl ChunkRows<'_> {
    /// Screen rows this chunk occupies — never builds anything.
    fn height(&self) -> usize {
        match self {
            ChunkRows::Ready(rows) | ChunkRows::AnimatedChrome { rows, .. } => rows.len(),
            ChunkRows::Lazy { height, .. } => *height,
        }
    }

    /// The rows themselves, laying them out if that was deferred.
    fn rows(&self) -> Rows {
        match self {
            ChunkRows::Ready(rows) => Rc::clone(rows),
            ChunkRows::AnimatedChrome { rows, mark } => animated_tool_rows(rows, mark),
            ChunkRows::Lazy { build, .. } => build(),
        }
    }
}

/// Replace the cached running-tool marker without touching its already-highlighted
/// and wrapped static rows. The marker sits on the block's header row — the
/// first row below its top pad, or the row itself for a listed section's
/// member row, which wears no pads — so every row is searched and the first
/// spinner span is the mark.
fn animated_tool_rows(rows: &Rows, mark: &str) -> Rows {
    let mut rows = (**rows).clone();
    let Some(index) = SPINNER.iter().position(|&spinner| spinner == mark) else {
        return Rc::new(rows);
    };
    for row in rows.iter_mut() {
        if let Some((marker, space)) = row.spans.iter_mut().find_map(|span| {
            spinner_marker_has_space(span.content.as_ref()).map(|space| (span, space))
        }) {
            marker.content = if space {
                SPINNER_PADDED[index]
            } else {
                SPINNER[index]
            }
            .into();
            break;
        }
    }
    Rc::new(rows)
}

/// Whether `marker` is exactly a spinner glyph, with an optional space suffix.
fn spinner_marker_has_space(marker: &str) -> Option<bool> {
    match marker {
        "⠹" | "⢸" | "⣰" | "⣤" | "⣆" | "⡇" | "⠏" | "⠛" => Some(false),
        "⠹ " | "⢸ " | "⣰ " | "⣤ " | "⣆ " | "⡇ " | "⠏ " | "⠛ " => Some(true),
        _ => None,
    }
}

/// How wide a tab renders. Ratatui measures a `\t` as one cell and draws it as
/// nothing, so a tab-indented line collapses on itself — the fix is to expand
/// before the text ever becomes a `Span`.
const TAB_WIDTH: usize = 4;

/// Tabs expanded, and terminal control characters neutralized, for any raw
/// text on its way into a [`Span`].
///
/// Every path that turns bytes we did not write into block-body lines goes
/// through here: tool results, shell command bodies, code previews, plain text.
/// Miss one and that pane alone renders `\t`-indented output clumped against
/// the margin — which is exactly how this was found, in `read` and `!command`
/// output, after only [`text_lines`] had been fixed.
///
/// The same single point is where a hostile ESC lands and is defused: a file's
/// contents or a `!command`'s output can carry any byte, and a raw ESC written
/// to the terminal hides the cursor, clears the screen, or spoofs a prompt.
/// [`sanitize_for_terminal`](hrdr_editor::sanitize_for_terminal) replaces
/// every control char with a visible cell before the text becomes a `Span`.
pub(crate) fn expand_tabs(raw: &str) -> String {
    let sanitized = hrdr_editor::sanitize_for_terminal(raw);
    if !sanitized.contains('\t') {
        return sanitized;
    }
    sanitized.replace('\t', &" ".repeat(TAB_WIDTH))
}

/// Split plain text into styled block-body lines (no padding — [`render_block`]
/// adds that).
fn text_lines(text: &str, style: Style) -> Vec<Line<'static>> {
    text.split('\n')
        .map(|raw| Line::from(Span::styled(expand_tabs(raw), style)))
        .collect()
}

/// Render markdown into block-body lines: prose through hjkl-markdown, fenced
/// code blocks pulled out and syntax-highlighted. `bg` is the enclosing block's
/// background — code sits on it rather than a surface of its own, at the block's
/// own indentation and with no language tag.
fn markdown_lines(
    text: &str,
    md: &hjkl_markdown_tui::MdTheme,
    bg: Color,
    width: u16,
) -> Vec<Line<'static>> {
    // Prose and code pass through hjkl's renderers, not through
    // [`expand_tabs`] — so the ESC-neutralizing sanitizer has to run here,
    // on the raw markdown, before either path paints a cell. The model's own
    // reply is the surface a prompt injection would ride; a raw ESC in it
    // must not reach the terminal.
    let text = hrdr_editor::sanitize_for_terminal(text);
    // Inline code wears the block's normal text colour on a slightly lighter
    // version of the block's background. hjkl's default paints the span in
    // reverse video, which puts the block's background behind the glyph and a
    // colour of its own as the glyph — a highlighted block, not a code span.
    // The colour itself comes from the theme (`code_span` is the text colour);
    // only the background is lifted here.
    let md = md.clone().with_code_span_bg(lighten_block_bg(bg));
    let mut buf = Vec::new();
    let mut ev_buf: Vec<hjkl_markdown::Event> = Vec::new();
    for ev in hjkl_markdown::parse(&text) {
        if let hjkl_markdown::Event::CodeBlock { lang, content } = ev {
            if !ev_buf.is_empty() {
                buf.extend(hjkl_markdown_tui::to_lines(&ev_buf, &md, width.max(1)));
                ev_buf.clear();
            }
            buf.extend(highlight_lines(&lang, &content, bg));
        } else {
            ev_buf.push(ev);
        }
    }
    if !ev_buf.is_empty() {
        buf.extend(hjkl_markdown_tui::to_lines(&ev_buf, &md, width.max(1)));
    }
    buf
}

/// The [`BlockKind`] an entry's transcript block wears — the one mapping from
/// entry kinds to block kinds. The renderer's big match builds each kind's body
/// separately, but the kind is what decides the block's background, so "is this
/// entry tinted?" is asked through this + [`BlockKind::bg`] rather than a second
/// list that can drift (it did: it named only `User` and `Tool`, so a notice
/// following a tool group lost the plain blank above its tint).
fn entry_block_kind(kind: &EntryKind) -> BlockKind {
    match kind {
        EntryKind::Header => BlockKind::Header,
        EntryKind::User(_) => BlockKind::User,
        EntryKind::Assistant(_) => BlockKind::Assistant,
        EntryKind::Reasoning { .. } => BlockKind::Reasoning,
        EntryKind::Tool { .. } => BlockKind::Tool,
        EntryKind::System(_) | EntryKind::Notice(_) | EntryKind::Diff(_) => BlockKind::Command,
        EntryKind::PeerReceived { .. } => BlockKind::PeerReceived,
        EntryKind::PeerRelayed { .. } => BlockKind::PeerSent,
        EntryKind::Stats(_) => BlockKind::Stats,
    }
}

/// The folded summary of a hidden thought: `{mark} Thinking for 12s` while the
/// block streams, `{mark} Thought for 1m 32s` once it settles, and a settled
/// `{mark} Thought` when its duration is unknown — the same spinner/check marks
/// a tool group's summary uses, so a hidden thought reads like a quiet tool
/// call. One line, rebuilt every frame (the mark animates while streaming) with
/// a stable row structure, so an update never moves anything else on screen.
fn thinking_summary_lines(
    entry: &Entry,
    took_ms: Option<u64>,
    streaming: bool,
    now: jiff::Timestamp,
    frame: &'static str,
    theme: &Theme,
    inner: u16,
) -> Vec<Line<'static>> {
    let (mark, color, text) = match (took_ms, streaming) {
        (Some(ms), _) => (
            "✓",
            theme.success,
            format!("Thought for {}", human_duration(ms)),
        ),
        (None, true) => (
            frame,
            theme.warn,
            format!(
                "Thinking for {}",
                human_duration(now.duration_since(entry.time).as_millis().max(0) as u64)
            ),
        ),
        (None, false) => ("✓", theme.success, "Thought".to_string()),
    };
    wrap_spans(
        vec![
            Span::styled(format!("{mark} "), Style::default().fg(color)),
            Span::styled(text, Style::default().fg(theme.muted)),
        ],
        usize::from(inner),
    )
    .into_iter()
    .map(Line::from)
    .collect()
}
