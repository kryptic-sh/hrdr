use ratatui::style::Modifier;
use ratatui::text::Line;

use super::*;
use crate::ui::{
    BlockKind,
    inner_width,
};

fn sender(name: &str, machine: Option<&str>) -> PeerIdentity {
    PeerIdentity {
        session_id: "peer-session".into(),
        session_name: name.into(),
        cwd: "/repo".into(),
        agent: "reviewer".into(),
        machine: machine.map(str::to_string),
        fingerprint: None,
        harness: None,
    }
}

fn text_of(line: &Line<'_>) -> String {
    line.spans.iter().map(|s| s.content.as_ref()).collect()
}

/// A received peer message folds to one line naming the sender and the
/// message's first content line — leading blank lines skipped, multiline bodies
/// cut after their first line, control characters gone.
#[test]
fn a_received_message_collapses_to_its_first_content_line() {
    let theme = Theme::default();
    let peer = sender("reviewer", Some("workstation"));
    let one_line = received_summary(&peer, "the peer's line", &theme, 80);
    assert_eq!(
        text_of(&one_line[0]),
        "received message from reviewer@workstation: the peer's line"
    );

    let multiline = received_summary(
        &peer,
        "\n  \nthe release is blocked\nsecond line\nthird",
        &theme,
        80,
    );
    assert_eq!(
        text_of(&multiline[0]),
        "received message from reviewer@workstation: the release is blocked"
    );

    let hostile = received_summary(&peer, "bad\u{1b}line\u{202e}\nrest", &theme, 80);
    assert_eq!(
        text_of(&hostile[0]),
        "received message from reviewer@workstation: badline"
    );

    // A body with nothing to show keeps the prefix, with no dangling colon.
    let empty = received_summary(&peer, "  \n\t\n", &theme, 80);
    assert_eq!(
        text_of(&empty[0]),
        "received message from reviewer@workstation"
    );
}

/// A sent or relayed peer message folds to one line naming the target agent and
/// the message's first content line; the sender a relayed message came from
/// stays on the opened header.
#[test]
fn a_sent_message_collapses_to_its_target_and_first_content_line() {
    let theme = Theme::default();
    let sent = relayed_summary("main", "the reply to the peer\nmore detail", &theme, 80);
    assert_eq!(
        text_of(&sent[0]),
        "sent message to main: the reply to the peer"
    );

    // The target label is sanitized like every other display label.
    let hostile = relayed_summary("task#8\u{1b}", "  \nbody line", &theme, 80);
    assert_eq!(text_of(&hostile[0]), "sent message to task#8: body line");

    let empty = relayed_summary("task#8", "", &theme, 80);
    assert_eq!(text_of(&empty[0]), "sent message to task#8");
}

/// A summary longer than the block's content width is cut to it with an
/// ellipsis, so the block stays one row wide however long the message is.
#[test]
fn a_summary_wider_than_the_block_is_cut_with_an_ellipsis() {
    let theme = Theme::default();
    let peer = sender("reviewer", None);
    let long = "the quick brown fox jumps over the lazy dog";
    let full = format!("received message from reviewer: {long}");
    for width in [40usize, 24, 12] {
        let inner = inner_width(width);
        let lines = received_summary(&peer, long, &theme, inner);
        assert_eq!(lines.len(), 1, "the summary is one line at {width} columns");
        let text = text_of(&lines[0]);
        assert!(
            lines[0].width() <= usize::from(inner),
            "the summary fits the inner width at {width} columns: {text:?}"
        );
        // The cut keeps the longest prefix of the summary that fits and
        // spends the last column on the ellipsis.
        let budget = usize::from(inner).saturating_sub(1);
        let kept: String = full.chars().take(budget).collect();
        assert_eq!(text, format!("{kept}…"), "cut at {width} columns");
    }
    // A summary that fits keeps every character and carries no ellipsis.
    let fits = received_summary(&peer, "short", &theme, inner_width(80));
    assert_eq!(text_of(&fits[0]), "received message from reviewer: short");
}

/// The summary line wears the header's style on the peer block's own surface,
/// and opening the message brings back the direction header over the markdown
/// body, with the model-facing provenance framing still stripped.
#[test]
fn opening_a_peer_message_restores_its_header_and_body() {
    let theme = Theme::default();
    let md_theme = theme.md_theme();
    let peer = sender("reviewer", Some("workstation"));
    let summary = received_summary(&peer, "the peer's line", &theme, 80);
    let style = summary[0].spans[0].style;
    assert_eq!(style.fg, Some(theme.assistant));
    assert!(style.add_modifier.contains(Modifier::BOLD));

    let received = received_lines(
        &peer,
        "the peer's line\nsecond line",
        &theme,
        &md_theme,
        BlockKind::PeerReceived.bg(&theme),
        80,
    );
    assert_eq!(
        text_of(&received[0]),
        "← peer message from reviewer@workstation"
    );
    let body: String = received[1..]
        .iter()
        .map(text_of)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(body.contains("the peer's line"), "{body:?}");
    assert!(body.contains("second line"), "{body:?}");

    let relayed = relayed_lines(
        "task#8",
        "main",
        "the reply to the peer",
        &theme,
        &md_theme,
        BlockKind::PeerSent.bg(&theme),
        80,
    );
    assert_eq!(text_of(&relayed[0]), "→ peer message from task#8 to main");
    let body: String = relayed[1..]
        .iter()
        .map(text_of)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(body.contains("the reply to the peer"), "{body:?}");
}
