//! A whole sign-in through the browser: one attempt, and the one retry a fresh
//! registration may ask for.

use anyhow::anyhow;

use super::flow::{
    Finished,
    SignInError,
    SignInTarget,
};
use super::secret::Secret;
use super::store::AccountSummary;
use super::{
    ChatGptSignIn,
    host_id,
    id_token,
};

impl ChatGptSignIn {
    /// Sign `target` in, calling `open` for each browser page it needs: with the
    /// URL for the browser, which is secret, and the one safe to show.
    ///
    /// Dropping the future cancels the sign-in and closes its listener.
    ///
    /// # Errors
    ///
    /// As [`Self::begin`] and [`PendingSignIn::finish`](super::PendingSignIn::finish).
    pub async fn sign_in_in_browser(
        &self,
        target: SignInTarget<'_>,
        mut open: impl FnMut(&Secret, &str) + Send,
    ) -> Result<AccountSummary, SignInError> {
        id_token::check_cpu()?;
        // The one step that can block on another process.
        let path = self.host_id.clone();
        let host_id = tokio::task::spawn_blocking(move || host_id::load_or_mint(&path))
            .await
            .map_err(|_| anyhow!("reading the host id stopped unexpectedly"))??;
        let mut pending = self.begin_on(host_id, target)?;
        loop {
            open(pending.authorize_url(), pending.printable_url());
            match pending.finish().await? {
                Finished::SignedIn(account) => return Ok(account),
                Finished::Retry(next) => pending = *next,
            }
        }
    }
}
