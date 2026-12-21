//! The session's message router: the one place an in-session message is
//! checked, delivered and woken for.
//!
//! A sender names the receiving agent by its [`AgentId`]; the router resolves
//! it to that agent's [`crate::Mailbox`] and applies the delivery policy once
//! — the peer message body rules, the recipient's registration, the view-only
//! and retired refusals, sibling `peer_access`, the `PeerRelayed` notice and
//! the idle wake — so no send path keeps its own copy. Queueing itself
//! (bounds, order, the merge rule) stays the mailbox's.
//!
//! The in-process routing table is the [`AgentRegistry`]'s entry list: an agent
//! is addressable exactly while it has an entry, so no second map of mailboxes
//! has to be kept in step with every place an entry is added or dropped.
//!
//! Only this session's agents are routed here, and the in-session entry point
//! takes an [`AgentId`] rather than an `Address`: "this session" is a kind of
//! destination, not a session id a peer could also claim.

use std::sync::Arc;

use crate::messaging::{MAX_MESSAGE_BYTES, SendStatus};
use crate::registry::{flush_transcript_events, record_event_on_entry};
use crate::{AgentEntry, AgentId, AgentRegistry, Envelope, Origin, PeerIdentity, PeerKind};

/// The `session_id` stamped on a same-session sender's [`PeerIdentity`]. A
/// display label only: nothing routes by it.
const SAME_SESSION: &str = "same-session";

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
    /// No agent in this session answers to the recipient's id.
    Unregistered,
    /// The recipient is a view-only restored run, which has no agent to read
    /// the message.
    ViewOnly,
    /// The recipient is a finished run with no turn left waiting for a
    /// message.
    Retired,
}

/// Delivers messages between the agents of one session. Borrowed from the
/// registry it routes over ([`AgentRegistry::router`]).
pub struct Router<'a> {
    live: &'a AgentRegistry,
}

impl AgentRegistry {
    /// The router over this session's agents.
    pub(crate) fn router(&self) -> Router<'_> {
        Router { live: self }
    }
}

impl Router<'_> {
    /// The verified identity a message from sub-agent `from_key` carries,
    /// stamped from its registry entry and never from anything the sender
    /// supplied.
    pub fn sender(&self, from_key: u64) -> Result<PeerIdentity, Refused> {
        self.live.with(|entries| {
            let from = entries
                .iter()
                .find(|e| e.key == from_key)
                .ok_or(Refused::SenderUnregistered)?;
            if from.owns_session() || from.is_view_only_restored() {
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
    /// `PeerRelayed` notice on the session's own agent before the recipient can
    /// see it. Once the mailbox accepts it, an idle recipient is woken: a
    /// retained sub-agent through its waiting turn, the session's own agent
    /// through [`AgentRegistry::main_wake`].
    ///
    /// `Ok` carries the mailbox's own answer (`Accepted` or `QueueFull`, or
    /// `Unavailable` once it is closed).
    pub fn deliver(&self, to: AgentId, envelope: Envelope) -> Result<SendStatus, Refused> {
        let relayed = match &envelope.from {
            Origin::Peer(sender, kind) => {
                if envelope.body.sent.trim().is_empty() {
                    return Err(Refused::EmptyBody);
                }
                if envelope.body.sent.len() > MAX_MESSAGE_BYTES {
                    return Err(Refused::OverLimit);
                }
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
            let mailbox = Arc::clone(&entries[target].mailbox);
            // The notice is recorded after the mailbox admits the envelope but
            // before a receiver can take it, so the recipient's `PeerDelivered`
            // can never land ahead of the `PeerRelayed` it answers.
            let status = mailbox.send_with_before(envelope, || {
                if let (Some(event), Some(main)) = (&relayed, main) {
                    transcript = record_event_on_entry(&mut entries[main], event);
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
        if let Some((ts, to_write)) = transcript {
            flush_transcript_events(&ts, &to_write);
        }
        if status == SendStatus::Accepted && to == AgentId::Main {
            self.live.main_wake().notify_one();
        }
        Ok(status)
    }
}

/// Whether a message to sub-agent `e` can still be acted on, and what to wake
/// once it is queued.
///
/// A running agent takes it before its next request (nothing to wake). A
/// finished run whose own task is still waiting — retained with an agent
/// behind it — runs it as another turn once its `linger` is notified. Any
/// other finished run has nothing left to read it: [`Refused::Retired`].
pub(crate) fn steerable(e: &AgentEntry) -> Result<Option<Arc<tokio::sync::Notify>>, Refused> {
    if e.running {
        return Ok(None);
    }
    match (&e.retention.linger, &e.agent) {
        (Some(linger), Some(_)) => Ok(Some(Arc::clone(linger))),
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
        .position(|e| addressed(e) && !e.is_view_only_restored())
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
                && !e.is_view_only_restored()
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

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::registry::TurnEnd;
    use crate::registry::tests::entry;
    use crate::{AgentConfig, MAIN_KEY, Mailbox, Steer};

    /// A session with its own agent on `main_mailbox` and two live sub-agents:
    /// key 1 (`task#10`, holding `peer_access`) and key 2 (`task#20`).
    fn session(main_mailbox: &Arc<Mailbox>) -> AgentRegistry {
        let live = AgentRegistry::new();
        live.register_session(
            Arc::new(tokio::sync::Mutex::new(
                crate::Agent::new(AgentConfig::default()).unwrap(),
            )),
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
                    transcript_dir: "/tmp/sub".into(),
                    transcript_stem: "000-restored".into(),
                    ..Default::default()
                },
                Vec::new(),
                crate::AgentUsage::default(),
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
            live.router().deliver(
                AgentId::Task(30),
                Envelope::sibling_peer(crate::PeerMessage {
                    sender,
                    body: "still there?".into(),
                    content_type: crate::messaging::DEFAULT_CONTENT_TYPE.into(),
                    attachments: Vec::new(),
                }),
            ),
            Err(Refused::ViewOnly)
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
                    transcript_dir: "/tmp/sub".into(),
                    transcript_stem: "000-restored".into(),
                    ..Default::default()
                },
                Vec::new(),
                crate::AgentUsage::default(),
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
}
