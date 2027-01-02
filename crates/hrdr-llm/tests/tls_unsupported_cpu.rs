//! What a processor graviola cannot run on gets. A binary of its own, because
//! the provider is installed once for the whole process.

// Sandboxes `$HOME` before any test runs; see `src/lib.rs`.
extern crate hrdr_test_support;

use std::sync::Once;
use std::time::Duration;

use hrdr_llm::Backend;
use hrdr_llm::ChatMessage;
use hrdr_llm::Client;
use hrdr_llm::StreamTimeouts;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;

/// Once for both tests, which share a process under `cargo test`.
fn refusing_processor() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        hrdr_llm::crypto_provider(&["avx2"], true)
            .install_default()
            .expect("nothing installed a provider before this test");
    });
}

#[tokio::test]
async fn a_model_request_on_an_unsupported_processor_fails_for_good() {
    refusing_processor();
    // Never accepted: the refusal comes before a byte is sent.
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let url = format!("https://{}/v1", listener.local_addr().expect("address"));
    let messages = [ChatMessage::user("hi")];
    let limit = Duration::from_secs(10);

    for backend in [Backend::OpenAi, Backend::Anthropic, Backend::Responses] {
        let mut client = Client::new(url.clone(), Some("k".to_string()), "test-model");
        client.set_backend_for_test(backend);
        client.set_stream_timeouts(StreamTimeouts {
            ttfb: Some(limit),
            idle: None,
        });
        let error = match client.chat_stream(&messages, &[]).await {
            Ok(_) => panic!("{backend:?}: https must be refused"),
            Err(error) => error,
        };
        assert!(!hrdr_llm::is_transient(&error), "{backend:?}: {error:#}");
        let shown = error.to_string();
        assert!(shown.contains("lacks: avx2"), "{backend:?}: {shown}");
    }

    let client = Client::new(url, None, "test-model");
    let error = tokio::time::timeout(limit, client.list_models())
        .await
        .expect("refused at once")
        .expect_err("https must be refused");
    assert!(!hrdr_llm::is_transient(&error), "{error:#}");
    let shown = error.to_string();
    assert!(shown.contains("lacks: avx2"), "{shown}");
}

#[tokio::test]
async fn an_unsupported_processor_speaks_http_and_refuses_https() {
    refusing_processor();
    let client = hrdr_llm::client_builder()
        .no_proxy()
        // A handshake that got past the refusal would wait for this server
        // for ever.
        .timeout(Duration::from_secs(10))
        .build()
        .expect("client");
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("address");
    let server = tokio::spawn(async move {
        let (mut plain, _) = listener.accept().await.expect("accept");
        let mut request = [0; 1024];
        assert!(plain.read(&mut request).await.expect("read") > 0);
        plain
            .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
            .await
            .expect("write");
        let (mut secure, _) = listener.accept().await.expect("accept");
        let mut sent = Vec::new();
        secure.read_to_end(&mut sent).await.expect("read");
        sent
    });

    let response = client
        .get(format!("http://{addr}/"))
        .send()
        .await
        .expect("plain http");
    assert_eq!(response.status(), 204);

    let error = client
        .get(format!("https://{addr}/"))
        .send()
        .await
        .expect_err("https must be refused");
    let chain = format!("{:#}", anyhow::Error::new(error));
    assert!(chain.contains("lacks: avx2"), "{chain}");
    assert!(server.await.expect("server").is_empty(), "nothing was sent");
}
