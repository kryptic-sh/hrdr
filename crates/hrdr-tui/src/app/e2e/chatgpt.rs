//! "Continue with ChatGPT": its pages and the plan indicator. None of these
//! open a browser or reach OpenAI.

use super::harness::Harness;
use super::*;
use crate::app::{
    BrowserPage,
    ChatGptEvent,
    ChatGptPage,
    NoticePopup,
};
use hrdr_agent::chatgpt_sign_in::{
    AccountStatus,
    AccountSummary,
    ChatGptSignIn,
    RESOURCE,
    SignOut,
    SignedIn,
};
use hrdr_app::{
    ChatGptAccount,
    ChatGptPlan,
};

const MODELS: &str = r#"{"models":[{"slug":"gpt-5.5","visibility":"list"}]}"#;

/// A plan account as the user's own sign-in, so that real agents run on the
/// plan; its model list is a local server. Needs [`isolated_data_home`].
pub(super) fn user_plan_account() -> ChatGptSignIn {
    let config = hrdr_agent::config_file_path().expect("a config path");
    let dir = config.parent().expect("a config directory");
    std::fs::create_dir_all(dir).unwrap();
    let mut sign_in = two_accounts(dir);
    sign_in
        .set_api_base_for_test(hrdr_test_support::json_server("200 OK", MODELS))
        .unwrap();
    sign_in
}

/// A session on `openai`, holding `api_key` as the launch hands it on.
async fn openai_harness(api_key: Option<&'static str>) -> Harness {
    Harness::build_with(vec![], 50, hrdr_tools::SandboxMode::None, false, move |c| {
        c.model = "openai://gpt-5.5".parse().unwrap();
        c.base_url = RESOURCE.to_string();
        c.api_key = api_key.map(str::to_string);
    })
    .await
}

/// A finished sub-agent on `openai` with a real agent holding `api_key`.
fn openai_subagent(h: &mut Harness, key: u64, api_key: &str) {
    let mut agent = hrdr_agent::Agent::new(AgentConfig {
        model: "openai://gpt-5.5".parse().unwrap(),
        base_url: RESOURCE.to_string(),
        api_key: Some(api_key.to_string()),
        ..Default::default()
    })
    .unwrap();
    let mut entry = subagent_entry(key, "parent-call".to_string(), false);
    entry.agent = None;
    entry.provider = Some("openai".to_string());
    h.app.registry.register(entry);
    agent.attach_live(h.app.registry.clone(), key);
    h.app
        .registry
        .update(key, |e| e.agent = Some(hrdr_agent::AgentHandle::new(agent)));
}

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
async fn the_composer_says_when_the_agent_sends_on_the_plan() {
    // `$OPENAI_API_KEY` would keep every agent off the plan.
    if std::env::var_os("OPENAI_API_KEY").is_some() {
        return;
    }
    let _data_home = isolated_data_home();
    let sign_in = user_plan_account();

    let mut h = openai_harness(None).await;
    h.app.chatgpt = Some(sign_in.clone());
    let screen = h.render();
    assert!(screen.contains("Using ChatGPT plan"), "{screen}");
    assert!(
        screen.contains("Manage usage: https://chatgpt.com/settings/usage"),
        "{screen}"
    );
    h.app.chatgpt_plan_use = Some(false);
    let screen = h.render();
    assert!(screen.contains("ChatGPT plan use is off"), "{screen}");
    drop(h);

    // A launch key is sent instead of the plan, until a switch drops it.
    let mut h = openai_harness(Some("sk-config")).await;
    h.app.chatgpt = Some(sign_in);
    h.app.refresh_chatgpt_plan();
    let screen = h.render();
    assert!(!screen.contains("Using ChatGPT plan"), "{screen}");
    h.app.agent.mutate_process(|a| {
        let reference = a.model_ref().clone();
        a.set_model_ref(reference).expect("resolves");
    });
    let screen = h.render();
    assert!(screen.contains("Using ChatGPT plan"), "{screen}");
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
async fn an_old_login_that_could_not_be_removed_is_said() {
    let _data_home = isolated_data_home();
    let sign_in = user_plan_account();
    let mut h = openai_harness(None).await;
    h.app.chatgpt = Some(sign_in);

    h.app.on_turn_msg(TurnMsg::ChatGpt(ChatGptEvent::SignedIn {
        login_id: 1,
        outcome: Ok(SignedIn {
            account: AccountSummary {
                client_id: "client-a".to_string(),
                sub: Some("a".to_string()),
                email: Some("a@example.com".to_string()),
                status: AccountStatus::SignedIn { plan_use: false },
                active: true,
            },
            old_login_error: Some("WHY".to_string()),
        }),
    }));
    let screen = h.render();
    assert!(screen.contains("WHY"), "{screen}");
}

#[tokio::test]
async fn the_welcome_is_recorded_only_once_on_screen() {
    let dir = tempfile::tempdir().unwrap();
    let mut h = Harness::new(vec![]).await;
    let sign_in = ChatGptSignIn::at(dir.path(), dir.path());
    h.app.chatgpt = Some(sign_in.clone());

    // Neither a refused switch nor one behind another page spends it.
    let reference: hrdr_agent::ModelRef = "openai://gpt-5.5".parse().unwrap();
    h.app
        .on_chatgpt_switched(false, "a@example.com", &reference);
    h.app.login_modal = Some(LoginModal::ChatGpt(ChatGptPage::Working {
        login_id: 9,
        what: "busy".to_string(),
    }));
    h.app.offer_chatgpt_welcome();
    assert!(sign_in.plan_notice_due().unwrap());

    h.app.login_modal = None;
    h.app.offer_chatgpt_welcome();
    let screen = h.render();
    assert!(
        screen.contains("You're using your ChatGPT plan"),
        "{screen}"
    );
    assert!(screen.contains("Got it"), "{screen}");
    h.press(KeyCode::Enter);
    assert!(h.app.login_modal.is_none());

    for _ in 0..500 {
        if !sign_in.plan_notice_due().unwrap() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    h.app.offer_chatgpt_welcome();
    assert!(h.app.login_modal.is_none(), "no second welcome");
}

/// Keeping the key, the default, changes nothing; the other row removes it, and
/// every `openai` agent lets go of it.
#[tokio::test]
async fn a_saved_key_goes_only_by_the_explicit_action() {
    // `$OPENAI_API_KEY` on this machine would still come first afterwards.
    if std::env::var_os("OPENAI_API_KEY").is_some() {
        return;
    }
    let _data_home = isolated_data_home();
    let sign_in = user_plan_account();
    hrdr_agent::save_auth_token("openai", "sk-saved", false).unwrap();
    let mut h = openai_harness(Some("sk-saved")).await;
    h.app.chatgpt = Some(sign_in);
    openai_subagent(&mut h, 7, "sk-saved");
    let saved_key = || ChatGptPlan::SavedKey { current: None };
    let adopted_event =
        |msg: &TurnMsg| matches!(msg, TurnMsg::ChatGpt(ChatGptEvent::Adopted { .. }));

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

    // Refused while any `openai` agent runs.
    h.app.registry.update(7, |e| e.running = true);
    h.app.on_turn_msg(adopted(2, saved_key()));
    h.press(KeyCode::Down);
    h.press(KeyCode::Enter);
    h.wait_for("the refusal", adopted_event).await;
    let said = &h.app.popup.as_ref().expect("the outcome").text;
    assert!(said.contains("agent is running"), "{said}");
    assert_eq!(
        hrdr_agent::auth_token("openai").as_deref(),
        Some("sk-saved")
    );
    h.app.popup = None;
    h.app.registry.update(7, |e| e.running = false);

    h.app.on_turn_msg(adopted(3, saved_key()));
    h.press(KeyCode::Down);
    h.press(KeyCode::Enter);
    h.wait_for("the removal", adopted_event).await;
    let said = &h.app.popup.as_ref().expect("the outcome").text;
    assert!(said.contains("API key was removed"), "{said}");
    assert!(said.contains("Switching to openai://gpt-5.5"), "{said}");
    h.wait_for("the switch", |msg| {
        matches!(msg, TurnMsg::SwitchComplete(..))
    })
    .await;

    assert_eq!(hrdr_agent::auth_token("openai"), None);
    for key in [hrdr_agent::MAIN_KEY, 7] {
        let (agent, _) = h.app.registry.handle(key).expect("a live agent");
        let agent = agent.try_lock().expect("idle");
        assert!(agent.resolved().is_chatgpt_plan(), "{key}");
        assert_eq!(agent.resolved().api_key(), None, "{key}");
    }
    let screen = h.render();
    assert!(
        screen.contains("You're using your ChatGPT plan"),
        "{screen}"
    );
    h.press(KeyCode::Enter);
    let screen = h.render();
    assert!(screen.contains("Using ChatGPT plan"), "{screen}");
}

#[tokio::test]
async fn only_signing_out_the_active_account_moves_agents() {
    // `$OPENAI_API_KEY` would keep every agent off the plan.
    if std::env::var_os("OPENAI_API_KEY").is_some() {
        return;
    }
    let _data_home = isolated_data_home();
    let sign_in = user_plan_account();
    let mut h = openai_harness(None).await;
    h.app.chatgpt = Some(sign_in);
    hrdr_agent::save_auth_token("openai", "sk-since", false).unwrap();
    h.app.registry.update(hrdr_agent::MAIN_KEY, |e| {
        e.usage.rate_limits = Some(hrdr_agent::RateLimits::default());
    });
    let signed_out = |was_active, outcome| {
        TurnMsg::ChatGpt(ChatGptEvent::SignedOut {
            login_id: 1,
            was_active,
            label: "a@example.com".to_string(),
            outcome,
        })
    };
    let on_plan = |h: &Harness| {
        let agent = h.app.agent.try_lock().expect("idle");
        agent.resolved().is_chatgpt_plan()
    };
    let limits = |h: &Harness| {
        h.app.registry.with(|entries| {
            entries
                .iter()
                .find(|e| e.key == hrdr_agent::MAIN_KEY)
                .and_then(|e| e.usage.rate_limits)
        })
    };

    // Another account, or a sign-out that failed.
    h.app.on_turn_msg(signed_out(false, Ok(SignOut::Revoked)));
    h.app
        .on_turn_msg(signed_out(true, Err("disk full".to_string())));
    assert!(on_plan(&h));
    assert!(limits(&h).is_some());

    h.app.on_turn_msg(signed_out(true, Ok(SignOut::Revoked)));
    assert!(!on_plan(&h));
    assert_eq!(limits(&h), None);
    let said = &h.app.popup.as_ref().expect("the outcome").text;
    assert!(said.contains("now use an API key"), "{said}");
}

/// The agents resolve `openai` anew without the launch config's key.
#[tokio::test]
async fn a_launch_key_is_not_said_to_be_in_use_after_a_sign_out() {
    // `$OPENAI_API_KEY` would keep every agent off the plan.
    if std::env::var_os("OPENAI_API_KEY").is_some() {
        return;
    }
    let _data_home = isolated_data_home();
    let sign_in = user_plan_account();
    let mut h = openai_harness(None).await;
    h.app.chatgpt = Some(sign_in);
    h.app.cfg.api_key = Some("sk-launch".to_string());
    h.app.openai_config_key = true;
    // Only a session that was on the plan is told where it went.
    assert!(
        h.app
            .registry
            .with(|entries| entries.iter().any(|entry| entry.chatgpt_plan))
    );

    h.app.on_turn_msg(TurnMsg::ChatGpt(ChatGptEvent::SignedOut {
        login_id: 1,
        was_active: true,
        label: "a@example.com".to_string(),
        outcome: Ok(SignOut::Revoked),
    }));
    let said = &h.app.popup.as_ref().expect("the outcome").text;
    assert!(!said.contains("API key"), "{said}");
}

#[tokio::test]
async fn a_refused_switch_is_not_left_reading_as_under_way() {
    let mut h = Harness::new(vec![]).await;
    let reference: hrdr_agent::ModelRef = "openai://gpt-5.5".parse().unwrap();
    let under_way = hrdr_app::chatgpt_switching_line("a@example.com", &reference);
    h.app.popup = Some(NoticePopup::new(under_way));
    h.app
        .on_chatgpt_switched(false, "a@example.com", &reference);
    let said = &h.app.popup.as_ref().expect("still open").text;
    assert!(!said.contains("Switching to"), "{said}");
    assert!(said.contains("did not switch"), "{said}");
}

#[tokio::test]
async fn a_session_reset_abandons_a_browser_sign_in() {
    let mut h = Harness::new(vec![]).await;
    let task = tokio::spawn(std::future::pending::<()>());
    let abort = task.abort_handle();
    h.app.browser_login_task = Some(task);
    h.app.clear_all();
    assert!(h.app.browser_login_task.is_none());
    for _ in 0..500 {
        if abort.is_finished() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(abort.is_finished(), "the listener's task was not aborted");
}

#[tokio::test]
async fn a_long_accounts_page_scrolls_to_the_selected_row() {
    let mut h = Harness::new(vec![]).await;
    let accounts = (0..60)
        .map(|n| AccountSummary {
            client_id: format!("client-{n}"),
            sub: None,
            email: Some(format!("user{n}@example.com")),
            status: AccountStatus::SignedOut,
            active: false,
        })
        .collect();
    h.app.login_modal = Some(LoginModal::ChatGpt(ChatGptPage::Accounts {
        accounts,
        selected: 60,
        api_key_in_use: false,
    }));
    let screen = h.render();
    assert!(screen.contains("Add another account"), "{screen}");
    assert!(screen.contains("user59@example.com"), "{screen}");
}

#[tokio::test]
async fn a_declined_plan_permission_is_said_with_the_way_to_enable_it() {
    let mut h = Harness::new(vec![]).await;
    h.app.on_turn_msg(adopted(1, ChatGptPlan::UseOff));
    let said = &h.app.popup.as_ref().expect("the outcome").text;
    assert!(said.contains("plan use is off"), "{said}");
    assert!(said.contains("Continue with ChatGPT in /login"), "{said}");
}
