//! The messaging seam: one channel type both kinds of conversation use.
//!
//! A channel is an [`Address`] plus a [`Mailbox`]. The mailbox **is** the queue
//! — bounded, ordered and policy-aware — and a [`Transport`] only moves an
//! [`Envelope`] between addresses; it never queues and never applies policy.
//! Every hop in the system (parent → child, session → session, and later
//! machine → machine) is a send on a mailbox, carried by whichever transport
//! reaches it.
//!
//! See `docs/plan/01-messaging-seam.md`, "Design note (Step 2)", for the design
//! this is the first slice of.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::io;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use hrdr_llm::MessageOrigin;
use tokio::sync::Notify;

use crate::messaging::SendStatus;
use crate::{PeerIdentity, Steer};

/// Most envelopes a [`Mailbox`] will queue.
pub const MAX_INBOX_MESSAGES: usize = 128;

/// Most bytes a [`Mailbox`] will queue, counted as the queued bodies'
/// `sent.len() + display.len()` — attachments are **not** counted.
///
/// The local-IPC layer (`messaging`) spends this same budget but accounts a peer
/// message as its body plus the sender metadata; moving that layer onto the
/// mailbox unifies the two accountings in a later slice.
pub const MAX_INBOX_BYTES: usize = 1024 * 1024;

/// Who an [`Address`] names within a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AgentId {
    /// The session's main (orchestrating) agent.
    Main,
    /// A delegated sub-agent, by its task id.
    Task(u64),
}

/// A channel: one session, and one agent in it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Address {
    pub session: String,
    pub agent: AgentId,
}

impl Address {
    /// The session's main agent — the one address a session always has.
    pub fn main(session: impl Into<String>) -> Self {
        Self {
            session: session.into(),
            agent: AgentId::Main,
        }
    }
}

/// Where a message comes from: the single home for provenance that today is
/// split between `Steer::peer` and the `MessageOrigin` chosen at push time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    /// The user speaking — in a pane, or through the main agent acting for them.
    User,
    /// A verified peer send: framed as untrusted peer input, never run through
    /// human prompt processing.
    Peer(PeerIdentity),
    /// A background task's report.
    Tool(u64),
    /// A harness nudge — goal/TODO prompts and the like.
    System,
}

impl Origin {
    /// Whether this is a peer send, which the mailbox never merges.
    pub fn is_peer(&self) -> bool {
        matches!(self, Self::Peer(_))
    }

    /// The provenance [`Steer`]s used to carry here, recorded in history.
    ///
    /// `Origin` is the whole answer because [`Mailbox::send`] folds a body's
    /// `Steer::peer` into it; once that field is deleted the duplicate is gone
    /// rather than merely normalised.
    pub fn message_origin(&self) -> MessageOrigin {
        match self {
            Self::User => MessageOrigin::User,
            Self::Peer(_) => MessageOrigin::Peer,
            Self::Tool(_) => MessageOrigin::Tool,
            Self::System => MessageOrigin::Nudge,
        }
    }
}

/// One message in flight: where it came from, and the body a turn will read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Envelope {
    pub from: Origin,
    pub body: Steer,
}

impl Envelope {
    /// The envelope a bare [`Steer`] becomes, with the body's `Steer::peer`
    /// folded into the origin.
    ///
    /// This is the temporary bridge [`Mailbox::send`] documents: the two
    /// carriers of peer-ness agree here, and stay until `Steer::peer` is
    /// deleted and every sender names its [`Origin`] itself.
    pub fn from_steer(steer: Steer) -> Self {
        let from = match &steer.peer {
            Some(peer) => Origin::Peer(peer.clone()),
            None => Origin::User,
        };
        Self { from, body: steer }
    }

    /// What this envelope costs the mailbox's byte budget: the queued body's
    /// `sent.len() + display.len()`. Attachments are **not** counted.
    pub fn len_bytes(&self) -> usize {
        self.body.sent.len() + self.body.display.len()
    }
}

#[derive(Default)]
struct State {
    queue: VecDeque<Envelope>,
    /// The queued envelopes' [`Envelope::len_bytes`], kept in step with the queue.
    bytes: usize,
    /// No new envelope is admitted; what is queued is still drained.
    closed: bool,
}

/// An agent's queue of incoming envelopes — the only place the queueing policy
/// lives: bounds, FIFO order, and the merge rule for adjacent non-peer messages.
pub struct Mailbox {
    state: Mutex<State>,
    notify: Notify,
}

impl Mailbox {
    /// A new, empty mailbox — always in an `Arc`, because a mailbox is always
    /// shared: the transport that delivers to it and the registry that owns the
    /// agent both hold one.
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State::default()),
            notify: Notify::new(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Queue `envelope`, merging it into the previous one where the policy says
    /// to, or refuse it when the mailbox is closed or the envelope does not fit.
    ///
    /// A body that still carries `Steer::peer` and its [`Origin`] are first
    /// folded into agreement — the body's identity into the origin when the
    /// origin is not a peer, and the origin's into a body that has none — so what
    /// is queued says the same thing in both fields and the merge rule reads
    /// [`Origin`] alone. The fold is needed only until the next slice deletes
    /// `Steer::peer`.
    pub fn send(&self, mut envelope: Envelope) -> SendStatus {
        let mut state = self.lock();
        if state.closed {
            return SendStatus::Unavailable;
        }
        // `Steer::peer` is the other peer-ness carrier until the next slice
        // deletes it. Fold both ways: `turn_loop` branches on `body.peer` while
        // `message_origin` reads `Origin`, so a peer that arrived in only one of
        // them would be framed as one and processed as the other.
        if let Some(peer) = &envelope.body.peer
            && !envelope.from.is_peer()
        {
            envelope.from = Origin::Peer(peer.clone());
        } else if envelope.body.peer.is_none()
            && let Origin::Peer(peer) = &envelope.from
        {
            envelope.body.peer = Some(peer.clone());
        }
        // When the user types multiple lines while the agent is running, each
        // push is a separate message on the queue. Merging adjacent messages
        // avoids splitting them into separate user turns — each of which carries
        // the full system prompt and tool definitions, and would be delivered as
        // a separate round-trip — for a burst of lines that are really one
        // thought. A peer message is never merged on either side: its framing
        // must reach the model as its own message. The fold above has already
        // put both fields in agreement, so this rule reads `Origin` alone.
        let merge =
            !envelope.from.is_peer() && state.queue.back().is_some_and(|last| !last.from.is_peer());
        // The count bound is on queued messages, and a merge adds none — so it
        // applies only where the envelope would be pushed.
        if !merge && state.queue.len() >= MAX_INBOX_MESSAGES {
            return SendStatus::QueueFull;
        }
        // A merge puts a `'\n'` in front of each of the two strings, and those
        // bytes count against the same budget.
        let separator = if merge { 2 } else { 0 };
        if state.bytes + envelope.len_bytes() + separator > MAX_INBOX_BYTES {
            return SendStatus::QueueFull;
        }
        let incoming = envelope.len_bytes();
        if merge && let Some(last) = state.queue.back_mut() {
            last.body.display.push('\n');
            last.body.display.push_str(&envelope.body.display);
            last.body.sent.push('\n');
            last.body.sent.push_str(&envelope.body.sent);
            // The merged text still refers to them, so the attachments merge too
            // — dropping them here would leave the labels in `sent` pointing at
            // images the model never received.
            last.body.attachments.extend(envelope.body.attachments);
            state.bytes += incoming + separator;
        } else {
            state.queue.push_back(envelope);
            state.bytes += incoming;
        }
        drop(state);
        self.notify.notify_one();
        SendStatus::Accepted
    }

    /// Take the oldest queued envelope, if any.
    pub fn try_recv(&self) -> Option<Envelope> {
        let mut state = self.lock();
        let envelope = state.queue.pop_front()?;
        state.bytes -= envelope.len_bytes();
        Some(envelope)
    }

    /// Wait for the oldest queued envelope.
    ///
    /// Returns `None` once the mailbox is closed and what was queued before the
    /// close has been drained. A `send` on an idle mailbox wakes this.
    pub async fn recv(&self) -> Option<Envelope> {
        loop {
            // Registered before the queue is inspected, so a `send` (or a
            // close) between the check and the await is not missed.
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut state = self.lock();
                if let Some(envelope) = state.queue.pop_front() {
                    state.bytes -= envelope.len_bytes();
                    return Some(envelope);
                }
                if state.closed {
                    return None;
                }
            }
            notified.await;
        }
    }

    /// Stop admitting new envelopes and wake the receiver. Already-queued
    /// envelopes stay available until they are drained.
    pub fn close(&self) {
        self.lock().closed = true;
        self.notify.notify_one();
    }

    /// Envelopes queued and not yet received.
    pub fn len(&self) -> usize {
        self.lock().queue.len()
    }

    pub fn is_empty(&self) -> bool {
        self.lock().queue.is_empty()
    }

    /// The queued envelopes, oldest first, cloned.
    ///
    /// A reader that has to answer a question about the queue — what is waiting,
    /// how much of it is peer traffic — reads this rather than holding the lock
    /// across its own work.
    pub fn snapshot(&self) -> Vec<Envelope> {
        self.lock().queue.iter().cloned().collect()
    }

    /// Remove and return the newest queued envelope `matches`, leaving the rest
    /// in order.
    ///
    /// "Newest" is what a recall needs: taking the most recent human message back
    /// for editing must not disturb a peer delivery queued after it.
    pub fn take_newest(&self, matches: impl FnMut(&Envelope) -> bool) -> Option<Envelope> {
        let mut state = self.lock();
        let index = state.queue.iter().rposition(matches)?;
        let envelope = state.queue.remove(index)?;
        state.bytes -= envelope.len_bytes();
        Some(envelope)
    }
}

/// Moves an [`Envelope`] between addresses. A transport never queues and never
/// applies policy: the destination [`Mailbox`] does both.
///
/// `deliver` returns an explicit `impl Future` rather than being an `async fn`
/// in the trait: rustc warns on `async fn` in a public trait in every edition,
/// and the explicit form is what a spawner needs — the future is `Send`, so a
/// caller can move it onto a task. It also keeps the trait non-dyn-compatible
/// on purpose: a runtime-chosen transport will need an enum wrapper over its
/// variants, not an `Arc<dyn Transport>`.
pub trait Transport: Send + Sync {
    fn deliver(
        &self,
        to: &Address,
        envelope: Envelope,
    ) -> impl Future<Output = io::Result<SendStatus>> + Send;
}

/// The in-process transport: every address maps to a live [`Mailbox`] in this
/// process, so a delivery is a `send` with nothing on the wire.
#[derive(Clone, Default)]
pub struct InProcess {
    mailboxes: Arc<Mutex<HashMap<Address, Arc<Mailbox>>>>,
}

impl InProcess {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&self, address: Address, mailbox: Arc<Mailbox>) {
        self.lock().insert(address, mailbox);
    }

    pub fn unregister(&self, address: &Address) {
        self.lock().remove(address);
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<Address, Arc<Mailbox>>> {
        self.mailboxes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

impl Transport for InProcess {
    async fn deliver(&self, to: &Address, envelope: Envelope) -> io::Result<SendStatus> {
        let mailbox = self.lock().get(to).cloned();
        Ok(match mailbox {
            Some(mailbox) => mailbox.send(envelope),
            None => SendStatus::Unavailable,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::task::Poll;
    use std::time::Duration;

    use futures_util::poll;
    use hrdr_llm::media::{Attachment, MediaType};

    use super::*;

    fn peer_identity() -> PeerIdentity {
        PeerIdentity {
            session_id: "session-one".into(),
            session_name: "session one".into(),
            cwd: "/tmp".into(),
            agent: "main".into(),
        }
    }

    fn peer_envelope(text: impl Into<String>) -> Envelope {
        Envelope {
            from: Origin::Peer(peer_identity()),
            body: Steer::plain(text),
        }
    }

    fn user_envelope(text: impl Into<String>) -> Envelope {
        Envelope {
            from: Origin::User,
            body: Steer::plain(text),
        }
    }

    /// An envelope whose two peer-ness carriers disagree: the origin says user,
    /// the body still says peer.
    fn misfiled_peer_envelope(text: impl Into<String>) -> Envelope {
        Envelope {
            from: Origin::User,
            body: Steer {
                peer: Some(peer_identity()),
                ..Steer::plain(text)
            },
        }
    }

    /// The reverse disagreement: the body says nothing, the origin says peer.
    fn origin_only_peer_envelope(text: impl Into<String>) -> Envelope {
        Envelope {
            from: Origin::Peer(peer_identity()),
            body: Steer::plain(text),
        }
    }

    /// An envelope whose body costs exactly `bytes` against the byte budget.
    fn sized_envelope(from: Origin, bytes: usize) -> Envelope {
        let sent = bytes.div_ceil(2);
        Envelope {
            from,
            body: Steer::new("s".repeat(sent), "d".repeat(bytes - sent)),
        }
    }

    /// A PNG whose bytes are decided by `tag`, so two attachments are genuinely
    /// different content (and different digests).
    fn png(tag: u8, name: &str) -> Attachment {
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        bytes.extend(std::iter::repeat_n(tag, 64));
        Attachment::new(bytes, MediaType::Png, name).expect("a valid png")
    }

    fn drain(mailbox: &Mailbox) -> Vec<Envelope> {
        std::iter::from_fn(|| mailbox.try_recv()).collect()
    }

    #[test]
    fn each_origin_maps_to_the_provenance_history_records() {
        assert_eq!(Origin::User.message_origin(), MessageOrigin::User);
        assert_eq!(
            Origin::Peer(peer_identity()).message_origin(),
            MessageOrigin::Peer
        );
        assert_eq!(Origin::Tool(3).message_origin(), MessageOrigin::Tool);
        assert_eq!(Origin::System.message_origin(), MessageOrigin::Nudge);

        assert!(Origin::Peer(peer_identity()).is_peer());
        assert!(!Origin::User.is_peer());
        assert!(!Origin::Tool(3).is_peer());
        assert!(!Origin::System.is_peer());
    }

    #[test]
    fn a_mailbox_refuses_a_message_past_its_message_bound() {
        let mailbox = Mailbox::new();
        for i in 0..MAX_INBOX_MESSAGES {
            assert_eq!(
                mailbox.send(peer_envelope(format!("message {i}"))),
                SendStatus::Accepted,
                "message {i} fits under MAX_INBOX_MESSAGES"
            );
        }
        assert_eq!(
            mailbox.send(peer_envelope("one too many")),
            SendStatus::QueueFull
        );
        assert_eq!(mailbox.len(), MAX_INBOX_MESSAGES);
    }

    #[test]
    fn a_send_that_merges_is_not_refused_by_the_message_bound() {
        // Alternate peer and human so nothing merges while filling, which leaves
        // the last (odd-indexed) entry human on an even bound.
        assert_eq!(
            MAX_INBOX_MESSAGES % 2,
            0,
            "the fill below leaves a human message at the back only on an even bound"
        );
        let mailbox = Mailbox::new();
        for i in 0..MAX_INBOX_MESSAGES {
            let envelope = if i % 2 == 0 {
                peer_envelope(format!("peer {i}"))
            } else {
                user_envelope(format!("human {i}"))
            };
            assert_eq!(mailbox.send(envelope), SendStatus::Accepted);
        }
        assert_eq!(mailbox.len(), MAX_INBOX_MESSAGES);

        // A merge adds no queued message, so a full queue must still take it.
        assert_eq!(
            mailbox.send(user_envelope("merged at the bound")),
            SendStatus::Accepted
        );
        assert_eq!(
            mailbox.len(),
            MAX_INBOX_MESSAGES,
            "a merge must not add a queued message"
        );
        let envelopes = drain(&mailbox);
        assert_eq!(envelopes.len(), MAX_INBOX_MESSAGES);
        assert_eq!(
            envelopes.last().expect("a back entry").body.sent,
            format!("human {}\nmerged at the bound", MAX_INBOX_MESSAGES - 1),
            "the merge lands in the back entry"
        );
    }

    #[test]
    fn a_mailbox_refuses_a_message_past_its_byte_bound() {
        // A single envelope of exactly MAX_INBOX_BYTES fits; one byte more does
        // not. `sent` and `display` are counted together.
        let half = MAX_INBOX_BYTES / 2;
        let at_bound = Envelope {
            from: Origin::User,
            body: Steer::new("s".repeat(half), "d".repeat(MAX_INBOX_BYTES - half)),
        };
        let mailbox = Mailbox::new();
        assert_eq!(mailbox.send(at_bound), SendStatus::Accepted);
        assert_eq!(mailbox.len(), 1);

        let oversize = Envelope {
            from: Origin::User,
            body: Steer::new("s".repeat(half + 1), "d".repeat(half + 1)),
        };
        let empty = Mailbox::new();
        assert_eq!(empty.send(oversize), SendStatus::QueueFull);
        assert!(
            empty.is_empty(),
            "a refused message must queue nothing at all"
        );
    }

    #[test]
    fn messages_arrive_in_the_order_they_were_sent() {
        let mailbox = Mailbox::new();
        for text in ["first", "second", "third"] {
            assert_eq!(mailbox.send(peer_envelope(text)), SendStatus::Accepted);
        }
        let bodies: Vec<String> = drain(&mailbox)
            .into_iter()
            .map(|envelope| envelope.body.sent)
            .collect();
        assert_eq!(bodies, vec!["first", "second", "third"]);
    }

    #[test]
    fn adjacent_human_messages_merge_and_a_peer_message_does_not() {
        let mailbox = Mailbox::new();
        let first = Envelope {
            from: Origin::User,
            body: Steer::plain("first").with_attachments(vec![png(1, "one.png")]),
        };
        let second = Envelope {
            from: Origin::User,
            body: Steer::plain("second").with_attachments(vec![png(2, "two.png")]),
        };
        assert_eq!(mailbox.send(first), SendStatus::Accepted);
        assert_eq!(mailbox.send(second), SendStatus::Accepted);
        assert_eq!(
            mailbox.len(),
            1,
            "two adjacent human messages are one queued turn"
        );

        let merged = mailbox.try_recv().expect("one merged envelope");
        assert_eq!(merged.body.display, "first\nsecond");
        assert_eq!(merged.body.sent, "first\nsecond");
        let names: Vec<&str> = merged
            .body
            .attachments
            .iter()
            .map(Attachment::filename)
            .collect();
        assert_eq!(names, vec!["one.png", "two.png"]);
        assert_ne!(
            merged.body.attachments[0].bytes(),
            merged.body.attachments[1].bytes(),
            "the fixture's two attachments are genuinely different payloads"
        );

        // A peer message never merges into the queue, and nothing merges into
        // it either.
        assert_eq!(mailbox.send(user_envelope("third")), SendStatus::Accepted);
        assert_eq!(
            mailbox.send(peer_envelope("from a peer")),
            SendStatus::Accepted
        );
        assert_eq!(mailbox.send(user_envelope("fourth")), SendStatus::Accepted);
        assert_eq!(mailbox.len(), 3);
        let bodies: Vec<String> = drain(&mailbox)
            .into_iter()
            .map(|envelope| envelope.body.sent)
            .collect();
        assert_eq!(bodies, vec!["third", "from a peer", "fourth"]);

        // The rule is "not a peer", not "is the user": a tool report merges the
        // same way.
        assert_eq!(mailbox.send(user_envelope("fifth")), SendStatus::Accepted);
        let report = Envelope {
            from: Origin::Tool(7),
            body: Steer::plain("a tool report"),
        };
        assert_eq!(mailbox.send(report), SendStatus::Accepted);
        assert_eq!(mailbox.len(), 1);
        assert_eq!(
            mailbox.try_recv().expect("one merged envelope").body.sent,
            "fifth\na tool report"
        );
    }

    #[test]
    fn a_misfiled_peer_envelope_is_queued_with_its_origin_corrected() {
        let mailbox = Mailbox::new();
        assert_eq!(
            mailbox.send(misfiled_peer_envelope("peer one")),
            SendStatus::Accepted
        );
        let delivered = mailbox.try_recv().expect("one envelope");
        assert_eq!(
            delivered.from,
            Origin::Peer(peer_identity()),
            "the body's peer identity becomes the envelope's origin"
        );

        assert_eq!(mailbox.send(user_envelope("human")), SendStatus::Accepted);
        let human = mailbox.try_recv().expect("one envelope");
        assert_eq!(
            human.from,
            Origin::User,
            "a human envelope keeps its origin"
        );
    }

    #[test]
    fn a_peer_origin_fills_in_the_bodys_peer_identity() {
        // The shape a wire `PeerMessage` becomes: the origin knows the sender,
        // the body has no `Steer::peer` yet.
        let mailbox = Mailbox::new();
        assert_eq!(
            mailbox.send(origin_only_peer_envelope("peer one")),
            SendStatus::Accepted
        );
        let delivered = mailbox.try_recv().expect("one envelope");
        assert_eq!(delivered.from, Origin::Peer(peer_identity()));
        assert_eq!(
            delivered.body.peer,
            Some(peer_identity()),
            "a consumer reading either field must see the same peer"
        );
    }

    #[test]
    fn a_peer_message_is_never_merged_whichever_field_carries_it() {
        let mailbox = Mailbox::new();
        assert_eq!(
            mailbox.send(user_envelope("human one")),
            SendStatus::Accepted
        );
        assert_eq!(
            mailbox.send(misfiled_peer_envelope("peer one")),
            SendStatus::Accepted
        );
        assert_eq!(
            mailbox.len(),
            2,
            "a peer body must not merge into a human message"
        );

        assert_eq!(
            mailbox.send(user_envelope("human two")),
            SendStatus::Accepted
        );
        assert_eq!(
            mailbox.len(),
            3,
            "a human message must not merge into a peer body"
        );

        assert_eq!(
            mailbox.send(origin_only_peer_envelope("peer two")),
            SendStatus::Accepted
        );
        assert_eq!(
            mailbox.len(),
            4,
            "a peer origin must not merge into a human message"
        );

        assert_eq!(
            mailbox.send(user_envelope("human three")),
            SendStatus::Accepted
        );
        assert_eq!(
            mailbox.len(),
            5,
            "a human message must not merge into a peer origin"
        );

        let bodies: Vec<String> = drain(&mailbox)
            .into_iter()
            .map(|envelope| envelope.body.sent)
            .collect();
        assert_eq!(
            bodies,
            vec![
                "human one",
                "peer one",
                "human two",
                "peer two",
                "human three"
            ]
        );
    }

    #[tokio::test]
    async fn a_mailbox_counts_the_bytes_it_holds_and_releases_them_on_receive() {
        // Two peer envelopes fill the budget exactly. Peers cannot merge, so the
        // running total is the only thing that refuses the next byte.
        let half = MAX_INBOX_BYTES / 2;
        let mailbox = Mailbox::new();
        assert_eq!(
            mailbox.send(sized_envelope(Origin::Peer(peer_identity()), half)),
            SendStatus::Accepted
        );
        assert_eq!(
            mailbox.send(sized_envelope(Origin::Peer(peer_identity()), half)),
            SendStatus::Accepted
        );
        assert_eq!(
            mailbox.send(sized_envelope(Origin::Peer(peer_identity()), 1)),
            SendStatus::QueueFull,
            "the second envelope must count against the first"
        );

        mailbox.try_recv().expect("the first envelope");
        assert_eq!(
            mailbox.send(sized_envelope(Origin::Peer(peer_identity()), 1)),
            SendStatus::Accepted,
            "try_recv must release the received envelope's bytes"
        );

        // The awaiting receive path keeps the same account.
        let mailbox = Mailbox::new();
        assert_eq!(
            mailbox.send(sized_envelope(Origin::Peer(peer_identity()), half)),
            SendStatus::Accepted
        );
        assert_eq!(
            mailbox.send(sized_envelope(Origin::Peer(peer_identity()), half)),
            SendStatus::Accepted
        );
        assert_eq!(
            mailbox.send(sized_envelope(Origin::Peer(peer_identity()), 1)),
            SendStatus::QueueFull
        );
        mailbox.recv().await.expect("the first envelope");
        assert_eq!(
            mailbox.send(sized_envelope(Origin::Peer(peer_identity()), 1)),
            SendStatus::Accepted,
            "recv must release the received envelope's bytes"
        );
    }

    #[test]
    fn a_merge_counts_its_separators_against_the_byte_bound() {
        // Two messages that fill the budget exactly once the merge's two
        // newlines are counted.
        let half = MAX_INBOX_BYTES / 2;
        let mailbox = Mailbox::new();
        assert_eq!(
            mailbox.send(sized_envelope(Origin::User, half)),
            SendStatus::Accepted
        );
        assert_eq!(
            mailbox.send(sized_envelope(Origin::User, half - 2)),
            SendStatus::Accepted,
            "the merged pair plus its separators fills the budget exactly"
        );
        assert_eq!(
            mailbox.send(sized_envelope(Origin::Peer(peer_identity()), 1)),
            SendStatus::QueueFull,
            "the separators are part of what the queue holds"
        );

        // A merge that would need one byte past the budget is refused rather
        // than overshooting it by its separators.
        let mailbox = Mailbox::new();
        assert_eq!(
            mailbox.send(sized_envelope(Origin::User, half)),
            SendStatus::Accepted
        );
        assert_eq!(
            mailbox.send(sized_envelope(Origin::User, half)),
            SendStatus::QueueFull,
            "the separators put this merge past the bound"
        );
        assert_eq!(mailbox.len(), 1, "a refused merge queues nothing");
        let queued = mailbox.try_recv().expect("the first message");
        assert_eq!(
            queued.body.sent.len() + queued.body.display.len(),
            half,
            "the refused merge must not have been appended"
        );
    }

    #[tokio::test]
    async fn a_send_wakes_an_idle_receiver() {
        let mailbox = Mailbox::new();
        let mut receiver = Box::pin(mailbox.recv());
        // A `Pending` poll is what proves a waiter is registered: the wake has
        // somewhere to land only once `recv` has actually parked.
        assert!(
            matches!(poll!(receiver.as_mut()), Poll::Pending),
            "an idle recv must park rather than return"
        );
        assert_eq!(mailbox.send(user_envelope("wake")), SendStatus::Accepted);

        let received = tokio::time::timeout(Duration::from_secs(5), receiver)
            .await
            .expect("a send must wake an idle recv");
        assert_eq!(received.expect("one envelope").body.sent, "wake");
    }

    #[tokio::test]
    async fn a_close_wakes_an_idle_receiver() {
        let mailbox = Mailbox::new();
        let mut receiver = Box::pin(mailbox.recv());
        assert!(
            matches!(poll!(receiver.as_mut()), Poll::Pending),
            "an idle recv must park rather than return"
        );
        mailbox.close();

        let received = tokio::time::timeout(Duration::from_secs(5), receiver)
            .await
            .expect("a close must wake an idle recv");
        assert!(
            received.is_none(),
            "a closed empty mailbox ends recv with None"
        );
    }

    #[tokio::test]
    async fn a_closed_mailbox_refuses_a_send_then_ends_recv() {
        let mailbox = Mailbox::new();
        assert_eq!(
            mailbox.send(user_envelope("before close")),
            SendStatus::Accepted
        );
        mailbox.close();
        assert_eq!(
            mailbox.send(user_envelope("after close")),
            SendStatus::Unavailable
        );

        let queued = mailbox
            .recv()
            .await
            .expect("a close drains what was queued");
        assert_eq!(queued.body.sent, "before close");
        assert!(
            tokio::time::timeout(Duration::from_secs(5), mailbox.recv())
                .await
                .expect("a drained closed mailbox returns instead of waiting")
                .is_none(),
            "recv ends with None once closed and drained"
        );
    }

    #[tokio::test]
    async fn the_in_process_transport_delivers_to_the_addressed_mailbox() {
        let transport = InProcess::new();
        let main = Mailbox::new();
        let child = Mailbox::new();
        let main_address = Address::main("session-one");
        let child_address = Address {
            session: "session-one".into(),
            agent: AgentId::Task(7),
        };
        transport.register(main_address.clone(), main.clone());
        transport.register(child_address.clone(), child.clone());

        let status = transport
            .deliver(&child_address, peer_envelope("for the child"))
            .await
            .expect("in-process delivery cannot fail");
        assert_eq!(status, SendStatus::Accepted);
        assert_eq!(
            child
                .try_recv()
                .expect("the addressed mailbox got it")
                .body
                .sent,
            "for the child"
        );
        assert!(main.is_empty(), "only the addressed mailbox receives it");
    }

    #[tokio::test]
    async fn the_in_process_transport_reports_an_unknown_address_as_unavailable() {
        let transport = InProcess::new();
        let address = Address::main("session-one");
        let status = transport
            .deliver(&address, user_envelope("anyone there?"))
            .await
            .expect("in-process delivery cannot fail");
        assert_eq!(status, SendStatus::Unavailable);

        let mailbox = Mailbox::new();
        transport.register(address.clone(), mailbox.clone());
        transport.unregister(&address);
        let status = transport
            .deliver(&address, user_envelope("still there?"))
            .await
            .expect("in-process delivery cannot fail");
        assert_eq!(status, SendStatus::Unavailable);
        assert!(mailbox.is_empty(), "an unregistered mailbox gets nothing");
    }
}
