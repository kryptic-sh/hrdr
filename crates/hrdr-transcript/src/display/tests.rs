use super::*;
use crate::wrapper::{
    session_lists_block,
    untrusted_block,
    verified_peer_block,
};
use jiff::Timestamp;

const NONCE: &str = "0011223344556677";

/// An untrusted block with a visible label and body — cleaned, its opening
/// line becomes `source: tool`.
fn untrusted(body: &str) -> String {
    untrusted_block(NONCE, "tool", body)
}

/// A verified peer block with its own label and trust note.
fn verified(body: &str) -> String {
    verified_peer_block(NONCE, "peer", body)
}

/// A plain `Entry` at a fixed time, so its serialized form is comparable.
fn entry(kind: EntryKind) -> Entry {
    Entry::at(
        kind,
        Timestamp::from_second(1_700_000_000).expect("timestamp"),
    )
}

/// What `strip_for_display` leaves of a labelled, tagged wrapper.
fn tagged(label: &str, body: &str) -> String {
    format!("source: {label}\n{body}")
}

/// Every text-carrying entry kind cleans its wrapper framing and keeps its
/// body. One entry per field so a kind that forgot the projection fails here.
#[test]
fn every_entry_kind_cleans_its_text_fields() {
    let cases: Vec<(Entry, DisplayEntry<'static>)> = vec![
        (entry(EntryKind::Header), DisplayEntry::Header),
        (
            entry(EntryKind::User(untrusted("user body"))),
            DisplayEntry::User(Cow::Owned(tagged("tool", "user body"))),
        ),
        (
            entry(EntryKind::Assistant(verified("assistant body"))),
            DisplayEntry::Assistant(Cow::Owned(tagged("peer", "assistant body"))),
        ),
        (
            entry(EntryKind::Reasoning {
                text: session_lists_block("todo one"),
                took_ms: Some(42),
            }),
            DisplayEntry::Reasoning {
                text: Cow::Owned("todo one\n".to_string()),
                took_ms: Some(42),
            },
        ),
        (
            entry(EntryKind::Tool {
                id: "call-1".to_string(),
                name: "shell".to_string(),
                args: untrusted("args body"),
                result: verified("result body"),
                ok: true,
                done: true,
            }),
            DisplayEntry::Tool {
                id: "call-1",
                name: "shell",
                args: Cow::Owned(tagged("tool", "args body")),
                result: Cow::Owned(tagged("peer", "result body")),
                ok: true,
                done: true,
            },
        ),
        (
            entry(EntryKind::System(untrusted("system body"))),
            DisplayEntry::System(Cow::Owned(tagged("tool", "system body"))),
        ),
        (
            entry(EntryKind::Notice(verified("notice body"))),
            DisplayEntry::Notice(Cow::Owned(tagged("peer", "notice body"))),
        ),
        (
            entry(EntryKind::Stats(session_lists_block("stats body"))),
            DisplayEntry::Stats(Cow::Owned("stats body\n".to_string())),
        ),
        (
            entry(EntryKind::Diff(untrusted("diff body"))),
            DisplayEntry::Diff(Cow::Owned(tagged("tool", "diff body"))),
        ),
    ];
    for (entry, expected) in &cases {
        let shown = entry.display();
        assert_eq!(&shown, expected);
        let text = match &shown {
            DisplayEntry::Header => continue,
            DisplayEntry::User(t)
            | DisplayEntry::Assistant(t)
            | DisplayEntry::Reasoning { text: t, .. }
            | DisplayEntry::System(t)
            | DisplayEntry::Notice(t)
            | DisplayEntry::Stats(t)
            | DisplayEntry::Diff(t) => t.as_ref(),
            DisplayEntry::Tool { args, result, .. } => {
                assert!(!args.contains("<untrusted-content"), "{args}");
                assert!(!result.contains("<verified-agent-message"), "{result}");
                continue;
            }
        };
        for framing in [
            "<untrusted-content",
            "<verified-agent-message",
            "</untrusted-content",
            "</verified-agent-message",
            "<session_lists>",
            "</session_lists>",
            NONCE,
            "[The block above",
        ] {
            assert!(!text.contains(framing), "{framing} surfaced in {text:?}");
        }
    }
}

/// An entry with no wrapper framing borrows its own strings — the projection
/// allocates nothing for a clean transcript.
#[test]
fn a_clean_entry_displays_without_copying() {
    let assert_borrowed = |entry: Entry| match entry.display() {
        DisplayEntry::Header => {}
        DisplayEntry::User(Cow::Borrowed(_))
        | DisplayEntry::Assistant(Cow::Borrowed(_))
        | DisplayEntry::Reasoning {
            text: Cow::Borrowed(_),
            ..
        }
        | DisplayEntry::System(Cow::Borrowed(_))
        | DisplayEntry::Notice(Cow::Borrowed(_))
        | DisplayEntry::Stats(Cow::Borrowed(_))
        | DisplayEntry::Diff(Cow::Borrowed(_)) => {}
        DisplayEntry::Tool {
            id,
            name,
            args: Cow::Borrowed(_),
            result: Cow::Borrowed(_),
            ..
        } => {
            assert!(!id.is_empty() && !name.is_empty());
        }
        other => panic!("a clean entry must borrow, got {other:?}"),
    };
    assert_borrowed(entry(EntryKind::Header));
    assert_borrowed(entry(EntryKind::User("plain user".into())));
    assert_borrowed(entry(EntryKind::Assistant("plain answer".into())));
    assert_borrowed(entry(EntryKind::Reasoning {
        text: "plain thought".into(),
        took_ms: Some(7),
    }));
    assert_borrowed(entry(EntryKind::Tool {
        id: "call-1".into(),
        name: "shell".into(),
        args: "{}".into(),
        result: "ok".into(),
        ok: true,
        done: true,
    }));
    assert_borrowed(entry(EntryKind::System("plain system".into())));
    assert_borrowed(entry(EntryKind::Notice("plain notice".into())));
    assert_borrowed(entry(EntryKind::Stats("1.2s".into())));
    assert_borrowed(entry(EntryKind::Diff("+added".into())));
}

/// Projecting an entry never mutates it: its stored text and serialized bytes
/// stay exactly as written, wrapper framing included.
#[test]
fn display_leaves_the_stored_entry_and_its_json_untouched() {
    let raw_result = verified("result body");
    let entry = entry(EntryKind::Tool {
        id: "call-1".into(),
        name: "shell".into(),
        args: untrusted("args body"),
        result: raw_result.clone(),
        ok: true,
        done: true,
    });
    let before = serde_json::to_string(&entry).expect("serialize");
    assert!(before.contains("<untrusted-content-"), "{before}");
    assert!(before.contains("verified-agent-message"), "{before}");

    let shown = entry.display();
    let DisplayEntry::Tool { result, .. } = &shown else {
        panic!("tool entry must display as a tool");
    };
    assert_eq!(result.as_ref(), tagged("peer", "result body"));

    let after = serde_json::to_string(&entry).expect("serialize");
    assert_eq!(after, before, "display must not rewrite the stored entry");
    let EntryKind::Tool {
        args,
        result: stored,
        ..
    } = &entry.kind
    else {
        panic!("tool entry must keep its kind");
    };
    assert!(args.contains("<untrusted-content-"), "{args}");
    assert_eq!(stored, &raw_result);
}
