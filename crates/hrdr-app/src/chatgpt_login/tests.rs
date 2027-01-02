use hrdr_agent::chatgpt_sign_in::AccountStatus;

use super::*;

fn account(plan_use: bool) -> AccountSummary {
    AccountSummary {
        client_id: "oaiapp_x".to_string(),
        sub: Some("subject".to_string()),
        email: None,
        status: AccountStatus::SignedIn { plan_use },
        active: true,
    }
}

fn openai() -> ResolvedProvider {
    let mut openai = hrdr_agent::builtin_provider("openai").expect("a built-in");
    // Whatever the machine running the test has set.
    openai.key_env = None;
    openai
}

#[test]
fn each_way_a_sign_in_ends_says_what_to_do_next() {
    for error in [
        SignInError::Denied,
        SignInError::TimedOut,
        SignInError::Failed(anyhow::anyhow!("the port is taken")),
    ] {
        let line = chatgpt_sign_in_failure(&error);
        assert!(line.contains("Continue with ChatGPT in /login"), "{line}");
    }
    let failed = chatgpt_sign_in_failure(&SignInError::Failed(anyhow::anyhow!("no route")));
    assert!(failed.contains("no route"), "{failed}");
}

#[test]
fn a_failed_or_unconfirmed_sign_out_is_shown() {
    let failed = chatgpt_sign_out_line("a@b", &Err("disk full".to_string()));
    assert!(failed.contains("Could not sign out") && failed.contains("disk full"));
    let unsure = chatgpt_sign_out_line("a@b", &Ok(SignOut::NotConfirmed("503".to_string())));
    assert!(unsure.contains("did not confirm it (503)"), "{unsure}");
}

#[test]
fn only_the_built_in_openai_is_told_about_the_chatgpt_sign_in() {
    let hint = missing_credential_hint("openai", &openai());
    assert!(hint.contains("needs an API key"), "{hint}");
    assert!(hint.contains("Continue with ChatGPT"), "{hint}");
    let claude = hrdr_agent::builtin_provider("claude").expect("a built-in");
    assert!(!missing_credential_hint("claude", &claude).contains("ChatGPT"));
    let mut shadow = openai();
    shadow.kind = ResolvedProviderKind::Custom;
    assert!(!missing_credential_hint("openai", &shadow).contains("ChatGPT"));
}

const MODELS: &str = r#"{"models":[{"slug":"gpt-5.5","visibility":"list"}]}"#;

/// A handle under `dir` with [`account`] signed in, granted `scope`, whose
/// model list is a local server answering `status`.
fn signed_in(dir: &Path, status: &'static str, scope: &str) -> ChatGptSignIn {
    let config = dir.join("config");
    std::fs::create_dir_all(&config).unwrap();
    let file = serde_json::json!({"version": 1, "active": "oaiapp_x", "accounts": {
        "oaiapp_x": {"sub": "subject", "email": null, "id_token": null, "tokens": {
            "access": "a", "refresh": null, "expires_at_ms": u64::MAX,
            "earliest_refresh_at_ms": null, "scopes": [scope]}},
    }});
    std::fs::write(config.join("chatgpt-auth.json"), file.to_string()).unwrap();
    let mut sign_in = ChatGptSignIn::at(&config, &dir.join("data"));
    sign_in
        .set_api_base_for_test(hrdr_test_support::json_server(status, MODELS))
        .unwrap();
    sign_in
}

const PLAN_SCOPE: &str = "chatgpt.tokens.use.direct";

#[test]
fn signing_in_never_removes_the_saved_openai_key() {
    hrdr_test_support::with_test_env(|dir| {
        let sign_in = signed_in(dir.path(), "200 OK", PLAN_SCOPE);
        hrdr_agent::save_auth_token("openai", "sk-saved", false).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let adopt = |account, openai: &ResolvedProvider| {
            runtime
                .block_on(adopt_chatgpt_account(&sign_in, account, openai, None))
                .plan
        };
        assert_eq!(adopt(account(false), &openai()), ChatGptPlan::UseOff);
        // A key hrdr cannot remove comes first, plan use on or off.
        let mut inline = openai();
        inline.api_key = Some("sk-inline".to_string());
        for plan_use in [false, true] {
            assert!(
                matches!(
                    adopt(account(plan_use), &inline),
                    ChatGptPlan::Shadowed { .. }
                ),
                "{plan_use}"
            );
        }
        assert_eq!(
            adopt(account(true), &openai()),
            ChatGptPlan::SavedKey { current: None }
        );
        assert_eq!(
            hrdr_agent::auth_token("openai").as_deref(),
            Some("sk-saved")
        );
    });
}

#[test]
fn the_saved_key_goes_only_once_the_plan_is_shown_to_work() {
    hrdr_test_support::with_test_env(|dir| {
        hrdr_agent::save_auth_token("openai", "sk-saved", false).unwrap();
        hrdr_agent::save_auth_token("claude", "sk-claude", false).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let take = |sign_in: &ChatGptSignIn, client_id: &str, busy: bool| {
            runtime.block_on(use_chatgpt_plan_over_saved_key(
                sign_in,
                client_id,
                &openai(),
                None,
                move || busy,
                false,
            ))
        };
        let good = signed_in(&dir.path().join("good"), "200 OK", PLAN_SCOPE);
        let off = signed_in(&dir.path().join("off"), "200 OK", "email");
        // Answers once, so that a list is cached, then goes down.
        let mut down = signed_in(&dir.path().join("down"), "200 OK", PLAN_SCOPE);
        runtime
            .block_on(down.verified_plan_model("oaiapp_x", None))
            .unwrap();
        down.set_api_base_for_test(hrdr_test_support::json_server(
            "500 Internal Server Error",
            MODELS,
        ))
        .unwrap();
        let none = ChatGptSignIn::at(&dir.path().join("none"), &dir.path().join("none"));
        for (why, refused) in [
            ("no account", take(&none, "oaiapp_x", false)),
            ("another account", take(&good, "oaiapp_other", false)),
            ("plan use off", take(&off, "oaiapp_x", false)),
            ("no answer from OpenAI", take(&down, "oaiapp_x", false)),
            ("an agent running", take(&good, "oaiapp_x", true)),
        ] {
            let said = refused.expect_err(why);
            assert!(said.contains("Kept the saved OpenAI API key"), "{said}");
            assert_eq!(
                hrdr_agent::auth_token("openai").as_deref(),
                Some("sk-saved"),
                "{why}"
            );
        }

        let taken = take(&good, "oaiapp_x", false).unwrap();
        assert_eq!(
            taken.plan,
            ChatGptPlan::Ready {
                model: Ok("gpt-5.5".to_string()),
                removed_api_key: Some(Secret::from("sk-saved".to_string())),
            }
        );
        assert_eq!(hrdr_agent::auth_token("openai"), None);
        assert_eq!(
            hrdr_agent::auth_token("claude").as_deref(),
            Some("sk-claude")
        );
    });
}

/// `busy` is asked after OpenAI answered, so it stands for what happens while
/// that request is out.
#[test]
fn a_change_during_the_request_keeps_the_saved_key() {
    hrdr_test_support::with_test_env(|dir| {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let sign_in = signed_in(dir.path(), "200 OK", PLAN_SCOPE);
        let take = |meanwhile: &(dyn Fn() + Send + Sync)| {
            runtime.block_on(use_chatgpt_plan_over_saved_key(
                &sign_in,
                "oaiapp_x",
                &openai(),
                None,
                move || {
                    meanwhile();
                    false
                },
                false,
            ))
        };

        // None when the user chose, and then there is one.
        let said = take(&|| {
            hrdr_agent::save_auth_token("openai", "sk-late", false).unwrap();
        })
        .expect_err("a key appeared");
        assert!(said.contains("another key"), "{said}");
        assert_eq!(hrdr_agent::auth_token("openai").as_deref(), Some("sk-late"));

        let said = take(&|| {
            hrdr_agent::save_auth_token("openai", "sk-newer", false).unwrap();
        })
        .expect_err("another key was saved");
        assert!(said.contains("another key"), "{said}");
        assert_eq!(
            hrdr_agent::auth_token("openai").as_deref(),
            Some("sk-newer")
        );

        let file = dir.path().join("config").join("chatgpt-auth.json");
        let said = take(&|| {
            let text = std::fs::read_to_string(&file).unwrap();
            std::fs::write(&file, text.replace(PLAN_SCOPE, "email")).unwrap();
        })
        .expect_err("plan use went off");
        assert!(said.contains("no longer the active one"), "{said}");
        assert_eq!(
            hrdr_agent::auth_token("openai").as_deref(),
            Some("sk-newer")
        );
    });
}

#[test]
fn startup_says_nothing_about_credentials_where_a_key_is_held() {
    for state in [ProviderAuthState::Missing, ProviderAuthState::PlanUseOff] {
        assert_eq!(
            startup_credential_hint("openai", &openai(), state, true),
            None
        );
    }
    let off = startup_credential_hint("openai", &openai(), ProviderAuthState::PlanUseOff, false);
    assert_eq!(off.as_deref(), Some(CHATGPT_PLAN_OFF_HINT));
}

#[test]
fn a_launch_key_that_would_take_over_is_named() {
    let said = chatgpt_next_launch_warning(true).expect("a warning");
    assert!(said.contains("$HRDR_API_KEY"), "{said}");
    assert_eq!(chatgpt_next_launch_warning(false), None);
}

#[test]
fn a_registration_that_never_signed_in_is_not_listed() {
    let dir = tempfile::tempdir().unwrap();
    let file = serde_json::json!({"version": 1, "accounts": {
        "abandoned": {"sub": null, "email": null, "id_token": null, "tokens": null},
        "signed-out": {"sub": "s", "email": null, "id_token": null, "tokens": null},
    }});
    std::fs::write(dir.path().join("chatgpt-auth.json"), file.to_string()).unwrap();
    let sign_in = ChatGptSignIn::at(dir.path(), dir.path());
    let listed: Vec<String> = chatgpt_accounts(&sign_in)
        .unwrap()
        .into_iter()
        .map(|account| account.client_id)
        .collect();
    assert_eq!(listed, ["signed-out"]);
}
