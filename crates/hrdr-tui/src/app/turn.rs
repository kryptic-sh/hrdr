//! Launching turns: ordinary, hidden, for due queued input and for background
//! results; the turn's stats line and the terminal-lost flag.

use super::*;

impl App {
    /// True exactly once after a turn caught a tool panic: the terminal driver
    /// must re-enter the alt screen before its next frame. Clears the flag.
    pub(crate) fn take_terminal_lost(&self) -> bool {
        self.terminal_lost.swap(false, Ordering::AcqRel)
    }

    /// Bookkeeping shared by a turn this app launched and one the attached
    /// session host launched for it.
    pub(super) fn session_turn_started(&mut self) {
        self.note_idle_nudge_activity();
        self.note_turn_started();
        self.cancel_armed = false;
        self.deliver_user_shell_results();
        self.file_watch.begin_turn();
        self.mark_turn_in_progress();
        self.notify_hub_turn_start();
    }

    /// Launch a turn directly on the registry for paths that still own their
    /// turn start (queued input, background delivery, compaction follow-ups).
    pub(super) fn launch_direct_turn(&mut self) {
        self.note_idle_nudge_activity();
        self.note_turn_started();
        // An Esc armed against the *previous* turn must not carry over and kill
        // this one on a single press.
        self.cancel_armed = false;
        // A turn can start before the idle pass runs (a queued message, Enter
        // right after the command ended): its request carries the output too.
        self.deliver_user_shell_results();
        // Keep last_usage so the status-bar context size persists between turns;
        // it's refreshed when this turn's Usage event arrives.
        let tx = self.tx.clone();
        // The coalescing sink is shared by the two hooks below: one feeds it, the
        // other flushes what it still holds once the turn is over.
        let sink = Arc::new(std::sync::Mutex::new(EventSender::new(tx.clone())));
        let terminal_lost = self.terminal_lost.clone();
        let on_event = {
            let sink = Arc::clone(&sink);
            move |ev| {
                sink.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .send(ev)
            }
        };
        // The turn belongs to the registry: it starts the clock, runs the agent,
        // guards against a panicking tool, records every event on the agent's own
        // entry, and marks it idle again on every exit — including cancellation.
        // This frontend only says how to surface it.
        self.turn_handle =
            self.registry
                .start_turn(hrdr_agent::MAIN_KEY, on_event, move |outcome| async move {
                    if outcome.panicked {
                        // The panic hook already left the alt screen and dropped raw
                        // mode; tell the driver to restore before it draws again.
                        terminal_lost.store(true, Ordering::Release);
                    }
                    // Flush anything the coalescing sink still holds (a stall that
                    // outlived the turn) before signalling completion, so no tool/state
                    // event is lost and `Done` never overtakes them.
                    let queued = sink
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .take_backlog();
                    for msg in queued {
                        if tx.send(msg).await.is_err() {
                            return;
                        }
                    }
                    let _ = tx.send(TurnMsg::Done(outcome)).await;
                });
        self.compaction_turn = None;
        if self.turn_handle.is_none() {
            // The session's agent is registered before any input can reach here, so
            // this is unreachable in practice — but a silently dropped turn would
            // look like a hang, so say so. The launch failed, so only sync the
            // registration (never emit `TurnStart` for a turn that never started).
            self.clear_turn_in_progress();
            self.system("no agent to run this turn on".to_string());
            self.sync_hub_registration();
        } else {
            self.file_watch.begin_turn();
            self.mark_turn_in_progress();
            self.notify_hub_turn_start();
        }
    }

    /// Launch a turn against the model. Any opener is drained from the agent's steering
    /// queue by `run` itself (queued by [`Self::send_main_ex`]); an opener-less call
    /// exists to hand the agent something already in its history (a landed
    /// background result). The user message is shown by folding the
    /// `Steered` event `run` emits — not by pushing an entry here — so a normal
    /// message and a steering message reach the transcript the same way.
    pub(super) fn launch_turn(&mut self) {
        if self.main_session.is_some() && tokio::runtime::Handle::try_current().is_ok() {
            if self.session_turn_active() {
                return;
            }
            if !self.running()
                && let Some(session) = &mut self.main_session
            {
                session.turn_active = true;
                session.turn_generation = None;
            }
            if let Some(result) = self.try_launch_main() {
                self.finish_session_launch(result);
                return;
            }
            if self.enqueue_session_launch() {
                return;
            }
            if let Some(session) = &mut self.main_session {
                session.turn_active = false;
                session.turn_generation = None;
            }
        }
        self.launch_direct_turn();
    }

    /// Finish an in-process `launch_main`: `Ok(Some(generation))` becomes the
    /// active host turn; `Ok(None)` means the agent is busy and the queued input
    /// waits for `run_due_input`; only a missing agent reports the old no-agent
    /// error.
    pub(super) fn finish_session_launch(
        &mut self,
        result: Result<Option<u64>, hrdr_agent::SessionError>,
    ) {
        match result {
            Ok(Some(generation)) => {
                self.mark_session_turn_started_if_unsettled(generation);
            }
            Ok(None) => {
                self.clear_session_turn_if_idle();
            }
            Err(error) => {
                self.clear_session_turn_if_idle();
                if matches!(error, hrdr_agent::SessionError::Unknown) {
                    self.clear_turn_in_progress();
                    self.system("no agent to run this turn on".to_string());
                    self.sync_hub_registration();
                }
            }
        }
    }

    /// Launch a turn whose opener enters the model's history but is NOT shown in
    /// the transcript (`/init`). The prompt is pushed as a user note, then an
    /// opener-less turn runs against it — so the model acts on the instruction
    /// without it appearing as something the user typed. The queue-driven opener
    /// path is deliberately not used: it emits `Steered`, which the frontend would
    /// fold into a visible user entry.
    pub(super) fn launch_hidden(&mut self, prompt: String) {
        self.forget_failed_turns();
        // Before the prompt, so the model reads the output, then the instruction.
        self.deliver_user_shell_results();
        self.push_hidden_note(prompt);
        self.launch_turn();
    }

    fn push_hidden_note(&mut self, prompt: String) {
        // A conversation-scoped note: queued behind a busy lock it lands only if
        // this conversation is still current when the lock is taken — a resume
        // or `/new` drops it — and a turn's own lock acquisition applies it
        // before the request, so the note precedes the opener-less turn's call.
        self.agent
            .mutate_conversation(move |a| a.push_user_note(prompt));
    }

    /// Run whatever the session's input queue says is due now that a turn, a
    /// compaction or a model switch has ended
    /// ([`hrdr_agent::InputQueue::take_due`]): a turn for
    /// the messages still queued — `run` drains the head as its opener and emits
    /// `Steered`, which the frontend folds into the user entry — or a queued
    /// `/compact`, alone, once the messages queued before it have had theirs.
    /// Nothing while the agent, or this frontend's own task slot, is busy.
    ///
    /// A `!command` runs detached, but only one at a time: one due while another
    /// still runs keeps its place on the queue, and the idle pass asks again
    /// when that one ends ([`Self::maybe_deliver_background`]).
    ///
    /// A queued `/compact` refused when it comes due (its pane's agent was
    /// released since) says so and starts nothing, and sends no `TurnMsg`, so
    /// nothing would ask again: the queue is asked again at once, and the
    /// messages it released get their turn.
    pub(super) fn run_due_input(&mut self) {
        if self.turn_handle.is_some() {
            return;
        }
        loop {
            let shell_running = self.user_command_running();
            let due = self
                .registry
                .input_queue(hrdr_agent::MAIN_KEY)
                .take_due_when(|command| {
                    !(shell_running && matches!(command, hrdr_agent::QueuedCommand::Shell { .. }))
                });
            let Some(due) = due else {
                return;
            };
            let started = match due {
                hrdr_agent::Due::Turn => {
                    self.launch_turn();
                    true
                }
                hrdr_agent::Due::Command(hrdr_agent::QueuedCommand::Compact {
                    agent,
                    instructions,
                }) => match self.registry.key_for_agent_ref(&agent) {
                    Some(key) => self.spawn_compaction_for(hrdr_app::PaneId(key), instructions),
                    // The agent it named was released since it was queued: nothing
                    // to summarize, so say so, and no `TurnMsg` will settle it —
                    // ask the queue again (the loop below) for what it released.
                    None => {
                        self.system(super::panes::RELEASED_AGENT_NOTICE);
                        false
                    }
                },
                hrdr_agent::Due::Command(hrdr_agent::QueuedCommand::Shell { command, .. }) => {
                    self.run_queued_shell(&command);
                    // A detached command holds the agent for nothing, so let the
                    // loop run on: what the queue released behind it is due now.
                    false
                }
            };
            if started {
                return;
            }
        }
    }

    /// Format the final stats line for the just-finished turn, if it produced
    /// any output.
    pub(super) fn turn_stats(&self) -> Option<String> {
        let turn = self.registry.turn(hrdr_agent::MAIN_KEY)?;
        turn.started?;
        hrdr_app::turn_stats_line(hrdr_app::TurnStatsLine {
            // The model's working time, excluding the tool calls it waited on.
            elapsed_secs: turn.infer_elapsed().as_secs_f64(),
            // The slice of it that was actual generation — what the rate is over.
            gen_secs: turn.decode_elapsed().as_secs_f64(),
            ttft_secs: turn.ttft(),
            out_tokens: turn.out_tokens(),
            tok_per_sec: turn.tok_per_sec(),
            usage: self.state().usage.last(),
            cached_tokens: turn.last_cached_tokens,
            reasoning_tokens: turn.last_reasoning_tokens,
            // Decided at the turn's end: a later `/verbose` toggle must not rewrite it.
            verbose: self.verbose,
        })
    }

    /// Deliver what finished while the session was busy, then wake the model
    /// for what is owed to it.
    ///
    /// Runs from the main loop whenever the session goes idle. A user's
    /// `!command` ([`Self::deliver_user_shell_results`]) is delivered here
    /// without a turn: its output stands in the transcript and rides along with
    /// the next message. Only a report owed to the *model* (a detached
    /// sub-agent or a model-started background command) launches a turn —
    /// [`Agent::run`] folds those into the conversation before each request, so
    /// an empty turn is enough to deliver them. A CANCELLED entry
    /// (`task_cancel`) never wakes anyone — the turn it would spawn has nothing
    /// to deliver.
    ///
    /// Only fires when this agent is idle: a running turn already drains reports at
    /// its next request, and a compaction is about to. A command that ends during a
    /// turn is therefore delivered when that turn is over. During a sub-agent's
    /// compaction this agent is idle, so output shows, but a report waits: the turn
    /// for it would take the one slot.
    pub(crate) fn maybe_deliver_background(&mut self) {
        // A flush in progress holds the queue for the turn it is about to start.
        // A call that finishes inside that window (a waited-out tool does land
        // exactly there) must not launch a turn of its own and take it.
        if self.flush_in_flight {
            return;
        }
        // Also while the turn's `Done` is not handled yet, which comes back here.
        if self.turn_unsettled() || self.compacting() {
            return;
        }
        if self.deliver_user_shell_results() {
            self.autosave();
        }
        // A note queued behind a held agent lock missed the delivery's save.
        if self.user_shell_save_owed && self.agent.try_lock().is_some() {
            self.user_shell_save_owed = false;
            self.autosave();
        }
        // The user's `!command` slot follows its entry: it clears once the
        // command's fate is settled — delivered above, cancelled, or gone from
        // the registry — so an undelivered result stays reachable by
        // `cancel_user_shell` until it has landed.
        let slot_settled = self.user_shell.as_ref().is_some_and(|shell| {
            self.background_tasks
                .lock()
                .map(|tasks| {
                    !tasks
                        .iter()
                        .any(|t| t.id == shell.bg_id && !t.delivered && !t.cancelled)
                })
                // A poisoned lock leaves the slot alone rather than dropping a
                // result's cancel handle on a guess.
                .unwrap_or(false)
        });
        if slot_settled {
            self.user_shell = None;
            self.cancel_armed = false;
        }
        // A user command's row is excluded as well as delivered above: it is
        // not a report that wakes the model.
        let ready = self
            .background_tasks
            .lock()
            .map(|v| v.iter().any(hrdr_tools::report_owed_to_model))
            .unwrap_or(false);
        // A sub-agent's compaction leaves this agent idle, but has the one slot.
        if ready && self.turn_handle.is_none() {
            self.launch_turn();
        }
        // A queued `!command` could not start while the one ahead of it still
        // ran: with none running now, the queue may reach it.
        if self.queued_commands() > 0 && !self.user_command_running() {
            self.run_due_input();
        }
    }

    /// Start what an idle agent owes: a turn for a report, for a peer's message, for
    /// a failed turn that is due (after those two, since a turn they start is a try
    /// as well), or for the nudge about background work that never delivers.
    pub(crate) fn start_due_turns(&mut self, now: Instant) {
        // A detached sub-agent that finished while the agent was idle wakes it,
        // so its result reaches the model without waiting for the user to type.
        self.maybe_deliver_background();
        // Keep this session's peer registration current, and wake (or queue
        // behind the running turn) the next message another session sent.
        self.sync_messaging();
        self.maybe_deliver_peer();
        self.maybe_retry_turn_at(now);
        self.maybe_idle_nudge_at(now);
    }

    /// Start the inference clock from a test, without spawning a real turn.
    #[cfg(test)]
    pub(crate) fn resume_inference_for_test(&mut self) {
        self.registry.begin_turn(hrdr_agent::MAIN_KEY);
    }
}
