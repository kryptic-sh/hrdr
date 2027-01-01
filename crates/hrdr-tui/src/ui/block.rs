//! Block chrome shared by every transcript entry: the surface, the left bar,
//! and the padded, wrapped rows [`render_block`] produces.

use ratatui::style::{
    Color,
    Style,
};
use ratatui::text::{
    Line,
    Span,
};
use unicode_width::UnicodeWidthChar;

use hrdr_app::LayoutStyle;

use crate::theme::Theme;

// Every transcript entry is a *block*: a full-width rectangle on its own
// background with one column of padding on the left/right and, in the comfy
// layout style, one blank row above/below. `render_block` is the single code
// path all entry kinds go through, so a change to block chrome lands everywhere
// at once; a summary line's gap row is its own bottom pad (see [`BlockRole`]),
// and the compact style drops the blank rows entirely (see [`layout_pad`]).

/// Columns of padding between a block's edge and its content, per side. The
/// vertical padding is one blank row above and below in the comfy layout style
/// (see [`VerticalPad`] and [`render_block`]); the compact style keeps no blank
/// row at all.
pub(crate) const BLOCK_PAD_X: usize = 2;

/// The bar drawn down the left edge of a block that wears one: the user's own
/// surfaces (the prompt, a queued prompt), a failed turn's notice and both
/// peer message directions.
pub(crate) const BORDER_BAR: &str = "┃";

/// The visual identity of a transcript block. `bg` and `border` decide the
/// block's surface and left bar; text styling is decided by each body builder.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) enum BlockKind {
    /// The session banner: animated logo + session details.
    Header,
    User,
    Assistant,
    Reasoning,
    Tool,
    /// Slash-command output and system notices (`/diff`, `/sessions`, …).
    Command,
    /// A failed turn's error notice: the command background with the bar in
    /// the error colour and the text in [`Theme::error_text`], so a failure
    /// reads as one at a glance.
    Error,
    /// The per-turn stats line.
    Stats,
    /// A message sent or relayed to a peer, on its own surface and left bar.
    PeerSent,
    /// A message received from a peer, on its own surface and left bar.
    PeerReceived,
    /// A queued user message, awaiting its turn.
    Queued,
    /// A listed activity section's own body: its member rows, the gap rows
    /// between them and the bodies opened under a row. One surface
    /// ([`Theme::activity_bg`]) for the whole expanded region, so it reads as
    /// one block instead of as the transcript around it. The summary line is
    /// not one: it stays on the page like the model's output.
    ActivityBody,
}

impl BlockKind {
    /// The bar drawn down the block's left edge, if any: the surfaces that
    /// are the user's own (the prompt, a prompt still queued) in the prompt
    /// colour, a failed turn's notice in the error colour, and the two peer
    /// directions in their own colours.
    pub(crate) fn border(self, theme: &Theme) -> Option<Color> {
        match self {
            BlockKind::User | BlockKind::Queued => Some(theme.prompt_border),
            BlockKind::Error => Some(theme.error),
            BlockKind::PeerSent => Some(theme.peer_sent_border),
            BlockKind::PeerReceived => Some(theme.peer_received_border),
            _ => None,
        }
    }

    /// The block's background. This is the override point: give a kind its own
    /// theme slot here and every line it renders picks it up.
    pub(crate) fn bg(self, theme: &Theme) -> Color {
        match self {
            // A tool call is something the user's turn set in motion, so it
            // sits on the prompt's background rather than a surface of its own.
            BlockKind::User | BlockKind::Queued | BlockKind::Tool => theme.user_bg,
            // An error notice is still a notice — only its colour changes.
            BlockKind::Command | BlockKind::Error => theme.command_bg,
            // The banner, the model's output, and its thinking sit on the
            // terminal's own background — no override, so they read as the page.
            BlockKind::Header | BlockKind::Assistant | BlockKind::Reasoning => Color::Reset,
            BlockKind::Stats => theme.stats_bg,
            BlockKind::ActivityBody => theme.activity_bg,
            BlockKind::PeerSent => theme.peer_sent_bg,
            BlockKind::PeerReceived => theme.peer_received_bg,
        }
    }
}

/// What a block's body is, for the one vertical-padding rule that pairs a
/// summary line with the model text below it.
///
/// The model text and a summary line are the untinted page blocks. Two untinted
/// blocks keep a single blank gap row between them: normally the follower's top
/// pad, but a summary line takes it as its own bottom pad — so a hover over the
/// summary covers pad + text + pad — and the untinted block beneath drops its
/// top pad. A listed section's separator row is the same gap row, underneath
/// the section's own surface. The compact layout style has no gap rows at all,
/// so the role changes nothing there: every block is its body alone.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) enum BlockRole {
    /// An activity section's summary line or a folded thought: it keeps its
    /// bottom pad row against an untinted follower.
    Summary,
    /// The model's own text output — its reply, or a thought shown in full: it
    /// yields its top pad row to an untinted summary directly above it.
    ModelText,
    /// Every other block: the unchanged block chrome.
    Other,
    /// One member's row in a listed activity section: a single page line with
    /// no vertical pad rows above or below, so a list of members costs one row
    /// each.
    ListRow,
    /// The blank row after a member row of a listed section: the gap row
    /// between two rows, and between the last row and the block that follows.
    /// It is its own gap, so the block above it drops its bottom pad and an
    /// untinted block below drops its top pad.
    ListSeparator,
}

impl BlockRole {
    /// Whether this block owns the blank gap row below it: a summary line keeps
    /// it as its bottom pad, and a listed section's separator row is it — in
    /// both cases an untinted block below drops its top pad instead of adding a
    /// second blank row, and the block above drops its bottom pad for it.
    pub(crate) fn owns_gap_row(self) -> bool {
        matches!(self, BlockRole::Summary | BlockRole::ListSeparator)
    }

    /// Whether this block is a listed activity section's decoration (a member
    /// row or the separator between rows), which wears no vertical pad rows.
    pub(crate) fn is_list_decoration(self) -> bool {
        matches!(self, BlockRole::ListRow | BlockRole::ListSeparator)
    }
}

/// Width available to a block's *content*, i.e. minus the horizontal padding.
pub(crate) fn inner_width(width: usize) -> u16 {
    width.saturating_sub(BLOCK_PAD_X * 2).max(1) as u16
}

/// Which blank pad rows surround a block's body. The horizontal padding and
/// the background fill are always there; only these rows vary, so a summary
/// line can own the gap row below it while the block after it starts flush
/// with its text.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) struct VerticalPad {
    pub(crate) top: bool,
    pub(crate) bottom: bool,
}

impl VerticalPad {
    /// The full chrome: one blank pad row above and below.
    pub(crate) const FULL: Self = Self {
        top: true,
        bottom: true,
    };

    /// No pad rows at all: the body rows are the whole block.
    pub(crate) const NONE: Self = Self {
        top: false,
        bottom: false,
    };
}

/// The blank pad rows a block wears under a layout style: the full chrome in
/// the comfy style, none at all in the compact one. The transcript's own pad
/// decision is made per block in `flush` (the gap rules between neighbours);
/// this is the base chrome for the surfaces outside it — the live panels, a
/// queued prompt, and the padding row a panel's row hits are measured under.
pub(crate) fn layout_pad(style: LayoutStyle) -> VerticalPad {
    match style {
        LayoutStyle::Comfy => VerticalPad::FULL,
        LayoutStyle::Compact => VerticalPad::NONE,
    }
}

/// Wrap `body` (built at [`inner_width`]) in the shared block chrome for a
/// layout style: one padded column either side, all filled with `bg`, and the
/// style's blank pad rows above and below ([`layout_pad`] — one each in the
/// comfy style, none in the compact one). A body line that names its own
/// background paints its whole row — padding and left bar included — with it.
/// Empty bodies render nothing.
pub(crate) fn render_block(
    body: Vec<Line<'static>>,
    width: usize,
    bg: Color,
    border: Option<Color>,
    style: LayoutStyle,
) -> Vec<Line<'static>> {
    render_block_padded(body, width, bg, border, layout_pad(style))
}

/// [`render_block`] with the vertical pad rows chosen by the caller: the comfy
/// style's full chrome or the compact style's [`VerticalPad::NONE`], see
/// [`layout_pad`].
pub(crate) fn render_block_padded(
    body: Vec<Line<'static>>,
    width: usize,
    bg: Color,
    border: Option<Color>,
    pad: VerticalPad,
) -> Vec<Line<'static>> {
    if body.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(body.len() + usize::from(pad.top) + usize::from(pad.bottom));
    if pad.top {
        out.push(pad_line(Vec::new(), width, bg, border));
    }
    out.extend(render_block_flush(body, width, bg, border));
    if pad.bottom {
        out.push(pad_line(Vec::new(), width, bg, border));
    }
    out
}

/// The same block chrome without the blank row above and below: the horizontal
/// padding only ([`pad_line`] on every wrapped row), for a surface that sits
/// flush against the rows around it — the snug status line. Empty bodies render
/// nothing.
pub(crate) fn render_block_flush(
    body: Vec<Line<'static>>,
    width: usize,
    bg: Color,
    border: Option<Color>,
) -> Vec<Line<'static>> {
    let inner = inner_width(width) as usize;
    let mut out = Vec::with_capacity(body.len());
    for mut line in body {
        // A line's own style sits under its spans, as ratatui's `Line` does, and
        // its background also dresses the whole row — the padding columns and
        // the left bar included — so a row painted as the pointer's hover reads
        // across the panel width rather than only under its text. Body spans
        // with no background of their own inherit the row's, which is the
        // block's unless the line names one.
        let row_bg = line.style.bg.unwrap_or(bg);
        for span in &mut line.spans {
            span.style = line.style.patch(span.style);
            if span.style.bg.is_none() {
                span.style = span.style.bg(row_bg);
            }
        }
        // Wrap to the content width here rather than letting ratatui re-wrap the
        // padded line: its continuation rows would start at column 0, outside
        // the block's padding and background.
        for rows in wrap_spans(line.spans, inner) {
            out.push(pad_line(rows, width, row_bg, border));
        }
    }
    out
}

/// Wrap `spans` to `max_w` display columns, preferring to break at the last
/// whitespace on the row and falling back to a hard break for a single word
/// longer than the row. Each returned row is a fresh span vector carrying the
/// original styles.
pub(crate) fn wrap_spans(spans: Vec<Span<'static>>, max_w: usize) -> Vec<Vec<Span<'static>>> {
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
pub(crate) fn pad_line(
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
