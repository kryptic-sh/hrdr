//! Refresh: when, once, and what a failure keeps.

use serde_json::json;

use super::super::http::TokenError;
use super::super::{
    http,
    lock,
    store,
};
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
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while stored(&sign_in)["tokens"]["refresh"] != "refresh-secret-2" {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the rotated token was never saved"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn waiting_for_refreshes_outlasts_one_whose_caller_left() {
    let (mock, dir, sign_in) = signed_in(0).await;
    // Nothing under way: no wait.
    sign_in.wait_for_refreshes().await;
    mock.state().hold_refresh = Duration::from_millis(300);
    let waited =
        tokio::time::timeout(Duration::from_millis(50), sign_in.access_token(ISSUED)).await;
    assert!(waited.is_err(), "the caller gave up mid-refresh");
    // Any handle on the same file sees it.
    mock.sign_in(dir.path()).wait_for_refreshes().await;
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

#[tokio::test]
async fn a_token_that_still_works_is_not_held_up_by_a_held_lock() {
    let (mock, _dir, mut sign_in) = signed_in(100).await;
    let _held = super::super::lock::acquire(&sign_in.credentials, Duration::from_secs(1))
        .await
        .unwrap();
    sign_in.early_refresh_timeout = Duration::from_millis(200);
    let started = std::time::Instant::now();
    let access = sign_in.access_token(ISSUED).await.unwrap();
    assert_eq!(access.token.expose(), "access-secret-1");
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(refreshes(&mock), 0);
}

#[tokio::test]
async fn a_stalled_early_refresh_costs_parallel_callers_one_short_wait() {
    let (mock, _dir, mut sign_in) = signed_in(100).await;
    // Longer than any caller may wait; the mock releases it after this.
    mock.state().hold_refresh = Duration::from_secs(4);
    sign_in.early_refresh_timeout = Duration::from_millis(300);
    let call = || sign_in.access_token(ISSUED);
    let started = std::time::Instant::now();
    let all = tokio::join!(call(), call(), call(), call(), call(), call());
    for access in [all.0, all.1, all.2, all.3, all.4, all.5] {
        assert_eq!(access.unwrap().token.expose(), "access-secret-1");
    }
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );
    // The one request carries on and its result is kept.
    sign_in.wait_for_refreshes().await;
    assert_eq!(refreshes(&mock), 1);
    assert_eq!(stored(&sign_in)["tokens"]["refresh"], "refresh-secret-2");
}

#[tokio::test]
async fn a_failed_early_refresh_is_not_repeated_at_once() {
    let (mock, _dir, mut sign_in) = signed_in(100).await;
    sign_in.early_refresh_retry_delay = Duration::from_secs(1);
    let down = (503, json!({"error": "temporarily_unavailable"}));
    mock.state().token_replies.push_back(down);
    for _ in 0..3 {
        sign_in.access_token(ISSUED).await.unwrap();
    }
    assert_eq!(refreshes(&mock), 1);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let access = sign_in.access_token(ISSUED).await.unwrap();
    assert_eq!(access.token.expose(), "access-secret-2");
    assert_eq!(refreshes(&mock), 2);
}

/// Refresh with a `401`, with the file blocked so the replacement cannot be
/// saved, then restore it. Gives what the file held.
async fn leave_a_token_unsaved(mock: &Mock, sign_in: &ChatGptSignIn) -> Vec<u8> {
    let access = sign_in.access_token(ISSUED).await.unwrap();
    let path = sign_in.credentials.clone();
    let original = std::fs::read(&path).unwrap();
    let blocked = path.clone();
    mock.state().on_token = Some(Box::new(move || {
        std::fs::remove_file(&blocked).unwrap();
        std::fs::create_dir_all(blocked.join("in-the-way")).unwrap();
    }));
    let error = sign_in.refresh_refused(ISSUED, &access.token).await;
    assert!(matches!(error, Err(AccessError::NotSaved(_))), "{error:?}");
    std::fs::remove_dir(path.join("in-the-way")).unwrap();
    std::fs::remove_dir(&path).unwrap();
    std::fs::write(&path, &original).unwrap();
    original
}

#[tokio::test]
async fn a_held_token_is_saved_even_while_the_stored_one_is_fresh() {
    let (mock, _dir, sign_in) = signed_in(3600).await;
    leave_a_token_unsaved(&mock, &sign_in).await;
    let access = sign_in.access_token(ISSUED).await.unwrap();
    assert_eq!(access.token.expose(), "access-secret-2");
    assert_eq!(stored(&sign_in)["tokens"]["refresh"], "refresh-secret-2");
}

#[tokio::test]
async fn a_held_token_is_dropped_when_the_file_has_moved_on() {
    let (mock, _dir, sign_in) = signed_in(3600).await;
    let original = leave_a_token_unsaved(&mock, &sign_in).await;
    // Another process signs in again meanwhile.
    let newer = String::from_utf8(original)
        .unwrap()
        .replace("access-secret-1", "access-of-another")
        .replace("refresh-secret-1", "refresh-of-another");
    std::fs::write(&sign_in.credentials, newer).unwrap();
    let access = sign_in.access_token(ISSUED).await.unwrap();
    assert_eq!(access.token.expose(), "access-of-another");
    assert_eq!(stored(&sign_in)["tokens"]["refresh"], "refresh-of-another");
}

#[tokio::test]
async fn a_token_request_follows_no_redirect() {
    let (mock, _dir, sign_in) = signed_in(0).await;
    let elsewhere = Mock::start().await;
    mock.state().redirect_to = Some(elsewhere.base.clone());
    let error = sign_in.access_token(ISSUED).await.unwrap_err();
    assert!(error.to_string().contains("HTTP 307"), "{error}");
    assert!(elsewhere.requests_to("/token").is_empty());
}

#[tokio::test]
async fn a_network_failure_says_what_caused_it() {
    let (_mock, _dir, mut sign_in) = signed_in(0).await;
    sign_in.endpoints.token = "http://127.0.0.1:1/token".into();
    let error = sign_in.access_token(ISSUED).await.unwrap_err().to_string();
    assert!(error.contains("refused"), "{error}");
}

#[tokio::test]
async fn a_caller_dropped_while_queueing_for_the_lock_sends_nothing() {
    let (mock, _dir, sign_in) = signed_in(0).await;
    let lock = || super::super::lock::acquire(&sign_in.credentials, Duration::from_secs(1));
    let held = lock().await.unwrap();
    let waited =
        tokio::time::timeout(Duration::from_millis(100), sign_in.access_token(ISSUED)).await;
    assert!(waited.is_err(), "the caller gave up while queueing");
    drop(held);
    // Long enough for a task left behind to take the lock and send.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(refreshes(&mock), 0);
    lock().await.unwrap();
}

#[tokio::test]
async fn dropped_callers_leave_one_request_to_wait_for() {
    let (mock, _dir, sign_in) = signed_in(0).await;
    mock.state().hold_refresh = Duration::from_millis(500);
    for _ in 0..6 {
        let down = (503, json!({"error": "temporarily_unavailable"}));
        mock.state().token_replies.push_back(down);
    }
    let call = || tokio::time::timeout(Duration::from_millis(100), sign_in.access_token(ISSUED));
    let all = tokio::join!(call(), call(), call(), call(), call(), call());
    for waited in [all.0, all.1, all.2, all.3, all.4, all.5] {
        assert!(waited.is_err(), "every caller gave up");
    }
    sign_in.wait_for_refreshes().await;
    assert_eq!(refreshes(&mock), 1);
}

/// Make the stored token expire about a second from now, giving that time.
/// Written just before the call under test, so that signing in does not eat
/// into it.
fn expire_soon(sign_in: &ChatGptSignIn) -> u64 {
    let mut file = store::load(&sign_in.credentials).unwrap();
    let tokens = file.accounts.get_mut(ISSUED).unwrap().tokens.as_mut();
    let expires_at_ms = crate::unix_millis() + 1000;
    tokens.unwrap().expires_at_ms = expires_at_ms;
    store::save(&sign_in.credentials, &file).unwrap();
    expires_at_ms
}

#[tokio::test]
async fn a_token_that_expires_while_its_early_refresh_runs_is_not_returned() {
    let (mock, _dir, mut sign_in) = signed_in(100).await;
    mock.state().hold_refresh = Duration::from_millis(2500);
    sign_in.early_refresh_timeout = Duration::from_millis(1500);
    let expires_at_ms = expire_soon(&sign_in);
    assert!(
        crate::unix_millis() < expires_at_ms,
        "too slow to test this"
    );
    let access = sign_in.access_token(ISSUED).await.unwrap();
    assert_eq!(access.token.expose(), "access-secret-2");
}

#[tokio::test]
async fn a_failure_after_the_token_expired_is_returned() {
    let (mock, _dir, mut sign_in) = signed_in(100).await;
    mock.state().hold_refresh = Duration::from_millis(1500);
    sign_in.early_refresh_timeout = Duration::from_secs(10);
    let down = (503, json!({"error": "temporarily_unavailable"}));
    mock.state().token_replies.push_back(down);
    let expires_at_ms = expire_soon(&sign_in);
    assert!(
        crate::unix_millis() < expires_at_ms,
        "too slow to test this"
    );
    let outcome = sign_in.access_token(ISSUED).await;
    assert!(
        matches!(outcome, Err(AccessError::Failed(_))),
        "{outcome:?}"
    );
}

#[tokio::test]
async fn a_token_that_expires_while_queueing_waits_for_the_lock() {
    let (mock, _dir, mut sign_in) = signed_in(100).await;
    sign_in.early_refresh_timeout = Duration::from_millis(1500);
    let held = super::super::lock::acquire(&sign_in.credentials, Duration::from_secs(1))
        .await
        .unwrap();
    let expires_at_ms = expire_soon(&sign_in);
    // Another process refreshes, and lets go well after the early timeout.
    let other = async {
        tokio::time::sleep(Duration::from_millis(2500)).await;
        let mut file = store::load(&sign_in.credentials).unwrap();
        let tokens = file.accounts.get_mut(ISSUED).unwrap().tokens.as_mut();
        let tokens = tokens.unwrap();
        tokens.access = "access-of-another".to_string().into();
        tokens.expires_at_ms = crate::unix_millis() + 3_600_000;
        store::save(&sign_in.credentials, &file).unwrap();
        drop(held);
    };
    assert!(
        crate::unix_millis() < expires_at_ms,
        "too slow to test this"
    );
    let (access, ()) = tokio::join!(sign_in.access_token(ISSUED), other);
    assert_eq!(access.unwrap().token.expose(), "access-of-another");
    assert_eq!(refreshes(&mock), 0);
}

#[tokio::test]
async fn an_early_refresh_that_fails_at_once_leaves_the_working_token() {
    let (mock, _dir, sign_in) = signed_in(100).await;
    // The lock file cannot be opened.
    let lock = hrdr_llm::sibling_with_suffix(&sign_in.credentials, ".flock");
    std::fs::remove_file(&lock).unwrap();
    std::fs::create_dir(&lock).unwrap();
    let access = sign_in.access_token(ISSUED).await.unwrap();
    assert_eq!(access.token.expose(), "access-secret-1");
    assert_eq!(refreshes(&mock), 0);
}

#[test]
fn only_a_passing_token_failure_is_worth_another_try() {
    let failed = |e: TokenError| AccessError::Failed(e.into());
    let refused = |status| {
        failed(TokenError::Refused {
            status,
            code: None,
            request_id: None,
        })
    };
    assert_eq!(refused(429).passing(), Some(Some(429)));
    assert_eq!(refused(503).passing(), Some(Some(503)));
    assert_eq!(refused(400).passing(), None);
    let unanswered = failed(TokenError::Failed(anyhow::anyhow!("no route")));
    assert_eq!(unanswered.passing(), Some(None));
    assert_eq!(AccessError::SignInAgain.passing(), None);
    let unsaved = AccessError::NotSaved(anyhow::anyhow!("timed out"));
    assert_eq!(unsaved.passing(), None);
}

#[tokio::test]
async fn a_held_lock_is_a_passing_failure() {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("chatgpt-auth.json");
    let _held = lock::acquire(&store, Duration::ZERO).await.unwrap();
    let error = lock::acquire(&store, Duration::ZERO)
        .await
        .expect_err("the lock is held");
    assert_eq!(AccessError::from(error).passing(), Some(None));
}

/// The TUI's main session has only the failure's text to decide a retry by.
#[tokio::test]
async fn the_text_of_a_passing_token_failure_is_retried_and_a_final_one_is_not() {
    let classed = |error: AccessError| {
        let message = format!("{:#}", crate::chatgpt_plan::request_error(error));
        let failure = crate::TurnFailure::from_seam(crate::FailureKind::Provider, &message, false);
        (failure, message)
    };
    let mock = Mock::start().await;
    mock.state().token_replies.push_back((503, json!({})));
    let url = format!("{}/token", mock.base);
    let Err(busy) = http::token_grant(&url, &[]).await else {
        panic!("a 503 is refused");
    };
    // Nothing listens on port 1.
    let Err(unreachable) = http::token_grant("http://127.0.0.1:1/token", &[]).await else {
        panic!("nothing answers");
    };
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("chatgpt-auth.json");
    let _held = lock::acquire(&store, Duration::ZERO).await.unwrap();
    let locked = lock::acquire(&store, Duration::ZERO)
        .await
        .expect_err("the lock is held");

    for error in [
        AccessError::Failed(busy.into()),
        AccessError::Failed(unreachable.into()),
        AccessError::from(locked),
    ] {
        let (failure, message) = classed(error);
        assert_eq!(failure, crate::TurnFailure::Provider, "{message}");
    }
    let refused = TokenError::Refused {
        status: 400,
        code: Some("invalid_client".to_string()),
        request_id: None,
    };
    for error in [
        AccessError::SignInAgain,
        AccessError::NotSaved(anyhow::anyhow!("writing the file: Permission denied")),
        AccessError::Failed(refused.into()),
    ] {
        let (failure, message) = classed(error);
        assert_eq!(failure, crate::TurnFailure::Other, "{message}");
    }
}
