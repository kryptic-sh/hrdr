//! Peer message blocks: the direction header and the clean body.

use hrdr_transcript::{
    PeerIdentity,
    sanitize_display_label,
};

use super::*;

/// A received peer message block's body: a bold header naming the sender,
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

/// A sent or relayed peer message block's body: a bold header naming both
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

/// A peer block's body: the header line, then the peer's message as markdown.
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
