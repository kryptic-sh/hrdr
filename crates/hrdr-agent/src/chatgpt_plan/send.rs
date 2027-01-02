//! One request on the ChatGPT plan: a token got for it, one refresh after a
//! `401`, and dropping replayed reasoning the account cannot read.

use std::sync::Arc;

use anyhow::Result;
use hrdr_llm::{
    ChatError,
    ChatErrorKind,
    ChatMessage,
    ChatStream,
    Client,
    ToolDef,
};

use super::{
    TurnAccount,
    plan_access,
    plan_allowed,
    request_error,
};
use crate::Agent;
use crate::chatgpt_sign_in::ChatGptSignIn;

impl Agent {
    /// The sign-in whose token this agent's requests carry: `Some` only on the
    /// plan login.
    pub(crate) fn plan_sign_in(&self) -> Result<Option<ChatGptSignIn>> {
        if !self.resolved().is_chatgpt_plan() {
            return Ok(None);
        }
        #[cfg(test)]
        if let Some(sign_in) = &self.plan_sign_in_for_test {
            return Ok(Some(sign_in.clone()));
        }
        ChatGptSignIn::from_user_dirs().map(Some)
    }

    /// When the plan refused replayed reasoning (another login or account made
    /// it), drop every reasoning item from the history and from `request`, a
    /// copy of it being sent, and report `true` if there was any: send again.
    /// With none left this is `false`, which ends the resending.
    pub(crate) fn drop_unreadable_reasoning(
        &mut self,
        error: &anyhow::Error,
        request: &mut [ChatMessage],
    ) -> bool {
        if !self.resolved().is_chatgpt_plan() || !hrdr_llm::is_unreadable_reasoning(error) {
            return false;
        }
        let in_request = strip_reasoning(request);
        let in_history = has_reasoning(&self.messages);
        if in_history {
            strip_reasoning(Arc::make_mut(&mut self.messages).as_mut_slice());
        }
        if !in_request && !in_history {
            return false;
        }
        self.pending_notices.push(
            "OpenAI could not read the earlier reasoning (another account or login made it) \
             — continuing without it"
                .to_string(),
        );
        true
    }
}

pub(crate) fn has_reasoning(messages: &[ChatMessage]) -> bool {
    messages
        .iter()
        .any(|m| !m.responses_reasoning_items.is_empty())
}

/// Drop every replayed reasoning item, reporting whether there was one.
pub(crate) fn strip_reasoning(messages: &mut [ChatMessage]) -> bool {
    let had = has_reasoning(messages);
    for message in messages {
        message.responses_reasoning_items.clear();
    }
    had
}

/// [`Client::chat_stream`], and for the plan (`sign_in` is `Some`) with the
/// token of the turn's account on a copy of `client` that sends this one
/// request, so that the token is never on `client`. Without a usable one
/// nothing is sent.
pub(crate) async fn open_stream(
    sign_in: Option<&ChatGptSignIn>,
    turn: &TurnAccount,
    client: &Client,
    messages: &[ChatMessage],
    tools: &[ToolDef],
) -> Result<ChatStream> {
    let Some(sign_in) = sign_in else {
        return client.chat_stream(messages, tools).await;
    };
    let access = plan_access(sign_in, turn).await?;
    let mut sender = client.clone();
    sender.set_api_key(Some(access.token.expose().to_string()));
    match sender.chat_stream(messages, tools).await {
        Err(error) if status(&error) == Some(401) => {
            let fresh = sign_in
                .refresh_refused(&access.client_id, &access.token)
                .await
                .map_err(request_error)
                .and_then(plan_allowed)?;
            sender.set_api_key(Some(fresh.token.expose().to_string()));
            sender
                .chat_stream(messages, tools)
                .await
                .map_err(refused_again)
        }
        sent => sent,
    }
}

const SIGN_IN_AGAIN: &str = "sign in with ChatGPT again";

fn status(error: &anyhow::Error) -> Option<u16> {
    error.downcast_ref::<ChatError>().and_then(|e| e.status)
}

/// A second `401`, on a refreshed token: only a new sign-in can help.
fn refused_again(error: anyhow::Error) -> anyhow::Error {
    match error.downcast::<ChatError>() {
        Ok(mut refusal) if refusal.status == Some(401) => {
            refusal.kind = ChatErrorKind::Other;
            // The hint for the error's code may say it already.
            if !refusal.message.contains(SIGN_IN_AGAIN) {
                refusal.message = format!("{} — {SIGN_IN_AGAIN}", refusal.message);
            }
            refusal.into()
        }
        Ok(other) => other.into(),
        Err(other) => other,
    }
}
