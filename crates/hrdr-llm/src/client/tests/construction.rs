//! Building the client, and what its HTTP layer refuses to follow.

use super::*;

/// The fallible constructor succeeds for a normal base URL — same happy
/// path as `new`, without the panic-on-TLS-failure.
#[test]
fn try_new_succeeds_with_a_normal_base_url() {
    assert!(Client::try_new("https://api.openai.com/v1", None, "gpt-5.6").is_ok());
}

#[test]
fn set_timeout_none_disables_connect_timeout() {
    let mut client = Client::new("https://api.openai.com/v1", None, "gpt-5.6");
    assert_eq!(client.connect_timeout, None);
    client.set_timeout(Some(std::time::Duration::from_secs(17)));
    assert_eq!(
        client.connect_timeout,
        Some(std::time::Duration::from_secs(17))
    );
    client.set_timeout(None);
    assert_eq!(client.connect_timeout, None);
}

/// A `307` pointing at another host must NOT be followed: the replay would
/// carry the `x-api-key`/`api-key`/Bearer headers verbatim to a host the
/// user never authorized (reqwest strips only Authorization/Cookie on a
/// cross-host hop). The client returns the redirect as an error and the
/// second listener never sees a request.
#[tokio::test]
async fn client_does_not_follow_a_redirect_to_another_host() {
    use tokio::io::{
        AsyncReadExt,
        AsyncWriteExt,
    };
    use tokio::net::TcpListener;

    // The target the redirect would point at; records whether it was hit.
    let target = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target_addr = target.local_addr().unwrap();
    let hit = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let hit_clone = hit.clone();
    tokio::spawn(async move {
        if target.accept().await.is_ok() {
            hit_clone.store(true, std::sync::atomic::Ordering::SeqCst)
        }
    });

    // The origin: answers every request with 307 → target.
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin_addr = origin.local_addr().unwrap();
    tokio::spawn(async move {
        let Ok((mut stream, _)) = origin.accept().await else {
            return;
        };
        let mut buf = [0u8; 4096];
        let _ = stream.read(&mut buf).await;
        let resp = format!(
            "HTTP/1.1 307 Temporary Redirect\r\nlocation: http://{target_addr}/v1/models\r\ncontent-length: 0\r\n\r\n"
        );
        let _ = stream.write_all(resp.as_bytes()).await;
    });

    let client = Client::try_new(
        format!("http://{origin_addr}/v1"),
        Some("sekrit-key".into()),
        "m",
    )
    .expect("client");
    let err = client.list_models().await.unwrap_err();
    assert!(
        err.to_string().to_lowercase().contains("redirect"),
        "the redirect surfaces as an error, not a silent follow: {err}"
    );
    assert!(
        !hit.load(std::sync::atomic::Ordering::SeqCst),
        "the 307 target must never receive the key-bearing request"
    );
}
