//! Process-level coverage for the hidden `hrdr __acp-mcp-proxy` stdio bridge:
//! newline-delimited JSON-RPC frames are forwarded to the loopback HTTP MCP
//! bridge, notifications return no output, stdin EOF exits 0, and a
//! non-loopback bridge URL is refused.

extern crate hrdr_test_support;

use std::io::{
    BufRead,
    BufReader,
    Read,
    Write,
};
use std::net::{
    TcpListener,
    TcpStream,
};
use std::process::{
    Child,
    Command,
    Stdio,
};
use std::sync::{
    Arc,
    Mutex,
    mpsc,
};
use std::time::{
    Duration,
    Instant,
};

use serde_json::{
    Value,
    json,
};

const URL_ENV: &str = "HRDR_ACP_BRIDGE_URL";
const TOKEN_ENV: &str = "HRDR_ACP_BRIDGE_TOKEN";
const TOKEN: &str = "test-bridge-token";

#[derive(Clone, Debug)]
struct Received {
    request_line: String,
    authorization: Option<String>,
    content_type: Option<String>,
    body: String,
}

/// A minimal loopback HTTP stub answering the bridge protocol: 202 with an
/// empty body for notifications, 200 with a JSON-RPC result otherwise.
fn start_bridge_stub() -> (String, Arc<Mutex<Vec<Received>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind bridge stub");
    let addr = listener.local_addr().expect("stub address");
    let received = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&received);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { break };
            let sink = Arc::clone(&sink);
            std::thread::spawn(move || {
                if let Err(err) = handle_stub_connection(stream, &sink) {
                    eprintln!("bridge stub connection error: {err}");
                }
            });
        }
    });
    (format!("http://{addr}/mcp"), received)
}

fn handle_stub_connection(
    mut stream: TcpStream,
    sink: &Mutex<Vec<Received>>,
) -> std::io::Result<()> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
            break pos;
        }
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&chunk[..read]);
    };
    let headers = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = headers.split("\r\n");
    let request_line = lines.next().unwrap_or_default().to_string();
    let mut authorization = None;
    let mut content_type = None;
    let mut content_length = 0usize;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim();
            let value = value.trim();
            if name.eq_ignore_ascii_case("authorization") {
                authorization = Some(value.to_string());
            } else if name.eq_ignore_ascii_case("content-type") {
                content_type = Some(value.to_string());
            } else if name.eq_ignore_ascii_case("content-length") {
                content_length = value.parse().unwrap_or(0);
            }
        }
    }
    let mut body = buf[header_end + 4..].to_vec();
    while body.len() < content_length {
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..read]);
    }
    body.truncate(content_length);
    let body = String::from_utf8_lossy(&body).into_owned();
    sink.lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(Received {
            request_line,
            authorization,
            content_type,
            body: body.clone(),
        });

    let request: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
    let response = if request.get("id").is_none_or(Value::is_null) {
        "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
    } else {
        let result = match request["method"].as_str() {
            Some("initialize") => json!({
                "protocolVersion": "2024-11-05",
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "hrdr", "version": "test" }
            }),
            Some("tools/list") => json!({ "tools": [] }),
            _ => json!({}),
        };
        let body = json!({
            "jsonrpc": "2.0",
            "id": request["id"],
            "result": result,
        })
        .to_string();
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    };
    stream.write_all(response.as_bytes())?;
    stream.flush()
}

fn spawn_proxy(url: Option<&str>, token: Option<&str>) -> Child {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_hrdr"));
    cmd.arg("__acp-mcp-proxy")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    match url {
        Some(url) => {
            cmd.env(URL_ENV, url);
        }
        None => {
            cmd.env_remove(URL_ENV);
        }
    }
    match token {
        Some(token) => {
            cmd.env(TOKEN_ENV, token);
        }
        None => {
            cmd.env_remove(TOKEN_ENV);
        }
    }
    cmd.spawn().expect("spawn hrdr __acp-mcp-proxy")
}

fn wait_with_timeout(child: &mut Child, timeout: Duration) -> std::process::ExitStatus {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait().expect("wait for hrdr __acp-mcp-proxy") {
            return status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            panic!("hrdr __acp-mcp-proxy did not exit within {timeout:?}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn read_stderr(child: &mut Child) -> String {
    let mut stderr = String::new();
    if let Some(mut pipe) = child.stderr.take() {
        let _ = pipe.read_to_string(&mut stderr);
    }
    stderr
}

#[test]
fn proxy_forwards_stdio_frames_to_the_loopback_bridge() {
    let (url, received) = start_bridge_stub();
    let mut child = spawn_proxy(Some(&url), Some(TOKEN));
    let mut stdin = child.stdin.take().expect("stdin pipe");
    let stdout = child.stdout.take().expect("stdout pipe");
    let (tx, rx) = mpsc::channel::<String>();
    let stdout_reader = std::thread::spawn(move || {
        let reader = BufReader::new(stdout);
        for line in reader.lines() {
            let Ok(line) = line else { break };
            if tx.send(line).is_err() {
                break;
            }
        }
    });

    let initialize = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {}
    });
    writeln!(stdin, "{initialize}").expect("write initialize");
    stdin.flush().expect("flush initialize");
    let line = rx
        .recv_timeout(Duration::from_secs(30))
        .expect("initialize response");
    let response: Value = serde_json::from_str(&line).expect("initialize response json");
    assert_eq!(response["id"], 1);
    assert_eq!(response["result"]["protocolVersion"], "2024-11-05");

    let initialized = json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized"
    });
    writeln!(stdin, "{initialized}").expect("write notification");
    stdin.flush().expect("flush notification");

    let tools = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/list"
    });
    writeln!(stdin, "{tools}").expect("write tools/list");
    stdin.flush().expect("flush tools/list");
    // The 202 notification produced no stdout line: the next line read is the
    // tools/list reply.
    let line = rx
        .recv_timeout(Duration::from_secs(30))
        .expect("tools/list response");
    let response: Value = serde_json::from_str(&line).expect("tools/list response json");
    assert_eq!(response["id"], 2);
    assert_eq!(response["result"]["tools"], json!([]));

    drop(stdin);
    let status = wait_with_timeout(&mut child, Duration::from_secs(30));
    stdout_reader
        .join()
        .expect("stdout reader thread must finish cleanly");
    let stderr = read_stderr(&mut child);
    assert!(status.success(), "proxy must exit 0 on stdin EOF: {stderr}");

    let requests = received.lock().unwrap_or_else(|e| e.into_inner()).clone();
    assert_eq!(
        requests.len(),
        3,
        "one bridge request per frame: {requests:?}"
    );
    for (request, expected_body) in requests.iter().zip([
        initialize.to_string(),
        initialized.to_string(),
        tools.to_string(),
    ]) {
        assert_eq!(request.request_line, "POST /mcp HTTP/1.1");
        assert_eq!(
            request.authorization.as_deref(),
            Some("Bearer test-bridge-token")
        );
        assert_eq!(request.content_type.as_deref(), Some("application/json"));
        assert_eq!(request.body, expected_body);
    }
}

#[test]
fn proxy_refuses_a_non_loopback_bridge_url() {
    let mut child = spawn_proxy(Some("http://example.com/mcp"), Some(TOKEN));
    drop(child.stdin.take());
    let status = wait_with_timeout(&mut child, Duration::from_secs(30));
    let stderr = read_stderr(&mut child);
    assert!(
        !status.success(),
        "a non-loopback bridge URL must be refused: {stderr}"
    );
    assert!(
        stderr.contains("127.0.0.1"),
        "the error names the required loopback host: {stderr}"
    );
}

#[test]
fn help_output_hides_the_acp_mcp_proxy_subcommand() {
    let output = Command::new(env!("CARGO_BIN_EXE_hrdr"))
        .arg("--help")
        .output()
        .expect("run hrdr --help");
    assert!(output.status.success(), "hrdr --help must succeed");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stdout.contains("__acp-mcp-proxy") && !stderr.contains("__acp-mcp-proxy"),
        "the hidden subcommand must not appear in --help:\nstdout: {stdout}\nstderr: {stderr}"
    );
}

#[test]
fn proxy_refuses_a_token_with_header_injection_bytes() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind bridge stub");
    let addr = listener.local_addr().expect("stub address");
    listener
        .set_nonblocking(true)
        .expect("nonblocking bridge stub");
    let url = format!("http://{addr}/mcp");
    let mut child = spawn_proxy(Some(&url), Some("token\r\nX-Injected: 1"));
    let mut stdin = child.stdin.take().expect("stdin pipe");
    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{}}}}"#
    )
    .expect("write initialize");
    stdin.flush().expect("flush initialize");
    drop(stdin);
    let status = wait_with_timeout(&mut child, Duration::from_secs(30));
    let stderr = read_stderr(&mut child);
    assert!(
        !status.success(),
        "a token carrying CR/LF must be refused: {stderr}"
    );
    assert!(
        stderr.contains(TOKEN_ENV),
        "the error names the offending environment variable: {stderr}"
    );
    match listener.accept() {
        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {}
        Ok((_, peer)) => panic!("proxy connected to the bridge with a hostile token from {peer}"),
        Err(err) => panic!("accept on bridge stub failed: {err}"),
    }
}
