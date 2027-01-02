//! ACP session lifecycle: `session/new`, `session/load`, `session/resume`,
//! `session/close`, `session/prompt`, `session/cancel` and the per-session
//! prompt/cancel state over [`SessionHandle`].

use std::collections::HashMap;
use std::path::{
    Path,
    PathBuf,
};
use std::sync::{
    Arc,
    Mutex,
    PoisonError,
};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::Deserialize;
use serde_json::{
    Value,
    json,
};

use super::replay;
use super::translate::{
    OutgoingUpdate,
    UpdateTranslator,
    child_session_id,
    plan_entries,
    prompt_content,
    retry_notice,
    stop_reason,
    subagent_update,
    usage_state,
};
use super::{
    RpcError,
    ServerState,
    permission,
};
use crate::acp::{
    ACP_BUDGET_EXCEEDED_CODE,
    SessionNewResult,
    SessionPromptParams,
    SessionResumeResult,
    StopReason,
};
use crate::session_host::TurnOutcome;
use crate::{
    AgentEvent,
    AgentRef,
    AskId,
    AskReply,
    CommandAck,
    FailureKind,
    Narrowing,
    PendingAsk,
    Persistence,
    ResumeOptions,
    SessionCommand,
    SessionError,
    SessionEventBody,
    SessionHandle,
    SessionId,
    SessionSpec,
    SessionStatus,
    Steer,
    SubagentId,
    TrustMode,
};

/// How long one `SessionHandle::wait` call parks before the prompt loop checks
/// cancellation state again.
const PROMPT_WAIT_TIMEOUT: Duration = Duration::from_secs(1);

/// Liveness backstop for the ask watcher's `SessionHandle::wait` call: the
/// wait already returns as soon as an event lands, so this only bounds how
/// long the watcher stays parked over a quiet session.
const ASK_WATCH_TIMEOUT: Duration = Duration::from_secs(60);

/// Parameters accepted by `session/new`. Extra ACP fields such as
/// `additionalDirectories` or `systemPrompt` are ignored.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct SessionNewRequest {
    pub(super) cwd: String,
    #[serde(default)]
    pub(super) mcp_servers: Vec<Value>,
}

/// Parameters accepted by `session/load` and `session/resume`. Extra ACP
/// fields such as `_meta` are ignored.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct SessionRestoreRequest {
    pub(super) session_id: String,
    pub(super) cwd: String,
    #[serde(default)]
    pub(super) mcp_servers: Vec<Value>,
}

/// One ACP session and its in-flight prompt/cancel state.
pub(super) struct AcpSession {
    pub(super) id: String,
    pub(super) handle: SessionHandle,
    prompt_state: Mutex<PromptState>,
    /// The ACP child sessions this session has announced, each with its own
    /// translator. A detached child outlives the prompt turn that spawned it,
    /// so the set is kept for the session's life: a child is announced once
    /// and its tool calls keep their start and end across prompt turns.
    children: Mutex<HashMap<SubagentId, UpdateTranslator>>,
}

#[derive(Default)]
struct PromptState {
    active: bool,
    submitted: bool,
    cancel_requested: bool,
    cancel_before_submit: bool,
}

impl AcpSession {
    fn new(handle: SessionHandle, id: String) -> Self {
        Self {
            id,
            handle,
            prompt_state: Mutex::new(PromptState::default()),
            children: Mutex::new(HashMap::new()),
        }
    }

    /// Mark a prompt active unless another one already is.
    fn try_begin_prompt(&self) -> bool {
        let mut state = self
            .prompt_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if state.active {
            return false;
        }
        state.active = true;
        state.submitted = false;
        state.cancel_requested = false;
        state.cancel_before_submit = false;
        true
    }

    fn finish_prompt(&self) {
        let mut state = self
            .prompt_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        state.active = false;
        state.submitted = false;
        state.cancel_requested = false;
        state.cancel_before_submit = false;
    }

    /// Record a client cancel request while a prompt is active.
    pub(super) fn request_cancel(&self) {
        let mut state = self
            .prompt_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if state.active {
            state.cancel_requested = true;
            if !state.submitted {
                state.cancel_before_submit = true;
            }
        }
    }

    fn mark_submitted(&self) {
        let mut state = self
            .prompt_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if state.active {
            state.submitted = true;
        }
    }

    fn take_cancel_before_submit(&self) -> bool {
        let mut state = self
            .prompt_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        std::mem::take(&mut state.cancel_before_submit)
    }

    fn is_cancel_requested(&self) -> bool {
        self.prompt_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .cancel_requested
    }

    /// Whether a `session/prompt` loop is currently reading this session's
    /// events and can bridge its asks.
    pub(super) fn is_prompt_active(&self) -> bool {
        self.prompt_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .active
    }

    /// Answer every blocking ask still open as cancelled now that no prompt
    /// loop is reading the session's events: a guardrail or provider-permission
    /// ask waits for the client through that loop, and with the loop gone the
    /// tool would wait forever. A queued question is left pending: its answer
    /// arrives out-of-band as a message to the asking agent, so the client's
    /// `elicitation/create` stays answerable after the turn that asked it.
    fn fail_closed_open_asks(&self) {
        let pending: Vec<PendingAsk> = self
            .handle
            .snapshot()
            .pending_asks
            .into_iter()
            .filter(|ask| ask.kind.is_blocking())
            .collect();
        if pending.is_empty() {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let handle = self.handle.clone();
        runtime.spawn(async move {
            answer_cancelled(&handle, &pending).await;
        });
    }
}

/// Answer every ask in `asks` as cancelled.
async fn answer_cancelled(handle: &SessionHandle, asks: &[PendingAsk]) {
    for ask in asks {
        let _ = handle
            .command(SessionCommand::Answer {
                id: ask.id,
                reply: AskReply::Cancelled,
            })
            .await;
    }
}

/// Marks a prompt active for its whole lifetime, including the response write.
pub(super) struct PromptGuard {
    session: Arc<AcpSession>,
}

impl Drop for PromptGuard {
    fn drop(&mut self) {
        self.session.finish_prompt();
        self.session.fail_closed_open_asks();
    }
}

/// Begin a prompt turn on `session`, refusing a concurrent prompt.
pub(super) fn begin_prompt(session: &Arc<AcpSession>) -> Option<PromptGuard> {
    session.try_begin_prompt().then(|| PromptGuard {
        session: Arc::clone(session),
    })
}

/// Sessions live in this server process, keyed by ACP session id.
#[derive(Default)]
pub(super) struct SessionStore {
    sessions: Mutex<HashMap<String, Arc<AcpSession>>>,
}

impl SessionStore {
    /// Register a started handle under the ACP session id its working directory
    /// and hrdr session id derive.
    pub(super) fn insert(&self, handle: SessionHandle) -> Arc<AcpSession> {
        let snapshot = handle.snapshot();
        let id = acp_session_id(&snapshot.cwd, snapshot.id.as_str());
        self.insert_with_id(id, handle)
    }

    /// Register a started handle under the ACP session id `id`.
    pub(super) fn insert_with_id(&self, id: String, handle: SessionHandle) -> Arc<AcpSession> {
        let session = Arc::new(AcpSession::new(handle, id));
        self.sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(session.id.clone(), Arc::clone(&session));
        session
    }

    /// Look up an ACP session by id.
    pub(super) fn get(&self, id: &str) -> Option<Arc<AcpSession>> {
        self.sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(id)
            .cloned()
    }

    /// Remove an ACP session by id, returning it when it was registered.
    pub(super) fn remove(&self, id: &str) -> Option<Arc<AcpSession>> {
        self.sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(id)
    }
}

/// The ACP session id for the hrdr session `id` in `cwd`: opaque, stable
/// across reconnects, and bound to both.
///
/// ACP session ids are the only handle a client keeps, and a later process
/// must resolve one back to the saved session it names, so the id cannot be a
/// random token this process minted. hrdr session ids are unique only within
/// their working directory, so the id carries both, as base64url segments
/// joined by `.` (which the base64url alphabet never contains).
pub(super) fn acp_session_id(cwd: &Path, id: &str) -> String {
    format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(cwd.to_string_lossy().as_bytes()),
        URL_SAFE_NO_PAD.encode(id.as_bytes())
    )
}

/// The working directory and hrdr session id an ACP session id was built from,
/// or `None` when `acp_id` is not one [`acp_session_id`] produced.
pub(super) fn parse_acp_session_id(acp_id: &str) -> Option<(PathBuf, String)> {
    let (cwd, id) = acp_id.split_once('.')?;
    let cwd = String::from_utf8(URL_SAFE_NO_PAD.decode(cwd).ok()?).ok()?;
    let id = String::from_utf8(URL_SAFE_NO_PAD.decode(id).ok()?).ok()?;
    if cwd.is_empty() || id.is_empty() {
        return None;
    }
    Some((PathBuf::from(cwd), id))
}

/// Start a saved session for `session/new` and return its result.
pub(super) async fn create_session(
    state: &Arc<ServerState>,
    request: SessionNewRequest,
) -> Result<Value, RpcError> {
    if !request.mcp_servers.is_empty() {
        return Err(client_mcp_servers_refused());
    }
    let cwd = resolve_session_cwd("session/new", &request.cwd)?;
    let trust = trust_for_cwd(&cwd, state.confined_launch)?;
    let handle = state
        .service
        .start_with_trust(
            SessionSpec {
                cwd,
                model: None,
                name: None,
                profile: None,
                persistence: Persistence::Save,
                narrowing: acp_narrowing(),
                wait_for_subagents: true,
            },
            trust,
        )
        .await
        .map_err(session_error_to_rpc)?;
    let session = state.sessions.insert(handle);
    spawn_ask_watcher(state, &session);
    let result = SessionNewResult {
        session_id: session.id.clone(),
        ..Default::default()
    };
    serde_json::to_value(result)
        .map_err(|error| RpcError::internal(format!("failed to encode session/new: {error}")))
}

/// Re-open a saved session for `session/load` (with history replay) or
/// `session/resume` (without) and return the load result.
///
/// `method` only names the request in refusals, so a client sees which of the
/// two it was that failed.
pub(super) async fn restore_session(
    state: &Arc<ServerState>,
    method: &str,
    request: SessionRestoreRequest,
    replay_history: bool,
) -> Result<Value, RpcError> {
    if !request.mcp_servers.is_empty() {
        return Err(client_mcp_servers_refused());
    }
    let cwd = resolve_session_cwd(method, &request.cwd)?;
    let trust = trust_for_cwd(&cwd, state.confined_launch)?;
    let session_id = session_id_for(method, &request.session_id, &cwd)?;
    if state.sessions.get(&request.session_id).is_some() {
        return Err(RpcError::invalid_params(format!(
            "{method}: session {:?} is already open in this process",
            request.session_id
        )));
    }
    let handle = match state
        .service
        .resume(&session_id, &cwd, restore_options(trust))
        .await
    {
        Ok(handle) => handle,
        Err(SessionError::Unknown) => {
            return Err(RpcError::invalid_params(format!(
                "{method}: no saved session {session_id:?} in {}",
                cwd.display()
            )));
        }
        Err(error) => return Err(session_error_to_rpc(error)),
    };
    let updates = if replay_history {
        match handle.history(&AgentRef::Main) {
            Ok(records) => {
                let snapshot = handle.snapshot();
                replay::replay_updates(&records, snapshot.cwd, state.unix_style_paths)
            }
            Err(error) => {
                close_unloaded(handle).await;
                return Err(session_error_to_rpc(error));
            }
        }
    } else {
        Vec::new()
    };
    // The replay goes out before the session is registered: a write that fails
    // half way leaves no session in the store holding its open lock, and the
    // host is closed so the next attempt can reopen it.
    for update in &updates {
        if let Err(error) = send_update(state, &request.session_id, update).await {
            close_unloaded(handle).await;
            return Err(error);
        }
    }
    let session = state.sessions.insert_with_id(request.session_id, handle);
    spawn_ask_watcher(state, &session);
    serde_json::to_value(SessionResumeResult::default())
        .map_err(|error| RpcError::internal(format!("failed to encode {method}: {error}")))
}

/// Close a session host this request could not finish opening, logging its
/// notes, so a refused load leaves neither a registered session nor its open
/// lock behind.
async fn close_unloaded(handle: SessionHandle) {
    for note in handle.close().await.unwrap_or_default() {
        eprintln!("hrdr acp: {note}");
    }
}

/// Cancel and close the session `session_id` names, returning `{}`.
///
/// Idempotent: an id this process holds no session for — already closed, or
/// never opened here — succeeds with `{}` like a close that had work to do.
pub(super) async fn close_session(
    state: &Arc<ServerState>,
    session_id: &str,
) -> Result<Value, RpcError> {
    if session_id.trim().is_empty() {
        return Err(RpcError::invalid_params(
            "session/close requires a sessionId",
        ));
    }
    let Some(session) = state.sessions.remove(session_id) else {
        return Ok(json!({}));
    };
    // Nothing more of this session's asks can be answered by the client once
    // it is closing, so no request of its own stays awaiting a reply.
    permission::close_session_requests(state, session_id);
    // The entry is gone before the host closes, so a failing final persist
    // reports its error here but a retry of the same `session/close` answers
    // `{}` without retrying the save; the session's own persisted state is
    // whatever the last successful save wrote.
    let notes = session.handle.close().await.map_err(session_error_to_rpc)?;
    for note in notes {
        eprintln!("hrdr acp: {note}");
    }
    Ok(json!({}))
}

/// Watch a session's asks for its whole life and fail closed every ask that
/// arrives while no prompt is in flight for the session.
///
/// A detached sub-agent keeps running after its prompt was cancelled or
/// failed and can still raise a guardrail ask on the host's interactive ask
/// queue. With no prompt loop reading the session's events, nothing would
/// bridge it: the tool waits forever and the session never idles again. With
/// no prompt there is no client to ask, so the ask is answered cancelled.
///
/// The watcher skips an ask while a prompt is active — the prompt loop bridges
/// that one — and [`run_prompt`] in turn answers cancelled every blocking ask
/// already pending when it starts, so a blocking ask the watcher skipped here
/// can never be left unanswered by both.
pub(super) fn spawn_ask_watcher(state: &Arc<ServerState>, session: &Arc<AcpSession>) {
    let handle = session.handle.clone();
    let session = Arc::clone(session);
    let task = tokio::spawn(async move {
        let mut cursor = handle.snapshot().event_head;
        loop {
            let Ok(page) = handle.wait(cursor, ASK_WATCH_TIMEOUT).await else {
                return;
            };
            cursor = page.next;
            for event in page.events {
                match event.body {
                    SessionEventBody::Ask { ask } if !session.is_prompt_active() => {
                        let _ = handle
                            .command(SessionCommand::Answer {
                                id: ask.id,
                                reply: AskReply::Cancelled,
                            })
                            .await;
                    }
                    SessionEventBody::Closed => return,
                    _ => {}
                }
            }
        }
    });
    let mut tasks = state.tasks.lock().unwrap_or_else(PoisonError::into_inner);
    tasks.retain(|task| !task.is_finished());
    tasks.push(task);
}

/// Submit a prompt and stream its `session/update`s until the turn settles.
pub(super) async fn run_prompt(
    state: &Arc<ServerState>,
    session: &AcpSession,
    params: SessionPromptParams,
) -> Result<Value, RpcError> {
    let (text, attachments) = prompt_content(&params.prompt).map_err(RpcError::invalid_params)?;
    if session.is_cancel_requested() {
        return Ok(prompt_result(StopReason::Cancelled));
    }
    let _permission_cleanup =
        permission::SessionCleanup::new(Arc::clone(state), session.id.clone());
    let handle = &session.handle;
    let start = handle.snapshot();
    // A blocking ask already pending when the prompt starts belongs to no turn
    // of this prompt — `Submit` below is still to come — and this loop reads
    // only the events after `start.event_head`, so it can neither bridge nor
    // see it. The watcher may have skipped it as active, so nothing else
    // answers it: fail it closed here. Its `Ask` event can still lie after
    // `event_head` when it landed between the snapshot's event-head read and
    // its pending-ask read, hence the skip for `swept` below. A queued question
    // is left pending: its client elicitation is still answerable, and the
    // answer reaches the asking agent as a message.
    let swept_asks: Vec<PendingAsk> = start
        .pending_asks
        .iter()
        .filter(|ask| ask.kind.is_blocking())
        .cloned()
        .collect();
    answer_cancelled(handle, &swept_asks).await;
    let swept: Vec<AskId> = swept_asks.iter().map(|ask| ask.id).collect();
    let mut cursor = start.event_head;
    let caps = state.client_capabilities();
    let notices = caps.session.notices;
    let cwd = start.cwd.clone();
    let mut translator =
        UpdateTranslator::new(cwd.clone(), state.unix_style_paths).with_notices(notices);
    let mut children = ChildSessions::new(
        &session.id,
        &session.children,
        cwd,
        state.unix_style_paths,
        notices,
    );
    let steer = Steer::plain(text).with_labelled_attachments(attachments);
    match handle
        .command(SessionCommand::Submit {
            to: AgentRef::Main,
            steer,
        })
        .await
        .map_err(session_error_to_rpc)?
    {
        CommandAck::Accepted { .. } => {
            session.mark_submitted();
            if session.take_cancel_before_submit() {
                let _ = handle
                    .command(SessionCommand::Cancel {
                        to: AgentRef::Main,
                        restore_queued: false,
                    })
                    .await;
            }
        }
        CommandAck::Refused(error) => return Err(session_error_to_rpc(error)),
        CommandAck::Cancelled { .. } => return Ok(prompt_result(StopReason::Cancelled)),
        CommandAck::Answered => {
            return Err(session_error_to_rpc(SessionError::Refused(
                "an answer command is not a prompt".to_string(),
            )));
        }
    }

    let mut final_reason: Option<StopReason> = None;
    loop {
        if let Some(reason) = final_reason {
            let snapshot = handle.snapshot();
            if matches!(snapshot.status, SessionStatus::Idle) && snapshot.event_head <= cursor {
                return Ok(prompt_result(reason));
            }
        }
        if final_reason.is_some() && session.is_cancel_requested() {
            return Ok(prompt_result(StopReason::Cancelled));
        }
        let page = match handle.wait(cursor, PROMPT_WAIT_TIMEOUT).await {
            Ok(page) => page,
            Err(SessionError::Closed) => {
                return match final_reason {
                    Some(reason) => Ok(prompt_result(reason)),
                    None => Err(session_error_to_rpc(SessionError::Closed)),
                };
            }
            Err(error) => return Err(session_error_to_rpc(error)),
        };
        cursor = page.next;
        if page.missed_events > 0 {
            tracing::warn!(
                missed = page.missed_events,
                "the host log dropped events before this prompt read them"
            );
        }
        for update in &gap_updates(&mut translator, page.missed_events) {
            send_update(state, &session.id, update).await?;
        }
        for event in page.events {
            match event.body {
                SessionEventBody::Record { agent, record } => match &agent {
                    AgentRef::Main => {
                        let updates = translator.push_record(&record);
                        for update in &updates {
                            send_update(state, &session.id, update).await?;
                        }
                    }
                    // A child session exists only for a client that advertised
                    // `subagents`: without it the parent's `task` tool call is
                    // all the client sees, carrying progress and result.
                    AgentRef::Sub(id) if caps.subagents => {
                        let child_id = child_session_id(&session.id, id);
                        let updates = children
                            .translator_for(state, id)
                            .await?
                            .push_record(&record);
                        for update in &updates {
                            send_update(state, &child_id, update).await?;
                        }
                    }
                    AgentRef::Sub(_) => {}
                },
                SessionEventBody::Live { agent, event } => {
                    let update = live_update(&event, &agent, handle, notices);
                    match &agent {
                        AgentRef::Main => {
                            if let Some(update) = update {
                                send_update(state, &session.id, &update).await?;
                            }
                        }
                        AgentRef::Sub(id) if caps.subagents => {
                            let child_id = child_session_id(&session.id, id);
                            // The child is announced before anything it emits
                            // reaches the client, even when this event maps to
                            // no update of its own.
                            let _ = children.translator_for(state, id).await?;
                            if let Some(update) = update {
                                send_update(state, &child_id, &update).await?;
                            }
                        }
                        AgentRef::Sub(_) => {}
                    }
                }
                SessionEventBody::Ask { ask } => {
                    if swept.contains(&ask.id) {
                        // Answered cancelled at prompt start; its `Ask` event
                        // is only the tail of the snapshot gap, so there is
                        // nothing to ask the client.
                        continue;
                    }
                    // Only the main agent's own open call names a client tool
                    // call; a sub-agent's ask falls back to its own ask id so
                    // the request never points at the wrong call.
                    let tool_call_id = if ask.agent == AgentRef::Main {
                        translator.latest_open_tool_id()
                    } else {
                        None
                    };
                    permission::handle_ask(state, handle, &session.id, ask, tool_call_id).await?;
                }
                SessionEventBody::AskClosed { id } => permission::close_ask(state, id),
                SessionEventBody::TurnEnded { agent, outcome, .. } => match &agent {
                    AgentRef::Main => {
                        let updates = translator.finish_turn();
                        for update in updates {
                            send_update(state, &session.id, &update).await?;
                        }
                        match outcome {
                            TurnOutcome::Cancelled => {
                                return Ok(prompt_result(StopReason::Cancelled));
                            }
                            TurnOutcome::Failed { kind, message, .. } => {
                                let snapshot = handle.snapshot();
                                return Err(prompt_failure(
                                    kind,
                                    message,
                                    snapshot.cost_usd,
                                    snapshot.max_cost_usd,
                                ));
                            }
                            outcome @ TurnOutcome::Ended(_) => {
                                let reason = stop_reason(&outcome).map_err(RpcError::internal)?;
                                if !matches!(final_reason, Some(StopReason::MaxTurnRequests)) {
                                    final_reason = Some(reason);
                                }
                            }
                        }
                    }
                    // The host ends a child turn it refuses or abandons mid-tool
                    // (a normal delegated run ends through the registry and
                    // reports through its own records). No ACP command reaches
                    // this yet — cancel and submit both refuse a sub-agent — so
                    // the child's held text and its open tool calls are settled
                    // on the child's own session for the turn that ever does.
                    AgentRef::Sub(id) if caps.subagents => {
                        let child_id = child_session_id(&session.id, id);
                        let updates = children.translator_for(state, id).await?.finish_turn();
                        for update in &updates {
                            send_update(state, &child_id, update).await?;
                        }
                    }
                    AgentRef::Sub(_) => {}
                },
                _ => {}
            }
        }
    }
}

/// Translate one live event into its `session/update`, if it maps to one the
/// server emits: a todo change to a `plan`, a retry to a `notice` when the
/// client advertised notices, and — for the main agent alone — a model call's
/// `usage_update`.
fn live_update(
    event: &AgentEvent,
    agent: &AgentRef,
    handle: &SessionHandle,
    notices: bool,
) -> Option<OutgoingUpdate> {
    match event {
        AgentEvent::TodoUpdated(todos) => Some(OutgoingUpdate::Plan(plan_entries(todos))),
        AgentEvent::Retry(retry) if notices => Some(OutgoingUpdate::Notice(retry_notice(retry))),
        AgentEvent::Usage { prompt_tokens, .. } if matches!(agent, AgentRef::Main) => {
            usage_state(*prompt_tokens, &handle.snapshot()).map(OutgoingUpdate::Usage)
        }
        _ => None,
    }
}

/// The ACP child sessions one prompt turn streams: each hrdr sub-agent is an
/// ACP child session named by its parent ACP session id and its durable
/// [`SubagentId`], announced on the parent with a `subagent_update` before any
/// update on the child.
///
/// The translators belong to the [`AcpSession`]'s `children`: the map is taken
/// out of it for the turn and handed back when the turn ends however it ends,
/// so a child keeps one announcement and one set of open tool calls across
/// prompt turns.
struct ChildSessions<'a> {
    /// The ACP session id the children are announced on; it scopes them too.
    parent_id: &'a str,
    /// Where the children live between turns.
    store: &'a Mutex<HashMap<SubagentId, UpdateTranslator>>,
    cwd: PathBuf,
    unix_style_paths: bool,
    notices: bool,
    children: HashMap<SubagentId, UpdateTranslator>,
}

impl<'a> ChildSessions<'a> {
    fn new(
        parent_id: &'a str,
        store: &'a Mutex<HashMap<SubagentId, UpdateTranslator>>,
        cwd: PathBuf,
        unix_style_paths: bool,
        notices: bool,
    ) -> Self {
        let children = std::mem::take(&mut *store.lock().unwrap_or_else(PoisonError::into_inner));
        Self {
            parent_id,
            store,
            cwd,
            unix_style_paths,
            notices,
            children,
        }
    }

    /// The translator for `id`, announcing the child on the parent session the
    /// first time this session sees it so the announcement always precedes any
    /// update on the child.
    async fn translator_for(
        &mut self,
        state: &Arc<ServerState>,
        id: &SubagentId,
    ) -> Result<&mut UpdateTranslator, RpcError> {
        if !self.children.contains_key(id) {
            send_update(state, self.parent_id, &subagent_update(self.parent_id, id)).await?;
        }
        Ok(self.translator_mut(id))
    }

    /// The translator for `id`, created on first use.
    fn translator_mut(&mut self, id: &SubagentId) -> &mut UpdateTranslator {
        let Self {
            cwd,
            unix_style_paths,
            notices,
            children,
            ..
        } = self;
        children.entry(id.clone()).or_insert_with(|| {
            UpdateTranslator::new(cwd.clone(), *unix_style_paths).with_notices(*notices)
        })
    }
}

impl Drop for ChildSessions<'_> {
    fn drop(&mut self) {
        *self.store.lock().unwrap_or_else(PoisonError::into_inner) =
            std::mem::take(&mut self.children);
    }
}

/// Map a failed main turn onto its JSON-RPC error: a cost cap is the
/// budget-exceeded code with its amounts in `data`, anything else `-32603`.
fn prompt_failure(
    kind: FailureKind,
    message: String,
    spent_usd: f64,
    cap_usd: Option<f64>,
) -> RpcError {
    if kind != FailureKind::MaxCost {
        return RpcError::internal(format!("prompt failed: {message}"));
    }
    let mut data = json!({ "spent_usd": spent_usd });
    if let Some(cap_usd) = cap_usd {
        data["cap_usd"] = json!(cap_usd);
    }
    RpcError::new(ACP_BUDGET_EXCEEDED_CODE, message).with_data(data)
}

/// Mark cancellation synchronously and return the session to cancel.
pub(super) fn begin_cancel(
    state: &Arc<ServerState>,
    session_id: &str,
) -> Result<Arc<AcpSession>, RpcError> {
    let Some(session) = state.sessions.get(session_id) else {
        return Err(RpcError::invalid_params(format!(
            "unknown sessionId {session_id:?}"
        )));
    };
    session.request_cancel();
    Ok(session)
}

/// Dispatch `session/cancel`'s host command off the stdin read loop.
pub(super) fn spawn_cancel_command(session: Arc<AcpSession>) {
    let handle = session.handle.clone();
    tokio::spawn(async move {
        let _ = handle
            .command(SessionCommand::Cancel {
                to: AgentRef::Main,
                restore_queued: false,
            })
            .await;
    });
}

fn prompt_result(reason: StopReason) -> Value {
    json!({ "stopReason": reason.as_str() })
}

async fn send_update(
    state: &Arc<ServerState>,
    session_id: &str,
    update: &OutgoingUpdate,
) -> Result<(), RpcError> {
    state
        .send_checked(&update.notification(session_id))
        .await
        .map_err(|error| RpcError::internal(format!("failed to write session/update: {error}")))
}

/// The tool narrowing every ACP session runs under.
fn acp_narrowing() -> Narrowing {
    Narrowing {
        no_background_shell: true,
        no_watches: true,
        no_messaging: true,
        ..Default::default()
    }
}

/// The options `session/load` and `session/resume` hand the seam: hrdr's own
/// model and profile, the ACP narrowing (which only ever narrows what the
/// session saved), this session's trust decision, and the quiescence
/// `session/new` asks for — a reloaded session awaits its delegated sub-agent
/// reports exactly as a freshly started one does.
fn restore_options(trust: TrustMode) -> ResumeOptions {
    ResumeOptions {
        model: None,
        profile: None,
        narrowing: acp_narrowing(),
        trust: Some(trust),
        wait_for_subagents: true,
    }
}

fn client_mcp_servers_refused() -> RpcError {
    RpcError::invalid_params(
        "client-provided mcpServers are not supported; configure MCP servers in hrdr's config.toml",
    )
}

/// Decode the ACP session id a client passed to `session/load` or
/// `session/resume` and check that it is bound to the requested `cwd`.
fn session_id_for(method: &str, raw: &str, cwd: &Path) -> Result<SessionId, RpcError> {
    let Some((bound_cwd, id)) = parse_acp_session_id(raw) else {
        return Err(RpcError::invalid_params(format!(
            "{method}: sessionId {raw:?} was not issued by hrdr acp"
        )));
    };
    let bound_cwd = std::fs::canonicalize(&bound_cwd).unwrap_or(bound_cwd);
    if bound_cwd != cwd {
        return Err(RpcError::invalid_params(format!(
            "{method}: sessionId {raw:?} belongs to {}, not {}",
            bound_cwd.display(),
            cwd.display()
        )));
    }
    Ok(SessionId::new(id))
}

/// Validate an ACP request's `cwd` (absolute, an existing directory) and return
/// its canonical path. `method` names the request in refusals.
pub(super) fn resolve_session_cwd(method: &str, raw: &str) -> Result<PathBuf, RpcError> {
    let path = Path::new(raw);
    if !path.is_absolute() {
        return Err(RpcError::invalid_params(format!(
            "{method} cwd must be an absolute path, got {raw:?}"
        )));
    }
    let canonical = std::fs::canonicalize(path).map_err(|error| {
        RpcError::invalid_params(format!("{method} cwd {raw:?} cannot be resolved: {error}"))
    })?;
    if !canonical.is_dir() {
        return Err(RpcError::invalid_params(format!(
            "{method} cwd {raw:?} is not a directory"
        )));
    }
    Ok(canonical)
}

fn trust_for_cwd(cwd: &Path, confined_launch: bool) -> Result<TrustMode, RpcError> {
    if crate::trust::is_trusted_for_session(cwd) {
        return Ok(TrustMode::Trusted);
    }
    if confined_launch {
        return Ok(TrustMode::Untrusted);
    }
    Err(RpcError::invalid_params(format!(
        "{} is not a trusted directory — run `cd {} && hrdr --trust-always` to trust it, launch \
         `hrdr acp` there with `--trust-always` (or `--trust` for that process), or launch \
         `hrdr acp --sandbox jail` to open untrusted directories confined",
        cwd.display(),
        cwd.display()
    )))
}

fn session_error_to_rpc(error: SessionError) -> RpcError {
    match error {
        SessionError::Unknown | SessionError::Untrusted | SessionError::Config(_) => {
            RpcError::invalid_params(error.to_string())
        }
        // A session another live instance holds cannot be opened here, so the
        // request's sessionId cannot be served rather than the server failing.
        SessionError::Busy { .. } => RpcError::invalid_params(error.to_string()),
        other => RpcError::internal(format!("session error: {other}")),
    }
}

/// What a client is sent for `missed` events the host log dropped before this
/// prompt read them: a notice, which only a client that takes notices gets.
fn gap_updates(translator: &mut UpdateTranslator, missed: u64) -> Vec<OutgoingUpdate> {
    if missed == 0 {
        return Vec::new();
    }
    translator.push_record(&crate::missed_events_record(missed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hrdr_tools::mcp::protocol::JSONRPC_INVALID_PARAMS;

    #[test]
    fn a_relative_cwd_is_refused_with_invalid_params() {
        let error =
            resolve_session_cwd("session/new", "relative/path").expect_err("relative cwd refuses");
        assert_eq!(error.code, JSONRPC_INVALID_PARAMS);
        assert!(error.message.contains("absolute"), "{}", error.message);
        assert!(
            error.message.starts_with("session/new"),
            "the refusing method is named: {}",
            error.message
        );
    }

    #[test]
    fn a_cwd_that_is_not_a_directory_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("file.txt");
        std::fs::write(&file, "x").expect("write file");
        let error = resolve_session_cwd("session/new", &file.to_string_lossy())
            .expect_err("a file is refused");
        assert_eq!(error.code, JSONRPC_INVALID_PARAMS);
        assert!(
            error.message.contains("not a directory"),
            "{}",
            error.message
        );

        let missing = dir.path().join("missing");
        let error = resolve_session_cwd("session/new", &missing.to_string_lossy())
            .expect_err("missing is refused");
        assert_eq!(error.code, JSONRPC_INVALID_PARAMS);
        assert!(
            error.message.contains("cannot be resolved"),
            "{}",
            error.message
        );
    }

    #[test]
    fn an_acp_session_id_round_trips_its_working_directory_and_hrdr_id() {
        let cwd = PathBuf::from("/repo/project");
        let id = acp_session_id(&cwd, "sess-1");
        assert_eq!(
            parse_acp_session_id(&id),
            Some((cwd, "sess-1".to_string())),
            "{id}"
        );
        // The same pair always yields the same id, and a different directory
        // yields a different one.
        assert_eq!(acp_session_id(Path::new("/repo/project"), "sess-1"), id);
        assert_ne!(acp_session_id(Path::new("/repo/other"), "sess-1"), id);
        // Opaque: the ids ride inside base64url segments, not as the paths.
        assert!(!id.contains("/repo"));
    }

    #[test]
    fn an_id_that_is_not_an_acp_session_id_does_not_parse() {
        for bad in [
            "",
            "plain-hex",
            "not.*base64",
            "L3JlcG8=.",
            ".c2Vzcy0x",
            "L3JlcG8.c2Vzcy0x.extra",
        ] {
            assert_eq!(parse_acp_session_id(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn a_session_id_bound_to_another_directory_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cwd = std::fs::canonicalize(dir.path()).expect("canonical cwd");
        let other = cwd.join("other");
        std::fs::create_dir_all(&other).expect("other dir");

        let error = session_id_for("session/load", "not-an-id", &cwd)
            .expect_err("an id hrdr did not issue is refused");
        assert_eq!(error.code, JSONRPC_INVALID_PARAMS);
        assert!(error.message.contains("session/load"), "{}", error.message);

        let elsewhere = acp_session_id(&other, "sess-1");
        let error = session_id_for("session/load", &elsewhere, &cwd)
            .expect_err("an id bound to another directory is refused");
        assert_eq!(error.code, JSONRPC_INVALID_PARAMS);
        assert!(error.message.contains("belongs to"), "{}", error.message);

        let id = acp_session_id(&cwd, "sess-1");
        assert_eq!(
            session_id_for("session/load", &id, &cwd)
                .expect("a matching id resolves")
                .as_str(),
            "sess-1"
        );
    }

    #[test]
    fn a_trusted_cwd_proceeds_and_an_untrusted_one_requires_a_confined_launch() {
        hrdr_test_support::with_test_env(|_| {
            let dir = tempfile::tempdir().expect("tempdir");
            let error = trust_for_cwd(dir.path(), false).expect_err("untrusted refuses");
            assert_eq!(error.code, JSONRPC_INVALID_PARAMS);
            assert!(
                error.message.contains("is not a trusted directory"),
                "{}",
                error.message
            );
            assert!(
                error.message.contains("--trust-always"),
                "{}",
                error.message
            );
            assert_eq!(
                trust_for_cwd(dir.path(), true).expect("confined launch opens untrusted"),
                TrustMode::Untrusted
            );

            crate::trust::trust(dir.path(), true).expect("record trust");
            assert_eq!(
                trust_for_cwd(dir.path(), false).expect("trusted opens normally"),
                TrustMode::Trusted
            );
        });
    }

    #[test]
    fn a_client_mcp_server_list_is_refused_before_any_session_starts() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let service = Arc::new(crate::SessionService::new(crate::SessionServiceConfig {
            config: crate::AgentConfig::default(),
            trust: TrustMode::Trusted,
            ask_policy: crate::AskPolicy::FailClosed,
        }));
        let writer: crate::acp::SharedWriter =
            Arc::new(tokio::sync::Mutex::new(Box::new(tokio::io::sink())));
        let state = Arc::new(ServerState {
            service,
            confined_launch: false,
            unix_style_paths: true,
            writer,
            sessions: SessionStore::default(),
            in_flight: Mutex::new(HashMap::new()),
            client_capabilities: Mutex::new(crate::acp::ClientCapabilities::default()),
            tasks: Mutex::new(Vec::new()),
            pending_requests: Mutex::new(HashMap::new()),
            next_request_id: std::sync::atomic::AtomicU64::new(1),
        });
        let error = runtime
            .block_on(create_session(
                &state,
                SessionNewRequest {
                    cwd: "relative".to_string(),
                    mcp_servers: vec![json!({ "name": "client-server" })],
                },
            ))
            .expect_err("client mcpServers are refused");
        assert_eq!(error.code, JSONRPC_INVALID_PARAMS);
        assert!(error.message.contains("mcpServers"), "{}", error.message);
    }

    #[tokio::test]
    async fn run_prompt_waits_for_a_delegated_subagent_report_turn() {
        use crate::mock_server::{
            MockResp,
            MockServer,
            stop_chunk,
            test_cfg,
            text_chunk,
        };
        use tokio::io::{
            AsyncBufReadExt,
            BufReader,
        };

        fn stage_response() -> MockResp {
            MockResp::Sse(vec![
                text_chunk("stage", "stage done"),
                stop_chunk("stage"),
                "[DONE]".to_string(),
            ])
        }

        let agent_args = json!({
            "prompt": "subtask-marker",
            "description": "probe"
        })
        .to_string();
        let (main2_tx, main2_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release_rx = Arc::new(Mutex::new(Some(release_rx)));
        let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
        let hook_bodies = Arc::clone(&bodies);
        let hook = move |_idx: usize, body: &str| {
            hook_bodies
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(body.to_string());
            let rx = (body.contains("subtask-marker") && !body.contains("delegate-please"))
                .then(|| {
                    release_rx
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .take()
                })
                .flatten();
            if let Some(rx) = rx {
                let _ = rx.recv_timeout(Duration::from_secs(20));
            }
            if body.contains("delegate-please") && body.contains("subtask-marker") {
                let _ = main2_tx.send(());
            }
        };
        let tool_call = MockResp::Sse(vec![
            json!({
                "id": "delegate",
                "choices": [{"index": 0, "delta": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{"index": 0, "id": "call_1", "type": "function",
                                    "function": {"name": "agent", "arguments": ""}}]
                }, "finish_reason": null}]
            })
            .to_string(),
            json!({
                "id": "delegate",
                "choices": [{"index": 0, "delta": {
                    "tool_calls": [{"index": 0, "function": {"arguments": agent_args}}]
                }, "finish_reason": null}]
            })
            .to_string(),
            json!({
                "id": "delegate",
                "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]
            })
            .to_string(),
            "[DONE]".to_string(),
        ]);
        let server = MockServer::start_with_body_hook(
            vec![
                tool_call,
                stage_response(),
                stage_response(),
                MockResp::Sse(vec![
                    text_chunk("delivery", "delivery complete"),
                    stop_chunk("delivery"),
                    "[DONE]".to_string(),
                ]),
            ],
            hook,
        )
        .await;
        let dir = tempfile::tempdir().expect("tempdir");
        let mut cfg = test_cfg(server.base_url(), dir.path());
        cfg.context_window = Some(8192);
        cfg.subagents = true;
        let service = Arc::new(crate::SessionService::new(crate::SessionServiceConfig {
            config: cfg,
            trust: TrustMode::Trusted,
            ask_policy: crate::AskPolicy::FailClosed,
        }));
        crate::trust::trust_for_process(dir.path());
        let (writer, reader) = tokio::io::duplex(128 * 1024);
        let shared: crate::acp::SharedWriter = Arc::new(tokio::sync::Mutex::new(Box::new(writer)));
        let state = Arc::new(ServerState {
            service: Arc::clone(&service),
            confined_launch: false,
            unix_style_paths: true,
            writer: shared,
            sessions: SessionStore::default(),
            in_flight: Mutex::new(HashMap::new()),
            client_capabilities: Mutex::new(crate::acp::ClientCapabilities::default()),
            tasks: Mutex::new(Vec::new()),
            pending_requests: Mutex::new(HashMap::new()),
            next_request_id: std::sync::atomic::AtomicU64::new(1),
        });
        let created = create_session(
            &state,
            SessionNewRequest {
                cwd: dir.path().to_string_lossy().into_owned(),
                mcp_servers: Vec::new(),
            },
        )
        .await
        .expect("session/new creates a session");
        let session_id = created["sessionId"]
            .as_str()
            .expect("session/new returns an id")
            .to_string();
        let session = state.sessions.get(&session_id).expect("session stored");
        let updates = Arc::new(Mutex::new(Vec::<Value>::new()));
        let update_sink = Arc::clone(&updates);
        let reader_task = tokio::spawn(async move {
            let mut lines = BufReader::new(reader).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if let Ok(value) = serde_json::from_str::<Value>(&line) {
                    update_sink
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push(value);
                }
            }
        });
        let state_for = Arc::clone(&state);
        let session_for = Arc::clone(&session);
        let prompt_task = tokio::spawn(async move {
            run_prompt(
                &state_for,
                &session_for,
                SessionPromptParams {
                    session_id,
                    prompt: vec![crate::acp::ContentBlock::text("delegate-please")],
                },
            )
            .await
        });
        tokio::task::spawn_blocking(move || main2_rx.recv_timeout(Duration::from_secs(20)))
            .await
            .expect("main2 watcher")
            .expect("main turn's second model request arrived");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            let snapshot = session.handle.snapshot();
            if matches!(snapshot.last_turn, Some(TurnOutcome::Ended(_))) {
                assert!(
                    matches!(snapshot.status, SessionStatus::Waiting { .. }),
                    "main turn ended without waiting on sub-agent work: {snapshot:?}; bodies={:?}",
                    bodies
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .iter()
                        .map(|body| (
                            body.len(),
                            body.contains("delegate-please"),
                            body.contains("subtask-marker"),
                            body.contains("stage done")
                        ))
                        .collect::<Vec<_>>()
                );
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the main turn did not settle: {snapshot:?}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let _ = release_tx.send(());
        let result = tokio::time::timeout(Duration::from_secs(30), prompt_task)
            .await
            .expect("prompt settles")
            .expect("prompt task")
            .expect("run_prompt");
        assert_eq!(result["stopReason"], json!("end_turn"));

        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            let seen = updates
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .any(|value| {
                    value["params"]["update"]["content"]["text"]
                        .as_str()
                        .is_some_and(|text| text.contains("delivery complete"))
                });
            if seen {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "delivery update missing before the prompt returned: {:?}",
                *updates.lock().unwrap_or_else(PoisonError::into_inner)
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let bodies = bodies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        assert_eq!(bodies.len(), 4, "{bodies:?}");
        reader_task.abort();
        let _ = service.shutdown().await;
    }

    /// An ask raised while a prompt is active but before its loop reads any
    /// event — the window between `begin_prompt` and `run_prompt`'s snapshot —
    /// is skipped by the watcher (a prompt is active) and cannot be seen by
    /// the prompt loop (it reads only events after the snapshot), so the
    /// prompt itself must fail it closed. Otherwise the sub-agent's shell call
    /// waits forever and the prompt never settles.
    #[tokio::test]
    async fn a_prompt_answers_an_ask_pending_at_its_start_and_settles() {
        use crate::mock_server::{
            MockResp,
            MockServer,
            stop_chunk,
            test_cfg,
            text_chunk,
        };
        use tokio::io::{
            AsyncBufReadExt,
            BufReader,
        };

        fn plain_reply() -> MockResp {
            MockResp::Sse(vec![
                text_chunk("done", "done"),
                stop_chunk("done"),
                "[DONE]".to_string(),
            ])
        }

        let agent_args = json!({
            "prompt": "subtask-marker",
            "description": "probe"
        })
        .to_string();
        let shell_args = json!({
            "command": "git branch -D feature",
            "timeout_secs": 30
        })
        .to_string();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release_rx = Arc::new(Mutex::new(Some(release_rx)));
        let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
        let hook_bodies = Arc::clone(&bodies);
        let hook = move |_idx: usize, body: &str| {
            hook_bodies
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(body.to_string());
            // Hold the sub-agent's first model reply until the test has begun
            // the next prompt, so its guardrail ask lands with that prompt
            // active.
            let sub_first = body.contains("subtask-marker")
                && !body.contains("delegate-please")
                && !body.contains("user cancelled approval");
            if sub_first {
                let rx = release_rx
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take();
                if let Some(rx) = rx {
                    let _ = rx.recv_timeout(Duration::from_secs(30));
                }
            }
        };
        let delegate = MockResp::Sse(vec![
            json!({
                "id": "delegate",
                "choices": [{"index": 0, "delta": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{"index": 0, "id": "call_1", "type": "function",
                                    "function": {"name": "agent", "arguments": ""}}]
                }, "finish_reason": null}]
            })
            .to_string(),
            json!({
                "id": "delegate",
                "choices": [{"index": 0, "delta": {
                    "tool_calls": [{"index": 0, "function": {"arguments": agent_args}}]
                }, "finish_reason": null}]
            })
            .to_string(),
            json!({
                "id": "delegate",
                "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]
            })
            .to_string(),
            "[DONE]".to_string(),
        ]);
        let shell = MockResp::Sse(vec![
            json!({
                "id": "shell",
                "choices": [{"index": 0, "delta": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{"index": 0, "id": "call_1", "type": "function",
                                    "function": {"name": "shell", "arguments": ""}}]
                }, "finish_reason": null}]
            })
            .to_string(),
            json!({
                "id": "shell",
                "choices": [{"index": 0, "delta": {
                    "tool_calls": [{"index": 0, "function": {"arguments": shell_args}}]
                }, "finish_reason": null}]
            })
            .to_string(),
            json!({
                "id": "shell",
                "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]
            })
            .to_string(),
            "[DONE]".to_string(),
        ]);
        let mut responses = vec![delegate, shell];
        responses.extend((0..6).map(|_| plain_reply()));
        let server = MockServer::start_with_body_hook(responses, hook).await;
        let dir = tempfile::tempdir().expect("tempdir");
        let mut cfg = test_cfg(server.base_url(), dir.path());
        cfg.context_window = Some(8192);
        cfg.subagents = true;
        let service = Arc::new(crate::SessionService::new(crate::SessionServiceConfig {
            config: cfg,
            trust: TrustMode::Trusted,
            ask_policy: crate::AskPolicy::Interactive,
        }));
        crate::trust::trust_for_process(dir.path());
        let (writer, reader) = tokio::io::duplex(128 * 1024);
        let shared: crate::acp::SharedWriter = Arc::new(tokio::sync::Mutex::new(Box::new(writer)));
        let state = Arc::new(ServerState {
            service: Arc::clone(&service),
            confined_launch: false,
            unix_style_paths: true,
            writer: shared,
            sessions: SessionStore::default(),
            in_flight: Mutex::new(HashMap::new()),
            client_capabilities: Mutex::new(crate::acp::ClientCapabilities::default()),
            tasks: Mutex::new(Vec::new()),
            pending_requests: Mutex::new(HashMap::new()),
            next_request_id: std::sync::atomic::AtomicU64::new(1),
        });
        let created = create_session(
            &state,
            SessionNewRequest {
                cwd: dir.path().to_string_lossy().into_owned(),
                mcp_servers: Vec::new(),
            },
        )
        .await
        .expect("session/new creates a session");
        let session_id = created["sessionId"]
            .as_str()
            .expect("session/new returns an id")
            .to_string();
        let session = state.sessions.get(&session_id).expect("session stored");
        let frames = Arc::new(Mutex::new(Vec::<Value>::new()));
        let frame_sink = Arc::clone(&frames);
        let reader_task = tokio::spawn(async move {
            let mut lines = BufReader::new(reader).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if let Ok(value) = serde_json::from_str::<Value>(&line) {
                    frame_sink
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push(value);
                }
            }
        });
        let state_for = Arc::clone(&state);
        let session_for = Arc::clone(&session);
        let first_id = session_id.clone();
        let first_prompt = tokio::spawn(async move {
            let _guard = begin_prompt(&session_for).expect("first prompt begins");
            run_prompt(
                &state_for,
                &session_for,
                SessionPromptParams {
                    session_id: first_id,
                    prompt: vec![crate::acp::ContentBlock::text("delegate-please")],
                },
            )
            .await
        });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            if bodies
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .any(|body| body.contains("subtask-marker") && !body.contains("delegate-please"))
            {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the sub-agent never asked the model"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        begin_cancel(&state, &session_id).expect("session/cancel finds the session");
        spawn_cancel_command(Arc::clone(&session));
        let first = tokio::time::timeout(Duration::from_secs(30), first_prompt)
            .await
            .expect("the first prompt settles")
            .expect("first prompt task")
            .expect("first run_prompt");
        assert_eq!(first["stopReason"], json!("cancelled"));

        let guard = begin_prompt(&session).expect("the second prompt begins");
        let _ = release_tx.send(());
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            if !session.handle.snapshot().pending_asks.is_empty() {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the sub-agent never raised its guardrail ask"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let result = tokio::time::timeout(
            Duration::from_secs(30),
            run_prompt(
                &state,
                &session,
                SessionPromptParams {
                    session_id: session_id.clone(),
                    prompt: vec![crate::acp::ContentBlock::text("second prompt")],
                },
            ),
        )
        .await
        .expect("the second prompt settles")
        .expect("second run_prompt");
        assert_eq!(result["stopReason"], json!("end_turn"));
        assert!(
            session.handle.snapshot().pending_asks.is_empty(),
            "the ask pending at prompt start was answered: {:?}",
            session.handle.snapshot().pending_asks
        );
        assert!(
            bodies
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .any(|body| body.contains("user cancelled approval")),
            "the sub-agent's shell was refused as cancelled: {:?}",
            *bodies.lock().unwrap_or_else(PoisonError::into_inner)
        );
        assert!(
            !frames
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .any(|frame| frame["method"] == json!("session/request_permission")),
            "no permission request was sent: {:?}",
            *frames.lock().unwrap_or_else(PoisonError::into_inner)
        );
        drop(guard);
        reader_task.abort();
        let _ = service.shutdown().await;
    }

    /// A queued question reaches a client that advertised form elicitation as
    /// an `elicitation/create` form offering the ask's options, and the option
    /// the client accepts still reaches the asking agent as its answer when it
    /// arrives after the turn that asked has ended.
    #[tokio::test]
    async fn a_question_ask_is_answered_through_elicitation_when_advertised() {
        use crate::mock_server::{
            MockResp,
            MockServer,
            stop_chunk,
            test_cfg,
            text_chunk,
        };
        use tokio::io::{
            AsyncBufReadExt,
            AsyncWriteExt,
            BufReader,
        };

        fn turn(id: &str, text: &str) -> MockResp {
            MockResp::Sse(vec![
                text_chunk(id, text),
                stop_chunk(id),
                "[DONE]".to_string(),
            ])
        }

        let ask_args = json!({
            "question": "Which DB?",
            "options": ["SQLite", "Postgres"],
        })
        .to_string();
        let ask_call = MockResp::Sse(vec![
            json!({
                "id": "ask",
                "choices": [{"index": 0, "delta": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{"index": 0, "id": "call_1", "type": "function",
                                    "function": {"name": "ask", "arguments": ""}}]
                }, "finish_reason": null}]
            })
            .to_string(),
            json!({
                "id": "ask",
                "choices": [{"index": 0, "delta": {
                    "tool_calls": [{"index": 0, "function": {"arguments": ask_args}}]
                }, "finish_reason": null}]
            })
            .to_string(),
            json!({
                "id": "ask",
                "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]
            })
            .to_string(),
            "[DONE]".to_string(),
        ]);
        let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
        let hook_bodies = Arc::clone(&bodies);
        let server = MockServer::start_with_body_hook(
            vec![
                ask_call,
                turn("waiting", "waiting on the user"),
                turn("noted", "noted"),
            ],
            move |_idx, body| {
                hook_bodies
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(body.to_string());
            },
        )
        .await;
        let dir = tempfile::tempdir().expect("tempdir");
        let mut cfg = test_cfg(server.base_url(), dir.path());
        cfg.context_window = Some(8192);
        let service = Arc::new(crate::SessionService::new(crate::SessionServiceConfig {
            config: cfg,
            trust: TrustMode::Trusted,
            ask_policy: crate::AskPolicy::Interactive,
        }));
        crate::trust::trust_for_process(dir.path());
        let (server_io, client) = tokio::io::duplex(128 * 1024);
        let (server_read, server_write) = tokio::io::split(server_io);
        let shared: crate::acp::SharedWriter =
            Arc::new(tokio::sync::Mutex::new(Box::new(server_write)));
        let state = Arc::new(ServerState {
            service: Arc::clone(&service),
            confined_launch: false,
            unix_style_paths: true,
            writer: shared,
            sessions: SessionStore::default(),
            in_flight: Mutex::new(HashMap::new()),
            client_capabilities: Mutex::new(crate::acp::ClientCapabilities {
                elicitation: crate::acp::ElicitationCapabilities { form: true },
                ..Default::default()
            }),
            tasks: Mutex::new(Vec::new()),
            pending_requests: Mutex::new(HashMap::new()),
            next_request_id: std::sync::atomic::AtomicU64::new(1),
        });
        // What the server's stdin read loop does with a client reply: hand it
        // to the pending request it answers.
        let responses = Arc::clone(&state);
        let response_task = tokio::spawn(async move {
            let mut lines = BufReader::new(server_read).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(frame) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                if frame.get("method").is_none()
                    && let Some(id) = frame.get("id")
                {
                    permission::resolve_response(&responses, id, &frame);
                }
            }
        });
        let created = create_session(
            &state,
            SessionNewRequest {
                cwd: dir.path().to_string_lossy().into_owned(),
                mcp_servers: Vec::new(),
            },
        )
        .await
        .expect("session/new creates a session");
        let session_id = created["sessionId"]
            .as_str()
            .expect("session/new returns an id")
            .to_string();
        let session = state.sessions.get(&session_id).expect("session stored");
        let frames = Arc::new(Mutex::new(Vec::<Value>::new()));
        let frame_sink = Arc::clone(&frames);
        let (read_half, mut write_half) = tokio::io::split(client);
        let reader_task = tokio::spawn(async move {
            let mut lines = BufReader::new(read_half).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(frame) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                frame_sink
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(frame);
            }
        });
        let state_for = Arc::clone(&state);
        let session_for = Arc::clone(&session);
        let prompt_session_id = session_id.clone();
        let prompt_task = tokio::spawn(async move {
            let _guard = begin_prompt(&session_for).expect("the prompt begins");
            run_prompt(
                &state_for,
                &session_for,
                SessionPromptParams {
                    session_id: prompt_session_id,
                    prompt: vec![crate::acp::ContentBlock::text("ask-please")],
                },
            )
            .await
        });
        let result = tokio::time::timeout(Duration::from_secs(30), prompt_task)
            .await
            .expect("the prompt settles")
            .expect("prompt task")
            .expect("run_prompt");
        assert_eq!(result["stopReason"], json!("end_turn"));

        // The turn ended with the question still open: its elicitation request
        // outlives the turn, so the user's answer can arrive afterwards.
        let pending_sessions: Vec<String> = state
            .pending_requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .map(|request| request.session_id.clone())
            .collect();
        assert_eq!(
            pending_sessions,
            vec![session_id.clone()],
            "the elicitation request must survive the turn that asked"
        );

        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        let elicited = loop {
            let found = {
                let guard = frames.lock().unwrap_or_else(PoisonError::into_inner);
                guard
                    .iter()
                    .find(|frame| frame["method"] == json!("elicitation/create"))
                    .cloned()
            };
            if let Some(frame) = found {
                break frame;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "no elicitation/create request reached the client: {:?}; bodies: {:?}",
                *frames.lock().unwrap_or_else(PoisonError::into_inner),
                *bodies.lock().unwrap_or_else(PoisonError::into_inner)
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert_eq!(elicited["params"]["message"], json!("Which DB?"));
        assert_eq!(elicited["params"]["mode"], json!("form"));
        assert_eq!(elicited["params"]["sessionId"], json!(session_id));
        assert_eq!(
            elicited["params"]["requestedSchema"]["properties"]["answer"]["oneOf"],
            json!([
                { "const": "SQLite", "title": "SQLite" },
                { "const": "Postgres", "title": "Postgres" }
            ])
        );
        assert_eq!(
            elicited["params"]["requestedSchema"]["required"],
            json!(["answer"])
        );

        // Answered only now, after the turn that asked has ended.
        let reply = json!({
            "jsonrpc": "2.0",
            "id": elicited["id"].clone(),
            "result": {
                "action": "accept",
                "content": { "answer": "Postgres" },
            },
        });
        write_half
            .write_all(format!("{reply}\n").as_bytes())
            .await
            .expect("write the elicitation reply");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            let answered = bodies
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .any(|body| body.contains("they chose option 2 of 2: \\\"Postgres\\\""));
            if answered {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the accepted option never reached the asking agent: {:?}",
                *bodies.lock().unwrap_or_else(PoisonError::into_inner)
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            session.handle.snapshot().pending_asks.is_empty(),
            "the question was answered: {:?}",
            session.handle.snapshot().pending_asks
        );
        reader_task.abort();
        response_task.abort();
        let _ = service.shutdown().await;
    }

    #[test]
    fn session_new_params_parse_with_client_meta_and_config_id_present() {
        let request: SessionNewRequest = serde_json::from_value(json!({
            "cwd": "/tmp/project",
            "mcpServers": [],
            "_meta": { "client": "test", "configId": "cfg-1" },
            "configId": "cfg-1",
            "systemPrompt": { "append": "ignored" },
            "additionalDirectories": ["/elsewhere"],
        }))
        .expect("session/new params parse");
        assert_eq!(request.cwd, "/tmp/project");
        assert!(request.mcp_servers.is_empty());
    }

    #[test]
    fn session_prompt_params_parse_with_client_meta_and_config_id_present() {
        let params: SessionPromptParams = serde_json::from_value(json!({
            "sessionId": "sess-1",
            "prompt": [{ "type": "text", "text": "hello" }],
            "_meta": { "configId": "cfg-1" },
            "configId": "cfg-1",
        }))
        .expect("session/prompt params parse");
        assert_eq!(params.session_id, "sess-1");
        assert_eq!(params.prompt, vec![crate::acp::ContentBlock::text("hello")]);
    }

    #[test]
    fn max_cost_failures_map_to_the_budget_exceeded_error_with_amounts() {
        let error = prompt_failure(
            FailureKind::MaxCost,
            "cost budget exhausted: est. $0.75 ≥ cap $0.50".to_string(),
            0.75,
            Some(0.5),
        );
        assert_eq!(error.code, ACP_BUDGET_EXCEEDED_CODE);
        assert_eq!(
            error.data,
            Some(json!({ "spent_usd": 0.75, "cap_usd": 0.5 }))
        );
        assert!(
            error.message.contains("cost budget exhausted"),
            "{}",
            error.message
        );

        let error = prompt_failure(
            FailureKind::Provider,
            "provider down".to_string(),
            0.75,
            Some(0.5),
        );
        assert_eq!(
            error.code,
            hrdr_tools::mcp::protocol::JSONRPC_INTERNAL_ERROR
        );
        assert_eq!(error.data, None);
    }

    /// A child's translator belongs to the ACP session, not the prompt turn: a
    /// tool call left open when one turn ends is still open for the next turn
    /// to settle, as a detached child's own call can be.
    #[test]
    fn a_child_translator_and_its_open_tool_call_outlive_the_prompt_turn() {
        let store = Mutex::new(HashMap::new());
        let id = SubagentId::new("001-probe");
        {
            let mut children =
                ChildSessions::new("parent-1", &store, PathBuf::from("/repo"), true, false);
            let updates = children.translator_mut(&id).push_record(&crate::Event {
                seq: 1,
                at_ms: 0,
                body: crate::EventBody::ToolStart {
                    id: "call_1".to_string(),
                    name: "shell".to_string(),
                    args: r#"{"command":"sleep 100"}"#.to_string(),
                },
            });
            assert_eq!(updates.len(), 1, "{updates:?}");
        }
        assert_eq!(
            store.lock().unwrap_or_else(PoisonError::into_inner).len(),
            1,
            "the translator is handed back when the turn ends"
        );

        let mut next = ChildSessions::new("parent-1", &store, PathBuf::from("/repo"), true, false);
        let settled = next.translator_mut(&id).settle_open_tools();
        assert_eq!(settled.len(), 1, "{settled:?}");
        match &settled[0] {
            OutgoingUpdate::ToolCallUpdate(patch) => {
                assert_eq!(patch.tool_call_id, "call_1");
                assert_eq!(patch.status, Some("failed"));
            }
            other => panic!("expected the tool call the first turn left open, got {other:?}"),
        }
    }

    #[test]
    fn a_gap_in_the_host_log_is_sent_as_a_notice_to_a_client_that_takes_them() {
        let translator = || UpdateTranslator::new(PathBuf::from("/repo"), false);
        let updates = gap_updates(&mut translator().with_notices(true), 3);
        let [OutgoingUpdate::Notice(notice)] = updates.as_slice() else {
            panic!("{updates:?}");
        };
        assert_eq!(notice.title, crate::missed_events_notice(3));
        assert!(gap_updates(&mut translator().with_notices(true), 0).is_empty());
        assert!(gap_updates(&mut translator(), 3).is_empty());
    }
}
