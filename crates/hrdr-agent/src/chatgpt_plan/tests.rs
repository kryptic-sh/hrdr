use std::sync::Arc;

use serde_json::json;

use super::account::{
    model_for,
    verified_model_for,
};
use super::listing::{
    CatalogSource,
    ChatGptModel,
};
use super::models::{
    cache_for_test,
    catalog,
    chatgpt_plan_default_model,
};
use super::*;
use crate::chatgpt_sign_in::tests::{
    Mock,
    register,
};
use crate::{
    AgentConfig,
    ResolvedModel,
};

fn slugs(slugs: &[&str]) -> Vec<String> {
    slugs.iter().map(|s| s.to_string()).collect()
}

#[test]
fn the_default_model_falls_back_to_the_first_listed() {
    let listed = slugs(&["b-first", crate::CHATGPT_DEFAULT_MODEL]);
    assert_eq!(
        chatgpt_plan_default_model(&listed),
        Some(crate::CHATGPT_DEFAULT_MODEL)
    );
    let without = slugs(&["b-first", "a-second"]);
    assert_eq!(chatgpt_plan_default_model(&without), Some("b-first"));
    assert_eq!(chatgpt_plan_default_model(&[]), None);
}

/// `/v1/models` on a server of one request per connection: refused `401` the
/// first `refusals` times, the list after that.
async fn model_server(requests: Arc<std::sync::Mutex<Vec<String>>>, refusals: usize) -> String {
    let body = json!({"models": [
        {"slug": "z-first", "display_name": "First", "visibility": "list",
         "context_window": 123_000, "input_modalities": ["text"],
         "supported_reasoning_levels": [{"effort": "low"}, {"effort": "high"}]},
        {"slug": "hidden", "visibility": "hide"},
        {"slug": "unmarked"},
        {"slug": "a-second", "visibility": "list"},
    ]})
    .to_string();
    use tokio::io::{
        AsyncReadExt,
        AsyncWriteExt,
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut head = vec![0; 8192];
            let n = stream.read(&mut head).await.unwrap_or(0);
            let asked = {
                let mut requests = requests.lock().unwrap();
                requests.push(String::from_utf8_lossy(&head[..n]).to_ascii_lowercase());
                requests.len()
            };
            let status = if asked <= refusals {
                "401 Unauthorized"
            } else {
                "200 OK"
            };
            let reply = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(reply.as_bytes()).await;
            let _ = stream.shutdown().await;
        }
    });
    base
}

#[tokio::test]
async fn the_model_list_keeps_the_listed_rows_in_server_order_and_caches_them() {
    let dir = tempfile::tempdir().unwrap();
    let auth = Mock::start().await;
    let mut sign_in = auth.sign_in(dir.path());
    register(&auth, &sign_in).await;
    let requests = Arc::default();
    sign_in
        .set_api_base_for_test(model_server(Arc::clone(&requests), 0).await)
        .unwrap();
    let cache = dir.path().join("models.json");

    let first = catalog(&sign_in, Some(&cache), false).await;
    assert_eq!(first.source, CatalogSource::Fresh);
    let slugs: Vec<&str> = first.models.iter().map(|m| m.slug.as_str()).collect();
    assert_eq!(slugs, ["z-first", "a-second"]);
    assert_eq!(first.models[0].label, "First");
    assert_eq!(first.models[0].context_window, Some(123_000));
    assert_eq!(first.models[0].input_modalities, ["text"]);
    assert_eq!(first.models[0].supported_reasoning_efforts, ["low", "high"]);

    let second = catalog(&sign_in, Some(&cache), false).await;
    assert_eq!(second.models, first.models);
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 1, "the second came from the cache");
    assert!(
        requests[0].starts_with("get /v1/models "),
        "{}",
        requests[0]
    );
    assert!(requests[0].contains("authorization: bearer access-secret-1\r\n"));
}

/// A saved sign-in in the user's own (sandboxed) credential file.
fn save_user_sign_in() {
    let credentials = json!({"version": 1, "active": "client", "accounts": {"client": {
        "sub": "subject", "email": null, "id_token": null, "tokens": {
            "access": "a", "refresh": "r", "expires_at_ms": u64::MAX,
            "earliest_refresh_at_ms": null,
            "scopes": ["chatgpt.tokens.use.direct"]}}}});
    let dir = crate::config_dir().unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("chatgpt-auth.json"), credentials.to_string()).unwrap();
}

#[test]
fn a_sign_in_moves_only_the_keyless_built_in_openai_onto_the_plan() {
    hrdr_test_support::with_test_env(|_| {
        let config = |model: &str, api_key: Option<&str>| AgentConfig {
            model: model.parse().unwrap(),
            api_key: api_key.map(str::to_string),
            ..Default::default()
        };
        let derived =
            |config: &AgentConfig| crate::oauth_derived(ResolvedModel::from_config(config));
        let keyless = config("openai://m", None);
        assert!(!derived(&keyless).is_chatgpt_plan(), "not signed in");

        save_user_sign_in();
        assert!(chatgpt_plan_signed_in());
        let plan = derived(&keyless);
        assert!(plan.is_chatgpt_plan());
        assert_eq!(plan.base_url(), crate::chatgpt_sign_in::RESOURCE);
        assert_eq!(plan.api_key(), None, "the token is never part of it");
        assert_eq!(plan.context_window(), Some(272_000), "not models.dev's");

        let keyed = derived(&config("openai://m", Some("sk-test")));
        assert!(!keyed.is_chatgpt_plan(), "an API key comes first");
        assert!(!derived(&config("zen://m", None)).is_chatgpt_plan());

        let mut shadowed = keyless.clone();
        shadowed.providers.insert(
            "openai".to_string(),
            crate::ProviderConfig {
                base_url: crate::chatgpt_sign_in::RESOURCE.to_string(),
                ..Default::default()
            },
        );
        assert!(
            !derived(&shadowed).is_chatgpt_plan(),
            "a user's own entry gets no token"
        );
    });
}

/// The catalog of a fresh sign-in whose server refuses `refusals` requests.
async fn refused_catalog(refusals: usize) -> (crate::ChatGptCatalogResult, Vec<String>) {
    let dir = tempfile::tempdir().unwrap();
    let auth = Mock::start().await;
    let mut sign_in = auth.sign_in(dir.path());
    register(&auth, &sign_in).await;
    let requests = Arc::default();
    sign_in
        .set_api_base_for_test(model_server(Arc::clone(&requests), refusals).await)
        .unwrap();
    let result = catalog(&sign_in, None, true).await;
    let requests = requests.lock().unwrap().clone();
    (result, requests)
}

#[tokio::test]
async fn a_401_on_the_model_list_refreshes_once_and_asks_again() {
    let (result, requests) = refused_catalog(1).await;
    assert_eq!(result.source, CatalogSource::Fresh);
    assert_eq!(result.models.len(), 2);
    assert_eq!(requests.len(), 2);
    assert!(requests[1].contains("authorization: bearer access-secret-2\r\n"));
}

#[tokio::test]
async fn a_second_401_on_the_model_list_refuses_the_sign_in() {
    let (result, requests) = refused_catalog(2).await;
    assert!(result.models.is_empty());
    assert!(result.credential_rejected);
    assert_eq!(requests.len(), 2);
}

#[test]
fn an_unreadable_credential_file_keeps_openai_on_the_plan() {
    hrdr_test_support::with_test_env(|_| {
        save_user_sign_in();
        let dir = crate::config_dir().unwrap();
        std::fs::write(dir.join("chatgpt-auth.json"), "{ not json").unwrap();

        let keyless = AgentConfig {
            model: "openai://m".parse().unwrap(),
            ..Default::default()
        };
        let derived = crate::oauth_derived(ResolvedModel::from_config(&keyless));
        assert!(derived.is_chatgpt_plan());
    });
}

#[test]
fn an_agent_on_the_plan_knows_its_window_before_its_first_turn() {
    hrdr_test_support::with_test_env(|_| {
        save_user_sign_in();
        let agent = crate::Agent::new(AgentConfig {
            model: "openai://totally-fake-model-xyz".parse().unwrap(),
            context_window: None,
            ..Default::default()
        })
        .expect("an agent builds");
        assert_eq!(agent.context_window(), Some(272_000));
    });
}

#[test]
fn a_code_mode_only_model_on_the_plan_is_flagged() {
    hrdr_test_support::with_test_env(|_| {
        save_user_sign_in();
        cache_for_test(
            "client",
            "subject",
            vec![ChatGptModel {
                slug: "gpt-code-mode".to_string(),
                tool_mode: Some("code_mode_only".to_string()),
                ..ChatGptModel::default()
            }],
        );
        let config = AgentConfig {
            model: "openai://gpt-code-mode".parse().unwrap(),
            ..Default::default()
        };
        let resolved = crate::oauth_derived(ResolvedModel::from_config(&config));
        let notices = crate::preflight_notices(&config.providers, &resolved);
        assert!(
            notices
                .iter()
                .any(|notice| notice.contains("code-mode interpreter")),
            "{notices:?}"
        );
    });
}

#[test]
fn a_restored_sub_agent_on_the_plan_gets_its_models_window() {
    hrdr_test_support::with_test_env(|_| {
        save_user_sign_in();
        cache_for_test(
            "client",
            "subject",
            vec![ChatGptModel {
                slug: "gpt-6.2-sol".to_string(),
                context_window: Some(123_000),
                ..ChatGptModel::default()
            }],
        );
        let work = tempfile::tempdir().unwrap();
        let cwd = hrdr_tools::plain_spelling(&hrdr_tools::canonicalize_nearest(work.path()));
        let session_dir = work.path().join("session");
        std::fs::create_dir_all(session_dir.join("subagents")).unwrap();
        std::fs::write(session_dir.join("subagents/001-sub-task.json"), "{}").unwrap();
        let parent = AgentConfig {
            model: "openai://gpt-6.2-sol".parse().unwrap(),
            base_url: crate::chatgpt_sign_in::RESOURCE.to_string(),
            context_window: Some(1_000_000),
            sandbox: hrdr_tools::SandboxMode::None,
            cwd: cwd.clone(),
            ..Default::default()
        };
        let record = crate::PersistedSubagentRun {
            label: "sub-task".to_string(),
            transcript_dir: crate::SessionRelativePath::parse("subagents").unwrap(),
            transcript_stem: "001-sub-task".to_string(),
            model: parent.model.clone(),
            base_url: parent.base_url.clone(),
            sandbox: hrdr_tools::SandboxMode::None,
            ..Default::default()
        };
        let saved = crate::Session::new(crate::SessionState {
            messages: vec![
                hrdr_llm::ChatMessage::system("s"),
                hrdr_llm::ChatMessage::user("u"),
            ],
            ..Default::default()
        });

        let agent =
            crate::rebuild_restored_agent(&parent, &cwd, &cwd, &session_dir, &record, &saved)
                .unwrap_or_else(|e| panic!("{e}"));

        assert_eq!(agent.context_window, Some(123_000));
    });
}

#[test]
fn the_plans_usage_card_names_no_source_and_links_to_the_page() {
    hrdr_test_support::with_test_env(|_| {
        save_user_sign_in();
        let config = AgentConfig {
            model: "openai://m".parse().unwrap(),
            ..Default::default()
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let cards = runtime.block_on(crate::collect_connected_provider_usage(
            &config,
            &Default::default(),
        ));
        let card = cards
            .iter()
            .find(|card| card.provider == "openai")
            .expect("an openai card");
        assert_eq!(card.source, crate::UsageSource::None);
        assert!(
            matches!(
                &card.billing,
                crate::ProviderBilling::Subscription { tier: Some(tier), .. }
                    if tier == "Using ChatGPT plan"
            ),
            "{:?}",
            card.billing
        );
        assert_eq!(
            card.console_url.as_deref(),
            Some(hrdr_llm::CHATGPT_USAGE_URL)
        );
    });
}

#[tokio::test]
async fn an_account_keeps_a_listed_model_and_otherwise_gets_the_default() {
    let dir = tempfile::tempdir().unwrap();
    let auth = Mock::start().await;
    let mut sign_in = auth.sign_in(dir.path());
    register(&auth, &sign_in).await;
    sign_in
        .set_api_base_for_test(model_server(Arc::default(), 0).await)
        .unwrap();
    let cache = dir.path().join("models.json");
    // The first: listed. Then not listed, and nothing chosen: the default
    // rule, here the first row.
    for (current, chosen) in [
        (Some("a-second"), "a-second"),
        (Some("elsewhere"), "z-first"),
        (None, "z-first"),
    ] {
        let got = model_for(&sign_in, Some(&cache), current).await;
        assert_eq!(got.as_deref(), Ok(chosen), "{current:?}");
    }
}

#[test]
fn a_declined_plan_permission_is_not_reported_as_ready() {
    hrdr_test_support::with_test_env(|_| {
        save_user_sign_in();
        let openai = crate::builtin_provider("openai").unwrap();
        let state = || crate::provider_auth_state("openai", &openai, None, None);
        // `$OPENAI_API_KEY` or a saved key comes first, and says nothing here.
        if crate::resolve_api_key("openai", &openai, None, None).is_some() {
            return;
        }
        assert_eq!(state(), crate::ProviderAuthState::OAuth);
        let path = crate::config_dir().unwrap().join("chatgpt-auth.json");
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, text.replace("chatgpt.tokens.use.direct", "email")).unwrap();
        assert_eq!(state(), crate::ProviderAuthState::PlanUseOff);
    });
}

#[tokio::test]
async fn quitting_gives_up_on_a_wait_past_its_limit() {
    let dir = tempfile::tempdir().unwrap();
    let auth = Mock::start().await;
    let sign_in = auth.sign_in(dir.path());
    register(&auth, &sign_in).await;
    auth.state().hold_revoke = std::time::Duration::from_secs(5);
    let revoking = async {
        while auth.requests_to("/revoke").is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    };
    tokio::select! {
        outcome = sign_in.sign_out("oaiapp_test") => panic!("ended early: {outcome:?}"),
        () = revoking => {}
    }
    let started = std::time::Instant::now();
    wait_within(&sign_in, std::time::Duration::from_millis(100)).await;
    assert!(started.elapsed() < std::time::Duration::from_secs(3));
}

#[test]
fn deriving_a_login_anew_leaves_a_config_key_alone() {
    hrdr_test_support::with_test_env(|_| {
        let agent = |api_key: Option<&str>| {
            crate::Agent::new(AgentConfig {
                model: "openai://gpt-5.5".parse().unwrap(),
                base_url: crate::chatgpt_sign_in::RESOURCE.to_string(),
                api_key: api_key.map(str::to_string),
                ..Default::default()
            })
            .unwrap()
        };
        // `$OPENAI_API_KEY` would keep every agent off the plan.
        if std::env::var_os("OPENAI_API_KEY").is_some() {
            return;
        }
        save_user_sign_in();
        let mut keyed = agent(Some("sk-config"));
        assert!(!keyed.rederive_openai_login(None).unwrap());
        assert_eq!(keyed.resolved().api_key(), Some("sk-config"));

        let mut plan = agent(None);
        assert!(plan.resolved().is_chatgpt_plan());
        plan.set_context_window(Some(1234));
        assert!(
            !plan.rederive_openai_login(None).unwrap(),
            "nothing changed"
        );
        assert_eq!(plan.context_window(), Some(1234));
        let file = crate::config_dir().unwrap().join("chatgpt-auth.json");
        std::fs::remove_file(&file).unwrap();
        assert!(plan.rederive_openai_login(None).unwrap());
        assert!(!plan.resolved().is_chatgpt_plan());

        // The saved key that was removed is let go of.
        save_user_sign_in();
        assert!(keyed.rederive_openai_login(Some("sk-config")).unwrap());
        assert!(keyed.resolved().is_chatgpt_plan());
        assert_eq!(keyed.resolved().api_key(), None);
    });
}

#[tokio::test]
async fn a_verified_model_list_is_asked_with_the_named_account() {
    let dir = tempfile::tempdir().unwrap();
    let file = json!({"version": 1, "active": "second", "accounts": {
        "first": {"sub": "one", "email": null, "id_token": null, "tokens": {
            "access": "token-first", "refresh": null, "expires_at_ms": u64::MAX,
            "earliest_refresh_at_ms": null, "scopes": ["chatgpt.tokens.use.direct"]}},
        "second": {"sub": "two", "email": null, "id_token": null, "tokens": {
            "access": "token-second", "refresh": null, "expires_at_ms": u64::MAX,
            "earliest_refresh_at_ms": null, "scopes": ["chatgpt.tokens.use.direct"]}},
    }});
    std::fs::write(dir.path().join("chatgpt-auth.json"), file.to_string()).unwrap();
    let mut sign_in = ChatGptSignIn::at(dir.path(), dir.path());
    let requests = Arc::<std::sync::Mutex<Vec<String>>>::default();
    sign_in
        .set_api_base_for_test(model_server(Arc::clone(&requests), 0).await)
        .unwrap();
    let cache = dir.path().join("models.json");
    verified_model_for(&sign_in, Some(&cache), "first", None)
        .await
        .unwrap();
    let asked = requests.lock().unwrap().join("\n");
    assert!(asked.contains("bearer token-first"), "{asked}");
    assert!(!asked.contains("token-second"), "{asked}");
}
