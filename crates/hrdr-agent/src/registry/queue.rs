//! Input for an agent: the messages waiting on its mailbox, and how a user's
//! prompt is delivered to it.

use super::AgentRegistry;
#[cfg(doc)]
use crate::Mailbox;
use crate::hub::{
    HubQueuedOrigin,
    HubQueuedPrompt,
};
use crate::messaging::SendStatus;
use crate::router::{
    Destination,
    Message,
    Receipt,
    Refused,
};
use crate::seam::{
    CancelDrain,
    QueueDisposition,
};
use crate::{
    Envelope,
    Origin,
};

/// One queued message as the frontend displays it: terminal-safe text and the
/// provenance that says whether it is the user's own input or a special
/// delivery (peer message, tool report, harness note, orchestrator
/// instruction).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingMessage {
    /// Terminal-safe display text (peer provenance included).
    pub text: String,
    /// The queued envelope's provenance.
    pub origin: Origin,
}

impl PendingMessage {
    /// Whether this queued message came from the user.
    pub fn from_user(&self) -> bool {
        self.origin.is_from_user()
    }

    /// Whether this queued message is a special delivery that survives
    /// cancellation.
    pub fn is_special(&self) -> bool {
        matches!(self.origin.queue_disposition(), QueueDisposition::Special)
    }

    /// This prompt's provenance as the hub wire names it.
    pub fn hub_origin(&self) -> HubQueuedOrigin {
        match &self.origin {
            Origin::User => HubQueuedOrigin::User,
            Origin::Orchestrator => HubQueuedOrigin::Orchestrator,
            Origin::Peer(..) => HubQueuedOrigin::Peer,
            Origin::Tool(_) => HubQueuedOrigin::Tool,
            Origin::System => HubQueuedOrigin::System,
        }
    }

    /// This queued prompt as a hub session's status reports it.
    pub fn hub_queued(&self) -> HubQueuedPrompt {
        HubQueuedPrompt {
            text: self.text.clone(),
            origin: self.hub_origin(),
        }
    }
}

/// Queue presentation keeps every queued envelope, preserving peer provenance
/// without exposing terminal controls. A harness note (`/goal <text>`'s,
/// [`Origin::System`]) is a queued special too: it shows as itself.
pub(crate) fn pending_display(envelope: &Envelope) -> PendingMessage {
    let text = match &envelope.from {
        Origin::Peer(sender, kind) => {
            crate::peer::presentation(sender, &envelope.body.display, *kind)
        }
        Origin::User | Origin::Orchestrator | Origin::Tool(_) | Origin::System => {
            envelope.body.display.clone()
        }
    };
    PendingMessage {
        text,
        origin: envelope.from.clone(),
    }
}

/// What happened to a prompt handed to an agent — see [`AgentRegistry::send_prompt`].
#[derive(Debug)]
pub enum PromptDelivery {
    /// The message was queued on the agent's mailbox: a turn in flight takes it
    /// at its next round boundary, and an agent that had finished and is still
    /// retained starts another turn over it with its context intact.
    Delivered,
    /// The message did not reach the agent: it was idle or gone (released,
    /// cancelled, never started), so **nothing was delivered** and no turn was
    /// started.
    Declined,
    /// The agent was live but its mailbox refused the message at one of its
    /// bounds, so **nothing was delivered** and no turn was started.
    QueueFull,
    /// The message is larger than the agent's whole queue budget, so it could
    /// never be delivered — not even to an empty queue. **Nothing was queued.**
    TooLarge,
}

impl AgentRegistry {
    /// Queue a message for agent `key`, to reach it before its next request.
    ///
    /// The queue is the agent's, not a frontend's: what is waiting to be said to an
    /// agent is a fact about that agent. A frontend reads it back with
    /// [`Self::pending`] to show it, and does not keep a copy.
    ///
    /// The merge rule and the bounds both live on the [`Mailbox`], so an envelope
    /// is refused rather than silently dropped when the mailbox is full
    /// ([`SendStatus::QueueFull`]) or when no live entry holds `key`
    /// ([`SendStatus::Unavailable`]): a caller that cannot lose the message must
    /// handle the status.
    pub fn enqueue(&self, key: u64, envelope: Envelope) -> SendStatus {
        self.with(|v| {
            v.iter()
                .find(|e| e.key == key)
                .map_or(SendStatus::Unavailable, |e| e.mailbox.send(envelope))
        })
    }

    /// How many **user** messages are waiting on agent `key`'s queue. Peer,
    /// tool and system deliveries are excluded: the Ctrl+Enter flush delivers
    /// what the user queued and leaves everything else to the normal queue.
    pub fn pending_humans(&self, key: u64) -> usize {
        self.with(|v| {
            v.iter().find(|e| e.key == key).map_or(0, |e| {
                e.mailbox
                    .snapshot()
                    .iter()
                    .filter(|envelope| matches!(envelope.from, Origin::User))
                    .count()
            })
        })
    }

    /// How many peer messages are waiting on the agent's queue.
    pub fn pending_peers(&self, key: u64) -> usize {
        self.with(|v| {
            v.iter().find(|e| e.key == key).map_or(0, |e| {
                e.mailbox
                    .snapshot()
                    .iter()
                    .filter(|envelope| envelope.from.is_peer())
                    .count()
            })
        })
    }

    /// What is still waiting to reach agent `key`, with provenance preserved —
    /// peers attributed and terminal-safe rather than presented as human input.
    /// Input held behind a queued command is included, after the rest
    /// ([`Mailbox::waiting`]).
    pub fn pending_messages(&self, key: u64) -> Vec<PendingMessage> {
        self.with(|v| {
            v.iter().find(|e| e.key == key).map_or_else(Vec::new, |e| {
                e.mailbox.waiting().iter().map(pending_display).collect()
            })
        })
    }

    /// The display text of what is still waiting to reach agent `key`, with
    /// peers attributed and terminal-safe rather than presented as human input.
    /// Input held behind a queued command is included, after the rest
    /// ([`Mailbox::waiting`]).
    pub fn pending(&self, key: u64) -> Vec<String> {
        self.pending_messages(key)
            .into_iter()
            .map(|message| message.text)
            .collect()
    }

    /// Take the message at the head of agent `key`'s queue, provenance and all.
    pub fn take_pending(&self, key: u64) -> Option<Envelope> {
        self.with(|v| {
            v.iter()
                .find(|e| e.key == key)
                .and_then(|e| e.mailbox.try_recv())
        })
    }

    /// Take the newest user message for editing, leaving every peer, tool and
    /// system envelope queued. Unlike [`Self::take_pending`], this skips
    /// anything that is not the user's rather than converting an agent's words
    /// or a report into a human draft.
    pub fn take_newest_human_pending(&self, key: u64) -> Option<Envelope> {
        self.with(|v| {
            v.iter().find(|e| e.key == key).and_then(|e| {
                e.mailbox
                    .take_newest(|envelope| matches!(envelope.from, Origin::User))
            })
        })
    }

    /// Atomically take all queued messages, retaining provenance for the caller
    /// to distinguish user drafts from peer, tool and system deliveries. Input
    /// held behind a queued command comes last, and the queued commands are
    /// dropped ([`Mailbox::drain_all`]).
    pub fn drain_pending(&self, key: u64) -> Vec<Envelope> {
        self.with(|v| {
            v.iter()
                .find(|e| e.key == key)
                .map(|e| e.mailbox.drain_all())
                .unwrap_or_default()
        })
    }

    /// Take what a cancelled turn removes from agent `key`'s queue while keeping
    /// special deliveries (peer messages, tool reports, harness notes,
    /// orchestrator instructions) queued for the next turn
    /// ([`Mailbox::take_for_cancel`]).
    pub fn take_pending_for_cancel(&self, key: u64) -> CancelDrain {
        self.with(|v| {
            v.iter()
                .find(|e| e.key == key)
                .map(|e| e.mailbox.take_for_cancel())
                .unwrap_or_default()
        })
    }

    /// Drop everything queued for agent `key`, returning how many were discarded
    /// (a cancelled turn must not leak them into the next one).
    pub fn clear_pending(&self, key: u64) -> usize {
        self.drain_pending(key).len()
    }

    /// Send a user prompt to sub-agent `key`.
    ///
    /// **Every message a sub-agent receives comes through here** — the user's,
    /// typed into its pane, and the main agent's `session_message`, which is a message
    /// from the user in lieu of the user. The whole decision is the router's
    /// (`MessageRouter::send`), not a frontend's or a tool's, because it is
    /// the same rule for any agent, driven by anything; this addresses the
    /// agent by its registry key and answers the router's outcome as a
    /// [`PromptDelivery`].
    ///
    /// The envelope is a prompt — [`Envelope::user`] or
    /// [`Envelope::orchestrator`] — and takes the router's owner-prompt rule,
    /// addressed by the agent id the key names. Only its `from` and `body`
    /// travel: a prompt carries no content type and no peer attachments, so an
    /// envelope with either is a peer delivery, not a prompt, and is declined.
    /// Any row no agent id names (in practice the view-only restored run) has
    /// no agent to run a turn over it and is declined too; a key with no row at
    /// all is a released sub-agent (`None`).
    ///
    /// * a turn is **in flight** → the prompt is *steering*. It goes into the very
    ///   queue that agent's `run` is draining, so the model reads it before its next
    ///   request. Identical to steering the main agent.
    /// * the agent is **finished but retained** — its report delivered or still
    ///   owed, its own task still waiting inside the configured sub-agent
    ///   retention window (`retention_subagent_purge_after`) counted from the
    ///   settle → the prompt is `Delivered` too: it lands on that agent's queue and
    ///   the waiting task runs it as another turn **on the same agent**, with its
    ///   context intact, waking over the marker [`Self::continue_or_finish`]
    ///   installed.
    /// * the agent is **released** — expired, cancelled, never started — the prompt
    ///   is **refused** ([`PromptDelivery::Declined`]) and nothing is queued.
    /// * the message alone is **larger than the whole queue** — refused
    ///   ([`PromptDelivery::TooLarge`]), because no amount of draining will fit it.
    /// * its **mailbox is full** — the prompt is refused
    ///   ([`PromptDelivery::QueueFull`]) and nothing is queued.
    ///
    /// A run restored from a saved session is refused here too: it is registered
    /// idle and has no `Agent` to run, which is what keeps a restore view-only
    /// until a rebuilt scope gives it one.
    ///
    /// `None` when the sub-agent has already been released (finished, delivered and
    /// pruned), so a caller can say so rather than swallow the prompt.
    pub fn send_prompt(&self, key: u64, envelope: Envelope) -> Option<PromptDelivery> {
        // A prompt is `Envelope::user` or `Envelope::orchestrator`, neither of
        // which sets a content type or carries peer attachments; nothing here
        // would send them, so an envelope that has them is refused rather than
        // silently stripped.
        if envelope.content_type.is_some() || !envelope.peer_attachments.is_empty() {
            return Some(PromptDelivery::Declined);
        }
        let router = self.router();
        let delivery = match router.agent_id_for_key(key) {
            Some(id) => router.send(
                Destination::Agent(id),
                Message::new(envelope.from, envelope.body),
            ),
            // A row no agent id names — in practice the view-only restored run —
            // has no agent to steer: `Retired`, as for a run that is no longer
            // retained.
            None if self.with(|v| v.iter().any(|e| e.key == key)) => Err(Refused::Retired),
            None => return None,
        };
        match delivery.map(Receipt::delivered) {
            Err(Refused::Unregistered) => None,
            Err(Refused::TooLarge) => Some(PromptDelivery::TooLarge),
            Err(_) => Some(PromptDelivery::Declined),
            Ok(SendStatus::Accepted) => Some(PromptDelivery::Delivered),
            Ok(SendStatus::QueueFull) => Some(PromptDelivery::QueueFull),
            // Anything else means nothing was delivered.
            Ok(_) => Some(PromptDelivery::Declined),
        }
    }
}
