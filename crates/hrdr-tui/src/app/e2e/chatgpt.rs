//! "Continue with ChatGPT": its pages and the plan indicator. None of these
//! open a browser or reach OpenAI.

use super::harness::Harness;
use super::*;
use crate::app::{
    BrowserPage,
    ChatGptEvent,
    ChatGptPage,
};
use hrdr_agent::chatgpt_sign_in::{
    AccountStatus,
    AccountSummary,
    ChatGptSignIn,
    RESOURCE,
};
use hrdr_app::{
    ChatGptAccount,
    ChatGptPlan,
};

/// Two saved accounts in `dir`: one signed in, with nothing to revoke, and one
/// signed out.
fn two_accounts(dir: &std::path::Path) -> ChatGptSignIn {
    let file = serde_json::json!({"version": 1, "active": "client-a", "accounts": {
        "client-a": {"sub": "a", "email": "a@example.com", "id_token": null, "tokens": {
            "access": "t", "refresh": null, "expires_at_ms": u64::MAX,
            "earliest_refresh_at_ms": null,
            "scopes": ["chatgpt.tokens.use.direct"]}},
        "client-b": {"sub": null, "email": "b@example.com", "id_token": null,
            "tokens": null},
    }});
    std::fs::write(dir.join("chatgpt-auth.json"), file.to_string()).unwrap();
    ChatGptSignIn::at(dir, dir)
}

fn adopted(login_id: u64, plan: ChatGptPlan) -> TurnMsg {
    let account = AccountSummary {
        client_id: "client-a".to_string(),
        sub: Some("a".to_string()),
        email: Some("a@example.com".to_string()),
        status: AccountStatus::SignedIn { plan_use: true },
        active: true,
    };
    TurnMsg::ChatGpt(ChatGptEvent::Adopted {
        login_id,
        outcome: Ok(Box::new(ChatGptAccount { account, plan })),
    })
}

#[tokio::test]
async fn the_composer_says_when_the_plan_is_in_use() {
    let mut h = Harness::new(vec![]).await;
    h.app.state_mut().model = "openai://gpt-x".parse().unwrap();
    h.app.state_mut().base_url = RESOURCE.to_string();
    h.app.chatgpt_plan_use = Some(true);
    let screen = h.render();
    assert!(screen.contains("Using ChatGPT plan"), "{screen}");
    assert!(
        screen.contains("Manage usage: https://chatgpt.com/settings/usage"),
        "{screen}"
    );

    h.app.chatgpt_plan_use = Some(false);
    let screen = h.render();
    assert!(screen.contains("ChatGPT plan use is off"), "{screen}");

    // The same sign-in, but this pane is on another endpoint.
    h.app.chatgpt_plan_use = Some(true);
    h.app.state_mut().base_url = "https://elsewhere.example/v1".to_string();
    let screen = h.render();
    assert!(!screen.contains("Using ChatGPT plan"), "{screen}");
}

#[tokio::test]
async fn the_accounts_page_lists_them_and_signs_one_out() {
    let dir = tempfile::tempdir().unwrap();
    let mut h = Harness::new(vec![]).await;
    h.app.chatgpt = Some(two_accounts(dir.path()));
    h.app.begin_chatgpt();
    let screen = h.render();
    for shown in [
        "a@example.com",
        "active · signed in",
        "b@example.com",
        "signed out",
        "Add another account",
        "Manage usage",
    ] {
        assert!(screen.contains(shown), "{shown}:\n{screen}");
    }

    h.press(KeyCode::Char('o'));
    h.wait_for("the sign-out", |msg| matches!(msg, TurnMsg::ChatGpt(_)))
        .await;
    assert!(h.app.login_modal.is_none());
    let said = &h.app.popup.as_ref().expect("the outcome").text;
    assert!(
        said.contains("Signed out of the ChatGPT account a@example.com"),
        "{said}"
    );
    let accounts = h.app.chatgpt.as_ref().unwrap().accounts().unwrap();
    assert_eq!(accounts[0].status, AccountStatus::SignedOut);
}

#[tokio::test]
async fn cancelling_the_browser_wait_ends_the_task_and_a_late_failure_is_dropped() {
    let mut h = Harness::new(vec![]).await;
    h.app.login_modal = Some(LoginModal::ChatGpt(ChatGptPage::Browser {
        login_id: 1,
        page: Some(BrowserPage {
            url: "https://auth.example/authorize".to_string(),
            error: Some("no browser here".to_string()),
        }),
    }));
    h.app.browser_login_task = Some(tokio::spawn(std::future::pending()));
    let screen = h.render();
    assert!(screen.contains("no browser here"), "{screen}");
    assert!(
        screen.contains("https://auth.example/authorize"),
        "{screen}"
    );

    h.press(KeyCode::Esc);
    assert!(h.app.login_modal.is_none());
    assert!(h.app.browser_login_task.is_none());
    h.app.on_turn_msg(TurnMsg::ChatGpt(ChatGptEvent::SignedIn {
        login_id: 1,
        outcome: Err("LATE".to_string()),
    }));
    assert!(h.app.popup.is_none());
}

#[tokio::test]
async fn the_welcome_is_shown_the_first_time_only() {
    let dir = tempfile::tempdir().unwrap();
    let mut h = Harness::new(vec![]).await;
    h.app.chatgpt = Some(ChatGptSignIn::at(dir.path(), dir.path()));
    let welcome = |msg: &TurnMsg| matches!(msg, TurnMsg::ChatGpt(ChatGptEvent::Welcome { .. }));

    h.app.offer_chatgpt_welcome();
    h.wait_for("the welcome", welcome).await;
    let screen = h.render();
    assert!(
        screen.contains("You're using your ChatGPT plan"),
        "{screen}"
    );
    assert!(screen.contains("Got it"), "{screen}");
    h.press(KeyCode::Enter);
    assert!(h.app.login_modal.is_none());

    h.app.offer_chatgpt_welcome();
    h.wait_for("the answer", welcome).await;
    assert!(h.app.login_modal.is_none(), "no second welcome");
}

/// Keeping the key, the default, changes nothing; only the other row removes it.
#[tokio::test]
async fn a_saved_key_goes_only_by_the_explicit_action() {
    // `$OPENAI_API_KEY` on this machine would still come first afterwards.
    if std::env::var_os("OPENAI_API_KEY").is_some() {
        return;
    }
    let _data_home = isolated_data_home();
    let dir = tempfile::tempdir().unwrap();
    let mut h = Harness::new(vec![]).await;
    // No account in it, so nothing asks OpenAI for a model list.
    h.app.chatgpt = Some(ChatGptSignIn::at(dir.path(), dir.path()));
    hrdr_agent::save_auth_token("openai", "sk-saved", false).unwrap();
    let saved_key = || ChatGptPlan::SavedKey { current: None };

    h.app.on_turn_msg(adopted(1, saved_key()));
    let screen = h.render();
    assert!(screen.contains("Keep using the API key"), "{screen}");
    assert!(
        screen.contains("Use ChatGPT plan (removes the saved OpenAI API key)"),
        "{screen}"
    );
    assert!(!screen.contains("Using ChatGPT plan"), "{screen}");
    h.press(KeyCode::Enter);
    assert!(h.app.login_modal.is_none());
    assert_eq!(
        hrdr_agent::auth_token("openai").as_deref(),
        Some("sk-saved")
    );

    h.app.on_turn_msg(adopted(2, saved_key()));
    h.press(KeyCode::Down);
    h.press(KeyCode::Enter);
    h.wait_for("the removal", |msg| matches!(msg, TurnMsg::ChatGpt(_)))
        .await;
    assert_eq!(hrdr_agent::auth_token("openai"), None);
    let said = &h.app.popup.as_ref().expect("the outcome").text;
    assert!(said.contains("API key was removed"), "{said}");
}

#[tokio::test]
async fn a_saved_key_takes_the_plan_indicator_away() {
    // `$OPENAI_API_KEY` on this machine would answer for both.
    if std::env::var_os("OPENAI_API_KEY").is_some() {
        return;
    }
    let _data_home = isolated_data_home();
    let dir = tempfile::tempdir().unwrap();
    let mut h = Harness::new(vec![]).await;
    h.app.chatgpt = Some(two_accounts(dir.path()));
    h.app.refresh_chatgpt_plan();
    assert_eq!(h.app.chatgpt_plan_use, Some(true));

    // A key the launch config alone holds comes first too.
    h.app.cfg.model = "openai://gpt-x".parse().unwrap();
    h.app.cfg.api_key = Some("sk-config".to_string());
    h.app.note_openai_config_key();
    h.app.refresh_chatgpt_plan();
    assert_eq!(h.app.chatgpt_plan_use, None);
    h.app.cfg.api_key = None;
    h.app.note_openai_config_key();
    h.app.refresh_chatgpt_plan();
    assert_eq!(h.app.chatgpt_plan_use, Some(true));

    hrdr_agent::save_auth_token("openai", "sk-saved", false).unwrap();
    h.app.refresh_chatgpt_plan();
    assert_eq!(h.app.chatgpt_plan_use, None);
}

#[tokio::test]
async fn a_declined_plan_permission_is_said_with_the_way_to_enable_it() {
    let mut h = Harness::new(vec![]).await;
    h.app.on_turn_msg(adopted(1, ChatGptPlan::UseOff));
    let said = &h.app.popup.as_ref().expect("the outcome").text;
    assert!(said.contains("plan use is off"), "{said}");
    assert!(said.contains("Continue with ChatGPT in /login"), "{said}");
}
