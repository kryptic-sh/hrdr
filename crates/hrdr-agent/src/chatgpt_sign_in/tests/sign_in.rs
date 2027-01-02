//! Registration, returning sign-in, the callback and the retry.

use sha2::{
    Digest,
    Sha256,
};

use super::*;

#[tokio::test]
async fn a_registration_sends_the_documented_request_and_saves_the_account() {
    let mock = Mock::start().await;
    let dir = tempfile::tempdir().unwrap();
    let sign_in = mock.sign_in(dir.path());
    let pending = sign_in.begin(SignInTarget::New).unwrap();
    let url = pending.authorize_url().expose().to_string();
    let sent = |name| param(&url, name).unwrap();
    assert_eq!(sent("client_id"), STARTER_CLIENT_ID);
    assert_eq!(sent("agent_name_hint"), "hrdr");
    assert_eq!(sent("response_type"), "code");
    assert_eq!(sent("scope"), SCOPES);
    assert_eq!(sent("resource"), RESOURCE);
    assert_eq!(sent("code_challenge_method"), "S256");
    let host = sent("ext_agent_host_id");
    let uuid = host.strip_prefix("urn:uuid:").unwrap();
    assert_eq!((uuid.len(), &uuid[14..15]), (36, "4"), "{host}");
    assert!(sent("redirect_uri").starts_with("http://127.0.0.1:"));
    assert!(sent("redirect_uri").ends_with("/auth/callback"));
    assert_eq!(param(&url, "id_token_hint"), None);
    assert_eq!(param(&url, "login_hint"), None);

    let Finished::SignedIn(signed) = answer(&mock, pending, REGISTERED).await.unwrap() else {
        panic!("unexpected retry");
    };
    assert_eq!(signed.old_login_error, None);
    let account = signed.account;
    assert_eq!(account.client_id, ISSUED);
    assert_eq!(account.sub.as_deref(), Some("subject-1"));
    assert_eq!(account.email.as_deref(), Some("user@example.com"));
    assert_eq!(account.status, AccountStatus::SignedIn { plan_use: true });
    assert!(account.active);
    assert_eq!(sign_in.accounts().unwrap(), [account]);

    let form = mock.requests_to("/token").remove(0);
    assert_eq!(form["grant_type"], "authorization_code");
    assert_eq!(form["client_id"], ISSUED);
    assert_eq!(form["code"], "code-secret");
    assert_eq!(form["redirect_uri"], sent("redirect_uri"));
    assert_eq!(form["resource"], RESOURCE);
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(form["code_verifier"].as_bytes()));
    assert_eq!(challenge, sent("code_challenge"));
}

#[tokio::test]
async fn a_returning_sign_in_uses_the_issued_id_and_hints() {
    let mock = Mock::start().await;
    let dir = tempfile::tempdir().unwrap();
    let sign_in = mock.sign_in(dir.path());
    let pending = sign_in.begin(SignInTarget::New).unwrap();
    let first = pending.authorize_url().expose().to_string();
    answer(&mock, pending, REGISTERED).await.unwrap();

    let pending = sign_in.begin(SignInTarget::Saved(ISSUED)).unwrap();
    let url = pending.authorize_url().expose().to_string();
    assert_eq!(param(&url, "client_id").unwrap(), ISSUED);
    assert_eq!(param(&url, "agent_name_hint"), None);
    assert_eq!(
        param(&url, "ext_agent_host_id"),
        param(&first, "ext_agent_host_id")
    );
    assert!(param(&url, "id_token_hint").is_some());
    assert_eq!(param(&url, "login_hint").unwrap(), "user@example.com");
    for name in ["state", "nonce", "code_challenge"] {
        assert_ne!(param(&url, name), param(&first, name), "{name} is reused");
    }
    let shown = pending.printable_url();
    assert_eq!(param(shown, "id_token_hint"), None);
    assert_eq!(param(shown, "login_hint"), None);
    assert_eq!(param(shown, "state"), param(&url, "state"));

    // The callback may leave the client id out.
    let finished = answer(&mock, pending, &[("code", "c2")]).await.unwrap();
    assert!(matches!(finished, Finished::SignedIn(_)));
    assert_eq!(mock.requests_to("/token")[1]["client_id"], ISSUED);
}

#[tokio::test]
async fn a_returning_sign_in_to_another_identity_changes_nothing() {
    let mock = Mock::start().await;
    let dir = tempfile::tempdir().unwrap();
    let sign_in = mock.sign_in(dir.path());
    register(&mock, &sign_in).await;
    let before = std::fs::read(&sign_in.credentials).unwrap();

    mock.state().sub = "someone-else".into();
    let pending = sign_in.begin(SignInTarget::Saved(ISSUED)).unwrap();
    let error = answer(&mock, pending, &[("code", "c2")]).await.unwrap_err();
    assert!(error.to_string().contains("different account"), "{error}");
    assert_eq!(std::fs::read(&sign_in.credentials).unwrap(), before);
}

#[tokio::test]
async fn a_refused_first_exchange_is_retried_once_with_the_issued_id() {
    let mock = Mock::start().await;
    let dir = tempfile::tempdir().unwrap();
    let sign_in = mock.sign_in(dir.path());
    let refused = (400, json!({"error": "invalid_grant"}));
    mock.state().token_replies.push_back(refused.clone());

    let pending = sign_in.begin(SignInTarget::New).unwrap();
    let Finished::Retry(retry) = answer(&mock, pending, REGISTERED).await.unwrap() else {
        panic!("expected a retry");
    };
    let url = retry.authorize_url().expose().to_string();
    assert_eq!(param(&url, "client_id").unwrap(), ISSUED);
    assert_eq!(param(&url, "agent_name_hint"), None);
    assert_eq!(
        sign_in.accounts().unwrap()[0].status,
        AccountStatus::SignedOut
    );

    // Refused again: an error, not a second retry.
    mock.state().token_replies.push_back(refused);
    let error = answer(&mock, *retry, &[("code", "c2")]).await.unwrap_err();
    assert!(error.to_string().contains("invalid_grant"), "{error}");
    assert_eq!(mock.requests_to("/token").len(), 2);
    assert_eq!(sign_in.accounts().unwrap()[0].client_id, ISSUED);
}

#[tokio::test]
async fn a_retried_sign_in_can_succeed() {
    let mock = Mock::start().await;
    let dir = tempfile::tempdir().unwrap();
    let sign_in = mock.sign_in(dir.path());
    mock.state()
        .token_replies
        .push_back((400, json!({"error": "invalid_grant"})));
    let pending = sign_in.begin(SignInTarget::New).unwrap();
    let Finished::Retry(retry) = answer(&mock, pending, REGISTERED).await.unwrap() else {
        panic!("expected a retry");
    };
    let finished = answer(&mock, *retry, &[("code", "c2")]).await.unwrap();
    assert!(matches!(finished, Finished::SignedIn(signed) if signed.account.active));
}

#[tokio::test]
async fn another_exchange_error_keeps_the_issued_id_without_retrying() {
    let mock = Mock::start().await;
    let dir = tempfile::tempdir().unwrap();
    let sign_in = mock.sign_in(dir.path());
    mock.state()
        .token_replies
        .push_back((500, json!({"error": "server_error"})));
    let pending = sign_in.begin(SignInTarget::New).unwrap();
    answer(&mock, pending, REGISTERED).await.unwrap_err();
    let accounts = sign_in.accounts().unwrap();
    assert_eq!(accounts[0].client_id, ISSUED);
    assert_eq!(accounts[0].status, AccountStatus::SignedOut);
    assert!(!accounts[0].active);
}

#[tokio::test]
async fn stray_requests_neither_end_nor_hijack_the_attempt() {
    let mock = Mock::start().await;
    let dir = tempfile::tempdir().unwrap();
    let sign_in = mock.sign_in(dir.path());
    let pending = sign_in.begin(SignInTarget::New).unwrap();
    let url = pending.authorize_url().expose().to_string();
    mock.state().nonce = param(&url, "nonce").unwrap();
    let redirect = param(&url, "redirect_uri").unwrap();
    let state = param(&url, "state").unwrap();
    let real = callback_url(&url, REGISTERED);
    let strays = [
        redirect.clone(),
        format!("{redirect}?code=evil&client_id=oaiapp_evil"),
        format!("{redirect}?code=evil&state=wrong&client_id=oaiapp_evil"),
        format!("{redirect}?error=access_denied&state=wrong"),
        redirect.replace("/auth/callback", "/callback") + &format!("?code=evil&state={state}"),
        redirect.replace("/auth/callback", "/favicon.ico"),
        format!("{redirect}?state={state}&client_id={ISSUED}"),
    ];
    let browser = async {
        // An idle connection holds nothing up.
        let address = redirect
            .strip_prefix("http://")
            .and_then(|r| r.split_once('/'))
            .unwrap()
            .0;
        let _idle = tokio::net::TcpStream::connect(address).await.unwrap();
        for stray in &strays {
            assert_eq!(get(stray).await, 404, "{stray}");
        }
        assert_eq!(get(&real).await, 200);
    };
    let (finished, ()) = tokio::join!(pending.finish(), browser);
    assert!(matches!(finished.unwrap(), Finished::SignedIn(s) if s.account.client_id == ISSUED));
    assert_eq!(mock.requests_to("/token")[0]["code"], "code-secret");
}

#[tokio::test]
async fn a_bad_callback_with_the_right_state_ends_the_attempt_unexchanged() {
    let mock = Mock::start().await;
    let dir = tempfile::tempdir().unwrap();
    let sign_in = mock.sign_in(dir.path());
    let cases: [(&[(&str, &str)], &str); 4] = [
        (
            &[
                ("code", "c"),
                ("client_id", ISSUED),
                ("iss", "https://evil"),
            ],
            "another issuer",
        ),
        (&[("code", "c")], "incomplete"),
        (
            &[("code", "c"), ("client_id", STARTER_CLIENT_ID)],
            "incomplete",
        ),
        (&[("error", "server_error")], "reported an error"),
    ];
    for (extra, why) in cases {
        let pending = sign_in.begin(SignInTarget::New).unwrap();
        let error = answer(&mock, pending, extra).await.unwrap_err();
        assert!(error.to_string().contains(why), "{extra:?}: {error}");
    }
    let pending = sign_in.begin(SignInTarget::New).unwrap();
    let denied = answer(&mock, pending, &[("error", "access_denied")]).await;
    assert!(matches!(denied, Err(SignInError::Denied)));
    assert!(sign_in.accounts().unwrap().is_empty());
    assert!(mock.requests_to("/token").is_empty());

    register(&mock, &sign_in).await;
    let pending = sign_in.begin(SignInTarget::Saved(ISSUED)).unwrap();
    let other = [("code", "c"), ("client_id", "oaiapp_other")];
    let error = answer(&mock, pending, &other).await.unwrap_err();
    assert!(error.to_string().contains("different client id"), "{error}");
    assert_eq!(mock.requests_to("/token").len(), 1);
}

#[tokio::test]
async fn a_matching_issuer_in_the_callback_is_accepted() {
    let mock = Mock::start().await;
    let dir = tempfile::tempdir().unwrap();
    let sign_in = mock.sign_in(dir.path());
    let pending = sign_in.begin(SignInTarget::New).unwrap();
    let extra = [("code", "c"), ("client_id", ISSUED), ("iss", &mock.base)];
    answer(&mock, pending, &extra).await.unwrap();
}

#[tokio::test]
async fn a_token_that_fails_validation_saves_no_tokens() {
    let mock = Mock::start().await;
    let dir = tempfile::tempdir().unwrap();
    let sign_in = mock.sign_in(dir.path());
    let pending = sign_in.begin(SignInTarget::New).unwrap();
    let callback = callback_url(pending.authorize_url().expose(), REGISTERED);
    // The mock signs whatever nonce it was told, here not this attempt's.
    mock.state().nonce = "another-attempt".into();
    let (finished, _) = tokio::join!(pending.finish(), get(&callback));
    let error = finished.unwrap_err().to_string();
    assert!(error.contains("another sign-in attempt"), "{error}");
    assert_eq!(
        sign_in.accounts().unwrap()[0].status,
        AccountStatus::SignedOut
    );
}

#[tokio::test]
async fn a_declined_plan_permission_is_a_sign_in_with_plan_use_off() {
    let mock = Mock::start().await;
    let dir = tempfile::tempdir().unwrap();
    let sign_in = mock.sign_in(dir.path());
    mock.state().scope = Some("openid profile email offline_access".into());
    let account = register(&mock, &sign_in).await;
    assert_eq!(account.status, AccountStatus::SignedIn { plan_use: false });
    assert!(!sign_in.access_token(ISSUED).await.unwrap().plan_use);
}

#[tokio::test]
async fn dropping_or_timing_out_an_attempt_closes_its_listener() {
    let mock = Mock::start().await;
    let dir = tempfile::tempdir().unwrap();
    let mut sign_in = mock.sign_in(dir.path());
    let address = |pending: &PendingSignIn| {
        let redirect = param(pending.authorize_url().expose(), "redirect_uri").unwrap();
        redirect["http://".len()..redirect.len() - "/auth/callback".len()].to_string()
    };

    let pending = sign_in.begin(SignInTarget::New).unwrap();
    let cancelled = address(&pending);
    let waited = tokio::time::timeout(Duration::from_millis(50), pending.finish()).await;
    assert!(waited.is_err());
    assert!(tokio::net::TcpStream::connect(&cancelled).await.is_err());

    sign_in.callback_timeout = Duration::from_millis(50);
    let pending = sign_in.begin(SignInTarget::New).unwrap();
    let timed_out = address(&pending);
    assert!(matches!(pending.finish().await, Err(SignInError::TimedOut)));
    assert!(tokio::net::TcpStream::connect(&timed_out).await.is_err());
}

#[test]
fn the_host_id_is_minted_once_in_its_own_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data/chatgpt-host.json");
    let first = host_id::load_or_mint(&path).unwrap();
    assert_eq!(host_id::load_or_mint(&path).unwrap(), first);
    let other = host_id::load_or_mint(&dir.path().join("other.json")).unwrap();
    assert_ne!(other, first);

    std::fs::write(&path, "{ not json").unwrap();
    host_id::load_or_mint(&path).unwrap_err();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ not json");
}

#[tokio::test]
async fn only_enabling_plan_use_asks_for_consent_again() {
    let mock = Mock::start().await;
    let dir = tempfile::tempdir().unwrap();
    let sign_in = mock.sign_in(dir.path());
    let prompt = |pending: &PendingSignIn| {
        let shown = param(pending.printable_url(), "prompt");
        assert_eq!(shown, param(pending.authorize_url().expose(), "prompt"));
        shown
    };
    assert_eq!(prompt(&sign_in.begin(SignInTarget::New).unwrap()), None);
    mock.state().scope = Some("openid profile email offline_access".into());
    register(&mock, &sign_in).await;
    let ordinary = sign_in.begin(SignInTarget::Saved(ISSUED)).unwrap();
    assert_eq!(prompt(&ordinary), None);

    let pending = sign_in.begin(SignInTarget::EnablePlan(ISSUED)).unwrap();
    assert_eq!(prompt(&pending).as_deref(), Some("consent"));
    let url = pending.authorize_url().expose();
    assert_eq!(param(url, "client_id").unwrap(), ISSUED);
    assert_eq!(param(url, "scope").unwrap(), SCOPES);
    assert_eq!(param(url, "agent_name_hint"), None);
    mock.state().scope = Some(ALL_SCOPES.into());
    let finished = answer(&mock, pending, &[("code", "c2")]).await.unwrap();
    assert!(matches!(
        finished,
        Finished::SignedIn(account) if account.status == AccountStatus::SignedIn { plan_use: true }
    ));
}

#[tokio::test]
async fn a_client_id_of_the_wrong_shape_is_not_saved() {
    let mock = Mock::start().await;
    let dir = tempfile::tempdir().unwrap();
    let sign_in = mock.sign_in(dir.path());
    let long = "a".repeat(129);
    for issued in ["", "two words", "../up", long.as_str()] {
        let pending = sign_in.begin(SignInTarget::New).unwrap();
        let extra = [("code", "c"), ("client_id", issued)];
        let error = answer(&mock, pending, &extra).await.unwrap_err();
        assert!(
            error.to_string().contains("incomplete"),
            "{issued}: {error}"
        );
    }
    assert!(sign_in.accounts().unwrap().is_empty());
    assert!(mock.requests_to("/token").is_empty());
}

#[tokio::test]
async fn a_retry_does_not_wait_for_the_host_id_again() {
    let mock = Mock::start().await;
    let dir = tempfile::tempdir().unwrap();
    let sign_in = mock.sign_in(dir.path());
    mock.state()
        .token_replies
        .push_back((400, json!({"error": "invalid_grant"})));
    let pending = sign_in.begin(SignInTarget::New).unwrap();
    // Held by a live process: taking it again would time out.
    let _held = crate::store_lock::StoreLock::acquire(
        &sign_in.host_id,
        crate::store_lock::StoreKind::SmallFileRewrite,
        false,
    )
    .unwrap();
    let finished = answer(&mock, pending, REGISTERED).await.unwrap();
    assert!(matches!(finished, Finished::Retry(_)));
}

#[tokio::test]
async fn idle_connections_past_the_capacity_make_the_next_one_wait() {
    let mock = Mock::start().await;
    let dir = tempfile::tempdir().unwrap();
    let sign_in = mock.sign_in(dir.path());
    let pending = sign_in.begin(SignInTarget::New).unwrap();
    let url = pending.authorize_url().expose().to_string();
    mock.state().nonce = param(&url, "nonce").unwrap();
    let redirect = param(&url, "redirect_uri").unwrap();
    let address = &redirect["http://".len()..redirect.len() - "/auth/callback".len()];
    let real = callback_url(&url, REGISTERED);
    let browser = async {
        let started = std::time::Instant::now();
        let mut idle = Vec::new();
        for _ in 0..32 {
            idle.push(tokio::net::TcpStream::connect(address).await.unwrap());
        }
        assert_eq!(get(&real).await, 200);
        started.elapsed()
    };
    let (finished, waited) = tokio::join!(pending.finish(), browser);
    finished.unwrap();
    // Served only once an idle one has used up its time to send a request.
    assert!(waited >= Duration::from_millis(1500), "{waited:?}");
}
