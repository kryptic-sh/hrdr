//! The credential file, what it leaves alone, and redaction.

use super::super::store::{
    load,
    save,
};
use super::*;

#[tokio::test]
async fn accounts_round_trip_owner_only_with_one_active() {
    let mock = Mock::start().await;
    let dir = tempfile::tempdir().unwrap();
    let sign_in = mock.sign_in(dir.path());
    register(&mock, &sign_in).await;
    let pending = sign_in.begin(SignInTarget::New).unwrap();
    let second = [("code", "c"), ("client_id", "oaiapp_two")];
    answer(&mock, pending, &second).await.unwrap();

    let before = std::fs::read(&sign_in.credentials).unwrap();
    let file = load(&sign_in.credentials).unwrap();
    save(&sign_in.credentials, &file).unwrap();
    assert_eq!(std::fs::read(&sign_in.credentials).unwrap(), before);

    let active = |sign_in: &ChatGptSignIn| {
        let accounts = sign_in.accounts().unwrap();
        assert_eq!(accounts.len(), 2);
        let active: Vec<_> = accounts.into_iter().filter(|a| a.active).collect();
        assert_eq!(active.len(), 1);
        active[0].client_id.clone()
    };
    assert_eq!(active(&sign_in), "oaiapp_two");
    sign_in.set_active(ISSUED).await.unwrap();
    assert_eq!(active(&sign_in), ISSUED);
    sign_in.set_active("oaiapp_none").await.unwrap_err();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&sign_in.credentials)
            .unwrap()
            .permissions();
        assert_eq!(mode.mode() & 0o777, 0o600);
    }
}

#[tokio::test]
async fn a_file_that_is_not_understood_is_left_alone() {
    let mock = Mock::start().await;
    let dir = tempfile::tempdir().unwrap();
    let sign_in = mock.sign_in(dir.path());
    for (content, why) in [
        ("{ not json", "not a valid credential file"),
        (r#"{"version":2,"new":"shape"}"#, "format 2"),
        // The parser's own message would quote the value.
        (
            r#"{"version":1,"active":null,"accounts":"value-secret"}"#,
            "not a valid credential file",
        ),
    ] {
        std::fs::write(&sign_in.credentials, content).unwrap();
        let errors = [
            sign_in.accounts().unwrap_err().to_string(),
            sign_in.set_active(ISSUED).await.unwrap_err().to_string(),
            sign_in.sign_out(ISSUED).await.unwrap_err().to_string(),
            sign_in.access_token(ISSUED).await.unwrap_err().to_string(),
        ];
        for error in errors {
            assert!(error.contains(why), "{error}");
            assert!(!error.contains("secret"), "{error}");
        }
        let pending = sign_in.begin(SignInTarget::New).unwrap();
        let error = answer(&mock, pending, REGISTERED).await.unwrap_err();
        assert!(error.to_string().contains(why), "{error}");
        assert_eq!(
            std::fs::read_to_string(&sign_in.credentials).unwrap(),
            content
        );
    }
}

#[test]
fn the_whole_flow_leaves_auth_json_untouched() {
    hrdr_test_support::with_test_env(|_| {
        let auth = crate::save_auth_token("openai", "key-of-the-old-store", false).unwrap();
        let before = std::fs::read(&auth).unwrap();
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let mock = Mock::start().await;
            let mut sign_in = ChatGptSignIn::from_user_dirs().unwrap();
            assert_eq!(
                sign_in.credentials,
                auth.with_file_name("chatgpt-auth.json")
            );
            assert_ne!(sign_in.host_id.parent(), auth.parent());
            sign_in.endpoints = mock.sign_in(std::path::Path::new("unused")).endpoints;
            mock.state().expires_in = 0;
            register(&mock, &sign_in).await;
            sign_in.access_token(ISSUED).await.unwrap();
            sign_in.sign_out(ISSUED).await.unwrap();
        });
        assert_eq!(std::fs::read(&auth).unwrap(), before);
    });
}

#[tokio::test]
async fn nothing_secret_reaches_debug_or_error_text() {
    let mock = Mock::start().await;
    let dir = tempfile::tempdir().unwrap();
    let sign_in = mock.sign_in(dir.path());
    register(&mock, &sign_in).await;
    let pending = sign_in.begin(SignInTarget::Saved(ISSUED)).unwrap();
    let url = pending.authorize_url().expose().to_string();
    let mut secrets: Vec<String> = vec![
        param(&url, "id_token_hint").unwrap(),
        mock.requests_to("/token")[0]["code_verifier"].clone(),
        "access-secret".into(),
        "refresh-secret".into(),
        "code-secret".into(),
        "body-secret".into(),
        param(&url, "state").unwrap(),
        param(&url, "nonce").unwrap(),
    ];
    let mut shown = vec![format!("{pending:?}")];
    let access = sign_in.access_token(ISSUED).await.unwrap();
    shown.push(format!("{access:?}"));

    // A server that echoes secrets in its error body.
    let echo = (
        400,
        json!({"error": "bad body-secret", "error_description": "body-secret"}),
    );
    mock.state().token_replies.push_back(echo.clone());
    let error = answer(&mock, pending, &[("code", "code-secret")])
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("HTTP 400, request id req-1"),
        "{error}"
    );
    shown.push(format!("{error} {error:?}"));
    mock.state().token_replies.push_back(echo);
    let error = sign_in
        .refresh_refused(ISSUED, &access.token)
        .await
        .unwrap_err();
    shown.push(format!("{error} {error:?}"));
    // Nothing answers: a transport error.
    let mut offline = sign_in.clone();
    offline.endpoints.token = "http://127.0.0.1:1/token?q=body-secret".into();
    let mut file = load(&offline.credentials).unwrap();
    let tokens = file.accounts.get_mut(ISSUED).unwrap().tokens.as_mut();
    tokens.unwrap().expires_at_ms = 0;
    save(&offline.credentials, &file).unwrap();
    let error = offline.access_token(ISSUED).await.unwrap_err();
    shown.push(format!("{error} {error:?}"));

    // The second attempt's verifier, as the mock received it.
    secrets.push(mock.requests_to("/token")[1]["code_verifier"].clone());
    for text in shown {
        for secret in &secrets {
            assert!(!text.contains(secret.as_str()), "{secret} in {text}");
        }
    }
}
