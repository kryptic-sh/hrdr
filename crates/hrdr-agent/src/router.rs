//! The session's message router: the one place a message is checked, routed
//! and woken for, in session or across sessions.
//!
//! A sender names a [`Destination`] and hands the router one [`Message`]
//! (provenance and a [`Steer`]). An in-session destination is delivered before
//! [`MessageRouter::send`] returns and answers [`Receipt::Delivered`] with the
//! mailbox's own status; a cross-session destination answers
//! [`Receipt::Pending`] with a [`DeliveryTicket`] whose awaited outcome is its
//! route's.
//!
//! In-session, the routing table is the [`AgentRegistry`]'s entry list: an
//! agent is addressable exactly while it has an entry, so no second map of
//! mailboxes has to be kept in step with every place an entry is added or
//! dropped. The [`Router`] behind it applies the delivery policy once — the
//! peer message body rules, the recipient's registration, the view-only and
//! retired refusals, sibling `peer_access`, the `PeerRelayed` entry and the
//! idle wake — so no send path keeps its own copy. Queueing itself (bounds,
//! order, the merge rule) stays the mailbox's.
//!
//! Cross-session, the [`SessionRouter`] picks the transport from the kind of
//! destination and nowhere else: local IPC for a session on this machine, the
//! network transport for a paired remote peer.
//!
//! Inbound uses the same front: a transport's receive path (local IPC and the
//! network listener) hands the verified peer message and the wire recipient to
//! `send` for [`Destination::Agent`](Destination::Agent) over the mailbox it
//! delivers onto ([`MessageRouter::inbox`]). That front holds a mailbox and no
//! registry, so nothing else is addressable through it.
//!
//! "This session" is a kind of destination, never a session id compared as a
//! string, so no peer can claim it by choosing an id.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{
    Result,
    anyhow,
    bail,
};

use crate::messaging::{
    DEFAULT_CONTENT_TYPE,
    MAX_MESSAGE_BYTES,
    Messaging,
    OutboxDeliveryOutcome,
    OutgoingAttachment,
    PeerConfig,
    SendStatus,
};
use crate::registry::{
    flush_transcript_events,
    notify,
    record_event_on_entry,
};
use crate::session_tools::{
    MessagingView,
    resolve_target,
    running,
};
use crate::{
    AgentEntry,
    AgentId,
    AgentRegistry,
    CrossSessionPeerContext,
    Envelope,
    Mailbox,
    Origin,
    PeerAttachment,
    PeerIdentity,
    PeerKind,
    PeerMessage,
    RemotePeerContext,
    Steer,
};

/// The `session_id` stamped on a same-session sender's [`PeerIdentity`]. A
/// display label only: nothing routes by it.
const SAME_SESSION: &str = "same-session";

/// What a send path answers for a peer message with an empty body.
pub(crate) const EMPTY_MESSAGE: &str = "message must not be empty";

/// What a send path answers for a body over the peer message limit.
pub(crate) fn over_limit_message() -> String {
    format!("the message is over the {MAX_MESSAGE_BYTES}-byte limit")
}

/// How long a send waits to resolve a paired remote peer's host.
const REMOTE_RESOLVE_DEADLINE: Duration = Duration::from_secs(2);

/// Why the router refused a delivery before any mailbox saw it. The send path
/// that asked turns it into its own answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    /// A peer message with an empty or whitespace-only body.
    EmptyBody,
    /// A peer message over [`MAX_MESSAGE_BYTES`].
    OverLimit,
    /// The sending key names no registered agent.
    SenderUnregistered,
    /// The sender is not a live delegated sub-agent: it is the session's own
    /// agent, a view-only restored run, or an entry with no task id.
    SenderNotSubagent,
    /// A sibling message from a sub-agent that does not hold `peer_access`.
    NoPeerAccess,
    /// A sibling message addressed to its own sender.
    SelfMessage,
    /// No agent in this session answers to the recipient's id (or key). The
    /// inbound front a transport delivers through (`MessageRouter::inbox`) holds
    /// a mailbox and no registry, so it answers this to anything but a peer
    /// message to [`AgentId::Main`].
    Unregistered,
    /// A prompt larger than the recipient's whole queue budget
    /// ([`crate::seam::MAX_INBOX_BYTES`]), which no drain could make room for.
    TooLarge,
    /// The recipient is a view-only restored run, which has no agent to read
    /// the message.
    ViewOnly,
    /// The recipient is a finished run with no turn left waiting for a
    /// message.
    Retired,
    /// Attachments of the other kind of route: in-session attachments ride on
    /// the [`Steer`], cross-session ones as prepared [`OutgoingAttachment`]
    /// frames on the [`Message`]. A route refuses the kind it does not carry
    /// rather than dropping it.
    MismatchedAttachments,
}

/// Where a message is going.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Destination {
    /// An agent of this session.
    Agent(AgentId),
    /// Another session's main agent on this machine, over local IPC: discovery
    /// must find exactly one live session other than this one with both this
    /// id and this working directory.
    Session { session_id: String, cwd: String },
    /// Another session's main agent on the paired remote machine `peer`, over
    /// the network transport. `session_id` names the remote session: a
    /// destination without one has no route (`session_rename`'s control
    /// requests, which resolve their target by `session_id` or `cwd` alone, do
    /// not go through the router yet).
    Peer {
        peer: String,
        session_id: Option<String>,
    },
}

/// One message for any route: where it came from and what it carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    /// The message's provenance: the user (directly or through a main agent
    /// acting for them), a main agent instructing one of its own sub-agents, a
    /// verified peer sender, a background task's report or a harness note.
    pub from: Origin,
    /// The text the recipient reads — its sent and displayed forms — and the
    /// in-session attachments that ride beside it.
    pub steer: Steer,
    /// Attachments prepared for a cross-session route's signed chunked frames.
    /// An in-session destination carries its attachments on the [`Steer`]
    /// instead, and each route refuses the other kind
    /// ([`Refused::MismatchedAttachments`]).
    pub frames: Vec<OutgoingAttachment>,
    /// The wire content type of a received peer message, as the transport
    /// named it. A message this session builds carries none, and the in-session
    /// peer route stamps [`crate::messaging::DEFAULT_CONTENT_TYPE`].
    pub content_type: Option<String>,
    /// The attachment paths assembled for a received peer message. An
    /// in-session sender carries its attachments on the [`Steer`] instead, and
    /// a cross-session send uses [`Self::frames`].
    pub peer_attachments: Vec<PeerAttachment>,
}

impl Message {
    /// A message from `from` carrying `steer`, with no cross-session
    /// attachment frames.
    pub fn new(from: Origin, steer: Steer) -> Self {
        Self {
            from,
            steer,
            frames: Vec::new(),
            content_type: None,
            peer_attachments: Vec::new(),
        }
    }

    /// A verified peer message as a transport received it: `MainToMain`, with
    /// the content type and the assembled attachment paths the wire named, and
    /// its body as both the sent and the displayed text.
    pub fn received(peer: PeerMessage) -> Self {
        Self {
            from: Origin::Peer(peer.sender, PeerKind::MainToMain),
            steer: Steer::plain(peer.body),
            frames: Vec::new(),
            content_type: Some(peer.content_type),
            peer_attachments: peer.attachments,
        }
    }

    /// The same message, carrying `frames` prepared for a cross-session route.
    pub fn with_frames(mut self, frames: Vec<OutgoingAttachment>) -> Self {
        self.frames = frames;
        self
    }
}

/// What a synchronous [`MessageRouter::send`] answers.
#[derive(Debug)]
#[must_use = "dropping a pending Receipt sends nothing; await Receipt::pending"]
pub enum Receipt<'a> {
    /// An in-session destination's message reached the agent's mailbox before
    /// `send` returned: the mailbox's own answer (`Accepted`, `QueueFull`, or
    /// `Unavailable` once it is closed).
    Delivered(SendStatus),
    /// A cross-session destination's message passed the router's checks and
    /// has not been sent yet: await its [`DeliveryTicket`].
    Pending(DeliveryTicket<'a>),
}

impl<'a> Receipt<'a> {
    /// The mailbox's own answer for an in-session destination.
    ///
    /// A pending cross-session receipt has not been sent: dropping its ticket
    /// sends nothing, which this answers as [`SendStatus::Unavailable`].
    pub fn delivered(self) -> SendStatus {
        match self {
            Self::Delivered(status) => status,
            Self::Pending(_) => SendStatus::Unavailable,
        }
    }

    /// Await a cross-session send's outcome: the ticket's route's answer.
    ///
    /// An in-session destination delivered before `send` returned and has no
    /// ticket to await, so that is a refused call rather than a delivery.
    pub async fn pending(self) -> Result<SessionDelivery> {
        match self {
            Self::Pending(ticket) => ticket.deliver().await,
            Self::Delivered(_) => bail!(
                "an in-session destination is delivered before `send` returns and has no ticket"
            ),
        }
    }
}

/// A cross-session message the router accepted, to await for its route's
/// outcome.
#[must_use = "dropping a pending DeliveryTicket sends nothing; await DeliveryTicket::deliver"]
pub struct DeliveryTicket<'a> {
    router: SessionRouter<'a>,
    to: Destination,
    body: String,
    frames: Vec<OutgoingAttachment>,
}

impl std::fmt::Debug for DeliveryTicket<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeliveryTicket")
            .field("to", &self.to)
            .field("frames", &self.frames.len())
            .finish_non_exhaustive()
    }
}

impl DeliveryTicket<'_> {
    /// Attempt the delivery and report what the route answered.
    ///
    /// A local session is resolved by discovery; a remote one must be a
    /// configured, paired peer: text goes through the durable outbox (queued
    /// for retry when the peer is offline), attachments go online-only.
    pub async fn deliver(self) -> Result<SessionDelivery> {
        let to = match self.to {
            Destination::Session { session_id, cwd } => SessionAddress::Local { session_id, cwd },
            Destination::Peer {
                peer,
                session_id: Some(session_id),
            } => SessionAddress::Peer { peer, session_id },
            Destination::Peer {
                peer,
                session_id: None,
            } => bail!(
                "remote peer {peer:?} is named without a `session_id`: a session on another \
                 machine is reached by its session_id"
            ),
            Destination::Agent(_) => bail!(
                "an in-session destination is delivered before `send` returns and has no ticket"
            ),
        };
        self.router.send(&to, self.body, &self.frames).await
    }
}

/// The one router for this session's messages: agents of this session through
/// the registry's entry list, another session's main agent over local IPC or
/// the network transport, chosen by the [`Destination`] and nowhere else.
pub struct MessageRouter<'a> {
    /// This session's agents, for an in-session destination.
    live: Option<&'a AgentRegistry>,
    /// The one mailbox a transport's inbound delivers peer messages onto — the
    /// queue this session's own agent reads (`MessageRouter::inbox`). A
    /// transport runtime holds no registry, so nothing else is addressable
    /// through this front.
    inbox: Option<&'a Arc<Mailbox>>,
    /// The local IPC runtime a local session is sent through.
    local: Option<LocalIpc<'a>>,
    /// The paired remote peers and the transport and outbox that reach them.
    remote: Option<&'a RemotePeerContext>,
}

impl AgentRegistry {
    /// The router over this session's agents.
    pub(crate) fn router(&self) -> MessageRouter<'_> {
        MessageRouter {
            live: Some(self),
            inbox: None,
            local: None,
            remote: None,
        }
    }
}

impl<'a> MessageRouter<'a> {
    /// A router over a running local IPC runtime and, when remote peers are
    /// configured, the network transport.
    pub(crate) fn new(local: &'a Arc<Messaging>, remote: Option<&'a RemotePeerContext>) -> Self {
        Self {
            live: None,
            inbox: None,
            local: Some(LocalIpc::Running(local)),
            remote,
        }
    }

    /// The router a transport's inbound delivers through: a verified peer
    /// message to the session's own agent lands on `mailbox`, the queue that
    /// agent reads.
    ///
    /// The runtime that admits a peer message holds no registry, so only
    /// [`Destination::Agent(AgentId::Main)`](Destination::Agent) with a
    /// verified peer origin has a route here; a prompt or a sub-agent
    /// destination is [`Refused::Unregistered`].
    pub(crate) fn inbox(mailbox: &'a Arc<Mailbox>) -> Self {
        Self {
            live: None,
            inbox: Some(mailbox),
            local: None,
            remote: None,
        }
    }

    /// Send `msg` to `to`, applying the route's policy once.
    ///
    /// An in-session destination ([`Destination::Agent`]) is delivered before
    /// this returns, answering [`Receipt::Delivered`] with the mailbox's own
    /// status: an `Origin::Peer` message takes the peer rule, and every other
    /// origin the owner-prompt rule, each addressed by [`AgentId`]. A
    /// cross-session destination is checked — no in-session attachments on the
    /// [`Steer`] ([`Refused::MismatchedAttachments`]), and a non-empty body within
    /// [`MAX_MESSAGE_BYTES`] — and answered as [`Receipt::Pending`], whose
    /// awaited [`DeliveryTicket`] is the route's outcome. Those routes send
    /// `steer.sent` only: `steer.display` is the reader's text and `from` adds
    /// nothing, since the receiver stamps provenance from the authenticated
    /// sender.
    ///
    /// A router a transport's inbound delivers through (`MessageRouter::inbox`)
    /// has no registry behind it: it delivers a received peer message to
    /// [`AgentId::Main`] over that transport's mailbox and refuses anything else
    /// ([`Refused::Unregistered`]).
    pub fn send(&self, to: Destination, msg: Message) -> Result<Receipt<'a>, Refused> {
        match to {
            Destination::Agent(id) => self.send_to_agent(id, msg).map(Receipt::Delivered),
            to @ (Destination::Session { .. } | Destination::Peer { .. }) => {
                self.send_cross_session(to, msg)
            }
        }
    }

    /// The verified identity a message from sub-agent `from_key` carries,
    /// stamped from its registry entry and never from anything the sender
    /// supplied.
    pub fn sender(&self, from_key: u64) -> Result<PeerIdentity, Refused> {
        let live = self.live.ok_or(Refused::SenderUnregistered)?;
        Router { live }.sender(from_key)
    }

    /// The [`AgentId`] naming the agent registered under registry key `key`:
    /// the session's own agent as [`AgentId::Main`], a delegated run as
    /// [`AgentId::Task`] of its task id. `None` for a key with no entry, and
    /// for a row no agent id names (a view-only restored run).
    pub(crate) fn agent_id_for_key(&self, key: u64) -> Option<AgentId> {
        let live = self.live?;
        live.with(|entries| {
            let entry = entries.iter().find(|e| e.key == key)?;
            if entry.owns_session() {
                Some(AgentId::Main)
            } else {
                entry.bg_id.map(AgentId::Task)
            }
        })
    }

    /// Check a cross-session destination's body and parcel it into a ticket.
    fn send_cross_session(&self, to: Destination, msg: Message) -> Result<Receipt<'a>, Refused> {
        if !msg.steer.attachments.is_empty() {
            return Err(Refused::MismatchedAttachments);
        }
        check_body(&msg.steer.sent)?;
        Ok(Receipt::Pending(DeliveryTicket {
            router: SessionRouter {
                local: self.local,
                remote: self.remote,
            },
            to,
            body: msg.steer.sent,
            frames: msg.frames,
        }))
    }

    /// Deliver `msg` to this session's agent `to` through [`Router`], choosing
    /// the peer rule or the owner-prompt rule by the message's origin.
    fn send_to_agent(&self, to: AgentId, msg: Message) -> Result<SendStatus, Refused> {
        if let Some(mailbox) = self.inbox {
            return deliver_to_inbox(mailbox, to, msg);
        }
        // A router that fronts no agents of this session has none answering
        // that id.
        let live = self.live.ok_or(Refused::Unregistered)?;
        if !msg.frames.is_empty() {
            return Err(Refused::MismatchedAttachments);
        }
        let router = Router { live };
        match msg.from {
            // A verified peer message keeps its peer framing: its own wire
            // content type and attachments, or none for a same-session one,
            // which is always a plain text body — the control content types
            // belong to the cross-session routes.
            Origin::Peer(..) => router.deliver(to, peer_envelope(msg)),
            _ => router.deliver_prompt_to(to, prompt_envelope(msg)),
        }
    }
}

/// The peer envelope an in-session destination delivers: the message's own
/// provenance, body and — for a message a transport received — the content
/// type and attachment paths the wire named, or the default content type and
/// none for one this session built.
fn peer_envelope(msg: Message) -> Envelope {
    Envelope {
        from: msg.from,
        body: msg.steer,
        content_type: Some(
            msg.content_type
                .unwrap_or_else(|| DEFAULT_CONTENT_TYPE.to_string()),
        ),
        peer_attachments: msg.peer_attachments,
    }
}

/// The prompt envelope an in-session destination delivers: its provenance and
/// body only, a prompt carrying no content type and no peer attachments.
fn prompt_envelope(msg: Message) -> Envelope {
    Envelope {
        from: msg.from,
        body: msg.steer,
        content_type: None,
        peer_attachments: Vec::new(),
    }
}

/// Deliver a received peer message onto the mailbox a transport's inbound owns.
///
/// A transport reaches the session's own agent and no other — a sub-agent is
/// reached only through its own session's in-process seam — and only with a
/// verified peer message, which [`peer_envelope`] turns back into the envelope
/// the wire described. No body rule applies, and none may: a control message
/// carries no body, and the sender's router applied the rule to what it sent.
fn deliver_to_inbox(mailbox: &Mailbox, to: AgentId, msg: Message) -> Result<SendStatus, Refused> {
    if to != AgentId::Main || !matches!(msg.from, Origin::Peer(..)) {
        return Err(Refused::Unregistered);
    }
    if !msg.frames.is_empty() {
        return Err(Refused::MismatchedAttachments);
    }
    Ok(mailbox.send(peer_envelope(msg)))
}

/// Queue a verified peer message that a transport received for `recipient`,
/// through the router's inbound front over `mailbox` — the queue the session's
/// own agent reads.
///
/// The front owns the recipient's refusal: a transport reaches the session's
/// own agent and no other, and anything else is answered
/// [`SendStatus::Unauthorized`], which is what a receive path sends a peer for
/// a target it may not deliver to.
pub(crate) fn deliver_received(
    mailbox: &Arc<Mailbox>,
    recipient: AgentId,
    message: PeerMessage,
) -> SendStatus {
    MessageRouter::inbox(mailbox)
        .send(Destination::Agent(recipient), Message::received(message))
        .map_or(SendStatus::Unauthorized, Receipt::delivered)
}

/// Delivers messages between the agents of one session: the in-session policy
/// behind [`MessageRouter`]. Borrowed from the registry it routes over.
struct Router<'a> {
    live: &'a AgentRegistry,
}

impl Router<'_> {
    /// The verified identity a message from sub-agent `from_key` carries,
    /// stamped from its registry entry and never from anything the sender
    /// supplied.
    fn sender(&self, from_key: u64) -> Result<PeerIdentity, Refused> {
        self.live.with(|entries| {
            let from = entries
                .iter()
                .find(|e| e.key == from_key)
                .ok_or(Refused::SenderUnregistered)?;
            if from.owns_session() || from.is_view_only() {
                return Err(Refused::SenderNotSubagent);
            }
            let bg_id = from.bg_id.ok_or(Refused::SenderNotSubagent)?;
            Ok(PeerIdentity {
                session_id: SAME_SESSION.to_string(),
                session_name: from.label.clone(),
                cwd: String::new(),
                agent: AgentId::Task(bg_id).to_string(),
                machine: None,
                fingerprint: None,
                harness: Some(hrdr_tools::local_ipc::Harness::Hrdr),
            })
        })
    }

    /// Deliver `envelope` to this session's agent `to`.
    ///
    /// A peer message must have a non-empty body within [`MAX_MESSAGE_BYTES`].
    /// A sibling message needs its sender to hold `peer_access` and not to be
    /// the recipient, checked first so an ungranted sender is told what to ask
    /// for. `to` must name a registered agent that is not a view-only restored
    /// run, and a sub-agent must still be running or retained with its turn
    /// waiting (`steerable`). A same-session peer message is recorded as a
    /// `PeerRelayed` entry on the session's own agent before the recipient can
    /// see it. Once the mailbox accepts it, an idle recipient is woken: a
    /// retained sub-agent through its waiting turn, the session's own agent
    /// through [`AgentRegistry::main_wake`].
    ///
    /// `Ok` carries the mailbox's own answer (`Accepted` or `QueueFull`, or
    /// `Unavailable` once it is closed).
    fn deliver(&self, to: AgentId, envelope: Envelope) -> Result<SendStatus, Refused> {
        let relayed = match &envelope.from {
            Origin::Peer(sender, kind) => {
                check_body(&envelope.body.sent)?;
                matches!(kind, PeerKind::SubagentToMain | PeerKind::SiblingToSibling).then(|| {
                    crate::AgentEvent::PeerRelayed {
                        from: sender.agent.clone(),
                        to: to.to_string(),
                        text: envelope.body.sent.clone(),
                    }
                })
            }
            _ => None,
        };
        let mut transcript = None;
        let mut relayed_recorded = None;
        let mut relayed_released = Vec::new();
        let mut relayed_released_after = Vec::new();
        let mut relayed_written = false;
        let mut event_tap = None;
        let status = self.live.with(|entries| {
            if let Origin::Peer(sender, PeerKind::SiblingToSibling) = &envelope.from {
                check_sibling_sender(entries, sender, to)?;
            }
            let target = resolve(entries, to)?;
            let linger = if entries[target].owns_session() {
                None
            } else {
                steerable(&entries[target])?
            };
            let main = entries.iter().position(AgentEntry::owns_session);
            let main_key = main.map(|i| entries[i].key);
            let tap = self.live.event_tap();
            let mailbox = Arc::clone(&entries[target].mailbox);
            // The entry is recorded after the mailbox admits the envelope but
            // before a receiver can take it, so the recipient's `PeerDelivered`
            // can never land ahead of the `PeerRelayed` it answers.
            let status = mailbox.send_with_before(envelope, || {
                if let (Some(event), Some(main), Some(main_key)) = (&relayed, main, main_key) {
                    let (recorded, out) = record_event_on_entry(
                        &mut entries[main],
                        crate::StampedEvent::from(event.clone()),
                    );
                    transcript = out.flush;
                    relayed_released = out.released;
                    relayed_released_after = out.released_after;
                    relayed_written = out.written;
                    relayed_recorded = Some((main_key, recorded));
                    event_tap = tap;
                }
            });
            // Fired under the entries lock, which the waiting turn also reads
            // the queue under, so the permit cannot be lost.
            if status == SendStatus::Accepted
                && let Some(linger) = linger
            {
                linger.notify_one();
            }
            Ok(status)
        })?;
        if let Some((key, event)) = &relayed_recorded {
            for released in &relayed_released {
                notify(event_tap.as_ref(), *key, released);
            }
            if relayed_written {
                notify(event_tap.as_ref(), *key, event);
            }
            for released in &relayed_released_after {
                notify(event_tap.as_ref(), *key, released);
            }
        }
        if let Some((ts, to_write)) = transcript {
            flush_transcript_events(&ts, &to_write);
        }
        if status == SendStatus::Accepted && to == AgentId::Main {
            self.live.main_wake().notify_one();
        }
        Ok(status)
    }

    /// Deliver a prompt to `to` (this session's agent, or a delegated
    /// sub-agent by its task id), addressed by [`AgentId`]. The `resolve` rule
    /// answers an unregistered id and a view-only restored run; the entry must
    /// then pass the `steerable` rule, and the envelope must fit the recipient's
    /// whole queue budget even when it is empty (`TooLarge`). Once the mailbox
    /// accepts it, a retained run's waiting turn is woken. No body rule applies:
    /// a prompt is not a peer message.
    fn deliver_prompt_to(&self, to: AgentId, envelope: Envelope) -> Result<SendStatus, Refused> {
        // Decided and queued under the same entry lock the worker takes in
        // `continue_or_finish`, so a prompt can't be pushed into the queue after
        // the worker has read it empty and marked the turn finished.
        self.live.with(move |entries| {
            let e = &entries[resolve(entries, to)?];
            let linger = steerable(e)?;
            if envelope.len_bytes() > crate::seam::MAX_INBOX_BYTES {
                return Err(Refused::TooLarge);
            }
            let status = e.mailbox.send(envelope);
            // The wait reads the queue under this same lock, so the permit
            // cannot be lost.
            if status == SendStatus::Accepted
                && let Some(linger) = linger
            {
                linger.notify_one();
            }
            Ok(status)
        })
    }
}

/// The peer message body rule, applied by [`MessageRouter::send`] to every
/// route that carries one: a body that is not empty after trimming and fits
/// [`MAX_MESSAGE_BYTES`].
fn check_body(body: &str) -> Result<(), Refused> {
    if body.trim().is_empty() {
        return Err(Refused::EmptyBody);
    }
    if body.len() > MAX_MESSAGE_BYTES {
        return Err(Refused::OverLimit);
    }
    Ok(())
}

/// A refusal as the error a send path reports: the body rule's two messages
/// and the attachment-kind refusal's own.
pub(crate) fn body_error(refused: Refused) -> anyhow::Error {
    match refused {
        Refused::EmptyBody => anyhow!(EMPTY_MESSAGE),
        Refused::MismatchedAttachments => anyhow!(
            "attachments of the wrong kind for this route: in-session attachments ride on \
             the message itself, cross-session ones as prepared frames"
        ),
        _ => anyhow!(over_limit_message()),
    }
}

/// [`check_body`], answered as the error a tool returns.
pub(crate) fn require_body(body: &str) -> Result<()> {
    check_body(body).map_err(body_error)
}

/// Whether a message to sub-agent `e` can still be acted on, and what to wake
/// once it is queued.
///
/// A running agent takes it before its next request (nothing to wake). A
/// finished run whose own task is still waiting — retained with an agent
/// behind it — runs it as another turn once its `linger` is notified. Any
/// other finished run has nothing left to read it: [`Refused::Retired`].
fn steerable(e: &AgentEntry) -> Result<Option<Arc<tokio::sync::Notify>>, Refused> {
    if e.running {
        return Ok(None);
    }
    match &e.retention.linger {
        // Unloaded or not: the run's task loads it.
        Some(linger) if !e.is_view_only() => Ok(Some(Arc::clone(linger))),
        _ => Err(Refused::Retired),
    }
}

/// The index of the live entry `to` names. A view-only restored run that
/// answers to the id is refused as such, not as unregistered.
fn resolve(entries: &[AgentEntry], to: AgentId) -> Result<usize, Refused> {
    let addressed = |e: &AgentEntry| match to {
        AgentId::Main => e.owns_session(),
        AgentId::Task(id) => e.bg_id == Some(id),
    };
    if let Some(index) = entries
        .iter()
        .position(|e| addressed(e) && !e.is_view_only())
    {
        return Ok(index);
    }
    Err(if entries.iter().any(addressed) {
        Refused::ViewOnly
    } else {
        Refused::Unregistered
    })
}

/// A sibling message's sender must hold `peer_access` and must not be the
/// recipient. Read under the same lock as the delivery, so a revoke that lands
/// first is honoured.
fn check_sibling_sender(
    entries: &[AgentEntry],
    sender: &PeerIdentity,
    to: AgentId,
) -> Result<(), Refused> {
    let from = AgentId::parse(&sender.agent);
    let granted = from.is_some_and(|from| {
        entries.iter().any(|e| {
            matches!(from, AgentId::Task(id) if e.bg_id == Some(id))
                && !e.is_view_only()
                && e.peer_access
        })
    });
    if !granted {
        return Err(Refused::NoPeerAccess);
    }
    if from == Some(to) {
        return Err(Refused::SelfMessage);
    }
    Ok(())
}

/// Another session's main agent — the one agent a cross-session send can
/// reach. The kind of address is what picks the transport.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SessionAddress {
    /// A session on this machine, over local IPC: discovery must find exactly
    /// one live session other than this one with both this id and this
    /// working directory.
    Local { session_id: String, cwd: String },
    /// A session on the paired remote machine `peer`, over the network
    /// transport.
    Peer { peer: String, session_id: String },
}

/// What became of a cross-session send that reached a transport, with the
/// route it took.
#[derive(Debug, PartialEq, Eq)]
pub enum SessionDelivery {
    /// Local IPC answered.
    Local(SendStatus),
    /// The network transport answered a remote send with attachments, which is
    /// never queued offline.
    Peer { peer: String, status: SendStatus },
    /// A remote text send went through the durable outbox.
    Outbox {
        peer: String,
        outcome: OutboxDeliveryOutcome,
    },
}

/// The local IPC runtime a [`MessageRouter`] sends through.
#[derive(Clone, Copy)]
enum LocalIpc<'a> {
    /// A runtime that is already running.
    Running(&'a Arc<Messaging>),
    /// The session's view of its runtime, which may still be starting.
    Starting(&'a MessagingView),
}

/// Sends a message to another session's main agent, choosing local IPC or the
/// network transport by the [`SessionAddress`], behind [`MessageRouter`].
struct SessionRouter<'a> {
    local: Option<LocalIpc<'a>>,
    remote: Option<&'a RemotePeerContext>,
}

impl CrossSessionPeerContext {
    /// The router over this session's cross-session transports.
    pub(crate) fn router(&self) -> MessageRouter<'_> {
        MessageRouter {
            live: None,
            inbox: None,
            local: Some(LocalIpc::Starting(&self.messaging)),
            remote: self.remote.as_ref(),
        }
    }
}

impl<'a> SessionRouter<'a> {
    /// Send `body` (with `frames`) from this session's main agent to the main
    /// agent `to` names. The body rule is the router's, checked before it
    /// makes a [`DeliveryTicket`].
    ///
    /// A local session is resolved by discovery and sent to directly. A
    /// remote one must be a configured, paired peer: text goes through the
    /// durable outbox (queued for retry when the peer is offline), attachments
    /// go online-only.
    async fn send(
        &self,
        to: &SessionAddress,
        body: String,
        frames: &[OutgoingAttachment],
    ) -> Result<SessionDelivery> {
        match to {
            SessionAddress::Local { session_id, cwd } => {
                let Some(local) = self.local else {
                    bail!(
                        "local session messaging is not running for this session: this router \
                         was given no local IPC runtime"
                    );
                };
                let runtime = match local {
                    LocalIpc::Running(runtime) => Arc::clone(runtime),
                    LocalIpc::Starting(view) => running(view).await?,
                };
                let found = runtime
                    .discover_detailed()
                    .await
                    .map_err(|err| anyhow!("discovery failed: {err}"))?;
                let target =
                    resolve_target(found, &runtime.descriptor().endpoint, session_id, cwd)?;
                let status = runtime
                    .send_with_attachments_as(&target, None, "main", body, frames)
                    .await
                    .map_err(|err| {
                        anyhow!(
                            "delivery outcome unknown ({err}); the message may have arrived, so \
                             do not resend it automatically"
                        )
                    })?;
                Ok(SessionDelivery::Local(status))
            }
            SessionAddress::Peer { peer, session_id } => {
                let (remote, peer_cfg) = paired_peer(self.remote, peer)?;
                if frames.is_empty() {
                    let outcome = send_via_outbox(remote, peer_cfg, session_id, body, None).await?;
                    return Ok(SessionDelivery::Outbox {
                        peer: peer.clone(),
                        outcome,
                    });
                }
                let remote_peer = peer_cfg
                    .resolve_remote_peer(REMOTE_RESOLVE_DEADLINE)
                    .await
                    .map_err(|err| {
                        anyhow!(
                            "remote peer {peer:?} is offline or unreachable ({err}); messages \
                             with attachments require the peer to be online"
                        )
                    })?;
                let status = remote
                    .transport
                    .send_with_attachments_as(&remote_peer, session_id, None, "main", body, frames)
                    .await
                    .map_err(|err| {
                        anyhow!(
                            "remote peer {peer:?} is offline or delivery failed ({err}); messages \
                             with attachments are not queued offline"
                        )
                    })?;
                Ok(SessionDelivery::Peer {
                    peer: peer.clone(),
                    status,
                })
            }
        }
    }
}

/// The configured, paired peer `name` among `remote`'s peers.
pub(crate) fn paired_peer<'a>(
    remote: Option<&'a RemotePeerContext>,
    name: &str,
) -> Result<(&'a RemotePeerContext, &'a PeerConfig)> {
    let Some(remote) = remote else {
        bail!(
            "remote peer messaging is not configured for this session (`[[peers]]` is empty or \
             this session does not wire remote peers)"
        );
    };
    let Some(peer_cfg) = remote.peers.iter().find(|p| p.name == name) else {
        bail!("unknown remote peer {name:?}; call `session_list` for the configured peers");
    };
    if !peer_cfg.is_paired() {
        bail!("remote peer {name:?} is not paired; pair it before sending messages");
    }
    Ok((remote, peer_cfg))
}

/// Send a signed text or control envelope to `session_id`'s main agent on
/// `peer_cfg` through the durable outbox: delivered now when the peer resolves,
/// queued on disk for retry when it does not.
pub(crate) async fn send_via_outbox(
    remote: &RemotePeerContext,
    peer_cfg: &PeerConfig,
    session_id: &str,
    body: String,
    content_type: Option<&str>,
) -> Result<OutboxDeliveryOutcome> {
    match peer_cfg.resolve_remote_peer(REMOTE_RESOLVE_DEADLINE).await {
        Ok(remote_peer) => remote
            .outbox
            .send_and_wait(
                &remote.transport,
                &remote_peer,
                &peer_cfg.name,
                session_id,
                body,
                content_type,
            )
            .await
            .map_err(|err| anyhow!("remote outbox delivery failed: {err}")),
        Err(_) => {
            let entry = remote
                .outbox
                .enqueue_offline(&peer_cfg.name, session_id, body, content_type)
                .map_err(|err| anyhow!("queuing message in remote outbox failed: {err}"))?;
            Ok(OutboxDeliveryOutcome::QueuedOffline {
                request_id: entry.request_id,
                peer_name: entry.peer_name,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AgentHandle;
    use crate::registry::TurnEnd;
    use crate::registry::tests::entry;
    use crate::{
        AgentConfig,
        MAIN_KEY,
        Mailbox,
        Steer,
    };

    /// A session with its own agent on `main_mailbox` and two live sub-agents:
    /// key 1 (`task#10`, holding `peer_access`) and key 2 (`task#20`).
    fn session(main_mailbox: &Arc<Mailbox>) -> AgentRegistry {
        let live = AgentRegistry::new();
        live.register_session(
            AgentHandle::new(crate::Agent::new(AgentConfig::default()).unwrap()),
            Arc::clone(main_mailbox),
            "m".into(),
            None,
            String::new(),
            crate::AgentUsage::default(),
        );
        for (key, bg_id) in [(1, 10), (2, 20)] {
            // Minted, so a run registered later gets a key of its own.
            assert_eq!(live.next_id(), key);
            live.register(entry(key));
            live.update(key, |e| e.bg_id = Some(bg_id));
        }
        assert!(live.set_peer_access(1, true));
        live
    }

    fn main_events(live: &AgentRegistry) -> Vec<crate::AgentEvent> {
        live.events_since(MAIN_KEY, 0)
            .expect("main is registered")
            .0
    }

    #[test]
    fn an_empty_peer_message_is_refused_on_both_in_session_routes() {
        let main_mailbox = Mailbox::new();
        let live = session(&main_mailbox);

        let err = live.relay_subagent_to_main(1, " \n\t".into()).unwrap_err();
        assert_eq!(err, "message must not be empty");
        let err = live.relay_sibling_dm(1, 20, " \n\t".into()).unwrap_err();
        assert_eq!(err, "message must not be empty");

        assert!(main_mailbox.is_empty());
        assert!(live.drain_pending(2).is_empty());
        assert!(main_events(&live).is_empty(), "a refusal records no notice");
    }

    #[test]
    fn a_peer_message_over_the_byte_limit_is_refused_on_both_in_session_routes() {
        let main_mailbox = Mailbox::new();
        let live = session(&main_mailbox);
        let over = "x".repeat(MAX_MESSAGE_BYTES + 1);
        let limit = format!("the message is over the {MAX_MESSAGE_BYTES}-byte limit");

        assert_eq!(
            live.relay_subagent_to_main(1, over.clone()).unwrap_err(),
            limit
        );
        assert_eq!(live.relay_sibling_dm(1, 20, over).unwrap_err(), limit);
        assert!(main_mailbox.is_empty());
        assert!(live.drain_pending(2).is_empty());

        // The limit itself still fits.
        let at = "x".repeat(MAX_MESSAGE_BYTES);
        assert_eq!(
            live.relay_subagent_to_main(1, at.clone()),
            Ok(SendStatus::Accepted)
        );
        assert_eq!(live.relay_sibling_dm(1, 20, at), Ok(SendStatus::Accepted));
    }

    #[test]
    fn an_id_no_agent_answers_to_is_refused() {
        // No session agent: a sub-agent's message to main has nowhere to go.
        let live = AgentRegistry::new();
        live.register(entry(1));
        live.update(1, |e| e.bg_id = Some(10));
        assert_eq!(
            live.relay_subagent_to_main(1, "anyone?".into()),
            Ok(SendStatus::Unavailable)
        );

        let main_mailbox = Mailbox::new();
        let live = session(&main_mailbox);
        let err = live.relay_sibling_dm(1, 99, "anyone?".into()).unwrap_err();
        assert!(err.contains("no live sibling sub-agent task#99"), "{err}");
        assert_eq!(
            live.enqueue(99, Envelope::user(Steer::plain("anyone?"))),
            SendStatus::Unavailable
        );

        assert!(main_mailbox.is_empty());
        assert!(main_events(&live).is_empty());
    }

    #[test]
    fn a_view_only_restored_run_is_neither_a_recipient_nor_a_sender() {
        let main_mailbox = Mailbox::new();
        let live = session(&main_mailbox);
        let restored = live
            .register_restored_run(
                crate::PersistedSubagentRun {
                    spawn_bg_id: 30,
                    label: "restored".into(),
                    transcript_dir: crate::SessionRelativePath::parse("sub").unwrap(),
                    transcript_stem: "000-restored".into(),
                    ..Default::default()
                },
                Vec::new(),
                crate::AgentUsage::default(),
                std::path::Path::new("/tmp"),
            )
            .expect("registered");
        // Give it the task id it ran under, so the id does reach it.
        live.update(restored, |e| e.bg_id = Some(30));

        let err = live
            .relay_sibling_dm(1, 30, "still there?".into())
            .unwrap_err();
        assert!(err.contains("no live sibling sub-agent task#30"), "{err}");
        let sender = live.router().sender(1).unwrap();
        assert_eq!(
            live.router()
                .send(
                    Destination::Agent(AgentId::Task(30)),
                    Message::new(
                        Origin::Peer(sender, PeerKind::SiblingToSibling),
                        Steer::plain("still there?"),
                    ),
                )
                .unwrap_err(),
            Refused::ViewOnly
        );
        assert!(live.drain_pending(restored).is_empty());

        // Nor can it send.
        assert_eq!(
            live.router().sender(restored),
            Err(Refused::SenderNotSubagent)
        );
        let err = live
            .relay_subagent_to_main(restored, "from the past".into())
            .unwrap_err();
        assert!(err.contains("only live background sub-agents"), "{err}");
        assert!(main_mailbox.is_empty());
        assert!(main_events(&live).is_empty());
    }

    #[test]
    fn a_finished_run_with_no_turn_waiting_is_refused_as_retired() {
        let main_mailbox = Mailbox::new();
        let live = session(&main_mailbox);
        live.update(2, |e| {
            e.running = false;
            e.done = true;
            e.retention.linger = None;
        });

        let err = live.relay_sibling_dm(1, 20, "late".into()).unwrap_err();
        assert_eq!(
            err,
            "sibling sub-agent task#20 is no longer accepting messages"
        );
        assert!(live.drain_pending(2).is_empty());
        assert!(main_events(&live).is_empty());
    }

    #[tokio::test]
    async fn an_accepted_message_wakes_its_idle_recipient() {
        let main_mailbox = Mailbox::new();
        let live = session(&main_mailbox);

        // The session's own agent, through `main_wake`.
        let main_wake = live.main_wake();
        let woken = main_wake.notified();
        tokio::pin!(woken);
        woken.as_mut().enable();
        assert_eq!(
            live.relay_subagent_to_main(1, "done".into()),
            Ok(SendStatus::Accepted)
        );
        tokio::time::timeout(Duration::from_secs(1), woken)
            .await
            .expect("main is woken");

        // A retained sub-agent, through the turn waiting on its `linger`.
        let TurnEnd::Retained(linger) = live.continue_or_finish(2) else {
            panic!("an idle run with nothing queued is retained");
        };
        let woken = linger.notified();
        tokio::pin!(woken);
        woken.as_mut().enable();
        assert_eq!(
            live.relay_sibling_dm(1, 20, "your turn".into()),
            Ok(SendStatus::Accepted)
        );
        tokio::time::timeout(Duration::from_secs(1), woken)
            .await
            .expect("the retained sibling is woken");
    }

    #[test]
    fn an_owner_queue_reaches_an_idle_agent_without_a_liveness_check() {
        // A frontend's queue is not a message from another agent: an idle,
        // finished run with nobody waiting still takes it.
        let live = AgentRegistry::new();
        live.register(entry(1));
        live.update(1, |e| {
            e.running = false;
            e.done = true;
        });
        assert_eq!(
            live.enqueue(1, Envelope::user(Steer::plain("next"))),
            SendStatus::Accepted
        );
        assert_eq!(live.drain_pending(1).len(), 1);
    }

    #[test]
    fn a_sibling_sender_is_checked_before_the_recipient() {
        let main_mailbox = Mailbox::new();
        let live = session(&main_mailbox);

        // Key 2 holds no `peer_access`: told what to ask for, even when the
        // recipient does not exist either.
        let err = live.relay_sibling_dm(2, 99, "hello".into()).unwrap_err();
        assert!(err.contains("peer access is not granted"), "{err}");

        // A granted sender addressing its own task id.
        let err = live.relay_sibling_dm(1, 10, "hello me".into()).unwrap_err();
        assert_eq!(err, "cannot send a peer DM to yourself");
        assert!(live.drain_pending(1).is_empty());
        assert!(main_events(&live).is_empty());
    }

    #[test]
    fn an_unregistered_sender_is_refused_on_both_in_session_routes() {
        let main_mailbox = Mailbox::new();
        let live = session(&main_mailbox);

        assert_eq!(live.router().sender(42), Err(Refused::SenderUnregistered));
        let err = live.relay_subagent_to_main(42, "hi".into()).unwrap_err();
        assert_eq!(err, "calling sub-agent is no longer registered");
        let err = live.relay_sibling_dm(42, 20, "hi".into()).unwrap_err();
        assert_eq!(err, "calling sub-agent is no longer registered");
        assert!(main_mailbox.is_empty());
        assert!(live.drain_pending(2).is_empty());
    }

    #[test]
    fn a_sender_that_is_not_a_live_subagent_is_refused_on_the_sibling_route() {
        let main_mailbox = Mailbox::new();
        let live = session(&main_mailbox);
        // An entry with no task id.
        assert_eq!(live.next_id(), 3);
        live.register(entry(3));
        // A view-only restored run, given a task id and a stale grant, so only
        // its being view-only stands between it and the sibling.
        let restored = live
            .register_restored_run(
                crate::PersistedSubagentRun {
                    spawn_bg_id: 40,
                    label: "restored".into(),
                    transcript_dir: crate::SessionRelativePath::parse("sub").unwrap(),
                    transcript_stem: "000-restored".into(),
                    ..Default::default()
                },
                Vec::new(),
                crate::AgentUsage::default(),
                std::path::Path::new("/tmp"),
            )
            .expect("registered");
        live.update(restored, |e| {
            e.bg_id = Some(40);
            e.peer_access = true;
        });

        for key in [MAIN_KEY, 3, restored] {
            assert_eq!(
                live.router().sender(key),
                Err(Refused::SenderNotSubagent),
                "key {key}"
            );
            let err = live.relay_sibling_dm(key, 20, "hi".into()).unwrap_err();
            assert_eq!(
                err, "only live background sub-agents can send sibling peer DMs",
                "key {key}"
            );
        }
        assert!(live.drain_pending(2).is_empty());
        assert!(main_events(&live).is_empty());
    }

    /// A running local IPC node for session `session_id` in `cwd`, on the
    /// discovery directory at `root`, receiving onto `mailbox`.
    async fn local_node(
        root: &std::path::Path,
        session_id: &str,
        cwd: &str,
        mailbox: &Arc<Mailbox>,
    ) -> Arc<Messaging> {
        Arc::new(
            Messaging::start_with_install_key(
                hrdr_tools::local_ipc::UserDirectory::open_in(root).unwrap(),
                session_id.into(),
                session_id.into(),
                cwd.into(),
                Arc::clone(mailbox),
                Arc::new(crate::messaging::InstallKey::generate()),
            )
            .await
            .unwrap(),
        )
    }

    /// A network listener for session `session_id` that trusts `sender`, and a
    /// remote context whose one paired peer, `box-receiver`, is that listener.
    async fn network_peer(
        session_id: &str,
        sender: &Arc<crate::messaging::InstallKey>,
        mailbox: &Arc<Mailbox>,
        outbox_dir: &std::path::Path,
    ) -> (crate::messaging::NetworkListener, RemotePeerContext) {
        use crate::messaging::{
            InstallKey,
            NetworkListener,
            NetworkTransport,
            Outbox,
        };
        use crate::messaging::{
            PeerTransport,
            PeerTrust,
        };
        use std::net::{
            Ipv4Addr,
            SocketAddr,
        };

        let receiver_key = Arc::new(InstallKey::generate());
        let mut trust = PeerTrust::new();
        trust.insert_install_key(sender, Some("box-sender".into()));
        let listener = NetworkListener::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            session_id.into(),
            "receiver".into(),
            "/srv/receiver".into(),
            Some("box-receiver".into()),
            Arc::clone(&receiver_key),
            Arc::new(std::sync::Mutex::new(trust)),
            Arc::clone(mailbox),
            None,
        )
        .await
        .unwrap();
        let peer = PeerConfig {
            name: "box-receiver".into(),
            host: "127.0.0.1".into(),
            port: listener.local_addr().port(),
            public_key: Some(receiver_key.public_key_b64()),
            noise_public_key: Some(receiver_key.noise_keypair().public_key_b64()),
            transport: PeerTransport::Tcp,
        };
        let remote = RemotePeerContext {
            transport: Arc::new(NetworkTransport::new(
                Arc::clone(sender),
                "sender".into(),
                "sender".into(),
                "/srv/sender".into(),
                Some("box-sender".into()),
            )),
            peers: Arc::new(vec![peer]),
            outbox: Arc::new(
                Outbox::open(outbox_dir.to_path_buf())
                    .unwrap()
                    .with_wait_duration(Duration::from_secs(5)),
            ),
        };
        (listener, remote)
    }

    #[tokio::test]
    async fn each_session_address_is_sent_over_its_own_transport() {
        // One session id answered twice — by a node on this machine and by a
        // paired peer elsewhere — so only the kind of destination can tell them
        // apart.
        let root = hrdr_test_support::ipc_tempdir();
        let own = local_node(root.path(), "sender", "/sender", &Mailbox::new()).await;
        let local_mailbox = Mailbox::new();
        let local = local_node(root.path(), "shared", "/shared", &local_mailbox).await;
        let remote_mailbox = Mailbox::new();
        let outbox_dir = tempfile::tempdir().unwrap();
        let sender_key = Arc::new(crate::messaging::InstallKey::generate());
        let (listener, remote) =
            network_peer("shared", &sender_key, &remote_mailbox, outbox_dir.path()).await;
        let router = MessageRouter::new(&own, Some(&remote));

        let to_local = Destination::Session {
            session_id: "shared".into(),
            cwd: "/shared".into(),
        };
        assert_eq!(
            router
                .send(
                    to_local,
                    Message::new(Origin::User, Steer::plain("over ipc")),
                )
                .unwrap()
                .pending()
                .await
                .unwrap(),
            SessionDelivery::Local(SendStatus::Accepted)
        );
        assert_eq!(local_mailbox.try_recv().unwrap().body.sent, "over ipc");
        assert!(
            remote_mailbox.is_empty(),
            "local IPC never reaches the peer"
        );

        let to_peer = Destination::Peer {
            peer: "box-receiver".into(),
            session_id: Some("shared".into()),
        };
        assert_eq!(
            router
                .send(
                    to_peer,
                    Message::new(Origin::User, Steer::plain("over the network")),
                )
                .unwrap()
                .pending()
                .await
                .unwrap(),
            SessionDelivery::Outbox {
                peer: "box-receiver".into(),
                outcome: OutboxDeliveryOutcome::Delivered,
            }
        );
        assert_eq!(
            remote_mailbox.try_recv().unwrap().body.sent,
            "over the network"
        );
        assert!(local_mailbox.is_empty(), "the network never reaches IPC");

        listener.close().await;
        local.close().await;
        own.close().await;
    }

    #[tokio::test]
    async fn the_body_rule_is_enforced_on_every_cross_session_route() {
        let root = hrdr_test_support::ipc_tempdir();
        let own = local_node(root.path(), "sender", "/sender", &Mailbox::new()).await;
        let local_mailbox = Mailbox::new();
        let local = local_node(root.path(), "target", "/target", &local_mailbox).await;
        let remote_mailbox = Mailbox::new();
        let outbox_dir = tempfile::tempdir().unwrap();
        let sender_key = Arc::new(crate::messaging::InstallKey::generate());
        let (listener, remote) =
            network_peer("target", &sender_key, &remote_mailbox, outbox_dir.path()).await;
        let router = MessageRouter::new(&own, Some(&remote));
        let routes = [
            Destination::Session {
                session_id: "target".into(),
                cwd: "/target".into(),
            },
            Destination::Peer {
                peer: "box-receiver".into(),
                session_id: Some("target".into()),
            },
        ];
        let over = "x".repeat(MAX_MESSAGE_BYTES + 1);

        for to in &routes {
            let err = router
                .send(
                    to.clone(),
                    Message::new(Origin::User, Steer::plain(" \n\t")),
                )
                .unwrap_err();
            assert_eq!(err, Refused::EmptyBody, "{to:?}");
            let err = router
                .send(
                    to.clone(),
                    Message::new(Origin::User, Steer::plain(over.clone())),
                )
                .unwrap_err();
            assert_eq!(err, Refused::OverLimit, "{to:?}");
        }
        assert!(local_mailbox.is_empty());
        assert!(remote_mailbox.is_empty());
        assert!(
            remote.outbox.is_empty().unwrap(),
            "nothing refused is queued for retry"
        );

        // The limit itself still goes through on both.
        let at = "x".repeat(MAX_MESSAGE_BYTES);
        for to in &routes {
            let delivered = router
                .send(
                    to.clone(),
                    Message::new(Origin::User, Steer::plain(at.clone())),
                )
                .unwrap()
                .pending()
                .await;
            assert!(delivered.is_ok(), "{to:?}");
        }
        assert_eq!(local_mailbox.try_recv().unwrap().body.sent, at);
        assert_eq!(remote_mailbox.try_recv().unwrap().body.sent, at);

        listener.close().await;
        local.close().await;
        own.close().await;
    }

    #[test]
    fn a_released_run_declines_a_prompt_before_judging_its_size() {
        // The answer that holds whatever the message: a run with nothing left to
        // read it says so, rather than inviting the sender to shorten it.
        let live = AgentRegistry::new();
        live.register(entry(1));
        live.update(1, |e| {
            e.bg_id = Some(1);
            e.running = false;
            e.done = true;
        });
        let text = "x".repeat(crate::seam::MAX_INBOX_BYTES);
        assert_eq!(
            live.router()
                .send(
                    Destination::Agent(AgentId::Task(1)),
                    Message::new(Origin::User, Steer::plain(text.clone())),
                )
                .unwrap_err(),
            Refused::Retired
        );
        assert!(matches!(
            live.send_prompt(1, Envelope::user(Steer::plain(text))),
            Some(crate::PromptDelivery::Declined)
        ));
        assert_eq!(
            live.router()
                .send(
                    Destination::Agent(AgentId::Task(2)),
                    Message::new(Origin::User, Steer::plain("anyone?")),
                )
                .unwrap_err(),
            Refused::Unregistered
        );
    }

    #[test]
    fn a_message_reaches_each_in_session_destination_through_send() {
        let main_mailbox = Mailbox::new();
        let live = session(&main_mailbox);
        let router = live.router();

        // A verified peer message to the session's own agent, its sender
        // stamped from the registry.
        let sender = router.sender(1).expect("sub-agent sender");
        let receipt = router
            .send(
                Destination::Agent(AgentId::Main),
                Message::new(
                    Origin::Peer(sender.clone(), PeerKind::SubagentToMain),
                    Steer::plain("progress"),
                ),
            )
            .expect("peer message delivered");
        assert_eq!(receipt.delivered(), SendStatus::Accepted);
        let delivered = main_mailbox.try_recv().expect("queued on main");
        assert_eq!(delivered.body.sent, "progress");
        assert_eq!(
            delivered.from,
            Origin::Peer(sender, PeerKind::SubagentToMain),
            "the message's provenance reaches the mailbox unchanged"
        );

        // A prompt to a sub-agent by its task id, display text and all.
        let receipt = router
            .send(
                Destination::Agent(AgentId::Task(20)),
                Message::new(Origin::Orchestrator, Steer::new("carry on", "carry on!")),
            )
            .expect("prompt delivered");
        assert_eq!(receipt.delivered(), SendStatus::Accepted);
        let queued = live.drain_pending(2);
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].body.sent, "carry on");
        assert_eq!(queued[0].body.display, "carry on!");
        assert_eq!(queued[0].from, Origin::Orchestrator);
    }

    #[test]
    fn an_in_session_destination_refuses_cross_session_attachment_frames() {
        let main_mailbox = Mailbox::new();
        let live = session(&main_mailbox);
        let sender = live.router().sender(1).expect("sub-agent sender");
        let frames = vec![
            OutgoingAttachment::from_bytes("log.txt", "text/plain", b"build log".to_vec())
                .expect("a valid attachment"),
        ];
        let message = Message::new(
            Origin::Peer(sender, PeerKind::SubagentToMain),
            Steer::plain("see the log"),
        )
        .with_frames(frames);
        assert_eq!(
            live.router()
                .send(Destination::Agent(AgentId::Main), message)
                .unwrap_err(),
            Refused::MismatchedAttachments
        );
        assert!(main_mailbox.is_empty(), "nothing was delivered");
    }

    #[tokio::test]
    async fn a_cross_session_destination_refuses_in_session_attachments() {
        let root = hrdr_test_support::ipc_tempdir();
        let own = local_node(root.path(), "sender", "/sender", &Mailbox::new()).await;
        let router = MessageRouter::new(&own, None);
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        bytes.extend(std::iter::repeat_n(1u8, 64));
        let shot =
            hrdr_llm::media::Attachment::new(bytes, hrdr_llm::media::MediaType::Png, "shot.png")
                .expect("a valid png");
        let message = Message::new(
            Origin::User,
            Steer::plain("see attached").with_attachments(vec![shot]),
        );
        for to in [
            Destination::Session {
                session_id: "target".into(),
                cwd: "/target".into(),
            },
            Destination::Peer {
                peer: "box-receiver".into(),
                session_id: Some("target".into()),
            },
        ] {
            assert_eq!(
                router.send(to, message.clone()).unwrap_err(),
                Refused::MismatchedAttachments
            );
        }
        own.close().await;
    }

    #[tokio::test]
    async fn a_cross_session_send_sends_nothing_until_its_ticket_is_awaited() {
        let root = hrdr_test_support::ipc_tempdir();
        let own = local_node(root.path(), "sender", "/sender", &Mailbox::new()).await;
        let target = Mailbox::new();
        let local = local_node(root.path(), "target", "/target", &target).await;
        let router = MessageRouter::new(&own, None);

        let receipt = router
            .send(
                Destination::Session {
                    session_id: "target".into(),
                    cwd: "/target".into(),
                },
                Message::new(Origin::User, Steer::plain("later")),
            )
            .expect("the body passes the router's check");
        let Receipt::Pending(ticket) = receipt else {
            panic!("a cross-session destination answers a ticket");
        };
        assert!(
            target.is_empty(),
            "nothing is sent before the ticket is awaited"
        );
        assert_eq!(
            ticket.deliver().await.unwrap(),
            SessionDelivery::Local(SendStatus::Accepted)
        );
        assert_eq!(target.try_recv().unwrap().body.sent, "later");

        local.close().await;
        own.close().await;
    }

    #[tokio::test]
    async fn a_peer_destination_without_a_session_id_is_refused_by_its_ticket() {
        let root = hrdr_test_support::ipc_tempdir();
        let own = local_node(root.path(), "sender", "/sender", &Mailbox::new()).await;
        let remote_mailbox = Mailbox::new();
        let outbox_dir = tempfile::tempdir().unwrap();
        let sender_key = Arc::new(crate::messaging::InstallKey::generate());
        let (listener, remote) =
            network_peer("target", &sender_key, &remote_mailbox, outbox_dir.path()).await;
        let router = MessageRouter::new(&own, Some(&remote));

        let receipt = router
            .send(
                Destination::Peer {
                    peer: "box-receiver".into(),
                    session_id: None,
                },
                Message::new(Origin::User, Steer::plain("hello")),
            )
            .expect("the body passes the router's check");
        let err = receipt
            .pending()
            .await
            .expect_err("a remote session is reached by its session_id");
        assert!(err.to_string().contains("session_id"), "{err}");
        assert!(remote_mailbox.is_empty());

        listener.close().await;
        own.close().await;
    }

    #[tokio::test]
    async fn a_local_session_destination_needs_a_local_ipc_runtime() {
        // A router over a registry alone fronts no local IPC runtime, so a
        // local session is not reachable through it.
        let live = session(&Mailbox::new());
        let receipt = live
            .router()
            .send(
                Destination::Session {
                    session_id: "target".into(),
                    cwd: "/target".into(),
                },
                Message::new(Origin::User, Steer::plain("hello")),
            )
            .expect("the body passes the router's check");
        let err = receipt
            .pending()
            .await
            .expect_err("no local IPC runtime is attached");
        assert!(err.to_string().contains("no local IPC runtime"), "{err}");
    }

    #[test]
    fn a_router_without_agents_refuses_an_agent_destination() {
        // A router fronting only cross-session transports has no agent of this
        // session answering any id.
        let cross = CrossSessionPeerContext {
            messaging: tokio::sync::watch::channel(None).1,
            peer_discovery: None,
            remote: None,
        };
        let router = cross.router();
        assert_eq!(
            router
                .send(
                    Destination::Agent(AgentId::Main),
                    Message::new(Origin::User, Steer::plain("hello")),
                )
                .unwrap_err(),
            Refused::Unregistered
        );
        assert_eq!(router.sender(0), Err(Refused::SenderUnregistered));
    }

    #[test]
    fn each_cross_session_refusal_reports_its_own_message() {
        // A cross-session send is refused for its body or for in-session
        // attachments; each refusal carries its own words rather than the
        // over-limit text.
        assert_eq!(body_error(Refused::EmptyBody).to_string(), EMPTY_MESSAGE);
        assert_eq!(
            body_error(Refused::OverLimit).to_string(),
            over_limit_message()
        );
        let attachments = body_error(Refused::MismatchedAttachments).to_string();
        assert_ne!(attachments, over_limit_message());
        assert!(attachments.contains("attachments"), "{attachments}");
    }

    /// The verified identity of a peer session on another machine.
    fn remote_sender(session_id: &str) -> PeerIdentity {
        PeerIdentity {
            session_id: session_id.into(),
            session_name: "elsewhere".into(),
            cwd: "/srv/elsewhere".into(),
            agent: "main".into(),
            machine: Some("other-box".into()),
            fingerprint: Some("fp".into()),
            harness: Some(hrdr_tools::local_ipc::Harness::Hrdr),
        }
    }

    /// A verified peer message as a transport received it: `MainToMain`, with
    /// the wire content type and assembled attachment paths it carried.
    fn received_peer(sender: PeerIdentity, body: &str) -> PeerMessage {
        PeerMessage {
            sender,
            body: body.into(),
            content_type: crate::messaging::DEFAULT_CONTENT_TYPE.into(),
            attachments: vec![PeerAttachment {
                filename: "build.log".into(),
                media_type: "text/plain".into(),
                byte_len: 9,
                sha256: "9f86d081884c7d659a2feaa0c55ad015".into(),
                path: std::path::PathBuf::from("/srv/elsewhere/.hrdr/attachments/build.log"),
            }],
        }
    }

    #[test]
    fn a_transport_inbox_delivers_a_received_peer_message_with_what_the_wire_named() {
        let mailbox = Mailbox::new();
        let sender = remote_sender("elsewhere");
        let peer = received_peer(sender.clone(), "progress from the other machine");

        let receipt = MessageRouter::inbox(&mailbox)
            .send(
                Destination::Agent(AgentId::Main),
                Message::received(peer.clone()),
            )
            .expect("a received peer message reaches the session's agent");
        assert_eq!(receipt.delivered(), SendStatus::Accepted);

        let queued = mailbox.try_recv().expect("queued on the session's mailbox");
        assert_eq!(queued.from, Origin::Peer(sender, PeerKind::MainToMain));
        assert_eq!(queued.body.sent, "progress from the other machine");
        assert_eq!(queued.body.display, "progress from the other machine");
        assert_eq!(queued.content_type, Some(peer.content_type));
        assert_eq!(queued.peer_attachments, peer.attachments);
    }

    #[test]
    fn a_transport_inbox_leaves_the_body_rule_to_the_sender() {
        // A control message carries no body, and the receiver reads its
        // content type: refusing it here would refuse a peer's rename.
        let mailbox = Mailbox::new();
        let peer = PeerMessage {
            content_type: crate::messaging::CONTENT_TYPE_SESSION_RENAME.into(),
            ..received_peer(remote_sender("elsewhere"), "")
        };
        assert_eq!(
            MessageRouter::inbox(&mailbox)
                .send(Destination::Agent(AgentId::Main), Message::received(peer))
                .map(Receipt::delivered),
            Ok(SendStatus::Accepted)
        );
        let queued = mailbox.try_recv().expect("queued on the session's mailbox");
        assert_eq!(
            queued.content_type.as_deref(),
            Some(crate::messaging::CONTENT_TYPE_SESSION_RENAME)
        );
    }

    #[test]
    fn a_received_peer_message_reaches_the_session_agent_only() {
        // The call shape both receive paths use: the wire recipient is the
        // router's to judge, and only the session's own agent takes a peer
        // message a transport received.
        let mailbox = Mailbox::new();
        let sender = remote_sender("elsewhere");
        assert_eq!(
            deliver_received(
                &mailbox,
                AgentId::Task(7),
                received_peer(sender.clone(), "for a sub-agent"),
            ),
            SendStatus::Unauthorized
        );
        assert!(mailbox.is_empty(), "nothing reached the mailbox");

        assert_eq!(
            deliver_received(
                &mailbox,
                AgentId::Main,
                received_peer(sender, "for the session"),
            ),
            SendStatus::Accepted
        );
        let queued = mailbox.try_recv().expect("queued on the session's mailbox");
        assert_eq!(queued.body.sent, "for the session");
    }

    #[test]
    fn a_transport_inbox_reaches_the_session_agent_with_a_peer_message_only() {
        let mailbox = Mailbox::new();
        let router = MessageRouter::inbox(&mailbox);
        let sender = remote_sender("elsewhere");

        // A prompt has no agent behind a transport's mailbox to run it.
        assert_eq!(
            router
                .send(
                    Destination::Agent(AgentId::Main),
                    Message::new(Origin::User, Steer::plain("hello")),
                )
                .unwrap_err(),
            Refused::Unregistered
        );
        // A transport reaches the session's own agent, never a sub-agent.
        assert_eq!(
            router
                .send(
                    Destination::Agent(AgentId::Task(7)),
                    Message::new(
                        Origin::Peer(sender, PeerKind::MainToMain),
                        Steer::plain("hi")
                    ),
                )
                .unwrap_err(),
            Refused::Unregistered
        );
        // Prepared cross-session frames are a send's, not an inbound's.
        let frames = vec![
            OutgoingAttachment::from_bytes("log.txt", "text/plain", b"build log".to_vec())
                .expect("a valid attachment"),
        ];
        assert_eq!(
            router
                .send(
                    Destination::Agent(AgentId::Main),
                    Message::received(received_peer(remote_sender("elsewhere"), "see the log"))
                        .with_frames(frames),
                )
                .unwrap_err(),
            Refused::MismatchedAttachments
        );
        assert!(mailbox.is_empty(), "nothing was delivered");
    }
}
