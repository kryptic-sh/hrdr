use super::*;

/// Display rows a running tool's live tail occupies once its output fills them,
/// after wrapping at the block's width (the `⋮ (live · …)` marker row aside).
const TOOL_RESULT_PREVIEW_MAX_ROWS: usize = 8;

#[cfg(test)]
thread_local! {
    static TOOL_LINES_RENDERS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(super) fn reset_tool_lines_renders() {
    TOOL_LINES_RENDERS.with(|renders| renders.set(0));
}

#[cfg(test)]
pub(super) fn tool_lines_renders() -> usize {
    TOOL_LINES_RENDERS.with(std::cell::Cell::get)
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
/// anything was cut, a muted `⋮ (live · N earlier)` marker row (cut to one row)
/// leads, counting every line whose start is hidden, so the tail reads as one
/// that is still moving. A wider terminal wraps less and so shows more lines.
fn live_tail_rows(lines: &[&str], muted_bg: Style, width: usize) -> Vec<Line<'static>> {
    let (earlier, tail) = preview_tail(lines);
    // Each wrapped row, tagged with the index of the tail line it came from.
    let mut rows: Vec<(usize, Vec<Span<'static>>)> = tail
        .iter()
        .enumerate()
        .flat_map(|(i, line)| {
            wrap_spans(vec![Span::styled(expand_tabs(line), muted_bg)], width)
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
                muted_bg,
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
pub(super) struct ToolState {
    pub(super) ok: bool,
    pub(super) done: bool,
    pub(super) frame: &'static str,
}

/// Block body for one tool call: a status header (SPINNER / ✓ / ✗ + tool name +
/// headline) followed by tool-specific detail — the command and its output for
/// shell calls, the file contents for `write`, the diff for `edit`,
/// the file contents for `read`, plain output otherwise.
///
/// A grouped tool call has one expansion level: folded behind its activity
/// section's summary — the block
/// [`activity_summary_block`](super::tool_group::activity_summary_block)
/// renders, which is all a collapsed section shows (a running call's live output
/// only appears once the section is expanded or `/verbose` is on) — or rendered
/// in full once the section is expanded, a described shell call's raw command
/// included. A collapsed section therefore keeps a described command hidden, and
/// `/verbose` shows everything; `edit`/`replace` never group and always render
/// in full. A finished call shows all of its result; a running one shows its
/// live tail ([`live_tail_rows`], wrapped at `width`, the block's content
/// width) so the newest output stays visible.
pub(super) fn tool_lines(
    theme: &Theme,
    unix_style_paths: bool,
    name: &str,
    args: &str,
    result: &str,
    st: ToolState,
    width: usize,
) -> Vec<Line<'static>> {
    tool_lines_on(
        theme,
        unix_style_paths,
        name,
        args,
        result,
        st,
        BlockKind::Tool.bg(theme),
        width,
    )
}

/// [`tool_lines`] for a block whose surface is `bg` rather than the tool
/// block's own ([`BlockKind::Tool`]): a call opened under a listed activity
/// section's row renders on the section's surface, so its spans carry that
/// background instead of the prompt's.
#[expect(
    clippy::too_many_arguments,
    reason = "one argument per field of the call being rendered"
)]
pub(super) fn tool_lines_on(
    theme: &Theme,
    unix_style_paths: bool,
    name: &str,
    args: &str,
    result: &str,
    st: ToolState,
    bg: Color,
    width: usize,
) -> Vec<Line<'static>> {
    #[cfg(test)]
    TOOL_LINES_RENDERS.with(|renders| renders.set(renders.get() + 1));

    let muted_bg = Style::default().fg(theme.muted).bg(bg);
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
            spans.push(Span::styled(format!(" {summary}"), muted_bg));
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
            out.extend(text_lines(
                result,
                Style::default().fg(theme.error_text).bg(bg),
            ));
        }
        return out;
    }

    // Shell calls: the command on its own lines, verbatim. The block's `bash`
    // header already says what it is, so no `$ ` prompt is drawn. A description
    // labels the header and the command still renders below it; a collapsed
    // activity section hides the whole call behind its summary instead.
    if let hrdr_app::ToolBody::Shell { command } = &disp.body {
        for line in command.lines() {
            out.push(Line::from(Span::styled(
                expand_tabs(line),
                Style::default().fg(theme.muted).bg(bg),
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
                    muted_bg,
                ));
            }
            // A long value (a `task` prompt) wraps in full — the collapsed
            // one-liner above already summarized the call. Muted, like every
            // other detail that follows the tool name.
            spans.push(Span::styled(
                value.clone(),
                Style::default().fg(theme.muted).bg(bg),
            ));
            out.push(Line::from(spans));
        }
    }

    if result.is_empty() {
        return out;
    }
    // A failed diff tool returns its error's text, never a diff.
    let is_diff = disp.body == hrdr_app::ToolBody::Diff && st.ok;
    let lines: Vec<&str> = result.lines().collect();
    if st.done {
        // Finished, in full: a tool call is either its group's summary (when
        // grouped and collapsed) or fully expanded.
        // The edit result's trailing `[lsp]` diagnostics block runs until the
        // diff resumes — state threaded across the lines of one result.
        let mut in_lsp = false;
        // A failure's output is the error's text and wears the error colour;
        // everything else is ordinary secondary output.
        let body = if st.ok {
            Style::default().fg(theme.muted).bg(bg)
        } else {
            Style::default().fg(theme.error_text).bg(bg)
        };
        for line in &lines {
            let spans = if is_diff {
                diff_line_spans(line, theme, bg, &mut in_lsp)
            } else {
                vec![Span::styled(expand_tabs(line), body)]
            };
            out.push(Line::from(spans));
        }
    } else {
        // Still running: show the live tail so the newest output is visible.
        out.extend(live_tail_rows(&lines, muted_bg, width));
    }
    out
}

/// Color for one unified-diff line: additions green, removals in the readable
/// error colour (they are text, so [`Theme::error_text`], not the mark's
/// [`Theme::error`]), hunk headers in the accent color, `+++`/`---` file
/// headers green/red, context muted.
pub(super) fn diff_line_color(line: &str, theme: &Theme) -> Color {
    // Shared classification + color semantics, with the error slot mapped to
    // the readable error colour: every one of these is text to read.
    match hrdr_app::diff_kind_slot(hrdr_app::classify_diff_line(line)) {
        hrdr_app::ThemeSlot::Error => theme.error_text,
        slot => slot_color(slot, theme),
    }
}

/// Styled spans for one line of an edit result. Diff lines get their unified
/// colors ([`diff_line_color`]); the edit tool's `[lsp]` diagnostics block —
/// its header and the indented `path:line:col message` rows that follow — is
/// rendered in the readable error colour, and the block ends where the diff
/// resumes (a non-space line that is not itself the `[lsp]` header). The edit
/// summary's `+N/-N` pair is split green/red so the two counts read at a
/// glance. `in_lsp` is threaded across the lines of one result.
pub(super) fn diff_line_spans(
    line: &str,
    theme: &Theme,
    bg: Color,
    in_lsp: &mut bool,
) -> Vec<Span<'static>> {
    let text = expand_tabs(line);
    // A non-space line that isn't the `[lsp]` header is the diff resuming
    // (`---`, `+++`, `@@`, `+`, `-`); the diagnostics block ends there.
    if !text.starts_with(' ') && !text.starts_with("[lsp]") {
        *in_lsp = false;
    }
    if text.starts_with("[lsp]") || *in_lsp {
        *in_lsp = true;
        return vec![Span::styled(
            text,
            Style::default().fg(theme.error_text).bg(bg),
        )];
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
            Style::default().fg(theme.error_text).bg(bg),
        ));
        rest = &tail[end..];
    }
    spans
}

#[cfg(test)]
mod tests;
