//! The user's ordered input to an agent, and the one rule for when it runs.
//!
//! The queue itself is the agent's [`Mailbox`](crate::Mailbox): it already
//! holds envelopes in order, bounds them, merges adjacent user messages, and
//! is drained by `Agent::run` — the head as a turn's opener, the rest before
//! each later request. What a frontend used to decide on its own is *when* the
//! head runs, and that is a fact about the agent's state, so it is decided
//! here: an idle agent starts a turn, a busy one (a turn in flight, or its
//! context being compacted) takes the message at its next round boundary.
//!
//! A command the user queues ([`QueuedCommand`]) is not something a turn may
//! drain, so the mailbox holds it apart, in order: messages queued before it
//! drain as usual, and messages after it are held behind it until it has run.
//! Once the agent settles, [`InputQueue::take_due`] says what runs next — a
//! turn for what is queued, or the command, alone.

use crate::messaging::SendStatus;
use crate::seam::MAX_INBOX_BYTES;
use crate::{
    AgentRef,
    AgentRegistry,
    Envelope,
    Steer,
};

/// When a slash command runs relative to the work in flight: at once, or after
/// it, in submission order.
///
/// Every registered command carries one of these beside its definition
/// (`SLASH_COMMANDS` in `hrdr-app`, checked by a test that walks the registry).
/// The rule is the owner's (2026-12-18): a command that interacts with the
/// model or the transcript goes through the input queue like a message; one
/// that acts on settings or the frontend itself runs immediately.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandTiming {
    /// Acts on a setting or the frontend itself: runs at once, busy or not.
    Instant,
    /// Interacts with the model or the transcript: goes through the input queue
    /// and runs in submission order once the work ahead of it has finished
    /// ([`crate::QueuedCommand`]).
    Queued,
}

/// What [`InputQueue::submit`] says to do with a message it has taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admitted {
    /// The agent was idle: start a turn, which drains this message as its
    /// opener.
    StartTurn,
    /// The agent is busy. The message reaches the model before its next request
    /// — after the current tool round — or, when the turn or compaction ends
    /// without another round, opens the next turn ([`InputQueue::take_due`]).
    /// Behind a queued command it waits for that command to run first.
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

/// A command queued on a busy agent, run in submission order against the
/// messages around it ([`InputQueue::queue_command`]). Every variant names the
/// agent it is for by its durable identity, [`AgentRef`]; for `/compact` that is
/// the agent on screen when it was typed, which need not be the queue's own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueuedCommand {
    /// `/compact`: summarize `agent`'s context, the summary steered by
    /// `instructions`. The TUI queues every busy `/compact` on the session
    /// agent's queue, so a sub-agent's waits behind the session's turn, and
    /// messages to the session sent after it wait for that compaction.
    Compact {
        agent: AgentRef,
        instructions: Option<String>,
    },
    /// A `!command` / `:!command` shell escape typed while the session's agent
    /// was busy: it waits behind what was submitted before it instead of running
    /// detached at once, and the frontend runs it when it comes due. `command`
    /// is the command line with its escape prefix already stripped. `agent` is
    /// the session's ([`AgentRef::Main`]): a `!command` runs in the session's
    /// shell rather than an agent's, and the frontend reads no agent from it.
    Shell { agent: AgentRef, command: String },
}

impl QueuedCommand {
    /// Whether this command, queued directly before `later` with nothing in
    /// between, is replaced by it ([`InputQueue::queue_command`]). Two
    /// `/compact`s of one agent in a row would summarize the same conversation
    /// twice, so only the later runs, with its own instructions — the last word
    /// on what the summary should keep. Anything else queued twice is two
    /// deliberate acts, so nothing else collapses.
    pub fn collapses_into(&self, later: &Self) -> bool {
        match (self, later) {
            (Self::Compact { agent, .. }, Self::Compact { agent: next, .. }) => agent == next,
            (Self::Compact { .. } | Self::Shell { .. }, _) => false,
        }
    }
}

/// What runs next once the agent has settled ([`InputQueue::take_due`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Due {
    /// Messages are queued: start a turn, which drains them.
    Turn,
    /// A queued command, taken off the queue: the caller runs it.
    Command(QueuedCommand),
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
    /// which its peer wake also counts) is invisible here. A message queued
    /// behind a command never starts a turn: the command runs first.
    pub fn submit(&self, message: Steer) -> Result<Admitted, InputRefused> {
        self.admit(Envelope::user(message))
    }

    /// Queue a harness note for the model — `/goal <text>`'s "The user set the
    /// goal" — and say whether it starts a turn. It takes the same way as a
    /// message ([`Self::submit`]): an idle agent opens a turn with it, a busy one
    /// takes it at its next round boundary. It reaches history as a nudge
    /// ([`Envelope::system`]), never merges with the user's messages, and is not
    /// theirs to take back.
    pub fn submit_note(&self, text: impl Into<String>) -> Result<Admitted, InputRefused> {
        self.admit(Envelope::system(text))
    }

    /// Queue `envelope` in submission order and say whether it starts a turn.
    fn admit(&self, envelope: Envelope) -> Result<Admitted, InputRefused> {
        let bytes = envelope.len_bytes();
        if bytes > MAX_INBOX_BYTES {
            return Err(InputRefused::TooLarge { bytes });
        }
        self.registry.with(|entries| {
            let entry = entries
                .iter()
                .find(|e| e.key == self.key)
                .ok_or(InputRefused::Unavailable)?;
            let waits = entry.running || entry.compacting || entry.mailbox.held_commands() > 0;
            match entry.mailbox.send_in_order(envelope) {
                SendStatus::Accepted if waits => Ok(Admitted::Waiting),
                SendStatus::Accepted => Ok(Admitted::StartTurn),
                SendStatus::QueueFull => Err(InputRefused::QueueFull),
                // A mailbox answers nothing else but `Unavailable`, once closed.
                _ => Err(InputRefused::Unavailable),
            }
        })
    }

    /// Queue a command behind everything already queued, for a busy agent: it
    /// runs when [`Self::take_due`] hands it back, and messages submitted after
    /// it wait for it. It replaces a command queued directly before it that
    /// collapses into it ([`QueuedCommand::collapses_into`]). Refused only as
    /// [`InputRefused::Unavailable`].
    pub fn queue_command(&self, command: QueuedCommand) -> Result<(), InputRefused> {
        self.registry.with(|entries| {
            let entry = entries
                .iter()
                .find(|e| e.key == self.key)
                .ok_or(InputRefused::Unavailable)?;
            match entry.mailbox.hold_command(command) {
                SendStatus::Accepted => Ok(()),
                _ => Err(InputRefused::Unavailable),
            }
        })
    }

    /// How many commands are queued and not yet run.
    pub fn queued_commands(&self) -> usize {
        self.registry.with(|entries| {
            entries
                .iter()
                .find(|e| e.key == self.key)
                .map_or(0, |e| e.mailbox.held_commands())
        })
    }

    /// What is due now that the agent has settled: `None` while it is running
    /// or compacting, or when nothing is queued.
    ///
    /// Asked once a turn or a compaction has ended. A turn that ends without
    /// another round (the model answered instead of calling a tool) leaves what
    /// arrived during its last request undrained, and nothing drains a mailbox
    /// while the context is being compacted. Anything queued, a peer message
    /// included, gets the turn it was waiting for ([`Due::Turn`]). Only with
    /// nothing queued does a held command run: it is taken off the queue
    /// ([`Due::Command`]), and the messages held behind it are queued to follow
    /// it.
    pub fn take_due(&self) -> Option<Due> {
        self.take_due_when(|_| true)
    }

    /// [`Self::take_due`], leaving a due command `can_run` refuses on the queue:
    /// it keeps its place at the head, with the messages held behind it still
    /// behind it, and `None` comes back, so the caller asks again once the
    /// command can run. `can_run` never decides about a message.
    ///
    /// `can_run` runs while the registry lock and the agent's mailbox lock are
    /// held, so it must not touch the registry.
    pub fn take_due_when(&self, can_run: impl Fn(&QueuedCommand) -> bool) -> Option<Due> {
        self.registry.with(|entries| {
            let entry = entries.iter().find(|e| e.key == self.key)?;
            if entry.running || entry.compacting {
                return None;
            }
            if !entry.mailbox.is_empty() {
                return Some(Due::Turn);
            }
            entry
                .mailbox
                .take_due_command_when(can_run)
                .map(Due::Command)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::tests::entry;
    use crate::{
        MAIN_KEY,
        Origin,
        PeerIdentity,
        PeerMessage,
    };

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
                session_name: "reviewer".to_string(),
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

    /// A harness note goes the way a message does — a turn takes it from the
    /// queue — and it is listed among the queued specials, never merging with
    /// the user's messages.
    #[test]
    fn a_pending_note_is_listed_as_a_special_and_never_merges() {
        let live = idle_main();
        live.begin_turn(MAIN_KEY);
        let queue = live.input_queue(MAIN_KEY);
        queue.submit(Steer::plain("typed")).unwrap();
        assert_eq!(
            queue.submit_note("The user set the goal: ship"),
            Ok(Admitted::Waiting)
        );
        assert_eq!(
            queued(&live),
            vec![
                (Origin::User, "typed".to_string()),
                (Origin::System, "The user set the goal: ship".to_string()),
            ],
            "on the queue, unmerged"
        );
        assert_eq!(
            live.pending(MAIN_KEY),
            vec![
                "typed".to_string(),
                "The user set the goal: ship".to_string()
            ]
        );
        let pending = live.pending_messages(MAIN_KEY);
        assert!(pending[0].from_user());
        assert_eq!(pending[1].origin, Origin::System);
        assert!(pending[1].is_special());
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
        assert_eq!(queue.take_due(), None, "nothing is waiting");
        live.begin_turn(MAIN_KEY);
        queue.submit(Steer::plain("late")).unwrap();
        live.end_turn(MAIN_KEY);
        assert_eq!(
            queue.take_due(),
            Some(Due::Turn),
            "the late message opens a turn"
        );
        live.begin_turn(MAIN_KEY);
        assert_eq!(queue.take_due(), None, "not while a turn is running");
        live.end_turn(MAIN_KEY);
        live.update(MAIN_KEY, |e| e.compacting = true);
        assert_eq!(
            queue.take_due(),
            None,
            "nor while the context is being compacted"
        );
        assert_eq!(
            AgentRegistry::new().input_queue(MAIN_KEY).take_due(),
            None,
            "an unregistered agent has nothing to start"
        );
    }

    fn compact(instructions: &str) -> QueuedCommand {
        QueuedCommand::Compact {
            agent: AgentRef::Main,
            instructions: Some(instructions.to_string()),
        }
    }

    /// What a turn started now would drain, oldest first.
    fn drainable(live: &AgentRegistry) -> Vec<String> {
        queued(live).into_iter().map(|(_, sent)| sent).collect()
    }

    /// Scenario (b): `/compact` queued during a turn, then more messages. The
    /// messages before it drain as usual; the ones after it are held, so the
    /// running turn never takes them; once the earlier messages have had their
    /// turn, the compaction runs alone and the held messages follow it.
    #[test]
    fn messages_after_a_queued_compact_wait_for_it() {
        let live = idle_main();
        let queue = live.input_queue(MAIN_KEY);
        live.begin_turn(MAIN_KEY);
        queue.submit(Steer::plain("before")).unwrap();
        queue.queue_command(compact("keep paths")).unwrap();
        assert_eq!(queue.submit(Steer::plain("after")), Ok(Admitted::Waiting));
        assert_eq!(
            queue.submit(Steer::plain("and more")),
            Ok(Admitted::Waiting)
        );
        assert_eq!(
            drainable(&live),
            vec!["before"],
            "only what came before the command is the turn's to drain"
        );
        assert_eq!(
            live.pending(MAIN_KEY),
            vec!["before", "after\nand more"],
            "the held messages still show as pending, merged, after the rest"
        );

        live.end_turn(MAIN_KEY);
        assert_eq!(
            queue.take_due(),
            Some(Due::Turn),
            "the message queued before the command runs first"
        );
        live.begin_turn(MAIN_KEY);
        assert_eq!(live.take_pending(MAIN_KEY).unwrap().body.sent, "before");
        live.end_turn(MAIN_KEY);

        assert_eq!(
            queue.take_due(),
            Some(Due::Command(compact("keep paths"))),
            "then the compaction, alone"
        );
        assert_eq!(queue.queued_commands(), 0, "it left the queue to run");
        assert_eq!(
            drainable(&live),
            vec!["after\nand more"],
            "the held messages now follow it, merged as one turn"
        );
        live.update(MAIN_KEY, |e| e.compacting = true);
        assert_eq!(queue.take_due(), None, "they wait while it runs");
        live.update(MAIN_KEY, |e| e.compacting = false);
        assert_eq!(queue.take_due(), Some(Due::Turn), "and run when it ends");
    }

    /// Scenario (a): a message sent while a compaction runs is sent after it
    /// finishes, and never merges into what was queued before the command.
    #[test]
    fn a_message_sent_while_a_compaction_runs_follows_it() {
        let live = idle_main();
        let queue = live.input_queue(MAIN_KEY);
        live.update(MAIN_KEY, |e| e.compacting = true);
        assert_eq!(
            queue.submit(Steer::plain("mid-compaction")),
            Ok(Admitted::Waiting)
        );
        assert_eq!(queue.take_due(), None, "not while the compaction runs");
        live.update(MAIN_KEY, |e| e.compacting = false);
        assert_eq!(queue.take_due(), Some(Due::Turn));
        assert_eq!(drainable(&live), vec!["mid-compaction"]);
    }

    /// Two `/compact`s with nothing between them run once, with the later
    /// one's instructions; a message between them makes each its own pass, in
    /// order.
    #[test]
    fn adjacent_compacts_collapse_into_the_later_one() {
        let live = idle_main();
        let queue = live.input_queue(MAIN_KEY);
        live.begin_turn(MAIN_KEY);
        queue.queue_command(compact("first")).unwrap();
        queue.queue_command(compact("second")).unwrap();
        assert_eq!(queue.queued_commands(), 1, "the second replaced the first");
        live.end_turn(MAIN_KEY);
        assert_eq!(queue.take_due(), Some(Due::Command(compact("second"))));
        assert_eq!(queue.take_due(), None, "the first did not run as well");

        live.begin_turn(MAIN_KEY);
        queue.queue_command(compact("one")).unwrap();
        queue.submit(Steer::plain("between")).unwrap();
        queue.queue_command(compact("two")).unwrap();
        live.end_turn(MAIN_KEY);
        assert_eq!(queue.take_due(), Some(Due::Command(compact("one"))));
        assert_eq!(queue.take_due(), Some(Due::Turn), "the message between");
        live.take_pending(MAIN_KEY).unwrap();
        assert_eq!(queue.take_due(), Some(Due::Command(compact("two"))));
        assert_eq!(queue.take_due(), None);
    }

    /// Taking back the only message between two `/compact`s of one agent
    /// leaves them adjacent, so they collapse as if typed back to back.
    #[test]
    fn taking_back_the_message_between_two_compacts_collapses_them() {
        let live = idle_main();
        let queue = live.input_queue(MAIN_KEY);
        live.begin_turn(MAIN_KEY);
        queue.queue_command(compact("one")).unwrap();
        queue.submit(Steer::plain("between")).unwrap();
        queue.queue_command(compact("two")).unwrap();
        assert_eq!(queue.queued_commands(), 2);
        assert_eq!(
            live.take_newest_human_pending(MAIN_KEY).unwrap().body.sent,
            "between"
        );
        assert_eq!(queue.queued_commands(), 1, "the later replaced the earlier");
        live.end_turn(MAIN_KEY);
        assert_eq!(queue.take_due(), Some(Due::Command(compact("two"))));
        assert_eq!(queue.take_due(), None);
    }

    /// Compactions of different agents are different work: neither absorbs the
    /// other.
    #[test]
    fn compacts_of_different_agents_both_run() {
        let live = idle_main();
        let queue = live.input_queue(MAIN_KEY);
        live.begin_turn(MAIN_KEY);
        let sub = QueuedCommand::Compact {
            agent: AgentRef::Sub(crate::SubagentId::new("007-explore")),
            instructions: None,
        };
        queue.queue_command(sub.clone()).unwrap();
        queue.queue_command(compact("main")).unwrap();
        live.end_turn(MAIN_KEY);
        assert_eq!(queue.take_due(), Some(Due::Command(sub)));
        assert_eq!(queue.take_due(), Some(Due::Command(compact("main"))));
    }

    /// A shell escape queued twice runs twice: only two `/compact`s of one
    /// agent collapse, because only they would do the same work twice.
    #[test]
    fn queued_shell_escapes_never_collapse_and_keep_their_place() {
        let live = idle_main();
        let queue = live.input_queue(MAIN_KEY);
        live.begin_turn(MAIN_KEY);
        let shell = |command: &str| QueuedCommand::Shell {
            agent: AgentRef::Main,
            command: command.to_string(),
        };
        queue.queue_command(shell("git status")).unwrap();
        queue.queue_command(shell("git status")).unwrap();
        assert_eq!(queue.queued_commands(), 2, "the second did not replace it");
        queue.submit(Steer::plain("after the escapes")).unwrap();
        live.end_turn(MAIN_KEY);
        assert_eq!(queue.take_due(), Some(Due::Command(shell("git status"))));
        assert_eq!(queue.take_due(), Some(Due::Command(shell("git status"))));
        assert_eq!(
            queue.take_due(),
            Some(Due::Turn),
            "the message held behind them follows"
        );
    }

    /// A command the caller cannot run yet keeps its place at the head of the
    /// held part, with the messages held behind it still behind it, and runs
    /// when the caller can run it.
    #[test]
    fn a_command_that_cannot_run_yet_keeps_its_place_on_the_queue() {
        let live = idle_main();
        let queue = live.input_queue(MAIN_KEY);
        live.begin_turn(MAIN_KEY);
        let shell = |command: &str| QueuedCommand::Shell {
            agent: AgentRef::Main,
            command: command.to_string(),
        };
        queue.queue_command(shell("make")).unwrap();
        queue.submit(Steer::plain("after the escape")).unwrap();
        live.end_turn(MAIN_KEY);

        assert_eq!(
            queue.take_due_when(|_| false),
            None,
            "nothing is handed back while the command cannot run"
        );
        assert_eq!(queue.queued_commands(), 1, "the command is still queued");
        assert!(
            drainable(&live).is_empty(),
            "and the message held behind it waits with it"
        );
        assert_eq!(
            queue.take_due_when(|_| true),
            Some(Due::Command(shell("make"))),
            "it kept its place at the head"
        );
        assert_eq!(
            queue.take_due(),
            Some(Due::Turn),
            "then the message follows"
        );
        assert_eq!(drainable(&live), vec!["after the escape"]);
    }

    /// Taking the newest message back reaches past the command, and a cancel's
    /// drain hands back the held messages in order while dropping the command.
    #[test]
    fn held_messages_are_taken_back_and_drained_in_order() {
        let live = idle_main();
        let queue = live.input_queue(MAIN_KEY);
        live.begin_turn(MAIN_KEY);
        queue.submit(Steer::plain("one")).unwrap();
        queue.queue_command(compact("c")).unwrap();
        queue.submit(Steer::plain("two")).unwrap();
        assert_eq!(
            live.take_newest_human_pending(MAIN_KEY).unwrap().body.sent,
            "two",
            "the held message is the newest"
        );
        queue.submit(Steer::plain("three")).unwrap();
        let drained: Vec<String> = live
            .drain_pending(MAIN_KEY)
            .into_iter()
            .map(|e| e.body.sent)
            .collect();
        assert_eq!(drained, vec!["one", "three"]);
        assert_eq!(queue.queued_commands(), 0, "the command went with them");
        live.end_turn(MAIN_KEY);
        assert_eq!(queue.take_due(), None);
    }

    /// Held messages count against the mailbox's bounds like queued ones.
    #[test]
    fn held_messages_count_against_the_bounds() {
        let live = idle_main();
        let queue = live.input_queue(MAIN_KEY);
        live.begin_turn(MAIN_KEY);
        for i in 0..crate::seam::MAX_INBOX_MESSAGES - 1 {
            assert_eq!(
                live.enqueue(MAIN_KEY, peer(&format!("peer {i}"))),
                SendStatus::Accepted
            );
        }
        queue.queue_command(compact("c")).unwrap();
        assert_eq!(
            queue.submit(Steer::plain("the last that fits")),
            Ok(Admitted::Waiting)
        );
        // Another command, so the next message cannot merge into the last.
        queue.queue_command(compact("d")).unwrap();
        assert_eq!(
            queue.submit(Steer::plain("one too many")),
            Err(InputRefused::QueueFull),
            "the held message took the last place"
        );
        let fill = "x".repeat(MAX_INBOX_BYTES / 2);
        let live = idle_main();
        let queue = live.input_queue(MAIN_KEY);
        live.begin_turn(MAIN_KEY);
        queue.queue_command(compact("c")).unwrap();
        assert_eq!(queue.submit(Steer::plain(fill)), Ok(Admitted::Waiting));
        assert_eq!(
            queue.submit(Steer::plain("over budget")),
            Err(InputRefused::QueueFull)
        );
    }
}
