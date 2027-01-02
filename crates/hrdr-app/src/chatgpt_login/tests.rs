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

/// Nothing here reaches the network: the credential file holds no account, so
/// there is no token to ask for a model list with.
#[test]
fn only_the_explicit_action_removes_the_saved_openai_key() {
    hrdr_test_support::with_test_env(|dir| {
        let sign_in = ChatGptSignIn::at(&dir.path().join("config"), &dir.path().join("data"));
        hrdr_agent::save_auth_token("openai", "sk-saved", false).unwrap();
        hrdr_agent::save_auth_token("claude", "sk-claude", false).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let adopt = |account, openai: &ResolvedProvider| {
            runtime
                .block_on(adopt_chatgpt_account(&sign_in, account, openai, None))
                .plan
        };

        // Signing in keeps the key, whatever the plan permission says.
        assert_eq!(adopt(account(false), &openai()), ChatGptPlan::UseOff);
        let mut inline = openai();
        inline.api_key = Some("sk-inline".to_string());
        assert!(matches!(
            adopt(account(true), &inline),
            ChatGptPlan::Shadowed { .. }
        ));
        assert_eq!(
            adopt(account(true), &openai()),
            ChatGptPlan::SavedKey { current: None }
        );
        assert_eq!(
            hrdr_agent::auth_token("openai").as_deref(),
            Some("sk-saved")
        );

        let taken = runtime
            .block_on(use_chatgpt_plan_over_saved_key(
                &sign_in,
                account(true),
                &openai(),
                None,
                false,
            ))
            .unwrap();
        assert!(
            matches!(
                taken.plan,
                ChatGptPlan::Ready {
                    removed_api_key: true,
                    ..
                }
            ),
            "{:?}",
            taken.plan
        );
        assert_eq!(hrdr_agent::auth_token("openai"), None);
        assert_eq!(
            hrdr_agent::auth_token("claude").as_deref(),
            Some("sk-claude")
        );
    });
}
