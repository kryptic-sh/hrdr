//! Rendering: transcript + TODO panel + vim input pane + status line.

use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, Clear, Padding, Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState, Wrap,
};
use std::cell::RefCell;
use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::rc::Rc;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::app::statusline;
use crate::app::{App, Entry, EntryKind, HitRect, SelectionSpan, StatusBarMode};
use crate::theme::Theme;
use hrdr_agent::EntryId;
use hrdr_app::relative_time;

/// Display rows a running tool's live tail occupies once its output fills them,
/// after wrapping at the block's width (the `⋮ (live · …)` marker row aside).
const TOOL_RESULT_PREVIEW_MAX_ROWS: usize = 8;
/// Max rows (one per agent) the sub-agent panel lists; beyond this the panel
/// scrolls its rows off the top (newest at the bottom).
const SUBAGENT_PANEL_MAX_ROWS: u16 = 18;

/// Rows clipped from the top so the newest agent sits at the bottom of a panel
/// `height` rows tall. Pure, so the scroll math is testable without rendering.
fn subagent_scroll(items: usize, height: u16) -> u16 {
    (items as u16).saturating_sub(height)
}

/// TODO-panel sort order by status: the one in progress on top, the not-yet-
/// started (pending) ones next, then completed ones, and the cancelled ones
/// last. An unknown status is treated as pending.
fn todo_sort_key(status: &str) -> u8 {
    match status {
        "in_progress" => 0,
        "completed" => 2,
        "cancelled" => 3,
        _ => 1,
    }
}

/// Whether a task is over — completed or cancelled. The panel folds these away
/// behind one row (see [`todo_lines`]), and the status-line payload counts what
/// is left.
pub(crate) fn todo_is_finished(status: &str) -> bool {
    matches!(status, "completed" | "cancelled")
}

/// Agent-panel sort order: the main agent on top, the still-running (or idle)
/// sub-agents in the middle, the finished (Done) ones at the bottom.
fn agent_sort_key(row: &hrdr_app::PaneRow) -> u8 {
    if row.id.is_main() {
        0
    } else if row.status == hrdr_app::PaneStatus::Done {
        2
    } else {
        1
    }
}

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
    // The loader, the TODO list and the agent switcher are *not* sections here:
    // they close the transcript instead (see [`live_panel_chunks`]), so the rows
    // they would have reserved from every frame belong to the scrollback.
    let mut constraints = vec![Constraint::Min(3)];
    let section = |constraints: &mut Vec<Constraint>, height: u16| {
        (height > 0).then(|| {
            constraints.push(Constraint::Length(1));
            constraints.push(Constraint::Length(height));
            constraints.len() - 1
        })
    };
    let input_idx = section(&mut constraints, input_height).expect("the input pane always renders");
    // Status bar: hidden (0 rows), one row (truncate or any custom line), or
    // wrapped (≤4 rows). It renders as a block, so it carries the same padding
    // as the transcript's — two columns either side, and a blank row above and
    // below. That top row is what separates it from the tinted input pane above.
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
    let sb_height = if sb_rows > 0 { sb_rows + 2 } else { 0 };
    let statusbar_idx = (sb_height > 0).then(|| {
        constraints.push(Constraint::Length(sb_height));
        constraints.len() - 1
    });
    // With no status bar there's nothing to separate the tinted input pane from
    // the bottom of the screen, so supply the blank row directly.
    if sb_height == 0 {
        constraints.push(Constraint::Length(1));
    }

    let chunks = Layout::vertical(constraints).split(area);

    app.logo_visible = draw_transcript(f, app, chunks[0]);
    draw_input(f, app, chunks[input_idx]);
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
            draw_completion(f, app, chunks[input_idx], &comp);
        }
        None
    };

    // Last, over everything: the hover modifier on the clickable target under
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
/// currently rests on, if any. Runs after every widget has published its hit
/// rects for this frame and before [`crate::glyphs::sanitize`] so the modifier
/// survives ASCII and monochrome fallbacks.
fn draw_hover(f: &mut Frame, app: &App) {
    let Some(rect) = app.hovered_rect() else {
        return;
    };
    paint_hover(f.buffer_mut(), rect);
}

/// Apply the hover modifier (`UNDERLINED`) to every cell in `rect`, preserving
/// each cell's existing theme colours and other modifiers so contrast and
/// monochrome/ASCII fallbacks stay intact.
pub(crate) fn paint_hover(buf: &mut Buffer, rect: HitRect) {
    let style = Style::default().add_modifier(Modifier::UNDERLINED);
    for row in rect.y..rect.y.saturating_add(rect.h) {
        for col in rect.x..rect.x.saturating_add(rect.w) {
            let Some(cell) = buf.cell_mut(Position::new(col, row)) else {
                continue;
            };
            cell.set_style(style);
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

/// One row of a two-column picker: a left label and a right-aligned detail.
struct PickRow {
    left: String,
    right: String,
}

/// The shared full-page modal frame: the whole `area` (the transcript region)
/// cleared and filled with the popup surface, wearing the block chrome — a ┃
/// left bar, one padded column either side and a blank row above and below. The
/// top row carries `title` at the left and, when `closable`, a `[X]` hard right
/// that closes the modal on click. Returns the content rect under the title row
/// and the `[X]` hit rect, or `None` when the page is too small to lay out.
fn modal_frame(
    f: &mut Frame,
    theme: &Theme,
    area: Rect,
    title: &str,
    closable: bool,
) -> Option<(Rect, HitRect)> {
    f.render_widget(Clear, area);
    let block = Block::default()
        .style(Style::default().bg(theme.user_bg))
        .padding(Padding::new(BLOCK_PAD_X as u16, BLOCK_PAD_X as u16, 1, 1));
    let inner = block.inner(area);
    f.render_widget(block, area);
    // The page wears the same ┃ left edge as every other surface — drawn on
    // the background box, inside it, in the status bar's cwd color.
    f.render_widget(
        Paragraph::new(popup_bar(theme, area.height)),
        Rect { width: 1, ..area },
    );
    if inner.height < 2 || inner.width < 6 {
        return None;
    }
    // The title row: heading left, close button at the row's right end. The
    // button's cells are exactly the hit rect published to the mouse handler,
    // so a click lands on what it looks like it lands on.
    let close_w = CLOSE_MARK.len() as u16;
    let close = HitRect {
        x: inner.x + inner.width - close_w,
        y: inner.y,
        w: close_w,
        h: 1,
    };
    let title = truncate_columns(title, inner.width.saturating_sub(close_w + 1) as usize);
    let gap = inner.width.saturating_sub(close_w) as usize - UnicodeWidthStr::width(title.as_str());
    let mut spans = vec![
        Span::styled(
            title,
            Style::default()
                .fg(theme.user)
                .bg(theme.user_bg)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(" ".repeat(gap), Style::default().bg(theme.user_bg)),
    ];
    if closable {
        spans.push(Span::styled(
            CLOSE_MARK,
            Style::default().fg(theme.dim).bg(theme.user_bg),
        ));
    }
    let title_row = Rect { height: 1, ..inner };
    f.render_widget(Paragraph::new(Line::from(spans)), title_row);
    let content = Rect {
        y: inner.y + 1,
        height: inner.height - 1,
        ..inner
    };
    Some((content, close))
}

/// The `[X]` a modal page carries in the top-right of its title row.
const CLOSE_MARK: &str = "[X]";

/// The ┃ left edge a popup wears inside its background box: one bar per row,
/// in the status bar's cwd color (`theme.user`) on the popup's background —
/// the same chrome every other surface carries.
fn popup_bar(theme: &Theme, height: u16) -> Vec<Line<'static>> {
    (0..height)
        .map(|_| {
            Line::from(Span::styled(
                BORDER_BAR,
                Style::default().fg(theme.user).bg(theme.user_bg),
            ))
        })
        .collect()
}

/// Split a notice popup's text into the page title and the scrolling body.
///
/// A popup that opens with a heading line (`/help`'s "Commands", the goal's
/// status, a background command's label) shows that line in the title row and
/// scrolls the rest. A single-line popup (`/cost`, `/status`) has no heading —
/// it is one line of data — so it keeps the whole line in the body under a
/// generic title instead of having the data cut to the title row's width.
fn popup_title_and_body(text: &str) -> (&str, &str) {
    match text.split_once('\n') {
        Some((head, body)) => (head, body),
        None => ("output", text),
    }
}

#[cfg(test)]
mod popup_title_tests {
    use super::popup_title_and_body;

    /// A popup that opens with a heading line shows it in the title row and
    /// scrolls the rest; a single-line data popup (`/cost`) keeps its whole line
    /// in the body under a generic title, so the data is not cut to one row.
    #[test]
    fn a_heading_line_becomes_the_title_but_a_single_line_stays_in_the_body() {
        assert_eq!(
            popup_title_and_body("Commands\n/help — show this list"),
            ("Commands", "/help — show this list")
        );
        assert_eq!(
            popup_title_and_body("session tokens: ↑1 input · ↓2 output"),
            ("output", "session tokens: ↑1 input · ↓2 output")
        );
    }
}

/// Full-page modal for the `ask` tool: wraps the question, lists each model
/// option plus the fixed "Chat about this" row as clickable rows, and publishes
/// their [`HitRect`]s into `app.ask_hits` for click and hover handling.
///
/// Returns `None` when `modal_frame` cannot lay out the page (terminal too
/// small), leaving `app.ask_hits` empty while keeping the request answerable
/// via keys (Esc / arrows / Enter / digits).
fn draw_ask_modal(f: &mut Frame, app: &mut App, area: Rect) -> Option<HitRect> {
    let ask = app.ask.as_ref()?;
    let theme = &app.theme;
    let (inner, close) = modal_frame(f, theme, area, "question", true)?;
    let bg = theme.user_bg;
    let inner_w = inner.width as usize;
    let bottom = inner.y.saturating_add(inner.height);

    let q_para = Paragraph::new(Line::from(Span::styled(
        expand_tabs(&ask.question),
        Style::default()
            .fg(theme.assistant)
            .bg(bg)
            .add_modifier(Modifier::BOLD),
    )))
    .wrap(Wrap { trim: false });
    let q_height = (q_para.line_count(inner.width) as u16).min(inner.height);
    if q_height > 0 {
        f.render_widget(
            q_para,
            Rect {
                x: inner.x,
                y: inner.y,
                width: inner.width,
                height: q_height,
            },
        );
    }

    // One blank row between the wrapped question and the option list.
    let mut y = inner.y.saturating_add(q_height).saturating_add(1);
    let total_rows = ask.row_count();
    for i in 0..total_rows {
        if y >= bottom {
            break;
        }
        let is_selected = i == ask.selected;
        let label = ask
            .options
            .get(i)
            .map(String::as_str)
            .unwrap_or(crate::app::ask::CHAT_ABOUT_THIS);
        let caret = if is_selected { "▸ " } else { "  " };
        let number = if i < 9 {
            format!("{}. ", i + 1)
        } else {
            "   ".to_string()
        };
        let prefix = format!("{caret}{number}");
        let prefix_w = UnicodeWidthStr::width(prefix.as_str());
        let text_w = inner_w.saturating_sub(prefix_w);
        let text = truncate_columns(&expand_tabs(label), text_w);
        let used = prefix_w + UnicodeWidthStr::width(text.as_str());
        let pad = inner_w.saturating_sub(used);

        let line = if is_selected {
            Line::from(Span::styled(
                format!("{prefix}{text}{}", " ".repeat(pad)),
                Style::default()
                    .fg(Color::Black)
                    .bg(theme.user)
                    .add_modifier(Modifier::BOLD),
            ))
        } else {
            Line::from(vec![
                Span::styled(prefix, Style::default().fg(theme.dim).bg(bg)),
                Span::styled(
                    format!("{text}{}", " ".repeat(pad)),
                    Style::default().fg(theme.user).bg(bg),
                ),
            ])
        };

        let row_rect = Rect {
            x: inner.x,
            y,
            width: inner.width,
            height: 1,
        };
        f.render_widget(Paragraph::new(line), row_rect);
        app.ask_hits.push((
            HitRect {
                x: row_rect.x,
                y: row_rect.y,
                w: row_rect.width,
                h: row_rect.height,
            },
            i,
        ));
        y = y.saturating_add(1);
    }

    // Blank row + dim key hint when there is vertical room.
    let hint_y = y.saturating_add(1);
    if hint_y < bottom {
        let hint = truncate_columns("Up/Down · 1-9 · Enter to pick · Esc to cancel", inner_w);
        f.render_widget(
            Paragraph::new(Line::from(Span::styled(
                hint,
                Style::default().fg(theme.dim).bg(bg),
            ))),
            Rect {
                x: inner.x,
                y: hint_y,
                width: inner.width,
                height: 1,
            },
        );
    }

    Some(close)
}

/// A slash command's data output (`/status`, `/cost`, `/help`, …) as a full page
/// over the transcript, with the same modal chrome and close button as the
/// pickers. The body renders the command's text as-is under its heading line,
/// plus a dim hint; it scrolls with Up/Down and PgUp/PgDn when taller than the
/// page, and the render pass is what knows the wrapped content height, so it
/// records the furthest scroll for the key handler to clamp against.
fn draw_notice_popup(
    f: &mut Frame,
    theme: &Theme,
    popup: &mut crate::app::NoticePopup,
    area: Rect,
) -> Option<HitRect> {
    let (title, body) = popup_title_and_body(&popup.text);
    let (inner, close) = modal_frame(f, theme, area, title, true)?;
    let bg = theme.user_bg;
    if let crate::app::PopupKind::BackgroundList { selected, .. } = &popup.kind {
        let rows: Vec<&str> = body.lines().collect();
        let list_height = inner.height.saturating_sub(2) as usize; // blank + hint
        let inner_w = inner.width as usize;
        let selected = (*selected).min(rows.len().saturating_sub(1));
        let start = if list_height > 0 && selected >= list_height {
            (selected + 1).saturating_sub(list_height)
        } else {
            0
        };
        let mut lines: Vec<Line> = Vec::with_capacity(list_height + 2);
        if rows.is_empty() {
            lines.push(Line::from(Span::styled(
                "no background commands",
                Style::default().fg(theme.dim).bg(bg),
            )));
        } else {
            for (i, row) in rows.iter().enumerate().skip(start).take(list_height.max(1)) {
                let clean = truncate_columns(&expand_tabs(row.trim_start()), inner_w);
                if i == selected {
                    let used = unicode_width::UnicodeWidthStr::width(clean.as_str());
                    let pad = inner_w.saturating_sub(used);
                    lines.push(Line::from(Span::styled(
                        format!("{clean}{}", " ".repeat(pad)),
                        Style::default()
                            .fg(Color::Black)
                            .bg(theme.user)
                            .add_modifier(Modifier::BOLD),
                    )));
                } else {
                    lines.push(Line::from(Span::styled(
                        clean,
                        Style::default().fg(theme.assistant).bg(bg),
                    )));
                }
            }
        }
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "Enter to open · Up/Down, j/k to select · Esc / F3 to dismiss · click [X]",
            Style::default().fg(theme.dim).bg(bg),
        )));
        popup.page = list_height.min(u16::MAX as usize) as u16;
        popup.max_scroll = rows
            .len()
            .saturating_sub(list_height)
            .min(u16::MAX as usize) as u16;
        popup.scroll = start.min(u16::MAX as usize) as u16;
        f.render_widget(Paragraph::new(lines), inner);
        return Some(close);
    }
    let mut lines: Vec<Line> = body
        .lines()
        .map(|l| {
            // Command output and spooled logs reach a popup verbatim — a raw ESC
            // in one must not become a buffer symbol, or writing the frame would
            // clear the screen or spoof a cursor.
            Line::from(Span::styled(
                expand_tabs(l),
                Style::default().fg(theme.assistant).bg(bg),
            ))
        })
        .collect();
    lines.push(Line::from(""));
    let hint = match popup.kind {
        crate::app::PopupKind::Usage => {
            "r to refresh · Esc to dismiss · click [X] · Up/Down, PgUp/PgDn to scroll"
        }
        crate::app::PopupKind::BackgroundDetail {
            from_list: true, ..
        } => "live · Esc to return to list · click [X] · Up/Down, PgUp/PgDn to scroll",
        crate::app::PopupKind::BackgroundDetail {
            from_list: false, ..
        } => "live · Esc to dismiss · click [X] · Up/Down, PgUp/PgDn to scroll",
        crate::app::PopupKind::Notice | crate::app::PopupKind::BackgroundList { .. } => {
            "Esc to dismiss · click [X] · Up/Down, PgUp/PgDn to scroll"
        }
    };
    lines.push(Line::from(Span::styled(
        hint,
        Style::default().fg(theme.dim).bg(bg),
    )));
    let mut para = Paragraph::new(lines).wrap(Wrap { trim: false });
    // Content height after wrapping; without a clamp, `scroll` runs past the end
    // and the popup shows blank pages it can never scroll back from the top of.
    let content = para.line_count(inner.width);
    popup.max_scroll = content
        .saturating_sub(inner.height as usize)
        .min(u16::MAX as usize) as u16;
    popup.page = inner.height;
    popup.scroll = popup.scroll.min(popup.max_scroll);
    if popup.scroll > 0 {
        para = para.scroll((popup.scroll, 0));
    }
    f.render_widget(para, inner);
    Some(close)
}

/// Render the shared two-column picker body into `inner`: an optionally-prefixed
/// search line, a dim hint line, a blank, an empty-state message when there are
/// no rows, then the scrolled, right-aligned two-column list. The right column
/// is capped at `right_frac` (numerator, denominator) of the inner width before
/// the left column fills the remainder; a selected row highlights end to end.
#[allow(clippy::too_many_arguments)]
fn draw_pick_body(
    f: &mut Frame,
    theme: &Theme,
    inner: Rect,
    prefix: Option<(&str, Color)>,
    filter: &str,
    hint: String,
    empty: &str,
    selected: usize,
    rows: &[PickRow],
    right_frac: (usize, usize),
) {
    // Search line + a dim hint, then a blank row, then the list.
    let mut search_spans = Vec::new();
    if let Some((text, color)) = prefix {
        search_spans.push(Span::styled(text.to_string(), Style::default().fg(color)));
    }
    search_spans.push(Span::styled("Search  ", Style::default().fg(theme.dim)));
    search_spans.push(Span::styled(
        filter.to_string(),
        Style::default().fg(theme.user),
    ));
    search_spans.push(Span::styled("▌", Style::default().fg(theme.accent)));
    let search = Line::from(search_spans);
    let hint = Line::from(Span::styled(hint, Style::default().fg(theme.dim)));

    let list_height = inner.height.saturating_sub(3) as usize; // search + hint + blank
    let inner_w = inner.width as usize;
    // Scroll so the selected row stays visible.
    let start = if selected >= list_height {
        (selected + 1).saturating_sub(list_height)
    } else {
        0
    };

    let mut lines = vec![search, hint, Line::from("")];
    if rows.is_empty() {
        lines.push(Line::from(Span::styled(
            empty.to_string(),
            Style::default().fg(theme.dim),
        )));
    }
    let right_cap = (inner_w * right_frac.0 / right_frac.1).max(1);
    for (i, r) in rows.iter().enumerate().skip(start).take(list_height) {
        let is_selected = i == selected;
        // Left label, right detail right-aligned; the row fills the full inner
        // width so a selected row highlights end to end.
        let right = truncate_chars(&r.right, right_cap);
        let avail = inner_w.saturating_sub(right.chars().count() + 1).max(1);
        let left = truncate_chars(&r.left, avail);
        let pad = inner_w
            .saturating_sub(left.chars().count() + right.chars().count())
            .max(1);
        let line = if is_selected {
            Line::from(Span::styled(
                format!("{left}{}{right}", " ".repeat(pad)),
                Style::default()
                    .fg(Color::Black)
                    .bg(theme.user)
                    .add_modifier(Modifier::BOLD),
            ))
        } else {
            Line::from(vec![
                Span::styled(left, Style::default().fg(theme.user)),
                Span::styled(
                    format!("{}{right}", " ".repeat(pad)),
                    Style::default().fg(theme.dim),
                ),
            ])
        };
        lines.push(line);
    }
    f.render_widget(Paragraph::new(lines), inner);
}

/// The `/model` selector modal: a search line, a hint, and a two-column list
/// (friendly model name · friendly provider name) of every model across the
/// configured providers, narrowed by the fuzzy filter. Same chrome as the
/// blocks and the completion popup — solid background, 1×2 padding, no border.
fn draw_model_selector(
    f: &mut Frame,
    theme: &Theme,
    area: Rect,
    sel: &crate::app::ModelSelector,
    loading: bool,
    acp_loading: bool,
    source: Option<hrdr_agent::CatalogSource>,
) -> Option<HitRect> {
    let (inner, close) = modal_frame(f, theme, area, "models", true)?;
    let rows: Vec<PickRow> = sel
        .rows()
        .map(|c| PickRow {
            left: c.model_label.clone(),
            right: c.provider_label.clone(),
        })
        .collect();
    // ChatGPT catalog provenance / loading, rendered on the hint line — kept
    // separate from the startup guidance so the two never share a block.
    let status = if loading {
        " · loading ChatGPT models…"
    } else if acp_loading {
        " · loading ACP models…"
    } else {
        match source {
            Some(hrdr_agent::CatalogSource::Fresh) => " · ChatGPT: live",
            Some(hrdr_agent::CatalogSource::Stale) => " · ChatGPT: cached",
            Some(hrdr_agent::CatalogSource::BuiltInFallback) => " · ChatGPT: built-in",
            None => "",
        }
    };
    let hint = format!(
        "{} model{} · ↑↓ select · Enter switch · ^D default · Esc cancel{status}",
        rows.len(),
        if rows.len() == 1 { "" } else { "s" },
    );
    draw_pick_body(
        f,
        theme,
        inner,
        None,
        &sel.filter,
        hint,
        "no models match",
        sel.selected,
        &rows,
        (1, 2),
    );
    Some(close)
}

/// The `/commands` picker modal: a search line, a hint, and a two-column list
/// (`:name` · what it is and its description); Enter inserts the invocation into
/// the input. Same chrome as the other pickers. Rows are both halves of the
/// `:name` namespace — commands and skills, the shadowed and invalid skills
/// included and labelled by
/// [`PromptEntry::detail`](hrdr_app::PromptEntry::detail).
fn draw_command_selector(
    f: &mut Frame,
    theme: &Theme,
    area: Rect,
    sel: &crate::app::CommandSelector,
) -> Option<HitRect> {
    let (inner, close) = modal_frame(f, theme, area, "commands & skills", true)?;
    let rows: Vec<PickRow> = sel
        .rows()
        .map(|entry| PickRow {
            left: format!(":{}", entry.name),
            right: entry.detail(),
        })
        .collect();
    let hint = format!(
        "{} commands & skills · ↑↓ select · Enter insert · Esc cancel",
        rows.len(),
    );
    draw_pick_body(
        f,
        theme,
        inner,
        None,
        &sel.filter,
        hint,
        "no commands or skills match",
        sel.selected,
        &rows,
        (2, 3),
    );
    Some(close)
}

/// The `/login` modal. Provider phase: the same two-column picker chrome as
/// every other picker (label · auth method). Key phase: a masked input field
/// under the plaintext-storage warning — the key never touches the editor,
/// history, or transcript. The final `Switching` transaction is the one page
/// with no `[X]`: it is deliberately not cancellable.
fn draw_login_modal(
    f: &mut Frame,
    theme: &Theme,
    area: Rect,
    modal: &crate::app::LoginModal,
) -> Option<HitRect> {
    let closable = !matches!(modal, crate::app::LoginModal::Switching { .. });
    match modal {
        crate::app::LoginModal::Providers(sel) => {
            let (inner, close) = modal_frame(f, theme, area, "login", closable)?;
            let rows: Vec<PickRow> = sel
                .rows()
                .map(|c| PickRow {
                    left: c.label.clone(),
                    right: c.detail.clone(),
                })
                .collect();
            let hint = format!(
                "{} provider{} · ↑↓ select · Enter continue · Esc cancel",
                rows.len(),
                if rows.len() == 1 { "" } else { "s" },
            );
            draw_pick_body(
                f,
                theme,
                inner,
                Some(("🔑 /login  ", theme.warn)),
                &sel.filter,
                hint,
                "no providers match",
                sel.selected,
                &rows,
                (1, 2),
            );
            Some(close)
        }
        crate::app::LoginModal::Key {
            label,
            warning,
            input,
            ..
        } => {
            let (inner, close) = modal_frame(f, theme, area, "login", closable)?;
            let masked: String = std::iter::repeat_n('•', input.chars().count())
                .take(inner.width.saturating_sub(2) as usize)
                .collect();
            let lines = vec![
                Line::from(Span::styled(
                    format!("🔑 API key — {label}"),
                    Style::default().fg(theme.warn),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    warning.clone(),
                    Style::default().fg(theme.dim),
                )),
                Line::from(""),
                Line::from(vec![
                    Span::styled("Key  ", Style::default().fg(theme.dim)),
                    Span::styled(masked, Style::default().fg(theme.user)),
                    Span::styled("▌", Style::default().fg(theme.accent)),
                ]),
                Line::from(Span::styled(
                    "paste or type · Enter save & switch · Esc cancel",
                    Style::default().fg(theme.dim),
                )),
            ];
            f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
            Some(close)
        }
        crate::app::LoginModal::Authorizing { label, .. }
        | crate::app::LoginModal::Switching { label, .. } => {
            let switching = matches!(modal, crate::app::LoginModal::Switching { .. });
            let (inner, close) = modal_frame(f, theme, area, "login", closable)?;
            let (title, hint) = if switching {
                (
                    format!("🔑 {label} — switching…"),
                    "finalizing — please wait".to_string(),
                )
            } else {
                (
                    format!("🔑 {label} — waiting for your browser…"),
                    "finish in the browser · Esc cancel".to_string(),
                )
            };
            let lines = vec![
                Line::from(Span::styled(title, Style::default().fg(theme.warn))),
                Line::from(""),
                Line::from(Span::styled(hint, Style::default().fg(theme.dim))),
            ];
            f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
            // No `[X]` was drawn for the final switch, so publish no hit rect:
            // a click there must not reach a close path.
            closable.then_some(close)
        }
    }
}

/// The `/effort` picker modal: a search line, a hint, and a two-column list
/// (level label · detail) of the reasoning levels the current model accepts,
/// highest first with "Default" on top, narrowed by the fuzzy filter. Same
/// chrome as the other pickers.
fn draw_effort_selector(
    f: &mut Frame,
    theme: &Theme,
    area: Rect,
    sel: &crate::app::EffortSelector,
) -> Option<HitRect> {
    let (inner, close) = modal_frame(f, theme, area, "reasoning effort", true)?;
    let rows: Vec<PickRow> = sel
        .rows()
        .map(|c| PickRow {
            left: c.label.clone(),
            right: c.detail.clone(),
        })
        .collect();
    let hint = format!(
        "{} level{} · ↑↓ select · Enter apply · Esc cancel",
        rows.len(),
        if rows.len() == 1 { "" } else { "s" },
    );
    draw_pick_body(
        f,
        theme,
        inner,
        None,
        &sel.filter,
        hint,
        "no levels match",
        sel.selected,
        &rows,
        (1, 2),
    );
    Some(close)
}

/// The `/theme` picker modal: a search line, a hint, and a two-column list
/// (theme name · source) of the baked-in themes plus any user theme files,
/// narrowed by the fuzzy filter. Same chrome as the `/model` selector — and
/// since the highlighted theme is live-previewed, the modal itself repaints in
/// the candidate's colors as the highlight moves.
fn draw_theme_selector(
    f: &mut Frame,
    theme: &Theme,
    area: Rect,
    sel: &crate::app::ThemeSelector,
) -> Option<HitRect> {
    let (inner, close) = modal_frame(f, theme, area, "themes", true)?;
    let rows: Vec<PickRow> = sel
        .rows()
        .map(|c| PickRow {
            left: c.name.clone(),
            right: c.source.clone(),
        })
        .collect();
    let hint = format!(
        "{} theme{} · ↑↓ preview · Enter apply · Esc cancel",
        rows.len(),
        if rows.len() == 1 { "" } else { "s" },
    );
    draw_pick_body(
        f,
        theme,
        inner,
        None,
        &sel.filter,
        hint,
        "no themes match",
        sel.selected,
        &rows,
        (1, 2),
    );
    Some(close)
}

/// Pre-rendered rows + column widths for the `/resume` picker, recomputed when
/// the filter, modal width or path style changes. The picker repaints every
/// frame; caching keeps unchanged rows from repeating formatting and width passes.
pub(crate) struct SessionRows {
    /// The filter these rows and widths were derived from.
    pub(crate) filter: String,
    /// The modal inner width they were laid out for (changes on terminal
    /// resize, since the page is the whole transcript width).
    pub(crate) inner_w: usize,
    unix_style_paths: bool,
    /// id · name · age · cwd · error, in filtered display order.
    pub(crate) rows: Vec<(String, String, String, String, Option<String>)>,
    pub(crate) id_w: usize,
    pub(crate) ts_w: usize,
    pub(crate) cwd_w: usize,
    pub(crate) name_w: usize,
}

impl SessionRows {
    fn build(sel: &crate::app::SessionSelector, inner_w: usize, unix_style_paths: bool) -> Self {
        // Pre-render each visible row's cells: id · name · age · cwd · error.
        let rows: Vec<(String, String, String, String, Option<String>)> = sel
            .rows()
            .map(|m| {
                let ts = jiff::Timestamp::from_second(m.updated as i64)
                    .ok()
                    .map(hrdr_app::relative_time)
                    .unwrap_or_else(|| "—".to_string());
                let cwd = hrdr_agent::display_dir_with_style(
                    std::path::Path::new(&m.cwd),
                    unix_style_paths,
                );
                (m.id.clone(), m.name.clone(), ts, cwd, m.error.clone())
            })
            .collect();

        // Column widths from the data: id and age fit their longest value
        // (capped), the cwd gets up to a third of the width, and the name takes
        // the rest. Error rows use the error text as the display name.
        let id_w = rows
            .iter()
            .map(|r| r.0.chars().count())
            .max()
            .unwrap_or(2)
            .min(20);
        let ts_w = rows
            .iter()
            .map(|r| r.2.chars().count())
            .max()
            .unwrap_or(2)
            .min(12);
        let cwd_w = rows
            .iter()
            .filter(|r| r.4.is_none())
            .map(|r| r.3.chars().count())
            .max()
            .unwrap_or(2)
            .min(inner_w / 3);
        let gaps = 3 * 2; // three two-space column separators
        let name_w = inner_w.saturating_sub(id_w + ts_w + cwd_w + gaps).max(4);
        Self {
            filter: sel.filter.clone(),
            inner_w,
            unix_style_paths,
            rows,
            id_w,
            ts_w,
            cwd_w,
            name_w,
        }
    }
}

/// The `/resume` session picker modal: a search line, a hint, and a
/// four-column list (id · name · age · cwd) of every saved session, newest
/// first, narrowed by the fuzzy filter. Same chrome as the `/model` selector.
fn draw_session_selector(
    f: &mut Frame,
    theme: &Theme,
    area: Rect,
    sel: &crate::app::SessionSelector,
    cache: &mut Option<SessionRows>,
    unix_style_paths: bool,
) -> Option<HitRect> {
    // A custom four-column body on top of the shared full-page `modal_frame`
    // chrome: the page is the transcript area, whatever the terminal's width.
    let (inner, close) = modal_frame(f, theme, area, "sessions", true)?;
    let inner_w = inner.width as usize;

    // Keep per-frame work to the highlight window while the cache key matches.
    if cache.as_ref().is_none_or(|c| {
        c.filter != sel.filter || c.inner_w != inner_w || c.unix_style_paths != unix_style_paths
    }) {
        *cache = Some(SessionRows::build(sel, inner_w, unix_style_paths));
    }
    let rows = &cache.as_ref().expect("just built").rows;
    let id_w = cache.as_ref().expect("just built").id_w;
    let ts_w = cache.as_ref().expect("just built").ts_w;
    let cwd_w = cache.as_ref().expect("just built").cwd_w;
    let name_w = cache.as_ref().expect("just built").name_w;

    let search = Line::from(vec![
        Span::styled("Search  ", Style::default().fg(theme.dim)),
        Span::styled(sel.filter.clone(), Style::default().fg(theme.user)),
        Span::styled("▌", Style::default().fg(theme.accent)),
    ]);
    let hint = Line::from(Span::styled(
        format!(
            "{} session{} · ↑↓ select · Enter resume · Esc cancel",
            rows.len(),
            if rows.len() == 1 { "" } else { "s" },
        ),
        Style::default().fg(theme.dim),
    ));

    let list_height = inner.height.saturating_sub(3) as usize; // search + hint + blank
    let start = if sel.selected >= list_height {
        (sel.selected + 1).saturating_sub(list_height)
    } else {
        0
    };

    let mut lines = vec![search, hint, Line::from("")];
    if rows.is_empty() {
        lines.push(Line::from(Span::styled(
            "no sessions match",
            Style::default().fg(theme.dim),
        )));
    }
    let cell = |s: &str, w: usize| format!("{:<w$}", truncate_chars(s, w), w = w);
    for (i, (id, name, ts, cwd, error)) in rows.iter().enumerate().skip(start).take(list_height) {
        let selected = i == sel.selected;
        if let Some(err) = error {
            // Error row: show id + truncated error message in dim style.
            let err_label = format!("[corrupt: {err}]");
            let line = if selected {
                let row = format!("{id}  {err_label}");
                Line::from(Span::styled(
                    format!("{row:<inner_w$}"),
                    Style::default()
                        .fg(Color::Black)
                        .bg(theme.user)
                        .add_modifier(Modifier::BOLD),
                ))
            } else {
                Line::from(vec![
                    Span::styled(format!("{id}  "), Style::default().fg(theme.accent)),
                    Span::styled(err_label, Style::default().fg(theme.dim)),
                ])
            };
            lines.push(line);
        } else {
            let (id, name, ts, cwd) = (
                cell(id, id_w),
                cell(name, name_w),
                cell(ts, ts_w),
                truncate_chars(cwd, cwd_w),
            );
            let line = if selected {
                let row = format!("{id}  {name}  {ts}  {cwd}");
                Line::from(Span::styled(
                    format!("{row:<inner_w$}"),
                    Style::default()
                        .fg(Color::Black)
                        .bg(theme.user)
                        .add_modifier(Modifier::BOLD),
                ))
            } else {
                Line::from(vec![
                    Span::styled(format!("{id}  "), Style::default().fg(theme.accent)),
                    Span::styled(format!("{name}  "), Style::default().fg(theme.user)),
                    Span::styled(format!("{ts}  {cwd}"), Style::default().fg(theme.dim)),
                ])
            };
            lines.push(line);
        }
    }
    f.render_widget(Paragraph::new(lines), inner);
    Some(close)
}

/// Truncate `s` to at most `max` characters, appending `…` when it was cut.
pub(crate) fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let keep = max.saturating_sub(1);
    format!("{}…", s.chars().take(keep).collect::<String>())
}

/// Truncate to `max` terminal **columns**, for rows whose click target must stay
/// on one line. The renderer wraps by display width, so a count of chars is not
/// enough: a wide glyph (CJK, emoji) takes two columns and a "short" string can
/// wrap anyway, putting every hit below it one row off.
fn truncate_columns(s: &str, max: usize) -> String {
    if UnicodeWidthStr::width(s) <= max {
        return s.to_string();
    }
    // Measure each candidate prefix with the same function the early return
    // uses. Summing per-char widths would disagree with it: a text-presentation
    // base plus U+FE0F (❤️, ⌚, keycaps) is 1 + 0 by char and 2 as a string, and
    // a newline is 1 as a string but `None` as a char — both would let the row
    // outgrow its budget and wrap.
    let budget = max.saturating_sub(1);
    let mut end = 0;
    // Bounded: a run of zero-width chars (combining marks, joiners) never
    // advances the width, so only the budget's worth of columns can be visible;
    // past a small multiple of it, everything left is invisible padding. Without
    // the bound an adversarial row would make this quadratic per frame.
    let scan_cap = budget.saturating_mul(4).saturating_add(16);
    for (seen, (i, ch)) in s.char_indices().enumerate() {
        if seen >= scan_cap {
            break;
        }
        let next = i + ch.len_utf8();
        if UnicodeWidthStr::width(&s[..next]) > budget {
            break;
        }
        end = next;
    }
    format!("{}…", &s[..end])
}

/// Rows the completion popup shows at once; the selection scrolls the window.
const COMPLETION_MAX_ROWS: usize = 5;

fn draw_completion(f: &mut Frame, app: &App, input_area: Rect, comp: &crate::app::Completions) {
    let theme = &app.theme;
    // Clamped to the frame itself, not just the input pane: on a very short
    // or narrow terminal, an unclamped popup could ask for more rows/columns
    // than exist, leaving its border/top items rendered outside the visible
    // area (ratatui clips silently — no panic, but nothing there to click).
    let frame_area = f.area();
    // At most COMPLETION_MAX_ROWS rows show; the window slides so the
    // selection stays visible.
    let total = comp.items.len();
    let sel = app.completion_idx.min(total - 1);
    let start = if sel >= COMPLETION_MAX_ROWS {
        sel + 1 - COMPLETION_MAX_ROWS
    } else {
        0
    };
    let shown: Vec<_> = comp.items[start..(start + COMPLETION_MAX_ROWS).min(total)]
        .iter()
        .map(|item| {
            let label = if item.is_filesystem_path {
                hrdr_tools::display_path(
                    std::path::Path::new(&item.insertion),
                    app.unix_style_paths(),
                )
            } else {
                item.insertion.clone()
            };
            (label, &item.description)
        })
        .collect();
    // Height: one row per shown item, plus the block's padded row above and
    // below, plus a trailing "N more" hint when the list is windowed.
    let more = total - (start + shown.len());
    let hint_rows = usize::from(more > 0);
    let height = ((shown.len() + hint_rows) as u16 + 2).min(frame_area.height.max(1));
    let widest = shown
        .iter()
        .map(|(n, d)| n.chars().count() + d.chars().count() + 3)
        .max()
        .unwrap_or(24);
    // Outer width adds the block's two padding columns on each side.
    let width = ((widest + BLOCK_PAD_X * 2) as u16)
        .clamp(20, input_area.width.max(20))
        .min(frame_area.width.max(1));
    // Anchor the popup at the column of the token being completed (the `/` or
    // `@`), so it sits above the text it belongs to instead of the pane's
    // left edge. INPUT_PAD_X mirrors the input pane's own left padding.
    let anchor_x = input_area.x + INPUT_PAD_X as u16 + clamp_u16(comp.anchor_col);
    let rect = Rect {
        x: anchor_x.min(frame_area.width.saturating_sub(width)),
        y: input_area.y.saturating_sub(height),
        width,
        height,
    };
    f.render_widget(Clear, rect);
    // Same chrome as the transcript blocks: solid background, two columns of
    // padding either side and one padded row above and below, plus the ┃ left
    // edge inside the box, in the status bar's cwd color.
    let block = Block::default()
        .style(Style::default().bg(theme.user_bg))
        .padding(Padding::new(BLOCK_PAD_X as u16, BLOCK_PAD_X as u16, 1, 1));
    let inner = block.inner(rect);
    f.render_widget(block, rect);
    f.render_widget(
        Paragraph::new(popup_bar(theme, rect.height)),
        Rect { width: 1, ..rect },
    );

    let mut lines: Vec<Line> = shown
        .iter()
        .enumerate()
        .map(|(i, (name, desc))| {
            let name_style = if start + i == sel {
                Style::default()
                    .fg(Color::Black)
                    .bg(theme.user)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme.user)
            };
            Line::from(vec![
                Span::styled(format!(" {name} "), name_style),
                Span::styled(format!(" {desc}"), Style::default().fg(theme.dim)),
            ])
        })
        .collect();
    if more > 0 {
        lines.push(Line::from(Span::styled(
            format!(" … {more} more"),
            Style::default().fg(theme.dim),
        )));
    }
    f.render_widget(Paragraph::new(lines), inner);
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
    draw_scrollbar(f, app, area, frame.max_scroll, frame.scroll_offset);
    frame.logo_visible
}

/// What laying the transcript out told the frame: where the reader ended up, how
/// far there is to scroll, and where a click would land on something.
struct TranscriptFrame {
    logo_visible: bool,
    scroll_offset: usize,
    max_scroll: usize,
    /// Visible tool blocks → the transcript index each one toggles.
    tool_hits: Vec<(HitRect, usize)>,
    /// Visible live-panel rows → what clicking one does.
    row_hits: Vec<(HitRect, RowHit)>,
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
    pending_entry: Option<usize>,
    pending_row: Option<u16>,
    skip_growth_pin: bool,
) -> TranscriptFrame {
    let queued = app.panes.active_pane().pending.clone();
    let assembly = cached_assembly(app, text_area.width, !queued.is_empty());
    let (mut chunks, msg_at, panel_above) =
        transcript_chunks(&assembly, app, text_area.width, queued);
    // The live panels close the transcript, below the last block: they scroll
    // with it instead of holding rows of every frame for themselves.
    chunks.extend(live_panel_chunks(app, text_area.width, panel_above));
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
    let entry_pin: Option<u16> = pending_entry.zip(pending_row).and_then(|(idx, row)| {
        let at = chunks.iter().position(|c| c.tool_idx == Some(idx))?;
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
    // glyph prefix of each header body line, before the details column.
    let mut logo_visible = false;
    'logo: for (i, _) in chunks.iter().enumerate().filter(|(_, c)| c.logo) {
        if cum[i] >= view_end || cum[i + 1] <= scroll_us {
            continue;
        }
        let mut row = cum[i] + 1;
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
    for (i, c) in chunks.iter().enumerate() {
        // A live panel's rows: each one is a single screen row, one below the
        // block's top padding row.
        let base = cum[i] + 1;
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
        let Some(idx) = c.tool_idx else { continue };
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
                idx,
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

    TranscriptFrame {
        logo_visible,
        scroll_offset: offset as usize,
        max_scroll: max_scroll as usize,
        tool_hits,
        row_hits,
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
fn draw_scrollbar(f: &mut Frame, app: &App, area: Rect, max_scroll: usize, offset: usize) {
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
        .style(Style::default().fg(app.theme.dim));
    // Scrollbar lives in the rightmost 1-column strip so it never overlaps the
    // transcript content (important for markdown tables whose right-border
    // characters — ┐, ┤, ┘, │ — would otherwise get clobbered by the track).
    let sb_area = Rect {
        x: area.x + area.width.saturating_sub(1),
        width: 1,
        ..area
    };
    f.render_stateful_widget(scrollbar, sb_area, &mut sb_state);
}

/// One TODO panel row: `mark #id content`. The `#N` is the same stable
/// reference the todo tools' render shows, so a row the user sees here can be
/// pointed at from the input box (`todo#N` / `task#N`). The status mark leads —
/// the spinner that shows the item being worked on comes before the number.
fn todo_row(t: &hrdr_tools::TodoItem, mark: &str) -> String {
    format!("{mark} #{} {}", t.id, t.content)
}

/// The goal panel's one row: a compact label for the goal's state, so a long
/// intention cannot push the tasks off the panel. The goal itself lives in the
/// popup (a bare `/goal`, or a click on this row).
fn goal_row(goal: &hrdr_tools::Goal) -> String {
    let state = if goal.is_paused() { "paused" } else { "active" };
    format!("○ /goal {state}")
}

/// A live panel's laid-out body rows, plus what a click on each row does.
type PanelBody = (Vec<Line<'static>>, Vec<(usize, RowHit)>);

/// The TODO panel's rows — one compact goal row first (when a goal is set),
/// then one row per task still to do, marked by status — and what a
/// click on each row does. `None` when the panel has nothing to show at all.
///
/// Active tasks past the configured `todo_panel_max_items` are folded behind a
/// `more` row that reveals them when clicked. Finished tasks (completed,
/// cancelled) are folded away behind a last row: the panel is about what is
/// left, and a list that keeps everything ever done pushes the live work off the
/// bottom. Clicking the row unfolds every finished task, until they age out of
/// the list entirely (`todo_ttl`).
///
/// The list belongs to the agent on screen — every agent has its own, and the
/// todo tools a sub-agent calls write to *its* list, not the main one's.
///
/// Rows are truncated to the panel's inner width, never wrapped: one row is one
/// click target, and a wrapped row would put every hit below it one line off.
fn todo_lines(app: &App, width: usize) -> Option<PanelBody> {
    // Read under the goal's own lock. A poisoned lock still yields its data,
    // as it does for the goal tools and a bare `/goal` — a poisoned goal must
    // not make the row vanish while the popup shows it.
    let goal_row = app
        .panes
        .active_pane()
        .goal
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .map(goal_row);
    // Sorted by reference under the lock: this runs every frame, and the rows
    // below format fresh strings anyway, so cloning the items would buy nothing.
    let todos_guard = app.panes.active_pane().todos.lock().ok();
    let mut todos: Vec<&hrdr_tools::TodoItem> = todos_guard
        .as_deref()
        .map(|todos| todos.iter().collect())
        .unwrap_or_default();
    if goal_row.is_none() && todos.is_empty() {
        return None;
    }
    // The one being worked on (in_progress) at the top, then the not-yet-started
    // (pending) ones, then completed, then cancelled. Stable, so items keep
    // their relative order within each group.
    todos.sort_by_key(|t| todo_sort_key(&t.status));
    let finished: Vec<&hrdr_tools::TodoItem> = todos
        .iter()
        .copied()
        .filter(|t| todo_is_finished(&t.status))
        .collect();
    let mut active: Vec<&hrdr_tools::TodoItem> = todos
        .into_iter()
        .filter(|t| !todo_is_finished(&t.status))
        .collect();
    let active_total = active.len();
    if !app.show_all_todos {
        active.truncate(app.todo_panel_max_items);
    }

    let bg = app.theme.user_bg;
    let frame = spinner_frame(app.header_anchor.elapsed());
    let inner = inner_width(width) as usize;
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut hits: Vec<(usize, RowHit)> = Vec::new();
    if let Some(goal_row) = goal_row {
        lines.push(Line::from(Span::styled(
            truncate_columns(&goal_row, inner),
            Style::default().fg(app.theme.accent).bg(bg),
        )));
        hits.push((0, RowHit::ShowGoal));
    }

    let push_todo = |lines: &mut Vec<Line<'static>>, t: &hrdr_tools::TodoItem| {
        let (mark, color) = match t.status.as_str() {
            "completed" => ("✓", app.theme.success),
            "cancelled" => ("✗", app.theme.dim),
            "in_progress" => (frame, app.theme.warn),
            _ => (" ", app.theme.dim),
        };
        lines.push(Line::from(Span::styled(
            truncate_columns(&todo_row(t, mark), inner),
            Style::default().fg(color).bg(bg),
        )));
    };
    for t in &active {
        push_todo(&mut lines, t);
    }
    // The rest of the active work is one click away rather than silently cut —
    // a folded count with rows missing under it is how the panel lied before.
    if active_total > app.todo_panel_max_items {
        let label = if app.show_all_todos {
            "▾ show less — click to hide".to_string()
        } else {
            format!(
                "▸ {} more — click to show",
                active_total - app.todo_panel_max_items
            )
        };
        lines.push(Line::from(Span::styled(
            truncate_columns(&label, inner),
            Style::default().fg(app.theme.dim).bg(bg),
        )));
        hits.push((lines.len() - 1, RowHit::ToggleAllTodos));
    }
    // Every finished task is shown once unfolded — the row's count and the rows
    // under it always agree.
    if app.show_done_todos {
        for t in &finished {
            push_todo(&mut lines, t);
        }
    }
    // The finished ones are still in the list (they age out after `todo_ttl`),
    // so the panel offers them rather than pretending they never happened.
    let done = finished.len();
    if done > 0 {
        let label = if app.show_done_todos {
            format!("▾ {done} finished — click to hide")
        } else {
            format!("▸ {done} finished — click to show")
        };
        lines.push(Line::from(Span::styled(
            truncate_columns(&label, inner),
            Style::default().fg(app.theme.dim).bg(bg),
        )));
        hits.push((lines.len() - 1, RowHit::ToggleDoneTodos));
    }
    if lines.is_empty() {
        return None;
    }
    Some((lines, hits))
}

#[cfg(test)]
mod todo_panel_tests {
    use super::{goal_row, todo_row};

    /// The panel row leads with the status mark — the spinner sits before the
    /// `#N` reference, which is the same shape the todo tools' render shows,
    /// so what the user sees and what the input box can point at (`todo#N`)
    /// agree.
    #[test]
    fn a_todo_row_leads_with_the_status_mark_then_the_stable_id() {
        let t = hrdr_tools::TodoItem {
            content: "fix it".to_string(),
            id: 7,
            status: "in_progress".to_string(),
            evidence: None,
            waits_on: None,
        };
        assert_eq!(todo_row(&t, "⠋"), "⠋ #7 fix it");
        // An id-less (legacy) item renders as `#0` — unassigned, but the shape
        // is unchanged.
        let t = hrdr_tools::TodoItem {
            content: "legacy".to_string(),
            id: 0,
            status: "completed".to_string(),
            evidence: None,
            waits_on: None,
        };
        assert_eq!(todo_row(&t, "✓"), "✓ #0 legacy");
    }

    #[test]
    fn an_active_goal_is_one_compact_row() {
        let goal = hrdr_tools::Goal::new("ship it".to_string());
        assert_eq!(goal_row(&goal), "○ /goal active");
    }

    #[test]
    fn a_paused_goal_says_paused() {
        let mut goal = hrdr_tools::Goal::new("ship it".to_string());
        goal.pause();
        assert_eq!(goal_row(&goal), "○ /goal paused");
    }

    /// A switcher row is a click target too: a wide sub-agent label must be cut
    /// by columns, not chars, or it wraps and shifts every row below it.
    #[test]
    fn an_agent_row_title_is_cut_to_columns() {
        use unicode_width::UnicodeWidthStr;
        let title = super::agent_row_title("⠹", "日本語のとても長いサブエージェント名", 12);
        assert!(
            UnicodeWidthStr::width(title.as_str()) <= 12,
            "{title:?} is {} columns",
            UnicodeWidthStr::width(title.as_str())
        );
        assert!(title.ends_with('…'), "{title:?}");
    }

    /// The cut is by display width, and a VS16 sequence counts as the two
    /// columns it renders as — measuring chars would let the row wrap.
    #[test]
    fn truncation_counts_display_columns_not_chars() {
        use unicode_width::UnicodeWidthStr;
        assert_eq!(super::truncate_columns("abc", 3), "abc");
        assert_eq!(super::truncate_columns("abcd", 3), "ab…");
        assert_eq!(super::truncate_columns("❤️❤️❤️", 3), "❤️…");
        for s in ["❤️❤️❤️", "日本語の文章です", "line\nbreak"] {
            let cut = super::truncate_columns(s, 7);
            assert!(
                UnicodeWidthStr::width(cut.as_str()) <= 7,
                "{cut:?} from {s:?} is {} columns",
                UnicodeWidthStr::width(cut.as_str())
            );
        }
    }
}

/// The agent switcher's rows — one per agent, and the id each row switches to
/// when clicked. `None` while the main agent is the only one: a one-row list of
/// the thing you are already looking at is noise.
///
/// Beyond `SUBAGENT_PANEL_MAX_ROWS` agents the oldest rows drop off the top, so
/// the newest stay visible.
fn subagent_lines(app: &App, width: usize) -> Option<(Vec<Line<'static>>, Vec<hrdr_app::PaneId>)> {
    if !app.panes.show_switcher() {
        return None;
    }
    let mut items = hrdr_app::pane_rows(&app.panes);
    if items.is_empty() {
        return None;
    }
    // The main agent on top (always the way back), then the still-running
    // sub-agents, then the finished (Done) ones at the bottom. Stable, so agents
    // keep their spawn order within each group.
    items.sort_by_key(agent_sort_key);
    let scroll = subagent_scroll(items.len(), SUBAGENT_PANEL_MAX_ROWS) as usize;

    let (accent, success, bg) = (app.theme.accent, app.theme.success, app.theme.user_bg);
    // A running row leads with the same animated spinner as the inference loader
    // (driven off the free-running header clock so it ticks even while idle).
    let frame = spinner_frame(app.header_anchor.elapsed());
    let inner = inner_width(width) as usize;
    let (lines, ids) = items
        .iter()
        .skip(scroll)
        .map(|item| {
            let fg = match item.status {
                hrdr_app::PaneStatus::Done => success,
                _ => accent,
            };
            // The agent you are looking at is the highlighted row. That is the
            // whole signal — a caret as well would be saying it twice, and it
            // costs two columns of every other row to do it.
            let marker = hrdr_app::pane_row_marker(item.status, frame);
            let mut style = Style::default().fg(fg).bg(bg).add_modifier(Modifier::BOLD);
            if item.active {
                style = style.add_modifier(Modifier::REVERSED);
            }
            // Truncated, not wrapped: one agent is one row, which is what lets a
            // click on row N mean agent N. Column width, not chars — a wide
            // label would otherwise wrap and shift every hit below it.
            let title = agent_row_title(&marker, &item.title, inner);
            (Line::from(Span::styled(title, style)), item.id)
        })
        .unzip();
    Some((lines, ids))
}

/// One switcher row's label, cut to the panel's inner **columns** — the row is
/// a click target, so it must never wrap.
fn agent_row_title(marker: &str, title: &str, inner: usize) -> String {
    truncate_columns(&format!("{marker} {}", title.trim()), inner)
}

/// The background-command panel's rows — one per running detached `shell`
/// command, and the command id each row opens. `None` while nothing is running.
///
/// The registry is snapshotted through [`hrdr_app::running_rows`], which copies
/// only what a row shows (id, label and the log's last line) under the lock;
/// formatting happens after it is released. This runs every frame, and a running
/// command's log streams into that same lock from its spawned task. Sub-agents
/// and crons are not here (they have their own panels, and their output is shown
/// elsewhere); a finished command is not here either — slice 1 lists what is
/// running, and a finished one is delivered and pruned by the agent's next drain.
///
/// Past [`hrdr_app::BACKGROUND_PANEL_MAX_ROWS`] the tail folds into one
/// `… N more` row, which opens the full `/background` list.
fn background_lines(app: &App, width: usize) -> Option<PanelBody> {
    let rows = hrdr_app::running_rows_across(&app.background_task_sources());
    if rows.is_empty() {
        return None;
    }
    let bg = app.theme.user_bg;
    // The same animated marker the loader and the agent rows use, driven off the
    // header clock so it ticks even while nothing else is moving.
    let frame = spinner_frame(app.header_anchor.elapsed());
    let inner = inner_width(width) as usize;
    let max = hrdr_app::BACKGROUND_PANEL_MAX_ROWS;
    let shown = if rows.len() > max {
        max - 1
    } else {
        rows.len()
    };
    let mut lines: Vec<Line<'static>> = Vec::with_capacity(shown + 1);
    let mut hits: Vec<(usize, RowHit)> = Vec::with_capacity(shown + 1);
    for (row, command) in rows.iter().take(shown).enumerate() {
        // The label already carries the command type (`ShellTool` writes
        // `<command type>: <preview>`), so the row renders marker + id +
        // optional sub-agent owner + label.
        let mut text = match &command.owner {
            Some(owner) => format!("{frame} #{} [{owner}] {}", command.id, command.label),
            None => format!("{frame} #{} {}", command.id, command.label),
        };
        if let Some(last) = &command.last_line {
            text.push_str(" — ");
            text.push_str(last);
        }
        // Truncated, not wrapped: one command is one click target, and a
        // wrapped row would shift every hit below it. Sanitized first: the log
        // line is the command's own raw output, and a raw ESC in it must not
        // reach the terminal as a live escape.
        lines.push(Line::from(Span::styled(
            truncate_columns(&expand_tabs(&text), inner),
            Style::default().fg(app.theme.warn).bg(bg),
        )));
        hits.push((row, RowHit::Background(command.id, command.owner.clone())));
    }
    if rows.len() > max {
        let more = rows.len() - shown;
        lines.push(Line::from(Span::styled(
            truncate_columns(&format!("… {more} more"), inner),
            Style::default().fg(app.theme.dim).bg(bg),
        )));
        hits.push((shown, RowHit::BackgroundList));
    }
    Some((lines, hits))
}

/// The 4-of-8-dot braille spinner: a four-dot window sliding one dot at a time
/// around the ring of all eight dots — light (half lit), not the heavy
/// 7-of-8 disk of the earlier frames.
const SPINNER: [&str; 8] = ["⠹", "⢸", "⣰", "⣤", "⣆", "⡇", "⠏", "⠛"];
const SPINNER_PADDED: [&str; 8] = ["⠹ ", "⢸ ", "⣰ ", "⣤ ", "⣆ ", "⡇ ", "⠏ ", "⠛ "];
/// Spinner frame period in milliseconds. The redraw ticker in [`tui`] uses the
/// same value so the animation and the draw loop stay in sync.
pub(crate) const SPINNER_FRAME_MS: u64 = 120;

/// The spinner frame for `elapsed`: one step per [`SPINNER_FRAME_MS`], wrapping
/// around [`SPINNER`]'s length.
pub(crate) fn spinner_frame(elapsed: std::time::Duration) -> &'static str {
    SPINNER[(elapsed.as_millis() / SPINNER_FRAME_MS as u128) as usize % SPINNER.len()]
}

/// The inference loader: spinner + live stats (context size, in/out ratio,
/// token throughput), closing the transcript while a turn runs. `None` when the
/// agent on screen isn't working.
///
/// The stats are packed into lines of at most `width` cells, breaking between
/// ` · `-delimited segments: on a narrow terminal the line wraps by section, so
/// a continuation row never starts with the `·` separator. A single segment
/// wider than the terminal still wraps at word boundaries downstream.
fn loader_line(app: &App, width: u16) -> Option<Vec<Line<'static>>> {
    if app.auto_resume_in_flight && app.panes.active().is_main() {
        let frame = spinner_frame(app.header_anchor.elapsed());
        let style = Style::default().fg(app.theme.warn);
        let segments = [format!(" {frame} resuming session…")];
        return Some(
            pack_loader_segments(&segments, width as usize)
                .into_iter()
                .map(|text| Line::from(Span::styled(text, style)))
                .collect(),
        );
    }
    let pane = app.panes.active_pane();
    // The loader is chrome — the status bar already shows the turn live — so
    // in normal mode it stays hidden; `/verbose on` brings it back. The one
    // exception is compaction: nothing else on screen announces that the
    // conversation is being summarized, so its indicator shows either way.
    if !app.verbose && !pane.compacting {
        return None;
    }
    // It hides while that agent's tool calls run: the model is idle then, and a
    // spinner would claim otherwise (the running tool's own block carries the
    // `…` mark), and it hides entirely when the agent you are looking at is not
    // working — even if another one is. Compaction is the agent's, like the turn
    // clock: a sub-agent summarizing itself says so on its own pane rather than
    // looking hung.
    if !(pane.turn.inferring() || pane.compacting) {
        return None;
    }
    // The loader describes **the agent you are looking at**, and the clock it reads
    // is that agent's own. Watching a sub-agent work used to show the *main* agent's
    // spinner, throughput and elapsed time — and a sub-agent grinding away under an
    // idle main agent showed no loader at all.
    let turn = &pane.turn;
    // The model's own working time: the tool calls it waited on don't count, so
    // the clock freezes while they run rather than inflating the turn.
    let elapsed = turn.infer_elapsed();
    let frame = spinner_frame(elapsed);
    let speed = turn.tok_per_sec();

    let ctx = match pane.state().usage.last() {
        Some((prompt, completion)) => {
            let ratio = if completion > 0 {
                prompt as f64 / completion as f64
            } else {
                0.0
            };
            format!("ctx {prompt} tok · in/out {prompt}/{completion} ({ratio:.1}:1)")
        }
        None => "ctx —".to_string(),
    };

    // "started …" segment, in relative terms.
    let started_at = turn.started_at.map(hrdr_app::time_from_system);
    let started = started_at.map_or(String::new(), |t| format!("started {}", relative_time(t)));
    // Compaction is the session's agent summarizing itself — not something a
    // sub-agent's pane should claim to be doing.
    let segments: Vec<String> = if pane.compacting {
        vec![
            format!(" {frame} compacting context — summarizing the conversation…"),
            format!("{:.1}s", elapsed.as_secs_f64()),
            started,
        ]
    } else {
        // Time to first token: how long the provider took to start streaming.
        let ttft = match turn.ttft() {
            Some(secs) => format!("ttft {secs:.2}s"),
            None => String::new(),
        };
        let phase = if turn.first_token_at.is_some() {
            "generating"
        } else {
            "inferring"
        };
        vec![
            format!(" {frame} {phase}"),
            ctx,
            format!("{speed:.1} tok/s ({} out)", turn.out_tokens()),
            ttft,
            format!("{:.1}s", elapsed.as_secs_f64()),
            started,
        ]
    };
    // Warn-colored, normal weight: the loader is a status row, not a heading,
    // and the spinner already carries the animation's emphasis.
    let style = Style::default().fg(app.theme.warn);
    Some(
        pack_loader_segments(&segments, width as usize)
            .into_iter()
            .map(|text| Line::from(Span::styled(text, style)))
            .collect(),
    )
}

/// Pack ` · `-delimited loader segments into lines of at most `width` cells,
/// breaking between segments so a wrapped line never leads with the `·`
/// separator. Every line after the first is indented one cell — a wrapped row
/// lines up under the spinner instead of starting flush at the terminal's edge
/// — and the indent counts against `width`. Empty segments (an absent
/// ttft/started) are dropped.
fn pack_loader_segments(segments: &[String], width: usize) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut line = String::new();
    // The first line carries the spinner's own leading space; each line after
    // it gets a fresh indent when it starts.
    let mut first = true;
    for seg in segments.iter().filter(|s| !s.is_empty()) {
        if line.is_empty() {
            line = if first {
                seg.clone()
            } else {
                format!(" {seg}")
            };
            first = false;
        } else {
            let joined = format!("{line} · {seg}");
            // Display cells, not chars: a wide (CJK) segment takes two cells
            // per char and would overrun a row measured in chars.
            if joined.width() <= width {
                line = joined;
            } else {
                out.push(std::mem::take(&mut line));
                line = format!(" {seg}");
            }
        }
    }
    if !line.is_empty() {
        out.push(line);
    }
    out
}

/// The live panels that close the transcript: the inference loader, the TODO
/// list, and the agent switcher, in that order, below the last block.
///
/// They used to be fixed sections between the transcript and the input, which
/// charged the reader those rows on every frame whether or not anything was in
/// them. As trailing chunks they cost only what they show, and they scroll away
/// with the rest of the scrollback — so the reader's viewport is the whole
/// window minus the input.
///
/// `above` is the background of the chunk that precedes them (the transcript's
/// last block, or `None` when it rendered none). The panels sit off it exactly
/// as a transcript block would: a **tinted** surface above gets a separator
/// between its pad and the panel's own — the merge `flush` breaks between two
/// tinted blocks with one — while an **untinted** surface already supplies the
/// blank row in its bottom pad. The loader's own top is exactly one blank row
/// off the surface above either way (the separator when that surface is tinted
/// or absent, the block's own pad when it is untinted); it has no bottom pad,
/// so the panels below it still get the separator. Either way the panel's bg
/// section is preceded by exactly one blank line, like every other box.
fn live_panel_chunks(app: &App, width: u16, above: Option<Color>) -> Vec<Chunk<'static>> {
    let w = width as usize;
    let mut out = Vec::new();
    // Whether the first panel needs a separator above it: the loader (which
    // has no bottom pad of its own) always needs one below it; otherwise only
    // a tinted surface above does.
    let mut spacer = if let Some(lines) = loader_line(app, width) {
        // No block chrome: the loader is a single status row on the terminal's
        // own background, as it was when it sat above the input. It heads the
        // panels — it belongs with the reply it is still writing, above the
        // lists of what is queued up around it. Its top is exactly one blank
        // row off the surface above: an untinted block's bottom pad already is
        // that row, so only a tinted (or absent) surface above needs the
        // separator. It has no bottom pad, so the panels below it still do.
        if !above.is_some_and(|bg| bg == Color::Reset) {
            out.push(separator());
        }
        out.push(Chunk::plain(ChunkRows::Ready(Rc::new(lines)), None));
        true
    } else {
        above.is_some_and(|bg| bg != Color::Reset)
    };
    if let Some((body, hits)) = todo_lines(app, w) {
        if spacer {
            out.push(separator());
        }
        out.extend(panel(body, w, app.theme.user_bg, app.theme.success, hits));
        // The sub-agent panel below is tinted too: it needs its own separator.
        spacer = true;
    }
    if let Some((body, ids)) = subagent_lines(app, w) {
        if spacer {
            out.push(separator());
        }
        let hits = ids
            .into_iter()
            .enumerate()
            .map(|(i, id)| (i, RowHit::Agent(id)))
            .collect();
        out.extend(panel(body, w, app.theme.user_bg, app.theme.accent, hits));
        spacer = true;
    }
    if let Some((body, hits)) = background_lines(app, w) {
        if spacer {
            out.push(separator());
        }
        out.extend(panel(body, w, app.theme.user_bg, app.theme.warn, hits));
    }
    out
}

/// One live panel: the panel itself — `bg` behind it, a `rule`-colored left
/// edge — and `hits` saying what a click on each of its body rows does. The
/// block wears the same chrome as every transcript entry ([`render_block`]
/// supplies its own pad row above and below); [`live_panel_chunks`] adds the
/// separator a tinted surface above needs, so a panel's spacing matches the
/// blocks around it in every case. The panel never emits a separator of its
/// own.
fn panel(
    body: Vec<Line<'static>>,
    width: usize,
    bg: Color,
    rule: Color,
    hits: Vec<(usize, RowHit)>,
) -> [Chunk<'static>; 1] {
    [Chunk {
        rows: ChunkRows::Ready(Rc::new(render_block(body, width, bg, Some(rule)))),
        logo: false,
        tool_idx: None,
        row_hits: hits,
    }]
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
    // stashed (Ctrl+S) or history is being browsed (Up/Down), it says so here
    // instead of staying blank. Nothing to report — the row stays empty.
    let mut bits: Vec<String> = Vec::new();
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
    if !bits.is_empty() {
        f.render_widget(
            Paragraph::new(Line::from(Span::styled(
                bits.join(" · "),
                Style::default().fg(app.theme.dim).bg(app.theme.user_bg),
            ))),
            Rect {
                x: area.x + INPUT_PAD_X as u16,
                y: area.y,
                width: area.width.saturating_sub(INPUT_PAD_X as u16),
                height: 1,
            },
        );
    }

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
                bold(Color::White, app.theme.error),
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
        None => (None, None),
    };
    app.end_button = end;
    app.home_button = home;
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

/// One status-bar section: `(priority, spans)`. Lower priority is kept longer;
/// higher is dropped first in truncate mode.
type StatusSection = (u8, Vec<Span<'static>>);

/// Where one status section landed on the laid-out bar: which section it was,
/// and the row/column range its spans occupy. Only the layout functions that
/// actually place the spans can say this — before truncation and wrapping, a
/// section's position is not known.
struct PlacedSection {
    section: usize,
    row: usize,
    col: usize,
    width: usize,
}

fn status_section_width(s: &StatusSection) -> usize {
    s.1.iter().map(Span::width).sum()
}

/// The bar's inputs, assembled from the agent on screen.
///
/// Shared by the native bar and the status-line payload: a custom command must
/// describe the same session the built-in bar does, and two derivations of it
/// would drift. `session` is the (already display-truncated) name the bar
/// right-aligns; the payload ignores it in favour of the raw one.
pub(crate) fn status_inputs<'a>(app: &'a App, session: &'a str) -> hrdr_app::StatusInputs<'a> {
    // The bar describes **the agent you are looking at**. Model, provider, context
    // gauge and tokens all come off the active pane's state: a sub-agent on a
    // different provider fills a different window, and a bar that always reported
    // the main agent's figures was describing a conversation that wasn't on screen.
    // The cost is the exception: it is the session's (`frame_inputs`).
    let pane = app.panes.active_pane();
    hrdr_app::StatusInputs {
        dir: &app.dir,
        branch: app.branch.as_deref(),
        tokens_in: pane.state().usage.tokens_in,
        tokens_out: pane.state().usage.tokens_out,
        ctx_used: pane.state().usage.ctx_used(),
        context_window: pane.state().usage.context_window,
        // All of these belong to the agent being shown: together they set where
        // *its* gauge turns red, and a sub-agent on a 64k local model has its own
        // threshold.
        auto_compact_enabled: pane.auto_compact,
        compaction_reserved: pane.compaction_reserved,
        auto_compact_at: pane.auto_compact_at,
        provider: Some(pane.provider()),
        model: pane.model(),
        session: Some(session),
        sandbox: Some(hrdr_app::sandbox_label(pane.sandbox)),
        // A count of running detached commands only: sub-agents and crons have
        // their own panels, and this one is the way into the command list.
        background_running: app.running_background_commands(),
        // The effort in force: the agent's override, else the provider's
        // documented default — "Default" from the `/effort` picker must not
        // leave the bar without an effort section.
        effort: pane
            .effort
            .as_deref()
            .or_else(|| hrdr_app::default_effort(pane.provider())),
        // Its turn's time-to-first-token — every agent is clocked, so this is the
        // one on screen rather than the main agent's borrowed for it.
        ttft: pane.turn.ttft(),
        nerd_icons: app.icon_mode == hjkl_icons::IconMode::Nerd,
    }
}

/// Build the status bar's `(left, right)` sections from the shared content model
/// ([`hrdr_app::status_sections`] — the shared sections/priorities), mapping each
/// color role onto the terminal theme. The left side carries the
/// dir/branch/tokens/context/model chrome; the right side carries the session
/// name, laid out flush-right by [`draw_statusbar`]. The third element is the
/// left-side index of the running-command count section, when it exists at all,
/// so the drawn bar can publish a click rect for it.
fn build_status_sections(app: &App) -> (Vec<StatusSection>, Vec<StatusSection>, Option<usize>) {
    let t = &app.theme;
    // The session name is the session's, whichever agent is being viewed — it is
    // what the file on disk is called.
    let session = truncate_chars(&app.state().name, 28);
    let inputs = status_inputs(app, &session);
    let to_sections = |segs: Vec<hrdr_app::StatusSeg>| -> Vec<StatusSection> {
        segs.into_iter()
            .map(|seg| {
                let spans = seg
                    .runs
                    .into_iter()
                    .map(|run| Span::styled(run.text, status_role_style(run.role, t)))
                    .collect();
                (seg.priority, spans)
            })
            .collect()
    };
    let left_segs = hrdr_app::status_sections(&inputs);
    // Where the clickable count sits in the left group, before layout decides
    // whether truncation or wrapping keeps it (and where it lands).
    let background = left_segs.iter().position(|seg| {
        seg.runs
            .iter()
            .any(|run| run.role == hrdr_app::StatusRole::Background)
    });
    let mut left_sections = to_sections(left_segs);
    if let Some(badge) = app.focused_provider_usage_badge() {
        left_sections.push((3, vec![Span::styled(badge, Style::default().fg(t.accent2))]));
    }
    (
        left_sections,
        to_sections(hrdr_app::status_right_sections(&inputs)),
        background,
    )
}

/// Resolve a shared theme slot to this theme's concrete color.
fn slot_color(slot: hrdr_app::ThemeSlot, t: &Theme) -> Color {
    use hrdr_app::ThemeSlot;
    match slot {
        ThemeSlot::User => t.user,
        ThemeSlot::Assistant => t.assistant,
        ThemeSlot::Dim => t.dim,
        ThemeSlot::Warn => t.warn,
        ThemeSlot::Success => t.success,
        ThemeSlot::Error => t.error,
        ThemeSlot::Accent => t.accent,
        ThemeSlot::Accent2 => t.accent2,
    }
}

/// Terminal style for a shared status color role (semantics live in
/// [`hrdr_app::status_role_style`]; only slot → color is local).
fn status_role_style(role: hrdr_app::StatusRole, t: &Theme) -> Style {
    let spec = hrdr_app::status_role_style(role);
    let mut style = Style::default().fg(match spec.fg {
        Some(slot) => slot_color(slot, t),
        None => Color::Black, // inverted text over the bg slot
    });
    if let Some(bg) = spec.bg {
        style = style.bg(slot_color(bg, t));
    }
    if spec.bold {
        style = style.add_modifier(Modifier::BOLD);
    }
    style
}

/// Separator width: " │ ".
const STATUS_SEP_W: usize = 3;

/// Rows the status bar needs in wrap mode at `width`: each logical line's
/// rendered height, measured with the same wrapper [`render_block`] uses. A
/// line wider than the bar can wrap into more rows than its width alone
/// predicts — a break at whitespace can end a row early — so counting one row
/// per section under-sizes the block and clips the rows below it.
fn status_wrap_rows(sections: &[StatusSection], width: usize, t: &Theme) -> u16 {
    let width = width.max(1);
    let (lines, _) = status_wrap_lines(sections, width, t);
    lines
        .iter()
        .map(|line| wrap_spans(line.spans.clone(), width).len().max(1))
        .sum::<usize>()
        .max(1) as u16
}

/// Render the status bar into `area` according to the active mode (Truncate or
/// Wrap; None is handled by the caller not allocating a row). The `left`
/// sections flow from the left; the `right` sections (the session) sit flush
/// against the right edge.
///
/// `background` is the index (into `left`) of the running-command count section,
/// if it exists this frame. When the layout keeps it, its placed span range
/// becomes the clickable [`App::background_button`] — computed from the laid-out
/// spans, never from the pre-truncation sections, so a section dropped by
/// priority or pushed onto another wrap row gets no (or the right) rect.
fn draw_statusbar(
    f: &mut Frame,
    app: &mut App,
    area: Rect,
    left: &[StatusSection],
    right: &[StatusSection],
    background: Option<usize>,
) {
    // Publish the block rect so a mouse press here starts a select-to-copy
    // drag; everything else this function does with the app is a read. Inset to
    // the content band like every other surface, so a copy doesn't lead with
    // the padding.
    app.status_rect = content_rect(area);
    // Replaced below only if the count section survived layout.
    app.background_button = None;
    // A configured status-line command owns the row once it has something to
    // say: its spans are painted as they came, truncated to the row, with no hit
    // rects — the command decides what is drawn, so nothing here is clickable.
    // A command that has never produced a line but has failed paints the reason
    // in the native bar's place; a failure nothing reports is a command that
    // silently does nothing. Only a command that has not run yet leaves the
    // native bar up.
    let t = &app.theme;
    let width = area.width as usize;
    let inner = inner_width(width) as usize;
    if let Some(line) = app.status_line.line() {
        let spans = custom_status_spans(line, app.status_line.error(), inner, t.dim);
        // The same block chrome the native bar wears, so the row sits exactly
        // where it did and select-to-copy reads the painted cells.
        f.render_widget(
            Paragraph::new(render_block(
                vec![Line::from(spans)],
                width,
                Color::Reset,
                None,
            )),
            area,
        );
        return;
    }
    if let Some(reason) = app.status_line.error() {
        let spans = custom_status_spans(&[], Some(reason), inner, t.dim);
        f.render_widget(
            Paragraph::new(render_block(
                vec![Line::from(spans)],
                width,
                Color::Reset,
                None,
            )),
            area,
        );
        return;
    }
    // The embedded hudr bar: hrdr's default renderer, one row tall, painted with
    // hudr's own layout and theme. Its spans are cached against the payload, the
    // width and hrdr's `[hudr]` table, so a frame that changed nothing does not
    // re-render. No hit rects are published — the row is hudr's, and
    // select-to-copy reads the painted cells like any other block.
    if app.hudr_bar_active() {
        let (input, payload) = statusline::hudr_input(app);
        {
            let spans =
                app.hudr_bar
                    .line(&input, payload, inner as u16, app.hudr_overrides.as_ref());
            // Only the first rendered line is painted: the row is one row, and
            // hudr's default layout truncates to the width it was given.
            f.render_widget(
                Paragraph::new(render_block(
                    vec![Line::from(spans.to_vec())],
                    width,
                    Color::Reset,
                    None,
                )),
                area,
            );
        }
        // A `[hudr]` table hudr rejects is reported once; the bar it paints is
        // still the loaded config's.
        if let Some(notice) = app.hudr_bar.take_notice() {
            app.toasts.warn(notice);
        }
        return;
    }
    let (lines, placed) = match app.statusbar_mode {
        StatusBarMode::Wrap => {
            // Wrap has no right edge to pin to; pack both sides into the flow.
            let combined: Vec<StatusSection> = left.iter().chain(right).cloned().collect();
            status_wrap_lines(&combined, inner, t)
        }
        _ => {
            let (line, placed) = status_truncate_line_split(left, right, inner, t);
            (vec![line], placed)
        }
    };
    if let Some(section) = background
        && let Some(spot) = placed.iter().find(|spot| spot.section == section)
    {
        // The block's body is its two padding rows short of `area`. Wrap mode
        // clamps the bar's height, so a section that landed past the visible rows
        // is not on screen — publishing a rect there would point at whatever is
        // drawn on that row instead.
        let body_rows = area.height.saturating_sub(2) as usize;
        let w = spot.width.min(inner.saturating_sub(spot.col));
        if w > 0 && spot.row < body_rows {
            app.background_button = Some(HitRect {
                x: area.x + BLOCK_PAD_X as u16 + spot.col as u16,
                y: area.y + 1 + spot.row as u16,
                w: w as u16,
                h: 1,
            });
        }
    }
    // The same chrome a transcript block wears: two columns either side, a blank
    // row above and below. No background of its own, and no bar.
    f.render_widget(
        Paragraph::new(render_block(lines, width, Color::Reset, None)),
        area,
    );
}

/// One-row status bar with a left-flowing group and a right-aligned group: the
/// right sections are pinned to the right edge, the left sections truncate into
/// whatever width is left over.
fn status_truncate_line_split(
    left: &[StatusSection],
    right: &[StatusSection],
    width: usize,
    t: &Theme,
) -> (Line<'static>, Vec<PlacedSection>) {
    // Right group: joined verbatim (it's small — just the session).
    let mut right_spans: Vec<Span<'static>> = Vec::new();
    for (i, (_, ss)) in right.iter().enumerate() {
        if i > 0 {
            right_spans.push(Span::styled(" │ ", Style::default().fg(t.dim)));
        }
        right_spans.extend(ss.iter().cloned());
    }
    let right_w: usize = right_spans.iter().map(Span::width).sum();
    let gap = if right_w > 0 { 2 } else { 0 };

    let (left_line, placed) = status_truncate_line(left, width.saturating_sub(right_w + gap), t);
    let left_w: usize = left_line.spans.iter().map(Span::width).sum();

    let mut spans = left_line.spans;
    if right_w > 0 {
        let pad = width.saturating_sub(left_w + right_w).max(1);
        spans.push(Span::raw(" ".repeat(pad)));
        spans.extend(right_spans);
    }
    (Line::from(spans), placed)
}

/// One-row status bar that drops the least-important sections until it fits.
/// Returns the line and where each kept section's spans landed.
fn status_truncate_line(
    sections: &[StatusSection],
    width: usize,
    t: &Theme,
) -> (Line<'static>, Vec<PlacedSection>) {
    let widths: Vec<usize> = sections.iter().map(status_section_width).collect();
    let mut keep = vec![true; sections.len()];
    loop {
        let kept: Vec<usize> = (0..sections.len()).filter(|&i| keep[i]).collect();
        let total: usize = kept.iter().map(|&i| widths[i]).sum::<usize>()
            + STATUS_SEP_W * kept.len().saturating_sub(1);
        if total <= width || kept.len() <= 1 {
            break;
        }
        // Drop the kept section with the largest (priority, index): least
        // important first, and later-in-order to break ties (e.g. out before in).
        if let Some(&drop) = kept.iter().max_by_key(|&&i| (sections[i].0, i)) {
            keep[drop] = false;
        }
    }
    let truncated = keep.iter().any(|k| !k);
    let mut spans: Vec<Span> = Vec::new();
    let mut placed = Vec::new();
    let mut col = 0usize;
    let mut first = true;
    for (i, (_, ss)) in sections.iter().enumerate() {
        if !keep[i] {
            continue;
        }
        if !first {
            spans.push(Span::styled(" │ ", Style::default().fg(t.dim)));
            col += STATUS_SEP_W;
        }
        placed.push(PlacedSection {
            section: i,
            row: 0,
            col,
            width: widths[i],
        });
        spans.extend(ss.iter().cloned());
        col += widths[i];
        first = false;
    }
    if truncated {
        let used: usize = spans.iter().map(Span::width).sum();
        if used + 2 <= width {
            spans.push(Span::styled(" …", Style::default().fg(t.dim)));
        }
    }
    (Line::from(spans), placed)
}

/// Multi-row status bar that packs sections across rows so nothing is dropped.
/// Returns the lines and where each section's spans landed (row and column).
fn status_wrap_lines(
    sections: &[StatusSection],
    width: usize,
    t: &Theme,
) -> (Vec<Line<'static>>, Vec<PlacedSection>) {
    let width = width.max(1);
    let mut lines: Vec<Line> = Vec::new();
    let mut placed = Vec::new();
    let mut cur: Vec<Span> = Vec::new();
    let mut cur_w = 0usize;
    // First rendered row of the logical line `cur` is building. A line wider
    // than the bar wraps into as many rows as [`render_block`] produces for it,
    // so the next section starts below all of them.
    let mut row = 0usize;
    for (i, s) in sections.iter().enumerate() {
        let w = status_section_width(s);
        let needed = if cur.is_empty() { w } else { STATUS_SEP_W + w };
        if !cur.is_empty() && cur_w + needed > width {
            row += wrap_spans(cur.clone(), width).len().max(1);
            lines.push(Line::from(std::mem::take(&mut cur)));
            cur_w = 0;
        }
        if !cur.is_empty() {
            cur.push(Span::styled(" │ ", Style::default().fg(t.dim)));
            cur_w += STATUS_SEP_W;
        }
        placed.push(PlacedSection {
            section: i,
            row,
            col: cur_w,
            width: w,
        });
        cur.extend(s.1.iter().cloned());
        cur_w += w;
    }
    if !cur.is_empty() {
        lines.push(Line::from(cur));
    }
    if lines.is_empty() {
        lines.push(Line::from(""));
    }
    (lines, placed)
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

/// Cache key for an entry's rendered *body* — the markdown/tool render, before
/// the block chrome around it.
/// Fields: (content_fingerprint, render_width, verbose, full_reasoning,
/// entry_open).
type BodyKey = (u64, u16, bool, bool, bool);

/// Cache key for a finished *block* — the body plus the chrome that frames it,
/// which the body key can't see: the block kind, the timestamp/stats rows lent to
/// it by a following entry, and whether its bottom pad is dropped because the
/// block after it is untinted too.
type BlockKey = (BodyKey, u64);

/// Rows shared between the cache and the frames that paint them.
type Rows = Rc<Vec<Line<'static>>>;

/// A render cache: one slot per transcript entry, holding the key it was rendered
/// under and the rows it produced.
type SlotCache<K> = RefCell<HashMap<(u64, usize), (K, Rows)>>;

thread_local! {
    // Incremental syntect state: a streaming block's content grows every token,
    // so only pay for the new lines. (The rendered rows are cached per entry by
    // BLOCK_CACHE below.)
    static INC_HL: RefCell<hrdr_app::HighlightCache> = RefCell::new(hrdr_app::HighlightCache::new());
    // Both caches are keyed by *transcript index*, holding one slot per entry —
    // not by content, with the whole map dropped when it outgrows a cap. A cap is
    // what made a long session lurch: past it, every frame evicted the entries the
    // next frame needed, so a 2000-entry transcript re-rendered itself from scratch
    // ~8 times a second. One slot per entry can't thrash (the working set *is* the
    // transcript), and it can't grow without bound either. `clear_transcript_cache`
    // drops both when the indices themselves move (prune, resume, /clear).
    static BODY_CACHE: SlotCache<BodyKey> = RefCell::new(HashMap::new());
    static BLOCK_CACHE: SlotCache<BlockKey> = RefCell::new(HashMap::new());
    // The complete entry scan, keyed by every state input that determines its
    // owned descriptors. Dynamic clock and spinner values materialize later.
    static ASSEMBLY_CACHE: RefCell<Option<CachedAssembly>> = const { RefCell::new(None) };
    // Heights of the blocks that are rebuilt rather than cached (the header). Keyed
    // by the same block key, so a header whose *shape* changed — a model with a
    // longer name, an effort row appearing — is measured again rather than trusted.
    static LAZY_HEIGHTS: RefCell<HashMap<(u64, BlockKey), usize>> = RefCell::new(HashMap::new());
}

#[cfg(test)]
thread_local! {
    static TOOL_LINES_RENDERS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    // Counts each source transcript entry reached by `assemble_transcript`'s outer
    // scan, including entries it then skips because a recognized tool group owns
    // them. It measures entry-scan work, not rendered blocks.
    static ASSEMBLY_ENTRY_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn reset_tool_lines_renders() {
    TOOL_LINES_RENDERS.with(|renders| renders.set(0));
}

#[cfg(test)]
fn tool_lines_renders() -> usize {
    TOOL_LINES_RENDERS.with(std::cell::Cell::get)
}

#[cfg(test)]
fn reset_assembly_entry_visits() {
    ASSEMBLY_ENTRY_VISITS.with(|visits| visits.set(0));
}

#[cfg(test)]
fn assembly_entry_visits() -> usize {
    ASSEMBLY_ENTRY_VISITS.with(std::cell::Cell::get)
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
                .filter_map(|(style, piece)| {
                    let piece = piece.trim_end_matches(['\n', '\r']);
                    if piece.is_empty() {
                        return None;
                    }
                    // Tab-indented source is the common case here, and a raw
                    // `\t` renders as nothing — see `expand_tabs`.
                    let fg = Color::Rgb(style.foreground.r, style.foreground.g, style.foreground.b);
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

// ── Session header ─────────────────────────────────────────────────────────

/// Columns between the logo and the details column.
const HEADER_GAP: usize = 4;

/// Width of the details column's key field; values start after it, so they all
/// line up regardless of key length.
const DETAIL_KEY_W: usize = 9;

/// The cursor path the splash animation traces through `art`: every glyph cell,
/// column by column, so the highlight sweeps left-to-right across the letters.
///
/// Derived from the art rather than hand-listed (as `hjkl_splash::presets` does)
/// so changing the art can't silently desynchronise the two. Recomputed per
/// frame — it's a hundred-odd cells, and caching it globally would pin the first
/// art the process ever rendered.
fn logo_path(art: &str) -> Vec<(u8, u8, char)> {
    let rows: Vec<Vec<char>> = art.lines().map(|l| l.chars().collect()).collect();
    let cols = rows.iter().map(Vec::len).max().unwrap_or(0);
    let mut path = Vec::new();
    for col in 0..cols {
        for (row_idx, row) in rows.iter().enumerate() {
            match row.get(col) {
                Some(&ch) if !ch.is_whitespace() => path.push((row_idx as u8, col as u8, ch)),
                _ => {}
            }
        }
    }
    path
}

/// Rows and columns `art` occupies.
fn logo_size(art: &str) -> (u16, u16) {
    let rows = art.lines().count() as u16;
    let cols = art.lines().map(|l| l.chars().count()).max().unwrap_or(0) as u16;
    (rows, cols)
}

/// The session banner: the animated logo on the left, session details on the
/// right. `anchor` is the app's persistent animation clock — passing
/// `Instant::now()` here would re-anchor every frame and freeze the tick at 0.
/// One animation frame of `art`, as a styled grid.
///
/// Shared by the session header and the trust question so the same art animates
/// identically in both — they are seen seconds apart, and a second copy of this
/// mapping would drift.
///
/// `cells()` yields art first, then the trail (oldest → cursor), and later cells
/// overwrite earlier ones, so a plain grid write in iteration order gives the
/// same result the crate's own renderer produces.
pub(crate) fn splash_grid(
    art: &str,
    theme: &Theme,
    anchor: std::time::Instant,
) -> Vec<Vec<(char, Style)>> {
    use hjkl_splash::{CellKind, Layout, Rgb, Splash, default_trail_color};

    let (rows, cols) = logo_size(art);
    let path = logo_path(art);
    let splash = Splash::new(art, &path).with_anchor(anchor);
    let layout = Layout {
        origin_x: 0,
        origin_y: 0,
        rows,
        cols,
    };
    let blank = (' ', Style::default().fg(theme.dim));
    let mut grid = vec![vec![blank; cols as usize]; rows as usize];
    let rgb = |Rgb(r, g, b): Rgb| Color::Rgb(r, g, b);
    for cell in splash.cells(layout) {
        let (Some(row), true) = (grid.get_mut(cell.y as usize), cell.x < cols) else {
            continue;
        };
        let style = match cell.kind {
            CellKind::Art => Style::default().fg(theme.dim),
            CellKind::Trail { age } => Style::default().fg(rgb(default_trail_color(age))),
            CellKind::Cursor => Style::default().fg(theme.user).bold(),
        };
        row[cell.x as usize] = (cell.ch, style);
    }
    grid
}

/// [`splash_grid`] flattened to lines, for a screen with nothing beside the art.
pub(crate) fn splash_lines(
    art: &str,
    theme: &Theme,
    anchor: std::time::Instant,
) -> Vec<Line<'static>> {
    splash_grid(art, theme, anchor)
        .into_iter()
        .map(|row| {
            Line::from(
                row.into_iter()
                    .map(|(ch, style)| Span::styled(ch.to_string(), style))
                    .collect::<Vec<_>>(),
            )
        })
        .collect()
}

fn header_lines(app: &App, anchor: std::time::Instant, width: u16) -> Vec<Line<'static>> {
    let theme = &app.theme;
    let art = app.logo;
    let (_rows, cols) = logo_size(art);
    let grid = splash_grid(art, theme, anchor);

    // The details column, beside the logo. Every row is a `key value` pair on
    // the same two columns, so the values line up down the block.
    let key = Style::default().fg(theme.dim);
    let val = Style::default().fg(theme.assistant);
    let mut details: Vec<Vec<Span<'static>>> = Vec::new();
    let mut field = |name: &str, value: String, style: Style| {
        details.push(vec![
            Span::styled(format!("{name:<w$}", w = DETAIL_KEY_W), key),
            Span::styled(value, style),
        ]);
    };
    field(
        "version",
        env!("CARGO_PKG_VERSION").to_string(),
        Style::default().fg(theme.user).bold(),
    );
    // The header block describes the agent on screen, like the status bar.
    let pane = app.panes.active_pane();
    field("model", pane.model().to_string(), val);
    field("provider", pane.provider().to_string(), val);
    // The effort in force, exactly as the status bar shows it: the override,
    // else the provider's documented default.
    let effort = pane
        .effort
        .as_deref()
        .or_else(|| hrdr_app::default_effort(pane.provider()));
    if let Some(e) = effort {
        field("effort", e.to_string(), val);
    }
    field("cwd", app.dir.clone(), val);

    // Zip the two columns, padding the logo side to a fixed width so the
    // details always start at the same column.
    let logo_w = cols as usize + HEADER_GAP;
    let inner = inner_width(width as usize) as usize;
    (0..grid.len().max(details.len()))
        .map(|i| {
            let mut spans: Vec<Span<'static>> = Vec::new();
            let mut used = 0;
            if let Some(row) = grid.get(i) {
                for (ch, style) in row {
                    spans.push(Span::styled(ch.to_string(), *style));
                }
                used = cols as usize;
            }
            if let Some(detail) = details.get(i)
                && !detail.is_empty()
            {
                // Skip the details entirely on a viewport too narrow for them.
                if logo_w + 12 <= inner {
                    spans.push(Span::raw(" ".repeat(logo_w - used)));
                    spans.extend(detail.iter().cloned());
                }
            }
            Line::from(spans)
        })
        .collect()
}

// ── Block rendering ────────────────────────────────────────────────────────
//
// Every transcript entry is a *block*: a full-width rectangle on its own
// background with one column of padding on the left/right and one blank row
// above/below. `render_block` is the single code path all entry kinds go
// through, so a change to block chrome lands everywhere at once.

/// Columns of padding between a block's edge and its content, per side. The
/// vertical padding is one blank row above and below (see [`render_block`]).
pub(crate) const BLOCK_PAD_X: usize = 2;

/// The input pane wears the same horizontal padding as a transcript block.
const INPUT_PAD_X: usize = BLOCK_PAD_X;

/// The bar drawn down the left edge of the user's own surfaces.
pub(crate) const BORDER_BAR: &str = "┃";

/// The visual identity of a transcript block. `bg` is the only thing that
/// varies between kinds today; text styling is decided by each body builder.
#[derive(Clone, Copy, PartialEq, Eq)]
enum BlockKind {
    /// The session banner: animated logo + session details.
    Header,
    User,
    Assistant,
    Reasoning,
    Tool,
    /// Slash-command output and system notices (`/diff`, `/sessions`, …).
    Command,
    /// The per-turn stats line.
    Stats,
    /// A queued user message, awaiting its turn.
    Queued,
}

impl BlockKind {
    /// The bar drawn down the block's left edge, if any. Marks the surfaces that
    /// are the user's own: the prompt, and a prompt still queued.
    fn border(self, theme: &Theme) -> Option<Color> {
        matches!(self, BlockKind::User | BlockKind::Queued).then_some(theme.prompt_border)
    }

    /// The block's background. This is the override point: give a kind its own
    /// theme slot here and every line it renders picks it up.
    fn bg(self, theme: &Theme) -> Color {
        match self {
            // A tool call is something the user's turn set in motion, so it
            // sits on the prompt's background rather than a surface of its own.
            BlockKind::User | BlockKind::Queued | BlockKind::Tool => theme.user_bg,
            BlockKind::Command => theme.command_bg,
            // The banner, the model's output, and its thinking sit on the
            // terminal's own background — no override, so they read as the page.
            BlockKind::Header | BlockKind::Assistant | BlockKind::Reasoning => Color::Reset,
            BlockKind::Stats => theme.stats_bg,
        }
    }
}

/// Width available to a block's *content*, i.e. minus the horizontal padding.
pub(crate) fn inner_width(width: usize) -> u16 {
    width.saturating_sub(BLOCK_PAD_X * 2).max(1) as u16
}

/// Wrap `body` (built at [`inner_width`]) in the shared block chrome: a blank
/// padded row above and below, and one padded column either side, all filled
/// with `bg`. Empty bodies render nothing.
fn render_block(
    body: Vec<Line<'static>>,
    width: usize,
    bg: Color,
    border: Option<Color>,
) -> Vec<Line<'static>> {
    if body.is_empty() {
        return Vec::new();
    }
    let inner = inner_width(width) as usize;
    let mut out = Vec::with_capacity(body.len() + 2);
    out.push(pad_line(Vec::new(), width, bg, border));
    for mut line in body {
        // Body spans inherit the block's background unless they set their own
        // (a fenced code block inside a message keeps its distinct bg).
        for span in &mut line.spans {
            if span.style.bg.is_none() {
                span.style = span.style.bg(bg);
            }
        }
        // Wrap to the content width here rather than letting ratatui re-wrap the
        // padded line: its continuation rows would start at column 0, outside
        // the block's padding and background.
        for rows in wrap_spans(line.spans, inner) {
            out.push(pad_line(rows, width, bg, border));
        }
    }
    out.push(pad_line(Vec::new(), width, bg, border));
    out
}

/// The custom status line as the row paints it: the command's `line`, cut to
/// `inner` display columns, with a failure's marker given the columns it needs
/// before the line takes any.
///
/// The marker is appended to a line that may already fill the row, so truncating
/// afterwards would cut exactly the thing that has to be visible. An empty
/// `line` is a command that has never produced one, and then the marker is the
/// whole row.
fn custom_status_spans(
    line: &[Span<'static>],
    error: Option<&str>,
    inner: usize,
    dim: Color,
) -> Vec<Span<'static>> {
    let Some(reason) = error else {
        return truncate_spans(line.to_vec(), inner);
    };
    let marker = Span::styled(
        format!(" status line failed ({reason})"),
        Style::default().fg(dim),
    );
    let mut spans = truncate_spans(line.to_vec(), inner.saturating_sub(marker.width()));
    spans.push(marker);
    // A marker wider than the row is cut like any other over-long line.
    truncate_spans(spans, inner)
}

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

/// Wrap `spans` to `max_w` display columns, preferring to break at the last
/// whitespace on the row and falling back to a hard break for a single word
/// longer than the row. Each returned row is a fresh span vector carrying the
/// original styles.
fn wrap_spans(spans: Vec<Span<'static>>, max_w: usize) -> Vec<Vec<Span<'static>>> {
    let total: usize = spans.iter().map(Span::width).sum();
    if total <= max_w {
        return vec![spans];
    }
    // Flatten to styled characters — the only representation where a break can
    // land mid-span.
    let chars: Vec<(char, Style)> = spans
        .iter()
        .flat_map(|s| s.content.chars().map(move |c| (c, s.style)))
        .collect();

    let mut rows: Vec<Vec<Span<'static>>> = Vec::new();
    let mut start = 0;
    while start < chars.len() {
        // Advance by display columns, not chars: a CJK glyph is two columns
        // wide, and overshooting would push the row past the block's padding.
        let mut end = start;
        let mut used = 0usize;
        while end < chars.len() {
            let cw = UnicodeWidthChar::width(chars[end].0).unwrap_or(0);
            if used + cw > max_w {
                break;
            }
            used += cw;
            end += 1;
        }
        // A single glyph wider than the row would loop forever otherwise.
        if end == start {
            end += 1;
        }
        if end < chars.len() {
            // Break after the last space that fits, when there is one.
            if let Some(pos) = chars[start..end]
                .iter()
                .rposition(|(c, _)| c.is_whitespace())
            {
                end = start + pos + 1;
            }
        }
        rows.push(spans_from_chars(&chars[start..end]));
        start = end;
    }
    rows
}

/// Rebuild spans from styled characters, coalescing runs that share a style.
fn spans_from_chars(chars: &[(char, Style)]) -> Vec<Span<'static>> {
    let mut out: Vec<Span<'static>> = Vec::new();
    for &(c, style) in chars {
        match out.last_mut() {
            Some(last) if last.style == style => last.content.to_mut().push(c),
            _ => out.push(Span::styled(c.to_string(), style)),
        }
    }
    out
}

/// Pad a line of spans to full `width` with `bg`-coloured spaces: `BLOCK_PAD_X`
/// leading columns, then a right fill. When `border` is set, the first of those
/// columns is a [`BORDER_BAR`] in that color, so the bar runs the block's whole
/// height — padding rows included.
fn pad_line(
    mut spans: Vec<Span<'static>>,
    width: usize,
    bg: Color,
    border: Option<Color>,
) -> Line<'static> {
    let bg_only = Style::default().bg(bg);
    match border {
        Some(fg) => {
            spans.insert(0, Span::styled(" ".repeat(BLOCK_PAD_X - 1), bg_only));
            spans.insert(0, Span::styled(BORDER_BAR, Style::default().fg(fg).bg(bg)));
        }
        None => spans.insert(0, Span::styled(" ".repeat(BLOCK_PAD_X), bg_only)),
    }
    let used: usize = spans.iter().map(Span::width).sum();
    if used < width {
        spans.push(Span::styled(" ".repeat(width - used), bg_only));
    }
    Line::from(spans)
}

/// Compute a stable fingerprint for the content-dependent parts of a transcript
/// entry. Only the parts that affect the visual output are hashed; the
/// timestamp meta line (which changes on /timestamps) is rendered separately and
/// is intentionally excluded so timestamp-only frames still get cache hits.
///
/// Uses the precomputed [`Entry::content_hash`] for most entry types; a Tool
/// entry's body is the same whether it is grouped or expanded (the group's
/// `expand_all` flag decides whether the call is hidden behind the summary, not
/// how its own block renders), so the plain content hash suffices.
fn entry_content_hash(entry: &Entry) -> u64 {
    match &entry.kind {
        // The header animates and reads live session state; it is never cached.
        EntryKind::Header => 0,
        _ => entry.content_hash,
    }
}

/// Clear the thread-local transcript render caches. Call after mutating the
/// transcript vector (prune, clear, truncate) so stale entry indices — which are
/// what both caches are keyed by — don't serve one entry's rows for another.
pub(crate) fn clear_transcript_cache() {
    BODY_CACHE.with(|c| c.borrow_mut().clear());
    BLOCK_CACHE.with(|c| c.borrow_mut().clear());
    ASSEMBLY_CACHE.with(|c| *c.borrow_mut() = None);
    LAZY_HEIGHTS.with(|c| c.borrow_mut().clear());
}

/// What the session header *shows* — everything but the animation, which changes
/// every frame and changes nothing about the header's shape.
fn header_hash(app: &App) -> u64 {
    let mut h = DefaultHasher::new();
    let pane = app.panes.active_pane();
    pane.model().hash(&mut h);
    pane.provider().hash(&mut h);
    pane.effort.hash(&mut h);
    app.dir.hash(&mut h);
    app.logo.hash(&mut h);
    h.finish()
}

/// The rows cached in `cache` for entry `idx` when `key` still matches the
/// slot, otherwise `render()`'s, stored under `key` for the next frame.
fn cached<K: PartialEq>(
    cache: &'static std::thread::LocalKey<SlotCache<K>>,
    cache_id: u64,
    idx: usize,
    key: K,
    render: impl FnOnce() -> Rows,
) -> Rows {
    let slot = (cache_id, idx);
    if let Some(hit) = cache.with(|c| {
        c.borrow()
            .get(&slot)
            .filter(|(k, _)| *k == key)
            .map(|(_, rows)| Rc::clone(rows))
    }) {
        return hit;
    }
    let rows = render();
    cache.with(|c| c.borrow_mut().insert(slot, (key, Rc::clone(&rows))));
    rows
}

/// The rendered body of entry `idx`, from [`BODY_CACHE`] when `key` still
/// matches the slot, otherwise from `render()`.
///
/// Shared by [`Rc`]: an unchanged entry costs a refcount bump per frame, not a
/// copy of every [`Span`] in it.
fn cached_body<F>(cache_id: u64, idx: usize, key: BodyKey, render: F) -> Rows
where
    F: FnOnce() -> Vec<Line<'static>>,
{
    cached(&BODY_CACHE, cache_id, idx, key, || Rc::new(render()))
}

/// The finished rows of entry `idx`'s block, from [`BLOCK_CACHE`] when `key`
/// still matches, otherwise from `render()`.
fn cached_block<F>(cache_id: u64, idx: usize, key: BlockKey, render: F) -> Rows
where
    F: FnOnce() -> Rows,
{
    cached(&BLOCK_CACHE, cache_id, idx, key, render)
}

/// How tall the block under `key` came out the last time it was built, for the
/// blocks whose *rows* can't be cached but whose height doesn't change: the
/// animated header. Knowing the height is enough to place the viewport, and a
/// viewport that doesn't reach the block never builds it.
fn lazy_height(cache_id: u64, key: BlockKey) -> Option<usize> {
    LAZY_HEIGHTS.with(|c| c.borrow().get(&(cache_id, key)).copied())
}

fn remember_lazy_height(cache_id: u64, key: BlockKey, height: usize) {
    LAZY_HEIGHTS.with(|c| c.borrow_mut().insert((cache_id, key), height));
}

/// The identity of the rows cached for entry `idx`, or `None` if it has no slot.
/// A frame that reuses a block returns the same pointer; a frame that re-rendered
/// it returns a different one. Used by
/// `an_unchanged_block_is_reused_not_rerendered` to hold the invariant that keeps
/// a long transcript's frame cost flat.
#[cfg(test)]
pub(crate) fn block_cache_ptr(cache_id: u64, idx: usize) -> Option<usize> {
    BLOCK_CACHE.with(|c| {
        c.borrow()
            .get(&(cache_id, idx))
            .map(|(_, rows)| Rc::as_ptr(rows) as usize)
    })
}

/// Fingerprint the parts of a block that its body key can't see: the kind (which
/// picks the background and border), the rows lent to it by a following entry (a
/// stats line), and whether its bottom pad is dropped.
fn chrome_hash(kind: BlockKind, lent: &[Lent], drop_bottom: bool) -> u64 {
    let mut h = DefaultHasher::new();
    (kind as u8).hash(&mut h);
    drop_bottom.hash(&mut h);
    lent.len().hash(&mut h);
    for l in lent {
        // Scalars only — never the rendered text. This runs for every entry on
        // every frame, and hashing the rows would put the transcript's *bytes* back
        // in the frame's path, which is the cost this design exists to avoid.
        match l {
            Lent::Stats(key, _) => (0u8, key).hash(&mut h),
        }
    }
    h.finish()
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
    /// Transcript index, when this chunk is a tool call (for click-to-toggle).
    tool_idx: Option<usize>,
    /// What a click on one of this chunk's *body* rows does, by row index
    /// (0 = the first row inside the block's padding). Only the live panels use
    /// this — they ride in the transcript, so their click targets scroll like
    /// everything else.
    row_hits: Vec<(usize, RowHit)>,
}

impl<'a> Chunk<'a> {
    /// A chunk with nothing clickable in it — every block but the live panels.
    fn plain(rows: ChunkRows<'a>, tool_idx: Option<usize>) -> Self {
        Self {
            rows,
            logo: false,
            tool_idx,
            row_hits: Vec::new(),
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
    /// The panel's `… N more` row: open the full `/background` list.
    BackgroundList,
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
/// and wrapped static rows.
fn animated_tool_rows(rows: &Rows, mark: &str) -> Rows {
    let mut rows = (**rows).clone();
    if let Some(header) = rows.get_mut(1)
        && let Some(marker) = header.spans.iter_mut().find_map(|span| {
            spinner_marker_has_space(span.content.as_ref()).map(|space| (span, space))
        })
        && let Some(index) = SPINNER.iter().position(|&spinner| spinner == mark)
    {
        marker.0.content = if marker.1 {
            SPINNER_PADDED[index]
        } else {
            SPINNER[index]
        }
        .into();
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

/// Rows a *following* entry lends to the block above it, because it has no block
/// of its own: the stats line that closes the turn.
#[derive(Clone)]
enum Lent {
    /// Already rendered and cached under its own entry's body key — which is what
    /// the block hashes, rather than walking the rows.
    Stats(BodyKey, Rows),
}

/// A block whose parts are gathered but which is not yet rendered. Held for one
/// iteration so the block after it can say whether the two need a separator
/// between them.
#[derive(Clone)]
struct PendingBlock {
    /// Transcript index — the cache slot this block owns.
    idx: usize,
    kind: BlockKind,
    /// The entry's own content.
    body: BodySource,
    /// What a following entry lent this block. Sits below the body.
    lent: Vec<Lent>,
    /// The body's cache key, extended with the chrome hash to key the block.
    body_key: BodyKey,
    tool_idx: Option<usize>,
    /// How many numbered messages start at this block. Usually 1 (or 0 for blocks
    /// that aren't messages); a block carrying a lent assistant label counts that
    /// message too.
    msgs: usize,
}

/// A dynamic body resolved from the active transcript when the frame paints it.
#[derive(Clone)]
enum DynamicBody {
    Header {
        entry_idx: usize,
        entry_id: EntryId,
    },
    Reasoning {
        entry_idx: usize,
        entry_id: EntryId,
        open: bool,
    },
    ToolGroup {
        entry_idx: usize,
        entry_id: EntryId,
        sections: Rc<Vec<String>>,
        running: bool,
        all_ok: bool,
    },
}

impl DynamicBody {
    fn matches(&self, app: &App) -> bool {
        let transcript = app.panes.active_transcript();
        match self {
            Self::Header {
                entry_idx,
                entry_id,
            } => matches!(
                transcript.get(*entry_idx),
                Some(entry)
                    if entry.id() == *entry_id && matches!(entry.kind, EntryKind::Header)
            ),
            Self::Reasoning {
                entry_idx,
                entry_id,
                ..
            } => matches!(
                transcript.get(*entry_idx),
                Some(entry)
                    if entry.id() == *entry_id
                        && matches!(entry.kind, EntryKind::Reasoning { .. })
            ),
            Self::ToolGroup {
                entry_idx,
                entry_id,
                ..
            } => matches!(
                transcript.get(*entry_idx),
                Some(entry)
                    if entry.id() == *entry_id
                        && matches!(entry.kind, EntryKind::Tool { .. })
            ),
        }
    }
}

/// Where a block's body comes from.
#[derive(Clone)]
enum BodySource {
    /// Rendered and shared with [`BODY_CACHE`] — every entry but the header.
    Cached(Rows),
    /// A running tool's cached static rows; materialization supplies its spinner.
    CachedAnimated { rows: Rows },
    /// Rebuilt on demand from an owned descriptor. Nothing here borrows the app
    /// or transcript, so assembly can outlive this frame.
    Dynamic(DynamicBody),
}

impl PendingBlock {
    /// Take what a following entry lends.
    fn lend(&mut self, rows: Lent) {
        self.lent.push(rows);
    }
}

/// An owned block plus the already-decided relationship to its follower.
/// Assembly never builds frame-borrowed chunks or lazy closures.
#[derive(Clone)]
struct FinalizedBlock {
    block: PendingBlock,
    next_bg: Option<Color>,
}

/// The owned result of scanning transcript entries before frame-local rendering.
struct TranscriptAssembly {
    blocks: Vec<FinalizedBlock>,
    /// Empty assistant messages that had no pending block attach to the chunk
    /// position before this finalized block.
    leading_msgs: Vec<(usize, usize)>,
    panel_above: Option<Color>,
}

struct CachedAssembly {
    key: AssemblyKey,
    observed_revision: u64,
    assembly: Rc<TranscriptAssembly>,
}

type AssemblyPrefix = (usize, Vec<FinalizedBlock>, Vec<(usize, usize)>);

/// Inputs that determine an assembled transcript before dynamic frame state is
/// materialized. Theme changes clear the cache globally.
#[derive(Clone, Copy, PartialEq, Eq)]
struct AssemblyKey {
    render_cache_id: u64,
    pane_id: hrdr_app::PaneId,
    transcript_view_revision: u64,
    header_hash: u64,
    tool_groups_len: usize,
    open_entries_len: usize,
    width: u16,
    verbose: bool,
    thinking: bool,
    queued: bool,
}

fn finalize_block(
    blocks: &mut Vec<FinalizedBlock>,
    pending: Option<PendingBlock>,
    next_bg: Option<Color>,
) {
    if let Some(block) = pending {
        blocks.push(FinalizedBlock { block, next_bg });
    }
}

/// Resolve an owned dynamic descriptor against the current transcript. An index
/// reused for another entry must not paint that entry's content.
fn materialize_dynamic_body(
    body: &DynamicBody,
    app: &App,
    width: u16,
    inner: u16,
    now: jiff::Timestamp,
    frame: &'static str,
) -> Vec<Line<'static>> {
    if !body.matches(app) {
        return Vec::new();
    }
    let transcript = app.panes.active_transcript();
    match body {
        DynamicBody::Header {
            entry_idx,
            entry_id,
        } if matches!(transcript.get(*entry_idx), Some(entry) if entry.id() == *entry_id && matches!(entry.kind, EntryKind::Header)) => {
            header_lines(app, app.header_anchor, width)
        }
        DynamicBody::Reasoning {
            entry_idx,
            entry_id,
            open,
        } => {
            let Some(entry) = transcript.get(*entry_idx) else {
                return Vec::new();
            };
            if entry.id() != *entry_id {
                return Vec::new();
            }
            let EntryKind::Reasoning { text, took_ms } = &entry.kind else {
                return Vec::new();
            };
            if *open {
                markdown_lines(
                    text,
                    &app.theme.md_theme_dim(),
                    BlockKind::Reasoning.bg(&app.theme),
                    inner,
                )
            } else {
                thinking_summary_lines(entry, *took_ms, now, frame, &app.theme, inner)
            }
        }
        DynamicBody::ToolGroup {
            entry_idx,
            entry_id,
            sections,
            running,
            all_ok,
        } if matches!(transcript.get(*entry_idx), Some(entry) if entry.id() == *entry_id && matches!(entry.kind, EntryKind::Tool { .. })) =>
        {
            let (mark, color) = if *running {
                (frame, app.theme.warn)
            } else if *all_ok {
                ("✓", app.theme.success)
            } else {
                ("✗", app.theme.error)
            };
            let dim = Style::default().fg(app.theme.dim);
            pack_loader_segments(sections, usize::from(inner))
                .into_iter()
                .enumerate()
                .map(|(i, text)| {
                    let mut spans = Vec::new();
                    if i == 0 {
                        spans.push(Span::styled(format!("{mark} "), Style::default().fg(color)));
                    }
                    spans.push(Span::styled(text, dim));
                    Line::from(spans)
                })
                .collect()
        }
        DynamicBody::Header { .. } | DynamicBody::ToolGroup { .. } => Vec::new(),
    }
}

/// Frame-local inputs needed to materialize an owned dynamic body.
#[derive(Clone, Copy)]
struct DynamicFrame<'a> {
    app: Option<&'a App>,
    now: jiff::Timestamp,
    spinner: &'static str,
}

/// Paint a held block, recording where its messages start and (for a tool call)
/// the row span a click can hit.
///
/// `next_bg` is the background of the block that follows, if any. Every block
/// carries a blank padded row above and below, so the gap between two blocks is
/// tuned by what sits on either side:
///
/// * **tinted → tinted** — those pads carry their backgrounds, so a prompt and
///   the tool call it triggered (or two tool calls) would merge into one slab.
///   A separator row is added between them.
/// * **untinted → untinted** — both pads are plain blank rows, and two of them
///   is one too many between the model's thought and its output. One is dropped.
/// * **mixed** — the two pads already read as a single gap. Left alone.
/// * **anything → nothing** — the last block gets no separator of its own; the
///   layout keeps a blank row between the transcript and the input pane below.
fn flush<'a>(
    chunks: &mut Vec<Chunk<'a>>,
    msg_at: &mut Vec<usize>,
    pending: Option<PendingBlock>,
    next_bg: Option<Color>,
    width: usize,
    theme: &Theme,
    frame_context: DynamicFrame<'a>,
) {
    let Some(block) = pending else { return };
    let (idx, msgs, tool_idx) = (block.idx, block.msgs, block.tool_idx);
    let animated = matches!(block.body, BodySource::Dynamic(_));
    let dynamic_valid = match (&block.body, frame_context.app) {
        (BodySource::Dynamic(dynamic), Some(app)) => dynamic.matches(app),
        (BodySource::Dynamic(_), None) => false,
        (BodySource::Cached(_) | BodySource::CachedAnimated { .. }, _) => true,
    };
    let animated_mark = match &block.body {
        BodySource::CachedAnimated { .. } => Some(frame_context.spinner),
        BodySource::Cached(_) | BodySource::Dynamic(_) => None,
    };
    let bg = block.kind.bg(theme);
    let border = block.kind.border(theme);
    let untinted = bg == Color::Reset;
    let next_untinted = next_bg.map(|n| n == Color::Reset);
    // Drop this block's bottom pad; the next block's top pad is the gap.
    let drop_bottom = untinted && next_untinted == Some(true);
    // Two tinted blocks would merge into one slab; give them a separator row.
    let separate = !untinted && next_untinted == Some(false);

    let key = (
        block.body_key,
        chrome_hash(block.kind, &block.lent, drop_bottom),
    );
    // Lay the block out: the body, then whatever a following entry lent it —
    // all through the one `render_block` call, so no entry paints its own
    // chrome.
    let render = move || -> Rows {
        let mut body: Vec<Line<'static>> = Vec::with_capacity(8);
        match &block.body {
            BodySource::Cached(rows) | BodySource::CachedAnimated { rows, .. } => {
                body.extend(rows.iter().cloned())
            }
            BodySource::Dynamic(dynamic) => {
                if let Some(app) = frame_context.app {
                    body.extend(materialize_dynamic_body(
                        dynamic,
                        app,
                        width as u16,
                        inner_width(width),
                        frame_context.now,
                        frame_context.spinner,
                    ));
                }
            }
        }
        for lent in &block.lent {
            // The stats line sits a blank row below the turn it closes.
            let Lent::Stats(_, rows) = lent;
            body.push(Line::raw(""));
            body.extend(rows.iter().cloned());
        }
        let mut rows = render_block(body, width, bg, border);
        if drop_bottom {
            rows.pop();
        }
        Rc::new(rows)
    };

    let cache_id = frame_context.app.map_or(0, |app| app.render_cache_id);
    let rows = if animated {
        // A stale descriptor cannot use the old measured height: its empty
        // fail-safe rows must remain consistent with the height reported to
        // viewport and hit-test calculations.
        if !dynamic_valid {
            ChunkRows::Ready(render())
        } else {
            // The header: its rows animate, its height does not. Once we know how
            // tall it is, a frame that doesn't show it doesn't build it.
            match lazy_height(cache_id, key) {
                Some(height) => ChunkRows::Lazy {
                    height,
                    build: Box::new(render),
                },
                None => {
                    let rows = render();
                    remember_lazy_height(cache_id, key, rows.len());
                    ChunkRows::Ready(rows)
                }
            }
        }
    } else {
        let rows = cached_block(cache_id, idx, key, render);
        match animated_mark {
            Some(mark) => ChunkRows::AnimatedChrome { rows, mark },
            None => ChunkRows::Ready(rows),
        }
    };

    for _ in 0..msgs {
        msg_at.push(chunks.len());
    }
    chunks.push(Chunk {
        rows,
        logo: block.kind == BlockKind::Header && dynamic_valid,
        tool_idx,
        row_hits: Vec::new(),
    });
    if separate {
        chunks.push(separator());
    }
}

/// A one-row gap between two blocks. Its `Rc` is cloned, not rebuilt: the row is
/// the same blank line every time.
fn separator<'a>() -> Chunk<'a> {
    thread_local! {
        static SEP: Rc<Vec<Line<'static>>> = Rc::new(vec![Line::raw("")]);
    }
    Chunk::plain(ChunkRows::Ready(SEP.with(Rc::clone)), None)
}

/// Returns the transcript as a list of rendered blocks, plus the chunk each
/// 1-based user/assistant message starts at (for `/goto`), and the background
/// of the last chunk — what the live panels will sit off (see
/// [`live_panel_chunks`]).
///
/// Nothing here is laid out against the viewport: a chunk's rows are already
/// wrapped and padded, so the caller places the viewport by counting them. Blocks
/// whose entry has not changed come straight out of [`BLOCK_CACHE`] as an `Rc`,
/// which is what keeps a frame's cost proportional to what *changed* rather than
/// to the length of the session.
fn assemble_transcript(
    app: &App,
    width: u16,
    queued: bool,
    start: usize,
    mut blocks: Vec<FinalizedBlock>,
    mut leading_msgs: Vec<(usize, usize)>,
) -> TranscriptAssembly {
    let theme = &app.theme;
    let md_theme = theme.md_theme();
    // Block width and the width its content is laid out at (minus padding).
    let w = width as usize;
    let inner = inner_width(w);
    let mut pending: Option<PendingBlock> = None;
    let transcript = app.panes.active_transcript();
    // Members of a tool group fold into its summary chunk — running calls
    // included; they only appear as child items when the group is expanded (a
    // streaming call expands mid-flight by expanding the group). The span also
    // covers the invisible entries between the calls (a tool-only turn's empty
    // assistant label, an empty thinking block), so a new tool call that lands
    // after them merges into the same group instead of opening a new one.
    // `group_members_end` is one past the group when one is in progress.
    let mut group_members_end: Option<usize> = None;
    for (i, entry) in transcript.iter().enumerate().skip(start) {
        #[cfg(test)]
        ASSEMBLY_ENTRY_VISITS.with(|visits| visits.set(visits.get() + 1));
        if group_members_end.is_some_and(|end| i >= end) {
            group_members_end = None;
        }
        if group_members_end.is_some_and(|end| i < end) {
            continue;
        }
        // Tool groups: collapsible calls — everything but `edit`/`replace`,
        // which always render and never group — collapse behind one
        // `{mark} ran 2 commands · read 1 file` summary line, even for a group
        // of one. The summary renders as its own block on the page, like a
        // thought or the model's output, and clicking it toggles the calls'
        // visibility: expanded, every call renders below it as an ordinary
        // tool block — the same path every tool call uses — and a collapsed
        // group shows only the summary, even while a call runs (the live
        // preview is `/verbose` territory). Only an `edit`/`replace` or a
        // visible entry (a user prompt, rendered text or reasoning, stats, a
        // notice) breaks a run —
        // so tool calls that stream in after an invisible turn marker merge
        // into the group that is already open.
        if is_groupable_tool(&entry.kind) {
            let head = i == 0 || !is_groupable_tool(&transcript[i - 1].kind);
            if head {
                let end = tool_group_end(transcript, i);
                let expanded = app.verbose || app.active_tool_group_is_open(entry.id());
                let tool_bg = BlockKind::Tool.bg(theme);
                // Absorbed empty-assistant turns still count as messages (for
                // `/find` jumps to them), landing on the summary block.
                let mut absorbed = 0usize;
                for e in &transcript[i..end] {
                    if let EntryKind::Assistant(text) = &e.kind
                        && text.trim().is_empty()
                    {
                        absorbed += 1;
                    }
                }
                finalize_block(
                    &mut blocks,
                    pending.take(),
                    Some(Color::Reset), // the summary reads on the page
                );
                // The summary block opens the group; the visible calls follow
                // it as their own blocks.
                let members = &transcript[i..end];
                pending = Some(tool_group_summary_block(app, members, i, w));
                // Which calls are visible: every call when expanded; otherwise
                // none — a collapsed group renders only its summary, even while
                // a call runs (no live preview outside `/verbose`).
                let visible: Vec<usize> = if expanded {
                    members
                        .iter()
                        .enumerate()
                        .filter(|(_, m)| is_groupable_tool(&m.kind))
                        .map(|(j, _)| i + j)
                        .collect()
                } else {
                    Vec::new()
                };
                let no_visible = visible.is_empty();
                if let Some(summary) = pending.as_mut() {
                    summary.msgs = absorbed;
                }
                for j in visible {
                    finalize_block(&mut blocks, pending.take(), Some(tool_bg));
                    pending = Some(tool_call_block(app, &transcript[j], j, w));
                }
                if no_visible {
                    // No calls visible: flush the summary so the absorbed
                    // turns have a chunk to land on; its follower decides its
                    // bottom padding — asked the same way the renderer asks
                    // everywhere (the follower's block background), so a
                    // tinted follower (a notice, another user prompt) keeps
                    // the plain blank above it.
                    let follower_bg = transcript
                        .get(end)
                        .map(|e| entry_block_kind(&e.kind).bg(theme));
                    finalize_block(&mut blocks, pending.take(), follower_bg);
                }
                group_members_end = Some(end);
                continue;
            }
        }
        // Body cache key shared by all arms (Reasoning skip happens before this).
        // The header has no content of its own to hash — it reads live session
        // state — so it hashes what it *displays*. Its rows are never cached, but
        // its height is, and a header that grew a row (an effort field appearing, a
        // longer model name wrapping) has to be measured again.
        let base_hash = match entry.kind {
            EntryKind::Header => header_hash(app),
            _ => entry_content_hash(entry),
        };
        // A hidden thought the reader opened (`open_entries`) renders its full
        // block — the same rows `/thinking on` shows — so its lazy-height slot
        // must not collide with the collapsed summary's. The `full_reasoning`
        // key element doubles as "this reasoning block renders in full":
        // `thinking` covers every block at once, `reasoning_open` one at a
        // time. `entry_open` carries a described shell call's opened command
        // into the key too, so toggling it cannot reuse a stale body.
        let entry_open = app.open_entries.contains(&entry.id());
        let reasoning_open = matches!(
            &entry.kind,
            EntryKind::Reasoning { .. } if !app.thinking && entry_open
        );
        // A hidden thought is always clickable — collapsed, clicking it opens
        // the block; open, clicking it folds it back.
        let thinking_hidden = matches!(&entry.kind, EntryKind::Reasoning { .. } if !app.thinking);
        let ck: BodyKey = (
            base_hash,
            width,
            app.verbose,
            app.thinking || reasoning_open,
            entry_open,
        );
        // Every arm produces (kind, header rows, cached body rows) and is then
        // funneled through the one `render_block` call below — no entry paints
        // its own chrome.
        // Numbered messages starting at the block this entry produces.
        let mut msg_here = 0usize;
        let (kind, body) = match &entry.kind {
            // Rebuilt every frame it is *seen*: the logo animation advances with
            // the wall clock, and the details mirror the live model/provider. A
            // frame that has scrolled past it doesn't build it at all.
            EntryKind::Header => (
                BlockKind::Header,
                BodySource::Dynamic(DynamicBody::Header {
                    entry_idx: i,
                    entry_id: entry.id(),
                }),
            ),
            // An assistant turn that only called tools has no text, so it gets no
            // block of its own; it still counts as a message for `/find` jumps.
            EntryKind::Assistant(text) if text.trim().is_empty() => {
                if let Some(block) = pending.as_mut() {
                    block.msgs += 1;
                } else {
                    // Nothing to append to (it opens the transcript): the
                    // message keeps no jump point.
                    leading_msgs.push((blocks.len(), 1));
                }
                continue;
            }
            // A thinking block with no thought in it renders nothing at all.
            EntryKind::Reasoning { text, .. } if text.trim().is_empty() => continue,
            // A user prompt renders exactly like the model's output — same
            // markdown, same colors. Only the block's background differs.
            EntryKind::User(text) => {
                msg_here += 1;
                let body = cached_body(app.render_cache_id, i, ck, || {
                    markdown_lines(text, &md_theme, BlockKind::User.bg(theme), inner)
                });
                (BlockKind::User, BodySource::Cached(body))
            }
            // Assistant text is rendered as markdown (headings, lists, emphasis,
            // inline/code spans) via hjkl-markdown; fenced code blocks are pulled
            // out and syntax-highlighted with syntect.
            EntryKind::Assistant(text) => {
                msg_here += 1;
                let body = cached_body(app.render_cache_id, i, ck, || {
                    markdown_lines(text, &md_theme, BlockKind::Assistant.bg(theme), inner)
                });
                (BlockKind::Assistant, BodySource::Cached(body))
            }
            // Hidden when `/thinking` is off (the default): the thought folds behind a
            // one-line summary — `{mark} Thinking for 12s` while it streams,
            // `{mark} Thought for 1m 32s` once it settles — with the
            // same spinner/check marks a tool group's summary uses. A click on
            // it opens the full thought (see `open_entries`). The body is
            // Animated because the mark and the clock tick every frame, but
            // its height is stable at any width, so `lazy_height` still places
            // the viewport without building the block it can't see.
            EntryKind::Reasoning { .. } if !app.thinking => (
                BlockKind::Reasoning,
                BodySource::Dynamic(DynamicBody::Reasoning {
                    entry_idx: i,
                    entry_id: entry.id(),
                    open: reasoning_open,
                }),
            ),
            // No `⠹ Thinking` / `Thought: 1.2s` label: the dimmer text already
            // says it's the model thinking, and the loader above the input shows
            // that a turn is running. (`took_ms` is still recorded — it's the
            // only trace of how long the model thought.)
            EntryKind::Reasoning { text, .. } => {
                // Same markdown pipeline as assistant, in the same colors —
                // only dimmer, so thoughts read as a quieter version of output.
                let body = cached_body(app.render_cache_id, i, ck, || {
                    markdown_lines(
                        text,
                        &theme.md_theme_dim(),
                        BlockKind::Reasoning.bg(theme),
                        inner,
                    )
                });
                (BlockKind::Reasoning, BodySource::Cached(body))
            }
            EntryKind::Tool {
                name,
                args,
                result,
                ok,
                done,
                ..
            } => {
                let body = cached_body(app.render_cache_id, i, ck, || {
                    tool_lines(
                        theme,
                        app.unix_style_paths(),
                        name,
                        args,
                        result,
                        ToolState {
                            ok: *ok,
                            done: *done,
                            frame: SPINNER[0],
                            // `/verbose` shows everything, a described shell
                            // call's raw command included; otherwise its own
                            // fold decides.
                            detail_open: app.verbose || entry_open,
                        },
                        inner as usize,
                    )
                });
                let body = if *done {
                    BodySource::Cached(body)
                } else {
                    BodySource::CachedAnimated { rows: body }
                };
                (BlockKind::Tool, body)
            }
            // Slash-command output and status notices read like assistant output
            // — same markdown, same colors, no dimming — on their own background.
            EntryKind::System(text) | EntryKind::Notice(text) => {
                let body = cached_body(app.render_cache_id, i, ck, || {
                    markdown_lines(text, &md_theme, BlockKind::Command.bg(theme), inner)
                });
                (BlockKind::Command, BodySource::Cached(body))
            }
            // The per-turn stats line belongs to the turn that just ended, so it
            // closes that turn's block rather than opening one of its own.
            EntryKind::Stats(text) => {
                let body = cached_body(app.render_cache_id, i, ck, || {
                    text_lines(text, Style::default().fg(theme.dim))
                });
                match pending.as_mut() {
                    Some(block) => {
                        block.lend(Lent::Stats(ck, body));
                        continue;
                    }
                    // Nothing to attach to (it opens the transcript): fall back
                    // to a block of its own.
                    None => (BlockKind::Stats, BodySource::Cached(body)),
                }
            }
            // `/diff` is slash-command output too, but with diff coloring
            // instead of markdown.
            EntryKind::Diff(text) => {
                let body = cached_body(app.render_cache_id, i, ck, || {
                    text.lines()
                        .map(|line| {
                            Line::from(Span::styled(
                                line.to_string(),
                                Style::default().fg(diff_line_color(line, theme)),
                            ))
                        })
                        .collect()
                });
                (BlockKind::Command, BodySource::Cached(body))
            }
        };
        // Flush the previous block, then hold this one: a text-less assistant
        // turn that follows appends its label to whatever is pending.
        finalize_block(&mut blocks, pending.take(), Some(kind.bg(theme)));
        pending = Some(PendingBlock {
            idx: i,
            kind,
            body,
            lent: Vec::new(),
            body_key: ck,
            tool_idx: (matches!(entry.kind, EntryKind::Tool { .. }) || thinking_hidden)
                .then_some(i),
            msgs: msg_here,
        });
    }
    let queued_bg = queued.then(|| BlockKind::Queued.bg(theme));
    // The surface the live panels sit off: the trailing separator a queued
    // block leaves (Reset), else the last rendered block's background — or
    // nothing when the transcript rendered no blocks.
    let panel_above = if queued {
        Some(Color::Reset)
    } else {
        pending.as_ref().map(|b| b.kind.bg(theme))
    };
    finalize_block(&mut blocks, pending.take(), queued_bg);

    TranscriptAssembly {
        blocks,
        leading_msgs,
        panel_above,
    }
}

/// Turn an owned transcript assembly into frame-local chunks and lazy renderers.
fn materialize_transcript<'a>(
    assembly: &TranscriptAssembly,
    app: &'a App,
    width: u16,
) -> (Vec<Chunk<'a>>, Vec<usize>, Option<Color>) {
    let theme = &app.theme;
    let now = jiff::Timestamp::now();
    let frame_idx = (app.header_anchor.elapsed().as_millis() / SPINNER_FRAME_MS as u128) as u64;
    let frame = SPINNER[frame_idx as usize % SPINNER.len()];
    let frame_context = DynamicFrame {
        app: Some(app),
        now,
        spinner: frame,
    };
    let mut chunks = Vec::new();
    let mut msg_at = Vec::new();
    let mut leading = assembly.leading_msgs.iter().copied().peekable();
    for (block_idx, finalized) in assembly.blocks.iter().enumerate() {
        while let Some(&(at, count)) = leading.peek()
            && at == block_idx
        {
            msg_at.extend(std::iter::repeat_n(chunks.len(), count));
            leading.next();
        }
        flush(
            &mut chunks,
            &mut msg_at,
            Some(finalized.block.clone()),
            finalized.next_bg,
            width as usize,
            theme,
            frame_context,
        );
    }
    for (_, count) in leading {
        msg_at.extend(std::iter::repeat_n(chunks.len(), count));
    }
    (chunks, msg_at, assembly.panel_above)
}

fn suffix_restart(
    assembly: &TranscriptAssembly,
    transcript: &[Entry],
    dirty: usize,
) -> Option<AssemblyPrefix> {
    if dirty == 0 || dirty >= transcript.len() {
        return None;
    }

    let mut boundary = dirty;
    if group_absorbs(&transcript[dirty].kind) {
        let mut group_start = dirty;
        while group_start > 0 && group_absorbs(&transcript[group_start - 1].kind) {
            group_start -= 1;
        }
        let mut group_end = dirty + 1;
        while group_end < transcript.len() && group_absorbs(&transcript[group_end].kind) {
            group_end += 1;
        }
        if let Some(head) =
            (group_start..group_end).find(|&index| is_groupable_tool(&transcript[index].kind))
        {
            boundary = head;
        }
    }

    let restart_block = assembly
        .blocks
        .iter()
        .rposition(|finalized| finalized.block.idx < boundary)?;
    if assembly
        .leading_msgs
        .iter()
        .any(|&(block, _)| block >= restart_block)
    {
        return None;
    }
    Some((
        assembly.blocks[restart_block].block.idx,
        assembly.blocks[..restart_block].to_vec(),
        assembly.leading_msgs.clone(),
    ))
}

fn cached_assembly(app: &mut App, width: u16, queued: bool) -> Rc<TranscriptAssembly> {
    let tool_groups_len = app
        .active_tool_groups()
        .map_or(0, std::collections::HashSet::len);
    let (pane_id, revision) = {
        let pane = app.panes.active_pane();
        (pane.id, pane.transcript_revision())
    };
    let key = AssemblyKey {
        render_cache_id: app.render_cache_id,
        pane_id,
        transcript_view_revision: app.transcript_view_revision,
        header_hash: header_hash(app),
        tool_groups_len,
        open_entries_len: app.open_entries.len(),
        width,
        verbose: app.verbose,
        thinking: app.thinking,
        queued,
    };
    let cached = ASSEMBLY_CACHE.with(|cache| {
        cache.borrow().as_ref().map(|cached| {
            (
                cached.key,
                cached.observed_revision,
                Rc::clone(&cached.assembly),
            )
        })
    });
    if let Some((cached_key, observed_revision, assembly)) = cached
        && cached_key == key
    {
        if app
            .panes
            .active_pane()
            .transcript_dirty_since(observed_revision)
            .is_none()
        {
            return assembly;
        }
        if let Some((current_revision, dirty_from)) = app
            .panes
            .active_pane()
            .transcript_dirty_since(observed_revision)
            && let Some((start, blocks, leading_msgs)) =
                suffix_restart(&assembly, app.panes.active_transcript(), dirty_from)
        {
            let assembly = Rc::new(assemble_transcript(
                app,
                width,
                queued,
                start,
                blocks,
                leading_msgs,
            ));
            ASSEMBLY_CACHE.with(|cache| {
                *cache.borrow_mut() = Some(CachedAssembly {
                    key,
                    observed_revision: current_revision,
                    assembly: Rc::clone(&assembly),
                });
            });
            app.panes
                .active_pane_mut()
                .acknowledge_transcript_revision(current_revision);
            return assembly;
        }
    }

    let assembly = Rc::new(assemble_transcript(
        app,
        width,
        queued,
        0,
        Vec::new(),
        Vec::new(),
    ));
    ASSEMBLY_CACHE.with(|cache| {
        *cache.borrow_mut() = Some(CachedAssembly {
            key,
            observed_revision: revision,
            assembly: Rc::clone(&assembly),
        });
    });
    app.panes
        .active_pane_mut()
        .acknowledge_transcript_revision(revision);
    assembly
}

fn transcript_chunks<'a>(
    assembly: &TranscriptAssembly,
    app: &'a App,
    width: u16,
    queued: Vec<String>,
) -> (Vec<Chunk<'a>>, Vec<usize>, Option<Color>) {
    let (mut chunks, msg_at, panel_above) = materialize_transcript(assembly, app, width);
    if !queued.is_empty() {
        let theme = &app.theme;
        let bg = BlockKind::Queued.bg(theme);
        let badge = Style::default().fg(Color::Black).bg(theme.warn).bold();
        for msg in &queued {
            let mut body = markdown_lines(msg, &theme.md_theme(), bg, inner_width(width as usize));
            body.push(Line::raw(""));
            body.push(Line::from(Span::styled(" Queued ", badge)));
            chunks.push(Chunk::plain(
                ChunkRows::Ready(Rc::new(render_block(
                    body,
                    width as usize,
                    bg,
                    BlockKind::Queued.border(theme),
                ))),
                None,
            ));
            chunks.push(separator());
        }
    }
    (chunks, msg_at, panel_above)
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
    let mut md = md.clone().with_code_span_bg(lighten_block_bg(bg));
    md.code_span = md.text;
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

/// The surface an inline code span sits on: the block's own background lifted a
/// touch toward white, so the span reads as a lighter patch of the block rather
/// than as a colour of its own.
///
/// Only an RGB background can be lifted. A block on the terminal's own
/// background ([`Color::Reset`], the assistant and reasoning surfaces) and a
/// named/indexed colour have no components to blend, so both take a fixed dark
/// surface.
fn lighten_block_bg(bg: Color) -> Color {
    const ON_TERMINAL_BG: Color = Color::Rgb(0x32, 0x34, 0x3c);
    match bg {
        // ~8% of the way to white, per channel.
        Color::Rgb(r, g, b) => {
            let lift = |c: u8| c + (255 - c) / 12;
            Color::Rgb(lift(r), lift(g), lift(b))
        }
        _ => ON_TERMINAL_BG,
    }
}

/// Tools that always render in full, whatever the collapse state: they return
/// the patch they applied, so the diff is never hidden behind a summary.
fn is_always_full_tool(name: &str) -> bool {
    matches!(name, "edit" | "replace")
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
        EntryKind::Stats(_) => BlockKind::Stats,
    }
}

/// A tool call that participates in grouping — everything but the always-full
/// `edit`/`replace`, which always render and never group: they break the run
/// and show as their own full entries.
fn is_groupable_tool(kind: &EntryKind) -> bool {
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

/// Whether a tool run can absorb `kind`: another collapsible tool call, or an
/// entry that renders nothing of its own — an empty assistant turn (the marker
/// a tool-only turn leaves behind) or an empty thinking block. Anything visible
/// — a user prompt, rendered text or reasoning, stats, a notice, an
/// `edit`/`replace` call — ends the run.
fn group_absorbs(kind: &EntryKind) -> bool {
    match kind {
        EntryKind::Tool { name, .. } => !is_always_full_tool(name),
        EntryKind::Assistant(text) => text.trim().is_empty(),
        EntryKind::Reasoning { text, .. } => text.trim().is_empty(),
        _ => false,
    }
}

/// Where a tool group ends: one past the run beginning at `start` — the
/// collapsible tool calls plus the invisible entries between them, so a tool
/// call that arrives after an empty turn marker merges into the group already
/// open instead of starting a new one. A visible entry (`edit`/`replace`, a
/// user prompt, rendered text or reasoning, stats, a notice) ends the run.
fn tool_group_end(transcript: &[Entry], start: usize) -> usize {
    let mut end = start + 1;
    while end < transcript.len() && group_absorbs(&transcript[end].kind) {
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
        .take_while(|&i| group_absorbs(&transcript[i].kind))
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
fn tool_group_summary(members: &[Entry]) -> (Vec<String>, bool, bool) {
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

/// The folded summary of a hidden thought: `{mark} Thinking for 12s` while the
/// block streams, `{mark} Thought for 1m 32s` once it settles — the same
/// spinner/check marks a tool group's summary uses, so a hidden thought reads
/// like a quiet tool call. One line, rebuilt every frame (the mark animates
/// while streaming) with a stable row structure, so an update never moves
/// anything else on screen.
fn thinking_summary_lines(
    entry: &Entry,
    took_ms: Option<u64>,
    now: jiff::Timestamp,
    frame: &'static str,
    theme: &Theme,
    inner: u16,
) -> Vec<Line<'static>> {
    let (mark, color, text) = match took_ms {
        Some(ms) => (
            "✓",
            theme.success,
            format!("Thought for {}", human_duration(ms)),
        ),
        None => (
            frame,
            theme.warn,
            format!(
                "Thinking for {}",
                human_duration(now.duration_since(entry.time).as_millis().max(0) as u64)
            ),
        ),
    };
    wrap_spans(
        vec![
            Span::styled(format!("{mark} "), Style::default().fg(color)),
            Span::styled(text, Style::default().fg(theme.dim)),
        ],
        usize::from(inner),
    )
    .into_iter()
    .map(Line::from)
    .collect()
}

/// `92_000` ms → `1m 32s`, `9_500` → `9s`, `7_200_000` → `2h` — the compound
/// form [`hrdr_app::relative_time_since`] uses, for how long a thought took.
fn human_duration(ms: u64) -> String {
    let secs = ms.div_ceil(1000);
    if secs < 60 {
        format!("{secs}s")
    } else {
        let (m, s) = (secs / 60, secs % 60);
        if m >= 60 {
            let (h, m) = (m / 60, m % 60);
            if m > 0 {
                format!("{h}h {m}m")
            } else {
                format!("{h}h")
            }
        } else if s > 0 {
            format!("{m}m {s}s")
        } else {
            format!("{m}m")
        }
    }
}

/// The summary block of a tool group: the packed `{mark} ran 2 commands · read
/// 1 file` line(s) on the page background, like a thought or the model's
/// output. Clicking it toggles the group — expanded, the calls render below it
/// as ordinary tool blocks; collapsed, they fold away. Built through the same
/// block path as every other entry; its body is dynamic because the mark and
/// the counts change every frame, but its height is stable at any width.
fn tool_group_summary_block(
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
fn tool_call_block(app: &App, member: &Entry, idx: usize, w: usize) -> PendingBlock {
    let theme = &app.theme;
    let EntryKind::Tool {
        name,
        args,
        result,
        ok,
        done,
        ..
    } = &member.kind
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
            args,
            result,
            ToolState {
                ok: *ok,
                done: *done,
                frame: SPINNER[0],
                detail_open: open,
            },
            inner_width(w) as usize,
        )
    });
    PendingBlock {
        idx,
        kind: BlockKind::Tool,
        body: if *done {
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

/// The logical lines a running tool's live tail can show: the last
/// [`TOOL_RESULT_PREVIEW_MAX_ROWS`] of `lines` (each takes at least one row, so no
/// more can fit) and how many earlier ones were cut. Width-agnostic; the caller
/// wraps them ([`live_tail_rows`]).
fn preview_tail<'a>(lines: &'a [&'a str]) -> (usize, &'a [&'a str]) {
    let start = lines.len().saturating_sub(TOOL_RESULT_PREVIEW_MAX_ROWS);
    (start, &lines[start..])
}

/// The live tail of a running tool's output as display rows at `width`: the
/// [`preview_tail`] lines wrapped, then the oldest rows pruned so the tail
/// never exceeds [`TOOL_RESULT_PREVIEW_MAX_ROWS`] whatever the lines' lengths — a
/// wrapping line must not change the block's height while output streams. When
/// anything was cut, a dim `⋮ (live · N earlier)` marker row (cut to one row)
/// leads, counting every line whose start is hidden, so the tail reads as one
/// that is still moving. A wider terminal wraps less and so shows more lines.
fn live_tail_rows(lines: &[&str], dim_bg: Style, width: usize) -> Vec<Line<'static>> {
    let (earlier, tail) = preview_tail(lines);
    // Each wrapped row, tagged with the index of the tail line it came from.
    let mut rows: Vec<(usize, Vec<Span<'static>>)> = tail
        .iter()
        .enumerate()
        .flat_map(|(i, line)| {
            wrap_spans(vec![Span::styled(expand_tabs(line), dim_bg)], width)
                .into_iter()
                .map(move |row| (i, row))
        })
        .collect();
    let cut = rows.len().saturating_sub(TOOL_RESULT_PREVIEW_MAX_ROWS);
    let hidden = earlier + cut.checked_sub(1).map_or(0, |last| rows[last].0 + 1);
    let mut out = Vec::with_capacity(rows.len() - cut + 1);
    if hidden > 0 {
        out.push(Line::from(truncate_spans(
            vec![Span::styled(
                format!("⋮ (live · {hidden} earlier line(s))"),
                dim_bg,
            )],
            width,
        )));
    }
    out.extend(rows.drain(cut..).map(|(_, row)| Line::from(row)));
    out
}

/// How one tool call's body renders: its outcome (`ok`/`done` pick the mark
/// and the full-vs-live-tail result) and the spinner frame while the call runs.
#[derive(Clone, Copy)]
struct ToolState {
    ok: bool,
    done: bool,
    frame: &'static str,
    /// Draw a shell call's raw command even when a description labels the call
    /// (the reader opened it, or `/verbose` shows everything).
    detail_open: bool,
}

/// Block body for one tool call: a status header (SPINNER / ✓ / ✗ + tool name +
/// headline) followed by tool-specific detail — the command and its output for
/// shell calls, the file contents for `write`, the diff for `edit`,
/// the file contents for `read`, plain output otherwise.
///
/// A grouped tool call has one expansion level: folded behind its group's
/// summary — the block [`tool_group_summary_block`] renders, which is all a
/// collapsed group shows (a running call's live output only appears once the
/// group is expanded or `/verbose` is on) — or rendered in full once the group
/// is expanded. `edit`/`replace` never group and always render in full. A
/// finished call shows all of its result; a running one shows its live tail
/// ([`live_tail_rows`], wrapped at `width`, the block's content width) so the
/// newest output stays visible.
fn tool_lines(
    theme: &Theme,
    unix_style_paths: bool,
    name: &str,
    args: &str,
    result: &str,
    st: ToolState,
    width: usize,
) -> Vec<Line<'static>> {
    #[cfg(test)]
    TOOL_LINES_RENDERS.with(|renders| renders.set(renders.get() + 1));

    let bg = BlockKind::Tool.bg(theme);
    let dim_bg = Style::default().fg(theme.dim).bg(bg);
    let mark = if !st.done {
        (st.frame, theme.warn)
    } else if st.ok {
        ("✓", theme.success)
    } else {
        ("✗", theme.error)
    };
    let disp = hrdr_app::tool_display(name, args, unix_style_paths);
    let mark_name = |summary: &str| {
        let mut spans = vec![
            Span::styled(format!("{} ", mark.0), Style::default().fg(mark.1).bg(bg)),
            Span::styled(
                name.to_string(),
                Style::default().fg(theme.warn).bg(bg).bold(),
            ),
        ];
        if !summary.is_empty() {
            spans.push(Span::styled(format!(" {summary}"), dim_bg));
        }
        spans
    };
    let header = mark_name(&disp.headline);
    let mut out: Vec<Line<'static>> = vec![Line::from(header)];

    // The `write` body is the file contents from the args, not the result diff.
    // Rendered raw — no gutter, no width fill, no language bar: the block's own
    // padding is the only indent, so the contents read as the file's own text.
    if let hrdr_app::ToolBody::Code { lang, content } = &disp.body {
        out.extend(highlight_lines(lang, content, bg));
        // Only the failure is worth showing; the success diff duplicates the
        // contents we just rendered.
        if st.done && !st.ok {
            out.extend(text_lines(result, Style::default().fg(theme.error).bg(bg)));
        }
        return out;
    }

    // Shell calls: the command on its own lines, verbatim. The block's `bash`
    // header already says what it is, so no `$ ` prompt is drawn. A description
    // replaces the command on the header and folds the command behind the call
    // until the reader opens it; without one the command renders as before.
    if let hrdr_app::ToolBody::Shell { command } = &disp.body
        && (disp.headline.is_empty() || st.detail_open)
    {
        for line in command.lines() {
            out.push(Line::from(Span::styled(
                expand_tabs(line),
                Style::default().fg(theme.dim).bg(bg),
            )));
        }
    }

    // Everything else with structured args (`task`, MCP tools): one
    // `key  value` row per argument, below the name — never raw JSON beside it.
    // Keys are padded to a common width so the values line up.
    if let hrdr_app::ToolBody::Details(rows) = &disp.body {
        let key_w = rows.iter().map(|(k, _)| k.width()).max().unwrap_or(0);
        for (key, value) in rows {
            let mut spans = Vec::new();
            if !key.is_empty() {
                spans.push(Span::styled(
                    format!("{key}{}  ", " ".repeat(key_w - key.width())),
                    dim_bg,
                ));
            }
            // A long value (a `task` prompt) wraps in full — the collapsed
            // one-liner above already summarized the call. Muted, like every
            // other detail that follows the tool name.
            spans.push(Span::styled(
                value.clone(),
                Style::default().fg(theme.dim).bg(bg),
            ));
            out.push(Line::from(spans));
        }
    }

    if result.is_empty() {
        return out;
    }
    let is_diff = disp.body == hrdr_app::ToolBody::Diff;
    let lines: Vec<&str> = result.lines().collect();
    if st.done {
        // Finished, in full: a tool call is either its group's summary (when
        // grouped and collapsed) or fully expanded.
        // The edit result's trailing `[lsp]` diagnostics block runs until the
        // diff resumes — state threaded across the lines of one result.
        let mut in_lsp = false;
        for line in &lines {
            let spans = if is_diff {
                diff_line_spans(line, theme, bg, &mut in_lsp)
            } else {
                vec![Span::styled(
                    expand_tabs(line),
                    Style::default().fg(theme.dim).bg(bg),
                )]
            };
            out.push(Line::from(spans));
        }
    } else {
        // Still running: show the live tail so the newest output is visible.
        out.extend(live_tail_rows(&lines, dim_bg, width));
    }
    out
}

/// Color for one unified-diff line: additions green, deletions red, hunk
/// headers in the accent color, `+++`/`---` file headers green/red, context dim.
fn diff_line_color(line: &str, theme: &Theme) -> Color {
    // Shared classification + color semantics.
    slot_color(
        hrdr_app::diff_kind_slot(hrdr_app::classify_diff_line(line)),
        theme,
    )
}

/// Styled spans for one line of an edit result. Diff lines get their unified
/// colors ([`diff_line_color`]); the edit tool's `[lsp]` diagnostics block —
/// its header and the indented `path:line:col message` rows that follow — is
/// rendered in the error color, and the block ends where the diff resumes
/// (a non-space line that is not itself the `[lsp]` header). The edit
/// summary's `+N/-N` pair is split green/red so the two counts read at a
/// glance. `in_lsp` is threaded across the lines of one result.
fn diff_line_spans(line: &str, theme: &Theme, bg: Color, in_lsp: &mut bool) -> Vec<Span<'static>> {
    let text = expand_tabs(line);
    // A non-space line that isn't the `[lsp]` header is the diff resuming
    // (`---`, `+++`, `@@`, `+`, `-`); the diagnostics block ends there.
    if !text.starts_with(' ') && !text.starts_with("[lsp]") {
        *in_lsp = false;
    }
    if text.starts_with("[lsp]") || *in_lsp {
        *in_lsp = true;
        return vec![Span::styled(text, Style::default().fg(theme.error).bg(bg))];
    }
    split_add_remove(&text, diff_line_color(line, theme), theme, bg)
}

/// Style the `+N/-N` pair of an edit summary line (`edit applied: +131/-0
/// lines across …`): the added count in success green, the removed count in
/// error red, the `/` and the surrounding text in the line's base color. The
/// whole line is one span when it holds no such pair (a hunk header's
/// `-1,2 +3,4` has no slash between the counts and passes through whole).
fn split_add_remove(text: &str, base: Color, theme: &Theme, bg: Color) -> Vec<Span<'static>> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut rest = text;
    loop {
        let Some(plus) = rest.find('+') else {
            if !rest.is_empty() {
                spans.push(Span::styled(
                    rest.to_string(),
                    Style::default().fg(base).bg(bg),
                ));
            }
            break;
        };
        let tail = &rest[plus..];
        let add_n = tail[1..].bytes().take_while(u8::is_ascii_digit).count();
        let rem_n = tail[1 + add_n..]
            .strip_prefix("/-")
            .map(|r| r.bytes().take_while(u8::is_ascii_digit).count())
            .unwrap_or(0);
        if add_n == 0 || rem_n == 0 {
            // Not a `+N/-N` pair — a lone `+` in a hunk header like
            // `@@ -1,2 +3,4 @@` must not fragment the line: emit it whole.
            spans.push(Span::styled(
                rest.to_string(),
                Style::default().fg(base).bg(bg),
            ));
            break;
        }
        let rem_at = 1 + add_n + 1; // index of the `-` in `tail`
        let end = rem_at + 1 + rem_n;
        spans.push(Span::styled(
            rest[..plus].to_string(),
            Style::default().fg(base).bg(bg),
        ));
        spans.push(Span::styled(
            format!("+{}", &tail[1..1 + add_n]),
            Style::default().fg(theme.success).bg(bg),
        ));
        spans.push(Span::styled("/", Style::default().fg(base).bg(bg)));
        spans.push(Span::styled(
            format!("-{}", &tail[rem_at + 1..end]),
            Style::default().fg(theme.error).bg(bg),
        ));
        rest = &tail[end..];
    }
    spans
}

#[cfg(test)]
mod clamp_tests {
    use super::clamp_u16;

    /// The transcript's cumulative wrapped-row count is kept in `usize` to
    /// avoid overflow, but the handful of places it crosses into ratatui's
    /// `u16`-only scroll APIs must saturate at `u16::MAX`, not truncate — a
    /// raw `as u16` on a session taller than 65535 rows wraps back down
    /// (mod 65536) to a small, unrelated number, which would snap the
    /// scrollbar/offset math to somewhere near the top instead of the bottom.
    #[test]
    fn clamp_u16_saturates_instead_of_wrapping() {
        assert_eq!(clamp_u16(0), 0);
        assert_eq!(clamp_u16(65_535), u16::MAX);
        assert_eq!(clamp_u16(65_536), u16::MAX, "one past the max still clamps");
        assert_eq!(clamp_u16(100_000), u16::MAX);
        // What the bug actually did: `100_000 as u16` truncates to
        // `100_000 % 65_536 = 34_464` — nowhere near u16::MAX.
        assert_ne!(clamp_u16(100_000), (100_000usize % 65_536) as u16);
    }
}

#[cfg(test)]
mod selection_tests {
    use super::{Buffer, HitRect, Modifier, Position, Rect, paint_selection};

    /// A buffer with `rows` written left-aligned, one per line.
    fn buffer(rows: &[&str], width: u16) -> Buffer {
        let mut buf = Buffer::empty(Rect::new(0, 0, width, rows.len() as u16));
        for (y, row) in rows.iter().enumerate() {
            for (x, ch) in row.chars().enumerate() {
                if let Some(cell) = buf.cell_mut(Position::new(x as u16, y as u16)) {
                    cell.set_symbol(&ch.to_string());
                }
            }
        }
        buf
    }

    /// A selection inside one row copies just that run of cells, and marks them.
    #[test]
    fn a_one_row_selection_copies_the_run_under_it() {
        let mut buf = buffer(&["hello world"], 20);
        let rect = HitRect {
            x: 0,
            y: 0,
            w: 20,
            h: 1,
        };

        assert_eq!(paint_selection(&mut buf, rect, ((6, 0), (10, 0))), "world");
        assert!(
            buf.cell(Position::new(6, 0))
                .expect("cell")
                .style()
                .add_modifier
                .contains(Modifier::REVERSED),
            "the selected cells are highlighted"
        );
        assert!(
            !buf.cell(Position::new(5, 0))
                .expect("cell")
                .style()
                .add_modifier
                .contains(Modifier::REVERSED),
            "and only those"
        );
    }

    /// A selection across rows flows through the ends of the rows it crosses —
    /// it is a terminal-style selection, not a rectangular block — and each row
    /// loses its trailing blanks.
    #[test]
    fn a_multi_row_selection_flows_through_the_row_ends() {
        let mut buf = buffer(&["first line", "second", "third line"], 20);
        let rect = HitRect {
            x: 0,
            y: 0,
            w: 20,
            h: 3,
        };

        assert_eq!(
            paint_selection(&mut buf, rect, ((6, 0), (4, 2))),
            "line\nsecond\nthird"
        );
    }

    /// Trailing blanks are trimmed per row, so a selection dragged past the end
    /// of the text doesn't copy the padding it swept over.
    #[test]
    fn trailing_blanks_are_trimmed() {
        let mut buf = buffer(&["short"], 20);
        let rect = HitRect {
            x: 0,
            y: 0,
            w: 20,
            h: 1,
        };

        assert_eq!(paint_selection(&mut buf, rect, ((0, 0), (19, 0))), "short");
    }
}

#[cfg(test)]
mod subagent_tests {
    use super::{agent_sort_key, subagent_scroll, todo_sort_key};
    use hrdr_app::{PaneId, PaneRow, PaneStatus};

    /// The TODO panel groups by status: in-progress on top, pending next, then
    /// completed, then cancelled — and stable within each group. A cancelled
    /// item listed before a completed one still sorts after it; an unknown
    /// status sorts with the pending ones.
    #[test]
    fn todos_sort_in_progress_then_pending_then_completed_then_cancelled() {
        let mut rows = [
            ("cancelled c", "cancelled"),
            ("done a", "completed"),
            ("pending a", "pending"),
            ("active", "in_progress"),
            ("mystery", "weird"),
            ("done b", "completed"),
            ("pending b", "pending"),
        ];
        rows.sort_by_key(|(_, status)| todo_sort_key(status));
        let order: Vec<&str> = rows.iter().map(|(c, _)| *c).collect();
        assert_eq!(
            order,
            vec![
                "active",
                "pending a",
                "mystery",
                "pending b",
                "done a",
                "done b",
                "cancelled c",
            ]
        );
    }

    /// The agent panel groups: main on top, running/idle in the middle, finished
    /// (Done) at the bottom — stable within each group.
    #[test]
    fn agents_sort_main_then_running_then_done() {
        let row = |id: PaneId, status: PaneStatus| PaneRow {
            id,
            title: String::new(),
            status,
            active: false,
        };
        let mut rows = [
            row(PaneId(1), PaneStatus::Done),
            row(PaneId(2), PaneStatus::Running),
            row(PaneId::MAIN, PaneStatus::Idle),
            row(PaneId(3), PaneStatus::Idle),
            row(PaneId(4), PaneStatus::Done),
        ];
        rows.sort_by_key(agent_sort_key);
        let order: Vec<PaneId> = rows.iter().map(|r| r.id).collect();
        assert_eq!(
            order,
            vec![
                PaneId::MAIN,
                PaneId(2), // running
                PaneId(3), // idle (not finished) stays with the middle group
                PaneId(1), // done
                PaneId(4),
            ]
        );
    }

    /// Rows past the panel's height scroll off the top, newest at the bottom.
    #[test]
    fn scroll_pins_the_newest_agent_to_the_bottom() {
        assert_eq!(subagent_scroll(2, 4), 0, "content fits");
        assert_eq!(subagent_scroll(0, 4), 0, "empty");
        assert_eq!(subagent_scroll(6, 4), 2, "two oldest scrolled off");
    }
}

#[cfg(test)]
mod status_layout_tests {
    use super::{status_truncate_line, status_wrap_lines};
    use crate::theme::Theme;
    use ratatui::text::Span;

    /// `dir` (priority 0), the background count (priority 3), `ttft` (6).
    fn sections() -> Vec<super::StatusSection> {
        vec![
            (0, vec![Span::raw("dir")]),
            (3, vec![Span::raw(" bg 1 ")]),
            (6, vec![Span::raw("ttft 1.00s")]),
        ]
    }

    /// The click rect comes from the laid-out spans: a section truncation dropped
    /// has no placement at all, and a kept one names the column its spans start at
    /// (after the separator).
    #[test]
    fn truncation_reports_only_kept_sections_positions() {
        let t = Theme::default();
        let (_, placed) = status_truncate_line(&sections(), 6, &t);
        assert!(
            !placed.iter().any(|spot| spot.section == 1),
            "a dropped count publishes no rect"
        );

        let (_, placed) = status_truncate_line(&sections(), 14, &t);
        let spot = placed
            .iter()
            .find(|spot| spot.section == 1)
            .expect("the count fits next to `dir`");
        assert_eq!((spot.row, spot.col, spot.width), (0, 3 + 3, 6));
        assert!(
            !placed.iter().any(|spot| spot.section == 2),
            "ttft is the first section dropped"
        );
    }

    /// Wrap puts the count on whatever row it lands on, and says so — a rect that
    /// assumed the first row would point at a different section.
    #[test]
    fn wrap_reports_the_row_a_section_landed_on() {
        let t = Theme::default();
        let (lines, placed) = status_wrap_lines(&sections(), 5, &t);
        assert_eq!(lines.len(), 3, "one section per row at width 5");
        let spot = placed
            .iter()
            .find(|spot| spot.section == 1)
            .expect("the count is placed");
        assert_eq!((spot.row, spot.col, spot.width), (1, 0, 6));
    }
}

/// Test 5 — render-cache equivalence and invalidation.
///
/// `transcript_chunks()` cannot be called in unit tests (requires a live `App`
/// and a ratatui `Frame`), so these tests exercise the pure building blocks it
/// is made of: `entry_content_hash`, `cached_body`, and `cached_block`.  Each
/// test targets a distinct failure mode:
///
/// * **wrong-content-served**: a warm cache hit returns different bytes than
///   the closure that originally populated it (caught by `cached_body_warm_hit_equals_cold_render`).
/// * **cross-entry contamination**: two entries share a cache slot and entry B's
///   render is served for entry A (caught by
///   `cached_body_different_entries_do_not_collide`).
/// * **stale rows after an edit**: an entry's content changes but its slot still
///   holds the old render (caught by `a_changed_key_replaces_the_slot`).
/// * **stale chrome**: the *body* is unchanged but the rows around it are not —
///   a timestamp ticked over, a following turn lent the block its `#N` label — and
///   the block is served with the old chrome (caught by
///   `cached_block_keys_on_the_chrome_around_the_body`).
#[cfg(test)]
mod cache_tests {
    use super::{
        BLOCK_CACHE, BODY_CACHE, BlockKind, BodySource, Chunk, ChunkRows, DynamicBody,
        DynamicFrame, Lent, PendingBlock, Rc, SPINNER, SPINNER_FRAME_MS, assembly_entry_visits,
        cached_assembly, cached_block, cached_body, chrome_hash, clear_transcript_cache,
        entry_content_hash, flush, reset_assembly_entry_visits, reset_tool_lines_renders,
        tool_lines_renders, transcript_chunks,
    };
    use crate::app::{App, Entry, EntryKind};
    use hrdr_agent::AgentConfig;
    use ratatui::text::{Line, Span};

    macro_rules! test_transcript_chunks {
        ($app:expr, $width:expr) => {{
            let app = $app;
            let queued = app.panes.active_pane().pending.clone();
            let assembly = cached_assembly(app, $width, !queued.is_empty());
            transcript_chunks(&assembly, app, $width, queued)
        }};
    }

    fn test_app() -> (tempfile::TempDir, App) {
        let tmp = tempfile::tempdir().expect("temporary cwd");
        let app = App::new(
            AgentConfig {
                base_url: "http://127.0.0.1:1/v1".to_string(),
                model: "local://test-model".parse().expect("test model"),
                cwd: tmp.path().to_path_buf(),
                sandbox: hrdr_tools::SandboxMode::None,
                ..Default::default()
            },
            hrdr_app::UiConfig {
                auto_resume: false,
                ..Default::default()
            },
            "logo",
        )
        .expect("test app");
        (tmp, app)
    }

    type ChunkSnapshot = (
        Vec<String>,
        usize,
        Option<usize>,
        Vec<(usize, super::RowHit)>,
    );

    fn chunk_snapshot(chunks: Vec<Chunk<'_>>) -> Vec<ChunkSnapshot> {
        chunks
            .into_iter()
            .map(|chunk| {
                (
                    chunk.rows.rows().iter().map(ToString::to_string).collect(),
                    chunk.rows.height(),
                    chunk.tool_idx,
                    chunk.row_hits,
                )
            })
            .collect()
    }

    /// A backend that numbers tool-call ids per request (llama.cpp's `call_0`,
    /// …) reuses them every turn. Expanding one turn's group opens that group,
    /// not every later group that happens to reuse its id.
    #[test]
    fn expanding_a_group_does_not_open_a_later_group_reusing_its_call_id() {
        clear_transcript_cache();
        let (_tmp, mut app) = test_app();
        app.transcript_mut().clear();
        let call = |command: &str| {
            Entry::now(EntryKind::Tool {
                id: "call_0".into(),
                name: "shell".into(),
                args: serde_json::json!({ "command": command }).to_string(),
                result: "done".into(),
                ok: true,
                done: true,
            })
        };
        let first = call("echo FIRST_TURN");
        let opened = first.id();
        app.transcript_mut().push(first);
        app.transcript_mut().push(Entry::user("next turn"));
        app.transcript_mut().push(call("echo SECOND_TURN"));
        app.active_tool_groups_mut().insert(opened);

        let (chunks, _, _) = test_transcript_chunks!(&mut app, 80);
        let screen = format!("{:?}", chunk_snapshot(chunks));
        assert!(
            screen.contains("FIRST_TURN"),
            "the opened group shows its call: {screen}"
        );
        assert!(
            !screen.contains("SECOND_TURN"),
            "the later group stays folded: {screen}"
        );
    }

    #[test]
    fn interleaved_apps_do_not_share_transcript_assemblies() {
        clear_transcript_cache();
        let (_tmp_a, mut app_a) = test_app();
        let (_tmp_b, mut app_b) = test_app();
        app_b.dir.clone_from(&app_a.dir);
        app_a.transcript_mut().clear();
        app_b.transcript_mut().clear();
        app_a.transcript_mut().push(Entry::assistant("only app A"));
        app_b.transcript_mut().push(Entry::assistant("only app B"));

        let (chunks, _, _) = test_transcript_chunks!(&mut app_a, 80);
        let first = chunk_snapshot(chunks);
        let (chunks, _, _) = test_transcript_chunks!(&mut app_b, 80);
        let second = chunk_snapshot(chunks);
        let first_text = format!("{first:?}");
        let second_text = format!("{second:?}");
        assert!(first_text.contains("only app A"));
        assert!(second_text.contains("only app B"));
        assert!(!second_text.contains("only app A"));
    }

    #[test]
    fn unchanged_assembly_skips_entry_scan_and_preserves_chunks() {
        const ENTRY_COUNT: usize = 12;
        clear_transcript_cache();
        let (_tmp, mut app) = test_app();
        app.transcript_mut().clear();
        for index in 0..ENTRY_COUNT {
            app.transcript_mut()
                .push(Entry::assistant(format!("static entry {index}")));
        }

        reset_assembly_entry_visits();
        let (chunks, msg_at, panel_above) = test_transcript_chunks!(&mut app, 80);
        assert_eq!(assembly_entry_visits(), ENTRY_COUNT);
        let first = (chunk_snapshot(chunks), msg_at, panel_above);

        reset_assembly_entry_visits();
        let (chunks, msg_at, panel_above) = test_transcript_chunks!(&mut app, 80);
        let second = (chunk_snapshot(chunks), msg_at, panel_above);
        assert_eq!(
            assembly_entry_visits(),
            0,
            "unchanged frame must not scan transcript entries"
        );
        assert_eq!(second, first);
    }

    #[test]
    fn cached_assembly_shares_allocation_on_unchanged_frames() {
        clear_transcript_cache();
        let (_tmp, mut app) = test_app();
        app.transcript_mut().clear();
        app.transcript_mut().push(Entry::assistant("static entry"));

        reset_assembly_entry_visits();
        let first = cached_assembly(&mut app, 80, false);
        assert_eq!(assembly_entry_visits(), 1);
        reset_assembly_entry_visits();
        let second = cached_assembly(&mut app, 80, false);
        assert!(Rc::ptr_eq(&first, &second));
        assert_eq!(assembly_entry_visits(), 0);
    }

    #[test]
    fn tail_append_rebuilds_only_the_predecessor_and_tail() {
        clear_transcript_cache();
        let (_tmp, mut app) = test_app();
        app.transcript_mut().clear();
        for index in 0..12 {
            app.transcript_mut()
                .push(Entry::assistant(format!("static entry {index}")));
        }
        let _ = test_transcript_chunks!(&mut app, 80);

        app.panes
            .main_mut()
            .append_transcript(Entry::assistant("tail append"));
        reset_assembly_entry_visits();
        let (chunks, msg_at, panel_above) = test_transcript_chunks!(&mut app, 80);
        let warm = (chunk_snapshot(chunks), msg_at, panel_above);
        assert_eq!(assembly_entry_visits(), 2);

        clear_transcript_cache();
        let (chunks, msg_at, panel_above) = test_transcript_chunks!(&mut app, 80);
        assert_eq!(warm, (chunk_snapshot(chunks), msg_at, panel_above));
    }

    #[test]
    fn tail_streaming_mutation_rebuilds_only_the_predecessor_and_tail() {
        clear_transcript_cache();
        let (_tmp, mut app) = test_app();
        app.transcript_mut().clear();
        for index in 0..12 {
            app.transcript_mut()
                .push(Entry::assistant(format!("static entry {index}")));
        }
        let _ = test_transcript_chunks!(&mut app, 80);

        app.panes
            .main_mut()
            .apply(&hrdr_agent::AgentEvent::Text(" coalesced".to_string()));
        reset_assembly_entry_visits();
        let (chunks, msg_at, panel_above) = test_transcript_chunks!(&mut app, 80);
        let warm = (chunk_snapshot(chunks), msg_at, panel_above);
        assert_eq!(assembly_entry_visits(), 2);

        clear_transcript_cache();
        let (chunks, msg_at, panel_above) = test_transcript_chunks!(&mut app, 80);
        assert_eq!(warm, (chunk_snapshot(chunks), msg_at, panel_above));
    }

    #[test]
    fn group_tail_growth_rebuilds_from_the_predecessor() {
        clear_transcript_cache();
        let (_tmp, mut app) = test_app();
        let tool = |id: &str| {
            Entry::now(EntryKind::Tool {
                id: id.to_string(),
                name: "shell".to_string(),
                args: "{}".to_string(),
                result: "done".to_string(),
                ok: true,
                done: true,
            })
        };
        app.transcript_mut().clear();
        for index in 0..9 {
            app.transcript_mut()
                .push(Entry::assistant(format!("static prefix {index}")));
        }
        app.transcript_mut().push(tool("first"));
        app.transcript_mut().push(Entry::assistant(""));
        let entry = app.active_tool_entry("first");
        app.active_tool_groups_mut().insert(entry);
        let _ = test_transcript_chunks!(&mut app, 80);

        app.panes.main_mut().append_transcript(tool("second"));
        reset_assembly_entry_visits();
        let (chunks, msg_at, panel_above) = test_transcript_chunks!(&mut app, 80);
        let warm = (chunk_snapshot(chunks), msg_at, panel_above);
        assert_eq!(assembly_entry_visits(), 4);

        clear_transcript_cache();
        let (chunks, msg_at, panel_above) = test_transcript_chunks!(&mut app, 80);
        assert_eq!(warm, (chunk_snapshot(chunks), msg_at, panel_above));
    }

    #[test]
    fn appended_stats_rebuilds_only_the_predecessor_and_tail() {
        clear_transcript_cache();
        let (_tmp, mut app) = test_app();
        app.transcript_mut().clear();
        for index in 0..12 {
            app.transcript_mut()
                .push(Entry::assistant(format!("static entry {index}")));
        }
        let _ = test_transcript_chunks!(&mut app, 80);

        app.panes
            .main_mut()
            .append_transcript(Entry::now(EntryKind::Stats("stats".to_string())));
        reset_assembly_entry_visits();
        let (chunks, msg_at, panel_above) = test_transcript_chunks!(&mut app, 80);
        let warm = (chunk_snapshot(chunks), msg_at, panel_above);
        assert_eq!(assembly_entry_visits(), 2);
        assert!(
            warm.0
                .last()
                .expect("predecessor block")
                .0
                .iter()
                .any(|row| row.contains("stats"))
        );

        clear_transcript_cache();
        let (chunks, msg_at, panel_above) = test_transcript_chunks!(&mut app, 80);
        assert_eq!(warm, (chunk_snapshot(chunks), msg_at, panel_above));
    }

    #[test]
    fn appended_empty_assistant_rebuilds_only_the_predecessor_and_tail() {
        clear_transcript_cache();
        let (_tmp, mut app) = test_app();
        app.transcript_mut().clear();
        for index in 0..12 {
            app.transcript_mut()
                .push(Entry::assistant(format!("static entry {index}")));
        }
        let _ = test_transcript_chunks!(&mut app, 80);

        app.panes.main_mut().append_transcript(Entry::assistant(""));
        reset_assembly_entry_visits();
        let (chunks, msg_at, panel_above) = test_transcript_chunks!(&mut app, 80);
        let warm = (chunk_snapshot(chunks), msg_at, panel_above);
        assert_eq!(assembly_entry_visits(), 2);
        assert_eq!(warm.1.len(), 13);

        clear_transcript_cache();
        let (chunks, msg_at, panel_above) = test_transcript_chunks!(&mut app, 80);
        assert_eq!(warm, (chunk_snapshot(chunks), msg_at, panel_above));
    }

    #[test]
    fn header_state_changes_rebuild_assembly_and_height() {
        clear_transcript_cache();
        let (_tmp, mut app) = test_app();
        let width = 24;
        let _ = test_transcript_chunks!(&mut app, width);

        app.dir = "/a/long/working/directory/that/wraps/the/session/header".to_string();
        reset_assembly_entry_visits();
        let (chunks, msg_at, panel_above) = test_transcript_chunks!(&mut app, width);
        assert!(
            assembly_entry_visits() > 0,
            "cwd header change must rebuild assembly"
        );
        let warm = chunk_snapshot(chunks);
        assert_eq!(warm[0].1, warm[0].0.len());
        clear_transcript_cache();
        let (chunks, cold_msg_at, cold_panel_above) = test_transcript_chunks!(&mut app, width);
        assert_eq!(
            (warm, msg_at, panel_above),
            (chunk_snapshot(chunks), cold_msg_at, cold_panel_above)
        );

        let _ = test_transcript_chunks!(&mut app, width);
        app.set_active_model_ref("local://a-much-longer-model-name".parse().expect("model"));
        reset_assembly_entry_visits();
        let _ = test_transcript_chunks!(&mut app, width);
        assert!(
            assembly_entry_visits() > 0,
            "active pane model/provider header change must rebuild assembly"
        );

        let _ = test_transcript_chunks!(&mut app, width);
        app.panes.active_pane_mut().effort = Some("high".to_string());
        reset_assembly_entry_visits();
        let _ = test_transcript_chunks!(&mut app, width);
        assert!(
            assembly_entry_visits() > 0,
            "active pane effort header change must rebuild assembly"
        );
    }

    #[test]
    fn assembly_cache_rebuilds_for_transcript_width_queue_and_clear_changes() {
        clear_transcript_cache();
        let (_tmp, mut app) = test_app();
        app.transcript_mut().clear();
        app.panes
            .main_mut()
            .append_transcript(Entry::assistant("first static entry"));
        let _ = test_transcript_chunks!(&mut app, 80);

        app.panes
            .main_mut()
            .append_transcript(Entry::assistant("tail append"));
        reset_assembly_entry_visits();
        let (chunks, msg_at, panel_above) = test_transcript_chunks!(&mut app, 80);
        assert!(
            assembly_entry_visits() > 0,
            "tail append must rebuild assembly"
        );
        let appended = (chunk_snapshot(chunks), msg_at, panel_above);
        assert!(
            appended
                .0
                .iter()
                .flat_map(|(rows, _, _, _)| rows)
                .any(|line| line.contains("tail append"))
        );
        clear_transcript_cache();
        let (chunks, msg_at, panel_above) = test_transcript_chunks!(&mut app, 80);
        assert_eq!(appended, (chunk_snapshot(chunks), msg_at, panel_above));

        let _ = test_transcript_chunks!(&mut app, 80);
        reset_assembly_entry_visits();
        let (chunks, msg_at, panel_above) = test_transcript_chunks!(&mut app, 48);
        assert!(
            assembly_entry_visits() > 0,
            "width change must rebuild assembly"
        );
        let narrow = (chunk_snapshot(chunks), msg_at, panel_above);
        clear_transcript_cache();
        let (chunks, msg_at, panel_above) = test_transcript_chunks!(&mut app, 48);
        assert_eq!(narrow, (chunk_snapshot(chunks), msg_at, panel_above));

        let _ = test_transcript_chunks!(&mut app, 80);
        app.panes
            .main_mut()
            .pending
            .push("queued message".to_string());
        reset_assembly_entry_visits();
        let (chunks, msg_at, panel_above) = test_transcript_chunks!(&mut app, 80);
        assert!(
            assembly_entry_visits() > 0,
            "queued transition must rebuild final chrome"
        );
        let queued = (chunk_snapshot(chunks), msg_at, panel_above);
        clear_transcript_cache();
        let (chunks, msg_at, panel_above) = test_transcript_chunks!(&mut app, 80);
        assert_eq!(queued, (chunk_snapshot(chunks), msg_at, panel_above));

        let _ = test_transcript_chunks!(&mut app, 80);
        clear_transcript_cache();
        reset_assembly_entry_visits();
        let _ = test_transcript_chunks!(&mut app, 80);
        assert!(
            assembly_entry_visits() > 0,
            "global cache clear must rebuild assembly"
        );
    }

    #[test]
    fn assembly_cache_rebuilds_for_expansion_view_state() {
        clear_transcript_cache();
        let (_tmp, mut app) = test_app();
        app.transcript_mut().clear();
        app.transcript_mut().push(Entry::now(EntryKind::Tool {
            id: "tool-1".to_string(),
            name: "shell".to_string(),
            args: "{}".to_string(),
            result: "tool result".to_string(),
            ok: true,
            done: true,
        }));
        app.transcript_mut().push(Entry::now(EntryKind::Reasoning {
            text: "reasoning detail".to_string(),
            took_ms: Some(1),
        }));
        let reasoning_id = app.transcript_mut()[1].id();
        let _ = test_transcript_chunks!(&mut app, 80);

        let entry = app.active_tool_entry("tool-1");
        app.active_tool_groups_mut().insert(entry);
        app.invalidate_transcript_view();
        reset_assembly_entry_visits();
        let (chunks, msg_at, panel_above) = test_transcript_chunks!(&mut app, 80);
        assert!(
            assembly_entry_visits() > 0,
            "group expansion must rebuild assembly"
        );
        let group_open = (chunk_snapshot(chunks), msg_at, panel_above);
        clear_transcript_cache();
        let (chunks, msg_at, panel_above) = test_transcript_chunks!(&mut app, 80);
        assert_eq!(group_open, (chunk_snapshot(chunks), msg_at, panel_above));

        app.open_entries.insert(reasoning_id);
        app.invalidate_transcript_view();
        reset_assembly_entry_visits();
        let (chunks, msg_at, panel_above) = test_transcript_chunks!(&mut app, 80);
        assert!(
            assembly_entry_visits() > 0,
            "reasoning expansion must rebuild assembly"
        );
        let reasoning_open = (chunk_snapshot(chunks), msg_at, panel_above);
        clear_transcript_cache();
        let (chunks, msg_at, panel_above) = test_transcript_chunks!(&mut app, 80);
        assert_eq!(
            reasoning_open,
            (chunk_snapshot(chunks), msg_at, panel_above)
        );
    }

    #[test]
    fn assembly_preserves_leading_and_group_absorbed_message_positions() {
        clear_transcript_cache();
        let (_tmp, mut app) = test_app();
        app.transcript_mut().clear();
        app.transcript_mut().push(Entry::assistant(""));
        app.transcript_mut().push(Entry::assistant(""));

        let (chunks, msg_at, _) = test_transcript_chunks!(&mut app, 80);
        assert!(chunks.is_empty());
        assert_eq!(msg_at, vec![0, 0]);
        drop(chunks);

        app.transcript_mut().push(Entry::user("visible"));
        let (_, msg_at, _) = test_transcript_chunks!(&mut app, 80);
        assert_eq!(msg_at, vec![0, 0, 0]);

        let tool = |id: &str| {
            Entry::now(EntryKind::Tool {
                id: id.to_string(),
                name: "shell".to_string(),
                args: "{}".to_string(),
                result: "done".to_string(),
                ok: true,
                done: true,
            })
        };
        app.transcript_mut().clear();
        app.transcript_mut().push(tool("first"));
        app.transcript_mut().push(Entry::assistant(""));
        app.transcript_mut().push(tool("second"));

        let (_, collapsed_msg_at, _) = test_transcript_chunks!(&mut app, 80);
        assert_eq!(collapsed_msg_at, vec![0]);
        let entry = app.active_tool_entry("first");
        app.active_tool_groups_mut().insert(entry);
        app.invalidate_transcript_view();
        let (_, expanded_msg_at, _) = test_transcript_chunks!(&mut app, 80);
        assert_eq!(expanded_msg_at, vec![0]);
    }

    #[test]
    fn queued_state_preserves_trailing_block_chrome_and_panel_background() {
        clear_transcript_cache();
        let (_tmp, mut app) = test_app();
        app.transcript_mut().clear();
        app.transcript_mut().push(Entry::user("visible"));

        let user_bg = BlockKind::User.bg(&app.theme);
        let (plain_chunks, _, plain_panel) = test_transcript_chunks!(&mut app, 80);
        assert_eq!(plain_panel, Some(user_bg));
        let plain_len = plain_chunks.len();
        drop(plain_chunks);

        app.panes.main_mut().pending.push("queued".to_string());
        let (queued_chunks, _, queued_panel) = test_transcript_chunks!(&mut app, 80);
        assert_eq!(queued_panel, Some(ratatui::style::Color::Reset));
        assert_eq!(
            queued_chunks.len(),
            plain_len + 3,
            "queued prompt adds the inter-block separator, prompt, and trailing separator"
        );
        drop(queued_chunks);

        app.transcript_mut().clear();
        let (_, _, empty_queued_panel) = test_transcript_chunks!(&mut app, 80);
        assert_eq!(empty_queued_panel, Some(ratatui::style::Color::Reset));
    }

    // ── entry_content_hash ─────────────────────────────────────────────────────

    /// Entries differing only in their text content must produce different hashes.
    ///
    /// Regression: if `entry_content_hash` were stubbed to a constant (or the
    /// text field were accidentally excluded from the `Hash` call), two messages
    /// with distinct text would share a cache key.  After message A warms the
    /// cache, message B would be rendered with A's lines — wrong text displayed.
    #[test]
    fn entry_content_hash_differs_by_text() {
        let a = Entry::user("hello");
        let b = Entry::user("world");
        assert_ne!(
            entry_content_hash(&a),
            entry_content_hash(&b),
            "User entries with different text must produce different hashes"
        );

        let c = Entry::assistant("response one");
        let d = Entry::assistant("response two");
        assert_ne!(
            entry_content_hash(&c),
            entry_content_hash(&d),
            "Assistant entries with different text must produce different hashes"
        );
    }

    // ── cached_body ────────────────────────────────────────────────────────────

    /// A warm cache hit must return exactly the same rows as the initial cold
    /// render, and the render closure must not be called a second time.
    ///
    /// Regression: if `cached_body` re-rendered on every call (ignoring the
    /// stored value), the output would only be right as long as the render
    /// function is deterministic — and it isn't: the incremental syntax
    /// highlighter resumes state across calls. The panic inside the warm closure
    /// proves the cache is actually consulted.
    #[test]
    fn cached_body_warm_hit_equals_cold_render() {
        BODY_CACHE.with(|c| c.borrow_mut().clear());

        let key = (0xdead_beef_cafe_0001, 80, false, false, false);
        let expected = vec![Line::from(Span::raw("cold render content"))];

        // Cold miss — closure must be invoked and its result stored.
        let cold = cached_body(0, 0, key, || expected.clone());
        assert_eq!(
            *cold, expected,
            "cold render must return what the closure produced"
        );

        // Warm hit — the cached value must be returned; closure panics if called.
        let warm = cached_body(0, 0, key, || {
            panic!("closure must not be invoked on a warm cache hit")
        });
        assert_eq!(
            *warm, expected,
            "warm cache hit must return the same rows as the cold render"
        );
    }

    #[test]
    fn identical_tool_growth_remeasures_group_summary_height() {
        clear_transcript_cache();
        let (_tmp, mut app) = test_app();
        app.transcript_mut().clear();
        let tool = || {
            Entry::now(EntryKind::Tool {
                id: "same-tool".to_string(),
                name: "shell".to_string(),
                args: "{}".to_string(),
                result: String::new(),
                ok: true,
                done: true,
            })
        };
        for _ in 0..9 {
            app.panes.main_mut().append_transcript(tool());
        }

        let (chunks, _, _) = test_transcript_chunks!(&mut app, 20);
        let first = chunk_snapshot(chunks);
        assert_eq!(first[0].1, first[0].0.len());

        app.panes.main_mut().append_transcript(tool());
        app.panes.main_mut().append_transcript(tool());
        let (chunks, _, _) = test_transcript_chunks!(&mut app, 20);
        let grown = chunk_snapshot(chunks);
        assert_ne!(first[0].0.len(), grown[0].0.len());
        assert_eq!(
            grown[0].1,
            grown[0].0.len(),
            "group growth must not reuse a colliding lazy height"
        );
    }

    #[test]
    fn stale_dynamic_descriptor_height_matches_materialized_rows() {
        for preserve_id_with_wrong_kind in [false, true] {
            clear_transcript_cache();
            let (_tmp, mut app) = test_app();
            app.transcript_mut().clear();
            let header = Entry::header();
            let header_id = header.id();
            app.transcript_mut().push(header.clone());
            let block = || PendingBlock {
                idx: 0,
                kind: BlockKind::Header,
                body: BodySource::Dynamic(DynamicBody::Header {
                    entry_idx: 0,
                    entry_id: header_id,
                }),
                lent: Vec::new(),
                body_key: (0xfeed, 80, false, false, false),
                tool_idx: None,
                msgs: 0,
            };
            let frame = DynamicFrame {
                app: Some(&app),
                now: jiff::Timestamp::now(),
                spinner: SPINNER[0],
            };
            let mut chunks = Vec::new();
            flush(
                &mut chunks,
                &mut Vec::new(),
                Some(block()),
                None,
                80,
                &app.theme,
                frame,
            );
            assert_eq!(chunks[0].rows.height(), chunks[0].rows.rows().len());
            drop(chunks);

            let replacement = if preserve_id_with_wrong_kind {
                let mut wrong_kind = header.clone();
                wrong_kind.kind = EntryKind::Assistant("replacement".to_string());
                wrong_kind
            } else {
                Entry::header()
            };
            app.transcript_mut()[0] = replacement;
            let mut stale = Vec::new();
            flush(
                &mut stale,
                &mut Vec::new(),
                Some(block()),
                None,
                80,
                &app.theme,
                DynamicFrame {
                    app: Some(&app),
                    now: jiff::Timestamp::now(),
                    spinner: SPINNER[0],
                },
            );
            let reported_height = stale[0].rows.height();
            let rows = stale[0].rows.rows();
            assert_eq!(
                reported_height,
                rows.len(),
                "stale descriptor height must match the rows it paints"
            );
            assert!(
                rows.iter().all(|row| !row.to_string().contains("logo")),
                "a stale descriptor must not paint prior entry content"
            );
        }
    }

    /// Two entries must never cross-serve: looking up entry B after entry A is
    /// warm must still produce B's own content.
    #[test]
    fn cached_body_different_entries_do_not_collide() {
        BODY_CACHE.with(|c| c.borrow_mut().clear());

        let key_a = (0xaaaa, 80, false, false, false);
        let key_b = (0xbbbb, 80, false, false, false);
        let lines_a = vec![Line::from(Span::raw("entry A — unique content"))];
        let lines_b = vec![Line::from(Span::raw("entry B — unique content"))];

        let r_a = cached_body(0, 10, key_a, || lines_a.clone());
        let r_b = cached_body(0, 11, key_b, || lines_b.clone());

        assert_eq!(*r_a, lines_a, "entry 10 must return its own rows");
        assert_eq!(*r_b, lines_b, "entry 11 must return its own rows");
    }

    /// A slot holds *one* render per entry, so a changed key must replace it —
    /// not sit behind it.
    ///
    /// This is what makes streaming work: the entry the model is writing into
    /// changes its content hash on every token, and each frame must show the text
    /// as it now stands. It is also the eviction policy: one slot per entry means
    /// the cache is bounded by the transcript and can never thrash (the old cache
    /// was capped and dropped *wholesale*, so past the cap every frame threw away
    /// what the next frame needed — a 2000-entry session re-rendered itself from
    /// scratch several times a second).
    #[test]
    fn a_changed_key_replaces_the_slot() {
        BODY_CACHE.with(|c| c.borrow_mut().clear());

        let before = vec![Line::from(Span::raw("hello"))];
        let after = vec![Line::from(Span::raw("hello world"))];

        let old = cached_body(0, 3, (0x1111, 80, false, false, false), || before.clone());
        assert_eq!(*old, before);

        // Same entry, new content → new key → the slot is re-rendered.
        let new = cached_body(0, 3, (0x2222, 80, false, false, false), || after.clone());
        assert_eq!(*new, after, "a changed key must not serve the stale render");

        BODY_CACHE.with(|c| {
            assert_eq!(
                c.borrow().len(),
                1,
                "an entry keeps one slot, however many times its content changes"
            );
        });
    }

    // ── animated tool cache seam ────────────────────────────────────────────────

    /// The production dispatcher retains a running standalone tool's static rows
    /// across spinner ticks, while its visible chrome advances. Content append and
    /// completion each invalidate the static rows once; settled ticks reuse them.
    #[test]
    fn standalone_running_tool_dispatcher_caches_static_rows_and_animates_at_width_five() {
        assert_running_tool_dispatcher_cache("edit", true, 5);
    }

    /// Group expansion routes a running groupable tool through `tool_call_block`.
    /// It must use the same body-key semantics as a standalone tool.
    #[test]
    fn expanded_running_grouped_tool_dispatcher_caches_static_rows_and_animates() {
        assert_running_tool_dispatcher_cache("shell", false, 80);
    }

    fn assert_running_tool_dispatcher_cache(name: &str, standalone: bool, width: u16) {
        use std::time::{Duration, Instant};

        BODY_CACHE.with(|c| c.borrow_mut().clear());
        BLOCK_CACHE.with(|c| c.borrow_mut().clear());
        reset_tool_lines_renders();
        let (_tmp, mut app) = test_app();
        app.transcript_mut().clear();
        let running = Entry::now(EntryKind::Tool {
            id: "tool-1".into(),
            name: name.into(),
            args: "echo static".into(),
            result: "first streamed row".into(),
            ok: true,
            done: false,
        });
        // The live tail shows only its newest rows, so at a narrow width the
        // appended line must end differently from the first for them to change.
        let append = Entry::now(EntryKind::Tool {
            id: "tool-1".into(),
            name: name.into(),
            args: "echo static".into(),
            result: "first streamed row\nsecond row".into(),
            ok: true,
            done: false,
        });
        let settled = Entry::now(EntryKind::Tool {
            id: "tool-1".into(),
            name: name.into(),
            args: "echo static".into(),
            result: "first streamed row\nsecond row".into(),
            ok: true,
            done: true,
        });
        app.transcript_mut().push(running.clone());
        if !standalone {
            let entry = app.active_tool_entry("tool-1");
            app.active_tool_groups_mut().insert(entry);
        }

        let render = |app: &mut App, frame: u64| {
            app.header_anchor = Instant::now() - Duration::from_millis(frame * SPINNER_FRAME_MS);
            let (chunks, _, _) = test_transcript_chunks!(app, width);
            chunks
                .iter()
                .flat_map(|chunk| {
                    chunk
                        .rows
                        .rows()
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };

        let first_rows = render(&mut app, 0);
        let tick_rows = render(&mut app, 4);
        let first_mark = SPINNER
            .iter()
            .find(|mark| first_rows.contains(**mark))
            .expect("first running frame has a spinner");
        let tick_mark = SPINNER
            .iter()
            .find(|mark| tick_rows.contains(**mark))
            .expect("second running frame has a spinner");
        assert_ne!(
            first_mark, tick_mark,
            "two dispatcher frames must show different spinner glyphs"
        );
        assert_eq!(
            tool_lines_renders(),
            1,
            "two spinner frames render static tool rows only on the cold frame"
        );

        // Updated in place, as the transcript fold does: the entry — and the
        // expansion keyed by it — is the same one, only its content changed.
        let entry = &mut app.transcript_mut()[0];
        entry.kind = append.kind;
        entry.refresh_hash();
        let append_rows = render(&mut app, 0);
        assert_ne!(
            first_rows, append_rows,
            "content append changes rendered rows"
        );
        assert_eq!(
            tool_lines_renders(),
            2,
            "content append rebuilds static tool rows once"
        );

        let entry = &mut app.transcript_mut()[0];
        entry.kind = settled.kind;
        entry.refresh_hash();
        let settled_rows = render(&mut app, 3);
        let settled_tick_rows = render(&mut app, 6);
        assert!(settled_rows.contains('✓'));
        assert!(!settled_rows.contains(*first_mark));
        assert_eq!(settled_rows, settled_tick_rows, "settled rows stay cached");
        assert_eq!(
            tool_lines_renders(),
            3,
            "completion rebuilds static tool rows once and settled ticks reuse them"
        );

        app.transcript_mut()[0] = running;
        let cancelled_running_rows = render(&mut app, 0);
        assert!(
            SPINNER
                .iter()
                .any(|mark| cancelled_running_rows.contains(mark)),
            "the warmed cancellation case starts with running chrome"
        );
        hrdr_agent::settle_restored_entries(app.transcript_mut());
        let cancelled_rows = render(&mut app, 0);
        assert!(
            cancelled_rows.contains('✗'),
            "settlement must invalidate the running body and render failure: {cancelled_rows}"
        );
        assert!(
            !SPINNER.iter().any(|mark| cancelled_rows.contains(mark)),
            "no running marker may survive settlement: {cancelled_rows}"
        );
    }

    // ── cached_block ───────────────────────────────────────────────────────────

    /// A block is its body *plus the chrome around it*, and the chrome can
    /// change while the body does not: the block after it turns out to be
    /// untinted so the bottom pad is dropped, or the block kind picks a
    /// different background. All of that is invisible to the body key, so
    /// `chrome_hash` carries it — and a block whose chrome changed must be
    /// re-rendered.
    #[test]
    fn cached_block_keys_on_the_chrome_around_the_body() {
        BLOCK_CACHE.with(|c| c.borrow_mut().clear());

        let body_key = (0x3333, 80, false, false, false);
        let none: &[Lent] = &[];
        let h = chrome_hash(BlockKind::User, none, false);
        assert_ne!(
            h,
            chrome_hash(BlockKind::User, none, true),
            "dropping the bottom pad must change the hash"
        );
        assert_ne!(
            h,
            chrome_hash(BlockKind::Assistant, none, false),
            "the block kind picks the background — it must change the hash"
        );

        let stale = vec![Line::from(Span::raw("with 1m ago"))];
        let fresh = vec![Line::from(Span::raw("with 2m ago"))];
        let first = cached_block(0, 5, (body_key, h), || Rc::new(stale.clone()));
        assert_eq!(*first, stale);
        let second = cached_block(0, 5, (body_key, h), || Rc::new(fresh.clone()));
        assert_eq!(
            *second, stale,
            "same body, same chrome → the block is reused"
        );
    }

    /// The header's logo animates every frame, so its block is never cached — the
    /// frame it would serve is the one before. Instead its *height* is remembered,
    /// and the rows are built only when the viewport actually reaches them.
    ///
    /// It is the most expensive block in the transcript (a span per glyph of the
    /// logo), and in any session long enough to scroll it off the top, it is rows
    /// nobody is looking at. Measuring must not build it; painting must.
    #[test]
    fn a_lazy_block_is_measured_without_being_built() {
        use std::cell::Cell;

        let builds = Rc::new(Cell::new(0));
        let counter = Rc::clone(&builds);
        let chunk = ChunkRows::Lazy {
            height: 7,
            build: Box::new(move || {
                counter.set(counter.get() + 1);
                Rc::new(vec![Line::from(Span::raw("logo"))])
            }),
        };

        // Placing the viewport asks every block how tall it is. That must be free.
        assert_eq!(chunk.height(), 7);
        assert_eq!(chunk.height(), 7);
        assert_eq!(builds.get(), 0, "measuring must not lay the block out");

        // Painting it does build it — and rebuilds it each frame, which is what
        // keeps the animation moving.
        let rows = chunk.rows();
        assert_eq!(rows.len(), 1);
        chunk.rows();
        assert_eq!(
            builds.get(),
            2,
            "a painted block is laid out afresh each frame"
        );
    }
}

/// Block chrome + tool detail routing — the parts of the transcript renderer
/// that don't need a live `App`.
#[cfg(test)]
mod block_tests {
    use super::*;

    /// Total display width of a rendered line.
    fn w(line: &Line<'_>) -> usize {
        line.spans.iter().map(Span::width).sum()
    }

    /// The rendered text of a line, padding included.
    fn text(line: &Line<'_>) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    /// Every block is padded on all four sides: a blank row above and below, one
    /// column of background either side of the content, and every row filled to
    /// the full block width so the background paints a solid rectangle.
    ///
    /// Regression: dropping the top/bottom rows (or the right-hand fill) makes
    /// user prompts and tool blocks bleed into the terminal background — the
    /// visual separation between transcript entries disappears.
    #[test]
    fn render_block_pads_all_four_sides() {
        let body = vec![Line::from(Span::raw("hi"))];
        let lines = render_block(body, 10, Color::Blue, None);

        assert_eq!(lines.len(), 3, "1 body row + a blank row above and below");
        assert_eq!(text(&lines[0]).trim(), "", "top pad row is blank");
        assert_eq!(text(&lines[2]).trim(), "", "bottom pad row is blank");
        let body_row = text(&lines[1]);
        assert!(
            body_row.starts_with(&" ".repeat(BLOCK_PAD_X)),
            "BLOCK_PAD_X columns of left padding: {body_row:?}"
        );
        assert_eq!(body_row.trim(), "hi");
        assert!(
            body_row.ends_with(&" ".repeat(BLOCK_PAD_X)),
            "at least BLOCK_PAD_X columns on the right: {body_row:?}"
        );
        for line in &lines {
            assert_eq!(w(line), 10, "every row fills the block width");
            for span in &line.spans {
                assert_eq!(
                    span.style.bg,
                    Some(Color::Blue),
                    "every span carries the bg"
                );
            }
        }
    }

    /// A body line longer than the content width wraps *inside* the block: every
    /// continuation row keeps the left padding and the background.
    ///
    /// Regression: letting ratatui re-wrap the padded line put continuation rows
    /// at column 0 with no background — the stats line visibly broke out of its
    /// block.
    #[test]
    fn render_block_wraps_long_lines_inside_the_block() {
        let body = vec![Line::from(Span::raw("aaa bbb ccc ddd"))];
        let lines = render_block(body, 12, Color::Blue, None); // content width 8
        assert!(lines.len() > 3, "the long line wrapped: {lines:?}");
        let pad = " ".repeat(BLOCK_PAD_X);
        for line in &lines {
            assert_eq!(w(line), 12, "every row still fills the block width");
            assert!(text(line).starts_with(&pad), "left padding on every row");
            for span in &line.spans {
                assert_eq!(span.style.bg, Some(Color::Blue));
            }
        }
        let rows: Vec<String> = lines.iter().map(text).collect();
        assert_eq!(
            rows[1].trim_end(),
            format!("{pad}aaa bbb"),
            "breaks at whitespace"
        );
    }

    /// Wrapping prefers a whitespace break, hard-breaks a word too long to fit,
    /// and measures in display columns so wide glyphs don't overshoot the row.
    #[test]
    fn wrap_spans_breaks_on_words_then_falls_back_to_a_hard_break() {
        let row_text =
            |r: &Vec<Span<'static>>| -> String { r.iter().map(|s| s.content.as_ref()).collect() };

        // Short enough: one row, untouched.
        assert_eq!(wrap_spans(vec![Span::raw("abc")], 8).len(), 1);

        // Word break.
        let rows = wrap_spans(vec![Span::raw("aaa bbb ccc")], 8);
        let texts: Vec<String> = rows.iter().map(row_text).collect();
        assert_eq!(texts, vec!["aaa bbb ", "ccc"]);

        // No whitespace to break on → hard break at the row width.
        let rows = wrap_spans(vec![Span::raw("aaaaaaaaaaaa")], 4);
        let texts: Vec<String> = rows.iter().map(row_text).collect();
        assert_eq!(texts, vec!["aaaa", "aaaa", "aaaa"]);

        // CJK glyphs are two columns wide: 2 per 4-column row, not 4.
        let rows = wrap_spans(vec![Span::raw("日本語だ")], 4);
        let texts: Vec<String> = rows.iter().map(row_text).collect();
        assert_eq!(texts, vec!["日本", "語だ"]);
        for r in &rows {
            assert!(r.iter().map(Span::width).sum::<usize>() <= 4);
        }
    }

    /// Wrapping preserves each span's style across the break, and coalesces
    /// same-style runs rather than emitting one span per character.
    #[test]
    fn wrap_spans_preserves_styles_across_the_break() {
        let red = Style::default().fg(Color::Red);
        let blue = Style::default().fg(Color::Blue);
        let rows = wrap_spans(
            vec![Span::styled("aaaa", red), Span::styled("bbbb", blue)],
            4,
        );
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].len(), 1, "one coalesced span, not four");
        assert_eq!(rows[0][0].style.fg, Some(Color::Red));
        assert_eq!(rows[1][0].style.fg, Some(Color::Blue));
    }

    /// An empty body renders nothing at all — no stray padded rows for entries
    /// that produced no content (e.g. an assistant message before its first token).
    #[test]
    fn render_block_of_an_empty_body_is_empty() {
        assert!(render_block(Vec::new(), 20, Color::Reset, None).is_empty());
    }

    /// A chunk of `n` rows, each naming its own index.
    fn rows_chunk(tag: &str, n: usize) -> Chunk<'static> {
        let rows: Vec<Line<'static>> = (0..n)
            .map(|i| Line::from(Span::raw(format!("{tag}{i}"))))
            .collect();
        Chunk::plain(ChunkRows::Ready(Rc::new(rows)), None)
    }

    fn row_text(line: &Line<'_>) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    /// The viewport copies a SCREENFUL, never a blockful. A block is not bounded
    /// by the screen — one large `read` result or diff is tens of thousands of
    /// rows — and copying all of them per frame is what made a big block on
    /// screen lag every keystroke.
    #[test]
    fn the_viewport_copies_one_screen_of_rows_not_the_whole_block() {
        let chunks = vec![rows_chunk("a", 20_000)];
        let rows = viewport_rows(&chunks, 5_000, 30);
        assert_eq!(rows.len(), 30, "copied more than the viewport holds");
        assert_eq!(
            row_text(&rows[0]),
            "a5000",
            "window started at the wrong row"
        );
        assert_eq!(row_text(&rows[29]), "a5029");
    }

    /// The window spans blocks: it starts partway into the first and stops
    /// partway into the last, which is what scrolling between two blocks does.
    #[test]
    fn the_viewport_window_spans_consecutive_blocks() {
        let chunks = vec![rows_chunk("a", 4), rows_chunk("b", 4)];
        let rows = viewport_rows(&chunks, 3, 3);
        let text: Vec<String> = rows.iter().map(row_text).collect();
        assert_eq!(text, vec!["a3", "b0", "b1"]);
    }

    /// Fewer rows available than the viewport holds — a short transcript — is
    /// not an error and must not pad or loop.
    #[test]
    fn the_viewport_takes_what_there_is_when_the_rows_run_out() {
        let chunks = vec![rows_chunk("a", 2)];
        assert_eq!(viewport_rows(&chunks, 0, 30).len(), 2);
        // Skipping past the end yields nothing rather than underflowing.
        assert!(viewport_rows(&chunks, 99, 30).is_empty());
    }

    /// Content is laid out at width minus one padding column per side, so a body
    /// line that exactly fills `inner_width` still leaves both margins intact.
    #[test]
    fn inner_width_reserves_the_padding_on_each_side() {
        assert_eq!(inner_width(12) as usize, 12 - BLOCK_PAD_X * 2);
        // Degenerate widths must not underflow or produce a zero-width layout.
        assert_eq!(inner_width(BLOCK_PAD_X * 2), 1);
        assert_eq!(inner_width(0), 1);

        // A body line that exactly fills the content width still leaves both
        // margins intact.
        let inner = inner_width(12) as usize;
        let body = vec![Line::from(Span::raw("x".repeat(inner)))];
        let lines = render_block(body, 12, Color::Reset, None);
        let pad = " ".repeat(BLOCK_PAD_X);
        assert_eq!(
            text(&lines[1]),
            format!("{pad}{}{pad}", "x".repeat(inner)),
            "BLOCK_PAD_X bg columns either side"
        );
    }

    /// `truncate_spans` cuts by display columns: a span that ends exactly on the
    /// boundary is kept whole, one that would straddle it is dropped rather than
    /// split, and a character is never cut in half.
    #[test]
    fn truncate_spans_cuts_at_column_boundaries() {
        let joined = |spans: Vec<Span<'static>>| -> String {
            spans.iter().map(|span| span.content.as_ref()).collect()
        };

        // Exactly at the boundary: nothing is dropped and nothing more is taken.
        assert_eq!(joined(truncate_spans(vec![Span::raw("abcd")], 4)), "abcd");
        // A wide glyph needs two columns, so the one that would straddle the
        // boundary is dropped whole instead of half-painted.
        assert_eq!(
            joined(truncate_spans(vec![Span::raw("ab界")], 3)),
            "ab",
            "a two-column glyph does not fit in the last column"
        );
        assert_eq!(
            joined(truncate_spans(vec![Span::raw("ab界")], 4)),
            "ab界",
            "and it fits whole when there is room"
        );
        // The cut is per character, never per byte: a multi-byte one-column char
        // is kept or dropped as a unit.
        assert_eq!(joined(truncate_spans(vec![Span::raw("aé")], 1)), "a");

        // Degenerate inputs draw nothing rather than panicking.
        assert!(truncate_spans(Vec::new(), 5).is_empty());
        assert!(truncate_spans(vec![Span::raw("text")], 0).is_empty());
    }

    /// The failure marker keeps its own columns even when the line fills the row:
    /// truncating the pair afterwards would cut exactly what has to be visible.
    #[test]
    fn the_failure_marker_is_not_truncated_away_by_a_full_width_line() {
        let inner = 60;
        let line = vec![Span::raw("y".repeat(inner))];
        let spans = custom_status_spans(&line, Some("exited with 3"), inner, Color::Reset);
        let text: String = spans.iter().map(|span| span.content.as_ref()).collect();
        assert!(
            text.ends_with(" status line failed (exited with 3)"),
            "the marker survives a full row: {text:?}"
        );
        assert!(
            text.starts_with('y'),
            "the line keeps what is left: {text:?}"
        );
        assert_eq!(spans.iter().map(Span::width).sum::<usize>(), inner);
    }

    /// A command that never produced a line still says why: the marker is the
    /// whole row, in place of the native bar.
    #[test]
    fn without_a_line_the_failure_is_the_whole_row() {
        let spans = custom_status_spans(&[], Some("no output"), 40, Color::Reset);
        let text: String = spans.iter().map(|span| span.content.as_ref()).collect();
        assert_eq!(text, " status line failed (no output)");
    }

    /// A row too narrow for the marker cuts it to fit rather than writing past
    /// the row.
    #[test]
    fn a_failure_marker_wider_than_the_row_is_cut_to_it() {
        let spans = custom_status_spans(&[], Some("timed out after 2s"), 10, Color::Reset);
        assert_eq!(spans.iter().map(Span::width).sum::<usize>(), 10);
    }

    /// Backgrounds by kind: the model's voice (output + thinking) sits on the
    /// terminal background, a tool call shares the prompt's, and the remaining
    /// surfaces are mutually distinct so a reader can see where blocks start and
    /// stop.
    #[test]
    fn block_kinds_have_the_right_backgrounds() {
        let t = Theme::default();

        // No override for the banner, the model's output, or its thinking.
        assert_eq!(BlockKind::Header.bg(&t), Color::Reset);
        assert_eq!(BlockKind::Assistant.bg(&t), Color::Reset);
        assert_eq!(BlockKind::Reasoning.bg(&t), Color::Reset);

        // A tool call is part of the user's turn, so it shares that background.
        assert_eq!(BlockKind::Tool.bg(&t), t.user_bg);
        assert_eq!(BlockKind::Queued.bg(&t), t.user_bg);
        assert_eq!(BlockKind::User.bg(&t), t.user_bg);

        assert_eq!(BlockKind::Command.bg(&t), t.command_bg);
        assert_eq!(BlockKind::Stats.bg(&t), t.stats_bg);

        // The tinted surfaces differ from each other and from the terminal.
        let bgs = [
            BlockKind::User.bg(&t),
            BlockKind::Command.bg(&t),
            BlockKind::Stats.bg(&t),
        ];
        for (i, a) in bgs.iter().enumerate() {
            assert_ne!(*a, Color::Reset, "tinted blocks carry their own bg");
            for b in &bgs[i + 1..] {
                assert_ne!(a, b, "block backgrounds must differ: {bgs:?}");
            }
        }
    }

    /// A one-content-row block of `kind`, rendered fresh (never cached, so these
    /// tests can't serve each other's rows out of the thread-local cache).
    fn test_block(kind: BlockKind) -> PendingBlock {
        PendingBlock {
            idx: 0,
            kind,
            body: BodySource::Cached(Rc::new(vec![Line::from(Span::raw("x"))])),
            lent: Vec::new(),
            body_key: (0, 10, false, false, false),
            tool_idx: None,
            msgs: 0,
        }
    }

    /// The rows a list of chunks paints, in order.
    fn flatten(chunks: &[Chunk]) -> Vec<Line<'static>> {
        chunks
            .iter()
            .flat_map(|c| c.rows.rows().iter().cloned().collect::<Vec<_>>())
            .collect()
    }

    /// The gap between two blocks, for every pairing of tinted / untinted.
    ///
    /// Each block carries a blank padded row above and below, so a naive
    /// concatenation always yields two blank rows between them. The rule tunes
    /// that: a separator is added between two tinted blocks (whose pads carry
    /// their backgrounds and would otherwise merge into one slab), and one pad
    /// is dropped between two untinted ones (two plain blanks is one too many).
    #[test]
    fn the_gap_between_blocks_depends_on_both_backgrounds() {
        let theme = Theme::default();
        // A tinted kind without a left bar, so a content row is exactly "x".
        let tinted = BlockKind::Command;
        let plain = BlockKind::Assistant; // Color::Reset
        assert_ne!(tinted.bg(&theme), Color::Reset);
        assert!(tinted.border(&theme).is_none());
        assert_eq!(plain.bg(&theme), Color::Reset);

        // Paint `first`, then `second`, and count the blank rows between their
        // one content row each.
        let gap = |first: BlockKind, second: Option<BlockKind>| -> usize {
            let mut chunks = Vec::new();
            let mut starts = Vec::new();
            flush(
                &mut chunks,
                &mut starts,
                Some(test_block(first)),
                second.map(|k| k.bg(&theme)),
                10,
                &theme,
                DynamicFrame {
                    app: None,
                    now: jiff::Timestamp::now(),
                    spinner: SPINNER[0],
                },
            );
            let after_first: usize = chunks.iter().map(|c| c.rows.height()).sum();
            if let Some(second) = second {
                flush(
                    &mut chunks,
                    &mut starts,
                    Some(test_block(second)),
                    None,
                    10,
                    &theme,
                    DynamicFrame {
                        app: None,
                        now: jiff::Timestamp::now(),
                        spinner: SPINNER[0],
                    },
                );
            }
            let out = flatten(&chunks);
            // Rows after the first block's content row, before the second's.
            let content = |l: &Line<'_>| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
                    .trim()
                    .to_string()
            };
            let first_content = out.iter().position(|l| content(l) == "x").unwrap();
            let next_content = out
                .iter()
                .skip(after_first)
                .position(|l| content(l) == "x")
                .map(|i| i + after_first)
                .unwrap_or(out.len());
            next_content - first_content - 1
        };

        // tinted → tinted: bottom pad + separator + top pad.
        assert_eq!(
            gap(tinted, Some(tinted)),
            3,
            "two tinted blocks merge without a separator"
        );
        // untinted → untinted: one pad is dropped.
        assert_eq!(gap(plain, Some(plain)), 1, "a thought and its output");
        // Mixed: the two pads already read as one gap.
        assert_eq!(gap(tinted, Some(plain)), 2, "tinted → untinted");
        assert_eq!(gap(plain, Some(tinted)), 2, "untinted → tinted");

        // Nothing follows: neither kind trails a separator of its own. The blank
        // row between the transcript and the input pane is the layout's, not the
        // last block's — so a tinted block ends flush with its own bottom pad.
        let trailing = |kind: BlockKind| -> usize {
            let mut chunks = Vec::new();
            let mut starts = Vec::new();
            flush(
                &mut chunks,
                &mut starts,
                Some(test_block(kind)),
                None,
                10,
                &theme,
                DynamicFrame {
                    app: None,
                    now: jiff::Timestamp::now(),
                    spinner: SPINNER[0],
                },
            );
            flatten(&chunks).len() - 2 // minus the content row and the top pad
        };
        assert_eq!(trailing(tinted), 1, "bottom pad only");
        assert_eq!(trailing(plain), 1, "bottom pad only");
    }

    /// `flush` still records which chunk a block's messages start at and, for a
    /// tool call, which chunk a click can land on — even as the gap rules shift
    /// rows around.
    #[test]
    fn flush_records_message_starts_and_tool_chunks() {
        let theme = Theme::default();
        let mut chunks = vec![separator()]; // something already painted
        let mut starts = Vec::new();
        let mut block = test_block(BlockKind::Tool);
        block.tool_idx = Some(7);
        block.msgs = 2; // a block carrying a borrowed assistant label
        flush(
            &mut chunks,
            &mut starts,
            Some(block),
            None,
            10,
            &theme,
            DynamicFrame {
                app: None,
                now: jiff::Timestamp::now(),
                spinner: SPINNER[0],
            },
        );
        assert_eq!(starts, vec![1, 1], "both messages start at the block");
        let tools: Vec<_> = chunks
            .iter()
            .enumerate()
            .filter_map(|(i, c)| c.tool_idx.map(|idx| (i, idx)))
            .collect();
        assert_eq!(tools, vec![(1, 7)], "the tool block is chunk 1");
        assert!(chunks[1].rows.height() > 1, "the tool block spans rows");
    }

    /// **Every row a block emits is exactly one screen row.**
    ///
    /// `render_block` wraps each body line to the block's inner width and pads it
    /// out to the full render width, so nothing it produces can wrap again at that
    /// width. The frame leans on this: it places the viewport by *counting* rows
    /// (`cum` in `draw_transcript`) instead of re-wrapping the transcript, which is
    /// what keeps a long session's frame cost flat. If a block ever emitted a row
    /// wider than the render width, that row would wrap on screen, every row below
    /// it would sit one line lower than the scroll math believes, and clicks on
    /// tool blocks would land on the wrong entry.
    #[test]
    fn every_block_row_is_exactly_one_screen_row() {
        let theme = Theme::default();
        let width = 24usize;
        // A long unbroken word, a long sentence, a CJK run (two columns per glyph)
        // and an empty line — every way a body line could overshoot the width.
        let body = vec![
            Line::from(Span::raw("supercalifragilisticexpialidocious")),
            Line::from(Span::raw("the quick brown fox jumps over the lazy dog")),
            Line::from(Span::raw("日本語のテキストは全角です")),
            Line::raw(""),
        ];
        for kind in [BlockKind::User, BlockKind::Assistant, BlockKind::Command] {
            let rows = render_block(body.clone(), width, kind.bg(&theme), kind.border(&theme));
            for line in &rows {
                let w: usize = line.spans.iter().map(Span::width).sum();
                assert_eq!(
                    w, width,
                    "every block row must fill exactly the render width: {line:?}"
                );
            }
        }
    }

    /// The tool header always leads with a status mark that reflects the call's
    /// state: running (a SPINNER frame), succeeded, or failed.
    #[test]
    fn tool_header_mark_tracks_call_status() {
        let t = Theme::default();
        let head = |ok, done| {
            let lines = tool_lines(
                &t,
                true,
                "ls",
                r#"{"path":"src"}"#,
                "",
                ToolState {
                    ok,
                    done,
                    frame: "⠋",
                    detail_open: false,
                },
                80,
            );
            text(&lines[0])
        };
        assert!(
            head(false, false).starts_with('⠋'),
            "running with SPINNER frame"
        );
        assert!(head(true, true).starts_with('✓'), "succeeded");
        assert!(head(false, true).starts_with('✗'), "failed");
        // The headline follows the tool name on the same row.
        assert!(head(true, true).contains("ls src"));
    }

    #[test]
    fn edit_backlog_headline_uses_the_requested_path_style() {
        let t = Theme::default();
        for style in [true, false] {
            let lines = tool_lines(
                &t,
                style,
                "edit",
                r#"{"path":"docs/backlog.md"}"#,
                "",
                ToolState {
                    ok: true,
                    done: true,
                    frame: "",
                    detail_open: false,
                },
                80,
            );
            let expected = if cfg!(windows) && !style {
                r"✓ edit docs\backlog.md"
            } else {
                "✓ edit docs/backlog.md"
            };
            assert_eq!(text(&lines[0]), expected);
        }
    }

    /// Ratatui measures a `\t` as one cell and draws nothing, so tab-indented
    /// text clumps against the margin. Every path that turns raw bytes into a
    /// block-body span must expand tabs first.
    ///
    /// Regression: only `text_lines` did, so a `read` of a tab-indented file,
    /// a `!command`'s output, and a diff all still clumped — the paths that
    /// carry the most tab-indented text of any in the app.
    #[test]
    fn every_body_path_expands_tabs() {
        let t = Theme::default();
        let indented = "fn main() {\n\tlet x = 1;\n}";

        // A finished tool result (a `read`, a shell run, a diff).
        let result = tool_lines(
            &t,
            true,
            "read",
            r#"{"path":"a.rs"}"#,
            indented,
            ToolState {
                ok: true,
                done: true,
                frame: "⠋",
                detail_open: false,
            },
            80,
        );
        let body = result.iter().map(text).collect::<Vec<_>>().join("\n");
        assert!(body.contains("    let x = 1;"), "result lines: {body}");
        assert!(!body.contains('\t'), "no raw tab survives: {body}");

        // A shell block's command rows.
        let shell = tool_lines(
            &t,
            true,
            "shell",
            "{\"command\":\"if true; then\\n\\techo hi\\nfi\"}",
            "",
            ToolState {
                ok: true,
                done: true,
                frame: "⠋",
                detail_open: false,
            },
            80,
        );
        let body = shell.iter().map(text).collect::<Vec<_>>().join("\n");
        assert!(body.contains("    echo hi"), "shell command rows: {body}");

        // A still-running call, whose live tail is a different loop.
        let live = tool_lines(
            &t,
            true,
            "shell",
            r#"{"command":"x"}"#,
            indented,
            ToolState {
                ok: false,
                done: false,
                frame: "⠋",
                detail_open: false,
            },
            80,
        );
        let body = live.iter().map(text).collect::<Vec<_>>().join("\n");
        assert!(body.contains("    let x = 1;"), "live tail: {body}");

        // A `write` body, which is syntax-highlighted rather than plain.
        let code = highlight_lines("rs", indented, Color::Reset);
        let body = code.iter().map(text).collect::<Vec<_>>().join("\n");
        assert!(body.contains("    let x = 1;"), "highlighted code: {body}");
        assert!(!body.contains('\t'), "no raw tab survives: {body}");
    }

    /// Shell calls render the command verbatim on its own rows, with the
    /// command's output below it. No `$ ` prompt — the block's header says
    /// `shell` already.
    #[test]
    fn shell_tool_shows_the_command_then_its_output() {
        let t = Theme::default();
        let lines = tool_lines(
            &t,
            true,
            "shell",
            r#"{"command":"ls\nwc -l"}"#,
            "a.rs\nb.rs",
            ToolState {
                ok: true,
                done: true,
                frame: "",
                detail_open: false,
            },
            80,
        );
        let rows: Vec<String> = lines.iter().map(text).collect();
        assert_eq!(rows[0].trim(), "✓ shell", "no args preview on the header");
        assert_eq!(rows[1], "ls", "the command, verbatim");
        assert_eq!(rows[2], "wc -l", "its continuation lines too");
        assert_eq!(rows[3], "a.rs");
        assert_eq!(rows[4], "b.rs");
    }

    /// A shell description replaces the command on the header and folds the
    /// command behind the call until the call's detail is opened; the existing
    /// no-description test pins the always-visible command as before.
    #[test]
    fn shell_tool_shows_its_description_on_the_header_and_folds_the_command() {
        let t = Theme::default();
        let render = |detail_open: bool| -> Vec<String> {
            tool_lines(
                &t,
                true,
                "shell",
                r#"{"command":"ls\nwc -l","description":"Count files"}"#,
                "a.rs",
                ToolState {
                    ok: true,
                    done: true,
                    frame: "",
                    detail_open,
                },
                80,
            )
            .iter()
            .map(text)
            .collect()
        };
        let folded = render(false);
        assert_eq!(folded[0].trim(), "✓ shell Count files");
        assert_eq!(folded[1], "a.rs", "command hidden until opened: {folded:?}");
        assert_eq!(folded.len(), 2, "no command rows while folded: {folded:?}");
        let opened = render(true);
        assert_eq!(opened[0].trim(), "✓ shell Count files");
        assert_eq!(opened[1], "ls");
        assert_eq!(opened[2], "wc -l");
        assert_eq!(opened[3], "a.rs");
    }

    /// A `write` shows the file name and the contents it wrote — not the unified
    /// diff the tool returns, which would repeat them.
    #[test]
    fn write_tool_shows_the_path_and_the_file_contents() {
        let t = Theme::default();
        let args = r#"{"path":"a.rs","content":"fn main() {}\n"}"#;
        let diff_result = "--- a/a.rs\n+++ b/a.rs\n+fn main() {}";
        let rows: Vec<String> = tool_lines(
            &t,
            true,
            "write",
            args,
            diff_result,
            ToolState {
                ok: true,
                done: true,
                frame: "",
                detail_open: false,
            },
            80,
        )
        .iter()
        .map(text)
        .collect();
        assert!(rows[0].contains("write a.rs"));
        // Contents render raw: no gutter, no width fill, no language bar. The
        // block's own padding is the only indent the reader sees.
        assert_eq!(rows[1], "fn main() {}", "raw contents: {rows:?}");
        assert!(
            !rows.iter().any(|r| r.trim() == "rs"),
            "no language tag bar: {rows:?}"
        );
        assert!(
            !rows.iter().any(|r| r.contains("+++ b/a.rs")),
            "the result diff is not repeated: {rows:?}"
        );
    }

    /// Indented file contents keep their own indentation exactly — the renderer
    /// must not add to it, or every written file reads as over-indented.
    #[test]
    fn write_tool_preserves_the_files_own_indentation() {
        let t = Theme::default();
        let args = r#"{"path":"a.rs","content":"fn main() {\n    let x = 1;\n}"}"#;
        let rows: Vec<String> = tool_lines(
            &t,
            true,
            "write",
            args,
            "",
            ToolState {
                ok: true,
                done: true,
                frame: "",
                detail_open: false,
            },
            80,
        )
        .iter()
        .map(text)
        .collect();
        assert_eq!(rows[1], "fn main() {");
        assert_eq!(rows[2], "    let x = 1;", "4 spaces, not 5 or 6");
        assert_eq!(rows[3], "}");
    }

    /// `agent` (and any MCP tool) renders its args as aligned `key  value` rows
    /// under the tool's name — the header carries no JSON.
    ///
    /// Regression: the header line was `✓ agent {"agent": "explore", …}`.
    #[test]
    fn a_task_call_shows_aligned_detail_rows_under_its_name() {
        let t = Theme::default();
        let args = r#"{"agent":"explore","description":"Explore hrdr-editor","prompt":"line one\nline two"}"#;
        let rows: Vec<String> = tool_lines(
            &t,
            true,
            "agent",
            args,
            "",
            ToolState {
                ok: true,
                done: true,
                frame: "",
                detail_open: false,
            },
            80,
        )
        .iter()
        .map(text)
        .collect();

        assert_eq!(rows[0], "✓ agent", "no args on the header line");
        // Keys padded to the widest ("description"), values aligned after it.
        assert_eq!(rows[1], "agent        explore");
        assert_eq!(rows[2], "description  Explore hrdr-editor");
        assert_eq!(rows[3], "prompt       line one line two", "one row per arg");
        assert_eq!(rows.len(), 4);
    }

    /// The group summary counts the calls and breaks them down by tool name in
    /// the order they appear, and flags a still-running call (spinner) and a
    /// failed one (✗) for the header's mark. The wording follows the group's
    /// state: `ran 2 commands` once settled, `running 2 commands` while any
    /// call is still going.
    #[test]
    fn tool_group_summary_counts_and_flags() {
        let entry = |id: &str, name: &str, ok: bool, done: bool| {
            Entry::now(EntryKind::Tool {
                id: id.into(),
                name: name.into(),
                args: "{}".into(),
                result: String::new(),
                ok,
                done,
            })
        };
        let (sections, running, all_ok) = tool_group_summary(&[
            entry("a", "shell", true, true),
            entry("b", "read", true, true),
            entry("c", "shell", false, true),
        ]);
        assert_eq!(
            sections,
            vec!["ran 2 commands", "read 1 file"],
            "verb phrases in first-seen order, no tool total"
        );
        assert!(!running, "nothing is unfinished");
        assert!(!all_ok, "a failed call fails the group");

        let (sections, running, _) = tool_group_summary(&[
            entry("a", "shell", true, false),
            entry("b", "read", true, true),
            entry("c", "grep", true, true),
            entry("d", "ls", true, true),
        ]);
        assert!(running, "an unfinished call shows the spinner");
        assert_eq!(
            sections,
            vec![
                "running 1 command",
                "reading 1 file",
                "searching for 1 pattern",
                "listing 1 directory",
            ],
            "progressive while a call is still going"
        );

        // A lone command call reads `loaded 1 command`, not a bare tool name.
        let (sections, ..) = tool_group_summary(&[entry("s", "command", true, true)]);
        assert_eq!(sections, vec!["loaded 1 command"]);

        // Pluralization: 2 of each, and `directory` → `directories`.
        let (sections, ..) = tool_group_summary(&[
            entry("a", "shell", true, true),
            entry("b", "ls", true, true),
            entry("c", "ls", true, true),
        ]);
        assert_eq!(sections, vec!["ran 1 command", "listed 2 directories"]);
    }

    /// `human_duration` — the thought's length in the folded summary — uses
    /// the same compound units as `relative_time_since`, rounding up to a
    /// whole second.
    #[test]
    fn human_duration_formats_compound_units() {
        assert_eq!(human_duration(0), "0s");
        assert_eq!(human_duration(500), "1s"); // rounds up
        assert_eq!(human_duration(9_000), "9s");
        assert_eq!(human_duration(9_500), "10s"); // rounds up
        assert_eq!(human_duration(60_000), "1m");
        assert_eq!(human_duration(92_000), "1m 32s");
        assert_eq!(human_duration(3_600_000), "1h");
        assert_eq!(human_duration(5_520_000), "1h 32m");
    }

    /// The folded thinking summary reads `{mark} Thinking for 1m 32s` while
    /// the block streams and `{mark} Thought for 1m 32s` once it settles —
    /// mark and verb changing on one line, no age.
    #[test]
    fn thinking_summary_lines_settled_and_running() {
        let theme = Theme::default();
        let entry = Entry::now(EntryKind::Reasoning {
            text: "secret".into(),
            took_ms: Some(92_000),
        });
        let now = jiff::Timestamp::now();
        let settled = thinking_summary_lines(&entry, Some(92_000), now, "⠋", &theme, 80);
        assert_eq!(settled.len(), 1, "one line, however the clock ticks");
        let line = settled[0].to_string();
        assert_eq!(
            line, "✓ Thought for 1m 32s",
            "the settled summary is exactly mark + verb + duration, no age: {line:?}"
        );

        // While streaming: the loader mark, the progressive verb, no age.
        let running = thinking_summary_lines(&entry, None, now, "⠋", &theme, 80);
        let line = running[0].to_string();
        assert!(
            line.starts_with('⠋'),
            "the loader marks a running thought: {line:?}"
        );
        assert!(line.contains("Thinking for"), "progressive verb: {line:?}");
        assert!(!line.contains("Thought"), "not the settled verb: {line:?}");
    }

    /// A tool run spans consecutive collapsible calls AND the invisible entries
    /// between them — an empty assistant turn (the marker a tool-only turn
    /// leaves behind) — so a call that arrives after one merges into the group
    /// already open. A visible entry (an `edit`/`replace` call, a user prompt,
    /// text, reasoning, stats) ends the run.
    #[test]
    fn a_tool_run_spans_calls_and_absorbs_turn_markers() {
        let entry = |id: &str, name: &str| {
            Entry::now(EntryKind::Tool {
                id: id.into(),
                name: name.into(),
                args: "{}".into(),
                result: String::new(),
                ok: true,
                done: true,
            })
        };
        // [shell][read] — one run of two.
        let mut t = vec![entry("a", "shell"), entry("b", "read")];
        assert_eq!(tool_group_end(&t, 0), 2, "the run spans both calls");
        assert_eq!(tool_group_end(&t, 1), 2, "a member ends the same run");

        // [shell][empty assistant turn][read][empty assistant turn][bash]
        // — the empty turns are invisible, so all five fold into one group.
        t.push(Entry::assistant("")); // a tool-only turn's marker
        t.push(entry("c", "read"));
        t.push(Entry::assistant(""));
        t.push(entry("d", "bash"));
        assert_eq!(
            tool_group_end(&t, 0),
            6,
            "empty turn markers merge the runs"
        );

        // [shell][empty assistant][read] is the same span for a member: the
        // run is the group's, not the call's.
        assert_eq!(
            tool_group_end(&t, 2),
            6,
            "a mid-run member ends the same run"
        );

        // An `edit`/`replace` call ends the run — it never groups.
        t.push(entry("e", "edit"));
        assert_eq!(tool_group_end(&t, 0), 6, "edit breaks the group");
        assert_eq!(tool_group_end(&t, 6), 7, "edit is its own run of one");
        t.push(entry("f", "replace"));
        assert_eq!(tool_group_end(&t, 7), 8, "replace is its own run of one");
        // The tool after the edit/replace opens a fresh group.
        t.push(entry("g", "shell"));
        assert_eq!(tool_group_end(&t, 8), 9, "a fresh group after replace");
    }

    /// Loader stats pack into width-bounded lines, breaking between ` · `-joined
    /// segments so a wrapped line never leads with the `·` separator, with the
    /// full content preserved in order — and every wrapped line indented one
    /// cell so it lines up under the spinner instead of starting flush.
    #[test]
    fn loader_segments_pack_between_separators() {
        let segments = vec![
            " ⠦ generating".to_string(),
            "ctx 454016 tok · in/out 454016/85 (5341.4:1)".to_string(),
            "128.2 tok/s (88631 out)".to_string(),
            "ttft 3.70s".to_string(),
            "1074.7s".to_string(),
            "started 20m ago".to_string(),
        ];
        let joined = segments.join(" · ");

        // Wide enough: everything on one line — the first line keeps no indent.
        assert_eq!(pack_loader_segments(&segments, 200), vec![joined.clone()]);

        // Narrow: breaks between segments, each line fits and none starts with
        // the separator, and stripping the indent from the wrapped rows
        // reproduces the original content in order.
        let lines = pack_loader_segments(&segments, 60);
        assert!(lines.len() > 1, "a narrow width must wrap: {lines:?}");
        assert!(
            lines[0].starts_with(" ⠦"),
            "the first line keeps the spinner's own space, nothing added: {:?}",
            lines[0]
        );
        for (i, line) in lines.iter().enumerate() {
            assert!(line.chars().count() <= 60, "each line fits: {line}");
            assert!(
                !line.trim_start().starts_with('·'),
                "no wrapped line starts with the separator: {line}"
            );
            if i > 0 {
                assert!(
                    line.starts_with(' '),
                    "a wrapped line is indented one cell: {line:?}"
                );
            }
        }
        let unindented: Vec<&str> = lines
            .iter()
            .enumerate()
            .map(|(i, l)| {
                if i == 0 {
                    l.as_str()
                } else {
                    l.strip_prefix(' ').unwrap_or(l)
                }
            })
            .collect();
        assert_eq!(
            unindented.join(" · "),
            joined,
            "no content lost or reordered"
        );

        // Empty segments (a missing ttft/started) are dropped, not rendered bare.
        assert_eq!(
            pack_loader_segments(&[" ⠦ inferring".into(), "".into(), "3.0s".into()], 200),
            vec![" ⠦ inferring · 3.0s"]
        );
    }

    /// Rows are measured in display cells: a segment of wide characters (a CJK
    /// session name, say) takes two cells per char, so packing by char count
    /// would run past the row.
    #[test]
    fn loader_segments_pack_by_display_width() {
        let segments = vec![
            " ⠦ generating".to_string(),
            "会话名称很长的会话".to_string(),
        ];
        // " ⠦ generating · " is 16 cells, the name 18: 34 in all, but 25 chars.
        let lines = pack_loader_segments(&segments, 30);
        assert_eq!(
            lines.len(),
            2,
            "34 cells cannot share a 30-cell row: {lines:?}"
        );
        for line in &lines {
            assert!(line.width() <= 30, "each row fits its cells: {line:?}");
        }
    }

    /// An `agent` call's long prompt renders in full — a tool call is either its
    /// group's summary or fully expanded, never a clipped preview.
    #[test]
    fn a_long_detail_value_renders_in_full() {
        let t = Theme::default();
        let prompt = "x".repeat(150);
        let args = format!(r#"{{"prompt":"{prompt}"}}"#);

        let rows: Vec<String> = tool_lines(
            &t,
            true,
            "agent",
            &args,
            "",
            ToolState {
                ok: true,
                done: true,
                frame: "",
                detail_open: false,
            },
            80,
        )
        .iter()
        .map(text)
        .collect();
        assert!(
            rows.iter().any(|r| r.contains(&prompt)),
            "the value row is whole: {rows:?}"
        );
    }

    /// A failed `write` still surfaces the error the tool returned.
    #[test]
    fn failed_write_shows_the_error_result() {
        let t = Theme::default();
        let args = r#"{"path":"a.rs","content":"x"}"#;
        let rows: Vec<String> = tool_lines(
            &t,
            true,
            "write",
            args,
            "Error: denied",
            ToolState {
                ok: false,
                done: true,
                frame: "",
                detail_open: false,
            },
            80,
        )
        .iter()
        .map(text)
        .collect();
        assert!(rows.iter().any(|r| r.contains("Error: denied")), "{rows:?}");
    }

    /// `edit` colors its result as a unified diff: additions in success green,
    /// deletions in error red.
    #[test]
    fn edit_tool_colors_the_patch() {
        let t = Theme::default();
        let args = r#"{"path":"a.rs","old_string":"a","new_string":"b"}"#;
        let lines = tool_lines(
            &t,
            true,
            "edit",
            args,
            "@@ -1 +1 @@\n-a\n+b",
            ToolState {
                ok: true,
                done: true,
                frame: "",
                detail_open: false,
            },
            80,
        );
        assert!(text(&lines[0]).contains("edit a.rs"));
        let color = |i: usize| lines[i].spans[0].style.fg;
        assert_eq!(color(2), Some(t.error), "deletion is red");
        assert_eq!(color(3), Some(t.success), "addition is green");
    }

    /// `replace` gets the same always-full treatment as `edit`: its patch
    /// renders even while the block is collapsed, colored as a unified diff.
    #[test]
    fn replace_tool_renders_its_patch_while_collapsed() {
        let t = Theme::default();
        let lines = tool_lines(
            &t,
            true,
            "replace",
            r#"{"pattern":"a","replace":"b"}"#,
            "@@ -1 +1 @@\n-a\n+b",
            ToolState {
                ok: true,
                done: true,
                frame: "",
                detail_open: false,
            },
            80,
        );
        let rows: Vec<String> = lines.iter().map(text).collect();
        assert!(rows.len() > 1, "not collapsed to one line: {rows:?}");
        assert!(rows[0].contains("replace"), "the name leads: {rows:?}");
        assert_eq!(rows[2], "-a", "the deletion is shown: {rows:?}");
        assert_eq!(lines[2].spans[0].style.fg, Some(t.error), "deletion red");
        assert_eq!(
            lines[3].spans[0].style.fg,
            Some(t.success),
            "addition green"
        );
    }

    /// The `+++`/`---` file headers carry the file's own side: green for the
    /// new file, red for the old — no longer both dim. And the edit summary's
    /// `+N/-N` pair splits so the two counts read at a glance.
    #[test]
    fn diff_headers_and_summary_are_colored_by_side() {
        let t = Theme::default();
        assert_eq!(diff_line_color("--- a/x.rs", &t), t.error, "old file red");
        assert_eq!(
            diff_line_color("+++ b/x.rs", &t),
            t.success,
            "new file green"
        );
        assert_eq!(diff_line_color(" context", &t), t.dim, "context stays dim");

        let spans = split_add_remove(
            "edit applied: +131/-0 lines across 1 hunks",
            t.dim,
            &t,
            Color::Reset,
        );
        let joined: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(joined, "edit applied: +131/-0 lines across 1 hunks");
        assert_eq!(spans[0].style.fg, Some(t.dim), "the lead is the line color");
        assert_eq!(spans[1].style.fg, Some(t.success), "+131 is green");
        assert_eq!(
            spans[2].style.fg,
            Some(t.dim),
            "the slash is the line color"
        );
        assert_eq!(spans[3].style.fg, Some(t.error), "-0 is red");

        // A hunk header's `-1,2 +3,4` has no slash between counts: whole line.
        let hunk = split_add_remove("@@ -1,2 +3,4 @@", t.user, &t, Color::Reset);
        assert_eq!(hunk.len(), 1, "no split: {hunk:?}");
        assert_eq!(hunk[0].style.fg, Some(t.user));
    }

    /// The `[lsp]` diagnostics block of an edit result renders in the error
    /// color — header and indented rows — and ends where the diff resumes.
    #[test]
    fn lsp_diagnostics_block_renders_in_error_color() {
        let t = Theme::default();
        let result = concat!(
            "Replaced 1 occurrence(s) in a.rs\n",
            "[lsp] 1 error in a.rs:\n",
            "  a.rs:3:5 expected &mut [u8], found &mut [u8; 32]\n",
            "--- a/a.rs\n",
            "+++ b/a.rs\n",
        );
        let mut in_lsp = false;
        let lines: Vec<Vec<Span>> = result
            .lines()
            .map(|l| diff_line_spans(l, &t, Color::Reset, &mut in_lsp))
            .collect();
        let fg = |i: usize| lines[i][0].style.fg;
        assert_eq!(fg(0), Some(t.dim), "the replaced line is dim");
        assert_eq!(fg(1), Some(t.error), "the [lsp] header is error-colored");
        assert_eq!(fg(2), Some(t.error), "a diagnostic row is too");
        assert_eq!(fg(3), Some(t.error), "the --- header resumes red");
        assert_eq!(fg(4), Some(t.success), "the +++ header is green");
        assert_eq!(lines[4].len(), 1, "the resumed diff is not lsp-colored");
    }

    /// A running tool shows the live tail of its output, flagged as such.
    #[test]
    fn running_tool_shows_the_live_tail() {
        let t = Theme::default();
        let result: String = (0..TOOL_RESULT_PREVIEW_MAX_ROWS + 2)
            .map(|i| format!("line {i}\n"))
            .collect();
        let rows: Vec<String> = tool_lines(
            &t,
            true,
            "bash",
            r#"{"command":"x"}"#,
            &result,
            ToolState {
                ok: false,
                done: false,
                frame: "⠋",
                detail_open: false,
            },
            80,
        )
        .iter()
        .map(text)
        .collect();
        // 10 result lines, 8 shown live: the 2 oldest are summarized instead.
        assert!(rows[2].contains("live · 2 earlier line(s)"), "{rows:?}");
        assert_eq!(rows[3], "line 2", "{rows:?}");
        assert_eq!(rows.last().unwrap(), "line 9", "newest is last: {rows:?}");
    }

    /// The display rows a running `bash` call's block occupies at a terminal
    /// `width` columns wide, laid out the way the transcript lays it out.
    fn running_block_rows(result: &str, width: usize) -> Vec<String> {
        let t = Theme::default();
        let body = tool_lines(
            &t,
            true,
            "bash",
            r#"{"command":"x"}"#,
            result,
            ToolState {
                ok: false,
                done: false,
                frame: "⠋",
                detail_open: false,
            },
            inner_width(width) as usize,
        );
        render_block(body, width, Color::Reset, None)
            .iter()
            .map(text)
            .collect()
    }

    /// Output lines of varying length, some of which wrap at a narrow width.
    fn ragged_output(lines: usize) -> Vec<String> {
        (0..lines)
            .map(|i| format!("line {i} {}", "word ".repeat(i * 7 % 13)))
            .collect()
    }

    /// While output streams, the live tail never changes the block's height on
    /// a narrow terminal, however the newest lines happen to wrap.
    ///
    /// Regression: the tail kept a fixed count of *logical* lines, so a long
    /// line arriving or leaving the tail grew or shrank the wrapped block by a
    /// row or two and jiggled everything below it.
    #[test]
    fn a_running_tail_keeps_its_height_as_wrapping_lines_arrive() {
        let output = ragged_output(40);
        let heights: Vec<usize> = (TOOL_RESULT_PREVIEW_MAX_ROWS * 2..output.len())
            .map(|n| running_block_rows(&output[..n].join("\n"), 30).len())
            .collect();
        assert!(
            heights.windows(2).all(|pair| pair[0] == pair[1]),
            "the block height is constant: {heights:?}"
        );
    }

    /// The row budget is in display rows, so a wider terminal — where fewer
    /// lines wrap — shows more of the tail's lines in the same height.
    #[test]
    fn a_wider_terminal_shows_more_tail_lines_in_the_same_rows() {
        let output: Vec<String> = (0..20)
            .map(|i| format!("line {i:02} {}", "x".repeat(40)))
            .collect();
        let output = output.join("\n");
        let shown = |rows: &[String]| {
            (0..20)
                .filter(|i| rows.iter().any(|row| row.contains(&format!("line {i:02}"))))
                .count()
        };
        let (narrow, wide) = (
            running_block_rows(&output, 30),
            running_block_rows(&output, 120),
        );
        assert_eq!(narrow.len(), wide.len(), "same height: {narrow:?} {wide:?}");
        assert!(
            shown(&wide) > shown(&narrow),
            "more lines fit when wide: {narrow:?} {wide:?}"
        );
        assert_eq!(shown(&wide), TOOL_RESULT_PREVIEW_MAX_ROWS, "{wide:?}");
    }

    /// One line far longer than the budget is cut from the top: the tail shows
    /// its newest rows, ending with the line's end, under the live marker.
    #[test]
    fn a_single_long_running_line_is_clipped_to_the_budget_from_the_top() {
        let output = format!("{}END", "y".repeat(1000));
        let rows = running_block_rows(&output, 30);
        // Pad row, header, command row, marker, the tail rows, pad row.
        assert_eq!(rows.len(), 4 + TOOL_RESULT_PREVIEW_MAX_ROWS + 1, "{rows:?}");
        // The marker is cut to its one row at this width.
        assert!(rows[3].contains("live · 1 earlier"), "{rows:?}");
        let tail: String = rows[4..rows.len() - 1]
            .iter()
            .map(|row| row.trim())
            .collect();
        assert!(
            tail.ends_with("END") && output.ends_with(&tail),
            "the newest rows of the line, in order: {rows:?}"
        );
    }

    /// Reasoning uses the same markdown roles as assistant output, only dimmer —
    /// same hue, lower brightness.
    #[test]
    fn reasoning_markdown_is_a_dimmer_assistant() {
        let t = Theme::default();
        let (bright, dim) = (t.md_theme(), t.md_theme_dim());
        assert_ne!(bright.text, dim.text, "reasoning text is dimmed");
        let (Color::Rgb(r1, g1, b1), Color::Rgb(r2, g2, b2)) = (bright.text, dim.text) else {
            panic!("default theme resolves to RGB");
        };
        assert!(r2 < r1 && g2 < g1 && b2 < b1, "every channel is darkened");
    }

    /// The rendered span carrying `content`, so a test can read the style an
    /// inline element was painted with.
    fn span_content<'a>(lines: &'a [Line<'static>], content: &str) -> &'a Span<'static> {
        lines
            .iter()
            .flat_map(|line| &line.spans)
            .find(|s| s.content.as_ref() == content)
            .unwrap_or_else(|| panic!("no span {content:?} in {lines:?}"))
    }

    /// Inline code is the block's normal text colour on a slightly lighter
    /// version of the block's background — not hjkl's default reverse video,
    /// which paints the block background behind the glyph and a colour of its
    /// own as the glyph.
    #[test]
    fn inline_code_wears_the_text_colour_on_a_lighter_block_surface() {
        let t = Theme::default();
        let md = t.md_theme();
        let bg = BlockKind::Tool.bg(&t);
        let lines = markdown_lines("run `cargo test` now", &md, bg, 40);
        let span = span_content(&lines, "cargo test");

        assert_eq!(
            span.style.fg,
            Some(md.text),
            "the block's normal text colour"
        );
        // The tool block sits on #1e2030; lifted ~8% toward white.
        assert_eq!(
            span.style.bg,
            Some(Color::Rgb(48, 50, 65)),
            "lighter surface"
        );
        assert!(
            !span.style.add_modifier.contains(Modifier::REVERSED),
            "no reverse video: {:?}",
            span.style
        );
    }

    /// A block background with no channels to blend — the terminal's own
    /// background, or a named/indexed colour — still gets a code surface.
    #[test]
    fn a_non_rgb_block_background_falls_back_to_the_fixed_code_surface() {
        let t = Theme::default();
        let md = t.md_theme();
        for bg in [Color::Reset, Color::Blue] {
            let lines = markdown_lines("a `x` b", &md, bg, 40);
            let span = span_content(&lines, "x");
            assert_eq!(
                span.style.bg,
                Some(Color::Rgb(0x32, 0x34, 0x3c)),
                "fixed surface for {bg:?}"
            );
            assert_eq!(span.style.fg, Some(md.text), "text colour for {bg:?}");
        }
    }

    /// Each block background lifts to its own code surface, so the span always
    /// looks a step lighter than the block it is painted on.
    #[test]
    fn two_block_backgrounds_lighten_to_two_code_surfaces() {
        let t = Theme::default();
        let md = t.md_theme();
        let (tool, command) = (BlockKind::Tool.bg(&t), BlockKind::Command.bg(&t));
        assert_ne!(tool, command, "the two blocks really do differ");

        let code_bg = |bg| {
            let lines = markdown_lines("a `x` b", &md, bg, 40);
            span_content(&lines, "x").style.bg
        };

        let (from_tool, from_command) = (code_bg(tool), code_bg(command));
        assert_ne!(
            from_tool, from_command,
            "one surface for every block: {from_tool:?} vs {from_command:?}"
        );
        // #1e2030 and #24283b, each lifted ~8% toward white.
        assert_eq!(from_tool, Some(Color::Rgb(48, 50, 65)));
        assert_eq!(from_command, Some(Color::Rgb(54, 57, 75)));
    }

    /// Fenced code blocks keep the block's own background — the lighter surface
    /// is inline code's alone.
    #[test]
    fn a_fenced_code_block_keeps_the_block_background() {
        let t = Theme::default();
        let bg = BlockKind::Tool.bg(&t);
        let lines = markdown_lines("```\nlet x = 1;\n```\n", &t.md_theme(), bg, 40);
        assert!(!lines.is_empty(), "the block rendered");
        for span in lines.iter().flat_map(|line| &line.spans) {
            assert_ne!(
                span.style.bg,
                Some(lighten_block_bg(bg)),
                "inline code's surface on a fenced block: {:?}",
                span.content
            );
        }
        assert!(
            lines
                .iter()
                .flat_map(|line| &line.spans)
                .any(|s| s.style.bg == Some(bg)),
            "the fenced block paints the block background: {lines:?}"
        );
    }

    /// The animation path covers every glyph cell of whatever art it's given, so
    /// changing the art can't leave the cursor tracing cells that aren't there.
    #[test]
    fn the_logo_path_is_derived_from_the_art() {
        const ART: &str = "█ █\n███\n█ █";
        let (rows, cols) = logo_size(ART);
        let glyphs = ART.chars().filter(|c| !c.is_whitespace()).count();
        let path = logo_path(ART);
        assert_eq!(path.len(), glyphs, "one path cell per glyph");
        for (row, col, _) in &path {
            assert!((*row as u16) < rows && (*col as u16) < cols, "in bounds");
        }
    }

    #[test]
    fn tool_group_head_returns_none_for_out_of_bounds_index() {
        assert_eq!(tool_group_head(&[], 0), None);
        let one = [Entry::now(EntryKind::Tool {
            id: "a".into(),
            name: "shell".into(),
            args: "{}".into(),
            result: String::new(),
            ok: true,
            done: true,
        })];
        assert_eq!(tool_group_head(&one, 0), Some(0));
        assert_eq!(tool_group_head(&one, 1), None);
        assert_eq!(tool_group_head(&one, 501), None);
    }
}
