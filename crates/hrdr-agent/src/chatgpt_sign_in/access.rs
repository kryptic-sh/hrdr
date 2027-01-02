//! A usable access token, refreshed when due, one refresh at a time.

use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::{
    LazyLock,
    Mutex,
    MutexGuard,
    PoisonError,
};
use std::time::Duration;

use anyhow::anyhow;

use super::secret::Secret;
use super::store::{
    self,
    Account,
    CredentialFile,
    Tokens,
};
use super::{
    ChatGptSignIn,
    RESOURCE,
    http,
    lock,
};

/// A token is refreshed this long before it expires.
const REFRESH_MARGIN: Duration = Duration::from_secs(5 * 60);
/// Token endpoint codes after which the refresh token is no good.
const UNUSABLE_REFRESH_CODES: &[&str] = &[
    "invalid_grant",
    "invalid_refresh_token",
    "token_expired",
    "refresh_token_expired",
    "refresh_token_invalidated",
    "refresh_token_reused",
];

/// A token to send, and whose it is.
#[derive(Debug, Clone)]
pub struct Access {
    pub token: Secret,
    pub client_id: String,
    pub sub: String,
    /// False when the user declined the ChatGPT plan permission.
    pub plan_use: bool,
}

/// Why there is no token.
#[derive(Debug)]
pub enum AccessError {
    /// No tokens, or OpenAI no longer takes them. The client id is kept: sign
    /// in with [`SignInTarget::Saved`](super::SignInTarget::Saved).
    SignInAgain,
    /// A rotated refresh token could not be written. This process still holds
    /// it and writes it on the next call; if the process ends first, the
    /// account has to sign in again.
    NotSaved(anyhow::Error),
    /// Anything else. The credentials are kept; try again later.
    Failed(anyhow::Error),
}

impl fmt::Display for AccessError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SignInAgain => f.write_str("sign in with ChatGPT again"),
            Self::NotSaved(e) => write!(
                f,
                "the new ChatGPT refresh token could NOT be saved; fix this before closing hrdr, \
                 or you will have to sign in again: {e:#}"
            ),
            Self::Failed(e) => write!(f, "{e:#}"),
        }
    }
}

impl std::error::Error for AccessError {}

impl From<anyhow::Error> for AccessError {
    fn from(e: anyhow::Error) -> Self {
        Self::Failed(e)
    }
}

/// Rotated tokens whose save failed, with the refresh token they replaced.
struct Unsaved {
    used: Secret,
    tokens: Tokens,
}

type UnsavedKey = (PathBuf, String);

static UNSAVED: LazyLock<Mutex<HashMap<UnsavedKey, Unsaved>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn unsaved() -> MutexGuard<'static, HashMap<UnsavedKey, Unsaved>> {
    UNSAVED.lock().unwrap_or_else(PoisonError::into_inner)
}

impl ChatGptSignIn {
    /// A usable access token for the account, refreshed if it is due.
    ///
    /// Dropping the future does not stop a refresh already under way, so its
    /// rotated token is still saved.
    ///
    /// # Errors
    ///
    /// See [`AccessError`].
    pub async fn access_token(&self, client_id: &str) -> Result<Access, AccessError> {
        let file = store::load(&self.credentials)?;
        let pending = unsaved().contains_key(&self.unsaved_key(client_id));
        if !pending
            && let Some(account) = file.accounts.get(client_id)
            && let Some(tokens) = &account.tokens
            && !due(tokens)
        {
            return access(client_id, account, tokens);
        }
        self.refresh_apart(client_id, None).await
    }

    /// Call when `refused` got a `401`: refresh once, or just return the stored
    /// token if it is already a different one. A second `401` on the result
    /// means the account has to sign in again.
    ///
    /// # Errors
    ///
    /// See [`AccessError`].
    pub async fn refresh_refused(
        &self,
        client_id: &str,
        refused: &Secret,
    ) -> Result<Access, AccessError> {
        self.refresh_apart(client_id, Some(refused.clone())).await
    }

    /// Run the refresh as its own task, which a cancelled caller cannot stop
    /// between spending a refresh token and saving its replacement.
    async fn refresh_apart(
        &self,
        client_id: &str,
        refused: Option<Secret>,
    ) -> Result<Access, AccessError> {
        let sign_in = self.clone();
        let client_id = client_id.to_string();
        tokio::spawn(async move { sign_in.refresh_locked(&client_id, refused).await })
            .await
            .map_err(|_| anyhow!("the token refresh stopped unexpectedly"))?
    }

    fn unsaved_key(&self, client_id: &str) -> UnsavedKey {
        (self.credentials.clone(), client_id.to_string())
    }

    /// Reload under the lock, so a token another process has just saved is
    /// used and its spent refresh token is not.
    async fn refresh_locked(
        &self,
        client_id: &str,
        refused: Option<Secret>,
    ) -> Result<Access, AccessError> {
        let _lock = lock::acquire(&self.credentials, self.lock_timeout).await?;
        let mut file = store::load(&self.credentials)?;
        self.save_held_tokens(&mut file, client_id)?;
        let account = file
            .accounts
            .get(client_id)
            .cloned()
            .ok_or(AccessError::SignInAgain)?;
        let tokens = account.tokens.clone().ok_or(AccessError::SignInAgain)?;
        let forced = refused.is_some_and(|refused| refused == tokens.access);
        let now = crate::unix_millis();
        let usable = !forced && now < tokens.expires_at_ms;
        let too_early = tokens.earliest_refresh_at_ms.is_some_and(|at| now < at);
        if !forced && (!due(&tokens) || (usable && too_early)) {
            return access(client_id, &account, &tokens);
        }
        let Some(refresh) = tokens.refresh.clone() else {
            return if usable {
                access(client_id, &account, &tokens)
            } else {
                Err(AccessError::SignInAgain)
            };
        };

        let grant = http::token_grant(
            &self.endpoints.token,
            &[
                ("grant_type", "refresh_token"),
                ("client_id", client_id),
                ("refresh_token", refresh.expose()),
                ("resource", RESOURCE),
            ],
        )
        .await;
        match grant {
            Ok(response) => {
                let fresh = response.into_tokens(Some(&tokens));
                set_tokens(&mut file, client_id, Some(fresh.clone()));
                if let Err(e) = store::save(&self.credentials, &file) {
                    unsaved().insert(
                        self.unsaved_key(client_id),
                        Unsaved {
                            used: refresh,
                            tokens: fresh,
                        },
                    );
                    tracing::error!("could not save a rotated ChatGPT refresh token: {e:#}");
                    return Err(AccessError::NotSaved(e));
                }
                access(client_id, &account, &fresh)
            }
            Err(e)
                if e.code()
                    .is_some_and(|c| UNUSABLE_REFRESH_CODES.contains(&c)) =>
            {
                set_tokens(&mut file, client_id, None);
                store::save(&self.credentials, &file)?;
                Err(AccessError::SignInAgain)
            }
            // The stored token still works for a while.
            Err(_) if usable => access(client_id, &account, &tokens),
            Err(e) => Err(AccessError::Failed(e.into())),
        }
    }

    /// Write tokens a failed save left in memory, unless the file has moved on.
    pub(super) fn save_held_tokens(
        &self,
        file: &mut CredentialFile,
        client_id: &str,
    ) -> Result<(), AccessError> {
        let key = self.unsaved_key(client_id);
        let Some(held) = unsaved().remove(&key) else {
            return Ok(());
        };
        let stored = file
            .accounts
            .get(client_id)
            .and_then(|account| account.tokens.as_ref())
            .and_then(|tokens| tokens.refresh.as_ref());
        if stored != Some(&held.used) {
            return Ok(());
        }
        set_tokens(file, client_id, Some(held.tokens.clone()));
        if let Err(e) = store::save(&self.credentials, file) {
            unsaved().insert(key, held);
            return Err(AccessError::NotSaved(e));
        }
        Ok(())
    }
}

fn due(tokens: &Tokens) -> bool {
    let margin_ms = REFRESH_MARGIN.as_millis() as u64;
    crate::unix_millis().saturating_add(margin_ms) >= tokens.expires_at_ms
}

fn set_tokens(file: &mut CredentialFile, client_id: &str, tokens: Option<Tokens>) {
    if let Some(account) = file.accounts.get_mut(client_id) {
        account.tokens = tokens;
    }
}

fn access(client_id: &str, account: &Account, tokens: &Tokens) -> Result<Access, AccessError> {
    Ok(Access {
        token: tokens.access.clone(),
        client_id: client_id.to_string(),
        sub: account.sub.clone().ok_or(AccessError::SignInAgain)?,
        plan_use: tokens.plan_use(),
    })
}
