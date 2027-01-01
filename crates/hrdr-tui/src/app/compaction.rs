//! Compaction: `/compact` now or queued, and the idle pass before the prompt
//! cache expires.

use super::*;

impl App {
    /// Run a compaction pass on the background task, reporting via `TurnMsg`.
    /// Behind a sub-agent's, which leaves the session's agent idle, it is queued:
    /// there is one slot. A pass that lost it could not be stopped, nor say how it
    /// ended if the next is on the same pane.
    pub(super) fn spawn_compaction(&mut self, instructions: Option<String>) {
        if self.turn_handle_is_compaction() {
            self.queue_compaction(instructions);
            return;
        }
        let pane = self.panes.active();
        // Refused with a notice when the pane has no agent; nothing else to do.
        let _ = self.spawn_compaction_for(pane, instructions);
    }

    /// The queued-`/compact` entry point: queue the request (and the pane it
    /// was made on) on the session's input queue, in order with the messages
    /// around it, and announce it. [`Self::run_due_input`] runs it once what
    /// was queued before it has had its turn; messages sent after it wait for
    /// it. Deliberately NOT a steer — a steer reaches the model mid-turn; a
    /// compaction must wait for the turn to finish so the summary sees the
    /// whole conversation.
    ///
    /// Refused on a pane with no agent behind it (a run restored from a saved
    /// session, or one released while being read): there is no conversation to
    /// summarize, and queueing it would run the pass on the wrong agent later.
    pub(super) fn queue_compaction(&mut self, instructions: Option<String>) {
        let pane = self.panes.active();
        if self.agent_for(pane).is_none() {
            let notice = self.no_agent_notice_for(pane);
            self.system(notice);
            return;
        }
        // The queued command names its agent by durable identity. A pane whose
        // agent has none — a non-main run that never got a transcript stem — is
        // nothing the queue can hand back to a frontend later.
        let Some(agent) = self.registry.agent_ref(pane.key()) else {
            self.system("there is no agent to send to — that /compact was not queued".to_string());
            return;
        };
        let command = hrdr_agent::QueuedCommand::Compact {
            agent,
            instructions,
        };
        let current = if self.turn_handle_is_compaction() {
            "compaction"
        } else {
            "turn"
        };
        let notice = match self
            .registry
            .input_queue(hrdr_agent::MAIN_KEY)
            .queue_command(command)
        {
            Ok(()) => format!("compact queued — runs after the current {current} ends"),
            Err(_) => "there is no agent to send to — that /compact was not queued".to_string(),
        };
        self.system(notice);
    }

    /// How many commands wait on the session's input queue.
    pub(crate) fn queued_commands(&self) -> usize {
        self.registry
            .input_queue(hrdr_agent::MAIN_KEY)
            .queued_commands()
    }

    /// Run a compaction pass on the background task for a specific pane,
    /// reporting via `TurnMsg`. Whether it started: a refused pass sends no
    /// `TurnMsg`, so nothing will settle after it.
    ///
    /// Refused when the pane has no agent behind it: a run restored from a saved
    /// session is view-only history. The registry is checked *before*
    /// `begin_turn`, so a refused pass records no turn (and no events) against a
    /// row it never ran.
    #[must_use]
    pub(super) fn spawn_compaction_for(
        &mut self,
        id: hrdr_app::PaneId,
        instructions: Option<String>,
    ) -> bool {
        // Compaction acts on the conversation you are looking at. `run_compaction`
        // takes any agent — a sub-agent's history fills a context window like any
        // other, and it is the agent's own to manage.
        // Summarizing is the model working: its own clock, no tools — on the agent
        // doing the work, so the pane that shows busy is the one being summarized.
        // Keyed to main regardless, this said a sub-agent's `/compact` was the main
        // conversation working.
        let Some(agent) = self.agent_for(id) else {
            let notice = self.no_agent_notice_for(id);
            self.system(notice);
            return false;
        };
        let generation = self.registry.begin_turn(id.key());
        let agent_generation = self.agent_generation;
        let tx = self.tx.clone();
        // Compaction's model calls are recorded on the agent's own registry
        // entry, exactly as a turn's are (see `AgentRegistry::start_turn`) —
        // that entry is what every pane is rebuilt from each frame, so the
        // counters pick them up without this task touching pane state. Before
        // this they were recorded nowhere: their cost reached the session total
        // and their tokens reached nothing.
        let live = self.registry.clone();
        let handle = tokio::spawn(async move {
            let mut answered = false;
            let result = hrdr_app::run_compaction(agent, instructions, &mut |ev| {
                answered |= matches!(ev, AgentEvent::Usage { .. });
                live.record(id.key(), &ev);
            })
            .await;
            let _ = tx
                .send(TurnMsg::Compacted {
                    agent_generation,
                    pane: id,
                    generation,
                    answered,
                    result,
                })
                .await;
        });
        self.turn_handle = Some(handle);
        self.compaction_turn = Some((id, generation));
        self.sync_hub_registration();
        true
    }

    /// On an idle tick, compact while the session's prompt cache is still warm.
    /// Cheap when not due: the agent decides under a `try_lock`, and only a
    /// `true` answer spawns a summarization.
    pub(crate) fn maybe_compact_expiring_cache(&mut self) {
        // Idle only: no turn, no compaction in flight, and no `/compact` queued
        // behind one — a manual compaction is the user's call on the same
        // conversation, so the idle trigger must not get there first.
        if self.running()
            || self.compacting()
            || self.turn_handle.is_some()
            || self.queued_commands() > 0
            // It would send the whole history to a provider that just failed.
            || self.waits_for_provider()
        {
            return;
        }
        let due = self
            .agent
            .try_lock()
            .map(|agent| agent.cache_expiry_compaction_due())
            .unwrap_or(false);
        if due {
            self.spawn_cache_expiry_compaction();
        }
    }

    /// Run [`Agent::maybe_compact_expiring_cache`] on the session's agent in the
    /// background, so the idle UI keeps drawing while it summarizes.
    fn spawn_cache_expiry_compaction(&mut self) {
        let generation = self.registry.begin_turn(hrdr_agent::MAIN_KEY);
        let agent = self.agent.clone();
        let tx = self.tx.clone();
        let live = self.registry.clone();
        let handle = tokio::spawn(async move {
            let mut agent = agent.lock().await;
            let mut on_event = |ev| {
                live.record(hrdr_agent::MAIN_KEY, ev);
            };
            let report = agent.maybe_compact_expiring_cache(&mut on_event).await;
            drop(agent);
            let _ = tx
                .send(TurnMsg::CacheExpiryCompacted { generation, report })
                .await;
        });
        self.turn_handle = Some(handle);
        self.compaction_turn = Some((hrdr_app::PaneId::MAIN, generation));
        self.sync_hub_registration();
    }
}
