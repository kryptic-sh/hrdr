//! The retired Codex login's entry in `auth.json`, which a sign-in removes.

use std::path::Path;

use super::*;

/// The old login, beside an API key and another provider's tokens.
fn seed(dir: &Path) -> Value {
    let tokens = json!({
        "type": "oauth", "access": "old-access", "refresh": "old-refresh", "expires_ms": 9,
    });
    let store = json!({
        "openai": tokens,
        "xai": tokens,
        "opencode": {"type": "key", "key": "sk-zen"},
    });
    std::fs::write(dir.join("auth.json"), store.to_string()).unwrap();
    store
}

fn store(dir: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(dir.join("auth.json")).unwrap()).unwrap()
}

async fn sign_in_saved(mock: &Mock, sign_in: &ChatGptSignIn) -> SignedIn {
    let pending = sign_in.begin(SignInTarget::New).unwrap();
    match answer(mock, pending, REGISTERED).await.unwrap() {
        Finished::SignedIn(signed) => signed,
        Finished::Retry(_) => panic!("unexpected retry"),
    }
}

#[tokio::test]
async fn a_saved_sign_in_removes_the_old_login_and_nothing_else() {
    let mock = Mock::start().await;
    let dir = tempfile::tempdir().unwrap();
    let mut before = seed(dir.path());

    let signed = sign_in_saved(&mock, &mock.sign_in(dir.path())).await;
    assert_eq!(signed.old_login_error, None);
    before.as_object_mut().unwrap().remove("openai");
    assert_eq!(store(dir.path()), before);
}

#[tokio::test]
async fn a_saved_sign_in_leaves_an_openai_api_key() {
    let mock = Mock::start().await;
    let dir = tempfile::tempdir().unwrap();
    let before = json!({"openai": {"type": "key", "key": "sk-openai"}});
    std::fs::write(dir.path().join("auth.json"), before.to_string()).unwrap();

    let signed = sign_in_saved(&mock, &mock.sign_in(dir.path())).await;
    assert_eq!(signed.old_login_error, None);
    assert_eq!(store(dir.path()), before);
}

#[tokio::test]
async fn a_sign_in_that_fails_or_is_dropped_leaves_the_old_login() {
    let mock = Mock::start().await;
    let dir = tempfile::tempdir().unwrap();
    let sign_in = mock.sign_in(dir.path());
    let before = seed(dir.path());

    let pending = sign_in.begin(SignInTarget::New).unwrap();
    let denied = answer(&mock, pending, &[("error", "access_denied")]).await;
    assert!(matches!(denied, Err(SignInError::Denied)));
    assert_eq!(store(dir.path()), before, "declined");

    mock.state()
        .token_replies
        .push_back((400, json!({"error": "invalid_client"})));
    let pending = sign_in.begin(SignInTarget::New).unwrap();
    answer(&mock, pending, REGISTERED).await.unwrap_err();
    assert_eq!(store(dir.path()), before, "the exchange was refused");

    // Cancelled while it waits for the browser.
    let pending = sign_in.begin(SignInTarget::New).unwrap();
    let waited = tokio::time::timeout(Duration::from_millis(50), pending.finish()).await;
    assert!(waited.is_err());
    assert_eq!(store(dir.path()), before, "cancelled");
}

#[tokio::test]
async fn a_removal_that_fails_does_not_fail_the_sign_in() {
    let mock = Mock::start().await;
    let dir = tempfile::tempdir().unwrap();
    let sign_in = mock.sign_in(dir.path());
    let unreadable = b"{ \"old-access\"";
    std::fs::write(dir.path().join("auth.json"), unreadable).unwrap();

    let signed = sign_in_saved(&mock, &sign_in).await;
    let why = signed.old_login_error.expect("the removal failed");
    assert!(why.contains("parsing existing credential store"), "{why}");
    assert!(!why.contains("old-access"), "{why}");
    assert_eq!(sign_in.accounts().unwrap(), [signed.account]);
    assert_eq!(
        std::fs::read(dir.path().join("auth.json")).unwrap(),
        unreadable
    );
}

/// A crash between saving the sign-in and the removal leaves both.
#[tokio::test]
async fn the_next_sign_in_removes_an_old_login_left_behind() {
    let mock = Mock::start().await;
    let dir = tempfile::tempdir().unwrap();
    let sign_in = mock.sign_in(dir.path());
    register(&mock, &sign_in).await;
    let mut before = seed(dir.path());
    assert_eq!(sign_in.accounts().unwrap().len(), 1);

    let pending = sign_in.begin(SignInTarget::Saved(ISSUED)).unwrap();
    answer(&mock, pending, &[("code", "c2")]).await.unwrap();
    before.as_object_mut().unwrap().remove("openai");
    assert_eq!(store(dir.path()), before);
    assert_eq!(sign_in.accounts().unwrap().len(), 1);
}
