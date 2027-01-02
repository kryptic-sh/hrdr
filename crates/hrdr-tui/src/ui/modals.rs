use super::*;

use super::tool_render::diff_line_spans;

mod chatgpt;

use ratatui::widgets::{
    Block,
    Clear,
    Padding,
};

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
            Style::default().fg(theme.muted).bg(theme.user_bg),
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
/// A popup that opens with a heading line (`/help`'s "Keys:", the goal's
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

/// Full-page `ask` page: wraps the question, lists each model option plus the
/// fixed "Chat about this" row as clickable rows, and publishes their
/// [`HitRect`]s into `app.ask_hits` for click and hover handling.
///
/// The title names the ask — `question#N` for a queued question, `approval` for
/// a blocking approval, which has no id the model saw — and how many asks are
/// open, so a reader can see the queue the page is the front of.
///
/// Returns `None` when `modal_frame` cannot lay out the page (terminal too
/// small), leaving `app.ask_hits` empty while keeping the request answerable
/// via keys (Esc / arrows / Enter / digits).
pub(super) fn draw_ask_modal(f: &mut Frame, app: &mut App, area: Rect) -> Option<HitRect> {
    let ask = app.ask.as_ref()?;
    let theme = &app.theme;
    // A queued question's title names it by the id the model was told; a
    // blocking approval has no id the model saw, so it is named by kind.
    let mut title = if ask.blocking {
        "approval".to_string()
    } else {
        format!("question#{}", ask.ask_id)
    };
    // How many asks are open, read live from the queue the page is the front
    // of, so a question queued while the page is open is counted too.
    let open = app.pending_asks.lock().map_or(1, |queue| queue.len());
    if open > 1 {
        title.push_str(&format!(" · {open} open"));
    }
    let (inner, close) = modal_frame(f, theme, area, &title, true)?;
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
                Span::styled(prefix, Style::default().fg(theme.muted).bg(bg)),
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

    // Blank row + muted key hint when there is vertical room.
    let hint_y = y.saturating_add(1);
    if hint_y < bottom {
        let esc = if ask.blocking {
            "Esc to cancel"
        } else {
            "Esc to dismiss"
        };
        let hint = truncate_columns(&format!("Up/Down · 1-9 · Enter to pick · {esc}"), inner_w);
        f.render_widget(
            Paragraph::new(Line::from(Span::styled(
                hint,
                Style::default().fg(theme.muted).bg(bg),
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
/// plus a muted hint; it scrolls with Up/Down and PgUp/PgDn when taller than the
/// page, and the render pass is what knows the wrapped content height, so it
/// records the furthest scroll for the key handler to clamp against.
pub(super) fn draw_notice_popup(
    f: &mut Frame,
    theme: &Theme,
    popup: &mut crate::app::NoticePopup,
    area: Rect,
) -> Option<HitRect> {
    let (title, body) = popup_title_and_body(&popup.text);
    let (inner, close) = modal_frame(f, theme, area, title, true)?;
    let bg = theme.user_bg;
    let mut in_lsp = false;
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
                Style::default().fg(theme.muted).bg(bg),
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
            Style::default().fg(theme.muted).bg(bg),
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
            if popup.kind == crate::app::PopupKind::Diff {
                // The full diff wears the transcript's own diff colors (and its
                // `[lsp]` diagnostics block).
                Line::from(diff_line_spans(l, theme, bg, &mut in_lsp))
            } else {
                // Command output and spooled logs reach a popup verbatim — a raw ESC
                // in one must not become a buffer symbol, or writing the frame would
                // clear the screen or spoof a cursor.
                Line::from(Span::styled(
                    expand_tabs(l),
                    Style::default().fg(theme.assistant).bg(bg),
                ))
            }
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
        crate::app::PopupKind::Notice
        | crate::app::PopupKind::Diff
        | crate::app::PopupKind::BackgroundList { .. } => {
            "Esc to dismiss · click [X] · Up/Down, PgUp/PgDn to scroll"
        }
    };
    lines.push(Line::from(Span::styled(
        hint,
        Style::default().fg(theme.muted).bg(bg),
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
/// search line, a muted hint line, a blank, an empty-state message when there are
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
    // Search line + a muted hint, then a blank row, then the list.
    let mut search_spans = Vec::new();
    if let Some((text, color)) = prefix {
        search_spans.push(Span::styled(text.to_string(), Style::default().fg(color)));
    }
    search_spans.push(Span::styled("Search  ", Style::default().fg(theme.muted)));
    search_spans.push(Span::styled(
        filter.to_string(),
        Style::default().fg(theme.user),
    ));
    search_spans.push(Span::styled("▌", Style::default().fg(theme.accent)));
    let search = Line::from(search_spans);
    let hint = Line::from(Span::styled(hint, Style::default().fg(theme.muted)));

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
            Style::default().fg(theme.muted),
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
                    Style::default().fg(theme.muted),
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
pub(super) fn draw_model_selector(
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
pub(super) fn draw_command_selector(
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
pub(super) fn draw_login_modal(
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
                    Style::default().fg(theme.muted),
                )),
                Line::from(""),
                Line::from(vec![
                    Span::styled("Key  ", Style::default().fg(theme.muted)),
                    Span::styled(masked, Style::default().fg(theme.user)),
                    Span::styled("▌", Style::default().fg(theme.accent)),
                ]),
                Line::from(Span::styled(
                    "paste or type · Enter save & switch · Esc cancel",
                    Style::default().fg(theme.muted),
                )),
            ];
            f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
            Some(close)
        }
        crate::app::LoginModal::ChatGpt(page) => {
            let (inner, close) = modal_frame(f, theme, area, "login", closable)?;
            chatgpt::draw_chatgpt_page(f, theme, inner, page);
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
                Line::from(Span::styled(hint, Style::default().fg(theme.muted))),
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
pub(super) fn draw_effort_selector(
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
pub(super) fn draw_theme_selector(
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
pub(super) fn draw_session_selector(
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
        Span::styled("Search  ", Style::default().fg(theme.muted)),
        Span::styled(sel.filter.clone(), Style::default().fg(theme.user)),
        Span::styled("▌", Style::default().fg(theme.accent)),
    ]);
    let hint = Line::from(Span::styled(
        format!(
            "{} session{} · ↑↓ select · Enter resume · Esc cancel",
            rows.len(),
            if rows.len() == 1 { "" } else { "s" },
        ),
        Style::default().fg(theme.muted),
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
            Style::default().fg(theme.muted),
        )));
    }
    let cell = |s: &str, w: usize| format!("{:<w$}", truncate_chars(s, w), w = w);
    for (i, (id, name, ts, cwd, error)) in rows.iter().enumerate().skip(start).take(list_height) {
        let selected = i == sel.selected;
        if let Some(err) = error {
            // Error row: show id + truncated error message in muted style.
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
                    Span::styled(err_label, Style::default().fg(theme.muted)),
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
                    Span::styled(format!("{ts}  {cwd}"), Style::default().fg(theme.muted)),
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
pub(super) fn truncate_columns(s: &str, max: usize) -> String {
    if UnicodeWidthStr::width(s) <= max {
        return s.to_string();
    }
    // Nothing fits a zero-column budget — not even the ellipsis, which would
    // itself overrun the row it was meant to protect.
    if max == 0 {
        return String::new();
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

pub(super) fn draw_completion(
    f: &mut Frame,
    app: &App,
    input_area: Rect,
    comp: &crate::app::Completions,
) {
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
                Span::styled(format!(" {desc}"), Style::default().fg(theme.muted)),
            ])
        })
        .collect();
    if more > 0 {
        lines.push(Line::from(Span::styled(
            format!(" … {more} more"),
            Style::default().fg(theme.muted),
        )));
    }
    f.render_widget(Paragraph::new(lines), inner);
}

#[cfg(test)]
mod tests;
