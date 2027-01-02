//! Inference on the ChatGPT plan login: the account in use, its token and its
//! models. The sign-in itself is [`crate::chatgpt_sign_in`]'s, and the request
//! shape is `hrdr-llm`'s.
//!
//! The plan login is the built-in `openai` provider with no API key and a
//! signed-in account: the model identity stays `openai://<model>`.

mod account;
mod listing;
mod models;
mod rederive;
mod send;
#[cfg(test)]
mod tests;

use std::fmt;
use std::sync::{
    Arc,
    Mutex,
    MutexGuard,
    PoisonError,
};
use std::time::Duration;

use anyhow::{
    Result,
    bail,
};
use hrdr_llm::{
    ChatError,
    ChatErrorKind,
};

use crate::chatgpt_sign_in::{
    Access,
    AccessError,
    AccountStatus,
    AccountSummary,
    ChatGptSignIn,
};

pub use listing::{
    CatalogSource,
    ChatGptCatalogResult,
    ChatGptModel,
    parse_catalog,
};
pub(crate) use listing::{
    ReadError,
    read_body_capped,
};
pub use models::chatgpt_plan_model_catalog;
pub(crate) use models::{
    cached_listed,
    cached_model,
    chatgpt_plan_default_model,
};
pub(crate) use send::{
    has_reasoning,
    open_stream,
    strip_reasoning,
};

/// What a request refused for want of the plan permission says.
const PLAN_USE_OFF: &str = "ChatGPT plan use is off for this sign-in. Enable it with /login → \
                            Continue with ChatGPT, or use an OpenAI API key ($OPENAI_API_KEY). \
                            Nothing was sent.";

/// How long quitting waits for refreshes and sign-outs: over the longest one
/// request takes with a revocation's own limit.
const QUIT_WAIT_TIMEOUT: Duration = Duration::from_secs(45);

/// The account a turn's requests are sent with: pinned by its first, since they
/// carry reasoning only that account can read, and held only while the turn
/// runs. Outside a turn nothing is pinned, and a request takes the active
/// account.
#[derive(Default)]
pub(crate) struct TurnAccount(Arc<Mutex<Pin>>);

#[derive(Default)]
enum Pin {
    #[default]
    Idle,
    /// A turn is running, with the client id of its account once chosen.
    Turn(Option<String>),
}

/// Ends the turn of a [`TurnAccount`] when dropped, however the turn ends.
pub(crate) struct TurnGuard(Arc<Mutex<Pin>>);

impl TurnAccount {
    pub(crate) fn begin_turn(&self) -> TurnGuard {
        *lock(&self.0) = Pin::Turn(None);
        TurnGuard(Arc::clone(&self.0))
    }

    fn pinned(&self) -> Option<String> {
        match &*lock(&self.0) {
            Pin::Turn(client_id) => client_id.clone(),
            Pin::Idle => None,
        }
    }

    fn pin(&self, client_id: String) {
        if let Pin::Turn(slot) = &mut *lock(&self.0) {
            *slot = Some(client_id);
        }
    }
}

impl Drop for TurnGuard {
    fn drop(&mut self) {
        *lock(&self.0) = Pin::Idle;
    }
}

fn lock(pin: &Mutex<Pin>) -> MutexGuard<'_, Pin> {
    pin.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Marks an error as the token refresh's rather than the request's. A frontend
/// that gets only the text retries a turn by it: "request failed" is one of
/// [`hrdr_llm::is_transient`]'s phrases.
#[derive(Debug)]
pub(crate) struct TokenRefreshFailed;

impl fmt::Display for TokenRefreshFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the ChatGPT token refresh request failed")
    }
}

/// The active account of `sign_in`, when it holds tokens.
///
/// # Errors
///
/// When the credential file cannot be read or understood. A missing one holds
/// no account.
fn signed_in_account(sign_in: &ChatGptSignIn) -> Result<Option<AccountSummary>> {
    Ok(sign_in
        .active_account()?
        .filter(|account| matches!(account.status, AccountStatus::SignedIn { .. })))
}

/// The signed-in active account of this machine's user.
pub(crate) fn active_account() -> Option<AccountSummary> {
    signed_in_account(&ChatGptSignIn::from_user_dirs().ok()?)
        .ok()
        .flatten()
}

/// Whether a ChatGPT plan sign-in is in use, signed in with or without the plan
/// permission. With it, the built-in `openai` without an API key runs on the
/// plan rather than on the Codex login.
///
/// A credential file that cannot be read counts: the request then fails with
/// the reason, instead of going to another login unasked.
pub fn chatgpt_plan_signed_in() -> bool {
    ChatGptSignIn::from_user_dirs()
        .is_ok_and(|sign_in| !matches!(signed_in_account(&sign_in), Ok(None)))
}

/// A token to send one request with, refreshed if due: of the account the turn
/// under way has pinned, else of the active one, which a turn then pins.
///
/// # Errors
///
/// When no account is signed in, the token cannot be had, or the account did
/// not grant plan use: then nothing may be sent.
async fn plan_access(sign_in: &ChatGptSignIn, turn: &TurnAccount) -> Result<Access> {
    let client_id = match turn.pinned() {
        Some(client_id) => client_id,
        None => {
            signed_in_account(sign_in)?
                .ok_or_else(|| request_error(AccessError::SignInAgain))?
                .client_id
        }
    };
    let access = sign_in
        .access_token(&client_id)
        .await
        .map_err(request_error)?;
    turn.pin(client_id);
    plan_allowed(access)
}

/// `error` with a class for the request's retry loop, which then does not guess
/// one from the text. One worth a retry is marked [`TokenRefreshFailed`].
pub(crate) fn request_error(error: AccessError) -> anyhow::Error {
    let passing = error.passing();
    let refusal = ChatError {
        status: passing.flatten(),
        retry_after: None,
        kind: match passing {
            Some(_) => ChatErrorKind::Transient,
            None => ChatErrorKind::Other,
        },
        message: error.to_string(),
    };
    let refusal = anyhow::Error::new(refusal);
    match passing {
        Some(_) => refusal.context(TokenRefreshFailed),
        None => refusal,
    }
}

fn plan_allowed(access: Access) -> Result<Access> {
    if !access.plan_use {
        bail!(PLAN_USE_OFF);
    }
    Ok(access)
}

/// Whether the active signed-in account may use the ChatGPT plan; `None` when
/// none is signed in or the credential file cannot be read.
pub fn chatgpt_plan_use() -> Option<bool> {
    active_account().and_then(|account| account.status.plan_use())
}

/// Wait for any token refresh or sign-out under way, for a limited time. Await
/// it before the process ends or replaces itself: a refresh cut off can lose the
/// rotated token.
pub async fn wait_for_chatgpt_refreshes() {
    if let Ok(sign_in) = ChatGptSignIn::from_user_dirs() {
        wait_within(&sign_in, QUIT_WAIT_TIMEOUT).await;
    }
}

async fn wait_within(sign_in: &ChatGptSignIn, limit: Duration) {
    if tokio::time::timeout(limit, sign_in.wait_for_refreshes())
        .await
        .is_err()
    {
        tracing::warn!("gave up waiting for a ChatGPT refresh or sign-out");
    }
}
