//! The display form of an endpoint, and the client's errors, which quote none
//! of the credentials in it.

use super::*;
use crate::capped_read::MAX_DIAGNOSTIC_BYTES;
use crate::{
    ChatErrorKind,
    Client,
    UnsupportedParam,
    is_context_overflow,
    is_transient,
    serve_response,
    unsupported_param,
};

const QUERY: &str = "?key=fake-query-key";
const SECRET: &str = "fake-query-key";

fn client(base_url: String) -> Client {
    Client::new(base_url, None, "test-model")
}

/// An endpoint nothing listens on.
async fn refused() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    format!("http://127.0.0.1:{port}/v1")
}

#[test]
fn the_display_form_drops_userinfo_query_and_fragment() {
    assert_eq!(
        display_endpoint("https://fake-user:fake-pass@host.invalid:8443/v1?key=fake-key#frag"),
        "https://host.invalid:8443/v1"
    );
    assert_eq!(
        display_endpoint("https://fake-token@host.invalid"),
        "https://host.invalid"
    );
}

#[test]
fn an_endpoint_without_credentials_is_shown_as_written() {
    for url in [
        "http://127.0.0.1:8080/v1",
        "https://Host.invalid",
        "localhost:8080/v1",
        "",
    ] {
        assert_eq!(display_endpoint(url), url);
    }
}

#[test]
fn an_unreadable_url_that_may_hold_a_credential_is_not_shown() {
    for url in [
        "fake-user:fake-pass@host.invalid/v1",
        "https://fake-user:fake/pass@host.invalid/v1",
        "host.invalid/v1?key=fake-key",
    ] {
        assert_eq!(display_endpoint(url), UNSHOWN_ENDPOINT, "{url}");
    }
}

#[tokio::test]
async fn a_failed_send_quotes_no_credential_and_is_still_retried() {
    let client = client(format!("{}{QUERY}", refused().await));
    let chat = client.chat_stream(&[], &[]).await.err().expect("refused");
    assert!(is_transient(&chat), "{chat:#}");
    let listing = client.list_models().await.expect_err("refused");
    for error in [chat, listing] {
        let text = format!("{error:#}");
        assert!(text.contains("request failed"), "{text}");
        assert!(!text.contains(SECRET), "{text}");
    }
}

#[tokio::test]
async fn a_refusal_that_echoes_the_url_is_redacted() {
    let body = format!("no route for /v1{QUERY}");
    let url = serve_response("HTTP/1.1 404 Not Found", body.clone()).await;
    let chat = client(format!("{url}{QUERY}"))
        .chat_stream(&[], &[])
        .await
        .err()
        .expect("404");
    let url = serve_response("HTTP/1.1 404 Not Found", body).await;
    let listing = client(format!("{url}{QUERY}"))
        .list_models()
        .await
        .expect_err("404");
    for error in [chat, listing] {
        let typed = error.downcast_ref::<ChatError>().expect("typed");
        assert_eq!(typed.status, Some(404));
        assert!(typed.message.contains("no route for /v1"), "{typed}");
        assert!(!typed.message.contains(SECRET), "{typed}");
    }
}

#[tokio::test]
async fn a_stream_error_that_echoes_the_url_is_redacted() {
    let body = format!(
        "data: {{\"error\":{{\"message\":\"overloaded at /v1{QUERY}\",\"type\":\"overloaded_error\"}}}}\n\n"
    );
    let url = serve_response("HTTP/1.1 200 OK", body).await;
    let mut stream = client(format!("{url}{QUERY}"))
        .chat_stream(&[], &[])
        .await
        .expect("200");
    let error = futures_util::StreamExt::next(&mut stream)
        .await
        .expect("an item")
        .expect_err("error object");
    let typed = error.downcast_ref::<ChatError>().expect("typed");
    assert_eq!(typed.kind, ChatErrorKind::Transient);
    assert!(!typed.message.contains(SECRET), "{typed}");
}

/// The error of a chat request that `status_line` and `body` answer, sent to
/// an endpoint with `userinfo`.
async fn refusal(userinfo: &str, status_line: &'static str, body: &str) -> anyhow::Error {
    let url = serve_response(status_line, body).await;
    client(url.replacen("//", &format!("//{userinfo}@"), 1))
        .chat_stream(&[], &[])
        .await
        .err()
        .expect("refused")
}

#[tokio::test]
async fn redaction_leaves_what_the_error_text_decides() {
    for userinfo in ["token", "token:fake-password"] {
        let overflow = refusal(
            userinfo,
            "HTTP/1.1 400 Bad Request",
            "exceeded model token limit",
        )
        .await;
        assert!(is_context_overflow(&overflow), "{userinfo}: {overflow:#}");
    }
    let rejected = refusal(
        "parameter",
        "HTTP/1.1 400 Bad Request",
        "Unsupported parameter: temperature",
    )
    .await;
    assert_eq!(
        unsupported_param(&rejected),
        Some(UnsupportedParam::Temperature),
        "{rejected:#}"
    );
}

#[test]
fn a_username_beside_a_password_and_a_plain_value_stay_in_the_text() {
    let url = "https://token:fake-password@host.invalid/v1?stream=true";
    let said = "token limit is true for fake-password";
    assert_eq!(
        scrub_text(url, said.to_string()),
        "token limit is true for [redacted]"
    );
}

#[test]
fn every_way_a_server_can_write_a_credential_is_redacted() {
    for (url, said) in [
        // Percent-encoded userinfo, which is decoded before it is sent.
        ("https://u:fake%40pass@h.invalid", "bad password fake@pass"),
        // `base64("fake-token:")`.
        ("https://fake-token@h.invalid", "bad Basic ZmFrZS10b2tlbjo="),
        ("https://h.invalid/?k=fake/key", r#"{"error":"fake\/key"}"#),
        (
            "https://h.invalid/?k=fake/key",
            "next=%2fv1%3fk%3dfake%2fkey",
        ),
        ("https://h.invalid/?fake%2Dbare", "unknown key fake-bare"),
    ] {
        let shown = scrub_text(url, said.to_string());
        assert!(shown.contains("[redacted]"), "{url}: {shown}");
        assert!(!shown.contains("fake"), "{url}: {shown}");
        assert!(!shown.contains("ZmFr"), "{url}: {shown}");
    }
}

#[tokio::test]
async fn a_cut_never_leaves_the_start_of_a_key() {
    // Across the byte the mid-stream message is cut at.
    let filler = "x".repeat(495);
    let body = format!("data: {{\"error\":{{\"message\":\"{filler}{SECRET}\"}}}}\n\n");
    let url = serve_response("HTTP/1.1 200 OK", body).await;
    let mut stream = client(format!("{url}{QUERY}"))
        .chat_stream(&[], &[])
        .await
        .expect("200");
    let streamed = futures_util::StreamExt::next(&mut stream)
        .await
        .expect("an item")
        .expect_err("error object");
    // Across the cap the refusal's body is read up to.
    let filler = "x".repeat(MAX_DIAGNOSTIC_BYTES - 5);
    let url = serve_response("HTTP/1.1 404 Not Found", format!("{filler}{SECRET}")).await;
    let refused = client(format!("{url}{QUERY}"))
        .chat_stream(&[], &[])
        .await
        .err()
        .expect("404");
    for error in [streamed, refused] {
        let text = format!("{error:#}");
        assert!(!text.contains("fake"), "{text}");
    }
}
