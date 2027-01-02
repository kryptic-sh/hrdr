//! The model to use on the account just signed in or switched to.

use std::path::Path;

use super::TurnAccount;
use super::models::{
    cache_path,
    catalog,
    catalog_as,
    chatgpt_plan_default_model,
};
use crate::chatgpt_models::{
    CatalogSource,
    ChatGptCatalogResult,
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

    /// [`Self::plan_model_for`] for the account `client_id`, whichever is
    /// active, failing unless OpenAI answered just now: proof that its sign-in
    /// works.
    ///
    /// # Errors
    ///
    /// Why the account could not be shown to work.
    pub async fn verified_plan_model(
        &self,
        client_id: &str,
        current: Option<&str>,
    ) -> Result<String, String> {
        verified_model_for(self, cache_path().as_deref(), client_id, current).await
    }
}

pub(super) async fn verified_model_for(
    sign_in: &ChatGptSignIn,
    cache: Option<&Path>,
    client_id: &str,
    current: Option<&str>,
) -> Result<String, String> {
    let turn = TurnAccount::default();
    let _pinned = turn.begin_turn();
    turn.pin(client_id.to_string());
    let result = catalog_as(sign_in, cache, true, &turn).await;
    if result.source != CatalogSource::Fresh {
        return Err(result
            .warning
            .unwrap_or_else(|| "the ChatGPT model list is unavailable".to_string()));
    }
    pick(result, current)
}

pub(super) async fn model_for(
    sign_in: &ChatGptSignIn,
    cache: Option<&Path>,
    current: Option<&str>,
) -> Result<String, String> {
    pick(catalog(sign_in, cache, true).await, current)
}

fn pick(result: ChatGptCatalogResult, current: Option<&str>) -> Result<String, String> {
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
