//! The TUI's attached main session host: its handle, the asynchronous event
//! pump that consumes host events without blocking the render loop, and the
//! command helpers the prompt, cancel and ask paths use.

use std::collections::VecDeque;
use std::sync::atomic::{
    AtomicUsize,
    Ordering,
};
use std::sync::{
    Arc,
    Mutex,
    PoisonError,
};
use std::time::Duration;

use futures_util::FutureExt;
use hrdr_agent::session_host::TurnOutcome as SessionTurnOutcome;
use hrdr_agent::{
    AgentEvent,
    AgentRef,
    AskId,
    AskReply,
    CommandAck,
    EventCursor,
    MAIN_KEY,
    SessionCommand,
    SessionError,
    SessionEvent,
    SessionEventBody,
    SessionHandle,
    TurnFailure,
};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use super::*;

/// The attached main host and the pump forwarding its events to the TUI loop.
pub(crate) struct MainSession {
    pub(super) handle: SessionHandle,
    pump: Option<JoinHandle<()>>,
    cmd_tx: Option<mpsc::UnboundedSender<MainSessionCmd>>,
    worker: Option<JoinHandle<()>>,
    in_flight_cmds: Arc<AtomicUsize>,
    /// Whether the host currently owns a main-agent turn the TUI submitted.
    pub(super) turn_active: bool,
    /// Registry turn generation of the host-owned turn, captured when launched.
    pub(super) turn_generation: Option<u64>,
    /// Highest generation whose `TurnEnded` the TUI has already settled.
    pub(super) last_settled_generation: u64,
}

/// Main-session commands serialized on the FIFO worker in UI-issue order.
enum MainSessionCmd {
    Submit {
        steer: hrdr_agent::Steer,
        sent: String,
        display: String,
        attachments: Vec<hrdr_tools::Attachment>,
        notices: Vec<String>,
        restore_on_refusal: bool,
    },
    Launch,
    Cancel {
        restore_queued: bool,
        done: oneshot::Sender<()>,
    },
}

impl MainSession {
    #[cfg(test)]
    pub(crate) fn handle(&self) -> &SessionHandle {
        &self.handle
    }

    fn commands_pending(&self) -> bool {
        self.in_flight_cmds.load(Ordering::Acquire) != 0
    }

    fn enqueue(&self, command: MainSessionCmd) -> bool {
        let Some(tx) = &self.cmd_tx else {
            return false;
        };
        self.in_flight_cmds.fetch_add(1, Ordering::AcqRel);
        if tx.send(command).is_err() {
            self.in_flight_cmds.fetch_sub(1, Ordering::AcqRel);
            return false;
        }
        true
    }

    fn stop_pump(&mut self) {
        if let Some(pump) = self.pump.take() {
            pump.abort();
        }
    }

    fn stop_worker(&mut self) {
        if let Some(worker) = self.worker.take() {
            worker.abort();
        }
    }
}

impl Drop for MainSession {
    fn drop(&mut self) {
        self.handle.detach();
        self.stop_pump();
        self.stop_worker();
    }
}

impl App {
    /// Attach a session host around the current main agent and start its event
    /// pump. Called once at startup and again whenever the agent is replaced.
    pub(super) fn attach_main_session(&mut self) {
        if self.main_session.is_some() {
            self.detach_main_session();
        }
        self.session_generation = self.session_generation.wrapping_add(1);
        let generation = self.session_generation;
        // The app saves the session mid-turn from the agent's snapshots.
        self.agent.history_slot().arm();
        self.pending_asks = Arc::new(Mutex::new(VecDeque::new()));
        let Ok(handle) = hrdr_agent::attach_main_agent(
            &self.cfg,
            self.registry.clone(),
            self.mailbox.clone(),
            self.agent.clone(),
            hrdr_agent::AskPolicy::Interactive,
        ) else {
            return;
        };
        let pump = spawn_session_pump(
            handle.clone(),
            self.tx.clone(),
            Arc::clone(&self.ask_arrived),
            Arc::clone(&self.pending_asks),
            generation,
        );
        let in_flight_cmds = Arc::new(AtomicUsize::new(0));
        let (cmd_tx, worker) = spawn_session_command_worker(
            handle.clone(),
            self.tx.clone(),
            generation,
            Arc::clone(&in_flight_cmds),
        )
        .map_or((None, None), |(tx, worker)| (Some(tx), Some(worker)));
        self.main_session = Some(MainSession {
            handle,
            pump,
            cmd_tx,
            worker,
            in_flight_cmds,
            turn_active: false,
            turn_generation: None,
            last_settled_generation: 0,
        });
    }

    /// Settle and detach the current main session host, clearing its asks and
    /// invalidating its streamed events. `attach_main_session` starts a fresh
    /// host afterwards.
    pub(super) fn detach_main_session(&mut self) {
        if self.main_session.is_some() {
            if let Some(mut session) = self.main_session.take() {
                session.handle.detach();
                session.stop_pump();
                session.stop_worker();
            }
            self.session_generation = self.session_generation.wrapping_add(1);
        }
        self.pending_asks = Arc::new(Mutex::new(VecDeque::new()));
        if self.ask.take().is_some() {
            self.modal_close = None;
        }
        self.ask_hits.clear();
    }

    /// Whether the host owns the current main-agent turn.
    pub(super) fn session_turn_active(&self) -> bool {
        self.main_session
            .as_ref()
            .is_some_and(|session| session.turn_active)
    }

    /// Clear a tentative host-turn marker when no turn is actually running.
    pub(super) fn clear_session_turn_if_idle(&mut self) {
        if !self.running()
            && let Some(session) = &mut self.main_session
        {
            session.turn_active = false;
            session.turn_generation = None;
        }
    }

    /// Record that a host-launched main turn is now in flight, using the exact
    /// generation its submit or launch reserved.
    pub(super) fn mark_session_turn_started(&mut self, generation: u64) {
        if let Some(session) = &mut self.main_session {
            session.turn_active = true;
            session.turn_generation = Some(generation);
        }
        self.set_session_turn_handle();
        self.session_turn_started();
    }

    /// Mark a submitted or launched turn active unless an earlier `TurnEnded`
    /// already settled that exact generation, or the turn is already marked
    /// active under it — the app's own submit reply and the host's
    /// [`SessionEventBody::TurnStarted`] both report the same turn.
    pub(super) fn mark_session_turn_started_if_unsettled(&mut self, generation: u64) {
        let Some(session) = &self.main_session else {
            return;
        };
        if generation <= session.last_settled_generation {
            return;
        }
        if session.turn_active && session.turn_generation == Some(generation) {
            return;
        }
        self.mark_session_turn_started(generation);
    }

    /// Route one session event from the pump: a host turn start marks that turn
    /// active, main-agent events drive the transcript and hub, turn ends settle
    /// the turn, and asks open the page.
    pub(super) fn on_session_event(&mut self, event: SessionEvent) {
        match event.body {
            SessionEventBody::Record {
                agent: AgentRef::Main,
                record,
            } => {
                if self.session_turn_active()
                    && let Some(event) = agent_event_from_record_body(&record.body)
                {
                    self.apply_event(event);
                }
            }
            SessionEventBody::Live {
                agent: AgentRef::Main,
                event,
            } => {
                if self.session_turn_active() {
                    self.apply_event(event);
                }
            }
            SessionEventBody::TurnEnded {
                agent: AgentRef::Main,
                outcome,
                generation,
            } => {
                if matches!(outcome, SessionTurnOutcome::Cancelled) {
                    return;
                }
                let Some(session) = &mut self.main_session else {
                    return;
                };
                if !session.turn_active {
                    return;
                }
                if generation <= session.last_settled_generation {
                    return;
                }
                if let Some(expected) = session.turn_generation
                    && generation != expected
                {
                    return;
                }
                session.last_settled_generation = generation;
                session.turn_active = false;
                session.turn_generation = None;
                if self.turn_handle.is_none() {
                    self.set_session_turn_handle();
                }
                let done =
                    session_done_outcome(outcome, generation, main_agent_is_acp(&self.registry));
                if done.panicked {
                    self.terminal_lost.store(true, Ordering::Release);
                }
                match self.tx.try_send(TurnMsg::Done(done)) {
                    Ok(()) => {}
                    Err(mpsc::error::TrySendError::Full(msg)) => {
                        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                            let tx = self.tx.clone();
                            runtime.spawn(async move {
                                let _ = tx.send(msg).await;
                            });
                        }
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => {}
                }
            }
            SessionEventBody::TurnStarted {
                agent: AgentRef::Main,
                generation,
            } => self.mark_session_turn_started_if_unsettled(generation),
            SessionEventBody::TurnStarted { .. } => {}
            SessionEventBody::TurnEnded { .. } => {}
            SessionEventBody::Ask { ask } => {
                if ask.agent != AgentRef::Main {
                    return;
                }
                self.ask_arrived.notify_one();
                self.install_next_ask();
            }
            SessionEventBody::AskClosed { id } => {
                {
                    let mut pending = self
                        .pending_asks
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    pending.retain(|entry| entry.id != id);
                }
                if self.ask.as_ref().is_some_and(|ask| ask.ask_id == id) {
                    self.ask = None;
                    self.modal_close = None;
                    self.ask_hits.clear();
                    self.install_next_ask();
                } else {
                    // A question behind the page's own left the queue: the page
                    // is untouched, and only the queue the hub draws changed.
                    self.sync_hub_asks();
                }
            }
            SessionEventBody::Record { .. }
            | SessionEventBody::Live { .. }
            | SessionEventBody::Closed => {}
        }
    }

    /// Placeholder handle marking a host-owned main turn as in flight.
    pub(super) fn set_session_turn_handle(&mut self) {
        self.compaction_turn = None;
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            self.turn_handle = Some(runtime.spawn(async {}));
        }
    }

    /// Apply an answer to the host's pending ask synchronously.
    pub(super) fn answer_session_ask(&self, id: AskId, reply: AskReply) {
        let Some(session) = &self.main_session else {
            return;
        };
        let _ = session.handle.answer_ask(id, reply);
    }

    /// Enqueue a host cancel on the main-session FIFO worker. A flush keeps its
    /// queue for the relaunched turn and gets a completion receiver to await.
    pub(super) fn spawn_session_cancel(
        &self,
        restore_queued: bool,
    ) -> Option<oneshot::Receiver<()>> {
        let session = self.main_session.as_ref()?;
        let (done, rx) = oneshot::channel();
        session
            .enqueue(MainSessionCmd::Cancel {
                restore_queued,
                done,
            })
            .then_some(rx)
    }

    /// Enqueue a deferred main-agent submit on the FIFO worker.
    pub(super) fn enqueue_session_submit(
        &self,
        steer: hrdr_agent::Steer,
        sent: String,
        display: String,
        attachments: Vec<hrdr_tools::Attachment>,
        notices: Vec<String>,
        restore_on_refusal: bool,
    ) -> bool {
        let Some(session) = &self.main_session else {
            return false;
        };
        session.enqueue(MainSessionCmd::Submit {
            steer,
            sent,
            display,
            attachments,
            notices,
            restore_on_refusal,
        })
    }

    /// Enqueue a deferred `launch_main` on the FIFO worker.
    pub(super) fn enqueue_session_launch(&self) -> bool {
        let Some(session) = &self.main_session else {
            return false;
        };
        session.enqueue(MainSessionCmd::Launch)
    }

    /// Try a main-agent submit synchronously; `None` when a FIFO command is
    /// pending or the host's turn lock is busy, leaving the caller to enqueue it.
    pub(super) fn try_session_submit(
        &self,
        steer: hrdr_agent::Steer,
    ) -> Option<Result<(CommandAck, Option<u64>), SessionError>> {
        let session = self.main_session.as_ref()?;
        if session.commands_pending() {
            return None;
        }
        let handle = session.handle.clone();
        let mut future = std::pin::pin!(async move { handle.submit_main(steer).await });
        future.as_mut().now_or_never()
    }

    /// Try an in-process `launch_main` synchronously; `None` when a FIFO command
    /// is pending or the host's turn lock is busy.
    pub(super) fn try_launch_main(&self) -> Option<Result<Option<u64>, SessionError>> {
        let session = self.main_session.as_ref()?;
        if session.commands_pending() {
            return None;
        }
        let handle = session.handle.clone();
        let mut future = std::pin::pin!(async move { handle.launch_main().await });
        future.as_mut().now_or_never()
    }
}

fn spawn_session_command_worker(
    handle: SessionHandle,
    tx: mpsc::Sender<TurnMsg>,
    generation: u64,
    in_flight_cmds: Arc<AtomicUsize>,
) -> Option<(mpsc::UnboundedSender<MainSessionCmd>, JoinHandle<()>)> {
    let runtime = tokio::runtime::Handle::try_current().ok()?;
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
    let worker = runtime.spawn(async move {
        while let Some(command) = cmd_rx.recv().await {
            match command {
                MainSessionCmd::Submit {
                    steer,
                    sent,
                    display,
                    attachments,
                    notices,
                    restore_on_refusal,
                } => {
                    let result = handle.submit_main(steer).await;
                    let _ = tx
                        .send(TurnMsg::SubmitAck(SessionSubmitAck {
                            generation,
                            result,
                            sent,
                            display,
                            attachments,
                            notices,
                            restore_on_refusal,
                        }))
                        .await;
                    in_flight_cmds.fetch_sub(1, Ordering::AcqRel);
                }
                MainSessionCmd::Launch => {
                    let result = handle.launch_main().await;
                    let _ = tx
                        .send(TurnMsg::LaunchAck(SessionLaunchAck { generation, result }))
                        .await;
                    in_flight_cmds.fetch_sub(1, Ordering::AcqRel);
                }
                MainSessionCmd::Cancel {
                    restore_queued,
                    done,
                } => {
                    let _ = handle
                        .command(SessionCommand::Cancel {
                            to: AgentRef::Main,
                            restore_queued,
                        })
                        .await;
                    in_flight_cmds.fetch_sub(1, Ordering::AcqRel);
                    let _ = done.send(());
                }
            }
        }
    });
    Some((cmd_tx, worker))
}

fn spawn_session_pump(
    handle: SessionHandle,
    tx: mpsc::Sender<TurnMsg>,
    ask_arrived: Arc<tokio::sync::Notify>,
    pending_asks: Arc<Mutex<VecDeque<hrdr_agent::PendingAsk>>>,
    generation: u64,
) -> Option<JoinHandle<()>> {
    let runtime = tokio::runtime::Handle::try_current().ok()?;
    Some(runtime.spawn(async move {
        let mut cursor = EventCursor::new(0);
        loop {
            match handle.wait(cursor, Duration::from_millis(500)).await {
                Ok(page) => {
                    cursor = page.next;
                    // The transcript does not come from here, but the hub's
                    // feed does: say there what it will not get.
                    if page.missed_events > 0 {
                        let gap = SessionEvent {
                            cursor: page.next,
                            body: SessionEventBody::Live {
                                agent: AgentRef::Main,
                                event: AgentEvent::Notice(hrdr_agent::missed_events_notice(
                                    page.missed_events,
                                )),
                            },
                        };
                        if tx.send(TurnMsg::Session(generation, gap)).await.is_err() {
                            return;
                        }
                    }
                    for event in page.events {
                        if let SessionEventBody::Ask { ask } = &event.body
                            && ask.agent == AgentRef::Main
                        {
                            let mut pending =
                                pending_asks.lock().unwrap_or_else(PoisonError::into_inner);
                            if !pending.iter().any(|entry| entry.id == ask.id) {
                                pending.push_back(ask.clone());
                            }
                            drop(pending);
                            ask_arrived.notify_one();
                        }
                        if tx.send(TurnMsg::Session(generation, event)).await.is_err() {
                            return;
                        }
                    }
                }
                Err(SessionError::Closed) => return,
                Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        }
    }))
}

/// Map a host turn outcome onto the registry turn outcome the TUI handles.
fn session_done_outcome(
    outcome: SessionTurnOutcome,
    generation: u64,
    acp: bool,
) -> hrdr_agent::TurnOutcome {
    let (error, failure, panicked) = match outcome {
        SessionTurnOutcome::Ended(_) | SessionTurnOutcome::Cancelled => {
            (None, TurnFailure::Other, false)
        }
        SessionTurnOutcome::Failed {
            kind,
            message,
            panicked,
        } => {
            let failure = hrdr_agent::TurnFailure::from_seam(kind, &message, acp);
            (Some(message), failure, panicked)
        }
    };
    hrdr_agent::TurnOutcome {
        error,
        failure,
        panicked,
        generation,
    }
}

/// Whether the registry's main agent currently runs on an ACP provider.
fn main_agent_is_acp(registry: &hrdr_agent::AgentRegistry) -> bool {
    let Some((agent, _)) = registry.handle(MAIN_KEY) else {
        return false;
    };
    let Some(guard) = agent.try_lock() else {
        return false;
    };
    guard.resolved().acp().is_some()
}

/// Convert one canonical transcript body back to the live [`AgentEvent`] the
/// TUI's event handling consumes.
fn agent_event_from_record_body(body: &hrdr_transcript::EventBody) -> Option<AgentEvent> {
    Some(match body {
        hrdr_transcript::EventBody::Reasoning(text) => AgentEvent::Reasoning(text.clone()),
        hrdr_transcript::EventBody::Text(text) => AgentEvent::Text(text.clone()),
        hrdr_transcript::EventBody::ToolStart { id, name, args } => AgentEvent::ToolStart {
            id: id.clone(),
            name: name.clone(),
            args: args.clone(),
        },
        hrdr_transcript::EventBody::ToolOutput { id, chunk } => AgentEvent::ToolOutput {
            id: id.clone(),
            chunk: chunk.clone(),
        },
        hrdr_transcript::EventBody::ToolEnd {
            id,
            name,
            result,
            ok,
        } => AgentEvent::ToolEnd {
            id: id.clone(),
            name: name.clone(),
            result: result.clone(),
            ok: *ok,
        },
        hrdr_transcript::EventBody::Notice(text) => AgentEvent::Notice(text.clone()),
        hrdr_transcript::EventBody::PeerDelivered { sender, text } => AgentEvent::PeerDelivered {
            sender: sender.clone(),
            text: text.clone(),
        },
        hrdr_transcript::EventBody::PeerRelayed { from, to, text } => AgentEvent::PeerRelayed {
            from: from.clone(),
            to: to.clone(),
            text: text.clone(),
        },
        hrdr_transcript::EventBody::Steered(text) => AgentEvent::Steered(text.clone()),
    })
}
