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
    SignedIn,
};
use hrdr_agent::{
    ConfigValue,
    ModelRef,
    ProviderAuthState,
    ProviderName,
    ResolvedProvider,
    ResolvedProviderKind,
};

use crate::commands::{
    CommandHost,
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
        /// The saved `openai` key that was removed to get here, which agents
        /// may still hold.
        removed_api_key: Option<Secret>,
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
) -> Result<SignedIn, String> {
    sign_in
        .sign_in_in_browser(target.as_sign_in(), browser)
        .await
        .map_err(|e| chatgpt_sign_in_failure(&e))
}

/// What to say when a sign-in could not remove the retired Codex login.
pub fn chatgpt_old_login_line(why: &str) -> String {
    format!(
        "Signed in. The old Codex login may still be in auth.json: {why}. hrdr does not use it, \
         and the next ChatGPT sign-in tries to remove it again."
    )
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
    // A key comes first whatever the plan permission says.
    let plan = if let Some(source) = unremovable_key_source(openai) {
        ChatGptPlan::Shadowed { source }
    } else if account.status.plan_use() != Some(true) {
        ChatGptPlan::UseOff
    } else if hrdr_agent::auth_token("openai").is_some() {
        ChatGptPlan::SavedKey { current }
    } else {
        ChatGptPlan::Ready {
            model: sign_in.plan_model_for(current.as_deref()).await,
            removed_api_key: None,
        }
    };
    ChatGptAccount { account, plan }
}

/// Where a key for `openai` comes from that hrdr cannot take away.
fn unremovable_key_source(openai: &ResolvedProvider) -> Option<String> {
    if openai.api_key.is_some() {
        Some("the `api_key` in your config or $HRDR_API_KEY".to_string())
    } else {
        hrdr_agent::api_key_env_source(openai).map(|var| format!("${var}"))
    }
}

/// Remove the saved `openai` API key, and nothing else, to use the plan of the
/// account `client_id`. Only for the user's explicit choice of
/// [`CHATGPT_USE_PLAN_ACTION`]. The key stays unless OpenAI answers for that
/// account, and then `busy` is false, the account is still the active one with
/// plan use on, and the saved key is still the one there was.
///
/// # Errors
///
/// Why the key was kept.
pub async fn use_chatgpt_plan_over_saved_key(
    sign_in: &ChatGptSignIn,
    client_id: &str,
    openai: &ResolvedProvider,
    current: Option<String>,
    busy: impl Fn() -> bool + Send,
    unix_style_paths: bool,
) -> Result<ChatGptAccount, String> {
    let kept =
        |why: String| format!("Kept the saved OpenAI API key, so requests still use it: {why}");
    let usable = || {
        sign_in
            .active_account()
            .map_err(|e| kept(format!("{e:#}")))?
            .filter(|a| a.client_id == client_id && a.status.plan_use() == Some(true))
            .ok_or_else(|| {
                kept(
                    "that account is no longer the active one with plan use on. Choose \
                     Continue with ChatGPT in /login again."
                        .to_string(),
                )
            })
    };
    usable()?;
    if let Some(source) = unremovable_key_source(openai) {
        return Err(kept(format!("{source} comes before your plan.")));
    }
    // The key the user chose to give up, before anything can replace it.
    let saved = hrdr_agent::auth_token("openai");
    let model = sign_in
        .verified_plan_model(client_id, current.as_deref())
        .await
        .map_err(kept)?;
    if busy() {
        return Err(kept(
            "an openai agent is running. Choose again when it ends.".to_string(),
        ));
    }
    // The request can take long enough for either to have changed.
    let account = usable()?;
    if let Some(saved) = &saved {
        hrdr_agent::remove_auth_token("openai", saved, unix_style_paths)
            .map_err(|e| kept(format!("{e:#}")))?;
    }
    // One saved since, which the removal left or which was not there to remove.
    if hrdr_agent::auth_token("openai").is_some() {
        return Err(kept(
            "another key has been saved since you chose.".to_string(),
        ));
    }
    Ok(ChatGptAccount {
        account,
        plan: ChatGptPlan::Ready {
            model: Ok(model),
            removed_api_key: saved.map(Secret::from),
        },
    })
}

/// What to say when a sign-out moved a session that ran on the plan: `openai`
/// is the provider as it resolves now.
pub fn chatgpt_left_plan_line(openai: &ResolvedProvider) -> Option<&'static str> {
    hrdr_agent::resolve_api_key("openai", openai, None, None)
        .map(|_| "openai requests in this session now use an API key, not your ChatGPT plan.")
}

/// The accounts to list: a registration that never signed in is left out.
///
/// # Errors
///
/// When the credential file cannot be read.
pub fn chatgpt_accounts(sign_in: &ChatGptSignIn) -> Result<Vec<AccountSummary>, String> {
    let mut accounts = sign_in.accounts().map_err(|e| format!("{e:#}"))?;
    accounts.retain(|a| a.sub.is_some() || a.email.is_some() || a.status.plan_use().is_some());
    Ok(accounts)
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

/// Said where a key hrdr cannot remove comes before the plan.
pub fn chatgpt_shadowed_line(label: &str, source: &str) -> String {
    format!(
        "Signed in to ChatGPT as {label}. {source} comes before your plan for openai; remove it \
         to use the plan."
    )
}

/// Said where the plan permission was declined.
pub fn chatgpt_use_off_line(label: &str) -> String {
    format!(
        "Signed in to ChatGPT as {label}, but ChatGPT plan use is off, so nothing will be sent \
         on your plan. To enable it, choose Continue with ChatGPT in /login and that account, or \
         use an OpenAI API key."
    )
}

/// Said where the saved key still comes first and its page cannot be shown.
pub fn chatgpt_saved_key_line(label: &str) -> String {
    format!(
        "Signed in to ChatGPT as {label}, but requests still use the saved OpenAI API key. To \
         use your plan, choose Continue with ChatGPT in /login and that account."
    )
}

/// The user chose to keep the saved key.
pub const CHATGPT_KEY_KEPT: &str =
    "Keeping the saved OpenAI API key: requests use it. You stay signed in to ChatGPT.";
/// Said after the saved key was removed.
pub const CHATGPT_KEY_REMOVED: &str = "The saved OpenAI API key was removed.";

/// Said while the conversation is being moved to `reference`.
pub fn chatgpt_switching_line(label: &str, reference: &ModelRef) -> String {
    format!("Signed in to ChatGPT as {label}. Switching to {reference}…")
}

/// Said once the conversation runs on the plan.
pub fn chatgpt_switched_line(reference: &ModelRef) -> String {
    format!(
        "{CHATGPT_PLAN_IN_USE} with {reference} — /model to switch. Manage usage: {}",
        hrdr_agent::CHATGPT_USAGE_URL
    )
}

/// Said when that move was refused.
pub fn chatgpt_switch_refused_line(label: &str, reference: &ModelRef) -> String {
    format!(
        "Signed in to ChatGPT as {label}, but this conversation did not switch to {reference}. \
         Pick a model with /model."
    )
}

/// Said when the conversation could not be switched now.
pub fn chatgpt_not_switched_line(label: &str, why: &str) -> String {
    format!("Signed in to ChatGPT as {label}. {why}")
}

/// Said when there is no model to move to.
pub fn chatgpt_signed_in_but_line(label: &str, why: &str) -> String {
    format!("Signed in to ChatGPT as {label}, but {why}. Pick a model with /model.")
}

/// What the saved-key page adds when `$HRDR_API_KEY` is set (`launch_key_set`):
/// with the saved key gone, it comes first at the next launch.
pub fn chatgpt_next_launch_warning(launch_key_set: bool) -> Option<&'static str> {
    launch_key_set.then_some(
        "$HRDR_API_KEY is set: at the next launch it comes before your plan. Unset it to stay \
         on the plan.",
    )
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

/// What startup says about `provider`'s credential in `state`, if anything.
/// Nothing when the launch already holds a key (`holds_key`).
pub fn startup_credential_hint(
    name: &str,
    provider: &ResolvedProvider,
    state: ProviderAuthState,
    holds_key: bool,
) -> Option<String> {
    if holds_key {
        return None;
    }
    match state {
        ProviderAuthState::Missing => Some(missing_credential_hint(name, provider)),
        ProviderAuthState::PlanUseOff => Some(CHATGPT_PLAN_OFF_HINT.to_string()),
        ProviderAuthState::Key
        | ProviderAuthState::OAuth
        | ProviderAuthState::Anonymous
        | ProviderAuthState::Keyless => None,
    }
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
            "{reference} is your default from now; this conversation was not switched: {why}"
        ));
    }
    Ok(reference)
}

#[cfg(test)]
mod tests;
