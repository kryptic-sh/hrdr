//! Stopping work: cancelling a turn, Ctrl+Enter's interrupt-and-flush, and
//! quitting.

use super::*;
use tokio::sync::oneshot;

/// Why a tool call an interrupt killed never returned — the end its block
/// settles with (`AgentRegistry::end_open_tools`).
const INTERRUPTED_CALL_REASON: &str = "interrupted";

/// A cancellation still to be reaped before the final save or relaunch: the
/// aborted local turn task or the host FIFO worker's cancel completion.
pub(super) enum ReapHandle {
    Turn(JoinHandle<()>),
    HostCancel(oneshot::Receiver<()>),
}

impl ReapHandle {
    async fn wait(self) {
        match self {
            Self::Turn(handle) => {
                let _ = handle.await;
            }
            Self::HostCancel(done) => {
                let _ = done.await;
            }
        }
    }
}

impl App {
    /// Interrupt whatever [`Self::in_flight`] reports, or else let go of a failed turn
    /// that waits, and say whether there was anything to stop. The one cancel path
    /// behind both Esc and Ctrl+C.
    pub(super) fn cancel_in_flight(&mut self) -> bool {
        if self.running() {
            self.cancel_turn();
        } else if self.user_command_running() {
            self.cancel_user_shell();
        } else {
            return self.stop_turn_retry();
        }
        true
    }

    /// Abort the in-flight agent task, returning queued human input to the
    /// composer and visibly discarding peers. Returns the number of peer
    /// messages removed from the mailbox. Cancel never starts the next turn.
    pub(super) fn cancel_turn(&mut self) -> usize {
        self.cancel_model_turn(true).peer_count
    }

    /// The model-turn half of cancellation. `restore_queued` puts queued human
    /// prompts back into the composer (the local Esc/Ctrl+C path); when false,
    /// remote hub cancellation discards them without touching the local editor
    /// or pending attachments.
    pub(super) fn cancel_model_turn(&mut self, restore_queued: bool) -> CancelOutcome {
        // Cancel is kill-only: a `Park` left behind by an interrupt must not
        // turn a later Esc-Esc into a detach.
        self.park_intent
            .store(hrdr_tools::ParkIntent::Kill.as_u8(), Ordering::Release);
        // The turn can be the retry of a failed one, and it never reaches `Done`.
        // Before the abort, which tells the hub that the session is idle: nothing
        // waits then. A compaction is no turn: the failed one goes on waiting.
        if self.turn_handle_is_compaction() {
            self.postpone_overdue_retry();
        } else {
            self.forget_failed_turns();
        }
        // If the user typed while the turn was running, those messages are still
        // in the steering queue. They are neither dropped nor sent: they go back
        // into the composer, where the user can edit, resend or clear them.
        //
        // Cancel must *stop*. Sending them straight into a fresh turn made Esc
        // start work instead of ending it — a runaway agent took two presses to
        // stop, and the second only worked if the queue happened to be empty.
        // Leaving them on the queue instead would have them ride out silently on
        // whatever turn came next, minutes later. The composer is the one place
        // they are visible and under the user's control.
        //
        // A queued command (`/compact`) is dropped with them: it was queued to run
        // after work the user has just stopped, and the composer has no place for
        // it among the messages.
        //
        // Drain before the abort so a host-owned turn's cancel finds the queue
        // already empty and cannot steal what goes back to the composer.
        let dropped_commands = self.queued_commands();
        let pending = self.registry.drain_pending(hrdr_agent::MAIN_KEY);
        self.abort_in_flight_turn(restore_queued);
        self.settle_interrupted_turn();
        self.end_watched_turn();
        let peer_count = pending
            .iter()
            .filter(|envelope| envelope.from.is_peer())
            .count();
        if peer_count != 0 {
            self.push_entry(Entry::system(format!(
                "Discarded {peer_count} queued peer messages on cancellation."
            )));
        }
        if dropped_commands != 0 {
            self.push_entry(Entry::system(format!(
                "Dropped {dropped_commands} queued command(s) on cancellation."
            )));
        }
        // A harness note (`/goal <text>`'s) is not the user's to edit: it is
        // dropped with the cancelled turn, and the goal it announced stays set.
        let pending: Vec<String> = pending
            .into_iter()
            .filter(|envelope| {
                !envelope.from.is_peer() && envelope.from != hrdr_agent::Origin::System
            })
            .map(|envelope| envelope.body.display)
            .collect();
        let discarded = pending.len();
        if !restore_queued {
            self.push_entry(Entry::system(hrdr_app::cancel_message(discarded)));
            return CancelOutcome {
                peer_count,
                discarded,
                dropped_commands,
            };
        }
        if pending.is_empty() {
            self.push_entry(Entry::system(hrdr_app::cancel_message(0)));
            return CancelOutcome {
                peer_count,
                discarded,
                dropped_commands,
            };
        }
        let restored = pending.join("\n");
        let restored_lines = restored.lines().count();
        let typed = self.editor.content();
        let content = if typed.trim().is_empty() {
            restored
        } else {
            // Whatever they are typing now is the newer thought — it stays last.
            format!("{restored}\n{typed}")
        };
        self.editor.set_content(&content);
        self.push_entry(Entry::system(hrdr_app::cancel_message_restored(
            restored_lines,
        )));
        CancelOutcome {
            peer_count,
            discarded,
            dropped_commands,
        }
    }

    /// Ctrl+Enter: send what is typed, then deliver the focused agent's queued
    /// messages **now** instead of waiting for the turn in flight to reach its
    /// next round.
    ///
    /// The composer goes first and through `Enter`'s own path, so a message
    /// typed while a turn runs rides in the flush. The queue is never drained
    /// here: the turn is interrupted (a detachable tool call keeps running in
    /// the background, one that cannot detach is waited out) and the next turn
    /// is launched with the whole queue, so no message can be lost between the
    /// abort and the relaunch. Nothing queued is a no-op — an interrupt with
    /// nothing to deliver would only restart the turn — and so is a compaction,
    /// which holds the agent and is rewriting the conversation.
    ///
    /// A live sub-agent pane is the one exception: its turn is its delegated
    /// run, which is the thing that will *report back* to the main agent, so it
    /// is not interrupted. `Enter`'s delivery is all this chord does there; the
    /// message waits on that agent's own queue, which its turn loop drains at
    /// its next round.
    pub(crate) async fn interrupt_and_flush(&mut self) {
        let key = self.panes.active().key();
        // A compaction owns the agent and the conversation it is replacing;
        // there is no turn to interrupt and nothing safe to launch on top.
        if self.registry.is_compacting(key) {
            return;
        }
        // Whether there was a turn to interrupt *before* the composer goes in:
        // an idle submit starts its own turn, and that turn is not something to
        // interrupt a beat later.
        let was_running = self.running();
        // Enter's path, exactly: a steer while a turn runs, a normal submit
        // otherwise (and a command or `!command` still does what it always does).
        if !self.editor.content().trim().is_empty() {
            let input = self.editor.content();
            self.submit_input(input);
        }
        if key != hrdr_agent::MAIN_KEY {
            return;
        }
        if self.registry.pending_humans(key) == 0 {
            // Nothing is waiting: an interrupt would restart the turn with
            // nothing to add to it, so leave it alone.
            return;
        }
        if !was_running {
            // There was no turn to interrupt. A submit above started one that
            // drains the queue itself; with nothing submitted, the leftover
            // steer gets the turn it was waiting for.
            if !self.running() {
                self.launch_turn();
            }
            return;
        }
        // Set before the abort: the batch guard reads it as it drops.
        self.park_intent
            .store(hrdr_tools::ParkIntent::Park.as_u8(), Ordering::Release);
        self.flush_in_flight = true;
        self.abort_in_flight_turn(true);
        self.end_watched_turn();
        // Await the aborted turn before anything else. Its batch guard's `Drop`
        // is what takes the live calls out of the abort, and the next turn's
        // `run` stores `Kill` again at its start — a relaunch that raced the
        // drop would turn the park back into a kill.
        self.reap_cancelled_turn().await;
        // Calls that cannot detach keep running; wait them out rather than let
        // the next turn work on a tree one of them is still writing. Keep
        // draining any `ask` requests that arrive during the wait so a parked
        // `ask` call settles promptly instead of hanging the flush.
        let ask_arrived = Arc::clone(&self.ask_arrived);
        let park_waitouts = Arc::clone(&self.park_waitouts);
        loop {
            let notified = ask_arrived.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            self.answer_pending_asks_cancelled();
            if park_waitouts.is_empty() {
                break;
            }
            tokio::select! {
                () = park_waitouts.wait() => {
                    self.answer_pending_asks_cancelled();
                    if park_waitouts.is_empty() {
                        break;
                    }
                }
                () = &mut notified => {}
            }
        }
        // Only now, with the guard dropped and every call it took out of the
        // abort registered, can the settle tell those calls from the killed ones.
        self.settle_interrupted_turn();
        self.flush_in_flight = false;
        // The queue survived the abort untouched, and `run` drains it as this
        // turn's opener and steering messages.
        self.launch_turn();
    }

    /// Abort the turn task, leaving the steering queue untouched — the half
    /// [`Self::cancel_turn`] and [`Self::interrupt_and_flush`] share. They differ
    /// in the abort intent set beforehand, in what happens to what was queued,
    /// and in when they call [`Self::settle_interrupted_turn`]: a cancel at
    /// once, a flush only after the aborted turn is reaped.
    fn abort_in_flight_turn(&mut self, restore_queued: bool) {
        let had_turn = self.turn_handle.is_some() || self.running();
        let was_compaction = self.turn_handle_is_compaction();
        self.compaction_turn = None;
        let mut reap: Option<ReapHandle> = None;
        if let Some(handle) = self.turn_handle.take() {
            handle.abort();
            // Keep the aborted handle so the quit path can await it (releasing
            // the agent lock) before the final save. In the stay-in-app cancel
            // case it's simply reaped by the next quit or overwritten by the
            // next turn — harmless either way.
            reap = Some(ReapHandle::Turn(handle));
        }
        let active = self.session_turn_active();
        // A compaction is a TUI-owned task, not a host turn; a host cancel
        // queued for it can run after the next prompt starts its host turn.
        let host_turn =
            !was_compaction && self.main_session.is_some() && (active || self.running());
        if let Some(session) = &mut self.main_session {
            session.turn_active = false;
            session.turn_generation = None;
        }
        if host_turn {
            // A flush keeps its queue for the relaunch; a local cancel leaves
            // newly arrived peers queued while its synchronous drain restores
            // the human prompts already taken.
            if let Some(cancel) = self.spawn_session_cancel(restore_queued) {
                reap = Some(ReapHandle::HostCancel(cancel));
            }
        }
        if reap.is_some() {
            self.quit_reap = reap;
        }
        self.registry.end_turn(hrdr_agent::MAIN_KEY);
        if host_turn {
            // The host cancel settles these asks with Cancelled and AskClosed.
            self.clear_pending_asks_local();
        } else {
            self.drain_asks_cancelled();
        }
        // The turn never reached `Done`, so nothing has autosaved the visible
        // user message + whatever partial reply streamed in before the
        // cancel. Persist it now — the same best-effort save every other
        // checkpoint uses (skips if the agent lock is still busy; a later
        // save, or the one on quit, catches up).
        self.autosave();
        // If `autosave` skipped because the aborted task had not yet released
        // the agent mutex, make sure `turn_in_progress` is still cleared on
        // disk so a subsequent crash while idle never claims a restart mid-turn.
        self.clear_turn_in_progress();
        if had_turn && !was_compaction {
            // Local Esc/Ctrl+C, hub Cancel, quit and clear all land here; a
            // cancelled turn never reaches `Done`, so settle it on the hub now.
            // Compaction never emitted `TurnStart`, so its cancel only syncs
            // the Idle status (above) without an unmatched `TurnEnd`.
            self.notify_hub_turn_end(None);
        }
    }

    /// Settle whatever an aborted turn left open, except the tool calls it
    /// moved out of the turn and that are still running.
    ///
    /// A call in a background `Tool` entry that is not cancelled — parked, or
    /// waited out — keeps its block open: it is still running, and its block is
    /// settled with what it returned by the `ToolEnd` the agent records when it
    /// finishes. Such an entry exists only once the aborted turn's batch guard
    /// has dropped, which is why a flush calls this after reaping the turn.
    fn settle_interrupted_turn(&mut self) {
        // The calls the abort killed get their end recorded, so their blocks
        // settle in the jsonl too and the hub hears it; the calls it moved out
        // of the turn are not among them (`AgentRegistry::end_open_tools`).
        for ev in self
            .registry
            .end_open_tools(hrdr_agent::MAIN_KEY, INTERRUPTED_CALL_REASON)
        {
            self.forward_agent_event_to_hub(ev.event());
        }
        let still_running: std::collections::HashSet<String> = self
            .background_tasks
            .lock()
            .map(|v| {
                v.iter()
                    .filter(|t| t.kind == hrdr_tools::BackgroundKind::Tool && !t.cancelled)
                    .filter_map(|t| t.tool_id.clone())
                    .collect()
            })
            .unwrap_or_default();
        // Settle whatever the cancelled turn left open. The turn was aborted
        // before `finish_tool_call` could emit a `ToolEnd` event, so those
        // entries keep `done: false` and spin forever; a thought is in the same
        // position, since only the next event closes a reasoning block and no
        // next event is coming.
        //
        // The thought is closed first, and by the reducer's own routine, because
        // these entries are the live ones the stream built: their timestamps are
        // real open times, so the block gets the duration it actually ran rather
        // than the placeholder a restored transcript has to settle for. (A
        // thought reading `Thought for 0s` after twelve seconds of thinking is
        // the exact bug that moved this measurement into the reducer.) Anything
        // it does not reach — a tool call, or a thought some frontend-pushed
        // entry has pushed off the tail — is then settled below.
        self.sync_panes();
        hrdr_agent::finish_open_reasoning(self.panes.main_mut().transcript_mut());
        hrdr_agent::settle_interrupted_entries(self.panes.main_mut().transcript_mut(), |id| {
            still_running.contains(id)
        });
    }

    /// Quit the session. If a turn is running, cancel it first — which
    /// autosaves the in-progress transcript — so quitting mid-turn (Ctrl+Q,
    /// double Ctrl+C, `/exit`) never drops the visible
    /// user message or a partial reply.
    pub(super) fn request_quit(&mut self) {
        self.request_quit_with(true);
    }

    /// Quit requested by the remote hub: cancel an active turn without putting
    /// queued prompts back into the local composer.
    pub(super) fn request_quit_from_hub(&mut self) {
        self.request_quit_with(false);
    }

    pub(super) fn request_quit_with(&mut self, restore_queued: bool) {
        if restore_queued {
            if self.running() || self.turn_handle.is_some() {
                // The cancel discards every peer message the mailbox holds; on the
                // way out each is a message the exit report owes its sender. Count
                // the exact envelopes `cancel_turn` drains, so `shutdown_messaging`
                // does not count them again and nothing accepted right before the
                // drain goes uncounted.
                self.messaging.undelivered_on_exit += self.cancel_turn();
            }
        } else if self.running() || self.turn_handle.is_some() {
            let outcome = self.cancel_model_turn(false);
            self.messaging.undelivered_on_exit += outcome.peer_count;
        } else {
            let pending = self.registry.drain_pending(hrdr_agent::MAIN_KEY);
            self.messaging.undelivered_on_exit += pending
                .iter()
                .filter(|envelope| envelope.from.is_peer())
                .count();
        }
        self.should_quit = true;
    }

    /// Await a turn task aborted on the quit path so its future is dropped and
    /// the agent lock released, making the subsequent final autosave's
    /// `try_lock` reliably succeed. A no-op when nothing was cancelled; awaiting
    /// an already-terminated handle returns immediately.
    pub(crate) async fn reap_cancelled_turn(&mut self) {
        if let Some(handle) = self.quit_reap.take() {
            handle.wait().await;
        }
    }

    /// Stand in for a flush being between its abort and its relaunch.
    #[cfg(test)]
    pub(crate) fn set_flush_in_flight_for_test(&mut self, in_flight: bool) {
        self.flush_in_flight = in_flight;
    }
}
