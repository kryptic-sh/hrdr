//! Sign-out: what is revoked and what stays.

use super::*;

async fn signed_in() -> (Mock, tempfile::TempDir, ChatGptSignIn) {
    let mock = Mock::start().await;
    let dir = tempfile::tempdir().unwrap();
    let sign_in = mock.sign_in(dir.path());
    register(&mock, &sign_in).await;
    (mock, dir, sign_in)
}

fn assert_cleared(sign_in: &ChatGptSignIn) {
    let text = std::fs::read_to_string(&sign_in.credentials).unwrap();
    assert!(!text.contains("secret"), "a token is left");
    let file: Value = serde_json::from_str(&text).unwrap();
    assert!(file["accounts"][ISSUED]["tokens"].is_null());
    assert!(file["accounts"][ISSUED]["id_token"].is_null());
    let accounts = sign_in.accounts().unwrap();
    assert_eq!(accounts[0].client_id, ISSUED);
    assert_eq!(accounts[0].status, AccountStatus::SignedOut);
}

#[tokio::test]
async fn sign_out_revokes_the_refresh_token_and_keeps_the_ids() {
    let (mock, _dir, sign_in) = signed_in().await;
    let host = std::fs::read(&sign_in.host_id).unwrap();
    assert_eq!(sign_in.sign_out(ISSUED).await.unwrap(), SignOut::Revoked);
    let form = mock.requests_to("/revoke").remove(0);
    assert_eq!(form["token"], "refresh-secret-1");
    assert_eq!(form["token_type_hint"], "refresh_token");
    assert_eq!(form["client_id"], ISSUED);
    assert_cleared(&sign_in);
    assert_eq!(std::fs::read(&sign_in.host_id).unwrap(), host);
    assert!(matches!(
        sign_in.access_token(ISSUED).await,
        Err(AccessError::SignInAgain)
    ));
    // Signing in again reuses the id, with no hint from the ended session.
    let pending = sign_in.begin(SignInTarget::Saved(ISSUED)).unwrap();
    let url = pending.authorize_url().expose();
    assert_eq!(param(url, "id_token_hint"), None);
    assert_eq!(param(url, "client_id").unwrap(), ISSUED);
    assert_eq!(
        sign_in.sign_out(ISSUED).await.unwrap(),
        SignOut::NothingToRevoke
    );
}

#[tokio::test]
async fn an_unconfirmed_revocation_still_signs_out_locally() {
    for (status, attempts) in [(500, 3), (400, 1)] {
        let (mock, _dir, sign_in) = signed_in().await;
        mock.state().revoke_status = status;
        let outcome = sign_in.sign_out(ISSUED).await.unwrap();
        assert!(matches!(outcome, SignOut::NotConfirmed(_)), "{outcome:?}");
        assert_eq!(mock.requests_to("/revoke").len(), attempts, "{status}");
        assert_cleared(&sign_in);
    }
}

#[tokio::test]
async fn the_refresh_token_only_goes_to_the_issuers_origin() {
    let other = Mock::start().await;
    let (mock, _dir, sign_in) = signed_in().await;
    mock.state().revocation_endpoint = Some(format!("{}/revoke", other.base));
    let outcome = sign_in.sign_out(ISSUED).await.unwrap();
    assert!(
        matches!(&outcome, SignOut::NotConfirmed(why) if why.contains("origin")),
        "{outcome:?}"
    );
    assert!(other.requests_to("/revoke").is_empty());
    assert_cleared(&sign_in);
}

#[tokio::test]
async fn sign_out_revokes_a_rotated_token_that_was_not_yet_saved() {
    let (mock, _dir, sign_in) = signed_in().await;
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
    std::fs::write(&path, original).unwrap();

    assert_eq!(sign_in.sign_out(ISSUED).await.unwrap(), SignOut::Revoked);
    assert_eq!(mock.requests_to("/revoke")[0]["token"], "refresh-secret-2");
    assert_cleared(&sign_in);
}

#[tokio::test]
async fn nothing_waits_on_a_revocation_in_flight() {
    let (mock, _dir, mut sign_in) = signed_in().await;
    mock.state().hold_revoke = Duration::from_secs(2);
    sign_in.lock_timeout = Duration::from_millis(500);
    let other = async {
        while mock.requests_to("/revoke").is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        sign_in.set_active(ISSUED).await
    };
    let (outcome, other) = tokio::join!(sign_in.sign_out(ISSUED), other);
    assert_eq!(outcome.unwrap(), SignOut::Revoked);
    other.unwrap();
}

#[tokio::test]
async fn a_revocation_is_given_up_after_its_limit() {
    let (mock, _dir, mut sign_in) = signed_in().await;
    mock.state().hold_revoke = Duration::from_secs(20);
    sign_in.revoke_timeout = Duration::from_millis(300);
    let started = std::time::Instant::now();
    let outcome = sign_in.sign_out(ISSUED).await.unwrap();
    assert!(
        matches!(&outcome, SignOut::NotConfirmed(why) if why.contains("too long")),
        "{outcome:?}"
    );
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_cleared(&sign_in);
}

#[tokio::test]
async fn a_revocation_follows_no_redirect() {
    let (mock, _dir, sign_in) = signed_in().await;
    let elsewhere = Mock::start().await;
    mock.state().redirect_to = Some(elsewhere.base.clone());
    let outcome = sign_in.sign_out(ISSUED).await.unwrap();
    assert!(matches!(outcome, SignOut::NotConfirmed(_)), "{outcome:?}");
    assert!(elsewhere.requests_to("/revoke").is_empty());
}

#[tokio::test]
async fn a_discovery_document_for_another_issuer_is_not_used() {
    let (mock, _dir, sign_in) = signed_in().await;
    mock.state().discovery_issuer = Some("https://other.example".into());
    let outcome = sign_in.sign_out(ISSUED).await.unwrap();
    assert!(
        matches!(&outcome, SignOut::NotConfirmed(why) if why.contains("another issuer")),
        "{outcome:?}"
    );
    assert!(mock.requests_to("/revoke").is_empty());
}

#[tokio::test]
async fn an_unreachable_revocation_says_what_caused_it() {
    let (mock, _dir, sign_in) = signed_in().await;
    // Same origin rule: the issuer moves with the endpoint.
    let mut offline = sign_in.clone();
    offline.endpoints.issuer = "http://127.0.0.1:1".into();
    mock.state().discovery_issuer = Some(offline.endpoints.issuer.clone());
    mock.state().revocation_endpoint = Some("http://127.0.0.1:1/revoke".into());
    let outcome = offline.sign_out(ISSUED).await.unwrap();
    assert!(
        matches!(&outcome, SignOut::NotConfirmed(why) if why.contains("refused")),
        "{outcome:?}"
    );
}
