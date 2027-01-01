//! The messaging seam: one channel type both kinds of conversation use.
//!
//! A channel is an [`Address`] plus a [`Mailbox`]. The mailbox **is** the queue
//! — bounded, ordered and policy-aware — and a [`Transport`] only moves an
//! [`Envelope`] between addresses; it never queues and never applies policy.
//! Every hop in the system (parent → child, session → session, and later
//! machine → machine) is a send on a mailbox, carried by whichever transport
//! reaches it.

use std::collections::{
    HashMap,
    VecDeque,
};
use std::future::Future;
use std::io;
use std::sync::{
    Arc,
    Mutex,
    MutexGuard,
    PoisonError,
};

use hrdr_llm::MessageOrigin;
use serde::{
    Deserialize,
    Serialize,
};
use tokio::sync::Notify;

use crate::messaging::SendStatus;
use crate::{
    PeerIdentity,
    PeerMessage,
    Steer,
};

/// Most envelopes a [`Mailbox`] will queue.
pub const MAX_INBOX_MESSAGES: usize = 128;

/// Most bytes a [`Mailbox`] will queue, counted as the queued bodies'
/// `sent.len() + display.len()`. Every origin is counted the same way, a peer
/// message included: its text rides in both fields, so a 64 KiB wire frame costs
/// twice its length here. Attachments are **not** counted — they are the one
/// part of a message this budget still ignores.
pub const MAX_INBOX_BYTES: usize = 1024 * 1024;

/// Which trust scenario a verified peer message belongs to. The transport knows
/// the route; the model sees it in the framing so it can weigh the message the
/// way the seam intends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeerKind {
    /// A message between two sessions' main agents.
    #[default]
    MainToMain,
    /// A same-session sub-agent messaging its own main agent.
    SubagentToMain,
    /// A same-session sub-agent messaging a sibling sub-agent.
    SiblingToSibling,
}

/// Who an [`Address`] names within a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AgentId {
    /// The session's main (orchestrating) agent.
    Main,
    /// A delegated sub-agent, by its task id.
    Task(u64),
}

impl AgentId {
    /// Parse a wire-canonical agent identifier (`"main"` or `"task#<id>"`).
    pub fn parse(raw: &str) -> Option<Self> {
        if raw == "main" {
            return Some(Self::Main);
        }
        let digits = raw.strip_prefix("task#")?;
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        digits.parse::<u64>().ok().map(Self::Task)
    }

    /// Parse a model-supplied target agent argument (`"main"`, `"task#<id>"`, or
    /// `"#<id>"`).
    pub fn parse_tool_arg(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed == "main" {
            return Some(Self::Main);
        }
        let digits = trimmed
            .strip_prefix("task#")
            .or_else(|| trimmed.strip_prefix('#'))?;
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        digits.parse::<u64>().ok().map(Self::Task)
    }
}

impl std::fmt::Display for AgentId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Main => f.write_str("main"),
            Self::Task(id) => write!(f, "task#{id}"),
        }
    }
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

/// Where a message comes from: the single home for provenance, which history
/// records through [`Origin::message_origin`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    /// The user speaking — in a pane, or through a main agent acting for them.
    User,
    /// A main agent instructing one of its own sub-agents: delivered as a plain
    /// user-like instruction, with no peer or untrusted framing.
    Orchestrator,
    /// A verified peer send, framed as a verified peer agent message, never run
    /// through human prompt processing.
    Peer(PeerIdentity, PeerKind),
    /// A background task's report. Context, not a turn: it reaches history as
    /// [`MessageOrigin::Tool`] and is never user-processed.
    Tool(u64),
    /// A harness nudge — goal/TODO prompts and the like. Its text is the body.
    System,
}

/// How a queued envelope is handled when the user cancels the current turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueDisposition {
    /// User-authored input: popped by cancel, then restored to the composer or
    /// discarded on a remote cancel.
    UserInput,
    /// Every other origin — peer messages, tool reports, harness notes and
    /// orchestrator instructions: stays queued across cancellation and is
    /// delivered when the next turn starts.
    Special,
}

/// What [`Mailbox::take_for_cancel`] took or kept: the user-authored envelopes a
/// caller restores or discards, plus counts of what stayed queued and what was
/// dropped.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct CancelDrain {
    /// User-authored envelopes removed from the queue, in original order.
    pub user: Vec<Envelope>,
    /// Special envelopes left queued for the next turn.
    pub kept_specials: usize,
    /// Held commands dropped with the cancelled turn.
    pub dropped_commands: usize,
}

impl Origin {
    /// Whether this is a peer send, which the mailbox never merges.
    pub fn is_peer(&self) -> bool {
        matches!(self, Self::Peer(..))
    }

    /// Whether this delivery came from the user speaking directly.
    pub fn is_from_user(&self) -> bool {
        matches!(self, Self::User)
    }

    /// How a queued envelope from this origin is handled when the user cancels
    /// the current turn. Only the user's own input is popped; every other
    /// origin is a special, harness-generated or handled delivery that stays
    /// queued for the next turn.
    pub fn queue_disposition(&self) -> QueueDisposition {
        match self {
            Self::User => QueueDisposition::UserInput,
            Self::Orchestrator | Self::Peer(..) | Self::Tool(_) | Self::System => {
                QueueDisposition::Special
            }
        }
    }

    /// Whether this delivery is treated as a user-like instruction (the user
    /// speaking or a main agent's pure orchestrator instruction to its own
    /// sub-agent).
    pub fn delivers_as_user(&self) -> bool {
        matches!(self, Self::User | Self::Orchestrator)
    }

    /// The verified peer identity on a peer send, if this is one.
    pub fn peer_sender(&self) -> Option<&PeerIdentity> {
        match self {
            Self::Peer(sender, _) => Some(sender),
            _ => None,
        }
    }

    /// The trust scenario on a peer send, if this is one.
    pub fn peer_kind(&self) -> Option<PeerKind> {
        match self {
            Self::Peer(_, kind) => Some(*kind),
            _ => None,
        }
    }

    /// The provenance history records for a message from here.
    pub fn message_origin(&self) -> MessageOrigin {
        match self {
            Self::User | Self::Orchestrator => MessageOrigin::User,
            Self::Peer(..) => MessageOrigin::Peer,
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
    pub content_type: Option<String>,
    pub peer_attachments: Vec<crate::PeerAttachment>,
}

impl Envelope {
    /// A message from the user — in a pane, or sent by the main agent acting for
    /// them.
    pub fn user(body: Steer) -> Self {
        Self {
            from: Origin::User,
            body,
            content_type: None,
            peer_attachments: Vec::new(),
        }
    }

    /// A harness note for the model (`Origin::System`): delivered into history as
    /// a nudge, not as the user speaking.
    pub fn system(text: impl Into<String>) -> Self {
        Self {
            from: Origin::System,
            body: Steer::plain(text),
            content_type: None,
            peer_attachments: Vec::new(),
        }
    }

    /// A main agent's instructing one of its own sub-agents: delivered as a
    /// user-like instruction from the orchestrator, never as a peer message.
    pub fn orchestrator(body: Steer) -> Self {
        Self {
            from: Origin::Orchestrator,
            body,
            content_type: None,
            peer_attachments: Vec::new(),
        }
    }

    /// A message a verified peer sent, whose provenance is the sender it names.
    /// Defaults to the main↔main peer scenario; use [`Self::peer_with_kind`] for
    /// the others.
    pub fn peer(message: PeerMessage) -> Self {
        Self::peer_with_kind(message, PeerKind::MainToMain)
    }

    /// A same-session sub-agent's verified message to its own main agent.
    pub fn subagent_to_main(message: PeerMessage) -> Self {
        Self::peer_with_kind(message, PeerKind::SubagentToMain)
    }

    /// A same-session sub-agent's verified message to a sibling sub-agent.
    pub fn sibling_peer(message: PeerMessage) -> Self {
        Self::peer_with_kind(message, PeerKind::SiblingToSibling)
    }

    /// A verified peer message carrying an explicit trust scenario.
    pub fn peer_with_kind(message: PeerMessage, kind: PeerKind) -> Self {
        Self {
            from: Origin::Peer(message.sender, kind),
            body: Steer::plain(message.body),
            content_type: Some(message.content_type),
            peer_attachments: message.attachments,
        }
    }

    /// Whether this envelope is a peer session-rename control message
    /// (`CONTENT_TYPE_SESSION_RENAME`).
    pub fn is_session_rename(&self) -> bool {
        self.from.is_peer()
            && self.content_type.as_deref() == Some(crate::messaging::CONTENT_TYPE_SESSION_RENAME)
    }

    /// Whether this envelope is a peer control message handled by the frontend
    /// rather than injected as a model chat turn.
    pub fn is_peer_control(&self) -> bool {
        self.is_session_rename()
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
    /// User input queued behind a command, in submission order: empty, or headed
    /// by a [`Held::Command`]. Nothing here is drained by a turn — the command
    /// has to run first ([`Mailbox::take_due_command`]).
    held: VecDeque<Held>,
    /// The queued and held envelopes' [`Envelope::len_bytes`], kept in step with
    /// both.
    bytes: usize,
    /// No new envelope is admitted; what is queued is still drained.
    closed: bool,
}

impl State {
    /// Envelopes queued or held — what the count bound applies to. A held
    /// command is not a message and does not count.
    fn messages(&self) -> usize {
        self.queue.len()
            + self
                .held
                .iter()
                .filter(|item| matches!(item, Held::Message(_)))
                .count()
    }

    /// Whether `envelope` merges into `last`, then whether it fits: `Ok(merge)`,
    /// or the refusal. Two adjacent user-like envelopes of the same origin merge:
    /// a burst of typed lines is one thought, and so is consecutive orchestrator
    /// instructions to a sub-agent. A peer message's framing must reach the
    /// model as its own message, and a tool report or harness nudge is a
    /// distinct event whose provenance the merge would overwrite with the
    /// previous entry's origin.
    fn admit(&self, envelope: &Envelope, last: Option<&Envelope>) -> Result<bool, SendStatus> {
        if self.closed {
            return Err(SendStatus::Unavailable);
        }
        let merge =
            envelope.from.delivers_as_user() && last.is_some_and(|last| last.from == envelope.from);
        // The count bound is on queued messages, and a merge adds none — so it
        // applies only where the envelope would be pushed.
        if !merge && self.messages() >= MAX_INBOX_MESSAGES {
            return Err(SendStatus::QueueFull);
        }
        let separator = if merge { MERGE_SEPARATOR_BYTES } else { 0 };
        if self.bytes + envelope.len_bytes() + separator > MAX_INBOX_BYTES {
            return Err(SendStatus::QueueFull);
        }
        Ok(merge)
    }

    /// Put `envelope` on the queue, merging it into the queue's last envelope
    /// where the rule says to, or refuse it. `before_visible` runs once it is
    /// admitted, before it is on the queue.
    fn enqueue(&mut self, envelope: Envelope, before_visible: impl FnOnce()) -> SendStatus {
        let merge = match self.admit(&envelope, self.queue.back()) {
            Ok(merge) => merge,
            Err(status) => return status,
        };
        before_visible();
        let incoming = envelope.len_bytes();
        if merge && let Some(last) = self.queue.back_mut() {
            merge_into(last, envelope);
            self.bytes += incoming + MERGE_SEPARATOR_BYTES;
        } else {
            self.queue.push_back(envelope);
            self.bytes += incoming;
        }
        SendStatus::Accepted
    }

    /// Hold `envelope` behind the held command, merging it into the held
    /// message before it where the rule says to, or refuse it.
    fn hold(&mut self, envelope: Envelope) -> SendStatus {
        let last = match self.held.back() {
            Some(Held::Message(last)) => Some(&**last),
            _ => None,
        };
        let merge = match self.admit(&envelope, last) {
            Ok(merge) => merge,
            Err(status) => return status,
        };
        let incoming = envelope.len_bytes();
        if merge && let Some(Held::Message(last)) = self.held.back_mut() {
            merge_into(last, envelope);
            self.bytes += incoming + MERGE_SEPARATOR_BYTES;
        } else {
            self.held.push_back(Held::Message(Box::new(envelope)));
            self.bytes += incoming;
        }
        SendStatus::Accepted
    }
}

/// What a merge adds to the byte budget: a `'\n'` in front of each of the
/// merged envelope's two strings.
const MERGE_SEPARATOR_BYTES: usize = 2;

/// One item queued behind a command in a [`Mailbox`]. A message is boxed: an
/// envelope is many times a command's size.
enum Held {
    Command(crate::QueuedCommand),
    Message(Box<Envelope>),
}

/// Append `envelope`'s text and attachments to `last`, the envelope it merges
/// into. The merged text still refers to the attachments, so they merge too —
/// dropping them would leave the labels in `sent` pointing at images the model
/// never received.
fn merge_into(last: &mut Envelope, envelope: Envelope) {
    last.body.display.push('\n');
    last.body.display.push_str(&envelope.body.display);
    last.body.sent.push('\n');
    last.body.sent.push_str(&envelope.body.sent);
    last.body.attachments.extend(envelope.body.attachments);
}

/// An agent's queue of incoming envelopes — the only place the queueing policy
/// lives: bounds, FIFO order, and the merge rule for adjacent user messages.
///
/// The user's input can also be held behind a queued command
/// ([`crate::InputQueue`]): what is held is in the bounds and in the order, but
/// no receive takes it until the command ahead of it has run, so a turn never
/// drains it. [`Self::len`], [`Self::is_empty`], [`Self::snapshot`] and every
/// receive see the queue alone.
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
    pub fn send(&self, envelope: Envelope) -> SendStatus {
        self.send_with_before(envelope, || {})
    }

    /// Like [`Self::send`], but runs `before_visible` after admission is decided
    /// and while the mailbox lock is still held, before the envelope can be
    /// observed by a receiver. Use it for ordering side effects that must precede
    /// delivery, such as recording an acceptance notice before waking the
    /// consumer; the hook must not call back into this mailbox or take a lock
    /// that another mailbox send could hold while waiting for this one.
    pub fn send_with_before<F: FnOnce()>(
        &self,
        envelope: Envelope,
        before_visible: F,
    ) -> SendStatus {
        let status = self.lock().enqueue(envelope, before_visible);
        if status == SendStatus::Accepted {
            self.notify.notify_one();
        }
        status
    }

    /// Queue `envelope` in submission order: behind a held command when there
    /// is one, so it waits for that command to run; otherwise as [`Self::send`]
    /// does. The same merge rule applies, never across a command.
    ///
    /// One lock decides and sends, so a command held concurrently is either
    /// ahead of the envelope or behind it, never in between.
    pub fn send_in_order(&self, envelope: Envelope) -> SendStatus {
        let mut state = self.lock();
        if !state.held.is_empty() {
            // Held input wakes no receiver: nothing may drain it yet.
            return state.hold(envelope);
        }
        let status = state.enqueue(envelope, || {});
        drop(state);
        if status == SendStatus::Accepted {
            self.notify.notify_one();
        }
        status
    }

    /// Queue `command` behind everything already queued or held. It runs once
    /// what is queued ahead of it has been drained ([`Self::take_due_command`]),
    /// and input sent after it ([`Self::send_in_order`]) waits for it. A held
    /// command directly before it that collapses into it
    /// ([`crate::QueuedCommand::collapses_into`]) is replaced by it, so the
    /// held commands are only those that will run.
    pub fn hold_command(&self, command: crate::QueuedCommand) -> SendStatus {
        let mut state = self.lock();
        if state.closed {
            return SendStatus::Unavailable;
        }
        if let Some(Held::Command(last)) = state.held.back_mut()
            && last.collapses_into(&command)
        {
            *last = command;
        } else {
            state.held.push_back(Held::Command(command));
        }
        SendStatus::Accepted
    }

    /// Take the held command that is due: nothing is queued ahead of it, so it
    /// runs now. The input held behind it, up to the next command, moves onto
    /// the queue, where it waits for the command to finish like anything sent
    /// while it runs.
    ///
    /// `None` while anything is queued (it runs first) or nothing is held.
    pub fn take_due_command(&self) -> Option<crate::QueuedCommand> {
        self.take_due_command_when(|_| true)
    }

    /// Take the held command that is due, as [`Self::take_due_command`] does,
    /// only while `can_run` accepts it. A refused command is left at the head
    /// of the held part unchanged, with the input held behind it still behind
    /// it, and nothing is taken: the caller asks again once the command can
    /// run. A held part that does not start with a command is left alone too.
    ///
    /// `can_run` runs while the mailbox lock is held and must not call back
    /// into this mailbox.
    pub fn take_due_command_when(
        &self,
        can_run: impl Fn(&crate::QueuedCommand) -> bool,
    ) -> Option<crate::QueuedCommand> {
        let mut state = self.lock();
        if !state.queue.is_empty() {
            return None;
        }
        // Peek before popping: a head that is not a command is not ours to
        // take, and popping it to find out would lose the message.
        let accepted = match state.held.front() {
            Some(Held::Command(command)) => can_run(command),
            Some(Held::Message(_)) | None => false,
        };
        if !accepted {
            return None;
        }
        let Some(Held::Command(command)) = state.held.pop_front() else {
            // The head was the command `accepted` was read off, under this lock.
            return None;
        };
        while let Some(Held::Message(_)) = state.held.front() {
            if let Some(Held::Message(envelope)) = state.held.pop_front() {
                state.queue.push_back(*envelope);
            }
        }
        drop(state);
        self.notify.notify_one();
        Some(command)
    }

    /// How many commands are held.
    pub fn held_commands(&self) -> usize {
        self.lock()
            .held
            .iter()
            .filter(|item| matches!(item, Held::Command(_)))
            .count()
    }

    /// Every envelope still waiting, oldest first and cloned: the queue, then
    /// the input held behind a command. What a frontend shows as pending;
    /// [`Self::snapshot`] is the queue alone.
    pub fn waiting(&self) -> Vec<Envelope> {
        let state = self.lock();
        let held = state.held.iter().filter_map(|item| match item {
            Held::Message(envelope) => Some(&**envelope),
            Held::Command(_) => None,
        });
        state.queue.iter().chain(held).cloned().collect()
    }

    /// Take everything waiting: the queue, then the input held behind a
    /// command, oldest first. Held commands are dropped with them.
    pub fn drain_all(&self) -> Vec<Envelope> {
        let mut state = self.lock();
        let mut taken: Vec<Envelope> = state.queue.drain(..).collect();
        taken.extend(state.held.drain(..).filter_map(|item| match item {
            Held::Message(envelope) => Some(*envelope),
            Held::Command(_) => None,
        }));
        state.bytes = 0;
        taken
    }

    /// Take what a cancelled turn removes from the queue while keeping every
    /// special delivery: only [`QueueDisposition::UserInput`] envelopes come
    /// back for the caller to restore or discard, so a system note, peer
    /// message, tool report or orchestrator instruction stays queued in its
    /// original relative order. Kept queue entries stay at the front; kept held
    /// messages move onto the queue's tail, since the held commands ahead of
    /// them are dropped. The byte budget is recomputed from what remains.
    pub fn take_for_cancel(&self) -> CancelDrain {
        let mut state = self.lock();
        let mut user = Vec::new();
        let mut kept = VecDeque::with_capacity(state.queue.len());
        for envelope in std::mem::take(&mut state.queue) {
            match envelope.from.queue_disposition() {
                QueueDisposition::UserInput => user.push(envelope),
                QueueDisposition::Special => kept.push_back(envelope),
            }
        }
        let mut dropped_commands = 0;
        for item in std::mem::take(&mut state.held) {
            match item {
                Held::Command(_) => dropped_commands += 1,
                Held::Message(envelope) => match envelope.from.queue_disposition() {
                    QueueDisposition::UserInput => user.push(*envelope),
                    QueueDisposition::Special => kept.push_back(*envelope),
                },
            }
        }
        let kept_specials = kept.len();
        state.bytes = kept.iter().map(Envelope::len_bytes).sum();
        state.queue = kept;
        CancelDrain {
            user,
            kept_specials,
            dropped_commands,
        }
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
    ///
    /// Input held behind a command is newer than anything on the queue, so it
    /// is searched first. Taking a held message can leave two commands
    /// adjacent; the earlier is then replaced by the later where it collapses
    /// into it, as [`Self::hold_command`] does.
    pub fn take_newest(&self, mut matches: impl FnMut(&Envelope) -> bool) -> Option<Envelope> {
        let mut state = self.lock();
        let held = state.held.iter().rposition(|item| match item {
            Held::Message(envelope) => matches(envelope),
            Held::Command(_) => false,
        });
        let taken = held.and_then(|index| Some((index, state.held.remove(index)?)));
        let envelope = match taken {
            Some((index, Held::Message(envelope))) => {
                // `index` now names the item after the one taken.
                if let Some(before_index) = index.checked_sub(1)
                    && let (Some(Held::Command(before)), Some(Held::Command(after))) =
                        (state.held.get(before_index), state.held.get(index))
                    && before.collapses_into(after)
                {
                    state.held.remove(before_index);
                }
                *envelope
            }
            // `held` only ever indexes a message, so this arm is the queue's.
            _ => {
                let index = state.queue.iter().rposition(matches)?;
                state.queue.remove(index)?
            }
        };
        state.bytes -= envelope.len_bytes();
        Some(envelope)
    }

    /// Remove every queued envelope `matches` and return them, oldest first,
    /// leaving the rest in order. The removed envelopes release their share of
    /// the byte budget.
    pub fn take_all(&self, mut matches: impl FnMut(&Envelope) -> bool) -> Vec<Envelope> {
        let mut state = self.lock();
        let mut taken = Vec::new();
        let mut index = 0;
        while index < state.queue.len() {
            if matches(&state.queue[index]) {
                let envelope = state
                    .queue
                    .remove(index)
                    .expect("the index is inside the queue");
                state.bytes -= envelope.len_bytes();
                taken.push(envelope);
            } else {
                index += 1;
            }
        }
        taken
    }

    /// Remove and return the oldest queued envelope matching `matches`, leaving
    /// the rest in order.
    pub fn take_oldest(&self, mut matches: impl FnMut(&Envelope) -> bool) -> Option<Envelope> {
        let mut state = self.lock();
        let index = state.queue.iter().position(&mut matches)?;
        let envelope = state.queue.remove(index)?;
        state.bytes -= envelope.len_bytes();
        Some(envelope)
    }

    /// The oldest queued non-control peer envelope's sender, trust scenario and
    /// text, without cloning the queue.
    pub fn first_peer(&self) -> Option<(PeerIdentity, PeerKind, String)> {
        self.lock().queue.iter().find_map(|envelope| {
            if envelope.is_peer_control() {
                return None;
            }
            match &envelope.from {
                Origin::Peer(sender, kind) => {
                    Some((sender.clone(), *kind, envelope.body.sent.clone()))
                }
                _ => None,
            }
        })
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
    use hrdr_llm::media::{
        Attachment,
        MediaType,
    };

    use super::*;

    fn peer_identity() -> PeerIdentity {
        PeerIdentity {
            session_id: "session-one".into(),
            session_name: "session one".into(),
            cwd: "/tmp".into(),
            agent: "main".into(),
            machine: None,
            fingerprint: None,
            harness: None,
        }
    }

    fn peer_envelope(text: impl Into<String>) -> Envelope {
        Envelope::peer(PeerMessage {
            sender: peer_identity(),
            body: text.into(),
            content_type: crate::messaging::DEFAULT_CONTENT_TYPE.into(),
            attachments: Vec::new(),
        })
    }

    fn user_envelope(text: impl Into<String>) -> Envelope {
        Envelope::user(Steer::plain(text))
    }

    /// An envelope whose body costs exactly `bytes` against the byte budget.
    fn sized_envelope(from: Origin, bytes: usize) -> Envelope {
        let sent = bytes.div_ceil(2);
        Envelope {
            from,
            body: Steer::new("s".repeat(sent), "d".repeat(bytes - sent)),
            content_type: None,
            peer_attachments: Vec::new(),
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
        assert_eq!(Origin::Orchestrator.message_origin(), MessageOrigin::User);
        assert_eq!(
            Origin::Peer(peer_identity(), PeerKind::MainToMain).message_origin(),
            MessageOrigin::Peer
        );
        assert_eq!(
            Origin::Peer(peer_identity(), PeerKind::SubagentToMain).message_origin(),
            MessageOrigin::Peer
        );
        assert_eq!(
            Origin::Peer(peer_identity(), PeerKind::SiblingToSibling).message_origin(),
            MessageOrigin::Peer
        );
        assert_eq!(Origin::Tool(3).message_origin(), MessageOrigin::Tool);
        assert_eq!(Origin::System.message_origin(), MessageOrigin::Nudge);

        assert!(Origin::Peer(peer_identity(), PeerKind::MainToMain).is_peer());
        assert_eq!(
            Origin::Peer(peer_identity(), PeerKind::MainToMain).peer_sender(),
            Some(&peer_identity())
        );
        assert_eq!(
            Origin::Peer(peer_identity(), PeerKind::SubagentToMain).peer_kind(),
            Some(PeerKind::SubagentToMain)
        );
        assert!(Origin::Orchestrator.delivers_as_user());
        assert!(Origin::User.delivers_as_user());
        assert!(!Origin::Tool(3).delivers_as_user());
        assert!(!Origin::Peer(peer_identity(), PeerKind::MainToMain).delivers_as_user());
        assert!(!Origin::User.is_peer());
        assert!(!Origin::Tool(3).is_peer());
        assert!(!Origin::System.is_peer());
        assert!(Origin::User.peer_sender().is_none());
    }

    #[test]
    fn envelope_constructors_preserve_the_trust_scenario() {
        let message = || PeerMessage {
            sender: peer_identity(),
            body: "hello".into(),
            content_type: crate::messaging::DEFAULT_CONTENT_TYPE.into(),
            attachments: Vec::new(),
        };
        assert_eq!(
            Envelope::orchestrator(Steer::plain("do it")).from,
            Origin::Orchestrator
        );
        assert_eq!(
            Envelope::peer(message()).from,
            Origin::Peer(peer_identity(), PeerKind::MainToMain)
        );
        assert_eq!(
            Envelope::subagent_to_main(message()).from,
            Origin::Peer(peer_identity(), PeerKind::SubagentToMain)
        );
        assert_eq!(
            Envelope::sibling_peer(message()).from,
            Origin::Peer(peer_identity(), PeerKind::SiblingToSibling)
        );
        assert_eq!(
            Envelope::peer_with_kind(message(), PeerKind::SiblingToSibling).from,
            Origin::Peer(peer_identity(), PeerKind::SiblingToSibling)
        );
    }

    #[test]
    fn orchestrator_instructions_merge_with_each_other_but_not_with_user_messages() {
        let mailbox = Mailbox::new();
        assert_eq!(
            mailbox.send(Envelope::orchestrator(Steer::plain("first"))),
            SendStatus::Accepted
        );
        assert_eq!(
            mailbox.send(Envelope::orchestrator(Steer::plain("second"))),
            SendStatus::Accepted
        );
        assert_eq!(
            mailbox.len(),
            1,
            "two adjacent orchestrator instructions are one queued turn"
        );
        assert_eq!(
            mailbox.try_recv().expect("one merged envelope").body.sent,
            "first\nsecond"
        );

        assert_eq!(
            mailbox.send(Envelope::orchestrator(Steer::plain("orchestrator"))),
            SendStatus::Accepted
        );
        assert_eq!(mailbox.send(user_envelope("user")), SendStatus::Accepted);
        assert_eq!(
            mailbox.len(),
            2,
            "an orchestrator instruction and a user message keep their own origins"
        );
        let envelopes = drain(&mailbox);
        assert_eq!(envelopes[0].from, Origin::Orchestrator);
        assert_eq!(envelopes[1].from, Origin::User);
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
            content_type: None,
            peer_attachments: Vec::new(),
        };
        let mailbox = Mailbox::new();
        assert_eq!(mailbox.send(at_bound), SendStatus::Accepted);
        assert_eq!(mailbox.len(), 1);

        let oversize = Envelope {
            from: Origin::User,
            body: Steer::new("s".repeat(half + 1), "d".repeat(half + 1)),
            content_type: None,
            peer_attachments: Vec::new(),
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
            content_type: None,
            peer_attachments: Vec::new(),
        };
        let second = Envelope {
            from: Origin::User,
            body: Steer::plain("second").with_attachments(vec![png(2, "two.png")]),
            content_type: None,
            peer_attachments: Vec::new(),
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
    }

    /// The merge exists to join one user's burst of lines into one turn, so only
    /// two user envelopes merge. A report keeps its own envelope — and so its own
    /// `Origin`, which a merge would overwrite with the back entry's.
    #[test]
    fn only_two_user_envelopes_merge() {
        fn report(id: u64, text: &str) -> Envelope {
            Envelope {
                from: Origin::Tool(id),
                body: Steer::plain(text),
                content_type: None,
                peer_attachments: Vec::new(),
            }
        }

        // Two user messages are one queued turn.
        let mailbox = Mailbox::new();
        assert_eq!(mailbox.send(user_envelope("first")), SendStatus::Accepted);
        assert_eq!(mailbox.send(user_envelope("second")), SendStatus::Accepted);
        assert_eq!(mailbox.len(), 1);
        assert_eq!(
            mailbox.try_recv().expect("one merged envelope").body.sent,
            "first\nsecond"
        );

        // A report after a user message is its own queued context message.
        let mailbox = Mailbox::new();
        assert_eq!(mailbox.send(user_envelope("human")), SendStatus::Accepted);
        assert_eq!(
            mailbox.send(report(7, "a tool report")),
            SendStatus::Accepted
        );
        assert_eq!(
            mailbox.len(),
            2,
            "a tool report must not fold into a user message"
        );
        let envelopes = drain(&mailbox);
        assert_eq!(envelopes[0].from, Origin::User);
        assert_eq!(envelopes[0].body.sent, "human");
        assert_eq!(
            envelopes[1].from,
            Origin::Tool(7),
            "the report keeps its own origin"
        );
        assert_eq!(envelopes[1].body.sent, "a tool report");

        // Two reports stay separate too: each is its own event.
        let mailbox = Mailbox::new();
        assert_eq!(
            mailbox.send(report(1, "first report")),
            SendStatus::Accepted
        );
        assert_eq!(
            mailbox.send(report(2, "second report")),
            SendStatus::Accepted
        );
        assert_eq!(mailbox.len(), 2, "two reports must not merge");
        let envelopes = drain(&mailbox);
        assert_eq!(envelopes[0].from, Origin::Tool(1));
        assert_eq!(envelopes[1].from, Origin::Tool(2));

        // …and a user message after a report does not fold into it either.
        let mailbox = Mailbox::new();
        assert_eq!(mailbox.send(report(3, "a report")), SendStatus::Accepted);
        assert_eq!(mailbox.send(user_envelope("human")), SendStatus::Accepted);
        assert_eq!(
            mailbox.len(),
            2,
            "a user message must not merge into a report"
        );
        assert_eq!(
            mailbox.try_recv().expect("the report").from,
            Origin::Tool(3)
        );
    }

    #[test]
    fn an_envelope_is_queued_with_the_origin_it_came_with() {
        let mailbox = Mailbox::new();
        assert_eq!(
            mailbox.send(peer_envelope("peer one")),
            SendStatus::Accepted
        );
        let delivered = mailbox.try_recv().expect("one envelope");
        assert_eq!(
            delivered.from,
            Origin::Peer(peer_identity(), PeerKind::MainToMain),
            "a peer envelope keeps the sender it named"
        );
        assert_eq!(delivered.body.sent, "peer one");

        assert_eq!(mailbox.send(user_envelope("human")), SendStatus::Accepted);
        let human = mailbox.try_recv().expect("one envelope");
        assert_eq!(
            human.from,
            Origin::User,
            "a human envelope keeps its origin"
        );
    }

    #[test]
    fn a_peer_origin_is_never_merged() {
        let mailbox = Mailbox::new();
        assert_eq!(
            mailbox.send(user_envelope("human one")),
            SendStatus::Accepted
        );
        assert_eq!(
            mailbox.send(peer_envelope("peer one")),
            SendStatus::Accepted
        );
        assert_eq!(
            mailbox.len(),
            2,
            "a peer must not merge into a human message"
        );

        assert_eq!(
            mailbox.send(user_envelope("human two")),
            SendStatus::Accepted
        );
        assert_eq!(
            mailbox.len(),
            3,
            "a human message must not merge into a peer"
        );

        assert_eq!(
            mailbox.send(peer_envelope("peer two")),
            SendStatus::Accepted
        );
        assert_eq!(
            mailbox.len(),
            4,
            "a peer must not merge into a human message"
        );

        assert_eq!(
            mailbox.send(user_envelope("human three")),
            SendStatus::Accepted
        );
        assert_eq!(
            mailbox.len(),
            5,
            "a human message must not merge into a peer"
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
            mailbox.send(sized_envelope(
                Origin::Peer(peer_identity(), PeerKind::MainToMain),
                half
            )),
            SendStatus::Accepted
        );
        assert_eq!(
            mailbox.send(sized_envelope(
                Origin::Peer(peer_identity(), PeerKind::MainToMain),
                half
            )),
            SendStatus::Accepted
        );
        assert_eq!(
            mailbox.send(sized_envelope(
                Origin::Peer(peer_identity(), PeerKind::MainToMain),
                1
            )),
            SendStatus::QueueFull,
            "the second envelope must count against the first"
        );

        mailbox.try_recv().expect("the first envelope");
        assert_eq!(
            mailbox.send(sized_envelope(
                Origin::Peer(peer_identity(), PeerKind::MainToMain),
                1
            )),
            SendStatus::Accepted,
            "try_recv must release the received envelope's bytes"
        );

        // The awaiting receive path keeps the same account.
        let mailbox = Mailbox::new();
        assert_eq!(
            mailbox.send(sized_envelope(
                Origin::Peer(peer_identity(), PeerKind::MainToMain),
                half
            )),
            SendStatus::Accepted
        );
        assert_eq!(
            mailbox.send(sized_envelope(
                Origin::Peer(peer_identity(), PeerKind::MainToMain),
                half
            )),
            SendStatus::Accepted
        );
        assert_eq!(
            mailbox.send(sized_envelope(
                Origin::Peer(peer_identity(), PeerKind::MainToMain),
                1
            )),
            SendStatus::QueueFull
        );
        mailbox.recv().await.expect("the first envelope");
        assert_eq!(
            mailbox.send(sized_envelope(
                Origin::Peer(peer_identity(), PeerKind::MainToMain),
                1
            )),
            SendStatus::Accepted,
            "recv must release the received envelope's bytes"
        );
    }

    #[test]
    fn take_all_takes_only_matching_envelopes_in_order_and_frees_their_bytes() {
        let mailbox = Mailbox::new();
        for envelope in [
            user_envelope("human one"),
            peer_envelope("peer one"),
            user_envelope("human two"),
            peer_envelope("peer two"),
        ] {
            assert_eq!(mailbox.send(envelope), SendStatus::Accepted);
        }
        assert_eq!(mailbox.len(), 4, "the fixtures do not merge");

        let taken = mailbox.take_all(|envelope| envelope.from.is_peer());
        let bodies: Vec<&str> = taken
            .iter()
            .map(|envelope| envelope.body.sent.as_str())
            .collect();
        assert_eq!(bodies, ["peer one", "peer two"], "oldest first");
        let left: Vec<String> = mailbox
            .snapshot()
            .into_iter()
            .map(|envelope| envelope.body.sent)
            .collect();
        assert_eq!(
            left,
            ["human one", "human two"],
            "the rest keep their order"
        );

        // What it removed is available again, byte budget included.
        let mailbox = Mailbox::new();
        let half = MAX_INBOX_BYTES / 2;
        for _ in 0..2 {
            assert_eq!(
                mailbox.send(sized_envelope(
                    Origin::Peer(peer_identity(), PeerKind::MainToMain),
                    half
                )),
                SendStatus::Accepted
            );
        }
        assert_eq!(
            mailbox.send(sized_envelope(
                Origin::Peer(peer_identity(), PeerKind::MainToMain),
                1
            )),
            SendStatus::QueueFull
        );
        assert_eq!(
            mailbox.take_all(|envelope| envelope.from.is_peer()).len(),
            2
        );
        assert_eq!(
            mailbox.send(sized_envelope(
                Origin::Peer(peer_identity(), PeerKind::MainToMain),
                MAX_INBOX_BYTES
            )),
            SendStatus::Accepted,
            "take_all releases the byte budget of what it removed"
        );
    }

    fn tool_envelope(id: u64, text: impl Into<String>) -> Envelope {
        Envelope {
            from: Origin::Tool(id),
            body: Steer::plain(text),
            content_type: None,
            peer_attachments: Vec::new(),
        }
    }

    #[test]
    fn each_origin_maps_to_its_cancel_disposition() {
        assert_eq!(
            Origin::User.queue_disposition(),
            QueueDisposition::UserInput
        );
        assert_eq!(
            Origin::Orchestrator.queue_disposition(),
            QueueDisposition::Special
        );
        assert_eq!(
            Origin::Peer(peer_identity(), PeerKind::MainToMain).queue_disposition(),
            QueueDisposition::Special
        );
        assert_eq!(
            Origin::Tool(3).queue_disposition(),
            QueueDisposition::Special
        );
        assert_eq!(
            Origin::System.queue_disposition(),
            QueueDisposition::Special
        );

        assert!(Origin::User.is_from_user());
        assert!(!Origin::Orchestrator.is_from_user());
        assert!(!Origin::System.is_from_user());
        assert!(!Origin::Tool(3).is_from_user());
        assert!(!Origin::Peer(peer_identity(), PeerKind::MainToMain).is_from_user());
    }

    /// Cancel pops only the user's own input: every other origin — peer
    /// messages, tool reports, harness notes and orchestrator instructions —
    /// stays queued, across both the queue and the held part of the mailbox.
    #[test]
    fn cancel_pops_only_user_input_and_keeps_every_special_origin_queued() {
        let mailbox = Mailbox::new();
        assert_eq!(
            mailbox.send(peer_envelope("peer one")),
            SendStatus::Accepted
        );
        assert_eq!(
            mailbox.send(user_envelope("human one")),
            SendStatus::Accepted
        );
        assert_eq!(
            mailbox.send(Envelope::system("a harness note")),
            SendStatus::Accepted
        );
        assert_eq!(
            mailbox.send(tool_envelope(7, "tool report")),
            SendStatus::Accepted
        );
        assert_eq!(
            mailbox.send(Envelope::orchestrator(Steer::plain("orchestrated"))),
            SendStatus::Accepted
        );
        assert_eq!(
            mailbox.hold_command(crate::QueuedCommand::Compact {
                agent: crate::AgentRef::Main,
                instructions: None,
            }),
            SendStatus::Accepted
        );
        assert_eq!(
            mailbox.send_in_order(user_envelope("human two")),
            SendStatus::Accepted
        );
        assert_eq!(
            mailbox.send_in_order(peer_envelope("peer two")),
            SendStatus::Accepted
        );
        assert_eq!(
            mailbox.send_in_order(Envelope::system("held note")),
            SendStatus::Accepted
        );
        assert_eq!(mailbox.len(), 5, "queue holds the first five envelopes");
        assert_eq!(mailbox.held_commands(), 1);

        let drain = mailbox.take_for_cancel();
        let user: Vec<&str> = drain
            .user
            .iter()
            .map(|envelope| envelope.body.sent.as_str())
            .collect();
        assert_eq!(
            user,
            ["human one", "human two"],
            "only user input comes back, in original order"
        );
        assert_eq!(
            drain.kept_specials, 6,
            "two peers, two harness notes, a tool report and an orchestrator instruction stay queued"
        );
        assert_eq!(drain.dropped_commands, 1, "the held command is dropped");
        assert_eq!(mailbox.held_commands(), 0);
        assert_eq!(mailbox.len(), 6);
        assert_eq!(drain.kept_specials, mailbox.len());

        let kept: Vec<(Origin, String)> = mailbox
            .waiting()
            .into_iter()
            .map(|envelope| (envelope.from, envelope.body.sent))
            .collect();
        assert_eq!(
            kept,
            vec![
                (
                    Origin::Peer(peer_identity(), PeerKind::MainToMain),
                    "peer one".to_string()
                ),
                (Origin::System, "a harness note".to_string()),
                (Origin::Tool(7), "tool report".to_string()),
                (Origin::Orchestrator, "orchestrated".to_string()),
                (
                    Origin::Peer(peer_identity(), PeerKind::MainToMain),
                    "peer two".to_string()
                ),
                (Origin::System, "held note".to_string()),
            ],
            "every special keeps its order; queue entries stay ahead, held ones move to the tail"
        );

        assert_eq!(
            mailbox
                .take_oldest(|_| true)
                .expect("the next turn's opener")
                .body
                .sent,
            "peer one",
            "the oldest kept special opens the next turn"
        );
        assert_eq!(
            mailbox.try_recv().expect("the harness note").from,
            Origin::System
        );
        assert_eq!(
            mailbox.try_recv().expect("the tool report").from,
            Origin::Tool(7)
        );
        assert_eq!(
            mailbox
                .try_recv()
                .expect("the orchestrator instruction")
                .from,
            Origin::Orchestrator
        );
        assert_eq!(
            mailbox
                .try_recv()
                .expect("the promoted held peer")
                .body
                .sent,
            "peer two"
        );
        assert_eq!(
            mailbox.try_recv().expect("the promoted held note").from,
            Origin::System
        );
        assert!(mailbox.try_recv().is_none());
    }

    #[test]
    fn cancel_recomputes_the_byte_budget_for_kept_specials() {
        let half = MAX_INBOX_BYTES / 2;
        let mailbox = Mailbox::new();
        assert_eq!(
            mailbox.send(sized_envelope(
                Origin::Peer(peer_identity(), PeerKind::MainToMain),
                half
            )),
            SendStatus::Accepted
        );
        assert_eq!(
            mailbox.send(sized_envelope(Origin::User, MAX_INBOX_BYTES - half)),
            SendStatus::Accepted
        );
        let drain = mailbox.take_for_cancel();
        assert_eq!(drain.user.len(), 1);
        assert_eq!(drain.kept_specials, 1);

        assert_eq!(
            mailbox.send(sized_envelope(
                Origin::Peer(peer_identity(), PeerKind::MainToMain),
                half
            )),
            SendStatus::Accepted,
            "the cancelled user message released its bytes"
        );
        assert_eq!(
            mailbox.send(sized_envelope(
                Origin::Peer(peer_identity(), PeerKind::MainToMain),
                1
            )),
            SendStatus::QueueFull,
            "the kept special still counts against the byte budget"
        );
    }

    #[test]
    fn first_peer_names_the_oldest_peer_without_removing_it() {
        let mailbox = Mailbox::new();
        assert!(mailbox.first_peer().is_none());
        assert_eq!(mailbox.send(user_envelope("human")), SendStatus::Accepted);
        assert!(
            mailbox.first_peer().is_none(),
            "a human message is not a peer"
        );
        assert_eq!(
            mailbox.send(peer_envelope("from one")),
            SendStatus::Accepted
        );
        assert_eq!(
            mailbox.send(peer_envelope("from two")),
            SendStatus::Accepted
        );

        let (sender, kind, text) = mailbox.first_peer().expect("a peer envelope");
        assert_eq!(sender, peer_identity());
        assert_eq!(kind, PeerKind::MainToMain);
        assert_eq!(text, "from one", "the oldest peer, not the newest");
        assert_eq!(mailbox.len(), 3, "first_peer removes nothing");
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
            mailbox.send(sized_envelope(
                Origin::Peer(peer_identity(), PeerKind::MainToMain),
                1
            )),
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

    /// Only a command is ever taken off the held part: a held message seen
    /// first is left where it is, never popped to find out what it was.
    #[test]
    fn a_held_part_starting_with_a_message_keeps_it_across_a_take() {
        // Nothing public builds this shape — a held part starts with a command
        // — so the state is built here to prove the take cannot lose a message.
        let mailbox = Mailbox {
            state: Mutex::new(State {
                held: VecDeque::from([Held::Message(Box::new(user_envelope("kept")))]),
                ..State::default()
            }),
            notify: Notify::new(),
        };

        assert!(mailbox.take_due_command().is_none(), "nothing is due");
        let waiting: Vec<String> = mailbox
            .waiting()
            .into_iter()
            .map(|envelope| envelope.body.sent)
            .collect();
        assert_eq!(waiting, ["kept"], "the held message is still held");
    }
}
