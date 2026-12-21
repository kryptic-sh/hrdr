//! The user's ordered input to an agent, and the one rule for when it runs.
//!
//! The queue itself is the agent's [`Mailbox`](crate::Mailbox): it already
//! holds envelopes in order, bounds them, merges adjacent user messages, and
//! is drained by `Agent::run` — the head as a turn's opener, the rest before
//! each later request. What a frontend used to decide on its own is *when* the
//! head runs, and that is a fact about the agent's state, so it is decided
//! here: an idle agent starts a turn, a busy one (a turn in flight, or its
//! context being compacted) takes the message at its next round boundary.

use crate::messaging::SendStatus;
use crate::seam::MAX_INBOX_BYTES;
use crate::{AgentRegistry, Envelope, Steer};

/// What [`InputQueue::submit`] says to do with a message it has taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admitted {
    /// The agent was idle: start a turn, which drains this message as its
    /// opener.
    StartTurn,
    /// The agent is busy. The message reaches the model before its next request
    /// — after the current tool round — or, when the turn or compaction ends
    /// without another round, opens the next turn
    /// ([`InputQueue::starts_turn_after_settle`]).
    Waiting,
}

/// Why [`InputQueue::submit`] did not take a message. Nothing was queued.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputRefused {
    /// No live agent holds the key, or its mailbox is closed.
    Unavailable,
    /// The mailbox is at one of its bounds; once the agent drains it, there is
    /// room again.
    QueueFull,
    /// The message alone costs more than the whole queue budget
    /// ([`MAX_INBOX_BYTES`]), so no drain can make room for it. `bytes` is
    /// its cost, counted as [`Envelope::len_bytes`] counts it.
    TooLarge { bytes: usize },
}

/// One agent's input queue, as seen through the registry that owns its
/// mailbox and its run state. Got from [`AgentRegistry::input_queue`].
pub struct InputQueue<'a> {
    registry: &'a AgentRegistry,
    key: u64,
}

impl AgentRegistry {
    /// The input queue of agent `key`.
    pub fn input_queue(&self, key: u64) -> InputQueue<'_> {
        InputQueue {
            registry: self,
            key,
        }
    }
}

impl InputQueue<'_> {
    /// Queue a message from the user, and say whether it starts a turn.
    ///
    /// The busy check and the send happen under the registry's lock, so the
    /// answer describes the state the message was queued into. Busy is the
    /// agent's own state, a turn or a compaction in flight; a frontend's handle
    /// on a task whose end it has not handled yet (the TUI's `turn_handle`,
    /// which its peer wake also counts) is invisible here.
    pub fn submit(&self, message: Steer) -> Result<Admitted, InputRefused> {
        let envelope = Envelope::user(message);
        let bytes = envelope.len_bytes();
        if bytes > MAX_INBOX_BYTES {
            return Err(InputRefused::TooLarge { bytes });
        }
        self.registry.with(|entries| {
            let entry = entries
                .iter()
                .find(|e| e.key == self.key)
                .ok_or(InputRefused::Unavailable)?;
            let busy = entry.running || entry.compacting;
            match entry.mailbox.send(envelope) {
                SendStatus::Accepted if busy => Ok(Admitted::Waiting),
                SendStatus::Accepted => Ok(Admitted::StartTurn),
                SendStatus::QueueFull => Err(InputRefused::QueueFull),
                // A mailbox answers nothing else but `Unavailable`, once closed.
                _ => Err(InputRefused::Unavailable),
            }
        })
    }

    /// Whether a turn is due now: the agent is neither running nor compacting,
    /// and something is still queued for it.
    ///
    /// Asked once a turn or a compaction has ended. A turn that ends without
    /// another round (the model answered instead of calling a tool) leaves what
    /// arrived during its last request undrained, and nothing drains a mailbox
    /// while the context is being compacted. Anything queued, a peer message
    /// included, gets the turn it was waiting for.
    pub fn starts_turn_after_settle(&self) -> bool {
        self.registry.with(|entries| {
            entries
                .iter()
                .find(|e| e.key == self.key)
                .is_some_and(|e| !e.running && !e.compacting && !e.mailbox.is_empty())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::tests::entry;
    use crate::{MAIN_KEY, Origin, PeerIdentity, PeerMessage};

    /// A registry holding just the session's own agent, idle.
    fn idle_main() -> AgentRegistry {
        let live = AgentRegistry::new();
        let mut main = entry(MAIN_KEY);
        main.running = false;
        live.with(|v| v.push(main));
        live
    }

    fn queued(live: &AgentRegistry) -> Vec<(Origin, String)> {
        live.with(|v| v[0].mailbox.snapshot())
            .into_iter()
            .map(|e| (e.from, e.body.sent))
            .collect()
    }

    fn peer(body: &str) -> Envelope {
        Envelope::peer(PeerMessage {
            sender: PeerIdentity {
                session_id: "peer-session".to_string(),
                session_name: "review".to_string(),
                cwd: "repo".to_string(),
                agent: "reviewer".to_string(),
                machine: None,
                fingerprint: None,
                harness: None,
            },
            body: body.to_string(),
            content_type: crate::messaging::DEFAULT_CONTENT_TYPE.to_string(),
            attachments: Vec::new(),
        })
    }

    #[test]
    fn a_message_to_an_idle_agent_starts_a_turn() {
        let live = idle_main();
        assert_eq!(
            live.input_queue(MAIN_KEY).submit(Steer::plain("hello")),
            Ok(Admitted::StartTurn)
        );
        assert_eq!(queued(&live), vec![(Origin::User, "hello".to_string())]);
    }

    #[test]
    fn a_message_to_a_running_or_compacting_agent_waits() {
        let live = idle_main();
        live.begin_turn(MAIN_KEY);
        assert_eq!(
            live.input_queue(MAIN_KEY).submit(Steer::plain("mid-turn")),
            Ok(Admitted::Waiting)
        );
        live.end_turn(MAIN_KEY);
        live.update(MAIN_KEY, |e| e.compacting = true);
        assert_eq!(
            live.input_queue(MAIN_KEY)
                .submit(Steer::plain("mid-compaction")),
            Ok(Admitted::Waiting)
        );
    }

    #[test]
    fn adjacent_messages_merge_into_one_queued_turn_with_their_attachments() {
        let live = idle_main();
        live.begin_turn(MAIN_KEY);
        let queue = live.input_queue(MAIN_KEY);
        let image = hrdr_llm::media::Attachment::new(
            b"\x89PNG\r\n\x1a\n\0\0\0\0".to_vec(),
            hrdr_llm::media::MediaType::Png,
            "shot.png",
        )
        .unwrap();
        let second = Steer::plain("second").with_attachments(vec![image.clone()]);
        assert_eq!(queue.submit(Steer::plain("first")), Ok(Admitted::Waiting));
        assert_eq!(queue.submit(second), Ok(Admitted::Waiting));
        let pending = live.with(|v| v[0].mailbox.snapshot());
        assert_eq!(pending.len(), 1, "one turn's worth: {pending:?}");
        assert_eq!(pending[0].body.sent, "first\nsecond");
        assert_eq!(pending[0].body.display, "first\nsecond");
        assert_eq!(pending[0].body.attachments, vec![image]);
    }

    #[test]
    fn messages_keep_submission_order_and_never_merge_across_a_peer() {
        let live = idle_main();
        live.begin_turn(MAIN_KEY);
        let queue = live.input_queue(MAIN_KEY);
        queue.submit(Steer::plain("one")).unwrap();
        assert_eq!(
            live.enqueue(MAIN_KEY, peer("from a peer")),
            SendStatus::Accepted
        );
        queue.submit(Steer::plain("two")).unwrap();
        let sent: Vec<String> = queued(&live).into_iter().map(|(_, s)| s).collect();
        assert_eq!(sent, vec!["one", "from a peer", "two"]);
    }

    #[test]
    fn a_refused_message_is_reported_and_leaves_the_queue_alone() {
        let live = AgentRegistry::new();
        assert_eq!(
            live.input_queue(MAIN_KEY)
                .submit(Steer::plain("nobody home")),
            Err(InputRefused::Unavailable)
        );

        let live = idle_main();
        for i in 0..crate::seam::MAX_INBOX_MESSAGES {
            assert_eq!(
                live.enqueue(MAIN_KEY, peer(&format!("peer {i}"))),
                SendStatus::Accepted
            );
        }
        assert_eq!(
            live.input_queue(MAIN_KEY)
                .submit(Steer::plain("one too many")),
            Err(InputRefused::QueueFull)
        );
        assert_eq!(
            live.with(|v| v[0].mailbox.len()),
            crate::seam::MAX_INBOX_MESSAGES
        );
    }

    #[test]
    fn a_message_over_the_whole_budget_is_too_large_even_on_an_empty_queue() {
        let live = idle_main();
        let huge = "x".repeat(MAX_INBOX_BYTES);
        assert_eq!(
            live.input_queue(MAIN_KEY).submit(Steer::plain(huge)),
            Err(InputRefused::TooLarge {
                bytes: 2 * MAX_INBOX_BYTES
            }),
            "counted as sent plus display, not as a full queue"
        );
        assert!(live.with(|v| v[0].mailbox.is_empty()), "nothing was queued");
        let fits = "x".repeat(MAX_INBOX_BYTES / 2);
        assert_eq!(
            live.input_queue(MAIN_KEY).submit(Steer::plain(fits)),
            Ok(Admitted::StartTurn),
            "a message that exactly fills the budget is taken"
        );
    }

    #[test]
    fn a_settled_agent_starts_a_turn_only_for_what_is_still_queued() {
        let live = idle_main();
        let queue = live.input_queue(MAIN_KEY);
        assert!(!queue.starts_turn_after_settle(), "nothing is waiting");
        live.begin_turn(MAIN_KEY);
        queue.submit(Steer::plain("late")).unwrap();
        live.end_turn(MAIN_KEY);
        assert!(
            queue.starts_turn_after_settle(),
            "the late message opens a turn"
        );
        live.begin_turn(MAIN_KEY);
        assert!(
            !queue.starts_turn_after_settle(),
            "not while a turn is running"
        );
        live.end_turn(MAIN_KEY);
        live.update(MAIN_KEY, |e| e.compacting = true);
        assert!(
            !queue.starts_turn_after_settle(),
            "nor while the context is being compacted"
        );
        assert!(
            !AgentRegistry::new()
                .input_queue(MAIN_KEY)
                .starts_turn_after_settle(),
            "an unregistered agent has nothing to start"
        );
    }
}
