//! A usable access token, refreshed when due, one refresh at a time.

use std::collections::HashMap;
use std::fmt;
use std::fs::File;
use std::path::{
    Path,
    PathBuf,
};
use std::sync::{
    LazyLock,
    Mutex,
    MutexGuard,
    PoisonError,
};
use std::time::{
    Duration,
    Instant,
};

use anyhow::anyhow;
use tokio::sync::watch;

use super::http::TokenError;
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

impl AccessError {
    /// Whether another try soon may succeed: the token endpoint did not answer
    /// or was busy, or another process held the lock. `Some` holds the
    /// endpoint's status, when it gave one.
    pub(crate) fn passing(&self) -> Option<Option<u16>> {
        let Self::Failed(e) = self else {
            return None;
        };
        if e.is::<lock::LockTimeout>() {
            return Some(None);
        }
        match e.downcast_ref::<TokenError>()? {
            TokenError::Failed(_) => Some(None),
            TokenError::Refused {
                status: status @ (408 | 429 | 500..=599),
                ..
            } => Some(Some(*status)),
            TokenError::Refused { .. } => None,
        }
    }
}

impl fmt::Display for AccessError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SignInAgain => f.write_str(
                "sign in with ChatGPT again (start hrdr, then /login → Continue with ChatGPT)",
            ),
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

/// One account of one credential file.
type AccountKey = (PathBuf, String);

static UNSAVED: LazyLock<Mutex<HashMap<AccountKey, Unsaved>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn unsaved() -> MutexGuard<'static, HashMap<AccountKey, Unsaved>> {
    UNSAVED.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Accounts not to refresh early until the given time: one such refresh is
/// under way, or did not succeed.
static HELD_OFF: LazyLock<Mutex<HashMap<AccountKey, Instant>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn held_off() -> MutexGuard<'static, HashMap<AccountKey, Instant>> {
    HELD_OFF.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Refresh and sign-out tasks under way, counted per credential file.
static IN_FLIGHT: LazyLock<Mutex<HashMap<PathBuf, watch::Sender<usize>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn in_flight(credentials: &Path) -> watch::Sender<usize> {
    IN_FLIGHT
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .entry(credentials.to_path_buf())
        .or_insert_with(|| watch::channel(0).0)
        .clone()
}

/// Counts one refresh or sign-out task until it ends or its runtime drops it.
pub(super) struct InFlight(watch::Sender<usize>);

impl InFlight {
    pub(super) fn new(credentials: &Path) -> Self {
        let count = in_flight(credentials);
        count.send_modify(|n| *n += 1);
        Self(count)
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.send_modify(|n| *n -= 1);
    }
}

impl ChatGptSignIn {
    /// A usable access token for the account, refreshed if it is due.
    ///
    /// A token due for refresh but not yet expired is returned as it is when
    /// the refresh is slow, fails or cannot get the lock.
    ///
    /// Dropping this future while it queues for the lock cancels the refresh.
    /// Once the lock is held, the refresh is a task of its own, so dropping the
    /// future does not stop it between spending a refresh token and saving the
    /// replacement. Ending the runtime does: see
    /// [`ChatGptSignIn::wait_for_refreshes`].
    ///
    /// # Errors
    ///
    /// See [`AccessError`].
    pub async fn access_token(&self, client_id: &str) -> Result<Access, AccessError> {
        let file = store::load(&self.credentials)?;
        let pending = unsaved().contains_key(&self.account_key(client_id));
        if !pending
            && let Some(account) = file.accounts.get(client_id)
            && let Some(tokens) = &account.tokens
        {
            if !due(tokens) {
                return access(client_id, account, tokens);
            }
            if !expired(tokens.expires_at_ms) {
                let stored = access(client_id, account, tokens)?;
                if too_early(tokens) {
                    return Ok(stored);
                }
                return self.refresh_early(stored, tokens.expires_at_ms).await;
            }
        }
        self.refresh_apart(client_id, None, self.lock_timeout).await
    }

    /// Refresh a token that still works, without making its caller pay for a
    /// refresh that cannot be had.
    async fn refresh_early(
        &self,
        stored: Access,
        expires_at_ms: u64,
    ) -> Result<Access, AccessError> {
        {
            let mut held = held_off();
            let key = self.account_key(&stored.client_id);
            let now = Instant::now();
            if held.get(&key).is_some_and(|until| now < *until) {
                return Ok(stored);
            }
            held.insert(key, now + self.early_refresh_retry_delay);
        }
        let client_id = stored.client_id.clone();
        // The full lock timeout: a caller whose token expires while it queues
        // goes on waiting. One whose token still works leaves below.
        let refresh = self.refresh_apart(&client_id, None, self.lock_timeout);
        tokio::pin!(refresh);
        let outcome = match tokio::time::timeout(self.early_refresh_timeout, &mut refresh).await {
            // Giving up here leaves the queue for the lock, or lets a request
            // already sent finish.
            Err(_) if !expired(expires_at_ms) => return Ok(stored),
            Err(_) => refresh.await,
            Ok(outcome) => outcome,
        };
        match outcome {
            Err(AccessError::Failed(_)) if !expired(expires_at_ms) => Ok(stored),
            outcome => outcome,
        }
    }

    /// Wait until no refresh or sign-out of these credentials is under way in
    /// this process. Await it before quitting: a refresh cut off by the runtime
    /// shutting down can lose the rotated token, and the account must then sign
    /// in again; a sign-out cut off can leave the session unrevoked.
    ///
    /// Once the callers of [`Self::access_token`] and
    /// [`Self::refresh_refused`] are gone, a refresh takes no longer than the
    /// one request already sent, which the HTTP timeout (30 s) cuts off. A
    /// sign-out may first queue for the lock, so a caller that must end bounds
    /// the wait.
    pub async fn wait_for_refreshes(&self) {
        let mut count = in_flight(&self.credentials).subscribe();
        // The sender lives in the static, so the wait cannot fail.
        let _ = count.wait_for(|n| *n == 0).await;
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
        self.refresh_apart(client_id, Some(refused.clone()), self.lock_timeout)
            .await
    }

    /// Take the lock, then run the refresh as its own task, which a cancelled
    /// caller cannot stop. A caller dropped while queueing leaves nothing
    /// behind.
    async fn refresh_apart(
        &self,
        client_id: &str,
        refused: Option<Secret>,
        lock_timeout: Duration,
    ) -> Result<Access, AccessError> {
        let lock = lock::acquire(&self.credentials, lock_timeout).await?;
        // Nothing is awaited from here to the spawn, which takes the lock: a
        // dropped caller either never had it or has already handed it over.
        let sign_in = self.clone();
        let client_id = client_id.to_string();
        // Counted before the task first runs.
        let counted = InFlight::new(&self.credentials);
        tokio::spawn(async move {
            let _counted = counted;
            sign_in.refresh_locked(lock, &client_id, refused).await
        })
        .await
        .map_err(|_| anyhow!("the token refresh stopped unexpectedly"))?
    }

    fn account_key(&self, client_id: &str) -> AccountKey {
        (self.credentials.clone(), client_id.to_string())
    }

    /// Reload under the lock, so a token another process has just saved is
    /// used and its spent refresh token is not.
    async fn refresh_locked(
        &self,
        _lock: File,
        client_id: &str,
        refused: Option<Secret>,
    ) -> Result<Access, AccessError> {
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
        if !forced && (!due(&tokens) || (usable && too_early(&tokens))) {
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
                        self.account_key(client_id),
                        Unsaved {
                            used: refresh,
                            tokens: fresh,
                        },
                    );
                    tracing::error!("could not save a rotated ChatGPT refresh token: {e:#}");
                    return Err(AccessError::NotSaved(e));
                }
                held_off().remove(&self.account_key(client_id));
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
            // The stored token still works for a while; asked again, since
            // the request took time.
            Err(_) if !forced && !expired(tokens.expires_at_ms) => {
                held_off().insert(
                    self.account_key(client_id),
                    Instant::now() + self.early_refresh_retry_delay,
                );
                access(client_id, &account, &tokens)
            }
            Err(e) => Err(AccessError::Failed(e.into())),
        }
    }

    /// Write tokens a failed save left in memory, unless the file has moved on.
    pub(super) fn save_held_tokens(
        &self,
        file: &mut CredentialFile,
        client_id: &str,
    ) -> Result<(), AccessError> {
        let key = self.account_key(client_id);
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

fn expired(expires_at_ms: u64) -> bool {
    crate::unix_millis() >= expires_at_ms
}

fn due(tokens: &Tokens) -> bool {
    let margin_ms = REFRESH_MARGIN.as_millis() as u64;
    crate::unix_millis().saturating_add(margin_ms) >= tokens.expires_at_ms
}

fn too_early(tokens: &Tokens) -> bool {
    tokens
        .earliest_refresh_at_ms
        .is_some_and(|at| crate::unix_millis() < at)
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
