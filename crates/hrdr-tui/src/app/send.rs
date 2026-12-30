//! Sending a message to an agent: the session's input queue, goal notes, a
//! sub-agent's pane, attachment notices, and handing refused input back.

use super::*;

impl App {
    /// The message `input` becomes on the wire, carrying both what its own
    /// `@mentions` attached and, when `take_pending_attachments` is set, whatever
    /// the composer was holding. Remote hub input leaves the composer alone.
    ///
    /// Taking the pending attachments is what hands them over: they belong to the
    /// message from here on, so a second Enter does not send the same image
    /// twice. Every path that *sends* to the session's agent goes through here —
    /// the mid-turn steer and the fresh turn alike — so neither can quietly drop
    /// what the other carries.
    ///
    /// Nothing is noted in the transcript here: that belongs to delivery
    /// ([`Self::queue_main_ex`]), so a message the mailbox refuses can go back
    /// whole instead of leaving a row claiming an image the model never received.
    fn prepare_main_steer(
        &mut self,
        input: &str,
        take_pending_attachments: bool,
    ) -> (hrdr_agent::Steer, Vec<String>) {
        let mut out = hrdr_app::prepare_outgoing_via(
            &self.agent,
            input,
            self.project_instructions,
            self.unix_style_paths(),
        );
        if take_pending_attachments {
            out.attach(std::mem::take(&mut self.pending_attachments));
        }
        let notices = out.notices().to_vec();
        (out.into_steer(input.to_string()), notices)
    }

    /// Put a line in the transcript naming what a message is carrying beside its
    /// text, so an image the model was shown is visible to the reader too.
    ///
    /// A [`EntryKind::Notice`] rather than a `System` line: notices are session
    /// chrome and are never written to the session file, which is the honest
    /// shape while the attachments themselves do not survive a resume either. A
    /// persisted "attached shot.png" on a resumed session that no longer carries
    /// the bytes would be a claim about state that is no longer true.
    fn note_attachments(&mut self, attachments: &[hrdr_tools::Attachment]) {
        if attachments.is_empty() {
            return;
        }
        let lines: Vec<String> = attachments
            .iter()
            .map(|a| format!("attached {}", hrdr_app::attachment_summary(a)))
            .collect();
        // Into the conversation the message was actually sent to — which on a
        // sub-agent pane is not the main one. Replay only ever *appends* to a
        // pane's transcript, so an entry put here survives the next sync.
        self.panes
            .active_pane_mut()
            .transcript_mut()
            .push(Entry::notice(lines.join("\n")));
        self.prune_scrollback();
    }

    /// Send `input` to the sub-agent whose pane is on screen.
    ///
    /// The routing rule — steer a turn in flight, steer a finished run that is
    /// still retained, refuse one that has been released — is not the TUI's to
    /// own: it is the same for any agent driven by anything, so it lives in
    /// `AgentRegistry::send_prompt`. All the frontend does here is show what was
    /// said, and say where the events should be surfaced.
    ///
    /// The rule it gets is the one `session_message` gets: **a sub-agent that has
    /// finished is steerable until its retention window closes**, because the run
    /// that holds its context is still waiting for one more prompt. After that the
    /// run is released and the message is refused — the pane is then reading a run
    /// whose agent is gone.
    ///
    /// Nothing delivered means nothing lost: the composer gets its text and its
    /// attachments back, so a refused message can be redirected or edited rather
    /// than vanishing with the keystroke.
    pub(super) fn send_to_subagent(&mut self, key: u64, input: String) {
        // A run restored from a saved session is a view of its history, not an
        // agent: there is nothing to steer and no turn to start. Refuse before the
        // message is built, and hand the composer back whole.
        if self.registry.restored(key) {
            let attachments = std::mem::take(&mut self.pending_attachments);
            self.restore_composer(&input, attachments);
            let msg = match self.registry.restored_rebuild_error(key) {
                Some(reason) => format!("this is a restored transcript — view-only: {reason}"),
                None => hrdr_app::VIEW_ONLY_PANE_MSG.to_string(),
            };
            self.system(msg);
            return;
        }
        // Expanded with the main agent's cwd/names, but delivered to the
        // sub-agent — so no `@file` read-state marking on this handle. The
        // composer's pasted images go wherever the message goes, which on this
        // pane is the sub-agent.
        let mut out = hrdr_app::prepare_outgoing_relayed(
            &self.agent,
            &input,
            self.project_instructions,
            self.unix_style_paths(),
        );
        // Taken off the composer, but kept in hand until delivery is settled: an
        // `Attachment`'s bytes live behind an `Arc`, so the copy costs a pointer,
        // and it is what lets a refused message go back whole.
        let pending = std::mem::take(&mut self.pending_attachments);
        out.attach(pending.clone());
        let carried = out.attachments().to_vec();
        let notices = out.notices().to_vec();
        let steer = out.into_steer(input.clone());
        // What was said and everything that comes back is recorded on the agent's
        // own entry; the pane is rebuilt from that record by `sync_panes`. Nothing
        // is folded into the transcript here — doing it in both places would show
        // every message twice.
        let delivered = self
            .registry
            .send_prompt(key, hrdr_agent::Envelope::user(steer));
        self.sync_panes();
        match delivered {
            // It is the sub-agent's message now, so the transcript says what it
            // carried — after the send, because a row naming an image the agent
            // never received would be a claim about state that is not true.
            Some(hrdr_agent::PromptDelivery::Delivered) => {
                for notice in notices {
                    self.system(notice);
                }
                self.note_attachments(&carried);
            }
            // The message alone is over the queue's whole budget: no drain can
            // make room for it, so the composer gets it back to be shortened.
            Some(hrdr_agent::PromptDelivery::TooLarge) => {
                self.restore_composer(&input, pending);
                self.system(
                    "that message is too large for the sub-agent's queue — it cannot be delivered \
                     even when the queue is empty, so shorten it or split it into several messages"
                        .to_string(),
                );
            }
            // The run is live but its queue is at its bound: nothing was
            // delivered and no turn was started, so the composer gets the whole
            // message back instead of a refusal about a run that is gone.
            Some(hrdr_agent::PromptDelivery::QueueFull) => {
                self.restore_composer(&input, pending);
                self.system(
                    "that sub-agent's queue is full — the message was not queued. Send it again \
                     once its turn has drained what is already waiting"
                        .to_string(),
                );
            }
            // Finished, and no longer retained (its window closed, or a cancel
            // took it): the run that held the context is gone, so there is nothing
            // to steer. Which of the two it was decides what to say about the
            // report — a run cancelled mid-turn had none delivered. Read off the
            // entry, which outlives the prune the row does not.
            Some(hrdr_agent::PromptDelivery::Declined) => {
                self.restore_composer(&input, pending);
                let cancelled = self.registry.with(|entries| {
                    entries
                        .iter()
                        .find(|e| e.key == key)
                        .is_some_and(|e| e.retention.cancelled)
                });
                if cancelled {
                    self.system(
                        "that sub-agent's run was cancelled and is no longer retained — its \
                         report was discarded, so there is nothing to steer. Send it to the \
                         main agent instead"
                            .to_string(),
                    );
                } else {
                    // Not every refusal is a window closing: a run whose turn failed
                    // settled with no wait left behind it, and a window it was never
                    // steerable in explains nothing. The end — and the window it
                    // quotes, when one closed the run — comes from one read, so this
                    // toast and `session_message`'s refusal cannot name different ends for
                    // the same state.
                    match self.registry.decline_reason(key) {
                        Some(hrdr_agent::DeclineReason::NothingWaiting) => self.system(
                            "that sub-agent has finished with nothing left to steer: its turn \
                             failed, or a cancel took the wait it had, so no further prompt can \
                             reach it. Send it to the main agent instead"
                                .to_string(),
                        ),
                        Some(hrdr_agent::DeclineReason::WindowClosed(window)) => {
                            self.system(format!(
                                "that sub-agent has finished and been released — a finished \
                                 sub-agent is steerable only for its retention window ({window}) \
                                 after its report. Send it to the main agent instead"
                            ))
                        }
                        Some(hrdr_agent::DeclineReason::NoWindow) => self.system(
                            "that sub-agent has finished and been released — a finished sub-agent \
                             is steerable only while its own turn is still waiting for a prompt. \
                             Send it to the main agent instead"
                                .to_string(),
                        ),
                        // Released between the refusal and this read: a prune won the
                        // race, so there is no state left to describe.
                        None => self.system(
                            "that sub-agent has finished and been released. Send it to the main \
                             agent instead"
                                .to_string(),
                        ),
                    }
                }
            }
            // Released while we were looking at it (finished, delivered, and the
            // prune or `task_release` won the race). If `sync_panes` above fell
            // back to a view-only restored pane, stay on it; otherwise fall back
            // to main *before* the draft goes back, since focusing a pane restores
            // that pane's own draft over whatever is in the box.
            None => {
                if !self.registry.restored(self.panes.active().key()) {
                    self.focus_pane(hrdr_app::PaneId::MAIN);
                }
                self.restore_composer(&input, pending);
                self.system("that sub-agent has finished and been released".to_string());
            }
        }
    }

    /// Put a message nothing accepted back where it was typed — its text and the
    /// attachments the composer was holding for it.
    ///
    /// Both undeliverable cases go through here so they cannot drift: a refused
    /// message costs the user the keystroke and nothing else, and an image that
    /// was never sent is still on the composer to send somewhere that will take
    /// it. (The composer was emptied when the message was built, so this is an
    /// assignment rather than an append.)
    fn restore_composer(&mut self, text: &str, attachments: Vec<hrdr_tools::Attachment>) {
        self.editor.set_content(text);
        self.pending_attachments = attachments;
    }

    pub(super) fn send_main(&mut self, input: &str) {
        let _ = self.send_main_ex(input, true);
    }

    /// Send `input` to the session's agent through its input queue, which says
    /// what happens next ([`hrdr_agent::InputQueue::submit`]): an idle agent
    /// gets a turn now, and a busy one reads the message before its next
    /// request. When the turn or compaction ends without one, the `Done`,
    /// `Compacted` and `CacheExpiryCompacted` handlers relaunch for it
    /// ([`Self::run_due_input`]).
    pub(super) fn send_main_ex(
        &mut self,
        input: &str,
        take_pending_attachments: bool,
    ) -> Result<(), String> {
        self.cancel_pending_auto_resume();
        // Prepare the outgoing message: expand `@file` mentions and route any
        // `@agent` mention to the matching sub-agent via a delegation directive.
        let (steer, notices) = self.prepare_main_steer(input, take_pending_attachments);
        let sent = steer.sent.clone();
        let display = steer.display.clone();
        let attachments = steer.attachments.clone();
        if self.main_session.is_some() && tokio::runtime::Handle::try_current().is_ok() {
            if !self.running()
                && let Some(session) = &mut self.main_session
            {
                session.turn_active = true;
                session.turn_generation = None;
            }
            if let Some(result) = self.try_session_submit(steer.clone()) {
                return self.finish_session_submit(
                    result,
                    &sent,
                    &display,
                    attachments,
                    notices,
                    take_pending_attachments,
                );
            }
            // The host's turn lock is held or a FIFO command is pending: queue
            // this submit behind it on the worker so a following cancel cannot
            // overtake it.
            if self.enqueue_session_submit(
                steer.clone(),
                sent.clone(),
                display.clone(),
                attachments.clone(),
                notices.clone(),
                take_pending_attachments,
            ) {
                return Ok(());
            }
            if let Some(session) = &mut self.main_session {
                session.turn_active = false;
                session.turn_generation = None;
            }
        }
        // Queue the message first. The mailbox is bounded, and a refusal must
        // leave nothing behind: a notice about a mention must not claim a
        // message was prepared and sent when the queue refused it.
        let admitted = self.queue_main_ex(steer, take_pending_attachments);
        if admitted.is_ok() {
            self.forget_failed_turns();
            for notice in notices {
                self.system(notice);
            }
        }
        let start = admitted == Ok(hrdr_agent::Admitted::StartTurn);
        if start {
            // Reserve the session id from what the user actually sent (seeds the
            // saved mirror so a first save is named), then launch the turn over
            // the opener now queued on the agent's own mailbox. `run` drains it,
            // emits `Steered`, and the frontend folds that into the user entry;
            // nothing is pushed into the transcript here. `launch_turn` is the
            // reservation's only consumer and it runs after both of the steps
            // above.
            self.reserve_session_id_with_turn(&sent, true);
        }
        self.run_deferred_startup_work();
        if start {
            self.launch_turn();
        }
        admitted.map(|_| ())
    }

    pub(super) fn finish_session_submit(
        &mut self,
        result: Result<(hrdr_agent::CommandAck, Option<u64>), hrdr_agent::SessionError>,
        sent: &str,
        display: &str,
        attachments: Vec<hrdr_tools::Attachment>,
        notices: Vec<String>,
        restore_on_refusal: bool,
    ) -> Result<(), String> {
        match result {
            Ok((
                hrdr_agent::CommandAck::Accepted {
                    submit: hrdr_agent::SubmitOutcome::Started,
                },
                turn_generation,
            )) => {
                self.note_attachments(&attachments);
                self.forget_failed_turns();
                for notice in notices {
                    self.system(notice);
                }
                self.reserve_session_id_with_turn(sent, true);
                if let Some(turn_generation) = turn_generation {
                    self.mark_session_turn_started_if_unsettled(turn_generation);
                } else {
                    self.clear_session_turn_if_idle();
                }
                self.run_deferred_startup_work();
                Ok(())
            }
            Ok((
                hrdr_agent::CommandAck::Accepted {
                    submit: hrdr_agent::SubmitOutcome::Queued,
                },
                _,
            )) => {
                self.clear_session_turn_if_idle();
                self.note_attachments(&attachments);
                self.forget_failed_turns();
                for notice in notices {
                    self.system(notice);
                }
                self.run_deferred_startup_work();
                Ok(())
            }
            Ok((hrdr_agent::CommandAck::Answered, _)) => {
                self.clear_session_turn_if_idle();
                let msg = "the session answered instead of accepting the message".to_string();
                if restore_on_refusal {
                    self.restore_composer(display, attachments);
                    self.system(msg.clone());
                }
                Err(msg)
            }
            Ok((hrdr_agent::CommandAck::Cancelled { .. }, _)) => {
                self.clear_session_turn_if_idle();
                let msg = "the session cancelled the message before it was accepted".to_string();
                if restore_on_refusal {
                    self.restore_composer(display, attachments);
                    self.system(msg.clone());
                }
                Err(msg)
            }
            Ok((hrdr_agent::CommandAck::Refused(error), _)) | Err(error) => {
                self.clear_session_turn_if_idle();
                let msg = session_submit_refusal(error, restore_on_refusal);
                if restore_on_refusal {
                    self.restore_composer(display, attachments);
                    self.system(msg.clone());
                }
                Err(msg)
            }
        }
    }

    /// Tell the session's agent the user set its goal: one harness note,
    /// "The user set the goal: <text>", sent the way any input is sent
    /// ([`hrdr_agent::InputQueue::submit_note`]) — an idle agent opens a turn
    /// with it, a busy one takes it at its next round boundary. The note
    /// informs; the model decides what to do with it. A refusal is returned
    /// for the caller to report; the goal stays set either way.
    pub(crate) fn send_goal_note(&mut self, text: &str) -> Result<(), String> {
        self.cancel_pending_auto_resume();
        let admitted = self
            .registry
            .input_queue(hrdr_agent::MAIN_KEY)
            .submit_note(hrdr_app::goal_set_note(text))
            .map_err(input_refusal)?;
        self.forget_failed_turns();
        let start = admitted == hrdr_agent::Admitted::StartTurn;
        if start {
            // As `send_main_ex`: reserve the id before launching — seeded from
            // what the user typed, so a session `/goal` opens is named for the
            // goal.
            self.reserve_session_id_with_turn(text, true);
        }
        self.run_deferred_startup_work();
        if start {
            self.launch_turn();
        }
        Ok(())
    }

    /// Queue a message for the session's agent, or put it back where it was
    /// typed and say so.
    ///
    /// The mailbox is bounded, so a burst past its limits is a refusal a pane has
    /// to show: a message dropped in silence reads back as one that was sent. The
    /// attachments ride back with the text when it is refused — an
    /// [`hrdr_tools::Attachment`]'s bytes live behind an `Arc`, so holding a copy
    /// costs a pointer — and are only noted in the transcript once the agent has
    /// taken the message.
    ///
    /// Remote hub commands pass `restore_on_refusal = false`: a failure must not
    /// overwrite the local composer or its pending attachments.
    fn queue_main_ex(
        &mut self,
        steer: hrdr_agent::Steer,
        restore_on_refusal: bool,
    ) -> Result<hrdr_agent::Admitted, String> {
        let display = steer.display.clone();
        let attachments = steer.attachments.clone();
        let refused = match self
            .registry
            .input_queue(hrdr_agent::MAIN_KEY)
            .submit(steer)
        {
            Ok(admitted) => {
                self.note_attachments(&attachments);
                return Ok(admitted);
            }
            Err(refused) => refused,
        };
        let not_queued = |why: &str| {
            if restore_on_refusal {
                format!("{why} — that message was not queued and is back in the input box")
            } else {
                format!("{why} — that message was not queued")
            }
        };
        let msg = match refused {
            // Refused on an empty queue too, so calling it a full queue would
            // promise a retry that cannot work.
            hrdr_agent::InputRefused::TooLarge { .. } => format!(
                "{} — shorten it or split it into several messages",
                input_refusal(refused)
            ),
            hrdr_agent::InputRefused::Unavailable | hrdr_agent::InputRefused::QueueFull => {
                not_queued(&input_refusal(refused))
            }
        };
        if restore_on_refusal {
            self.restore_composer(&display, attachments);
            self.system(msg.clone());
        }
        Err(msg)
    }

    /// Messages handed to the running turn but not yet delivered.
    #[cfg(test)]
    pub(crate) fn steering_len_for_test(&self) -> usize {
        self.mailbox.len()
    }
}

/// Why the session's submit command refused a message, in the words a pane
/// shows the user.
fn session_submit_refusal(error: hrdr_agent::SessionError, restore: bool) -> String {
    let not_queued = |why: &str| {
        if restore {
            format!("{why} — that message was not queued and is back in the input box")
        } else {
            format!("{why} — that message was not queued")
        }
    };
    match error {
        hrdr_agent::SessionError::TooLarge { bytes } => format!(
            "that message costs {bytes} against the agent's {}-byte queue budget — shorten it or \
             split it into several messages",
            hrdr_agent::seam::MAX_INBOX_BYTES
        ),
        hrdr_agent::SessionError::QueueFull => not_queued("the agent's queue is full"),
        hrdr_agent::SessionError::Unknown => not_queued("there is no agent to send to"),
        hrdr_agent::SessionError::Closed => not_queued("the session is closed"),
        other => not_queued(&format!("the message could not be sent: {other}")),
    }
}

/// Why the session agent's input queue refused something, in the words a pane
/// shows the user.
fn input_refusal(refused: hrdr_agent::InputRefused) -> String {
    match refused {
        hrdr_agent::InputRefused::TooLarge { bytes } => format!(
            "that message costs {bytes} against the agent's {}-byte queue budget",
            hrdr_agent::seam::MAX_INBOX_BYTES
        ),
        hrdr_agent::InputRefused::Unavailable => "there is no agent to send to".to_string(),
        hrdr_agent::InputRefused::QueueFull => "the agent's queue is full".to_string(),
    }
}
