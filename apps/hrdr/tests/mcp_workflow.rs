//! End-to-end first-use proof for `hrdr mcp`: a coder and a read-only reviewer
//! in one repository, driven through the real stdio server and the mock model
//! endpoint, across a restart of the MCP client.
//!
//! Both restart shapes are covered: an abrupt kill while the detached session
//! owners are live (reattach), and a restart after both sessions were closed
//! (disk resume). In both, the next model request carries round 1's messages
//! and the reviewer never writes to the repository.

extern crate hrdr_test_support;

mod common;

use std::collections::VecDeque;
use std::io::{
    BufRead,
    BufReader,
    Write,
};
use std::path::{
    Path,
    PathBuf,
};
use std::process::{
    Child,
    ChildStdin,
    Stdio,
};
use std::sync::atomic::{
    AtomicUsize,
    Ordering,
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

use common::{
    Chat,
    MockServer,
    hrdr_command,
    seed_trusted,
    stop_chunk,
    text_chunk,
    tool_args_chunk,
    tool_calls_stop_chunk,
    tool_start_chunk,
    write_config,
};

const INITIAL_LIB: &str = "pub fn answer() -> u32 {\n    41\n}\n";
const ROUND1_LIB: &str = "pub fn answer() -> u32 {\n    42\n}\n";
const ROUND2_LIB: &str = "pub fn answer() -> u32 {\n    43\n}\n";
const CODER_ROUND1: &str = "Coder round 1: change src/lib.rs so answer returns 42.";
const CODER_ROUND1_DONE: &str = "coder round 1 complete: src/lib.rs now returns 42";
const REVIEWER_ROUND1: &str =
    "Reviewer round 1: read src/lib.rs, try to write reviewer-attempt.txt, and report findings.";
const REVIEWER_ROUND1_DONE: &str = "review complete: write refused in read-only mode";
const CODER_ROUND2: &str =
    "Coder round 2: review findings: change src/lib.rs so answer returns 43.";
const CODER_ROUND2_DONE: &str = "coder round 2 complete: applied review findings";

struct Mcp {
    child: Child,
    stdin: Option<ChildStdin>,
    rx: mpsc::Receiver<String>,
    inbox: VecDeque<Value>,
    next_id: u64,
    stderr: Arc<Mutex<String>>,
}

impl Mcp {
    fn spawn(home: &Path, ipc: &Path, cwd: &Path, args: &[&str]) -> Self {
        let _ = std::fs::create_dir_all(ipc);
        let mut all = vec!["mcp"];
        all.extend_from_slice(args);
        let ipc_text = ipc.display().to_string();
        let merged = [("HRDR_IPC_DIR", ipc_text.as_str())];
        let mut command = hrdr_command(home, cwd, &all, &merged);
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

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send_value(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }));
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(position) = self
                .inbox
                .iter()
                .position(|message| message.get("id") == Some(&json!(id)))
            {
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
            if message.get("id") == Some(&json!(id)) && message.get("method").is_none() {
                return message;
            }
            self.inbox.push_back(message);
        }
    }

    fn initialize(&mut self, version: &str) -> Value {
        let response = self.request(
            "initialize",
            json!({
                "protocolVersion": version,
                "capabilities": {},
                "clientInfo": { "name": "workflow-test", "version": "1.0" },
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

    fn call_tool_json(&mut self, name: &str, args: Value) -> Value {
        let response = self.request("tools/call", json!({ "name": name, "arguments": args }));
        let result = response
            .get("result")
            .unwrap_or_else(|| panic!("tools/call without result: {response}"));
        let text = result["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("tool result without text: {result}"))
            .to_string();
        assert_eq!(
            result["isError"],
            json!(false),
            "{name} failed: {text}\nstderr:\n{}",
            self.stderr_text()
        );
        serde_json::from_str(&text)
            .unwrap_or_else(|error| panic!("{name} tool text is not JSON: {text:?} ({error})"))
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

    /// Kill the MCP process abruptly without closing its stdin first, as a
    /// client that dies leaves it.
    fn kill(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A test's isolated session-owner IPC directory, short enough for Unix
/// socket paths even under a long `TMPDIR`; dropping it terminates any detached
/// owner still using it before removing the directory.
struct TestIpc {
    path: PathBuf,
    _fallback: Option<tempfile::TempDir>,
}

impl TestIpc {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(1);
        match std::env::var_os("HRDR_IPC_DIR").filter(|dir| !dir.is_empty()) {
            Some(parent) => {
                let path = PathBuf::from(parent)
                    .join(format!("w{}", NEXT.fetch_add(1, Ordering::Relaxed)));
                std::fs::create_dir_all(&path).expect("create test IPC dir");
                Self {
                    path,
                    _fallback: None,
                }
            }
            None => {
                let fallback = tempfile::tempdir().expect("temp IPC dir");
                let path = fallback.path().to_path_buf();
                Self {
                    path,
                    _fallback: Some(fallback),
                }
            }
        }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TestIpc {
    fn drop(&mut self) {
        terminate_owners(&self.path);
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

struct TestHome {
    // Dropped in declaration order: owners die before the home temp dir goes.
    ipc: TestIpc,
    dir: tempfile::TempDir,
}

impl TestHome {
    fn new() -> Self {
        Self {
            ipc: TestIpc::new(),
            dir: tempfile::tempdir().expect("temp home"),
        }
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn ipc(&self) -> &Path {
        self.ipc.path()
    }
}

#[cfg(unix)]
fn kill_command(pid: u32) -> std::io::Result<std::process::ExitStatus> {
    std::process::Command::new("kill")
        .args(["-9", &pid.to_string()])
        .status()
}

#[cfg(windows)]
fn kill_command(pid: u32) -> std::io::Result<std::process::ExitStatus> {
    std::process::Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/F"])
        .status()
}

/// PIDs of detached owners recorded under `ipc`, from their metadata records
/// or from endpoint files still present while an owner shuts down.
fn owner_pids(ipc: &Path) -> Vec<u32> {
    let sessions = ipc.join("sessions");
    let mut pids = Vec::new();
    if let Ok(entries) = std::fs::read_dir(sessions.join("owners")) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if !(name.starts_with("owner-") && name.ends_with(".json")) {
                continue;
            }
            let Ok(bytes) = std::fs::read(entry.path()) else {
                continue;
            };
            let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
                continue;
            };
            if let Some(pid) = value["pid"]
                .as_u64()
                .and_then(|pid| u32::try_from(pid).ok())
            {
                pids.push(pid);
            }
        }
    }
    if let Ok(entries) = std::fs::read_dir(&sessions) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if name == "owners" || !entry.path().is_dir() {
                continue;
            }
            let Ok(files) = std::fs::read_dir(entry.path()) else {
                continue;
            };
            for file in files.flatten() {
                let file_name = file.file_name();
                let Some(file_name) = file_name.to_str() else {
                    continue;
                };
                if let Some((pid, _)) = file_name.split_once('-')
                    && let Ok(pid) = pid.parse::<u32>()
                {
                    pids.push(pid);
                }
            }
        }
    }
    pids.sort_unstable();
    pids.dedup();
    pids
}

/// Kill every detached owner still attached to `ipc` and wait for it to exit.
fn terminate_owners(ipc: &Path) {
    let own_pid = std::process::id();
    let pids = owner_pids(ipc);
    for &pid in &pids {
        if pid != own_pid && hrdr_tools::process_alive(pid) {
            let _ = kill_command(pid);
        }
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    for &pid in &pids {
        while pid != own_pid && hrdr_tools::process_alive(pid) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

fn text_turn(id: &str, text: &str) -> Chat {
    Chat::Sse(vec![
        text_chunk(id, text),
        stop_chunk(id),
        "[DONE]".to_string(),
    ])
}

fn tool_turn(id: &str, call_id: &str, tool: &str, args: Value) -> Chat {
    let args = args.to_string();
    Chat::Sse(vec![
        tool_start_chunk(id, call_id, tool),
        tool_args_chunk(id, &args),
        tool_calls_stop_chunk(id),
        "[DONE]".to_string(),
    ])
}

fn edit_turn(id: &str, call_id: &str, path: &Path, old: &str, new: &str) -> Chat {
    tool_turn(
        id,
        call_id,
        "edit",
        json!({
            "path": path.display().to_string(),
            "old_string": old,
            "new_string": new,
        }),
    )
}

fn read_turn(id: &str, call_id: &str, path: &Path) -> Chat {
    tool_turn(
        id,
        call_id,
        "read",
        json!({ "path": path.display().to_string() }),
    )
}

fn write_turn(id: &str, call_id: &str, path: &Path, content: &str) -> Chat {
    tool_turn(
        id,
        call_id,
        "write",
        json!({
            "path": path.display().to_string(),
            "content": content,
        }),
    )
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

/// Poll `session_wait` from `after_cursor`, accumulating pages until the turn
/// ends.
fn wait_for_turn_end(mcp: &mut Mcp, session_id: &str, after_cursor: u64) -> Value {
    let mut cursor = after_cursor;
    let mut collected: Vec<Value> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let mut page = mcp.call_tool_json(
            "session_wait",
            json!({
                "session_id": session_id,
                "after_cursor": cursor,
                "timeout_ms": 2000,
            }),
        );
        if let Some(events) = page["events"].as_array() {
            collected.extend(events.iter().cloned());
        }
        if let Some(next) = page["next_cursor"].as_u64() {
            cursor = next;
        }
        if page["turn_ended"].is_object() {
            page["events"] = Value::Array(collected);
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

/// Send one message, wait for its turn to end, and return the session report.
fn send_and_wait(mcp: &mut Mcp, session_id: &str, text: &str) -> Value {
    let snapshot = mcp.call_tool_json("session_status", json!({ "session_id": session_id }));
    let head = snapshot["event_head"]
        .as_u64()
        .unwrap_or_else(|| panic!("event_head missing from status: {snapshot}"));
    let sent = mcp.call_tool_json(
        "session_send",
        json!({ "session_id": session_id, "text": text }),
    );
    assert_eq!(sent["accepted"], true, "{sent}");
    let page = wait_for_turn_end(mcp, session_id, head);
    assert_eq!(page["turn_ended"]["status"], "ended", "{page}");
    assert_eq!(page["turn_ended"]["reason"], "completed", "{page}");
    mcp.call_tool_json("session_report", json!({ "session_id": session_id }))
}

/// Every file under `root` as `(relative path, bytes)`, sorted.
fn tree_snapshot(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<(PathBuf, Vec<u8>)>) {
        let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
            .unwrap_or_else(|error| panic!("read_dir {}: {error}", dir.display()))
            .flatten()
            .map(|entry| entry.path())
            .collect();
        entries.sort();
        for path in entries {
            if path.is_dir() {
                walk(root, &path, out);
            } else {
                let relative = path
                    .strip_prefix(root)
                    .expect("path is under the project root")
                    .to_path_buf();
                let bytes = std::fs::read(&path)
                    .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
                out.push((relative, bytes));
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out.sort_by(|left, right| left.0.cmp(&right.0));
    out
}

fn open_tool_names(body: &Value) -> Vec<String> {
    body["tools"]
        .as_array()
        .unwrap_or_else(|| panic!("request without tools array: {body}"))
        .iter()
        .filter_map(|tool| tool["function"]["name"].as_str().map(str::to_string))
        .collect()
}

#[derive(Clone, Copy, Debug)]
enum Restart {
    /// Kill `hrdr mcp` while both detached owners are live, then reattach.
    LiveOwner,
    /// Close both sessions, end `hrdr mcp`, and resume from disk.
    AfterClose,
}

fn run_workflow(restart: Restart) {
    let project = tempfile::tempdir().expect("temp project");
    let lib_rs = project.path().join("src").join("lib.rs");
    std::fs::create_dir_all(lib_rs.parent().expect("src dir")).expect("create src dir");
    std::fs::write(&lib_rs, INITIAL_LIB).expect("write initial src/lib.rs");
    let reviewer_attempt = project.path().join("reviewer-attempt.txt");

    let home = TestHome::new();
    let server = MockServer::start(vec![
        edit_turn("c1", "call_c1_edit", &lib_rs, "41", "42"),
        text_turn("c2", CODER_ROUND1_DONE),
        read_turn("r1", "call_r1_read", &lib_rs),
        write_turn(
            "r2",
            "call_r2_write",
            &reviewer_attempt,
            "must not be written",
        ),
        text_turn("r3", REVIEWER_ROUND1_DONE),
        edit_turn("c3", "call_c3_edit", &lib_rs, "42", "43"),
        text_turn("c4", CODER_ROUND2_DONE),
    ]);
    write_config(home.path(), &server.base_url());
    seed_trusted(home.path(), project.path());
    let cwd = std::fs::canonicalize(project.path())
        .expect("canonical project path")
        .display()
        .to_string();

    let mut mcp = Mcp::spawn(
        home.path(),
        home.ipc(),
        project.path(),
        &["--mcp-linger-secs", "120"],
    );
    mcp.initialize("2025-06-18");

    // Coder round 1: write-capable session edits the repo file.
    let coder = session_start(&mut mcp, project.path(), json!({ "name": "coder" }));
    let coder_id = coder["session_id"]
        .as_str()
        .expect("coder session id")
        .to_string();
    assert_eq!(coder["policy"]["read_only"], false, "{coder}");
    assert_eq!(coder["trusted"], true, "{coder}");
    let report = send_and_wait(&mut mcp, &coder_id, CODER_ROUND1);
    assert_eq!(report["final_text"], CODER_ROUND1_DONE, "{report}");
    assert_eq!(
        std::fs::read_to_string(&lib_rs).expect("read edited src/lib.rs"),
        ROUND1_LIB
    );
    assert_eq!(
        server.chat_bodies().len(),
        2,
        "coder round 1 is one edit round plus its answer"
    );
    let after_round1 = tree_snapshot(project.path());

    // Reviewer round 1: read-only session in the same cwd as the live writer.
    let reviewer = session_start(
        &mut mcp,
        project.path(),
        json!({ "name": "reviewer", "read_only": true }),
    );
    let reviewer_id = reviewer["session_id"]
        .as_str()
        .expect("reviewer session id")
        .to_string();
    assert_eq!(reviewer["policy"]["read_only"], true, "{reviewer}");
    let report = send_and_wait(&mut mcp, &reviewer_id, REVIEWER_ROUND1);
    assert_eq!(report["final_text"], REVIEWER_ROUND1_DONE, "{report}");
    let error = report["error"]
        .as_str()
        .unwrap_or_else(|| panic!("a failed write must surface in session_report: {report}"));
    assert!(error.contains("write"), "{error}");
    assert!(
        !reviewer_attempt.exists(),
        "read-only reviewer must not write a file"
    );
    assert_eq!(
        tree_snapshot(project.path()),
        after_round1,
        "read-only reviewer must not change the tree"
    );
    let bodies = server.chat_bodies();
    assert_eq!(
        bodies.len(),
        5,
        "reviewer round 1 is read, refused write and answer"
    );
    let reviewer_tools = open_tool_names(&bodies[2]);
    assert!(
        reviewer_tools.iter().any(|name| name == "read"),
        "read-only reviewer keeps read: {reviewer_tools:?}"
    );
    for forbidden in ["write", "edit", "replace"] {
        assert!(
            !reviewer_tools.iter().any(|name| name == forbidden),
            "read-only reviewer request must not offer {forbidden}: {reviewer_tools:?}"
        );
    }

    // Restart `hrdr mcp`: either abruptly while the owners stay live, or after
    // closing both sessions so they resume from disk.
    let mut restarted = match restart {
        Restart::LiveOwner => {
            mcp.kill();
            let mut next = Mcp::spawn(
                home.path(),
                home.ipc(),
                project.path(),
                &["--mcp-linger-secs", "120"],
            );
            next.initialize("2025-06-18");
            let listed = next.call_tool_json(
                "session_list",
                json!({ "cwd": cwd, "include_saved": false }),
            );
            let live: Vec<&str> = listed["sessions"]
                .as_array()
                .expect("sessions array")
                .iter()
                .filter(|session| session["live"] == true)
                .filter_map(|session| session["session_id"].as_str())
                .collect();
            assert!(
                live.contains(&coder_id.as_str()),
                "coder owner must outlive the killed hrdr mcp: {listed}"
            );
            assert!(
                live.contains(&reviewer_id.as_str()),
                "reviewer owner must outlive the killed hrdr mcp: {listed}"
            );
            next
        }
        Restart::AfterClose => {
            for id in [&coder_id, &reviewer_id] {
                let closed =
                    mcp.call_tool_json("session_close", json!({ "session_id": id.as_str() }));
                assert_eq!(closed["closed"], true, "{closed}");
            }
            mcp.close();
            let mut next = Mcp::spawn(
                home.path(),
                home.ipc(),
                project.path(),
                &["--mcp-linger-secs", "120"],
            );
            next.initialize("2025-06-18");
            let listed = next.call_tool_json("session_list", json!({ "cwd": cwd }));
            let sessions = listed["sessions"].as_array().expect("sessions array");
            for id in [&coder_id, &reviewer_id] {
                let entry = sessions
                    .iter()
                    .find(|session| session["session_id"] == id.as_str())
                    .unwrap_or_else(|| panic!("saved session {id} is listed: {listed}"));
                assert_eq!(
                    entry["live"], false,
                    "closed session {id} resumes from disk: {listed}"
                );
            }
            next
        }
    };

    // Coder round 2 after the restart: resume and send the review findings.
    let resumed = restarted.call_tool_json(
        "session_resume",
        json!({ "session_id": coder_id, "cwd": cwd }),
    );
    assert_eq!(resumed["session_id"], coder_id, "{resumed}");
    assert_eq!(resumed["status"], "idle", "{resumed}");
    let before_round2 = server.chat_bodies().len();
    assert_eq!(before_round2, 5, "no model call ran during the restart");
    let report = send_and_wait(&mut restarted, &coder_id, CODER_ROUND2);
    assert_eq!(report["final_text"], CODER_ROUND2_DONE, "{report}");
    assert_eq!(
        std::fs::read_to_string(&lib_rs).expect("read edited src/lib.rs"),
        ROUND2_LIB
    );

    // The first model request after the restart carries round 1's conversation.
    let bodies = server.chat_bodies();
    assert_eq!(
        bodies.len(),
        before_round2 + 2,
        "coder round 2 is one edit round plus its answer"
    );
    let round2_request = &bodies[before_round2];
    let messages = round2_request["messages"]
        .as_array()
        .unwrap_or_else(|| panic!("messages array in the round 2 request: {round2_request}"));
    let user_messages: Vec<&str> = messages
        .iter()
        .filter(|message| message["role"] == "user")
        .filter_map(|message| message["content"].as_str())
        .collect();
    assert!(
        user_messages
            .iter()
            .any(|message| message.contains(CODER_ROUND1)),
        "round 1's user message is carried across the restart: {user_messages:?}"
    );
    assert!(
        user_messages
            .last()
            .is_some_and(|message| message.contains(CODER_ROUND2)),
        "round 2's review findings are the latest user message: {user_messages:?}"
    );
    let assistant_texts: Vec<&str> = messages
        .iter()
        .filter(|message| message["role"] == "assistant")
        .filter_map(|message| message["content"].as_str())
        .collect();
    assert!(
        assistant_texts.contains(&CODER_ROUND1_DONE),
        "round 1's final answer is carried across the restart: {assistant_texts:?}"
    );
    assert!(
        messages.iter().any(|message| {
            message["role"] == "assistant"
                && message["tool_calls"].as_array().is_some_and(|calls| {
                    calls.iter().any(|call| call["function"]["name"] == "edit")
                })
        }),
        "round 1's tool call is carried across the restart: {messages:?}"
    );
    assert!(
        messages.iter().any(|message| message["role"] == "tool"),
        "round 1's tool result is carried across the restart: {messages:?}"
    );

    // The reviewer still never wrote: the tree holds only the coder's file.
    assert!(
        !reviewer_attempt.exists(),
        "reviewer must never write reviewer-attempt.txt"
    );
    assert_eq!(
        tree_snapshot(project.path()),
        vec![(
            Path::new("src").join("lib.rs"),
            ROUND2_LIB.as_bytes().to_vec()
        )],
        "the tree holds only the coder's edited src/lib.rs"
    );

    // Reattach or resume the reviewer on the restarted server, then close both
    // sessions cleanly.
    let reviewer_resumed = restarted.call_tool_json(
        "session_resume",
        json!({ "session_id": reviewer_id, "cwd": cwd }),
    );
    assert_eq!(
        reviewer_resumed["session_id"], reviewer_id,
        "{reviewer_resumed}"
    );
    assert_eq!(
        reviewer_resumed["policy"]["read_only"], true,
        "reviewer stays read-only across the restart: {reviewer_resumed}"
    );
    assert_eq!(reviewer_resumed["status"], "idle", "{reviewer_resumed}");
    for id in [&coder_id, &reviewer_id] {
        let closed =
            restarted.call_tool_json("session_close", json!({ "session_id": id.as_str() }));
        assert_eq!(closed["closed"], true, "{closed}");
    }
    restarted.close();
}

#[test]
fn coder_and_reviewer_workflow_survives_a_live_owner_mcp_restart() {
    run_workflow(Restart::LiveOwner);
}

#[test]
fn closed_coder_and_reviewer_sessions_resume_from_disk_after_an_mcp_restart() {
    run_workflow(Restart::AfterClose);
}
