//! Display projection of a transcript [`Entry`]: the text a person sees, with
//! model-facing wrapper framing removed.
//!
//! [`Entry::display`] borrows the stored strings unchanged when the cleaner
//! removes nothing, so a clean transcript allocates nothing. The stored entry
//! is never rewritten: saved sessions, `.jsonl` logs and model history keep
//! the raw bytes.

use std::borrow::Cow;

use crate::Entry;
use crate::EntryKind;
use crate::PeerIdentity;
use crate::wrapper::{
    strip_for_display,
    strip_verified_peer_for_display,
};

/// One transcript entry as a person sees it: every text field cleaned through
/// [`strip_for_display`], borrowed when nothing was stripped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DisplayEntry<'a> {
    /// The session banner, which carries no text of its own.
    Header,
    /// The user's prompt text, cleaned.
    User(Cow<'a, str>),
    /// The assistant's reply text, cleaned.
    Assistant(Cow<'a, str>),
    /// One thinking block: its text, cleaned, and its measured duration when
    /// the block has ended.
    Reasoning {
        /// The thought text, cleaned.
        text: Cow<'a, str>,
        /// How many milliseconds the thought was open; `None` while it streams.
        took_ms: Option<u64>,
    },
    /// One tool call: its identity, cleaned arguments and output, and how it
    /// ended.
    Tool {
        /// The provider's tool-call id; never wrapper-framed, so borrowed raw.
        id: &'a str,
        /// The tool's name; never wrapper-framed, so borrowed raw.
        name: &'a str,
        /// The tool's arguments, cleaned.
        args: Cow<'a, str>,
        /// The tool's output, cleaned.
        result: Cow<'a, str>,
        /// Whether the call succeeded once it finished.
        ok: bool,
        /// Whether the call has finished.
        done: bool,
    },
    /// A system or error notice, cleaned.
    System(Cow<'a, str>),
    /// Session-lifecycle chrome, cleaned.
    Notice(Cow<'a, str>),
    /// A peer message delivered into this agent's context: who sent it and
    /// the message body, with the verified provenance header, the wrapper's
    /// `source:` label and the wrapper framing removed.
    PeerReceived {
        /// The verified sender identity the delivery carried.
        sender: &'a PeerIdentity,
        /// The message text, cleaned.
        text: Cow<'a, str>,
    },
    /// A peer message sent or relayed from this agent: the two agent labels
    /// and the message body, cleaned.
    PeerRelayed {
        /// The agent label the message came from.
        from: &'a str,
        /// The agent label the message went to.
        to: &'a str,
        /// The message text, cleaned.
        text: Cow<'a, str>,
    },
    /// The per-turn stats line, cleaned.
    Stats(Cow<'a, str>),
    /// A unified diff, cleaned.
    Diff(Cow<'a, str>),
}

impl Entry {
    /// This entry as a person sees it, with wrapper framing removed from every
    /// text field. Nothing is copied when the entry carries no wrapper framing.
    pub fn display(&self) -> DisplayEntry<'_> {
        match &self.kind {
            EntryKind::Header => DisplayEntry::Header,
            EntryKind::User(s) => DisplayEntry::User(strip_for_display(s)),
            EntryKind::Assistant(s) => DisplayEntry::Assistant(strip_for_display(s)),
            EntryKind::Reasoning { text, took_ms } => DisplayEntry::Reasoning {
                text: strip_for_display(text),
                took_ms: *took_ms,
            },
            EntryKind::Tool {
                id,
                name,
                args,
                result,
                ok,
                done,
            } => DisplayEntry::Tool {
                id,
                name,
                args: strip_for_display(args),
                result: strip_for_display(result),
                ok: *ok,
                done: *done,
            },
            EntryKind::System(s) => DisplayEntry::System(strip_for_display(s)),
            EntryKind::Notice(s) => DisplayEntry::Notice(strip_for_display(s)),
            EntryKind::PeerReceived { sender, text } => DisplayEntry::PeerReceived {
                sender,
                text: strip_verified_peer_for_display(text),
            },
            EntryKind::PeerRelayed { from, to, text } => DisplayEntry::PeerRelayed {
                from,
                to,
                text: strip_for_display(text),
            },
            EntryKind::Stats(s) => DisplayEntry::Stats(strip_for_display(s)),
            EntryKind::Diff(s) => DisplayEntry::Diff(strip_for_display(s)),
        }
    }
}

#[cfg(test)]
mod tests;
