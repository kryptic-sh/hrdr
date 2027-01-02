//! What a processor graviola cannot run on gets. A binary of its own, because
//! the provider is installed once for the whole process.

// Sandboxes `$HOME` before any test runs; see `src/lib.rs`.
extern crate hrdr_test_support;

use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;

#[tokio::test]
async fn an_unsupported_processor_speaks_http_and_refuses_https() {
    hrdr_llm::crypto_provider(&["avx2"])
        .install_default()
        .expect("nothing installed a provider before this test");
    let client = hrdr_llm::client_builder()
        .no_proxy()
        // A handshake that got past the refusal would wait for this server
        // for ever.
        .timeout(std::time::Duration::from_secs(10))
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
