//! The whole browser sign-in, the welcome notice and quitting mid sign-out.

use super::*;

#[tokio::test]
async fn a_browser_sign_in_opens_a_second_page_when_the_first_code_is_refused() {
    let mock = Arc::new(Mock::start().await);
    let dir = tempfile::tempdir().unwrap();
    let sign_in = mock.sign_in(dir.path());
    mock.state()
        .token_replies
        .push_back((400, json!({"error": "invalid_grant"})));
    let mut pages = Vec::new();
    let browser = Arc::clone(&mock);
    let account = sign_in
        .sign_in_in_browser(SignInTarget::New, |authorize, printable| {
            let url = authorize.expose().to_string();
            pages.push(printable.to_string());
            browser.state().nonce = param(&url, "nonce").unwrap();
            let callback = callback_url(&url, REGISTERED);
            tokio::spawn(async move { get(&callback).await });
        })
        .await
        .unwrap();
    assert!(account.active);
    assert_eq!(pages.len(), 2, "the retry needs a page of its own");
    assert_ne!(pages[0], pages[1]);
}

#[tokio::test]
async fn the_plan_notice_is_owed_once() {
    let mock = Mock::start().await;
    let dir = tempfile::tempdir().unwrap();
    let sign_in = mock.sign_in(dir.path());
    register(&mock, &sign_in).await;
    assert!(sign_in.take_plan_notice().await.unwrap());
    // Another handle, as a later run has.
    assert!(!mock.sign_in(dir.path()).take_plan_notice().await.unwrap());
    // And another sign-in does not bring it back.
    let pending = sign_in.begin(SignInTarget::Saved(ISSUED)).unwrap();
    answer(&mock, pending, &[("code", "c2")]).await.unwrap();
    assert!(!sign_in.take_plan_notice().await.unwrap());
}

#[tokio::test]
async fn a_sign_out_outlives_its_caller_and_quitting_waits_for_it() {
    let mock = Mock::start().await;
    let dir = tempfile::tempdir().unwrap();
    let sign_in = mock.sign_in(dir.path());
    register(&mock, &sign_in).await;
    let hold = Duration::from_secs(1);
    mock.state().hold_revoke = hold;
    let revoking = async {
        while mock.requests_to("/revoke").is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::select! {
        outcome = sign_in.sign_out(ISSUED) => panic!("ended early: {outcome:?}"),
        () = revoking => {}
    }
    let started = std::time::Instant::now();
    sign_in.wait_for_refreshes().await;
    assert!(
        started.elapsed() > hold / 2,
        "the wait ended with the revocation still held"
    );
}
