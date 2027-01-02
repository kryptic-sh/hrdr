//! The session host: one session's agent, registry, queue, event log and turn
//! state, plus the handle clients drive it through.

use std::collections::HashMap;
use std::path::{
    Path,
    PathBuf,
};
use std::sync::{
    Arc,
    Mutex,
    PoisonError,
    Weak,
};
use std::time::Duration;

use tokio::task::JoinHandle;

use super::AgentRef;
use super::ask::{
    AnswerOutcome,
    AskBroker,
};
use super::events::HostEvents;
use super::stream;
use super::turns;
use super::types::{
    AskId,
    AskReply,
    CommandAck,
    EventCursor,
    FailureKind,
    PendingAsk,
    Persistence,
    PromptContext,
    SessionCommand,
    SessionError,
    SessionEventBody,
    SessionId,
    SessionPolicy,
    SessionReport,
    SessionSnapshot,
    SessionStatus,
    SubmitOutcome,
    TurnOutcome,
    WaitOutcome,
};
use super::wait;
use crate::{
    AgentHandle,
    AgentRegistry,
    InputRefused,
    MAIN_KEY,
    Mailbox,
    ModelRef,
    SessionNaming,
    SessionState,
    SessionStore,
    Steer,
    SubmitReservation,
};

/// The key a live host is held under: its normalized working directory and its
/// session id. Session ids are only unique within a working directory, so the
/// same slug in two directories must not collide in the live table.
pub(super) type LiveKey = (String, SessionId);

/// Every live host a [`crate::SessionService`] started, keyed by
/// `(cwd_key, id)`.
pub(super) type LiveHosts = Arc<Mutex<HashMap<LiveKey, Arc<SessionHost>>>>;

/// Normalize a working directory to the identity the live table keys it by:
/// the normalized path, not its folder slug, since two cwds can share a slug.
pub(super) fn cwd_key(cwd: &Path) -> String {
    crate::normalize_cwd(&cwd.display().to_string(), cfg!(windows)).into_owned()
}

/// The live-table key for `id` under `cwd`.
pub(super) fn live_key(cwd: &Path, id: &SessionId) -> LiveKey {
    (cwd_key(cwd), id.clone())
}

/// The pieces `SessionHost::new` assembles.
pub(super) struct HostParts {
    pub(super) id: SessionId,
    pub(super) cwd: PathBuf,
    pub(super) model: ModelRef,
    pub(super) registry: AgentRegistry,
    pub(super) mailbox: Arc<Mailbox>,
    pub(super) agent: AgentHandle,
    pub(super) events: Arc<HostEvents>,
    pub(super) ask: AskBroker,
    pub(super) live_hosts: Weak<Mutex<HashMap<LiveKey, Arc<SessionHost>>>>,
    pub(super) session_open_lock: Option<crate::SessionLock>,
    pub(super) session_id_reservation: Option<crate::Reservation>,
    pub(super) persistence: Persistence,
    pub(super) wait_for_subagents: bool,
    /// Whether the host owns the background wait and follow-up turn launch. A
    /// frontend that still owns those attaches with this unset.
    pub(super) attached: bool,
    pub(super) idle_nudge_timeout_secs: Option<u64>,
    pub(super) profile: Option<String>,
    pub(super) naming: SessionNaming,
    pub(super) unix_style_paths: bool,
    pub(super) policy: SessionPolicy,
    pub(super) trusted: bool,
    pub(super) max_cost_usd: Option<f64>,
    pub(super) redaction_secrets: Vec<String>,
    pub(super) session_state: SessionState,
    /// The session store this host reads and writes its session files under.
    pub(super) sessions: SessionStore,
}

/// One running turn and the registry generation it reserved.
pub(super) struct RunningTurn {
    pub(super) id: u64,
    pub(super) generation: u64,
    pub(super) handle: Option<JoinHandle<()>>,
}

pub(super) struct HostState {
    pub(super) status: SessionStatus,
    pub(super) last_turn: Option<TurnOutcome>,
    pub(super) updated_at_ms: i64,
    pub(super) next_turn_id: u64,
    pub(super) turns: HashMap<AgentRef, RunningTurn>,
    pub(super) closed: bool,
    pub(super) wait_task: bool,
}

impl HostState {
    fn new() -> Self {
        Self {
            status: SessionStatus::Idle,
            last_turn: None,
            updated_at_ms: now_ms(),
            next_turn_id: 1,
            turns: HashMap::new(),
            closed: false,
            wait_task: false,
        }
    }
}

fn status_for(state: &HostState) -> SessionStatus {
    let turn = state
        .turns
        .get(&AgentRef::Main)
        .or_else(|| state.turns.values().next());
    match turn {
        Some(turn) => SessionStatus::Running { turn: turn.id },
        None => SessionStatus::Idle,
    }
}

/// The host side of one session.
pub(super) struct SessionHost {
    pub(super) id: SessionId,
    pub(super) cwd: PathBuf,
    pub(super) live_key: LiveKey,
    pub(super) model: ModelRef,
    pub(super) registry: AgentRegistry,
    pub(super) mailbox: Arc<Mailbox>,
    pub(super) agent: AgentHandle,
    pub(super) events: Arc<HostEvents>,
    pub(super) ask: AskBroker,
    pub(super) live_hosts: Weak<Mutex<HashMap<LiveKey, Arc<SessionHost>>>>,
    pub(super) persistence: Persistence,
    pub(super) wait_for_subagents: bool,
    pub(super) attached: bool,
    pub(super) idle_nudge_timeout_secs: Option<u64>,
    pub(super) profile: Option<String>,
    pub(super) naming: SessionNaming,
    pub(super) unix_style_paths: bool,
    pub(super) policy: SessionPolicy,
    pub(super) trusted: bool,
    pub(super) max_cost_usd: Option<f64>,
    /// Configured credentials redacted from provider errors and event messages.
    pub(super) redaction_secrets: Vec<String>,
    /// The session store this host reads and writes its session files under.
    pub(super) sessions: SessionStore,
    pub(super) session_state: Mutex<SessionState>,
    pub(super) state: Mutex<HostState>,
    /// Serialises ask answers against the close's `Closed` seal: `false` until
    /// `SessionEventBody::Closed` is emitted, then `true` forever.
    event_gate: Mutex<bool>,
    /// One per-agent lock serialising submit, cancel and turn settlement, so a
    /// racing command cannot reserve a turn mid-cancel or overwrite the turn
    /// that is finishing.
    turn_locks: Mutex<HashMap<AgentRef, Arc<tokio::sync::Mutex<()>>>>,
    close_result: tokio::sync::Mutex<Option<Result<Vec<String>, SessionError>>>,
    /// Serialises the turn-end save against the final close save, so a turn-end
    /// `persist(false)` can never land after `close()`'s `persist(true)`.
    persist_lock: tokio::sync::Mutex<()>,
    session_open_lock: Mutex<Option<crate::SessionLock>>,
    session_id_reservation: Mutex<Option<crate::Reservation>>,
}

impl SessionHost {
    /// Assemble a started host.
    pub(super) fn new(parts: HostParts) -> Self {
        let live_key = live_key(&parts.cwd, &parts.id);
        Self {
            id: parts.id,
            cwd: parts.cwd,
            live_key,
            model: parts.model,
            registry: parts.registry,
            mailbox: parts.mailbox,
            agent: parts.agent,
            events: parts.events,
            ask: parts.ask,
            live_hosts: parts.live_hosts,
            persistence: parts.persistence,
            wait_for_subagents: parts.wait_for_subagents,
            attached: parts.attached,
            idle_nudge_timeout_secs: parts.idle_nudge_timeout_secs,
            profile: parts.profile,
            naming: parts.naming,
            unix_style_paths: parts.unix_style_paths,
            policy: parts.policy,
            trusted: parts.trusted,
            max_cost_usd: parts.max_cost_usd,
            redaction_secrets: parts.redaction_secrets,
            sessions: parts.sessions,
            session_state: Mutex::new(parts.session_state),
            state: Mutex::new(HostState::new()),
            event_gate: Mutex::new(false),
            turn_locks: Mutex::new(HashMap::new()),
            close_result: tokio::sync::Mutex::new(None),
            persist_lock: tokio::sync::Mutex::new(()),
            session_open_lock: Mutex::new(parts.session_open_lock),
            session_id_reservation: Mutex::new(parts.session_id_reservation),
        }
    }

    /// Apply one client command to this session.
    ///
    /// # Errors
    ///
    /// [`SessionError::Closed`] when the host has closed, checked both before
    /// and after taking the agent's turn lock.
    pub(super) async fn command(
        self: &Arc<Self>,
        command: SessionCommand,
    ) -> Result<CommandAck, SessionError> {
        if self.is_closed() {
            return Err(SessionError::Closed);
        }
        match command {
            SessionCommand::Submit { to, steer } => {
                self.submit(to, steer).await.map(|(ack, _)| ack)
            }
            SessionCommand::Cancel { to, restore_queued } => {
                self.cancel_command(to, restore_queued).await
            }
            SessionCommand::Answer { id, reply } => self.answer(id, reply),
        }
    }

    /// Launch a turn on the main agent from queued input, an owed report or no
    /// opener. Only an attached in-process host serves this; `Ok(None)` when
    /// the agent is already running or compacting, `Ok(Some(generation))` with
    /// the exact registry turn generation it reserved.
    ///
    /// # Errors
    ///
    /// Returns [`SessionError::Refused`] when the host is not an attached
    /// host, [`SessionError::Closed`] when it closed, [`SessionError::Unknown`]
    /// when the main agent is missing, or the turn launch's own error.
    pub(super) async fn launch_main(self: &Arc<Self>) -> Result<Option<u64>, SessionError> {
        if !self.attached {
            return Err(SessionError::Refused(
                "launch_main is only available on an attached host".to_string(),
            ));
        }
        if self.is_closed() {
            return Err(SessionError::Closed);
        }
        let to = AgentRef::Main;
        let Some(key) = stream::key_for_agent_ref(&self.registry, &to) else {
            return Err(SessionError::Unknown);
        };
        let lock = self.turn_lock(&to);
        let _turn_guard = lock.lock().await;
        let (turn_id, generation) = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if state.closed {
                return Err(SessionError::Closed);
            }
            let Some(generation) = self.registry.reserve_launch_turn(key) else {
                return Ok(None);
            };
            let turn_id = state.next_turn_id;
            state.next_turn_id = state.next_turn_id.saturating_add(1);
            state.turns.insert(
                to.clone(),
                RunningTurn {
                    id: turn_id,
                    generation,
                    handle: None,
                },
            );
            state.status = SessionStatus::Running { turn: turn_id };
            state.updated_at_ms = now_ms();
            (turn_id, generation)
        };
        self.arm_turn(to, key, generation, turn_id)?;
        Ok(Some(generation))
    }

    /// Submit a main-agent steer and report the exact registry turn generation
    /// reserved when the agent was idle.
    pub(super) async fn submit_main(
        self: &Arc<Self>,
        steer: Steer,
    ) -> Result<(CommandAck, Option<u64>), SessionError> {
        if !self.attached {
            return Err(SessionError::Refused(
                "submit_main is only available on an attached host".to_string(),
            ));
        }
        self.submit(AgentRef::Main, steer).await
    }

    /// Deliver the first valid answer to pending ask `id` and close it. A stale
    /// or duplicate answer is refused without disturbing any other ask. An
    /// answer racing `close()` either emits `AskClosed` before `Closed` or is
    /// refused with [`SessionError::Closed`].
    ///
    /// A blocking ask's answer reaches its waiting tool; a queued question's
    /// answer is delivered to the asking agent as a message
    /// ([`Self::deliver_question_answer`]).
    pub(super) fn answer(
        self: &Arc<Self>,
        id: AskId,
        reply: AskReply,
    ) -> Result<CommandAck, SessionError> {
        let sealed = self
            .event_gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if *sealed || self.is_closed() {
            return Err(SessionError::Closed);
        }
        let ack = match self.ask.answer(id, reply) {
            AnswerOutcome::Answered => {
                self.events.push(SessionEventBody::AskClosed { id });
                CommandAck::Answered
            }
            AnswerOutcome::QuestionAnswered { ask, reply } => {
                self.events.push(SessionEventBody::AskClosed { id });
                self.deliver_question_answer(ask, reply);
                CommandAck::Answered
            }
            AnswerOutcome::Unknown => CommandAck::Refused(SessionError::Unknown),
            AnswerOutcome::Invalid => CommandAck::Refused(SessionError::Refused(
                "ask option is out of range".to_string(),
            )),
        };
        drop(sealed);
        Ok(ack)
    }

    /// Deliver the answer to a queued question to the agent that asked, as a
    /// user-origin message naming the question. The turn the question was asked
    /// in is long over, so the message either steers a running turn or starts
    /// the agent's next one; an answer that cannot be delivered is reported,
    /// never dropped silently.
    fn deliver_question_answer(self: &Arc<Self>, ask: PendingAsk, reply: AskReply) {
        let text = super::ask::question_answer_message(&ask, &reply);
        // Only the main agent is asked questions: a delegated agent registers no
        // `ask` tool, and its blocking asks (guardrail, provider permission)
        // carry a reply straight back to the waiting tool call.
        if !matches!(ask.agent, AgentRef::Main) {
            self.notice_undelivered_answer(&ask, "a delegated agent is never asked a question");
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            self.notice_undelivered_answer(&ask, "no async runtime is available to deliver it");
            return;
        };
        let host = Arc::clone(self);
        runtime.spawn(async move {
            let failure = match host.submit(AgentRef::Main, Steer::plain(text)).await {
                Ok((CommandAck::Accepted { .. }, _)) => None,
                Ok((CommandAck::Refused(error), _)) => Some(error.to_string()),
                Ok((other, _)) => Some(format!("the answer was not accepted: {other:?}")),
                Err(error) => Some(error.to_string()),
            };
            if let Some(reason) = failure {
                host.notice_undelivered_answer(&ask, &reason);
            }
        });
    }

    /// Record a notice on the main agent that a question's answer could not be
    /// delivered, so the user learns it was not dropped in silence.
    fn notice_undelivered_answer(&self, ask: &PendingAsk, reason: &str) {
        self.registry.record(
            MAIN_KEY,
            crate::AgentEvent::Notice(format!(
                "question#{} was answered, but the answer could not be delivered to the agent \
                 that asked: {reason}",
                ask.id
            )),
        );
    }

    /// Emit `AskClosed` unless the event log is already sealed by `Closed`.
    fn emit_ask_closed(&self, id: AskId) {
        let sealed = self
            .event_gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !*sealed {
            self.events.push(SessionEventBody::AskClosed { id });
        }
    }

    /// The per-agent turn-control lock: held across a submit's reservation, a
    /// cancel's settle-and-drain, and a turn's finish, so those never interleave
    /// for one agent.
    pub(super) fn turn_lock(&self, agent: &AgentRef) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self
            .turn_locks
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Arc::clone(
            locks
                .entry(agent.clone())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
    }

    /// Submit a steer to `to`, reserving and launching a turn when it is idle.
    async fn submit(
        self: &Arc<Self>,
        to: AgentRef,
        steer: Steer,
    ) -> Result<(CommandAck, Option<u64>), SessionError> {
        if matches!(to, AgentRef::Sub(_)) {
            return Ok((
                CommandAck::Refused(SessionError::Refused(
                    "sub-agent submit is not supported yet".to_string(),
                )),
                None,
            ));
        }
        let Some(key) = stream::key_for_agent_ref(&self.registry, &to) else {
            return Ok((CommandAck::Refused(SessionError::Unknown), None));
        };
        let lock = self.turn_lock(&to);
        let _turn_guard = lock.lock().await;
        let envelope = crate::Envelope::user(steer);
        let (turn_id, generation) = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if state.closed {
                return Err(SessionError::Closed);
            }
            match self.registry.submit_and_reserve(key, envelope) {
                Ok(SubmitReservation::Queued) => {
                    state.updated_at_ms = now_ms();
                    return Ok((
                        CommandAck::Accepted {
                            submit: SubmitOutcome::Queued,
                        },
                        None,
                    ));
                }
                Ok(SubmitReservation::Reserved { generation }) => {
                    let turn_id = state.next_turn_id;
                    state.next_turn_id = state.next_turn_id.saturating_add(1);
                    state.turns.insert(
                        to.clone(),
                        RunningTurn {
                            id: turn_id,
                            generation,
                            handle: None,
                        },
                    );
                    state.status = SessionStatus::Running { turn: turn_id };
                    state.updated_at_ms = now_ms();
                    (turn_id, generation)
                }
                Err(refused) => {
                    return Ok((CommandAck::Refused(map_input_refused(refused)), None));
                }
            }
        };
        if let Err(error) = self.arm_turn(to, key, generation, turn_id) {
            return Ok((CommandAck::Refused(error), None));
        }
        Ok((
            CommandAck::Accepted {
                submit: SubmitOutcome::Started,
            },
            Some(generation),
        ))
    }

    /// Spawn the task for a registered turn and attach its handle outside the
    /// state lock. If the turn was cancelled or the host closed before the
    /// handle is attached, abort the task (it has not been released to run yet)
    /// and settle its reservation. A launch failure is recorded as a failed
    /// turn and returned so the caller can refuse the command.
    ///
    /// A turn that is released emits [`SessionEventBody::TurnStarted`] before it
    /// runs, so a frontend that did not submit it — the answer to a queued
    /// question, a follow-up it left to the host — learns the turn is in flight.
    pub(super) fn arm_turn(
        self: &Arc<Self>,
        to: AgentRef,
        key: u64,
        generation: u64,
        turn_id: u64,
    ) -> Result<(), SessionError> {
        let (handle, go) = match turns::launch_turn(self, to.clone(), key, generation, turn_id) {
            Ok(launched) => launched,
            Err(()) => {
                let message = "no async runtime is available to launch the turn".to_string();
                let outcome = TurnOutcome::Failed {
                    kind: FailureKind::Config,
                    message: message.clone(),
                    panicked: false,
                };
                {
                    let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                    if state
                        .turns
                        .get(&to)
                        .is_some_and(|turn| turn.id == turn_id && turn.generation == generation)
                    {
                        state.turns.remove(&to);
                    }
                    if matches!(to, AgentRef::Main) {
                        state.last_turn = Some(outcome.clone());
                    }
                    state.status = status_for(&state);
                    state.updated_at_ms = now_ms();
                }
                self.registry.end_turn_for_generation(key, generation);
                self.events.push(SessionEventBody::TurnEnded {
                    agent: to,
                    outcome,
                    generation,
                });
                return Err(SessionError::Config(message));
            }
        };
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let armed = !state.closed
            && state
                .turns
                .get(&to)
                .is_some_and(|turn| turn.id == turn_id && turn.generation == generation);
        if armed {
            if let Some(turn) = state.turns.get_mut(&to) {
                turn.handle = Some(handle);
            }
            // Before the release below: the turn's own records follow this in
            // the log, so a reader sees the start before anything it produced.
            self.events.push(SessionEventBody::TurnStarted {
                agent: to.clone(),
                generation,
            });
            drop(state);
            let _ = go.send(());
        } else {
            // `cancel_agent` / `close` already recorded this turn's
            // `TurnEnded(Cancelled)`, so do not push a duplicate here.
            state.status = status_for(&state);
            state.updated_at_ms = now_ms();
            drop(state);
            handle.abort();
            self.registry.end_turn_for_generation(key, generation);
        }
        Ok(())
    }

    /// Cancel `to`'s running turn and drain its queued user input.
    async fn cancel_command(
        &self,
        to: AgentRef,
        restore_queued: bool,
    ) -> Result<CommandAck, SessionError> {
        if matches!(to, AgentRef::Sub(_)) {
            return Ok(CommandAck::Refused(SessionError::Refused(
                "sub-agent cancel is not supported yet".to_string(),
            )));
        }
        let Some(key) = stream::key_for_agent_ref(&self.registry, &to) else {
            return Ok(CommandAck::Refused(SessionError::Unknown));
        };
        // Hold the agent's turn lock until the cancel has aborted the turn,
        // drained the queue and recorded its outcome: a concurrent submit waits
        // here instead of queueing into the drain or opening a turn the drain
        // then strands.
        let lock = self.turn_lock(&to);
        let _turn_guard = lock.lock().await;
        if self.is_closed() {
            return Err(SessionError::Closed);
        }
        Ok(self.cancel_agent_locked(to, key, restore_queued).await)
    }

    /// Cancel `to`'s running turn during [`Self::close`], where the host is
    /// already marked closed.
    async fn cancel_agent(&self, to: AgentRef, restore_queued: bool) -> CommandAck {
        if matches!(to, AgentRef::Sub(_)) {
            return CommandAck::Cancelled {
                restored: Vec::new(),
            };
        }
        let Some(key) = stream::key_for_agent_ref(&self.registry, &to) else {
            return CommandAck::Cancelled {
                restored: Vec::new(),
            };
        };
        let lock = self.turn_lock(&to);
        let _turn_guard = lock.lock().await;
        self.cancel_agent_locked(to, key, restore_queued).await
    }

    async fn cancel_agent_locked(
        &self,
        to: AgentRef,
        key: u64,
        restore_queued: bool,
    ) -> CommandAck {
        let running = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let running = state.turns.remove(&to);
            if running.is_some() {
                state.status = SessionStatus::Cancelling;
                state.updated_at_ms = now_ms();
            }
            running
        };
        let mut had_turn = false;
        let mut cancelled_generation = 0;
        if let Some(running) = running {
            had_turn = true;
            let RunningTurn {
                generation, handle, ..
            } = running;
            cancelled_generation = generation;
            if let Some(handle) = handle {
                handle.abort();
                let _ = handle.await;
            }
            let _ = self.registry.end_open_tools(key, "interrupted");
            self.registry.end_turn_for_generation(key, generation);
        }
        let restored = if restore_queued && self.attached {
            // An attached frontend's flush keeps the whole queue, origins and
            // order included, for its relaunched turn.
            Vec::new()
        } else {
            // Cancel pops only the user's own input; every special delivery
            // (peers, tool reports, harness notes, orchestrator instructions)
            // stays queued for the next turn.
            let drain = self.registry.take_pending_for_cancel(key);
            if restore_queued {
                drain
                    .user
                    .into_iter()
                    .map(|envelope| envelope.body)
                    .collect()
            } else {
                Vec::new()
            }
        };
        for id in self.ask.settle_agent(&to) {
            self.emit_ask_closed(id);
        }
        if had_turn {
            self.record_turn_end(&to, TurnOutcome::Cancelled, cancelled_generation);
            if matches!(to, AgentRef::Main) {
                self.persist_turn_end().await;
            }
        }
        CommandAck::Cancelled { restored }
    }

    /// Persist a turn-end/cancel state unless the host has already closed: the
    /// final close save owns `clean_shutdown: true` and must never be overwritten
    /// by a racing turn-end `persist(false)`.
    async fn persist_turn_end(&self) {
        if !matches!(self.persistence, Persistence::Save) {
            return;
        }
        let _guard = self.persist_lock.lock().await;
        if self.is_closed() {
            return;
        }
        self.persist_and_report(false).await;
    }

    /// Record a finished turn's outcome when it is still the one owning `agent`,
    /// and reserve a follow-up turn when input is still queued for it.
    ///
    /// The agent's turn lock keeps a racing submit or cancel from observing a
    /// half-settled turn. The registry turn is ended after the state lock is
    /// released (ending it flushes the transcript), then the state lock is
    /// re-acquired to decide the follow-up and publish the outcome. A failed
    /// turn or a closing host starts no follow-up.
    pub(super) async fn finish_turn(
        self: &Arc<Self>,
        agent: &AgentRef,
        key: u64,
        turn_id: u64,
        generation: u64,
        outcome: TurnOutcome,
    ) {
        let lock = self.turn_lock(agent);
        let _turn_guard = lock.lock().await;
        {
            let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let matches = state
                .turns
                .get(agent)
                .is_some_and(|turn| turn.id == turn_id && turn.generation == generation);
            if !matches {
                return;
            }
        }
        self.registry.end_turn(key);
        let mut follow: Option<(u64, u64)> = None;
        let mut start_wait = false;
        let mut waiting = false;
        {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if matches!(agent, AgentRef::Main) {
                state.last_turn = Some(outcome.clone());
            }
            let failed = matches!(outcome, TurnOutcome::Failed { .. });
            if !state.closed
                && !failed
                && !self.attached
                && let Some(next_generation) = self.registry.reserve_queued_turn(key)
            {
                let next_id = state.next_turn_id;
                state.next_turn_id = state.next_turn_id.saturating_add(1);
                state.turns.insert(
                    agent.clone(),
                    RunningTurn {
                        id: next_id,
                        generation: next_generation,
                        handle: None,
                    },
                );
                state.status = SessionStatus::Running { turn: next_id };
                state.updated_at_ms = now_ms();
                follow = Some((next_id, next_generation));
            } else {
                state.turns.remove(agent);
                state.status = status_for(&state);
                state.updated_at_ms = now_ms();
                start_wait = !state.closed
                    && !failed
                    && !self.attached
                    && matches!(agent, AgentRef::Main)
                    && (self.wait_for_subagents
                        || matches!(self.persistence, Persistence::Ephemeral));
            }
            if start_wait {
                waiting = wait::prepare_locked(self, &mut state);
            }
            self.events.push(SessionEventBody::TurnEnded {
                agent: agent.clone(),
                outcome,
                generation,
            });
        }
        if matches!(agent, AgentRef::Main) {
            self.persist_turn_end().await;
        }
        if let Some((next_id, generation)) = follow {
            let _ = self.arm_turn(agent.clone(), key, generation, next_id);
        } else if waiting {
            wait::spawn(self);
        }
    }

    /// Store a turn outcome and emit its `TurnEnded` event.
    pub(super) fn record_turn_end(&self, agent: &AgentRef, outcome: TurnOutcome, generation: u64) {
        {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if matches!(agent, AgentRef::Main) {
                state.last_turn = Some(outcome.clone());
            }
            state.status = status_for(&state);
            state.updated_at_ms = now_ms();
            self.events.push(SessionEventBody::TurnEnded {
                agent: agent.clone(),
                outcome,
                generation,
            });
        }
    }

    /// The session's current snapshot.
    pub(super) fn snapshot(&self) -> SessionSnapshot {
        let (status, last_turn, updated_at_ms) = {
            let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            (
                state.status.clone(),
                state.last_turn.clone(),
                state.updated_at_ms,
            )
        };
        let usage = self.session_usage();
        let cost_usd = usage.cost_usd;
        let cost_partial = usage.cost_partial;
        SessionSnapshot {
            id: self.id.clone(),
            cwd: self.cwd.clone(),
            model: self.model.clone(),
            status,
            queued: self.mailbox.waiting().len(),
            last_turn,
            event_head: self.events.head(),
            updated_at_ms,
            usage,
            cost_usd,
            cost_partial,
            max_cost_usd: self.max_cost_usd,
            policy: self.policy.clone(),
            trusted: self.trusted,
            pending_asks: self.ask.pending(),
        }
    }

    /// The main agent's usage with the session's shared spend folded in.
    fn session_usage(&self) -> crate::AgentUsage {
        let mut usage = self.registry.usage(MAIN_KEY).unwrap_or_default();
        self.registry.fold_session_spend(&mut usage);
        usage
    }

    /// The session's report from `from` (zero for the whole log): final text,
    /// last turn outcome, usage and any failed tool or turn error.
    pub(super) fn report(&self, from: EventCursor) -> SessionReport {
        let (events, missed_events) = self.events.since(from);
        let mut final_text = String::new();
        let mut turn_end = None;
        let mut tool_error: Option<String> = None;
        let mut failed_in_turn = false;
        for event in &events {
            match &event.body {
                SessionEventBody::Record {
                    agent: AgentRef::Main,
                    record,
                } => match &record.body {
                    hrdr_transcript::EventBody::Text(text) => final_text.push_str(text),
                    hrdr_transcript::EventBody::Steered(_) => {
                        final_text.clear();
                        tool_error = None;
                        failed_in_turn = false;
                    }
                    hrdr_transcript::EventBody::ToolStart { .. }
                    | hrdr_transcript::EventBody::PeerDelivered { .. } => final_text.clear(),
                    hrdr_transcript::EventBody::ToolEnd {
                        name, ok, result, ..
                    } => {
                        final_text.clear();
                        if !ok {
                            tool_error = Some(format!("tool `{name}` failed: {result}"));
                            failed_in_turn = true;
                        }
                    }
                    hrdr_transcript::EventBody::Reasoning(_)
                    | hrdr_transcript::EventBody::ToolOutput { .. }
                    | hrdr_transcript::EventBody::Notice(_)
                    | hrdr_transcript::EventBody::PeerRelayed { .. } => {}
                },
                SessionEventBody::TurnEnded {
                    agent: AgentRef::Main,
                    outcome,
                    ..
                } => {
                    if matches!(outcome, TurnOutcome::Ended(_)) && !failed_in_turn {
                        tool_error = None;
                    }
                    failed_in_turn = false;
                    turn_end = Some(outcome.clone());
                }
                _ => {}
            }
        }
        if from == EventCursor::new(0)
            && events.is_empty()
            && let Ok(history) = self.history(&AgentRef::Main)
        {
            for record in &history {
                if let Some(body) = record.as_transcript() {
                    match body {
                        hrdr_transcript::EventBody::Text(text) => final_text.push_str(&text),
                        hrdr_transcript::EventBody::Steered(_)
                        | hrdr_transcript::EventBody::ToolStart { .. }
                        | hrdr_transcript::EventBody::ToolEnd { .. }
                        | hrdr_transcript::EventBody::PeerDelivered { .. } => final_text.clear(),
                        hrdr_transcript::EventBody::Reasoning(_)
                        | hrdr_transcript::EventBody::ToolOutput { .. }
                        | hrdr_transcript::EventBody::Notice(_)
                        | hrdr_transcript::EventBody::PeerRelayed { .. } => {}
                    }
                }
            }
        }
        let error = match turn_end.as_ref() {
            Some(TurnOutcome::Failed { message, .. }) => Some(message.clone()),
            _ => tool_error,
        };
        let usage = self.session_usage();
        let cost_usd = usage.cost_usd;
        let cost_partial = usage.cost_partial;
        SessionReport {
            final_text,
            from_cursor: from,
            turn_end,
            usage,
            cost_usd,
            cost_partial,
            error,
            missed_events,
        }
    }

    /// Wait for events after `from`, at most `timeout`, returning a bounded page
    /// and the snapshot taken after it.
    pub(super) async fn wait(
        &self,
        from: EventCursor,
        timeout: Duration,
    ) -> Result<WaitOutcome, SessionError> {
        // A closed host still serves events up to and including `Closed`; once
        // the caller has reached the head, there is nothing left to wait for.
        if self.is_closed() && from >= self.events.head() {
            return Err(SessionError::Closed);
        }
        let page = self.events.wait(from, timeout).await;
        if page.events.is_empty() && self.is_closed() && from >= self.events.head() {
            return Err(SessionError::Closed);
        }
        Ok(WaitOutcome {
            events: page.events,
            next: page.next,
            snapshot: self.snapshot(),
            turn_ended: page.turn_ended,
            timed_out: page.timed_out,
            has_more: page.has_more,
            missed_events: page.missed_events,
        })
    }

    /// Whether this host's session has been closed.
    pub(super) fn is_closed(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .closed
    }

    /// Whether any agent turn is currently running on this host.
    pub(super) fn has_running_turns(&self) -> bool {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        !state.turns.is_empty()
    }

    /// Close the host: cancel every running turn until none is left, persist the
    /// final session state, retire the session's agent (stops background work,
    /// MCP/LSP/ACP servers and hooks, and releases the registry's handle on it),
    /// run `SessionEnd` once, emit [`SessionEventBody::Closed`], remove this
    /// session from the service's live table and release its open lock.
    pub(super) async fn close(&self) -> Result<Vec<String>, SessionError> {
        let mut slot = self.close_result.lock().await;
        if let Some(done) = slot.clone() {
            return done;
        }
        if self.attached {
            self.detach_attached();
            let done: Result<Vec<String>, SessionError> = Ok(Vec::new());
            *slot = Some(done.clone());
            return done;
        }
        {
            let _gate = self
                .event_gate
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.closed = true;
            state.updated_at_ms = now_ms();
        }
        self.ask.stop_task();
        loop {
            let targets: Vec<AgentRef> = {
                let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                state.turns.keys().cloned().collect()
            };
            if targets.is_empty() {
                break;
            }
            for target in targets {
                let _ = self.cancel_agent(target, false).await;
            }
        }
        {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.status = status_for(&state);
            state.updated_at_ms = now_ms();
        }
        if !self.attached {
            self.mailbox.close();
            self.registry.set_ask_queue(None);
        }
        let notes = {
            let mut guard = self.agent.lock().await;
            if !self.attached {
                guard.set_ask_queue(None);
            }
            guard
                .run_session_hooks(hrdr_tools::HookEvent::SessionEnd)
                .await
        };
        for note in &notes {
            self.registry
                .record(MAIN_KEY, crate::AgentEvent::Notice(note.clone()));
        }
        // SessionEnd notices are recorded before the final save so the saved
        // transcript carries them; the persist lock keeps a racing turn-end
        // `persist(false)` from landing after this `persist(true)`.
        let persist_result = {
            let _guard = self.persist_lock.lock().await;
            self.persist(true).await
        };
        // The queued questions still open are saved by that final write, so
        // they are settled only after it: a resume restores them.
        let closed_asks = self.ask.settle_all();
        for id in closed_asks {
            self.emit_ask_closed(id);
        }
        {
            let mut sealed = self
                .event_gate
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if !*sealed {
                *sealed = true;
                self.events.push(SessionEventBody::Closed);
            }
        }
        self.events.wake();
        // After SessionEnd: stop hooks, background work, servers and release
        // the registry's handle on the agent so its Arc cycle cannot leak.
        if !self.attached {
            self.agent.retire();
            self.registry.set_event_tap(None);
        }
        self.ask.shutdown();
        if let Some(hosts) = self.live_hosts.upgrade() {
            let mut hosts = hosts.lock().unwrap_or_else(PoisonError::into_inner);
            if hosts
                .get(&self.live_key)
                .is_some_and(|current| std::ptr::eq(Arc::as_ptr(current), self))
            {
                hosts.remove(&self.live_key);
            }
        }
        // Release the persisted session's open lock and id reservation now the
        // host is closed.
        let _ = self
            .session_open_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let _ = self
            .session_id_reservation
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let done: Result<Vec<String>, SessionError> = match persist_result {
            Ok(()) => Ok(notes),
            Err(error) => Err(error),
        };
        *slot = Some(done.clone());
        done
    }

    /// The main agent's mailbox, for a local IPC peer to send into.
    pub(super) fn peer_inbox(&self) -> Arc<Mailbox> {
        Arc::clone(&self.mailbox)
    }

    /// Attach the cross-session messaging view the session tools read.
    pub(super) fn set_messaging(
        &self,
        view: tokio::sync::watch::Receiver<Option<Arc<crate::messaging::Messaging>>>,
    ) {
        if self.policy.no_messaging {
            return;
        }
        self.registry
            .set_cross_session_messaging(Some(crate::CrossSessionPeerContext {
                messaging: view,
                peer_discovery: None,
                remote: None,
            }));
    }

    /// Stop an attached host without touching the caller's agent, mailbox,
    /// ask queue or event tap. Its broker stops, pending asks settle with
    /// `AskClosed`, running turns abort, and `Closed` ends its event log.
    pub(super) fn detach_attached(&self) {
        let mut sealed = self
            .event_gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if *sealed {
            return;
        }
        self.ask.stop_task();
        let closed = self.ask.settle_all();
        let drained: Vec<(AgentRef, RunningTurn)> = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if state.closed {
                drop(state);
                self.ask.shutdown();
                return;
            }
            state.closed = true;
            state.status = SessionStatus::Idle;
            state.updated_at_ms = now_ms();
            state.turns.drain().collect()
        };
        for (agent, turn) in drained {
            if let Some(handle) = turn.handle {
                handle.abort();
            }
            if let Some(key) = stream::key_for_agent_ref(&self.registry, &agent) {
                let _ = self.registry.end_open_tools(key, "interrupted");
                self.registry.end_turn_for_generation(key, turn.generation);
            }
        }
        for id in closed {
            self.events.push(SessionEventBody::AskClosed { id });
        }
        *sealed = true;
        self.events.push(SessionEventBody::Closed);
        self.events.wake();
        drop(sealed);
        self.ask.shutdown();
    }
}

impl Drop for SessionHost {
    /// A host dropped without `close()` still stops its broker, retires its
    /// agent and removes itself from the live table; its open-lock and
    /// reservation fields drop and unlock on disk. An attached host only stops
    /// its own broker, leaving the caller's agent, mailbox and event tap alone.
    fn drop(&mut self) {
        if self.attached {
            self.detach_attached();
            return;
        }
        self.ask.shutdown();
        self.agent.retire();
        // Break the registry -> event-tap closure cycle even when close() never ran.
        self.registry.set_event_tap(None);
        if let Some(hosts) = self.live_hosts.upgrade() {
            let mut hosts = hosts.lock().unwrap_or_else(PoisonError::into_inner);
            if hosts
                .get(&self.live_key)
                .is_some_and(|current| std::ptr::eq(Arc::as_ptr(current), &*self))
            {
                hosts.remove(&self.live_key);
            }
        }
    }
}

/// A client's handle to one session host.
#[derive(Clone)]
pub struct SessionHandle {
    pub(super) inner: Arc<SessionHost>,
}

impl SessionHandle {
    pub(super) fn from_host(host: Arc<SessionHost>) -> Self {
        Self { inner: host }
    }

    /// Apply a command to the session.
    ///
    /// # Errors
    ///
    /// [`SessionError::Closed`] when the session is already closed, or any
    /// error the host reports for the command.
    pub async fn command(&self, command: SessionCommand) -> Result<CommandAck, SessionError> {
        Arc::clone(&self.inner).command(command).await
    }

    /// The session's display name: the explicit name it was given, or the
    /// directory-derived default.
    pub fn name(&self) -> String {
        let state = self
            .inner
            .session_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if state.name.trim().is_empty() {
            crate::default_session_name(&self.inner.cwd.display().to_string())
        } else {
            state.name.clone()
        }
    }

    /// The session's current snapshot.
    pub fn snapshot(&self) -> SessionSnapshot {
        self.inner.snapshot()
    }

    /// The session's report from `from_cursor` (zero when omitted): final
    /// assistant text, last turn outcome, usage, cost and any failed tool or
    /// turn error after that cursor.
    pub fn report(&self, from_cursor: Option<EventCursor>) -> SessionReport {
        self.inner
            .report(from_cursor.unwrap_or_else(|| EventCursor::new(0)))
    }

    /// The session's canonical transcript records for `agent`, in order: the
    /// durable JSONL records for a saved session (surviving a resume, with a
    /// torn or malformed line skipped) or, for an ephemeral session, the
    /// records the host has streamed so far.
    ///
    /// # Errors
    ///
    /// Returns a [`SessionError`] if the history cannot be read.
    pub fn history(&self, agent: &AgentRef) -> Result<Vec<hrdr_transcript::Record>, SessionError> {
        self.inner.history(agent)
    }

    /// Wait for events after `from`, returning a bounded page.
    ///
    /// # Errors
    ///
    /// Returns a [`SessionError`] if the wait cannot be served.
    pub async fn wait(
        &self,
        from: EventCursor,
        timeout: Duration,
    ) -> Result<WaitOutcome, SessionError> {
        self.inner.wait(from, timeout).await
    }

    /// Close the session: cancel running turns, persist the final state, run
    /// `SessionEnd` once, record its notes, emit [`SessionEventBody::Closed`],
    /// retire the agent (stopping background work, servers and hooks), stop the
    /// ask broker, remove the host from the service table and release its open
    /// lock. Calling it again returns the same notes without repeating any of
    /// that.
    ///
    /// # Errors
    ///
    /// Returns a [`SessionError`] if closing fails.
    pub async fn close(&self) -> Result<Vec<String>, SessionError> {
        self.inner.close().await
    }

    /// Stop an attached host's broker and turns without touching the agent,
    /// mailbox, ask queue or event tap the caller still owns. A no-op for a
    /// host that owns its session files and lifecycle.
    pub fn detach(&self) {
        if self.inner.attached {
            self.inner.detach_attached();
        }
    }

    /// Launch a turn on the main agent from queued input, an owed report or no
    /// opener. Only an attached in-process host serves this; `Ok(None)` when
    /// the agent is already running or compacting, `Ok(Some(generation))` with
    /// the exact registry turn generation it reserved.
    ///
    /// # Errors
    ///
    /// Returns [`SessionError::Refused`] when the host is not an attached host,
    /// [`SessionError::Closed`] when it closed, [`SessionError::Unknown`] when
    /// the main agent is missing, or the turn launch's own error.
    pub async fn launch_main(&self) -> Result<Option<u64>, SessionError> {
        self.inner.launch_main().await
    }

    /// Submit a main-agent steer and report the exact registry turn generation
    /// reserved when the agent was idle.
    ///
    /// # Errors
    ///
    /// Returns [`SessionError::Refused`] when the host is not an attached host,
    /// [`SessionError::Closed`] when it closed, or any error the host reports
    /// for the submit.
    pub async fn submit_main(
        &self,
        steer: crate::Steer,
    ) -> Result<(CommandAck, Option<u64>), SessionError> {
        self.inner.submit_main(steer).await
    }

    /// Deliver the first valid answer to pending ask `id`.
    ///
    /// # Errors
    ///
    /// Returns [`SessionError::Closed`] when the host is closed; an unknown or
    /// invalid ask is reported in the returned [`CommandAck`].
    pub fn answer_ask(&self, id: AskId, reply: AskReply) -> Result<CommandAck, SessionError> {
        self.inner.answer(id, reply)
    }

    /// Put questions a previous run left open back in the host's queue, so a
    /// client that answers one reaches the agent that asked. Each is announced
    /// on the event log like a freshly asked question; an id already pending is
    /// left alone.
    pub fn restore_asks(&self, asks: Vec<PendingAsk>) {
        self.inner.ask.restore_questions(asks, &self.inner.events);
    }

    /// The main agent's mailbox, for a local IPC peer to send into.
    pub fn peer_inbox(&self) -> Arc<Mailbox> {
        self.inner.peer_inbox()
    }

    /// The session agent's inputs to outgoing-prompt preparation.
    pub async fn prompt_context(&self) -> PromptContext {
        let guard = self.inner.agent.lock().await;
        PromptContext {
            sandbox_policy: guard.sandbox_policy(),
            agent_names: guard.agent_names().to_vec(),
            cwd: guard.cwd(),
            project_instructions: guard.project_instructions(),
            todos: guard.todos_owned(),
            tool_names: guard.skill_tool_names(),
            unix_style_paths: guard.unix_style_paths(),
        }
    }

    /// Attach the cross-session messaging view the session tools read.
    pub fn set_messaging(
        &self,
        view: tokio::sync::watch::Receiver<Option<Arc<crate::messaging::Messaging>>>,
    ) {
        self.inner.set_messaging(view);
    }
}

fn map_input_refused(refused: InputRefused) -> SessionError {
    match refused {
        InputRefused::Unavailable => SessionError::Unknown,
        InputRefused::QueueFull => SessionError::QueueFull,
        InputRefused::TooLarge { bytes } => SessionError::TooLarge { bytes },
    }
}

fn now_ms() -> i64 {
    crate::transcript::now_ms()
}
