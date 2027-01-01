//! Interactive asks bridged to the client: guardrail approvals as ACP
//! `session/request_permission`, queued questions as `elicitation/create`.
//!
//! hrdr keeps the security boundary: the client is only offered `allow_once`
//! and `reject_once` (never `allow_always`), a question only reaches a client
//! that advertised form elicitation and every other ask kind fails closed, and
//! a client that cancels or errors settles the ask as cancelled.

use std::sync::Arc;
use std::sync::PoisonError;
use std::sync::atomic::Ordering;

use serde::Serialize;
use serde_json::{
    Map,
    Value,
    json,
};
use tokio::sync::oneshot;

use super::rpc;
use super::{
    RpcError,
    ServerState,
};
use crate::acp::{
    ElicitationCreateParams,
    ElicitationCreateResult,
    ElicitationMode,
    METHOD_ELICITATION_CREATE,
    METHOD_SESSION_REQUEST_PERMISSION,
    PermissionOption,
    PermissionOptionKind,
    PermissionOutcome,
    PermissionRequestParams,
    PermissionResponse,
};
use crate::{
    AskId,
    AskKind,
    AskReply,
    PendingAsk,
    SessionCommand,
    SessionHandle,
};

/// Option id offered for approving one command or one watch run.
const OPTION_ALLOW_ONCE: &str = "allow_once";
/// Option id offered for refusing the command.
const OPTION_REJECT_ONCE: &str = "reject_once";
/// The form field a question's chosen option is submitted under.
const ELICITATION_ANSWER_FIELD: &str = "answer";

/// Reads a client's JSON-RPC `result` — `None` when it answered with an error
/// — into the host's answer for the ask the request was tied to.
type Settle = Box<dyn FnOnce(Option<&Value>) -> AskReply + Send>;

/// How long a pending client request lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RequestScope {
    /// Tied to the prompt turn that raised it and dropped when that turn ends:
    /// a permission offer for a tool call that ends with the turn.
    Turn,
    /// Answered whenever the client gets to it, often after the turn that
    /// raised it: a queued question's elicitation.
    Ask,
}

/// One agent-to-client request this server sent and awaits the answer to.
pub(super) struct PendingRequest {
    /// The session whose prompt raised the ask.
    pub(super) session_id: String,
    /// The host ask the client's answer settles.
    pub(super) ask_id: AskId,
    /// How long the request stays pending.
    scope: RequestScope,
    /// How to read the client's reply.
    settle: Settle,
    /// Where the host answer goes.
    answer: oneshot::Sender<AskReply>,
}

/// The permission options for one guardrail ask: reject first (a client's
/// default fails closed) and allow second, with the ask's own option labels.
/// `None` for an ask that cannot be bridged, or one with fewer than the two
/// guardrail options.
pub(super) fn permission_options(ask: &PendingAsk) -> Option<Vec<PermissionOption>> {
    let deny = ask.options.first()?.clone();
    let allow = ask.options.get(1)?.clone();
    Some(vec![
        PermissionOption {
            option_id: OPTION_REJECT_ONCE.to_string(),
            name: deny,
            kind: PermissionOptionKind::RejectOnce,
        },
        PermissionOption {
            option_id: OPTION_ALLOW_ONCE.to_string(),
            name: allow,
            kind: PermissionOptionKind::AllowOnce,
        },
    ])
}

/// The `session/request_permission` parameters for one guardrail ask.
///
/// A sub-agent's ask names itself in the title and falls back to its own ask
/// id for `toolCallId`, so the client is never pointed at the parent's open
/// call without explanation.
pub(super) fn request_params(
    session_id: &str,
    ask: &PendingAsk,
    tool_call_id: Option<&str>,
    options: Vec<PermissionOption>,
) -> PermissionRequestParams {
    let subagent = matches!(ask.agent, crate::AgentRef::Sub(_));
    let tool_call_id = tool_call_id.map_or_else(|| format!("ask-{}", ask.id.get()), str::to_string);
    let title = if subagent {
        "Approve sub-agent shell command"
    } else {
        "Approve shell command"
    };
    let mut tool_call = json!({
        "toolCallId": tool_call_id,
        "title": title,
        "kind": "execute",
        "status": "in_progress",
        "content": [{
            "type": "content",
            "content": { "type": "text", "text": ask.question },
        }],
    });
    if let AskKind::Guardrail {
        command, reason, ..
    } = &ask.kind
    {
        tool_call["rawInput"] = json!({ "command": command });
        tool_call["content"] = json!([{
            "type": "content",
            "content": { "type": "text", "text": format!("{command}\n\n{reason}") },
        }]);
    }
    PermissionRequestParams {
        session_id: session_id.to_string(),
        tool_call,
        options,
    }
}

/// Map the client's permission outcome onto the host's answer for `ask`.
pub(super) fn answer_for(outcome: &PermissionOutcome, ask: &PendingAsk) -> AskReply {
    let deny = ask
        .options
        .first()
        .cloned()
        .unwrap_or_else(|| "Deny".to_string());
    let allow = ask
        .options
        .get(1)
        .cloned()
        .unwrap_or_else(|| "Allow once".to_string());
    match outcome {
        PermissionOutcome::Selected { option_id } if option_id == OPTION_ALLOW_ONCE => {
            AskReply::Chosen {
                option: 2,
                text: allow,
            }
        }
        PermissionOutcome::Selected { .. } => AskReply::Chosen {
            option: 1,
            text: deny,
        },
        PermissionOutcome::Cancelled => AskReply::Cancelled,
    }
}

/// Bridge one pending interactive ask to the client.
///
/// A guardrail approval is a `session/request_permission` offer, and a queued
/// question is an `elicitation/create` form — the latter only for a client
/// that advertised form elicitation. Anything else (a question without that
/// capability, an ACP provider's permission gate) fails closed: the ask is
/// answered cancelled with no request sent.
pub(super) async fn handle_ask(
    state: &Arc<ServerState>,
    handle: &SessionHandle,
    session_id: &str,
    ask: PendingAsk,
    tool_call_id: Option<String>,
) -> Result<(), RpcError> {
    let elicitation_form = state.client_capabilities().elicitation.form;
    match &ask.kind {
        AskKind::Guardrail { .. } => {
            let Some(options) = permission_options(&ask) else {
                spawn_answer(state, handle, ask.id, AskReply::Cancelled);
                return Ok(());
            };
            let params = request_params(session_id, &ask, tool_call_id.as_deref(), options);
            let settle_ask = ask.clone();
            request_answer(
                state,
                handle,
                session_id,
                &ask,
                ClientRequest {
                    method: METHOD_SESSION_REQUEST_PERMISSION,
                    params: to_params(params)?,
                    scope: RequestScope::Turn,
                    settle: Box::new(move |result| {
                        answer_for(&permission_outcome(result), &settle_ask)
                    }),
                },
            )
            .await
        }
        AskKind::Question if elicitation_form => {
            let params = elicitation_params(session_id, &ask, tool_call_id.as_deref());
            let settle_ask = ask.clone();
            request_answer(
                state,
                handle,
                session_id,
                &ask,
                ClientRequest {
                    method: METHOD_ELICITATION_CREATE,
                    params: to_params(params)?,
                    scope: RequestScope::Ask,
                    settle: Box::new(move |result| {
                        answer_for_elicitation(&elicitation_result(result), &settle_ask)
                    }),
                },
            )
            .await
        }
        _ => {
            spawn_answer(state, handle, ask.id, AskReply::Cancelled);
            Ok(())
        }
    }
}

/// The `elicitation/create` form for a queued question: one required
/// single-select field offering the ask's options as titled enum choices.
pub(super) fn elicitation_params(
    session_id: &str,
    ask: &PendingAsk,
    tool_call_id: Option<&str>,
) -> ElicitationCreateParams {
    let choices = ask
        .options
        .iter()
        .map(|option| json!({ "const": option, "title": option }))
        .collect::<Vec<_>>();
    let mut properties = Map::new();
    properties.insert(
        ELICITATION_ANSWER_FIELD.to_string(),
        json!({ "type": "string", "oneOf": choices }),
    );
    let requested_schema = json!({
        "type": "object",
        "properties": properties,
        "required": [ELICITATION_ANSWER_FIELD],
    });
    ElicitationCreateParams {
        message: ask.question.clone(),
        mode: ElicitationMode::Form { requested_schema },
        session_id: Some(session_id.to_string()),
        tool_call_id: tool_call_id.map(str::to_string),
        request_id: None,
    }
}

/// Map the client's elicitation reply onto the host's answer for a question.
///
/// Only an accepted choice that exactly names one of the ask's options
/// answers the question. A decline, a cancel, an error reply and an answer
/// outside the offered options all leave it dismissed (cancelled), so the
/// asking agent is never told the user chose something they did not.
pub(super) fn answer_for_elicitation(
    result: &ElicitationCreateResult,
    ask: &PendingAsk,
) -> AskReply {
    let ElicitationCreateResult::Accept {
        content: Some(content),
    } = result
    else {
        return AskReply::Cancelled;
    };
    let Some(answer) = content
        .get(ELICITATION_ANSWER_FIELD)
        .and_then(Value::as_str)
    else {
        return AskReply::Cancelled;
    };
    let Some(index) = ask.options.iter().position(|option| option == answer) else {
        return AskReply::Cancelled;
    };
    AskReply::Chosen {
        option: index + 1,
        text: answer.to_string(),
    }
}

/// Encode one agent-to-client request's parameters, reporting a value that
/// cannot be serialized rather than sending a malformed frame.
fn to_params<T: Serialize>(params: T) -> Result<Value, RpcError> {
    serde_json::to_value(params)
        .map_err(|error| RpcError::internal(format!("failed to encode a client request: {error}")))
}

/// One agent-to-client request to send: its method and parameters, how long it
/// stays pending, and how its reply settles the host ask.
struct ClientRequest {
    method: &'static str,
    params: Value,
    scope: RequestScope,
    settle: Settle,
}

/// Send one agent-to-client request tied to `ask` and spawn the task that
/// settles the host ask with the client's answer.
///
/// A write failure fails the ask closed and is reported; an error reply, a
/// malformed result and a dropped reply channel all settle it cancelled.
async fn request_answer(
    state: &Arc<ServerState>,
    handle: &SessionHandle,
    session_id: &str,
    ask: &PendingAsk,
    request: ClientRequest,
) -> Result<(), RpcError> {
    let ClientRequest {
        method,
        params,
        scope,
        settle,
    } = request;
    let request_id = state.next_request_id.fetch_add(1, Ordering::Relaxed);
    let id = Value::from(request_id);
    let key = rpc::request_id_key(&id).expect("a numeric request id always has a canonical key");
    let (answer, answer_rx) = oneshot::channel();
    {
        let mut pending = state
            .pending_requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        pending.insert(
            key.clone(),
            PendingRequest {
                session_id: session_id.to_string(),
                ask_id: ask.id,
                scope,
                settle,
                answer,
            },
        );
    }
    let frame = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    });
    if let Err(error) = state.send_checked(&frame).await {
        state
            .pending_requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&key);
        spawn_answer(state, handle, ask.id, AskReply::Cancelled);
        return Err(RpcError::internal(format!(
            "failed to write {method}: {error}"
        )));
    }
    let handle = handle.clone();
    let ask_id = ask.id;
    let task = tokio::spawn(async move {
        let reply = answer_rx.await.unwrap_or(AskReply::Cancelled);
        let _ = handle
            .command(SessionCommand::Answer { id: ask_id, reply })
            .await;
    });
    let mut tasks = state.tasks.lock().unwrap_or_else(PoisonError::into_inner);
    tasks.retain(|task| !task.is_finished());
    tasks.push(task);
    Ok(())
}

/// The permission outcome a `session/request_permission` result names: an
/// error reply, a missing result or one that does not parse is `cancelled`.
fn permission_outcome(result: Option<&Value>) -> PermissionOutcome {
    result
        .and_then(|value| serde_json::from_value::<PermissionResponse>(value.clone()).ok())
        .map(|response| response.outcome)
        .unwrap_or(PermissionOutcome::Cancelled)
}

/// The elicitation action an `elicitation/create` result names: an error
/// reply, a missing result or one that does not parse is `cancel`.
fn elicitation_result(result: Option<&Value>) -> ElicitationCreateResult {
    result
        .and_then(|value| serde_json::from_value::<ElicitationCreateResult>(value.clone()).ok())
        .unwrap_or(ElicitationCreateResult::Cancel)
}

/// Route a client's response to one of this server's pending asks.
pub(super) fn resolve_response(state: &ServerState, id: &Value, message: &Value) {
    let Some(key) = rpc::request_id_key(id) else {
        return;
    };
    let pending = state
        .pending_requests
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&key);
    let Some(pending) = pending else {
        return;
    };
    let result = message
        .get("error")
        .is_none()
        .then(|| message.get("result"))
        .flatten();
    let _ = pending.answer.send((pending.settle)(result));
}

/// Drop the outstanding request for an ask the host closed.
pub(super) fn close_ask(state: &ServerState, id: AskId) {
    state
        .pending_requests
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .retain(|_, pending| pending.ask_id != id);
}

/// Drop a session's turn-scoped requests when its prompt ends, so an
/// unanswered permission offer cannot outlive the turn that raised it. An ask
/// request stays pending: a queued question's answer arrives whenever the user
/// gives it, often after the turn that asked it.
fn close_session(state: &ServerState, session_id: &str) {
    state
        .pending_requests
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .retain(|_, pending| {
            pending.session_id != session_id || pending.scope != RequestScope::Turn
        });
}

/// Drop every pending request of a session that is closing on the client's
/// request: nothing more of its asks can be answered once it is gone.
pub(super) fn close_session_requests(state: &ServerState, session_id: &str) {
    state
        .pending_requests
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .retain(|_, pending| pending.session_id != session_id);
}

/// Drops a session's pending permission requests when its prompt turn ends,
/// so an unanswered request cannot outlive the prompt that raised it.
pub(super) struct SessionCleanup {
    state: Arc<ServerState>,
    session_id: String,
}

impl SessionCleanup {
    pub(super) fn new(state: Arc<ServerState>, session_id: String) -> Self {
        Self { state, session_id }
    }
}

impl Drop for SessionCleanup {
    fn drop(&mut self) {
        close_session(&self.state, &self.session_id);
    }
}

fn spawn_answer(state: &Arc<ServerState>, handle: &SessionHandle, id: AskId, reply: AskReply) {
    let handle = handle.clone();
    let task = tokio::spawn(async move {
        let _ = handle.command(SessionCommand::Answer { id, reply }).await;
    });
    let mut tasks = state.tasks.lock().unwrap_or_else(PoisonError::into_inner);
    tasks.retain(|task| !task.is_finished());
    tasks.push(task);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn guardrail_ask() -> PendingAsk {
        PendingAsk {
            id: AskId::new(7),
            agent: crate::AgentRef::Main,
            kind: AskKind::Guardrail {
                command: "git push origin --delete feature".to_string(),
                reason: "deleting a remote branch".to_string(),
                repeat: false,
            },
            question: "Allow destructive shell command?".to_string(),
            options: vec!["Deny".to_string(), "Allow once".to_string()],
        }
    }

    #[test]
    fn a_guardrail_ask_offers_only_reject_once_and_allow_once() {
        let options = permission_options(&guardrail_ask()).expect("guardrail options");
        assert_eq!(options.len(), 2, "{options:?}");
        assert_eq!(options[0].option_id, OPTION_REJECT_ONCE);
        assert_eq!(options[0].kind, PermissionOptionKind::RejectOnce);
        assert_eq!(options[0].name, "Deny");
        assert_eq!(options[1].option_id, OPTION_ALLOW_ONCE);
        assert_eq!(options[1].kind, PermissionOptionKind::AllowOnce);
        assert_eq!(options[1].name, "Allow once");
        assert!(
            options
                .iter()
                .all(|option| option.kind != PermissionOptionKind::AllowAlways),
            "no allow_always is ever offered: {options:?}"
        );
    }

    #[test]
    fn an_ask_without_two_options_has_no_permission_request() {
        let mut ask = guardrail_ask();
        ask.options = vec!["Deny".to_string()];
        assert_eq!(permission_options(&ask), None);
    }

    #[test]
    fn the_permission_request_names_the_command_and_the_ask() {
        let ask = guardrail_ask();
        let options = permission_options(&ask).expect("options");
        let params = request_params("sess-1", &ask, Some("call_1"), options);
        assert_eq!(params.session_id, "sess-1");
        assert_eq!(params.tool_call["toolCallId"], json!("call_1"));
        assert_eq!(params.tool_call["title"], json!("Approve shell command"));
        assert_eq!(params.tool_call["kind"], json!("execute"));
        assert_eq!(
            params.tool_call["rawInput"],
            json!({ "command": "git push origin --delete feature" })
        );
        let text = params.tool_call["content"][0]["content"]["text"]
            .as_str()
            .expect("question text");
        assert!(text.contains("git push origin --delete feature"), "{text}");
        assert!(text.contains("deleting a remote branch"), "{text}");
    }

    #[test]
    fn a_sub_agent_ask_names_itself_and_falls_back_to_its_own_ask_id() {
        let mut ask = guardrail_ask();
        ask.agent = crate::AgentRef::Sub(crate::SubagentId::new("003-edit"));
        let options = permission_options(&ask).expect("options");
        let params = request_params("sess-1", &ask, None, options);
        assert_eq!(
            params.tool_call["title"],
            json!("Approve sub-agent shell command"),
            "the title says a sub-agent is asking"
        );
        assert_eq!(
            params.tool_call["toolCallId"],
            json!("ask-7"),
            "never the parent's open tool call id"
        );
        assert_eq!(
            params.tool_call["rawInput"],
            json!({ "command": "git push origin --delete feature" })
        );

        // A main-agent ask with no open call also falls back to its ask id.
        let main_ask = guardrail_ask();
        let params = request_params(
            "sess-1",
            &main_ask,
            None,
            permission_options(&main_ask).expect("options"),
        );
        assert_eq!(params.tool_call["title"], json!("Approve shell command"));
        assert_eq!(params.tool_call["toolCallId"], json!("ask-7"));
    }

    #[test]
    fn a_selected_allow_once_answers_the_host_allow_option() {
        let ask = guardrail_ask();
        let reply = answer_for(
            &PermissionOutcome::Selected {
                option_id: OPTION_ALLOW_ONCE.to_string(),
            },
            &ask,
        );
        assert_eq!(
            reply,
            AskReply::Chosen {
                option: 2,
                text: "Allow once".to_string(),
            }
        );
    }

    #[test]
    fn a_selected_reject_once_denies_the_command() {
        let ask = guardrail_ask();
        let reply = answer_for(
            &PermissionOutcome::Selected {
                option_id: OPTION_REJECT_ONCE.to_string(),
            },
            &ask,
        );
        assert_eq!(
            reply,
            AskReply::Chosen {
                option: 1,
                text: "Deny".to_string(),
            }
        );
    }

    #[test]
    fn an_unknown_option_or_a_cancel_fails_closed() {
        let ask = guardrail_ask();
        assert_eq!(
            answer_for(
                &PermissionOutcome::Selected {
                    option_id: "something-else".to_string(),
                },
                &ask,
            ),
            AskReply::Chosen {
                option: 1,
                text: "Deny".to_string(),
            }
        );
        assert_eq!(
            answer_for(&PermissionOutcome::Cancelled, &ask),
            AskReply::Cancelled
        );
    }

    fn question_ask() -> PendingAsk {
        PendingAsk {
            id: AskId::new(9),
            agent: crate::AgentRef::Main,
            kind: AskKind::Question,
            question: "Which database?".to_string(),
            options: vec!["SQLite".to_string(), "Postgres".to_string()],
        }
    }

    #[test]
    fn a_question_elicitation_offers_the_asks_options_as_a_required_choice() {
        let ask = question_ask();
        let params = elicitation_params("sess-1", &ask, Some("call_1"));
        assert_eq!(
            serde_json::to_value(&params).expect("elicitation params serialize"),
            json!({
                "message": "Which database?",
                "mode": "form",
                "requestedSchema": {
                    "type": "object",
                    "properties": {
                        "answer": {
                            "type": "string",
                            "oneOf": [
                                { "const": "SQLite", "title": "SQLite" },
                                { "const": "Postgres", "title": "Postgres" }
                            ]
                        }
                    },
                    "required": ["answer"]
                },
                "sessionId": "sess-1",
                "toolCallId": "call_1"
            })
        );
        let untied = elicitation_params("sess-1", &ask, None);
        assert_eq!(untied.tool_call_id, None);
        assert_eq!(untied.request_id, None);
    }

    #[test]
    fn an_accepted_choice_answers_the_question_with_that_option() {
        let ask = question_ask();
        let reply = answer_for_elicitation(
            &ElicitationCreateResult::Accept {
                content: Some(json!({ "answer": "Postgres" })),
            },
            &ask,
        );
        assert_eq!(
            reply,
            AskReply::Chosen {
                option: 2,
                text: "Postgres".to_string(),
            }
        );
    }

    #[test]
    fn an_elicitation_reply_outside_the_offered_options_fails_closed() {
        let ask = question_ask();
        for declined in [
            ElicitationCreateResult::Decline,
            ElicitationCreateResult::Cancel,
            ElicitationCreateResult::Unknown,
            ElicitationCreateResult::Accept { content: None },
            ElicitationCreateResult::Accept {
                content: Some(json!({})),
            },
            ElicitationCreateResult::Accept {
                content: Some(json!({ "answer": "MySQL" })),
            },
            ElicitationCreateResult::Accept {
                content: Some(json!({ "answer": 2 })),
            },
        ] {
            assert_eq!(
                answer_for_elicitation(&declined, &ask),
                AskReply::Cancelled,
                "{declined:?}"
            );
        }
    }

    fn pending_request(session_id: &str, scope: RequestScope) -> PendingRequest {
        let (answer, _answer_rx) = oneshot::channel();
        PendingRequest {
            session_id: session_id.to_string(),
            ask_id: AskId::new(1),
            scope,
            settle: Box::new(|_| AskReply::Cancelled),
            answer,
        }
    }

    /// A server state holding `entries`, keyed as given.
    fn state_with_requests(entries: &[(&str, &str, RequestScope)]) -> ServerState {
        let service = Arc::new(crate::SessionService::new(crate::SessionServiceConfig {
            config: crate::AgentConfig::default(),
            trust: crate::TrustMode::Trusted,
            ask_policy: crate::AskPolicy::FailClosed,
        }));
        let writer: crate::acp::SharedWriter =
            Arc::new(tokio::sync::Mutex::new(Box::new(tokio::io::sink())));
        let pending = entries
            .iter()
            .map(|(key, session_id, scope)| {
                ((*key).to_string(), pending_request(session_id, *scope))
            })
            .collect();
        ServerState {
            service,
            confined_launch: false,
            unix_style_paths: true,
            writer,
            sessions: super::super::session::SessionStore::default(),
            in_flight: std::sync::Mutex::new(std::collections::HashMap::new()),
            client_capabilities: std::sync::Mutex::new(crate::acp::ClientCapabilities::default()),
            tasks: std::sync::Mutex::new(Vec::new()),
            pending_requests: std::sync::Mutex::new(pending),
            next_request_id: std::sync::atomic::AtomicU64::new(1),
        }
    }

    fn pending_keys(state: &ServerState) -> Vec<String> {
        let mut keys: Vec<String> = state
            .pending_requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .cloned()
            .collect();
        keys.sort();
        keys
    }

    #[test]
    fn a_turn_end_drops_the_turns_permission_offers_and_keeps_its_question_requests() {
        let state = state_with_requests(&[
            ("offer", "sess-1", RequestScope::Turn),
            ("question", "sess-1", RequestScope::Ask),
            ("other-offer", "sess-2", RequestScope::Turn),
        ]);
        close_session(&state, "sess-1");
        assert_eq!(
            pending_keys(&state),
            vec!["other-offer".to_string(), "question".to_string()],
            "the ended turn's offer goes, its question and another session's offer stay"
        );
    }

    #[test]
    fn closing_a_session_drops_every_request_of_that_session_and_no_other() {
        let state = state_with_requests(&[
            ("offer", "sess-1", RequestScope::Turn),
            ("question", "sess-1", RequestScope::Ask),
            ("other-question", "sess-2", RequestScope::Ask),
        ]);
        close_session_requests(&state, "sess-1");
        assert_eq!(
            pending_keys(&state),
            vec!["other-question".to_string()],
            "a closed session answers nothing more, and other sessions keep theirs"
        );
    }
}
