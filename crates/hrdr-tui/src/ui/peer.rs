//! Peer message blocks: a collapsed one-line summary and, opened, the
//! direction header with the clean body.

use ratatui::style::Style;
use ratatui::text::{
    Line,
    Span,
};

use hrdr_transcript::{
    PeerIdentity,
    first_content_line,
    sanitize_display_label,
};

use super::modals::truncate_columns;
use super::*;

/// A received peer message folded to its one summary line:
/// `received message from {agent}: {first line of message}` — the first line
/// that carries content, cut to the block's inner width. A message with no
/// content line at all keeps the prefix alone, so no summary ends in a bare
/// colon.
pub(super) fn received_summary(
    sender: &PeerIdentity,
    text: &str,
    theme: &Theme,
    inner: u16,
) -> Vec<Line<'static>> {
    let prefix = format!("received message from {}", sender.display_label());
    summary_lines(&prefix, text, theme, inner)
}

/// A sent or relayed peer message folded to its one summary line:
/// `sent message to {agent}: {first line of message}`, naming the target
/// agent. The sender a relayed message was forwarded from stays on the block's
/// expanded header, which names both endpoints.
pub(super) fn relayed_summary(
    to: &str,
    text: &str,
    theme: &Theme,
    inner: u16,
) -> Vec<Line<'static>> {
    let prefix = format!("sent message to {}", sanitize_display_label(to));
    summary_lines(&prefix, text, theme, inner)
}

/// One collapsed summary line: `{prefix}: {first content line}`, cut to `inner`
/// display columns with an ellipsis when it is longer than the block's content
/// width. The message text is peer-written, so it passes through
/// [`first_content_line`] — control and invisible characters stripped, blank
/// lines skipped.
fn summary_lines(prefix: &str, text: &str, theme: &Theme, inner: u16) -> Vec<Line<'static>> {
    let summary = match first_content_line(text) {
        Some(line) => format!("{prefix}: {line}"),
        None => prefix.to_string(),
    };
    let style = Style::default().fg(theme.assistant).bold();
    vec![Line::from(Span::styled(
        truncate_columns(&summary, usize::from(inner)),
        style,
    ))]
}

/// A received peer message opened in full: a bold header naming the sender,
/// then the message as markdown on the block's surface.
pub(super) fn received_lines(
    sender: &PeerIdentity,
    text: &str,
    theme: &Theme,
    md_theme: &hjkl_markdown_tui::MdTheme,
    bg: Color,
    inner: u16,
) -> Vec<Line<'static>> {
    message_lines(
        &format!("← peer message from {}", sender.display_label()),
        text,
        theme,
        md_theme,
        bg,
        inner,
    )
}

/// A sent or relayed peer message opened in full: a bold header naming both
/// endpoints, then the message as markdown on the block's surface.
pub(super) fn relayed_lines(
    from: &str,
    to: &str,
    text: &str,
    theme: &Theme,
    md_theme: &hjkl_markdown_tui::MdTheme,
    bg: Color,
    inner: u16,
) -> Vec<Line<'static>> {
    message_lines(
        &format!(
            "→ peer message from {} to {}",
            sanitize_display_label(from),
            sanitize_display_label(to)
        ),
        text,
        theme,
        md_theme,
        bg,
        inner,
    )
}

/// An opened peer block's body: the header line, then the peer's message as
/// markdown.
fn message_lines(
    header: &str,
    body: &str,
    theme: &Theme,
    md_theme: &hjkl_markdown_tui::MdTheme,
    bg: Color,
    inner: u16,
) -> Vec<Line<'static>> {
    let mut lines = text_lines(header, Style::default().fg(theme.assistant).bold());
    lines.extend(markdown_lines(body, md_theme, bg, inner));
    lines
}

#[cfg(test)]
mod tests;
