//! One sign-in attempt: authorize, callback, exchange, validate, save.

use std::fmt;
use std::path::Path;

use anyhow::{
    Context,
    anyhow,
};
use tokio::net::TcpListener;

use super::callback::{
    self,
    CALLBACK_PATH,
};
use super::id_token::{
    self,
    Jwks,
};
use super::secret::Secret;
use super::store::{
    self,
    Account,
    AccountSummary,
};
use super::{
    AGENT_NAME_HINT,
    ChatGptSignIn,
    RESOURCE,
    SCOPES,
    STARTER_CLIENT_ID,
    host_id,
    http,
    lock,
};
use crate::config::CHATGPT_PROVIDER_ALIASES;
use crate::store_lock::StoreLock;

/// Which account to sign in.
#[derive(Debug, Clone, Copy)]
pub enum SignInTarget<'a> {
    /// Register a new client id: a first sign-in, or another account.
    New,
    /// A saved account, by its issued client id.
    Saved(&'a str),
    /// A saved account, asking for consent again: only when the user chooses
    /// to enable ChatGPT plan use after declining it.
    EnablePlan(&'a str),
}

/// Why a sign-in attempt ended without an account.
#[derive(Debug)]
pub enum SignInError {
    /// The user declined in the browser.
    Denied,
    /// The browser never came back.
    TimedOut,
    Failed(anyhow::Error),
}

impl SignInError {
    pub(super) fn failed(why: &str) -> Self {
        Self::Failed(anyhow!("{why}"))
    }
}

impl From<anyhow::Error> for SignInError {
    fn from(e: anyhow::Error) -> Self {
        Self::Failed(e)
    }
}

impl fmt::Display for SignInError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Denied => f.write_str("sign-in was declined"),
            Self::TimedOut => f.write_str("timed out waiting for the browser"),
            Self::Failed(e) => write!(f, "{e:#}"),
        }
    }
}

impl std::error::Error for SignInError {}

/// A sign-in that was saved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedIn {
    /// The account, now the active one.
    pub account: AccountSummary,
    /// Why the retired Codex login may still be in `auth.json`, when removing
    /// it failed. The sign-in stands all the same, and the next one tries again.
    pub old_login_error: Option<String>,
}

/// How [`PendingSignIn::finish`] ended.
#[derive(Debug)]
pub enum Finished {
    /// Signed in and saved, and now the active account.
    SignedIn(SignedIn),
    /// OpenAI refused the code of a fresh registration. Open the new attempt's
    /// URL and finish it; it will not ask for another retry.
    Retry(Box<PendingSignIn>),
}

/// An attempt waiting for its callback. Dropping it, or the `finish` future,
/// cancels it and closes the listener.
#[derive(Debug)]
pub struct PendingSignIn {
    sign_in: ChatGptSignIn,
    listener: std::net::TcpListener,
    redirect_uri: String,
    /// The saved account being signed in again; `None` when registering.
    saved: Option<Saved>,
    state: Secret,
    nonce: Secret,
    host_id: String,
    verifier: Secret,
    authorize_url: Secret,
    printable_url: Secret,
}

#[derive(Debug)]
struct Saved {
    client_id: String,
}

impl ChatGptSignIn {
    /// Start an attempt: mint what it needs and bind its listener, before any
    /// browser is opened.
    ///
    /// # Errors
    ///
    /// On an unsupported processor, an unknown saved account, an unreadable
    /// file or a listener that cannot be bound.
    pub fn begin(&self, target: SignInTarget<'_>) -> Result<PendingSignIn, SignInError> {
        id_token::check_cpu()?;
        let host_id = host_id::load_or_mint(&self.host_id)?;
        self.begin_on(host_id, target)
    }

    /// [`Self::begin`] with the host id already read, as reading it can block
    /// on another process.
    pub(super) fn begin_on(
        &self,
        host_id: String,
        target: SignInTarget<'_>,
    ) -> Result<PendingSignIn, SignInError> {
        let consent = matches!(target, SignInTarget::EnablePlan(_));
        let (saved, account) = match target {
            SignInTarget::New => (None, Account::default()),
            SignInTarget::Saved(client_id) | SignInTarget::EnablePlan(client_id) => {
                let account = store::load(&self.credentials)?
                    .accounts
                    .remove(client_id)
                    .ok_or_else(|| anyhow!("no saved ChatGPT account with that client id"))?;
                let saved = Saved {
                    client_id: client_id.to_string(),
                };
                (Some(saved), account)
            }
        };
        let listener =
            crate::bind_callback_listener(0).context("binding the sign-in callback listener")?;
        let port = listener
            .local_addr()
            .context("reading the callback listener's port")?
            .port();
        let redirect_uri = format!("http://127.0.0.1:{port}{CALLBACK_PATH}");
        let state = crate::generate_state();
        let nonce = crate::generate_state();
        let (verifier, challenge) = crate::generate_pkce();

        let client_id = saved
            .as_ref()
            .map_or(STARTER_CLIENT_ID, |saved| &saved.client_id);
        let mut params = vec![
            ("client_id", client_id),
            ("ext_agent_host_id", &host_id),
            ("response_type", "code"),
            ("redirect_uri", &redirect_uri),
            ("scope", SCOPES),
            ("resource", RESOURCE),
            ("state", &state),
            ("nonce", &nonce),
            ("code_challenge_method", "S256"),
            ("code_challenge", &challenge),
        ];
        if saved.is_none() {
            params.push(("agent_name_hint", AGENT_NAME_HINT));
        }
        if consent {
            params.push(("prompt", "consent"));
        }
        let url = |params: &[(&str, &str)]| {
            reqwest::Url::parse_with_params(&self.endpoints.authorize, params)
                .context("building the authorization URL")
        };
        let printable_url = url(&params)?.to_string().into();
        if let Some(id_token) = &account.id_token {
            params.push(("id_token_hint", id_token.expose()));
        }
        if saved.is_some()
            && let Some(email) = &account.email
        {
            params.push(("login_hint", email));
        }
        let authorize_url = url(&params)?.to_string().into();

        Ok(PendingSignIn {
            sign_in: self.clone(),
            listener,
            redirect_uri,
            saved,
            state: state.into(),
            nonce: nonce.into(),
            host_id,
            verifier: verifier.into(),
            authorize_url,
            printable_url,
        })
    }
}

impl PendingSignIn {
    /// The URL to open in the browser. It can carry the account's ID token and
    /// email: hand it to the browser, and never print or log it.
    pub fn authorize_url(&self) -> &Secret {
        &self.authorize_url
    }

    /// The same request without the account hints, safe to show for pasting
    /// into a browser on this machine. It then asks which account to use.
    pub fn printable_url(&self) -> &str {
        self.printable_url.expose()
    }

    /// Wait for the browser, exchange the code, validate the ID token and save.
    ///
    /// # Errors
    ///
    /// When the user declines, the browser never returns, or any check fails.
    /// A registration whose id was already issued stays saved.
    pub async fn finish(self) -> Result<Finished, SignInError> {
        let sign_in = self.sign_in;
        let endpoints = &sign_in.endpoints;
        let listener =
            TcpListener::from_std(self.listener).context("using the sign-in callback listener")?;
        let expected = callback::Expected {
            state: self.state.expose(),
            issuer: &endpoints.issuer,
            client_id: self.saved.as_ref().map(|saved| saved.client_id.as_str()),
        };
        let callback = tokio::time::timeout(
            sign_in.callback_timeout,
            callback::wait(&listener, &expected),
        )
        .await
        .map_err(|_| SignInError::TimedOut)??;
        drop(listener);
        let client_id = callback.client_id;

        // Kept whatever happens next: OpenAI has issued it.
        if self.saved.is_none() {
            sign_in.remember_registration(&client_id).await?;
        }

        let exchange = http::token_grant(
            &endpoints.token,
            &[
                ("grant_type", "authorization_code"),
                ("client_id", &client_id),
                ("code", callback.code.expose()),
                ("code_verifier", self.verifier.expose()),
                ("redirect_uri", &self.redirect_uri),
                ("resource", RESOURCE),
            ],
        )
        .await;
        let response = match exchange {
            Ok(response) => response,
            // A returning attempt never gets here, which limits it to one.
            Err(e) if self.saved.is_none() && e.code() == Some("invalid_grant") => {
                let retry = sign_in.begin_on(self.host_id, SignInTarget::Saved(&client_id))?;
                return Ok(Finished::Retry(Box::new(retry)));
            }
            Err(e) => return Err(SignInError::Failed(e.into())),
        };
        let id_token = response
            .id_token
            .clone()
            .ok_or_else(|| SignInError::failed("the token response has no ID token"))?;
        let jwks: Jwks = http::get_json(&endpoints.jwks, "the signing keys").await?;
        let identity = id_token::validate(
            id_token.expose(),
            &jwks,
            &id_token::Expected {
                issuer: &endpoints.issuer,
                client_id: &client_id,
                nonce: self.nonce.expose(),
                now_secs: crate::unix_millis() / 1000,
            },
        )?;
        let lock = lock::acquire(&sign_in.credentials, sign_in.lock_timeout).await?;
        // The removal below must not wait: its lock is taken here, where giving
        // up still changes nothing, and off the runtime, as the wait blocks.
        let old_login = sign_in.credentials.with_file_name("auth.json");
        let held = {
            let path = old_login.clone();
            tokio::task::spawn_blocking(move || crate::auth_store::lock_for_removal(&path, false))
                .await
                .map_err(|_| anyhow!("locking auth.json stopped unexpectedly"))?
        };
        let mut file = store::load(&sign_in.credentials)?;
        let account = file.accounts.entry(client_id.clone()).or_default();
        if account.sub.as_ref().is_some_and(|sub| *sub != identity.sub) {
            return Err(SignInError::failed(
                "the browser signed in to a different account",
            ));
        }
        *account = Account {
            sub: Some(identity.sub),
            email: identity.email,
            id_token: Some(id_token),
            tokens: Some(response.into_tokens(None)),
        };
        let account = account.clone();
        file.active = Some(client_id.clone());
        store::save(&sign_in.credentials, &file)?;
        drop(lock);
        // Only now that the new sign-in is saved, and with no await left: a
        // caller that gives up cannot lose the outcome in between.
        let old_login_error = held
            .and_then(|held| remove_old_login(&old_login, held))
            .err()
            .map(|e| e.to_string());
        Ok(Finished::SignedIn(SignedIn {
            account: file.summary(&client_id, &account),
            old_login_error,
        }))
    }
}

/// Drop the retired Codex login's tokens from `auth.json`, once a sign-in has
/// replaced it. Older versions saved them under an alias of `openai`. An API key
/// stays, as does every other provider's entry.
fn remove_old_login(auth_json: &Path, held: Option<StoreLock>) -> anyhow::Result<bool> {
    let names: Vec<&str> = std::iter::once("openai")
        .chain(CHATGPT_PROVIDER_ALIASES.iter().copied())
        .collect();
    crate::auth_store::remove_oauth_at(auth_json, held, &names, false)
}

impl ChatGptSignIn {
    /// Save a newly issued client id, leaving any record of it as it is.
    async fn remember_registration(&self, client_id: &str) -> anyhow::Result<()> {
        let _lock = lock::acquire(&self.credentials, self.lock_timeout).await?;
        let mut file = store::load(&self.credentials)?;
        file.accounts.entry(client_id.to_string()).or_default();
        store::save(&self.credentials, &file)
    }
}
