//! "Continue with ChatGPT": the words and the steps of signing in to a ChatGPT
//! plan, and of moving a session onto or off it.

use std::path::Path;

use hrdr_agent::chatgpt_sign_in::{
    AccountSummary,
    ChatGptSignIn,
    Secret,
    SignInError,
    SignInTarget,
    SignOut,
};
use hrdr_agent::{
    ConfigValue,
    ModelRef,
    ProviderName,
    ResolvedProvider,
    ResolvedProviderKind,
};

use crate::commands::{
    CommandHost,
    LineKind,
    apply_choice,
    open_system_handler,
};

/// OpenAI's label for the button that starts the sign-in.
pub const CHATGPT_SIGN_IN_LABEL: &str = "Continue with ChatGPT";
/// Shown near the composer while requests use the plan.
pub const CHATGPT_PLAN_IN_USE: &str = "Using ChatGPT plan";
/// Shown there instead when the plan permission was declined.
pub const CHATGPT_PLAN_USE_OFF: &str = "ChatGPT plan use is off";
/// The title of the one-time welcome notice.
pub const CHATGPT_NOTICE_TITLE: &str = "You're using your ChatGPT plan";
/// Its text, above the "Manage usage" link.
pub const CHATGPT_NOTICE_BODY: &str = "Eligible AI requests in hrdr use your ChatGPT plan. \
                                       You can manage usage in ChatGPT settings.";
/// The action that takes up the plan where a saved key comes first.
pub const CHATGPT_USE_PLAN_ACTION: &str = "Use ChatGPT plan (removes the saved OpenAI API key)";
/// The action beside it, which changes nothing.
pub const CHATGPT_KEEP_KEY_ACTION: &str = "Keep using the API key";
/// What a cancelled sign-in says.
pub const CHATGPT_SIGN_IN_CANCELLED: &str = "ChatGPT sign-in cancelled; nothing changed. Choose \
                                             Continue with ChatGPT in /login when you are ready.";

/// Which account a browser sign-in is for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatGptTarget {
    /// A first sign-in, or another account.
    New,
    /// A saved account, by its client id.
    Saved(String),
    /// A saved account, asking for the plan permission it declined.
    EnablePlan(String),
}

impl ChatGptTarget {
    fn as_sign_in(&self) -> SignInTarget<'_> {
        match self {
            Self::New => SignInTarget::New,
            Self::Saved(id) => SignInTarget::Saved(id),
            Self::EnablePlan(id) => SignInTarget::EnablePlan(id),
        }
    }
}

/// An account now active, and what that means for the session.
#[derive(Debug)]
pub struct ChatGptAccount {
    pub account: AccountSummary,
    pub plan: ChatGptPlan,
}

/// Whether requests will use the account's plan.
#[derive(Debug, PartialEq, Eq)]
pub enum ChatGptPlan {
    /// The plan permission was declined.
    UseOff,
    /// A key hrdr cannot remove comes before the plan.
    Shadowed { source: String },
    /// The key `/login` saved comes before the plan, and stays until the user
    /// says otherwise ([`use_chatgpt_plan_over_saved_key`]).
    SavedKey {
        /// The model to keep if the plan lists it.
        current: Option<String>,
    },
    Ready {
        /// The model to use, or why there is no list to choose one from.
        model: Result<String, String>,
        /// The saved `openai` key was removed to get here.
        removed_api_key: bool,
    },
}

/// Sign in through the browser. `browser` is called for each page the sign-in
/// needs, with the URL to open, which is secret, and the one to show. The
/// account then needs [`adopt_chatgpt_account`].
///
/// # Errors
///
/// A message that ends with the next step.
pub async fn chatgpt_sign_in(
    sign_in: ChatGptSignIn,
    target: ChatGptTarget,
    browser: impl FnMut(&Secret, &str) + Send,
) -> Result<AccountSummary, String> {
    sign_in
        .sign_in_in_browser(target.as_sign_in(), browser)
        .await
        .map_err(|e| chatgpt_sign_in_failure(&e))
}

/// Make a saved, signed-in account the active one, keeping `current` when the
/// account lists it.
///
/// # Errors
///
/// A message that ends with the next step.
pub async fn chatgpt_switch_account(
    sign_in: ChatGptSignIn,
    client_id: String,
    openai: ResolvedProvider,
    current: Option<String>,
) -> Result<ChatGptAccount, String> {
    let failed = |e: anyhow::Error| {
        format!("Could not switch ChatGPT accounts: {e:#}. Try again from /login.")
    };
    sign_in.set_active(&client_id).await.map_err(failed)?;
    let account = sign_in
        .active_account()
        .map_err(failed)?
        .ok_or_else(|| failed(anyhow::anyhow!("the account is gone")))?;
    Ok(adopt_chatgpt_account(&sign_in, account, &openai, current).await)
}

/// What the now active `account` means for requests, and the model to use
/// (`current` when the account lists it) if they will be on its plan. Nothing
/// is removed.
pub async fn adopt_chatgpt_account(
    sign_in: &ChatGptSignIn,
    account: AccountSummary,
    openai: &ResolvedProvider,
    current: Option<String>,
) -> ChatGptAccount {
    // One that hrdr cannot take away.
    let stays = if openai.api_key.is_some() {
        Some("the `api_key` in your config or $HRDR_API_KEY".to_string())
    } else {
        hrdr_agent::api_key_env_source(openai).map(|var| format!("${var}"))
    };
    let plan = if account.status.plan_use() != Some(true) {
        ChatGptPlan::UseOff
    } else if let Some(source) = stays {
        ChatGptPlan::Shadowed { source }
    } else if hrdr_agent::auth_token("openai").is_some() {
        ChatGptPlan::SavedKey { current }
    } else {
        ChatGptPlan::Ready {
            model: sign_in.plan_model_for(current.as_deref()).await,
            removed_api_key: false,
        }
    };
    ChatGptAccount { account, plan }
}

/// Remove the saved `openai` API key, and nothing else, then take `account` up.
/// Only for the user's explicit choice of [`CHATGPT_USE_PLAN_ACTION`].
///
/// # Errors
///
/// When the key cannot be removed, which then still comes first.
pub async fn use_chatgpt_plan_over_saved_key(
    sign_in: &ChatGptSignIn,
    account: AccountSummary,
    openai: &ResolvedProvider,
    current: Option<String>,
    unix_style_paths: bool,
) -> Result<ChatGptAccount, String> {
    let removed = hrdr_agent::remove_auth_token("openai", unix_style_paths).map_err(|e| {
        format!("Could not remove the saved OpenAI API key, so requests still use it: {e:#}")
    })?;
    let mut taken = adopt_chatgpt_account(sign_in, account, openai, current).await;
    if let ChatGptPlan::Ready {
        removed_api_key, ..
    } = &mut taken.plan
    {
        *removed_api_key = removed;
    }
    Ok(taken)
}

/// Why a sign-in attempt ended, and what to do next.
pub fn chatgpt_sign_in_failure(error: &SignInError) -> String {
    match error {
        SignInError::Denied => "ChatGPT sign-in was declined in the browser, so nothing changed. \
                                Choose Continue with ChatGPT in /login to try again, or use an \
                                OpenAI API key."
            .to_string(),
        SignInError::TimedOut => "ChatGPT sign-in timed out waiting for the browser. Choose \
                                  Continue with ChatGPT in /login to try again."
            .to_string(),
        SignInError::Failed(e) => format!(
            "ChatGPT sign-in failed: {e:#}. Choose Continue with ChatGPT in /login to try again."
        ),
    }
}

/// How a sign-out of `label` ended.
pub fn chatgpt_sign_out_line(label: &str, outcome: &Result<SignOut, String>) -> String {
    match outcome {
        Ok(SignOut::Revoked | SignOut::NothingToRevoke) => {
            format!("Signed out of the ChatGPT account {label}.")
        }
        Ok(SignOut::NotConfirmed(why)) => format!(
            "Signed out of the ChatGPT account {label} on this machine, but OpenAI did not \
             confirm it ({why}). You can disconnect hrdr in ChatGPT's settings."
        ),
        Err(e) => format!("Could not sign out of the ChatGPT account {label}: {e}. Try again."),
    }
}

/// How an account is named to its owner.
pub fn chatgpt_account_label(account: &AccountSummary) -> String {
    account
        .email
        .clone()
        .unwrap_or_else(|| account.client_id.clone())
}

/// An account's state, and what choosing it does.
pub fn chatgpt_account_detail(account: &AccountSummary) -> String {
    let state = match account.status.plan_use() {
        None => "signed out · Enter signs in",
        Some(false) => "plan use off · Enter enables it",
        Some(true) => "signed in",
    };
    if account.active {
        format!("active · {state}")
    } else {
        state.to_string()
    }
}

/// What startup says, on any frontend, when `provider` has no credential.
pub fn missing_credential_hint(name: &str, provider: &ResolvedProvider) -> String {
    let env = provider.key_env.as_deref().unwrap_or("HRDR_API_KEY");
    let mut hint = format!("provider '{name}' needs an API key — set ${env}, or run /login");
    if name == "openai" && provider.kind == ResolvedProviderKind::BuiltIn {
        hint.push_str(
            ". To use a ChatGPT plan, start `hrdr` and choose /login → Continue with ChatGPT",
        );
    }
    hint
}

/// What startup says when the plan permission was declined.
pub const CHATGPT_PLAN_OFF_HINT: &str = "ChatGPT plan use is off for your sign-in — start `hrdr` \
                                         and choose /login → Continue with ChatGPT to enable it, \
                                         or set $OPENAI_API_KEY";

/// Hand a sign-in page to the system's browser.
///
/// # Errors
///
/// When no program to open it can be started.
pub fn open_chatgpt_page(url: &str) -> std::io::Result<()> {
    open_system_handler(Path::new(url))
}

/// Derive the login of the `openai` model on screen again, after a sign-in or a
/// sign-out changed what it should be. Queued behind a running turn.
pub fn rederive_login(host: &mut dyn CommandHost) {
    if host.model_ref().provider().as_str() != "openai" {
        return;
    }
    let Some(agent) = host.agent() else {
        return;
    };
    let show = host.identity_poster(host.agent_pane());
    let post = host.line_poster();
    agent.mutate_process(move |a| {
        let reference = a.model_ref().clone();
        if let Err(e) = a.set_model_ref(reference.clone()) {
            post(LineKind::System, format!("{e:#}"));
            return;
        }
        let window = a.resolved().context_window();
        a.set_context_window(window);
        let endpoint = Some(a.client().base_url().to_string());
        show(reference, endpoint, window, None);
    });
}

/// Move the session to `openai://<slug>` and make it the default.
///
/// # Errors
///
/// When the conversation on screen could not be switched now.
pub fn use_chatgpt_model(host: &mut dyn CommandHost, slug: &str) -> Result<ModelRef, String> {
    let reference =
        ModelRef::new(ProviderName::new("openai"), slug).map_err(|e| format!("{slug}: {e}"))?;
    host.persist_setting("model", ConfigValue::Str(&reference.to_string()));
    if let Err(why) = apply_choice(host, "openai", slug.to_string(), None) {
        hrdr_agent::record_last_model(&reference);
        return Err(format!(
            "{reference} is your default from now, but this conversation was not switched: {why}"
        ));
    }
    Ok(reference)
}

#[cfg(test)]
mod tests;
