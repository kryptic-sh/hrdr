//! The model to use on the account just signed in or switched to.

use std::path::Path;

use super::models::{
    cache_path,
    catalog,
    chatgpt_plan_default_model,
};
use crate::chatgpt_sign_in::ChatGptSignIn;

impl ChatGptSignIn {
    /// The active account's model to use, from its list fetched anew: `current`
    /// when the account lists it, else the plan's default model.
    ///
    /// # Errors
    ///
    /// Why there is no list to choose from.
    pub async fn plan_model_for(&self, current: Option<&str>) -> Result<String, String> {
        model_for(self, cache_path().as_deref(), current).await
    }
}

pub(super) async fn model_for(
    sign_in: &ChatGptSignIn,
    cache: Option<&Path>,
    current: Option<&str>,
) -> Result<String, String> {
    let result = catalog(sign_in, cache, true).await;
    let listed: Vec<String> = result.models.iter().map(|m| m.slug.clone()).collect();
    if let Some(current) = current
        && listed.iter().any(|slug| slug == current)
    {
        return Ok(current.to_string());
    }
    chatgpt_plan_default_model(&listed)
        .map(str::to_string)
        .ok_or_else(|| {
            result
                .warning
                .unwrap_or_else(|| "the ChatGPT model list is empty".to_string())
        })
}
