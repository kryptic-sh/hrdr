//! The sticky excerpt: the last user message above the viewport, drawn as a
//! one-row band on the transcript's top row, and the user-message jump the band
//! and the `Shift+Up`/`Shift+Down` binds share.

use ratatui::style::Style;
use ratatui::text::{
    Line,
    Span,
};

use super::assembly::UserMsg;
use super::{
    expand_tabs,
    inner_width,
    pad_line,
    truncate_spans,
};
use crate::theme::Theme;

/// Where one user message sits in the framed transcript, in from-top rows.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct UserMark {
    /// Its 1-based message number — what `pending_goto` takes.
    pub(crate) number: usize,
    /// Transcript index of the entry holding its text.
    pub(crate) entry: usize,
    /// First row of its block, from the top of the transcript.
    pub(crate) top: usize,
    /// One past its block's last row.
    pub(crate) end: usize,
}

/// The framed transcript's user messages: the assembly's message numbers and
/// the chunk rows each one lands on.
///
/// A message's chunk is the one `msg_at` maps its number to — the same mapping
/// `/goto` jumps by — so the excerpt and the jump cannot disagree about where a
/// message starts.
pub(super) fn user_marks(users: &[UserMsg], msg_at: &[usize], cum: &[usize]) -> Vec<UserMark> {
    users
        .iter()
        .filter_map(|msg| {
            let chunk = *msg_at.get(msg.number.checked_sub(1)?)?;
            let top = *cum.get(chunk)?;
            Some(UserMark {
                number: msg.number,
                entry: msg.entry,
                top,
                end: cum.get(chunk + 1).copied().unwrap_or(top),
            })
        })
        .collect()
}

/// The message the sticky excerpt names for a viewport whose first visible row
/// is `viewport_top`: the newest user message whose block ends at or above that
/// row — the last one scrolled wholly out of view. `None` when every user
/// message still reaches into the viewport.
pub(crate) fn excerpt_target(marks: &[UserMark], viewport_top: usize) -> Option<UserMark> {
    marks
        .iter()
        .rev()
        .find(|mark| mark.end <= viewport_top)
        .copied()
}

/// The message `Shift+Up` jumps to: the newest user message whose block starts
/// above the viewport's first row. At the bottom of the transcript that is the
/// newest prompt — or the newest one still hidden above the viewport when the
/// last prompt sits on screen with no room left to scroll it to the top.
///
/// Landing a message puts its block at the viewport's top row, so the next
/// press finds only strictly earlier messages above it: the walk reaches the
/// first message and stays there rather than repeating one.
pub(crate) fn previous_user_message(marks: &[UserMark], viewport_top: usize) -> Option<UserMark> {
    marks
        .iter()
        .rev()
        .find(|mark| mark.top < viewport_top)
        .copied()
}

/// The message `Shift+Down` jumps to: the next user message after the one the
/// viewport's top row sits at or above, and the first one when the view is
/// above them all. `None` when no user message lies below.
pub(crate) fn next_user_message(marks: &[UserMark], viewport_top: usize) -> Option<UserMark> {
    match marks.iter().rposition(|mark| mark.top <= viewport_top) {
        Some(at) => marks.get(at + 1).copied(),
        None => marks.first().copied(),
    }
}

/// The excerpt band's single row: the `↑` marker and the message's first line
/// of text on the user's own surface, cut to the area's width.
pub(super) fn band_line(text: &str, width: usize, theme: &Theme) -> Line<'static> {
    let first = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    let spans = vec![
        Span::styled("↑ ", Style::default().fg(theme.muted)),
        Span::styled(
            expand_tabs(first),
            Style::default().fg(theme.md_theme().text),
        ),
    ];
    let clipped = truncate_spans(spans, usize::from(inner_width(width)));
    pad_line(clipped, width, theme.user_bg, Some(theme.prompt_border))
}

#[cfg(test)]
mod tests;
