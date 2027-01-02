//! What the notice for an MCP server that did not connect says.

use std::collections::HashMap;
use std::io::Read;
use std::io::Write;
use std::net::TcpListener;

use super::*;
use crate::McpServerConfig;

const PASSWORD: &str = "pw-7f3a9c";
const QUERY: &str = "qk-51b8e2";
const HEADER: &str = "hd-c04d17";
const PATH: &str = "fake0path0token0a1b2c3d4";

/// The notice for one server at `url`, sent an `Authorization` header.
async fn notice(url: String, transport: Option<&str>) -> String {
    let dir = tempfile::tempdir().expect("a directory");
    let mut agent = Agent::new(AgentConfig {
        cwd: dir.path().to_path_buf(),
        mcp: vec![McpServerConfig {
            name: "remote".to_string(),
            command: None,
            args: Vec::new(),
            env: HashMap::new(),
            url: Some(url),
            transport: transport.map(str::to_string),
            headers: HashMap::from([("Authorization".to_string(), format!("Bearer {HEADER}"))]),
            disabled: false,
        }],
        ..Default::default()
    })
    .expect("an agent");
    let notices = agent.connect_mcp().await;
    assert_eq!(notices.len(), 1, "{notices:?}");
    notices.into_iter().next().expect("one notice")
}

fn assert_no_credential(notice: &str) {
    for secret in [PASSWORD, QUERY, HEADER, PATH] {
        assert!(!notice.contains(secret), "{secret} in: {notice}");
    }
}

#[tokio::test]
async fn an_unreachable_server_is_reported_with_its_cause_and_no_credential() {
    // Bound and dropped, so that nothing listens on the port.
    let addr = TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .expect("a free port");
    // A host that is written differently once the URL is parsed.
    let url = format!(
        "http://me:{PASSWORD}@LOCALHOST:{}/s/{PATH}/mcp?key={QUERY}",
        addr.port()
    );
    for transport in [None, Some("sse")] {
        let notice = notice(url.clone(), transport).await;
        assert!(notice.contains("tcp connect error"), "{notice}");
        assert_no_credential(&notice);
    }
}

#[tokio::test]
async fn a_url_that_does_not_parse_is_not_quoted() {
    let url = format!("http://me:{PASSWORD}@[broken/mcp?key={QUERY}");
    let notice = notice(url, Some("sse")).await;
    assert!(notice.contains("bad MCP url"), "{notice}");
    assert_no_credential(&notice);
}

#[tokio::test]
async fn a_server_that_echoes_its_credentials_does_not_get_them_shown() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("address");
    std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().expect("accept");
        let mut request = [0; 4096];
        assert!(socket.read(&mut request).expect("read") > 0);
        let body = format!("refused {HEADER} for /mcp?key={QUERY}, password {PASSWORD}");
        write!(
            socket,
            "HTTP/1.1 500 Internal Server Error\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n{body}",
            body.len()
        )
        .expect("write");
    });
    let url = format!("http://me:{PASSWORD}@{addr}/mcp?key={QUERY}");
    let notice = notice(url, None).await;
    assert!(notice.contains("HTTP 500"), "{notice}");
    assert_no_credential(&notice);
}

#[tokio::test]
async fn a_not_found_reply_does_not_get_the_path_shown() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("address");
    std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().expect("accept");
        let mut request = [0; 4096];
        assert!(socket.read(&mut request).expect("read") > 0);
        let body = format!("Cannot POST /s/{PATH}/mcp");
        write!(
            socket,
            "HTTP/1.1 404 Not Found\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n{body}",
            body.len()
        )
        .expect("write");
    });
    let notice = notice(format!("http://{addr}/s/{PATH}/mcp"), None).await;
    assert!(notice.contains("HTTP 404"), "{notice}");
    assert_no_credential(&notice);
}

#[tokio::test]
async fn a_refused_sse_stream_is_reported_without_a_credential() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("address");
    std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().expect("accept");
        let mut request = [0; 4096];
        assert!(socket.read(&mut request).expect("read") > 0);
        write!(
            socket,
            "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
        .expect("write");
    });
    let url = format!("http://{addr}/s/{PATH}/sse?key={QUERY}");
    let notice = notice(url, Some("sse")).await;
    assert!(notice.contains("401"), "{notice}");
    assert_no_credential(&notice);
}
