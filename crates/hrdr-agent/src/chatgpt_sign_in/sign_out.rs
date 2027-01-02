//! Sign-out: forget the tokens, then revoke the renewable session.

use std::time::Duration;

use anyhow::{
    Result,
    anyhow,
    ensure,
};
use serde::Deserialize;

use super::access::InFlight;
use super::secret::Secret;
use super::{
    ChatGptSignIn,
    http,
    lock,
    store,
};

const REVOKE_ATTEMPTS: u32 = 3;
const REVOKE_RETRY_DELAY: Duration = Duration::from_millis(500);

/// How a sign-out ended. The local tokens are cleared in every case.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignOut {
    /// OpenAI confirmed the session is over.
    Revoked,
    /// There was no refresh token to revoke.
    NothingToRevoke,
    /// OpenAI did not confirm: tell the user they can disconnect hrdr in
    /// ChatGPT's settings.
    NotConfirmed(String),
}

#[derive(Deserialize)]
struct Discovery {
    issuer: String,
    revocation_endpoint: String,
}

impl ChatGptSignIn {
    /// Sign the account out, keeping its client id and this machine's host id.
    ///
    /// The tokens are cleared before the revocation is sent, which is done
    /// without the lock: nothing else waits on it. The work is a task of its
    /// own, which dropping the future does not stop.
    ///
    /// Wait for it to return before offering sign-in again, and for
    /// [`ChatGptSignIn::wait_for_refreshes`] before quitting.
    ///
    /// # Errors
    ///
    /// When there is no such account or the credential file cannot be changed.
    pub async fn sign_out(&self, client_id: &str) -> Result<SignOut> {
        // Counted before the task first runs.
        let counted = InFlight::new(&self.credentials);
        let sign_in = self.clone();
        let client_id = client_id.to_string();
        tokio::spawn(async move {
            let _counted = counted;
            let refresh = sign_in.forget_tokens(&client_id).await?;
            anyhow::Ok(match refresh {
                Some(refresh) => sign_in.revoke(&client_id, &refresh).await,
                None => SignOut::NothingToRevoke,
            })
        })
        .await
        .map_err(|_| anyhow!("the sign-out stopped unexpectedly"))?
    }

    /// Clear the account's tokens, giving the refresh token to revoke.
    async fn forget_tokens(&self, client_id: &str) -> Result<Option<Secret>> {
        let _lock = lock::acquire(&self.credentials, self.lock_timeout).await?;
        let mut file = store::load(&self.credentials)?;
        // The token to revoke may be one a failed save left in memory.
        self.save_held_tokens(&mut file, client_id)?;
        let account = file
            .accounts
            .get_mut(client_id)
            .ok_or_else(|| anyhow!("no saved ChatGPT account with that client id"))?;
        let refresh = account.tokens.take().and_then(|tokens| tokens.refresh);
        account.id_token = None;
        store::save(&self.credentials, &file)?;
        Ok(refresh)
    }

    async fn revoke(&self, client_id: &str, refresh: &Secret) -> SignOut {
        let attempts = async {
            let mut attempt = 1;
            loop {
                let failure = match self.revocation_endpoint().await {
                    Ok(endpoint) => match http::revoke(endpoint, client_id, refresh).await {
                        Ok(()) => return SignOut::Revoked,
                        Err(failure) => failure,
                    },
                    Err(e) => http::RevokeError {
                        retryable: true,
                        reason: format!("{e:#}"),
                    },
                };
                if !failure.retryable || attempt == REVOKE_ATTEMPTS {
                    return SignOut::NotConfirmed(failure.reason);
                }
                tokio::time::sleep(REVOKE_RETRY_DELAY * attempt).await;
                attempt += 1;
            }
        };
        tokio::time::timeout(self.revoke_timeout, attempts)
            .await
            .unwrap_or_else(|_| SignOut::NotConfirmed("the revocation took too long".into()))
    }

    /// The discovered endpoint, which must be on the issuer's own origin: the
    /// refresh token goes there.
    async fn revocation_endpoint(&self) -> Result<reqwest::Url> {
        let discovery: Discovery =
            http::get_json(&self.endpoints.discovery, "the discovery document").await?;
        ensure!(
            discovery.issuer == self.endpoints.issuer,
            "the discovery document is for another issuer"
        );
        let parse = |url: &str| reqwest::Url::parse(url).map_err(|_| anyhow!("bad URL"));
        let endpoint = parse(&discovery.revocation_endpoint)?;
        // The issuer's scheme is https everywhere but in tests.
        ensure!(
            endpoint.origin() == parse(&self.endpoints.issuer)?.origin(),
            "the revocation endpoint is not on the issuer's https origin"
        );
        Ok(endpoint)
    }
}
