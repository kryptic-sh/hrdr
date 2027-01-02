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
        // Where earlier versions saved them.
        "chatgpt": tokens,
        "codex": {"type": "key", "key": "sk-codex"},
        "xai": tokens,
        "opencode": {"type": "key", "key": "sk-zen"},
    });
    std::fs::write(dir.join("auth.json"), store.to_string()).unwrap();
    store
}

/// What a sign-in takes out of [`seed`]'s store.
fn remove_old_entries(store: &mut Value) {
    let entries = store.as_object_mut().unwrap();
    entries.remove("openai");
    entries.remove("chatgpt");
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
    remove_old_entries(&mut before);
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
async fn a_sign_in_that_cannot_be_saved_leaves_the_old_login() {
    let mock = Mock::start().await;
    let dir = tempfile::tempdir().unwrap();
    let mut sign_in = mock.sign_in(dir.path());
    register(&mock, &sign_in).await;
    // A name the file system takes, but not with a temporary file's additions,
    // so the store reads and cannot be written.
    let unsavable = dir.path().join("c".repeat(245));
    std::fs::copy(&sign_in.credentials, &unsavable).unwrap();
    sign_in.credentials = unsavable;
    let before = seed(dir.path());

    let pending = sign_in.begin(SignInTarget::Saved(ISSUED)).unwrap();
    let ended = answer(&mock, pending, &[("code", "c2")]).await;
    let Err(SignInError::Failed(why)) = ended else {
        panic!("the save was meant to fail: {ended:?}");
    };
    assert!(format!("{why:#}").contains("writing "), "{why:#}");
    assert_eq!(store(dir.path()), before);
}

fn is_locked(path: &Path) -> bool {
    std::fs::File::open(path)
        .is_ok_and(|file| matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock)))
}

/// On the one-threaded test runtime, a wait that blocked it would end the
/// sign-in before the test saw it waiting.
#[tokio::test]
async fn a_sign_in_given_up_while_auth_json_is_locked_changes_nothing() {
    let mock = Mock::start().await;
    let dir = tempfile::tempdir().unwrap();
    let sign_in = mock.sign_in(dir.path());
    let before = seed(dir.path());
    let held = crate::auth_store::lock_for_removal(&dir.path().join("auth.json"), false).unwrap();

    let pending = sign_in.begin(SignInTarget::New).unwrap();
    // Past the ID token's checks and holding its own file's lock, the sign-in
    // has nothing left to yield on but the wait for `auth.json`.
    let flock = hrdr_llm::sibling_with_suffix(&sign_in.credentials, ".flock");
    let waiting = async {
        while mock.requests_to("/jwks").is_empty() || !is_locked(&flock) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::select! {
        ended = answer(&mock, pending, REGISTERED) => panic!("it did not wait: {ended:?}"),
        () = waiting => {}
    }
    drop(held);
    assert_eq!(store(dir.path()), before);
    let accounts = sign_in.accounts().unwrap();
    assert_eq!(accounts.len(), 1, "the registration stays");
    assert_eq!(accounts[0].status.plan_use(), None);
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
    remove_old_entries(&mut before);
    assert_eq!(store(dir.path()), before);
    assert_eq!(sign_in.accounts().unwrap().len(), 1);
}
