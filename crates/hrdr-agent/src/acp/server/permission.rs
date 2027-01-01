//! Guardrail approval asks bridged to ACP `session/request_permission`.
//!
//! hrdr keeps the security boundary: the client is only offered `allow_once`
//! and `reject_once` (never `allow_always`), every other ask kind fails closed,
//! and a client that cancels, errors or never answers leaves the command
//! blocked.

use std::sync::Arc;
use std::sync::PoisonError;
use std::sync::atomic::Ordering;

use serde_json::{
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

/// One `session/request_permission` this server sent and awaits the answer to.
pub(super) struct PendingPermission {
    /// The session whose prompt raised the ask.
    pub(super) session_id: String,
    /// The host ask the client's answer settles.
    pub(super) ask_id: AskId,
    /// Where the parsed client outcome goes.
    pub(super) reply: oneshot::Sender<PermissionOutcome>,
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
pub(super) async fn handle_ask(
    state: &Arc<ServerState>,
    handle: &SessionHandle,
    session_id: &str,
    ask: PendingAsk,
    tool_call_id: Option<String>,
) -> Result<(), RpcError> {
    let bridged = matches!(ask.kind, AskKind::Guardrail { .. });
    let options = bridged.then(|| permission_options(&ask)).flatten();
    let Some(options) = options else {
        // Anything but a guardrail approval fails closed: questions need
        // elicitation, which this server does not offer yet.
        spawn_answer(state, handle, ask.id, AskReply::Cancelled);
        return Ok(());
    };
    let request_id = state.next_request_id.fetch_add(1, Ordering::Relaxed);
    let id = Value::from(request_id);
    let params = request_params(session_id, &ask, tool_call_id.as_deref(), options);
    let key = rpc::request_id_key(&id).expect("a numeric request id always has a canonical key");
    let (reply, outcome_rx) = oneshot::channel();
    {
        let mut pending = state
            .permission_requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        pending.insert(
            key.clone(),
            PendingPermission {
                session_id: session_id.to_string(),
                ask_id: ask.id,
                reply,
            },
        );
    }
    let frame = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": METHOD_SESSION_REQUEST_PERMISSION,
        "params": params,
    });
    if let Err(error) = state.send_checked(&frame).await {
        state
            .permission_requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&key);
        spawn_answer(state, handle, ask.id, AskReply::Cancelled);
        return Err(RpcError::internal(format!(
            "failed to write session/request_permission: {error}"
        )));
    }
    let handle = handle.clone();
    let task = tokio::spawn(async move {
        let outcome = outcome_rx.await.unwrap_or(PermissionOutcome::Cancelled);
        let reply = answer_for(&outcome, &ask);
        let _ = handle
            .command(SessionCommand::Answer { id: ask.id, reply })
            .await;
    });
    let mut tasks = state.tasks.lock().unwrap_or_else(PoisonError::into_inner);
    tasks.retain(|task| !task.is_finished());
    tasks.push(task);
    Ok(())
}

/// Route a client's response to one of this server's permission requests.
pub(super) fn resolve_response(state: &ServerState, id: &Value, message: &Value) {
    let Some(key) = rpc::request_id_key(id) else {
        return;
    };
    let pending = state
        .permission_requests
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&key);
    let Some(pending) = pending else {
        return;
    };
    let outcome = if message.get("error").is_some() {
        PermissionOutcome::Cancelled
    } else {
        message
            .get("result")
            .cloned()
            .and_then(|result| serde_json::from_value::<PermissionResponse>(result).ok())
            .map(|response| response.outcome)
            .unwrap_or(PermissionOutcome::Cancelled)
    };
    let _ = pending.reply.send(outcome);
}

/// Drop the outstanding permission request for an ask the host closed.
pub(super) fn close_ask(state: &ServerState, id: AskId) {
    state
        .permission_requests
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .retain(|_, pending| pending.ask_id != id);
}

/// Drop a session's outstanding permission requests when its prompt ends.
fn close_session(state: &ServerState, session_id: &str) {
    state
        .permission_requests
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
}
