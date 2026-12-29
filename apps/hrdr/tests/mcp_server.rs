//! Process-level coverage for `hrdr mcp`: the stdio JSON-RPC server and its
//! nine session tools, driven against the self-contained mock endpoint in
//! `common` and isolated HOME/XDG directories.

extern crate hrdr_test_support;

mod common;

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use common::{
    Chat, MockServer, hrdr_command, seed_trusted, stop_chunk, text_chunk, tool_args_chunk,
    tool_calls_stop_chunk, tool_start_chunk, write_config,
};

const TOOL_NAMES: [&str; 9] = [
    "session_start",
    "session_send",
    "session_wait",
    "session_status",
    "session_report",
    "session_cancel",
    "session_list",
    "session_resume",
    "session_close",
];

enum Reply {
    Json(Value),
    Err(String),
}

struct Mcp {
    child: Child,
    stdin: Option<ChildStdin>,
    rx: mpsc::Receiver<String>,
    inbox: VecDeque<Value>,
    next_id: u64,
    stderr: Arc<Mutex<String>>,
}

impl Mcp {
    fn spawn(home: &Path, cwd: &Path, args: &[&str]) -> Self {
        let mut all = vec!["mcp"];
        all.extend_from_slice(args);
        let mut command = hrdr_command(home, cwd, &all, &[]);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().expect("spawn hrdr mcp");
        let stdin = child.stdin.take().expect("stdin pipe");
        let stdout = child.stdout.take().expect("stdout pipe");
        let stderr = child.stderr.take().expect("stderr pipe");
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines() {
                match line {
                    Ok(line) => {
                        if tx.send(line).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });
        let stderr_buf = Arc::new(Mutex::new(String::new()));
        let stderr_sink = Arc::clone(&stderr_buf);
        std::thread::spawn(move || {
            let reader = BufReader::new(stderr);
            for line in reader.lines().map_while(Result::ok) {
                let mut buf = stderr_sink.lock().unwrap_or_else(|e| e.into_inner());
                buf.push_str(&line);
                buf.push('\n');
            }
        });
        Self {
            child,
            stdin: Some(stdin),
            rx,
            inbox: VecDeque::new(),
            next_id: 1,
            stderr: stderr_buf,
        }
    }

    fn stderr_text(&self) -> String {
        self.stderr
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn send_value(&mut self, value: &Value) {
        let line = value.to_string();
        self.send_line(&line);
    }

    fn send_line(&mut self, line: &str) {
        let stdin = self.stdin.as_mut().expect("stdin still open");
        stdin.write_all(line.as_bytes()).expect("write stdin");
        stdin.write_all(b"\n").expect("write newline");
        stdin.flush().expect("flush stdin");
    }

    fn read_line(&mut self, timeout: Duration) -> Value {
        let line = self.rx.recv_timeout(timeout).unwrap_or_else(|_| {
            panic!(
                "timed out after {timeout:?} waiting for hrdr mcp stdout\nstderr:\n{}",
                self.stderr_text()
            )
        });
        serde_json::from_str(&line).unwrap_or_else(|error| {
            panic!(
                "stdout line is not JSON-RPC: {line:?} ({error})\nstderr:\n{}",
                self.stderr_text()
            )
        })
    }

    fn next_message(&mut self, timeout: Duration) -> Value {
        if let Some(message) = self.inbox.pop_front() {
            return message;
        }
        self.read_line(timeout)
    }

    fn start_request(&mut self, method: &str, params: Value) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.send_value(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }));
        id
    }

    fn wait_response(&mut self, id: u64, timeout: Duration) -> Value {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(position) = self.inbox.iter().position(|message| {
                message.get("id").and_then(Value::as_u64) == Some(id)
                    && message.get("method").is_none()
            }) {
                return self.inbox.remove(position).expect("inbox position exists");
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                panic!(
                    "timed out waiting for response id {id}\nstderr:\n{}",
                    self.stderr_text()
                );
            }
            let message = self.read_line(remaining);
            if message.get("id").and_then(Value::as_u64) == Some(id)
                && message.get("method").is_none()
            {
                return message;
            }
            self.inbox.push_back(message);
        }
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.start_request(method, params);
        self.wait_response(id, Duration::from_secs(30))
    }

    fn initialize(&mut self, version: &str) -> Value {
        let response = self.request(
            "initialize",
            json!({
                "protocolVersion": version,
                "capabilities": {},
                "clientInfo": { "name": "test-client", "version": "1.0" },
            }),
        );
        let result = response
            .get("result")
            .unwrap_or_else(|| panic!("initialize without result: {response}"))
            .clone();
        self.send_value(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized",
        }));
        result
    }

    fn start_tool_call(&mut self, name: &str, args: Value, meta: Option<Value>) -> u64 {
        let mut params = json!({ "name": name, "arguments": args });
        if let Some(meta) = meta {
            params["_meta"] = meta;
        }
        self.start_request("tools/call", params)
    }

    fn call_tool_reply(&mut self, name: &str, args: Value) -> Reply {
        let id = self.start_tool_call(name, args, None);
        let response = self.wait_response(id, Duration::from_secs(35));
        let result = response
            .get("result")
            .unwrap_or_else(|| panic!("tools/call without result: {response}"));
        let text = result["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("tool result without text: {result}"))
            .to_string();
        if result["isError"].as_bool().unwrap_or(false) {
            Reply::Err(text)
        } else {
            match serde_json::from_str(&text) {
                Ok(json) => Reply::Json(json),
                Err(error) => panic!("tool text is not JSON: {text:?} ({error})"),
            }
        }
    }

    fn call_tool_json(&mut self, name: &str, args: Value) -> Value {
        match self.call_tool_reply(name, args) {
            Reply::Json(value) => value,
            Reply::Err(error) => panic!("{name} unexpectedly failed: {error}"),
        }
    }

    fn call_tool_err(&mut self, name: &str, args: Value) -> String {
        match self.call_tool_reply(name, args) {
            Reply::Err(error) => error,
            Reply::Json(value) => panic!("{name} unexpectedly succeeded: {value}"),
        }
    }

    fn close(mut self) {
        drop(self.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => {
                    assert!(
                        status.success(),
                        "hrdr mcp exited with {status}\nstderr:\n{}",
                        self.stderr_text()
                    );
                    return;
                }
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = self.child.kill();
                        let _ = self.child.wait();
                        panic!(
                            "hrdr mcp did not exit after stdin closed\nstderr:\n{}",
                            self.stderr_text()
                        );
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(error) => panic!("wait hrdr mcp: {error}"),
            }
        }
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct TestEnv {
    home: tempfile::TempDir,
    project: tempfile::TempDir,
}

fn trusted_env(server: &MockServer) -> TestEnv {
    let home = tempfile::tempdir().expect("temp home");
    let project = tempfile::tempdir().expect("temp project");
    write_config(home.path(), &server.base_url());
    seed_trusted(home.path(), project.path());
    TestEnv { home, project }
}

fn untrusted_env(server: &MockServer) -> TestEnv {
    let home = tempfile::tempdir().expect("temp home");
    let project = tempfile::tempdir().expect("temp project");
    write_config(home.path(), &server.base_url());
    TestEnv { home, project }
}

fn text_turn(id: &str, text: &str) -> Chat {
    Chat::Sse(vec![
        text_chunk(id, text),
        stop_chunk(id),
        "[DONE]".to_string(),
    ])
}

fn write_turn(id: &str, path: &Path, content: &str) -> Chat {
    let args = serde_json::to_string(&json!({
        "path": path.to_string_lossy(),
        "content": content,
    }))
    .unwrap();
    Chat::Sse(vec![
        tool_start_chunk(id, "call_1", "write"),
        tool_args_chunk(id, &args),
        tool_calls_stop_chunk(id),
        "[DONE]".to_string(),
    ])
}

fn wait_for_turn_end(mcp: &mut Mcp, session_id: &str, after_cursor: Option<u64>) -> Value {
    let mut cursor = after_cursor.unwrap_or(0);
    let deadline = Instant::now() + Duration::from_secs(25);
    loop {
        let page = mcp.call_tool_json(
            "session_wait",
            json!({
                "session_id": session_id,
                "after_cursor": cursor,
                "timeout_ms": 2000,
            }),
        );
        if let Some(next) = page["next_cursor"].as_u64() {
            cursor = next;
        }
        if page["turn_ended"].is_object() {
            return page;
        }
        if Instant::now() >= deadline {
            panic!(
                "timed out waiting for turn end; last page: {page}\nstderr:\n{}",
                mcp.stderr_text()
            );
        }
    }
}

fn wait_for_running(mcp: &mut Mcp, session_id: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let snapshot = mcp.call_tool_json("session_status", json!({ "session_id": session_id }));
        if snapshot["status"] == "running" {
            return;
        }
        if Instant::now() >= deadline {
            panic!("session never started running: {snapshot}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn session_start(mcp: &mut Mcp, cwd: &Path, extra: Value) -> Value {
    let mut args = json!({ "cwd": cwd.display().to_string() });
    if let Some(extra) = extra.as_object() {
        for (key, value) in extra {
            args[key] = value.clone();
        }
    }
    mcp.call_tool_json("session_start", args)
}

fn rpc_result(response: &Value) -> &Value {
    response
        .get("result")
        .unwrap_or_else(|| panic!("expected a result: {response}"))
}

fn rpc_error_code(response: &Value) -> i64 {
    response["error"]["code"]
        .as_i64()
        .unwrap_or_else(|| panic!("expected a JSON-RPC error: {response}"))
}

#[test]
fn initialize_negotiates_lists_nine_tools_and_emits_json_only() {
    let server = MockServer::start(vec![]);
    let env = trusted_env(&server);
    let mut mcp = Mcp::spawn(env.home.path(), env.project.path(), &[]);

    let first = mcp.initialize("2025-11-25");
    assert_eq!(first["protocolVersion"], "2025-11-25");
    assert_eq!(first["serverInfo"]["name"], "hrdr");
    assert!(first["serverInfo"]["version"].as_str().is_some());
    assert!(first["capabilities"]["tools"].is_object());

    let fallback = mcp.request(
        "initialize",
        json!({ "protocolVersion": "1999-01-01", "capabilities": {} }),
    );
    assert_eq!(rpc_result(&fallback)["protocolVersion"], "2025-06-18");

    let echo = mcp.request(
        "initialize",
        json!({ "protocolVersion": "2025-06-18", "capabilities": {} }),
    );
    assert_eq!(rpc_result(&echo)["protocolVersion"], "2025-06-18");

    let pong = mcp.request("ping", json!({}));
    assert_eq!(rpc_result(&pong), &json!({}));

    let listed = mcp.request("tools/list", json!({}));
    let tools = rpc_result(&listed)["tools"]
        .as_array()
        .expect("tools array");
    assert_eq!(tools.len(), 9, "{tools:?}");
    let names: Vec<&str> = tools
        .iter()
        .map(|tool| tool["name"].as_str().expect("tool name"))
        .collect();
    for expected in TOOL_NAMES {
        assert!(names.contains(&expected), "missing {expected}: {names:?}");
    }
    for tool in tools {
        assert_eq!(tool["inputSchema"]["type"], "object", "{tool}");
        assert_eq!(tool["inputSchema"]["additionalProperties"], false, "{tool}");
        assert!(tool["description"].as_str().is_some_and(|d| !d.is_empty()));
    }

    // Malformed JSON and envelopes get JSON-RPC errors, not silent drops.
    mcp.send_line("not json");
    let parse = mcp.next_message(Duration::from_secs(5));
    assert_eq!(rpc_error_code(&parse), -32700);
    assert!(parse["id"].is_null());

    let unknown = mcp.request("no/such/method", json!({}));
    assert_eq!(rpc_error_code(&unknown), -32601);

    let no_method = {
        let id = mcp.next_id;
        mcp.next_id += 1;
        mcp.send_value(&json!({ "jsonrpc": "2.0", "id": id }));
        mcp.wait_response(id, Duration::from_secs(5))
    };
    assert_eq!(rpc_error_code(&no_method), -32600);

    mcp.send_value(&json!({}));
    let empty = mcp.next_message(Duration::from_secs(5));
    assert_eq!(rpc_error_code(&empty), -32600);
    assert!(empty["id"].is_null());

    let bad_version = {
        let id = mcp.next_id;
        mcp.next_id += 1;
        mcp.send_value(&json!({ "jsonrpc": "1.0", "id": id, "method": "ping" }));
        mcp.wait_response(id, Duration::from_secs(5))
    };
    assert_eq!(rpc_error_code(&bad_version), -32600);

    let bad_call = {
        let id = mcp.next_id;
        mcp.next_id += 1;
        mcp.send_value(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "arguments": {} }
        }));
        mcp.wait_response(id, Duration::from_secs(5))
    };
    assert_eq!(rpc_error_code(&bad_call), -32602);

    let bad_ping_params = mcp.request("ping", json!([1, 2]));
    assert_eq!(rpc_error_code(&bad_ping_params), -32602);
    let bad_list_params = mcp.request("tools/list", json!("nope"));
    assert_eq!(rpc_error_code(&bad_list_params), -32602);
    let null_ping = mcp.request("ping", Value::Null);
    assert_eq!(rpc_result(&null_ping), &json!({}));

    mcp.close();
}

#[test]
fn untrusted_cwd_is_refused_with_a_trust_command_and_explicit_jail_opens_confined() {
    let server = MockServer::start(vec![]);
    let env = untrusted_env(&server);
    let mut mcp = Mcp::spawn(env.home.path(), env.project.path(), &[]);
    mcp.initialize("2025-06-18");

    let refused = mcp.call_tool_err(
        "session_start",
        json!({ "cwd": env.project.path().display().to_string() }),
    );
    assert!(refused.contains("not a trusted directory"), "{refused}");
    assert!(refused.contains("--trust-always"), "{refused}");
    assert!(refused.contains("--sandbox jail"), "{refused}");
    mcp.close();

    let mut jailed = Mcp::spawn(env.home.path(), env.project.path(), &["--sandbox", "jail"]);
    jailed.initialize("2025-06-18");
    let started = session_start(&mut jailed, env.project.path(), json!({}));
    assert_eq!(started["trusted"], false, "{started}");
    assert_eq!(started["policy"]["sandbox"], "jail", "{started}");
    assert_eq!(started["policy"]["read_only"], true, "{started}");
    let session_id = started["session_id"].as_str().unwrap();
    let agent = jailed.call_tool_err(
        "session_resume",
        json!({
            "session_id": session_id,
            "cwd": env.project.path().display().to_string(),
            "agent": "explorer",
        }),
    );
    assert!(agent.contains("trusted directory"), "{agent}");
    jailed.call_tool_json("session_close", json!({ "session_id": session_id }));
    jailed.close();
}

#[test]
fn session_send_wait_pages_with_cursor_and_bounds_while_the_model_stalls() {
    let (arrived_tx, arrived_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let server = MockServer::start(vec![Chat::GatedOnRequest {
        arrived: arrived_tx,
        release: release_rx,
        lines: vec![
            text_chunk("m1", "hello from mock"),
            stop_chunk("m1"),
            "[DONE]".to_string(),
        ],
    }]);
    let env = trusted_env(&server);
    let mut mcp = Mcp::spawn(env.home.path(), env.project.path(), &[]);
    mcp.initialize("2025-06-18");

    let started = session_start(&mut mcp, env.project.path(), json!({}));
    let session_id = started["session_id"].as_str().unwrap().to_string();
    assert_eq!(started["status"], "idle");
    assert_eq!(started["trusted"], true);
    assert_eq!(started["model"], "mock://mock-model");
    assert_eq!(started["policy"]["no_messaging"], true);
    assert!(started["cwd"].as_str().is_some());

    let sent = mcp.call_tool_json(
        "session_send",
        json!({ "session_id": session_id, "text": "hello" }),
    );
    assert_eq!(sent["accepted"], true);
    assert_eq!(sent["turn"], "started");

    arrived_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("model request reaches the stalled server");
    wait_for_running(&mut mcp, &session_id);

    let begin = Instant::now();
    let stalled = mcp.call_tool_json(
        "session_wait",
        json!({ "session_id": session_id, "timeout_ms": 300 }),
    );
    let elapsed = begin.elapsed();
    assert!(
        elapsed < Duration::from_secs(3),
        "session_wait must return within its bound: {elapsed:?}"
    );
    assert_eq!(stalled["timed_out"], true, "{stalled}");
    assert_eq!(stalled["events"].as_array().unwrap().len(), 0);
    assert_eq!(stalled["snapshot"]["status"], "running", "{stalled}");
    let cursor = stalled["next_cursor"].as_u64().expect("next_cursor");

    drop(release_tx);
    let page = wait_for_turn_end(&mut mcp, &session_id, Some(cursor));
    let events = page["events"].as_array().expect("events array");
    let text: String = events
        .iter()
        .filter_map(|event| event["record"]["body"]["text"].as_str())
        .collect();
    assert_eq!(text, "hello from mock", "{events:?}");
    assert_eq!(page["turn_ended"]["status"], "ended");
    assert_eq!(page["turn_ended"]["reason"], "completed");
    let end_cursor = page["next_cursor"].as_u64().unwrap();
    assert!(end_cursor > cursor, "{cursor} -> {end_cursor}");

    let snapshot = mcp.call_tool_json("session_status", json!({ "session_id": session_id }));
    assert_eq!(snapshot["status"], "idle", "{snapshot}");
    assert_eq!(snapshot["last_turn"]["status"], "ended");
    assert_eq!(snapshot["last_turn"]["reason"], "completed");
    assert!(snapshot.get("usage").is_some());
    assert!(snapshot["cost_usd"].is_number());
    assert!(snapshot["cost_partial"].is_boolean());

    let report = mcp.call_tool_json("session_report", json!({ "session_id": session_id }));
    assert_eq!(report["final_text"], "hello from mock", "{report}");
    assert_eq!(report["turn_end"]["status"], "ended");
    assert_eq!(report["from_cursor"], 0);
    assert!(report.get("error").is_none(), "{report}");

    mcp.call_tool_json("session_close", json!({ "session_id": session_id }));
    mcp.close();
}

#[test]
fn cancelled_notification_only_cancels_the_wait_and_other_requests_stay_responsive() {
    let (arrived_tx, arrived_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let server = MockServer::start(vec![Chat::GatedOnRequest {
        arrived: arrived_tx,
        release: release_rx,
        lines: vec![
            text_chunk("m1", "never seen"),
            stop_chunk("m1"),
            "[DONE]".to_string(),
        ],
    }]);
    let env = trusted_env(&server);
    let mut mcp = Mcp::spawn(env.home.path(), env.project.path(), &[]);
    mcp.initialize("2025-06-18");
    let started = session_start(&mut mcp, env.project.path(), json!({}));
    let session_id = started["session_id"].as_str().unwrap().to_string();
    mcp.call_tool_json(
        "session_send",
        json!({ "session_id": session_id, "text": "stall please" }),
    );
    arrived_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("model request reaches the stalled server");
    wait_for_running(&mut mcp, &session_id);

    let wait_id = mcp.start_tool_call(
        "session_wait",
        json!({ "session_id": session_id, "timeout_ms": 30000 }),
        None,
    );
    std::thread::sleep(Duration::from_millis(100));

    // ping and session_status are answered while the wait is still in flight.
    let ping_id = mcp.start_request("ping", json!({}));
    let ping = mcp.wait_response(ping_id, Duration::from_secs(5));
    assert_eq!(rpc_result(&ping), &json!({}));
    let status = mcp.call_tool_json("session_status", json!({ "session_id": session_id }));
    assert_eq!(status["status"], "running", "{status}");

    mcp.send_value(&json!({
        "jsonrpc": "2.0",
        "method": "notifications/cancelled",
        "params": { "requestId": wait_id, "reason": "test cancel" }
    }));
    let response = mcp.wait_response(wait_id, Duration::from_secs(5));
    let result = response["result"]["content"][0]["text"]
        .as_str()
        .expect("wait result text");
    let page: Value = serde_json::from_str(result).expect("wait result JSON");
    assert_eq!(page["snapshot"]["status"], "running", "{page}");
    assert_eq!(page["timed_out"], false, "{page}");

    // The turn was never stopped by cancelling the wait.
    wait_for_running(&mut mcp, &session_id);

    let cancelled = mcp.call_tool_json("session_cancel", json!({ "session_id": session_id }));
    assert_eq!(cancelled["cancelled"], true, "{cancelled}");
    assert_eq!(cancelled["status"], "idle", "{cancelled}");
    let cancelled_again = mcp.call_tool_json("session_cancel", json!({ "session_id": session_id }));
    assert_eq!(cancelled_again["cancelled"], false, "{cancelled_again}");
    drop(release_tx);
    mcp.call_tool_json("session_close", json!({ "session_id": session_id }));
    mcp.close();
}

#[test]
fn session_cancel_returns_restored_queued_texts() {
    let (arrived_tx, arrived_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let server = MockServer::start(vec![Chat::GatedOnRequest {
        arrived: arrived_tx,
        release: release_rx,
        lines: vec![
            text_chunk("m1", "stalled"),
            stop_chunk("m1"),
            "[DONE]".to_string(),
        ],
    }]);
    let env = trusted_env(&server);
    let mut mcp = Mcp::spawn(env.home.path(), env.project.path(), &[]);
    mcp.initialize("2025-06-18");
    let started = session_start(&mut mcp, env.project.path(), json!({}));
    let session_id = started["session_id"].as_str().unwrap().to_string();
    let first = mcp.call_tool_json(
        "session_send",
        json!({ "session_id": session_id, "text": "one" }),
    );
    assert_eq!(first["turn"], "started");
    arrived_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("first model request arrives");
    let second = mcp.call_tool_json(
        "session_send",
        json!({ "session_id": session_id, "text": "two" }),
    );
    assert_eq!(second["turn"], "queued", "{second}");
    assert!(second["queued"].as_u64().unwrap_or(0) >= 1, "{second}");
    let third = mcp.call_tool_json(
        "session_send",
        json!({ "session_id": session_id, "text": "three" }),
    );
    assert_eq!(third["turn"], "queued", "{third}");

    let cancelled = mcp.call_tool_json("session_cancel", json!({ "session_id": session_id }));
    assert_eq!(cancelled["cancelled"], true, "{cancelled}");
    let restored: Vec<String> = cancelled["restored"]
        .as_array()
        .expect("restored array")
        .iter()
        .map(|text| text.as_str().expect("restored text").to_string())
        .collect();
    assert_eq!(restored.join("\n"), "two\nthree", "{cancelled}");
    assert_eq!(cancelled["status"], "idle", "{cancelled}");
    drop(release_tx);
    mcp.call_tool_json("session_close", json!({ "session_id": session_id }));
    mcp.close();
}

#[test]
fn status_report_list_close_and_resume_work_across_a_clean_reopen() {
    let server = MockServer::start(vec![
        text_turn("m1", "first answer"),
        text_turn("m2", "second answer"),
    ]);
    let env = trusted_env(&server);
    let mut mcp = Mcp::spawn(env.home.path(), env.project.path(), &[]);
    mcp.initialize("2025-06-18");
    let started = session_start(&mut mcp, env.project.path(), json!({ "name": "life" }));
    let session_id = started["session_id"].as_str().unwrap().to_string();

    mcp.call_tool_json(
        "session_send",
        json!({ "session_id": session_id, "text": "first" }),
    );
    wait_for_turn_end(&mut mcp, &session_id, None);

    let report = mcp.call_tool_json("session_report", json!({ "session_id": session_id }));
    assert_eq!(report["final_text"], "first answer", "{report}");
    assert_eq!(report["turn_end"]["status"], "ended");
    assert_eq!(report["turn_end"]["reason"], "completed");

    let snapshot = mcp.call_tool_json("session_status", json!({ "session_id": session_id }));
    assert_eq!(snapshot["status"], "idle");
    assert_eq!(snapshot["last_turn"]["reason"], "completed");
    assert_eq!(snapshot["trusted"], true);
    assert_eq!(
        snapshot["cwd"],
        env.project
            .path()
            .canonicalize()
            .unwrap()
            .display()
            .to_string()
    );
    assert_eq!(snapshot["model"], "mock://mock-model");

    let idle_cancel = mcp.call_tool_json("session_cancel", json!({ "session_id": session_id }));
    assert_eq!(idle_cancel["cancelled"], false, "{idle_cancel}");
    assert_eq!(idle_cancel["restored"], json!([]));

    let listed = mcp.call_tool_json(
        "session_list",
        json!({ "cwd": env.project.path().canonicalize().unwrap().display().to_string() }),
    );
    let sessions = listed["sessions"].as_array().expect("sessions");
    assert_eq!(sessions.len(), 1, "{sessions:?}");
    assert_eq!(sessions[0]["session_id"], session_id);
    assert_eq!(sessions[0]["name"], "life");
    assert_eq!(sessions[0]["live"], true);
    assert_eq!(sessions[0]["status"], "idle");
    assert_eq!(sessions[0]["model"], "mock://mock-model");

    let closed = mcp.call_tool_json("session_close", json!({ "session_id": session_id }));
    assert_eq!(closed["closed"], true);
    let unknown = mcp.call_tool_err("session_status", json!({ "session_id": session_id }));
    assert!(unknown.contains("unknown session_id"), "{unknown}");

    let live_only = mcp.call_tool_json(
        "session_list",
        json!({
            "cwd": env.project.path().canonicalize().unwrap().display().to_string(),
            "include_saved": false,
        }),
    );
    assert_eq!(live_only["sessions"].as_array().unwrap().len(), 0);
    let with_saved = mcp.call_tool_json(
        "session_list",
        json!({ "cwd": env.project.path().canonicalize().unwrap().display().to_string() }),
    );
    let saved = with_saved["sessions"].as_array().expect("sessions");
    assert_eq!(saved.len(), 1, "{saved:?}");
    assert_eq!(saved[0]["live"], false);
    assert!(saved[0]["status"].is_null());
    mcp.close();

    let mut reopened = Mcp::spawn(env.home.path(), env.project.path(), &[]);
    reopened.initialize("2025-06-18");
    let resumed = reopened.call_tool_json(
        "session_resume",
        json!({
            "session_id": session_id,
            "cwd": env.project.path().display().to_string(),
        }),
    );
    assert_eq!(resumed["session_id"], session_id);
    assert_eq!(resumed["status"], "idle");
    assert_eq!(resumed["trusted"], true);
    assert_eq!(resumed["model"], "mock://mock-model");
    assert_eq!(
        resumed["cwd"],
        env.project
            .path()
            .canonicalize()
            .unwrap()
            .display()
            .to_string()
    );

    reopened.call_tool_json(
        "session_send",
        json!({ "session_id": session_id, "text": "second" }),
    );
    wait_for_turn_end(&mut reopened, &session_id, None);
    let report = reopened.call_tool_json("session_report", json!({ "session_id": session_id }));
    assert_eq!(report["final_text"], "second answer", "{report}");
    reopened.call_tool_json("session_close", json!({ "session_id": session_id }));
    reopened.close();
}

#[test]
fn session_wait_paginates_oversized_event_streams_under_the_16k_cap() {
    let chunks: Vec<String> = (0..300).map(|_| "a".repeat(100)).collect();
    let mut lines: Vec<String> = chunks
        .iter()
        .map(|chunk| text_chunk("big", chunk))
        .collect();
    lines.push(stop_chunk("big"));
    lines.push("[DONE]".to_string());
    let server = MockServer::start(vec![Chat::Sse(lines)]);
    let env = trusted_env(&server);
    let mut mcp = Mcp::spawn(env.home.path(), env.project.path(), &[]);
    mcp.initialize("2025-06-18");
    let started = session_start(&mut mcp, env.project.path(), json!({}));
    let session_id = started["session_id"].as_str().unwrap().to_string();
    mcp.call_tool_json(
        "session_send",
        json!({ "session_id": session_id, "text": "write a lot" }),
    );

    let deadline = Instant::now() + Duration::from_secs(30);
    let mut cursor = 0u64;
    let mut pages = 0usize;
    let mut text_len = 0usize;
    let mut saw_more = false;
    loop {
        let page = mcp.call_tool_json(
            "session_wait",
            json!({
                "session_id": session_id,
                "after_cursor": cursor,
                "timeout_ms": 5000,
            }),
        );
        let serialized = page.to_string();
        assert!(
            serialized.len() <= 16 * 1024 + 1024,
            "page too large: {} bytes",
            serialized.len()
        );
        pages += 1;
        if page["has_more"].as_bool().unwrap_or(false) {
            saw_more = true;
        }
        let events = page["events"].as_array().expect("events");
        for event in events {
            if let Some(text) = event["record"]["body"]["text"].as_str() {
                text_len += text.len();
            }
        }
        cursor = page["next_cursor"].as_u64().expect("next_cursor");
        if page["turn_ended"].is_object() {
            break;
        }
        if Instant::now() >= deadline {
            panic!("timed out paging events; last page: {page}");
        }
    }
    assert!(
        pages > 1,
        "expected the stream to paginate over {pages} page(s)"
    );
    assert!(saw_more, "a page reported has_more");
    assert_eq!(text_len, 300 * 100);
    mcp.call_tool_json("session_close", json!({ "session_id": session_id }));
    mcp.close();
}

#[test]
fn tool_argument_and_unknown_tool_errors_are_is_error_with_advice() {
    let server = MockServer::start(vec![]);
    let env = trusted_env(&server);
    let mut mcp = Mcp::spawn(env.home.path(), env.project.path(), &[]);
    mcp.initialize("2025-06-18");

    let unknown_session =
        mcp.call_tool_err("session_status", json!({ "session_id": "does-not-exist" }));
    assert!(
        unknown_session.contains("unknown session_id"),
        "{unknown_session}"
    );

    let missing = mcp.call_tool_err("session_start", json!({}));
    assert!(missing.contains("cwd"), "{missing}");

    let extra = mcp.call_tool_err(
        "session_start",
        json!({
            "cwd": env.project.path().display().to_string(),
            "bogus": true,
        }),
    );
    assert!(extra.contains("unknown key `bogus`"), "{extra}");
    assert!(extra.contains("Valid keys"), "{extra}");

    let wrong_type = mcp.call_tool_err("session_list", json!({ "include_saved": "yes" }));
    assert!(wrong_type.contains("include_saved"), "{wrong_type}");

    let unknown_tool = mcp.call_tool_err("session_nope", json!({}));
    assert!(unknown_tool.contains("unknown tool"), "{unknown_tool}");
    assert!(unknown_tool.contains("session_start"), "{unknown_tool}");

    let unknown_resume = mcp.call_tool_err(
        "session_resume",
        json!({
            "session_id": "nope",
            "cwd": env.project.path().display().to_string(),
        }),
    );
    assert!(unknown_resume.contains("unknown"), "{unknown_resume}");

    mcp.close();
}

#[test]
fn max_cost_flag_caps_a_session() {
    let server = MockServer::start(vec![]);
    let env = trusted_env(&server);
    let mut mcp = Mcp::spawn(env.home.path(), env.project.path(), &["--max-cost", "0"]);
    mcp.initialize("2025-06-18");
    let started = session_start(&mut mcp, env.project.path(), json!({}));
    let session_id = started["session_id"].as_str().unwrap().to_string();
    assert_eq!(started["max_cost_usd"], 0.0, "{started}");

    mcp.call_tool_json(
        "session_send",
        json!({ "session_id": session_id, "text": "over budget" }),
    );
    let page = wait_for_turn_end(&mut mcp, &session_id, None);
    assert_eq!(page["turn_ended"]["status"], "failed", "{page}");
    assert_eq!(page["turn_ended"]["kind"], "max_cost", "{page}");
    assert!(
        page["turn_ended"]["message"]
            .as_str()
            .is_some_and(|message| !message.is_empty()),
        "{page}"
    );
    let report = mcp.call_tool_json("session_report", json!({ "session_id": session_id }));
    assert!(
        report["error"]
            .as_str()
            .is_some_and(|error| !error.is_empty()),
        "{report}"
    );
    let snapshot = mcp.call_tool_json("session_status", json!({ "session_id": session_id }));
    assert_eq!(snapshot["max_cost_usd"], 0.0);
    assert_eq!(snapshot["last_turn"]["kind"], "max_cost");
    assert!(
        server.chat_bodies().is_empty(),
        "the cap must stop the model call"
    );
    mcp.call_tool_json("session_close", json!({ "session_id": session_id }));
    mcp.close();
}

#[test]
fn progress_notification_arrives_with_the_requested_token() {
    let (arrived_tx, arrived_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let server = MockServer::start(vec![Chat::GatedOnRequest {
        arrived: arrived_tx,
        release: release_rx,
        lines: vec![
            text_chunk("m1", "late"),
            stop_chunk("m1"),
            "[DONE]".to_string(),
        ],
    }]);
    let env = trusted_env(&server);
    let mut mcp = Mcp::spawn(env.home.path(), env.project.path(), &[]);
    mcp.initialize("2025-06-18");
    let started = session_start(&mut mcp, env.project.path(), json!({}));
    let session_id = started["session_id"].as_str().unwrap().to_string();
    mcp.call_tool_json(
        "session_send",
        json!({ "session_id": session_id, "text": "stall" }),
    );
    arrived_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("model request arrives");

    let wait_id = mcp.start_tool_call(
        "session_wait",
        json!({ "session_id": session_id, "timeout_ms": 600 }),
        Some(json!({ "progressToken": "progress-token-1" })),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut saw_progress = false;
    let response = loop {
        let message = mcp.next_message(deadline.saturating_duration_since(Instant::now()));
        if message.get("method") == Some(&json!("notifications/progress")) {
            assert_eq!(message["params"]["progressToken"], "progress-token-1");
            assert!(message["params"]["progress"].as_f64().is_some());
            assert!(message["id"].is_null(), "{message}");
            saw_progress = true;
            continue;
        }
        if message.get("id") == Some(&json!(wait_id)) && message.get("method").is_none() {
            break message;
        }
        mcp.inbox.push_back(message);
    };
    assert!(saw_progress, "expected a notifications/progress heartbeat");
    assert_eq!(response["result"]["isError"], false, "{response}");
    drop(release_tx);
    mcp.call_tool_json("session_cancel", json!({ "session_id": session_id }));
    mcp.call_tool_json("session_close", json!({ "session_id": session_id }));
    mcp.close();
}

#[test]
fn no_messaging_hides_session_messaging_tools_from_the_model() {
    let server = MockServer::start(vec![text_turn("m1", "ok")]);
    let env = trusted_env(&server);
    let mut mcp = Mcp::spawn(env.home.path(), env.project.path(), &[]);
    mcp.initialize("2025-06-18");
    let started = session_start(&mut mcp, env.project.path(), json!({}));
    let session_id = started["session_id"].as_str().unwrap().to_string();
    mcp.call_tool_json(
        "session_send",
        json!({ "session_id": session_id, "text": "check tools" }),
    );
    wait_for_turn_end(&mut mcp, &session_id, None);
    let bodies = server.chat_bodies();
    assert_eq!(bodies.len(), 1, "{bodies:?}");
    let tools: Vec<&str> = bodies[0]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .filter_map(|tool| tool["function"]["name"].as_str())
        .collect();
    for forbidden in ["session_list", "session_message", "agent_peer_access"] {
        assert!(
            !tools.contains(&forbidden),
            "{forbidden} must not be offered to an MCP session: {tools:?}"
        );
    }
    assert!(tools.contains(&"read"), "{tools:?}");
    mcp.call_tool_json("session_close", json!({ "session_id": session_id }));
    mcp.close();
}

#[test]
fn read_only_is_sticky_across_resume_and_resume_can_confine_a_writable_session() {
    // Every attempt is one tool round (write) followed by a final text round.
    let project_dir = tempfile::tempdir().expect("temp project");
    let names = ["a", "b", "c", "d", "e", "f"];
    let paths: Vec<_> = names
        .iter()
        .map(|name| project_dir.path().join(format!("{name}.txt")))
        .collect();
    let mut scripted = Vec::new();
    for (index, path) in paths.iter().enumerate() {
        scripted.push(write_turn(&format!("w{index}"), path, "written"));
        scripted.push(text_turn(&format!("t{index}"), "done"));
    }
    let server = MockServer::start(scripted);
    let home = tempfile::tempdir().expect("temp home");
    write_config(home.path(), &server.base_url());
    seed_trusted(home.path(), project_dir.path());
    let mut mcp = Mcp::spawn(home.path(), project_dir.path(), &[]);
    mcp.initialize("2025-06-18");

    let attempt = |mcp: &mut Mcp, session_id: &str, text: &str| {
        mcp.call_tool_json(
            "session_send",
            json!({ "session_id": session_id, "text": text }),
        );
        wait_for_turn_end(mcp, session_id, None);
    };

    // 1. Started read_only: cannot write.
    let started = session_start(&mut mcp, project_dir.path(), json!({ "read_only": true }));
    let id = started["session_id"].as_str().unwrap().to_string();
    assert_eq!(started["policy"]["read_only"], true, "{started}");
    attempt(&mut mcp, &id, "write a");
    assert!(!paths[0].exists(), "read-only session wrote a file");
    let report = mcp.call_tool_json("session_report", json!({ "session_id": id }));
    assert!(
        report["error"]
            .as_str()
            .is_some_and(|error| error.contains("write")),
        "a failed tool call must surface in session_report: {report}"
    );
    mcp.call_tool_json("session_close", json!({ "session_id": id }));

    // 2. Resume with read_only omitted: still read-only.
    let resumed = mcp.call_tool_json(
        "session_resume",
        json!({
            "session_id": id,
            "cwd": project_dir.path().display().to_string(),
        }),
    );
    assert_eq!(resumed["policy"]["read_only"], true, "{resumed}");
    attempt(&mut mcp, &id, "write b");
    assert!(!paths[1].exists(), "resume lifted the saved read-only");
    mcp.call_tool_json("session_close", json!({ "session_id": id }));

    // 3. Resume with read_only false: still read-only.
    let resumed = mcp.call_tool_json(
        "session_resume",
        json!({
            "session_id": id,
            "cwd": project_dir.path().display().to_string(),
            "read_only": false,
        }),
    );
    assert_eq!(resumed["policy"]["read_only"], true, "{resumed}");
    attempt(&mut mcp, &id, "write c");
    assert!(!paths[2].exists(), "read_only: false lifted read-only");
    mcp.call_tool_json("session_close", json!({ "session_id": id }));

    // 4. A writable session writes.
    let writable = session_start(&mut mcp, project_dir.path(), json!({}));
    let rw_id = writable["session_id"].as_str().unwrap().to_string();
    assert_eq!(writable["policy"]["read_only"], false, "{writable}");
    attempt(&mut mcp, &rw_id, "write d");
    assert!(paths[3].exists(), "writable session did not write");
    mcp.call_tool_json("session_close", json!({ "session_id": rw_id }));

    // 5. read_only: true on resume confines it.
    let confined = mcp.call_tool_json(
        "session_resume",
        json!({
            "session_id": rw_id,
            "cwd": project_dir.path().display().to_string(),
            "read_only": true,
        }),
    );
    assert_eq!(confined["policy"]["read_only"], true, "{confined}");
    attempt(&mut mcp, &rw_id, "write e");
    assert!(
        !paths[4].exists(),
        "read_only: true did not confine the session"
    );
    mcp.call_tool_json("session_close", json!({ "session_id": rw_id }));

    // 6. The confinement persists across a later resume that omits it.
    let again = mcp.call_tool_json(
        "session_resume",
        json!({
            "session_id": rw_id,
            "cwd": project_dir.path().display().to_string(),
        }),
    );
    assert_eq!(again["policy"]["read_only"], true, "{again}");
    attempt(&mut mcp, &rw_id, "write f");
    assert!(
        !paths[5].exists(),
        "read_only added on resume did not persist"
    );
    mcp.call_tool_json("session_close", json!({ "session_id": rw_id }));
    mcp.close();
}

#[test]
fn oversized_jsonrpc_line_is_skipped_and_ping_resyncs() {
    let server = MockServer::start(vec![]);
    let env = trusted_env(&server);
    let mut mcp = Mcp::spawn(env.home.path(), env.project.path(), &[]);
    mcp.initialize("2025-06-18");

    let oversized = format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\",\"params\":{{\"pad\":\"{}\"}}}}",
        "x".repeat(10 * 1024 * 1024 + 1024)
    );
    mcp.send_line(&oversized);
    let too_large = mcp.next_message(Duration::from_secs(20));
    assert_eq!(rpc_error_code(&too_large), -32700, "{too_large}");
    assert_eq!(too_large["error"]["message"], "message too large");

    let pong = mcp.request("ping", json!({}));
    assert_eq!(rpc_result(&pong), &json!({}));
    mcp.close();
}

#[test]
fn mcp_trust_flag_covers_only_the_process_cwd_and_agent_profiles_refuse_other_untrusted_dirs() {
    let server = MockServer::start(vec![]);
    let env = untrusted_env(&server);
    let other = tempfile::tempdir().expect("other untrusted dir");
    let mut mcp = Mcp::spawn(env.home.path(), env.project.path(), &["--trust"]);
    mcp.initialize("2025-06-18");

    let refused = mcp.call_tool_err(
        "session_start",
        json!({
            "cwd": other.path().display().to_string(),
            "agent": "explorer",
        }),
    );
    assert!(refused.contains("not a trusted directory"), "{refused}");
    assert!(
        refused.contains(&format!(
            "cd {}",
            other.path().canonicalize().unwrap().display()
        )),
        "the refusal names the trust command for the directory: {refused}"
    );

    let started = session_start(&mut mcp, env.project.path(), json!({ "agent": "explorer" }));
    let session_id = started["session_id"].as_str().expect("session_id");
    assert_eq!(started["trusted"], true, "{started}");
    mcp.call_tool_json("session_close", json!({ "session_id": session_id }));
    mcp.close();
}

#[test]
fn cross_cwd_same_name_sessions_do_not_collide_and_ambiguous_ids_are_refused() {
    let server = MockServer::start(vec![]);
    let env = trusted_env(&server);
    let other = tempfile::tempdir().expect("second trusted project");
    let home = env.home.path();
    let first_cwd = env.project.path().canonicalize().unwrap();
    let second_cwd = other.path().canonicalize().unwrap();
    std::fs::write(
        home.join("hrdr").join("trusted-dirs"),
        format!("{}\n{}\n", first_cwd.display(), second_cwd.display()),
    )
    .expect("seed both trusted dirs");

    let mut mcp = Mcp::spawn(home, env.project.path(), &[]);
    mcp.initialize("2025-06-18");
    let first = session_start(&mut mcp, env.project.path(), json!({ "name": "same" }));
    let second = session_start(&mut mcp, other.path(), json!({ "name": "same" }));
    let first_id = first["session_id"].as_str().expect("first id");
    let second_id = second["session_id"].as_str().expect("second id");
    assert_eq!(
        first_id, second_id,
        "session ids are unique per working directory, so the same name yields the same id"
    );

    let listed = mcp.call_tool_json("session_list", json!({}));
    let sessions = listed["sessions"].as_array().expect("sessions array");
    let live: Vec<&Value> = sessions
        .iter()
        .filter(|session| session["live"] == true)
        .collect();
    assert_eq!(live.len(), 2, "both same-id sessions stay live: {live:?}");
    let cwds: Vec<&str> = live
        .iter()
        .map(|session| session["cwd"].as_str().expect("cwd"))
        .collect();
    assert!(
        cwds.contains(&first_cwd.display().to_string().as_str()),
        "{cwds:?}"
    );
    assert!(
        cwds.contains(&second_cwd.display().to_string().as_str()),
        "{cwds:?}"
    );

    let ambiguous = mcp.call_tool_err("session_status", json!({ "session_id": first_id }));
    assert!(ambiguous.contains("ambiguous"), "{ambiguous}");
    assert!(
        ambiguous.contains(&first_cwd.display().to_string()),
        "{ambiguous}"
    );
    assert!(
        ambiguous.contains(&second_cwd.display().to_string()),
        "{ambiguous}"
    );

    let refused_close = mcp.call_tool_err("session_close", json!({ "session_id": first_id }));
    assert!(refused_close.contains("ambiguous"), "{refused_close}");
    let listed = mcp.call_tool_json("session_list", json!({}));
    let still_live = listed["sessions"]
        .as_array()
        .expect("sessions array")
        .iter()
        .filter(|session| session["live"] == true)
        .count();
    assert_eq!(
        still_live, 2,
        "an ambiguous close must not close either session"
    );
    mcp.close();
}
