//! Splitting a typed draft into the items it submits as.
//!
//! A draft is not always one thing. The owner's rule (2026-12-18): each line
//! starting with `/`, `!` or `:!` is one item of its own, and each run of other
//! lines is one message, in the order written. So a pasted block holding a
//! question, a `/compact` and a `!git status` submits those three in that order
//! instead of becoming one model turn.

/// One item a draft submits as, in submission order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DraftItem {
    /// A run of lines that are neither a slash command nor a shell escape: one
    /// message for the model, its lines joined with `\n` as typed.
    Message(String),
    /// One line starting with `/`: a slash command, as typed.
    Slash(String),
    /// One line starting with `!` or `:!`: a shell escape, its prefix included.
    Shell(String),
}

impl DraftItem {
    /// The item's text as typed: the one line, or the run of lines it was split
    /// from.
    ///
    /// Joining every item's text with `\n` gives back the lines the draft was
    /// split into, in order, and nothing more: `str::lines` drops the line
    /// endings (a trailing newline, and `\r`), and a blank line that is no part
    /// of a message run — leading, trailing, or between items — is no item at
    /// all ([`split_draft`]).
    pub fn text(&self) -> &str {
        match self {
            Self::Message(text) | Self::Slash(text) | Self::Shell(text) => text,
        }
    }
}

/// Split `draft` by line, keeping submission order: each line starting with
/// `/`, `!` or `:!` is one [`DraftItem::Slash`] or [`DraftItem::Shell`] of its
/// own, and each run of other lines is one [`DraftItem::Message`].
///
/// A line is classified by how it starts: leading whitespace means the line is
/// message text, not an escape. Blank lines belong to the message run they sit
/// in, and a run of blank lines alone is no item at all.
pub fn split_draft(draft: &str) -> Vec<DraftItem> {
    let mut items: Vec<DraftItem> = Vec::new();
    let mut message: Vec<&str> = Vec::new();
    let flush = |message: &mut Vec<&str>, items: &mut Vec<DraftItem>| {
        if message.iter().any(|line| !line.trim().is_empty()) {
            items.push(DraftItem::Message(message.join("\n")));
        }
        message.clear();
    };
    for line in draft.lines() {
        let item = if line.starts_with(":!") || line.starts_with('!') {
            Some(DraftItem::Shell(line.to_string()))
        } else if line.starts_with('/') {
            Some(DraftItem::Slash(line.to_string()))
        } else {
            None
        };
        match item {
            Some(item) => {
                flush(&mut message, &mut items);
                items.push(item);
            }
            None => message.push(line),
        }
    }
    flush(&mut message, &mut items);
    items
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The owner's example (2026-12-18): two message lines, `/some command`,
    /// `! some cli command`, one more message line — four items: the two-line
    /// message, the command, the shell escape, the last message.
    #[test]
    fn the_owners_four_item_example_splits_in_order() {
        let draft = "\
line one
line two
/some command
! some cli command
line four";
        assert_eq!(
            split_draft(draft),
            vec![
                DraftItem::Message("line one\nline two".to_string()),
                DraftItem::Slash("/some command".to_string()),
                DraftItem::Shell("! some cli command".to_string()),
                DraftItem::Message("line four".to_string()),
            ]
        );
    }

    /// Splitting loses nothing: the items' texts, joined back line by line, are
    /// the draft.
    #[test]
    fn the_items_join_back_into_the_draft() {
        for draft in [
            "just one line",
            "line one\nline two",
            "/compact keep the paths",
            "line one\nline two\n/some command\n! some cli command\nline four",
            "a\n\nb\n:!ls\nafter",
            "/one\n/two\n/three",
        ] {
            let joined = split_draft(draft)
                .iter()
                .map(|item| item.text().to_string())
                .collect::<Vec<_>>()
                .join("\n");
            assert_eq!(joined, draft, "{draft:?}");
        }
    }

    /// A `:`-prefixed shell escape is a `Shell` item like `!`, and a line that
    /// only mentions one part-way through is message text.
    #[test]
    fn colon_bang_is_a_shell_escape_and_only_a_leading_prefix_counts() {
        assert_eq!(
            split_draft(":!git status"),
            vec![DraftItem::Shell(":!git status".to_string())]
        );
        assert_eq!(
            split_draft("run /compact later\nand !this too"),
            vec![DraftItem::Message(
                "run /compact later\nand !this too".to_string()
            )]
        );
        // Leading whitespace means the line is text, not an escape.
        assert_eq!(
            split_draft("  !not an escape"),
            vec![DraftItem::Message("  !not an escape".to_string())]
        );
    }

    /// A path-like line is still a `/` item: deciding whether `/etc/hosts
    /// looks wrong` is a command or a message is the frontend's rule, and it
    /// reaches it as one item either way.
    #[test]
    fn a_slash_line_is_one_item_whatever_it_turns_out_to_be() {
        assert_eq!(
            split_draft("what does /etc/hosts do?"),
            vec![DraftItem::Message("what does /etc/hosts do?".to_string())]
        );
        assert_eq!(
            split_draft("/etc/hosts looks wrong"),
            vec![DraftItem::Slash("/etc/hosts looks wrong".to_string())]
        );
    }

    /// An empty draft submits nothing, and a trailing newline adds no item.
    #[test]
    fn an_empty_draft_has_no_items() {
        assert!(split_draft("").is_empty());
        assert!(
            split_draft("  \n\t\n").is_empty(),
            "no message in blank lines"
        );
        assert_eq!(
            split_draft("one line\n"),
            vec![DraftItem::Message("one line".to_string())]
        );
        // Blank lines between items are not an item of their own, so they are
        // not part of the round trip.
        assert_eq!(
            split_draft("\n/exit"),
            vec![DraftItem::Slash("/exit".to_string())]
        );
    }
}
