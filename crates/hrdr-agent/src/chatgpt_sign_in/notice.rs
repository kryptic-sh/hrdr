//! The welcome notice owed to the first sign-in with plan use.

use anyhow::Result;

use super::{
    ChatGptSignIn,
    lock,
    store,
};

impl ChatGptSignIn {
    /// Whether the notice has yet to be shown. Record it with
    /// [`Self::take_plan_notice`] once it is.
    ///
    /// # Errors
    ///
    /// When the credential file cannot be read.
    pub fn plan_notice_due(&self) -> Result<bool> {
        Ok(!store::load(&self.credentials)?.plan_notice_shown)
    }

    /// `true` once, for the caller that shows the notice; `false` ever after.
    ///
    /// # Errors
    ///
    /// When the credential file cannot be read or changed.
    pub async fn take_plan_notice(&self) -> Result<bool> {
        let _lock = lock::acquire(&self.credentials, self.lock_timeout).await?;
        let mut file = store::load(&self.credentials)?;
        if file.plan_notice_shown {
            return Ok(false);
        }
        file.plan_notice_shown = true;
        store::save(&self.credentials, &file)?;
        Ok(true)
    }
}
