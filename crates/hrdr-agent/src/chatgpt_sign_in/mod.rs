//! Sign in with ChatGPT through OpenAI's route for open-source apps: sign-in,
//! credentials, refresh and sign-out.
//!
//! Frontends reach it through `/login`'s "Continue with ChatGPT". Inference on a
//! signed-in account is [`crate::chatgpt_plan_signed_in`] and what follows from
//! it. A saved sign-in removes the retired Codex login's tokens from
//! `auth.json`. The plan is `docs/plan/chatgpt-sign-in.md`.
//!
//! Everything starts from a [`ChatGptSignIn`]:
//!
//! 1. [`ChatGptSignIn::sign_in_in_browser`] does the next two steps, or
//!    [`ChatGptSignIn::begin`] starts an attempt; open
//!    [`PendingSignIn::authorize_url`] in a browser.
//! 2. [`PendingSignIn::finish`] waits for the callback and saves the account.
//!    It may answer [`Finished::Retry`]: open the new URL and call it again.
//! 3. [`ChatGptSignIn::access_token`] gives a usable token, refreshing it when
//!    due; [`ChatGptSignIn::refresh_refused`] handles a `401`.
//! 4. [`ChatGptSignIn::sign_out`] clears the tokens, then revokes them. Wait
//!    for it before quitting or offering sign-in again.
//!
//! Before quitting, await [`ChatGptSignIn::wait_for_refreshes`].

mod access;
mod browser;
mod callback;
mod flow;
mod host_id;
mod http;
mod id_token;
mod lock;
mod notice;
mod secret;
mod sign_out;
mod store;
#[cfg(test)]
pub(crate) mod tests;

use std::net::IpAddr;
use std::path::{
    Path,
    PathBuf,
};
use std::time::Duration;

use anyhow::{
    Result,
    anyhow,
};

pub use access::{
    Access,
    AccessError,
};
pub use flow::{
    Finished,
    PendingSignIn,
    SignInError,
    SignInTarget,
    SignedIn,
};
pub use secret::Secret;
pub use sign_out::SignOut;
pub use store::{
    AccountStatus,
    AccountSummary,
};

/// The OpenID issuer, as ID tokens and callbacks name it.
pub const ISSUER: &str = "https://auth.openai.com";
/// Where the browser is sent.
pub const AUTHORIZE_URL: &str = "https://auth.openai.com/api/accounts/authorize";
/// Code exchange and refresh.
pub const TOKEN_URL: &str = "https://auth.openai.com/api/accounts/oauth/token";
/// The discovery document, which names the revocation endpoint.
pub const DISCOVERY_URL: &str = "https://auth.openai.com/.well-known/openid-configuration";
/// The keys ID tokens are signed with.
pub const JWKS_URL: &str = "https://auth.openai.com/.well-known/jwks.json";
/// Identity and ChatGPT plan scopes.
pub const SCOPES: &str =
    "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
/// The scope without which the sign-in stands but plan use is off.
pub const PLAN_SCOPE: &str = "chatgpt.tokens.use.direct";
/// The API the tokens are for.
pub const RESOURCE: &str = "https://api.openai.com/v1";
/// The client id that registers a new installation. Never saved or exchanged.
pub const STARTER_CLIENT_ID: &str = "dynamic_agent_client";
/// The app name shown when registering.
pub const AGENT_NAME_HINT: &str = "hrdr";

/// How long [`PendingSignIn::finish`] waits for the browser: signing in can
/// involve MFA and account pickers.
const CALLBACK_TIMEOUT: Duration = Duration::from_secs(60 * 60);
/// How long a change to the credential file waits for the lock. The longest
/// any holder keeps it is one token request, which the HTTP client cuts off
/// well before this; a queue of several such holders can still outlast it.
const LOCK_TIMEOUT: Duration = Duration::from_secs(90);
/// How long a caller whose token still works waits on an early refresh before
/// it takes that token instead.
const EARLY_REFRESH_TIMEOUT: Duration = Duration::from_secs(5);
/// After an early refresh that did not succeed, how long until the next one.
const EARLY_REFRESH_RETRY_DELAY: Duration = Duration::from_secs(60);
/// The longest a revocation takes, its discovery and retries included.
const REVOKE_TIMEOUT: Duration = Duration::from_secs(20);

/// The addresses the flow talks to. Only tests use others than the constants.
#[derive(Debug, Clone)]
struct Endpoints {
    issuer: String,
    authorize: String,
    token: String,
    discovery: String,
    jwks: String,
    resource: String,
}

impl Default for Endpoints {
    fn default() -> Self {
        Self {
            issuer: ISSUER.into(),
            authorize: AUTHORIZE_URL.into(),
            token: TOKEN_URL.into(),
            discovery: DISCOVERY_URL.into(),
            jwks: JWKS_URL.into(),
            resource: RESOURCE.into(),
        }
    }
}

/// A handle on this machine's ChatGPT sign-ins. Cheap to clone; all state is on
/// disk, shared with other hrdr processes.
#[derive(Debug, Clone)]
pub struct ChatGptSignIn {
    endpoints: Endpoints,
    /// The credential file, `chatgpt-auth.json` beside `auth.json`.
    credentials: PathBuf,
    /// The host id, in the data directory so that copying the credentials to
    /// another machine does not carry it along.
    host_id: PathBuf,
    callback_timeout: Duration,
    lock_timeout: Duration,
    early_refresh_timeout: Duration,
    early_refresh_retry_delay: Duration,
    revoke_timeout: Duration,
}

impl ChatGptSignIn {
    /// The handle on the user's own files.
    ///
    /// # Errors
    ///
    /// When there is no config or data directory to use.
    pub fn from_user_dirs() -> Result<Self> {
        let config = crate::config_dir().ok_or_else(|| anyhow!("no config directory"))?;
        let data = hjkl_xdg::data_dir("hrdr").map_err(|_| anyhow!("no data directory"))?;
        Ok(Self::at(&config, &data))
    }

    /// The handle on the files under a config and a data directory.
    pub fn at(config: &Path, data: &Path) -> Self {
        Self {
            endpoints: Endpoints::default(),
            credentials: config.join("chatgpt-auth.json"),
            host_id: data.join("chatgpt-host.json"),
            callback_timeout: CALLBACK_TIMEOUT,
            lock_timeout: LOCK_TIMEOUT,
            early_refresh_timeout: EARLY_REFRESH_TIMEOUT,
            early_refresh_retry_delay: EARLY_REFRESH_RETRY_DELAY,
            revoke_timeout: REVOKE_TIMEOUT,
        }
    }

    /// Every saved account, signed in or not.
    ///
    /// # Errors
    ///
    /// When the credential file cannot be read or understood.
    pub fn accounts(&self) -> Result<Vec<AccountSummary>> {
        Ok(store::load(&self.credentials)?.summaries())
    }

    /// The account in use, if one is chosen.
    ///
    /// # Errors
    ///
    /// When the credential file cannot be read or understood.
    pub fn active_account(&self) -> Result<Option<AccountSummary>> {
        Ok(self.accounts()?.into_iter().find(|account| account.active))
    }

    /// The API the account's tokens are for: [`RESOURCE`], except in tests.
    pub(crate) fn api_base(&self) -> &str {
        &self.endpoints.resource
    }

    /// Point the API requests of a test at a server of its own. They carry the
    /// access token, so only a loopback address is taken.
    ///
    /// # Errors
    ///
    /// When `base` is not a URL whose host is a loopback IP address.
    #[doc(hidden)]
    pub fn set_api_base_for_test(&mut self, base: String) -> Result<()> {
        let url = reqwest::Url::parse(&base)?;
        let loopback = url.host_str().is_some_and(|host| {
            host.trim_start_matches('[')
                .trim_end_matches(']')
                .parse::<IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
        });
        if !loopback {
            return Err(anyhow!("a test API base must be a loopback address"));
        }
        self.endpoints.resource = base;
        Ok(())
    }

    /// Make the saved account `client_id` the active one.
    ///
    /// # Errors
    ///
    /// When there is no such account or the credential file cannot be changed.
    pub async fn set_active(&self, client_id: &str) -> Result<()> {
        let _lock = lock::acquire(&self.credentials, self.lock_timeout).await?;
        let mut file = store::load(&self.credentials)?;
        if !file.accounts.contains_key(client_id) {
            return Err(anyhow!("no saved ChatGPT account with that client id"));
        }
        file.active = Some(client_id.to_string());
        store::save(&self.credentials, &file)
    }
}
