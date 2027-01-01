use super::*;

use crate::app::statusline;

/// One status-bar section: `(priority, spans)`. Lower priority is kept longer;
/// higher is dropped first in truncate mode.
pub(super) type StatusSection = (u8, Vec<Span<'static>>);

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
        // A count of running detached commands only: sub-agents have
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
pub(super) fn build_status_sections(
    app: &App,
) -> (Vec<StatusSection>, Vec<StatusSection>, Option<usize>) {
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
    // At 16 colours a theme's text colour can map to a name that barely shows
    // on the terminal's dark grey.
    if style.bg == Some(Color::DarkGray) {
        style = style.fg(Color::White);
    }
    if spec.bold {
        style = style.add_modifier(Modifier::BOLD);
    }
    style
}

/// Separator width: " │ ".
const STATUS_SEP_W: usize = 3;

/// Blank rows the padded status line wears on each side of its content: the
/// snug style drops both. The area the frame reserves and the block that is
/// drawn are both built from this count, so the two cannot disagree.
const STATUSLINE_PAD_ROWS: u16 = 1;

/// Rows the status line's own blank padding takes on each side of its content:
/// one in the padded style, none in the snug (default) one. The area the frame
/// reserves takes twice this; the drawn block wears the same rows.
pub(super) fn statusline_pad_rows(app: &App) -> u16 {
    if app.statusline_padded {
        STATUSLINE_PAD_ROWS
    } else {
        0
    }
}

/// The status row's lines in the shared block chrome, wearing `pad_rows` blank
/// rows above and below the content ([`statusline_pad_rows`], the same count
/// the frame's area reserves for it). The horizontal padding is the block's
/// usual one either way, so the snug row sits flush against the input box and
/// the bottom of the screen without losing it.
fn status_block(body: Vec<Line<'static>>, width: usize, pad_rows: u16) -> Vec<Line<'static>> {
    let mut content = render_block_flush(body, width, Color::Reset, None);
    if content.is_empty() {
        return content;
    }
    let pad = usize::from(pad_rows) * 2;
    let mut out = Vec::with_capacity(content.len() + pad);
    out.extend((0..pad_rows).map(|_| pad_line(Vec::new(), width, Color::Reset, None)));
    out.append(&mut content);
    out.extend((0..pad_rows).map(|_| pad_line(Vec::new(), width, Color::Reset, None)));
    out
}

/// Rows the status bar needs in wrap mode at `width`: each logical line's
/// rendered height, measured with the same wrapper [`render_block`] uses. A
/// line wider than the bar can wrap into more rows than its width alone
/// predicts — a break at whitespace can end a row early — so counting one row
/// per section under-sizes the block and clips the rows below it.
pub(super) fn status_wrap_rows(sections: &[StatusSection], width: usize, t: &Theme) -> u16 {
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
pub(super) fn draw_statusbar(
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
    let pad_rows = statusline_pad_rows(app);
    let width = area.width as usize;
    let inner = inner_width(width) as usize;
    if let Some(line) = app.status_line.line() {
        let spans = custom_status_spans(line, app.status_line.error(), inner, t.muted);
        // The same block chrome the native bar wears, so the row sits exactly
        // where it did and select-to-copy reads the painted cells.
        f.render_widget(
            Paragraph::new(status_block(vec![Line::from(spans)], width, pad_rows)),
            area,
        );
        return;
    }
    if let Some(reason) = app.status_line.error() {
        let spans = custom_status_spans(&[], Some(reason), inner, t.muted);
        f.render_widget(
            Paragraph::new(status_block(vec![Line::from(spans)], width, pad_rows)),
            area,
        );
        return;
    }
    // The embedded hudr bar: hrdr's default renderer, one row tall, painted with
    // hudr's own layout and theme. Its spans are cached against the payload, the
    // width, hrdr's `[hudr]` table, the frame's glyph and colour decisions and
    // the sandbox mode, so a frame that changed nothing does not re-render; hudr's
    // config files are watched, and an event for one drops the cache for the
    // next frame. No hit rects are published — the row is hudr's, and
    // select-to-copy reads the painted cells like any other block.
    if app.hudr_bar_active() {
        let (input, payload) = statusline::hudr_input(app);
        let sandbox = app.active_pane_sandbox_mode();
        {
            let facts = crate::hudr_status::Facts {
                overrides: app.hudr_overrides.clone(),
                glyphs: app.glyphs,
                depth: app.color_depth,
                sandbox,
            };
            let spans = app.hudr_bar.line(&input, payload, inner as u16, facts);
            // The row is one row: hudr's renderer hands back the first line of
            // any layout it spreads over several.
            f.render_widget(
                Paragraph::new(status_block(
                    vec![Line::from(spans.to_vec())],
                    width,
                    pad_rows,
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
        // The block's body is its vertical padding short of `area`. Wrap mode
        // clamps the bar's height, so a section that landed past the visible rows
        // is not on screen — publishing a rect there would point at whatever is
        // drawn on that row instead.
        let top_pad = statusline_pad_rows(app);
        let body_rows = area.height.saturating_sub(top_pad * 2) as usize;
        let w = spot.width.min(inner.saturating_sub(spot.col));
        if w > 0 && spot.row < body_rows {
            app.background_button = Some(HitRect {
                x: area.x + BLOCK_PAD_X as u16 + spot.col as u16,
                y: area.y + top_pad + spot.row as u16,
                w: w as u16,
                h: 1,
            });
        }
    }
    // The same chrome a transcript block wears: two columns either side, and a
    // blank row above and below in the padded style only. No background of its
    // own, and no bar.
    f.render_widget(Paragraph::new(status_block(lines, width, pad_rows)), area);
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
            right_spans.push(Span::styled(" │ ", Style::default().fg(t.faint)));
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
            spans.push(Span::styled(" │ ", Style::default().fg(t.faint)));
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
            spans.push(Span::styled(" …", Style::default().fg(t.faint)));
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
            cur.push(Span::styled(" │ ", Style::default().fg(t.faint)));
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
pub(super) fn logo_path(art: &str) -> Vec<(u8, u8, char)> {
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
pub(super) fn logo_size(art: &str) -> (u16, u16) {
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
fn splash_grid(art: &str, theme: &Theme, anchor: std::time::Instant) -> Vec<Vec<(char, Style)>> {
    use hjkl_splash::{
        CellKind,
        Layout,
        Rgb,
        Splash,
        default_trail_color,
    };

    let (rows, cols) = logo_size(art);
    let path = logo_path(art);
    let splash = Splash::new(art, &path).with_anchor(anchor);
    let layout = Layout {
        origin_x: 0,
        origin_y: 0,
        rows,
        cols,
    };
    let blank = (' ', Style::default().fg(theme.faint));
    let mut grid = vec![vec![blank; cols as usize]; rows as usize];
    let rgb = |Rgb(r, g, b): Rgb| Color::Rgb(r, g, b);
    for cell in splash.cells(layout) {
        let (Some(row), true) = (grid.get_mut(cell.y as usize), cell.x < cols) else {
            continue;
        };
        let style = match cell.kind {
            CellKind::Art => Style::default().fg(theme.faint),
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

pub(super) fn header_lines(
    app: &App,
    anchor: std::time::Instant,
    width: u16,
) -> Vec<Line<'static>> {
    let theme = &app.theme;
    let art = app.logo;
    let (_rows, cols) = logo_size(art);
    let grid = splash_grid(art, theme, anchor);

    // The details column, beside the logo. Every row is a `key value` pair on
    // the same two columns, so the values line up down the block.
    let key = Style::default().fg(theme.muted);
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
    // Jail is the mode a reader cannot otherwise see on this screen: the tools
    // hold, the write refusal and the missing shell all follow from it
    // (docs/sandbox.md, "What jail does"), so the header says it outright.
    if app.active_pane_jailed() {
        field("sandbox", "jail (read-only, no shell)".to_string(), val);
    }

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

/// The custom status line as the row paints it: the command's `line`, cut to
/// `inner` display columns, with a failure's marker given the columns it needs
/// before the line takes any.
///
/// The marker is appended to a line that may already fill the row, so truncating
/// afterwards would cut exactly the thing that has to be visible. An empty
/// `line` is a command that has never produced one, and then the marker is the
/// whole row.
pub(super) fn custom_status_spans(
    line: &[Span<'static>],
    error: Option<&str>,
    inner: usize,
    muted: Color,
) -> Vec<Span<'static>> {
    let Some(reason) = error else {
        return truncate_spans(line.to_vec(), inner);
    };
    let marker = Span::styled(
        format!(" status line failed ({reason})"),
        Style::default().fg(muted),
    );
    let mut spans = truncate_spans(line.to_vec(), inner.saturating_sub(marker.width()));
    spans.push(marker);
    // A marker wider than the row is cut like any other over-long line.
    truncate_spans(spans, inner)
}

#[cfg(test)]
mod tests;
