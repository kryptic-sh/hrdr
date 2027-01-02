//! Refresh: when, once, and what a failure keeps.

use serde_json::json;

use super::super::store;
use super::*;

/// Sign in with a token that lives `expires_in` seconds.
async fn signed_in(expires_in: u64) -> (Mock, tempfile::TempDir, ChatGptSignIn) {
    let mock = Mock::start().await;
    let dir = tempfile::tempdir().unwrap();
    let sign_in = mock.sign_in(dir.path());
    mock.state().expires_in = expires_in;
    register(&mock, &sign_in).await;
    mock.state().expires_in = 3600;
    (mock, dir, sign_in)
}

fn refreshes(mock: &Mock) -> usize {
    mock.state().refreshes()
}

fn stored(sign_in: &ChatGptSignIn) -> Value {
    let text = std::fs::read_to_string(&sign_in.credentials).unwrap();
    serde_json::from_str::<Value>(&text).unwrap()["accounts"][ISSUED].clone()
}

#[tokio::test]
async fn a_fresh_token_is_returned_without_a_request() {
    let (mock, _dir, sign_in) = signed_in(3600).await;
    let access = sign_in.access_token(ISSUED).await.unwrap();
    assert_eq!(access.token.expose(), "access-secret-1");
    assert_eq!((access.sub.as_str(), access.plan_use), ("subject-1", true));
    assert_eq!(refreshes(&mock), 0);
}

#[tokio::test]
async fn an_expired_token_is_refreshed_and_the_replacement_saved() {
    let (mock, _dir, sign_in) = signed_in(0).await;
    // A refresh that repeats no scope keeps the grant.
    mock.state().scope = None;
    let access = sign_in.access_token(ISSUED).await.unwrap();
    assert_eq!(access.token.expose(), "access-secret-2");
    assert!(access.plan_use);
    let form = mock.requests_to("/token").pop().unwrap();
    assert_eq!(form["grant_type"], "refresh_token");
    assert_eq!(form["client_id"], ISSUED);
    assert_eq!(form["refresh_token"], "refresh-secret-1");
    assert_eq!(form["resource"], RESOURCE);
    assert!(!form.contains_key("scope"));
    assert_eq!(stored(&sign_in)["tokens"]["refresh"], "refresh-secret-2");
    assert!(stored(&sign_in)["id_token"].is_string());
}

#[tokio::test]
async fn earliest_refresh_at_holds_back_only_a_token_that_still_works() {
    for (lifetime, expected) in [(100, 0), (0, 1)] {
        let (mock, _dir, sign_in) = signed_in(lifetime).await;
        let mut file = store::load(&sign_in.credentials).unwrap();
        let tokens = file.accounts.get_mut(ISSUED).unwrap().tokens.as_mut();
        tokens.unwrap().earliest_refresh_at_ms = Some(crate::unix_millis() + 60_000);
        store::save(&sign_in.credentials, &file).unwrap();
        sign_in.access_token(ISSUED).await.unwrap();
        assert_eq!(refreshes(&mock), expected, "lifetime {lifetime}");
    }
}

#[test]
fn earliest_refresh_at_is_read_in_the_forms_a_server_might_send() {
    use super::super::http::epoch_ms;
    assert_eq!(epoch_ms(&json!(1_800_000_000)), Some(1_800_000_000_000));
    assert_eq!(
        epoch_ms(&json!(1_800_000_000_000_u64)),
        Some(1_800_000_000_000)
    );
    assert_eq!(epoch_ms(&json!("1800000000")), Some(1_800_000_000_000));
    assert_eq!(epoch_ms(&json!("1970-01-01T00:00:01Z")), Some(1000));
    assert_eq!(epoch_ms(&json!("soon")), None);
    assert_eq!(epoch_ms(&json!({})), None);
}

#[tokio::test]
async fn a_transient_failure_keeps_the_credentials() {
    let down = (503, json!({"error": "temporarily_unavailable"}));
    let (mock, _dir, sign_in) = signed_in(0).await;
    let before = std::fs::read(&sign_in.credentials).unwrap();
    mock.state().token_replies.push_back(down.clone());
    let error = sign_in.access_token(ISSUED).await.unwrap_err();
    assert!(matches!(error, AccessError::Failed(_)), "{error:?}");
    assert_eq!(std::fs::read(&sign_in.credentials).unwrap(), before);

    // Near expiry but not past it, the stored token is still good.
    let (mock, _dir, sign_in) = signed_in(100).await;
    mock.state().token_replies.push_back(down);
    let access = sign_in.access_token(ISSUED).await.unwrap();
    assert_eq!(access.token.expose(), "access-secret-1");
    assert_eq!(refreshes(&mock), 1);
}

#[tokio::test]
async fn an_unusable_refresh_token_asks_for_sign_in_and_keeps_the_issued_id() {
    for code in ["invalid_grant", "refresh_token_reused"] {
        let (mock, _dir, sign_in) = signed_in(0).await;
        mock.state()
            .token_replies
            .push_back((400, json!({"error": {"code": code}})));
        let error = sign_in.access_token(ISSUED).await.unwrap_err();
        assert!(
            matches!(error, AccessError::SignInAgain),
            "{code}: {error:?}"
        );
        let accounts = sign_in.accounts().unwrap();
        assert_eq!(accounts[0].client_id, ISSUED);
        assert_eq!(accounts[0].status, AccountStatus::SignedOut);
        assert_eq!(accounts[0].sub.as_deref(), Some("subject-1"));
        assert!(stored(&sign_in)["tokens"].is_null());
    }
    let (mock, _dir, sign_in) = signed_in(0).await;
    mock.state()
        .token_replies
        .push_back((401, json!({"error": "invalid_client"})));
    let error = sign_in.access_token(ISSUED).await.unwrap_err();
    assert!(error.to_string().contains("invalid_client"), "{error}");
    assert!(stored(&sign_in)["tokens"].is_object());
}

#[tokio::test]
async fn a_refused_token_is_refreshed_once() {
    let (mock, _dir, sign_in) = signed_in(3600).await;
    let refused = sign_in.access_token(ISSUED).await.unwrap().token;
    let fresh = sign_in.refresh_refused(ISSUED, &refused).await.unwrap();
    assert_eq!(fresh.token.expose(), "access-secret-2");
    // A second caller holding the same refused token gets the newer one.
    let again = sign_in.refresh_refused(ISSUED, &refused).await.unwrap();
    assert_eq!(again.token.expose(), "access-secret-2");
    assert_eq!(refreshes(&mock), 1);
}

#[tokio::test]
async fn a_cancelled_caller_does_not_lose_the_rotated_token() {
    let (mock, _dir, sign_in) = signed_in(0).await;
    mock.state().hold_refresh = Duration::from_millis(300);
    let waited =
        tokio::time::timeout(Duration::from_millis(100), sign_in.access_token(ISSUED)).await;
    assert!(waited.is_err(), "the caller gave up mid-refresh");
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(stored(&sign_in)["tokens"]["refresh"], "refresh-secret-2");
}

#[tokio::test]
async fn two_handles_on_one_file_spend_a_refresh_token_once() {
    let (mock, dir, first) = signed_in(0).await;
    let second = mock.sign_in(dir.path());
    mock.state().hold_refresh = Duration::from_millis(500);
    let (a, b) = tokio::join!(first.access_token(ISSUED), second.access_token(ISSUED));
    assert_eq!(a.unwrap().token.expose(), "access-secret-2");
    assert_eq!(b.unwrap().token.expose(), "access-secret-2");
    assert_eq!(refreshes(&mock), 1);
}

/// Where the child of the next test finds the parent's mock and files.
const CHILD_URL_ENV: &str = "HRDR_TEST_CHATGPT_MOCK_URL";
const CHILD_DIR_ENV: &str = "HRDR_TEST_CHATGPT_DIR";

#[tokio::test]
async fn two_processes_spend_a_refresh_token_once() {
    const NAME: &str = "chatgpt_sign_in::tests::access::two_processes_spend_a_refresh_token_once";
    if let Some(url) = std::env::var_os(CHILD_URL_ENV) {
        let dir = std::path::PathBuf::from(std::env::var_os(CHILD_DIR_ENV).unwrap());
        let sign_in = sign_in_at(url.to_str().unwrap(), &dir);
        let access = sign_in.access_token(ISSUED).await.unwrap();
        assert_eq!(access.token.expose(), "access-secret-2");
        return;
    }
    let (mock, dir, _sign_in) = signed_in(0).await;
    // Without the lock, the second process sends its own refresh while the
    // first one's is held.
    mock.state().hold_refresh = Duration::from_secs(2);
    let child = || {
        tokio::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture"])
            .env(CHILD_URL_ENV, &mock.base)
            .env(CHILD_DIR_ENV, dir.path())
            .output()
    };
    let (a, b) = tokio::join!(child(), child());
    for output in [a.unwrap(), b.unwrap()] {
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{stdout}");
        assert!(stdout.contains("1 passed"), "{stdout}");
    }
    assert_eq!(refreshes(&mock), 1);
}

#[tokio::test]
async fn a_held_lock_is_waited_for_only_so_long() {
    let (mock, _dir, mut sign_in) = signed_in(0).await;
    let _held = super::super::lock::acquire(&sign_in.credentials, Duration::from_secs(1))
        .await
        .unwrap();
    sign_in.lock_timeout = Duration::from_millis(200);
    let error = sign_in.access_token(ISSUED).await.unwrap_err();
    assert!(error.to_string().contains("has held"), "{error}");
    assert_eq!(refreshes(&mock), 0);
}

#[tokio::test]
async fn a_rotated_token_that_cannot_be_saved_is_reported_and_kept() {
    let (mock, _dir, sign_in) = signed_in(0).await;
    let path = sign_in.credentials.clone();
    let original = std::fs::read(&path).unwrap();
    // While the request is out, the file becomes something nothing can replace.
    let blocked = path.clone();
    mock.state().on_token = Some(Box::new(move || {
        std::fs::remove_file(&blocked).unwrap();
        std::fs::create_dir_all(blocked.join("in-the-way")).unwrap();
    }));
    let error = sign_in.access_token(ISSUED).await.unwrap_err();
    assert!(matches!(error, AccessError::NotSaved(_)), "{error:?}");
    assert!(error.to_string().contains("could NOT be saved"), "{error}");
    assert!(
        !format!("{error} {error:?}").contains("secret"),
        "{error:?}"
    );

    std::fs::remove_dir(path.join("in-the-way")).unwrap();
    std::fs::remove_dir(&path).unwrap();
    std::fs::write(&path, original).unwrap();
    let access = sign_in.access_token(ISSUED).await.unwrap();
    assert_eq!(access.token.expose(), "access-secret-2");
    assert_eq!(stored(&sign_in)["tokens"]["refresh"], "refresh-secret-2");
    assert_eq!(
        refreshes(&mock),
        1,
        "the held token needed no second refresh"
    );
}
