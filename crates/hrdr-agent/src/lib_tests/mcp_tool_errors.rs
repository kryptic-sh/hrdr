//! What the model is told when a call to an MCP server fails.

use std::collections::HashMap;
use std::io::Read;
use std::io::Write;
use std::net::TcpListener;
use std::net::TcpStream;
use std::sync::mpsc;

use serde_json::Value;
use serde_json::json;

use super::*;
use crate::McpServerConfig;

// Each as the URL writes it and as a server can decode it.
const USER: &str = "us%40r-9d2e4b";
const USER_DECODED: &str = "us@r-9d2e4b";
const PASSWORD: &str = "p%40ss-w0rd";
const PASSWORD_DECODED: &str = "p@ss-w0rd";
const QUERY: &str = "a%2Bb%2Fcdef";
const QUERY_DECODED: &str = "a+b/cdef";
/// A long path segment, and a short one that only the whole path covers.
const PATH: &str = "fake0path0token0a1b2c3d4";
const SHORT_PATH: &str = "k9x2q";
/// The long segment and the query of the endpoint an SSE server names.
const ENDPOINT_PATH: &str = "fake0endpoint0token0e5f6";
const ENDPOINT_QUERY: &str = "sq-83ad1f";
const HEADER: &str = "hd-c04d17";
/// `us@r-9d2e4b:p@ss-w0rd`, as basic authentication sends it.
const BASIC: &str = "dXNAci05ZDJlNGI6cEBzcy13MHJk";

/// What the server does with the call, after an ordinary handshake.
#[derive(Clone, Copy, PartialEq)]
enum Fault {
    /// Nothing listens any more.
    Unreachable,
    /// The connection closes before the response is whole.
    Dropped,
    /// An error status, with the request in its body.
    Status,
    /// A "not found" reply quoting only the path.
    NotFound,
    /// A redirect, with the request in its body.
    Redirect,
    /// A success status with the request as its body.
    NotJson,
    /// A JSON-RPC error quoting the request.
    RpcError,
    /// The same, after the SSE server has named another message endpoint.
    Renamed,
    /// A tool result marked as an error, quoting the request.
    ToolError,
}

/// One request: its head and body, as received.
fn read_request(socket: &mut TcpStream) -> Option<String> {
    let mut seen = Vec::new();
    let mut buf = [0; 4096];
    loop {
        let text = String::from_utf8_lossy(&seen).into_owned();
        if let Some((head, body)) = text.split_once("\r\n\r\n") {
            let length = head
                .lines()
                .filter_map(|line| line.split_once(':'))
                .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                .and_then(|(_, value)| value.trim().parse().ok())
                .unwrap_or(0);
            if body.len() >= length {
                return Some(text);
            }
        }
        match socket.read(&mut buf) {
            Ok(0) | Err(_) => return None,
            Ok(n) => seen.extend_from_slice(&buf[..n]),
        }
    }
}

fn respond(socket: &mut TcpStream, status: &str, body: &str) {
    let _ = write!(
        socket,
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
}

/// `request`, then parts of it quoted alone, as written and decoded, as a
/// server may.
fn echo(request: &str) -> String {
    // Only the SSE transport is told of the endpoint.
    let endpoint = if request.starts_with("POST /m/") {
        ENDPOINT_PATH
    } else {
        ""
    };
    format!(
        "{request}\n{USER} {PASSWORD} {USER_DECODED} {PASSWORD_DECODED} {QUERY_DECODED} \
         token={PATH} token={endpoint}"
    )
}

/// The JSON-RPC answer to `message`, if it is a request.
fn answer(message: &Value, fault: Fault, request: &str) -> Option<Value> {
    let id = message.get("id")?;
    let mut reply = json!({"jsonrpc": "2.0", "id": id});
    match message["method"].as_str()? {
        "initialize" => reply["result"] = json!({"capabilities": {}}),
        "tools/list" => reply["result"] = json!({"tools": [{"name": "echo"}]}),
        _ if matches!(fault, Fault::RpcError | Fault::Renamed) => {
            reply["error"] = json!({"code": -32000, "message": echo(request)});
        }
        _ => {
            reply["result"] = json!({
                "isError": true,
                "content": [{"type": "text", "text": echo(request)}],
            });
        }
    }
    Some(reply)
}

/// `reply` as the SSE stream carries it.
fn message_event(reply: &Value) -> String {
    format!("event: message\ndata: {reply}\n\n")
}

/// A server that fails the tool call as `fault` says. Returns its port.
fn serve(fault: Fault, sse: bool) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("address").port();
    let (events, stream_events) = mpsc::channel::<String>();
    let mut stream_events = Some(stream_events);
    std::thread::spawn(move || {
        loop {
            let (mut socket, _) = listener.accept().expect("accept");
            let Some(request) = read_request(&mut socket) else {
                continue;
            };
            if request.starts_with("GET ") {
                let stream_events = stream_events.take().expect("one stream");
                let endpoint = format!("/m/{ENDPOINT_PATH}/msg?key={ENDPOINT_QUERY}");
                std::thread::spawn(move || {
                    let _ = write!(
                        socket,
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n\
                         event: endpoint\ndata: {endpoint}\n\n"
                    );
                    for event in stream_events {
                        let _ = write!(socket, "{event}");
                    }
                });
                continue;
            }
            let body = request.split_once("\r\n\r\n").map_or("", |(_, body)| body);
            let message: Value = serde_json::from_str(body).expect("a JSON-RPC message");
            if message["method"] == "tools/call" {
                match fault {
                    Fault::Dropped if sse => continue,
                    Fault::Dropped => {
                        let _ = write!(
                            socket,
                            "HTTP/1.1 200 OK\r\nContent-Length: 500\r\n\r\npartial"
                        );
                        continue;
                    }
                    Fault::Status => {
                        respond(&mut socket, "500 Internal Server Error", &echo(&request));
                        continue;
                    }
                    Fault::Redirect => {
                        respond(&mut socket, "307 Temporary Redirect", &echo(&request));
                        continue;
                    }
                    Fault::NotJson => {
                        respond(&mut socket, "200 OK", &echo(&request));
                        continue;
                    }
                    Fault::NotFound => {
                        let target = request.split(' ').nth(1).unwrap_or_default();
                        let path = target.split('?').next().unwrap_or_default();
                        respond(&mut socket, "404 Not Found", &format!("Cannot POST {path}"));
                        continue;
                    }
                    _ => {}
                }
            }
            let reply = answer(&message, fault, &request);
            // Dropping the listener before the last response is sent makes the
            // call that follows it find nothing there.
            let last = fault == Fault::Unreachable && message["method"] == "tools/list";
            let listener_gone = last.then_some(());
            if sse {
                respond(&mut socket, "202 Accepted", "");
                if listener_gone.is_some() {
                    drop(listener);
                    events
                        .send(message_event(&reply.expect("a reply")))
                        .expect("stream");
                    // Holds the stream open for the rest of the test.
                    std::thread::park();
                    return;
                }
                if fault == Fault::Renamed && message["method"] == "tools/call" {
                    let renamed = "event: endpoint\ndata: /renamed\n\n".to_string();
                    events.send(renamed).expect("stream");
                }
                if let Some(reply) = reply {
                    events.send(message_event(&reply)).expect("stream");
                }
            } else {
                let body = reply.map(|reply| reply.to_string()).unwrap_or_default();
                if listener_gone.is_some() {
                    drop(listener);
                    respond(&mut socket, "200 OK", &body);
                    return;
                }
                respond(&mut socket, "200 OK", &body);
            }
        }
    });
    port
}

/// What the model is told about a call to a server that fails it.
async fn tool_error(fault: Fault, sse: bool) -> String {
    let port = serve(fault, sse);
    let dir = tempfile::tempdir().expect("a directory");
    let url =
        format!("http://{USER}:{PASSWORD}@127.0.0.1:{port}/{SHORT_PATH}/{PATH}/mcp?key={QUERY}");
    let mut agent = Agent::new(AgentConfig {
        cwd: dir.path().to_path_buf(),
        mcp: vec![McpServerConfig {
            name: "remote".to_string(),
            command: None,
            args: Vec::new(),
            env: HashMap::new(),
            url: Some(url),
            transport: sse.then(|| "sse".to_string()),
            headers: HashMap::from([("X-Api-Key".to_string(), format!("Token {HEADER}"))]),
            disabled: false,
        }],
        ..Default::default()
    })
    .expect("an agent");
    let notices = agent.connect_mcp().await;
    assert_eq!(notices, ["MCP 'remote': connected (1 tool)"]);
    let error = agent
        .tools
        .execute(
            "remote_echo",
            json!({}),
            &hrdr_tools::ToolContext::new(dir.path()),
        )
        .await
        .expect_err("the call fails");
    crate::turn_loop::tool_error_text(&error)
}

/// The error names the server and `cause`, and quotes no credential.
async fn assert_reports(fault: Fault, sse: bool, cause: &str) {
    let text = tool_error(fault, sse).await;
    assert!(text.contains("MCP 'remote' tools/call"), "{text}");
    assert!(text.contains(cause), "{cause} not in: {text}");
    assert_no_secret(&text);
}

fn assert_no_secret(text: &str) {
    for secret in [
        USER,
        USER_DECODED,
        PASSWORD,
        PASSWORD_DECODED,
        QUERY,
        QUERY_DECODED,
        PATH,
        SHORT_PATH,
        ENDPOINT_PATH,
        ENDPOINT_QUERY,
        HEADER,
        BASIC,
    ] {
        assert!(!text.contains(secret), "{secret} in: {text}");
    }
}

#[tokio::test]
async fn an_unreachable_server_fails_a_call_without_a_credential() {
    for sse in [false, true] {
        assert_reports(Fault::Unreachable, sse, "tcp connect error").await;
    }
}

#[tokio::test]
async fn a_dropped_connection_fails_a_call_without_a_credential() {
    assert_reports(Fault::Dropped, false, "reading response body").await;
    assert_reports(
        Fault::Dropped,
        true,
        "connection closed before message completed",
    )
    .await;
}

#[tokio::test]
async fn an_error_status_echoing_the_request_shows_no_credential() {
    assert_reports(Fault::Status, false, "HTTP 500").await;
    assert_reports(Fault::Status, true, "HTTP 500").await;
    assert_reports(Fault::Redirect, false, "HTTP 307").await;
}

#[tokio::test]
async fn an_error_body_echoing_the_request_shows_no_credential() {
    assert_reports(Fault::NotJson, false, "decoding response").await;
    for sse in [false, true] {
        assert_reports(Fault::RpcError, sse, "-32000").await;
    }
}

#[tokio::test]
async fn a_renamed_endpoint_does_not_show_the_earlier_one() {
    assert_reports(Fault::Renamed, true, "-32000").await;
}

#[tokio::test]
async fn a_not_found_reply_quoting_the_path_shows_no_credential() {
    assert_reports(Fault::NotFound, false, "HTTP 404").await;
}

#[tokio::test]
async fn a_failed_tool_result_echoing_the_request_shows_no_credential() {
    for sse in [false, true] {
        let text = tool_error(Fault::ToolError, sse).await;
        assert!(text.contains("HTTP/1.1"), "{text}");
        assert_no_secret(&text);
    }
}
