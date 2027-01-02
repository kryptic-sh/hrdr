//! Session lifetime: creating, listing, loading and resuming sessions,
//! closing them, and the transcripts that outlive a process.

use std::path::{
    Path,
    PathBuf,
};
use std::sync::{
    Arc,
    Mutex,
    PoisonError,
};
use std::time::Duration;

use hrdr_agent::acp::{
    AcpError,
    ContentBlock,
    PermissionOutcome,
};
use serde_json::{
    Value,
    json,
};
use tokio::io::{
    AsyncBufReadExt,
    AsyncWriteExt,
    BufReader,
};
use tokio::process::Child;
use tokio::task::JoinHandle;
use tokio::time::timeout;

use crate::common::{
    Chat,
    MockServer,
    stop_chunk,
    text_chunk,
    tool_args_chunk,
    tool_calls_stop_chunk,
    tool_start_chunk,
    write_config_with,
};
use crate::harness::{
    assert_rpc_error,
    isolated_command,
    message_text,
    runtime,
    seed_trusted_dirs,
    session_updates,
    setup_project,
    spawn_acp,
    streamed_message_text,
};

#[test]
fn session_new_refuses_relative_missing_and_untrusted_cwd() {
    hrdr_test_support::with_test_env(|tmp| {
        let server = MockServer::start(Vec::new());
        let project = setup_project(tmp.path(), &server);
        runtime().block_on(async {
            let process = spawn_acp(tmp.path(), &project).await;
            process.client.initialize().await.expect("initialize");

            let error = process
                .client
                .session_new(Path::new("relative/dir"))
                .await
                .expect_err("a relative cwd is refused");
            assert_rpc_error(error, -32602, "absolute");

            let missing = project.join("does-not-exist");
            let error = process
                .client
                .session_new(&missing)
                .await
                .expect_err("a missing cwd is refused");
            assert_rpc_error(error, -32602, "cannot be resolved");

            let untrusted = tmp.path().join("untrusted");
            std::fs::create_dir_all(&untrusted).expect("untrusted dir");
            let error = process
                .client
                .session_new(&untrusted)
                .await
                .expect_err("an untrusted cwd is refused");
            assert_rpc_error(error, -32602, "is not a trusted directory");

            process.finish().await;
        });
    });
}

#[test]
fn session_new_refuses_client_mcp_servers() {
    hrdr_test_support::with_test_env(|tmp| {
        let server = MockServer::start(Vec::new());
        let project = setup_project(tmp.path(), &server);
        runtime().block_on(async {
            let process = spawn_acp(tmp.path(), &project).await;
            process.client.initialize().await.expect("initialize");
            let error = process
                .client
                .session_new_with_options(
                    &project,
                    vec![json!({ "name": "client-server", "command": "true" })],
                    None,
                )
                .await
                .expect_err("client mcpServers are refused");
            assert_rpc_error(error, -32602, "mcpServers");
            process.finish().await;
        });
    });
}

#[test]
fn sessions_in_different_directories_with_the_same_basename_get_distinct_ids() {
    hrdr_test_support::with_test_env(|tmp| {
        let server = MockServer::start(vec![
            Chat::Sse(vec![
                text_chunk("same-a", "first answer"),
                stop_chunk("same-a"),
                "[DONE]".to_string(),
            ]),
            Chat::Sse(vec![
                text_chunk("same-b", "second answer"),
                stop_chunk("same-b"),
                "[DONE]".to_string(),
            ]),
        ]);
        let root = tmp.path();
        let first_dir = root.join("one").join("shared");
        let second_dir = root.join("two").join("shared");
        std::fs::create_dir_all(&first_dir).expect("first project");
        std::fs::create_dir_all(&second_dir).expect("second project");
        write_config_with(&root.join("config"), &server.base_url(), "");
        seed_trusted_dirs(&root.join("data"), &[&first_dir, &second_dir]);
        runtime().block_on(async {
            let process = spawn_acp(root, &first_dir).await;
            process.client.initialize().await.expect("initialize");
            let first = process
                .client
                .session_new(&first_dir)
                .await
                .expect("first session/new");
            let second = process
                .client
                .session_new(&second_dir)
                .await
                .expect("second session/new");
            assert_ne!(first.session_id, second.session_id);

            let mut updates = Vec::new();
            let result = process
                .client
                .session_prompt(
                    &first.session_id,
                    vec![ContentBlock::text("first prompt")],
                    |notification| updates.push(notification),
                    |_| async { PermissionOutcome::Cancelled },
                )
                .await
                .expect("first session/prompt");
            assert_eq!(result.stop_reason, "end_turn");
            assert!(
                updates
                    .iter()
                    .all(|notification| notification.session_id == first.session_id),
                "{updates:?}"
            );
            assert!(message_text(&updates).contains("first answer"));

            let mut updates = Vec::new();
            let result = process
                .client
                .session_prompt(
                    &second.session_id,
                    vec![ContentBlock::text("second prompt")],
                    |notification| updates.push(notification),
                    |_| async { PermissionOutcome::Cancelled },
                )
                .await
                .expect("second session/prompt");
            assert_eq!(result.stop_reason, "end_turn");
            assert!(
                updates
                    .iter()
                    .all(|notification| notification.session_id == second.session_id),
                "{updates:?}"
            );
            assert!(message_text(&updates).contains("second answer"));
            process.finish().await;
        });
    });
}

fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// The saved session snapshot (`.json`) and transcript (`.jsonl`) under
/// `root`'s data dir, for a test that has created exactly one session.
fn saved_session_files(root: &Path) -> (PathBuf, PathBuf) {
    let mut snapshots = Vec::new();
    let mut transcripts = Vec::new();
    let mut stack = vec![root.join("data").join("hrdr").join("sessions")];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|ext| ext == "json") {
                snapshots.push(path);
            } else if path.extension().is_some_and(|ext| ext == "jsonl") {
                transcripts.push(path);
            }
        }
    }
    assert_eq!(snapshots.len(), 1, "one session snapshot: {snapshots:?}");
    assert_eq!(
        transcripts.len(),
        1,
        "one session transcript: {transcripts:?}"
    );
    (snapshots.remove(0), transcripts.remove(0))
}

fn text_turn(id: &str, text: &str) -> Chat {
    Chat::Sse(vec![
        text_chunk(id, text),
        stop_chunk(id),
        "[DONE]".to_string(),
    ])
}

#[test]
fn a_second_process_lists_and_loads_a_saved_session_replaying_history() {
    hrdr_test_support::with_test_env(|tmp| {
        let write_args = json!({
            "path": "note.txt",
            "content": "written by the first turn",
        })
        .to_string();
        let server = MockServer::start(vec![
            Chat::Sse(vec![
                tool_start_chunk("write-1", "call_1", "write"),
                tool_args_chunk("write-1", &write_args),
                tool_calls_stop_chunk("write-1"),
                "[DONE]".to_string(),
            ]),
            text_turn("answer-1", "first answer"),
            text_turn("answer-2", "second answer"),
        ]);
        let project = setup_project(tmp.path(), &server);
        let note = project.join("note.txt");
        runtime().block_on(async {
            let first = spawn_acp(tmp.path(), &project).await;
            first.client.initialize().await.expect("initialize");
            let session = first
                .client
                .session_new(&project)
                .await
                .expect("session/new");
            let session_id = session.session_id.clone();
            let result = first
                .client
                .session_prompt(
                    &session_id,
                    vec![ContentBlock::text("write the note")],
                    |_| {},
                    |_| async { PermissionOutcome::Cancelled },
                )
                .await
                .expect("session/prompt");
            assert_eq!(result.stop_reason, "end_turn");
            assert_eq!(
                std::fs::read_to_string(&note).expect("the first turn wrote the note"),
                "written by the first turn"
            );
            first
                .client
                .session_close(&session_id)
                .await
                .expect("session/close");
            first.finish().await;

            // A replayed tool call that re-ran would put the note back.
            std::fs::remove_file(&note).expect("remove the note");
            let chats_after_first = server.chat_bodies().len();
            assert_eq!(
                chats_after_first, 2,
                "one tool-call request plus the answer request"
            );

            let second = spawn_acp(tmp.path(), &project).await;
            second.client.initialize().await.expect("initialize");
            let listed = second
                .client
                .session_list(Some(&project), None)
                .await
                .expect("session/list");
            assert_eq!(listed.sessions.len(), 1, "{listed:?}");
            let entry = &listed.sessions[0];
            assert_eq!(
                entry.session_id, session_id,
                "the ACP session id is stable across processes"
            );
            assert_eq!(entry.cwd, hrdr_tools::wire_path(&canonical(&project), true));
            assert!(
                entry
                    .updated_at
                    .as_deref()
                    .is_some_and(|stamp| stamp.starts_with("20")),
                "a saved session carries an ISO 8601 time: {entry:?}"
            );
            assert_eq!(listed.next_cursor, None);
            let error = second
                .client
                .session_list(Some(Path::new("relative/dir")), None)
                .await
                .expect_err("a relative cwd filter is refused");
            assert_rpc_error(error, -32602, "absolute");
            let elsewhere = tmp.path().join("untrusted-listing");
            std::fs::create_dir_all(&elsewhere).expect("other dir");
            let listed = second
                .client
                .session_list(Some(&elsewhere), None)
                .await
                .expect("listing another directory is not a session start");
            assert!(listed.sessions.is_empty(), "{listed:?}");

            second
                .client
                .session_load(&session_id, &project)
                .await
                .expect("session/load");
            assert_eq!(
                server.chat_bodies().len(),
                chats_after_first,
                "session/load asked the model again"
            );
            assert!(!note.exists(), "session/load re-ran the write tool");

            let updates = session_updates(&second, &session_id);
            let tool_call = updates
                .iter()
                .find(|frame| frame["params"]["update"]["sessionUpdate"] == json!("tool_call"))
                .unwrap_or_else(|| {
                    panic!("the replayed history carried no tool call: {updates:?}")
                });
            assert_eq!(tool_call["params"]["update"]["toolCallId"], json!("call_1"));
            assert!(
                tool_call["params"]["update"]["title"]
                    .as_str()
                    .is_some_and(|title| title.contains("note.txt")),
                "{tool_call}"
            );
            assert!(
                updates.iter().any(|frame| {
                    frame["params"]["update"]["sessionUpdate"] == json!("tool_call_update")
                        && frame["params"]["update"]["toolCallId"] == json!("call_1")
                        && frame["params"]["update"]["status"] == json!("completed")
                }),
                "the replayed tool call was settled as completed: {updates:?}"
            );
            let replayed = streamed_message_text(&second, &session_id);
            assert!(replayed.contains("first answer"), "{replayed}");

            // The loaded session takes a new turn.
            let result = second
                .client
                .session_prompt(
                    &session_id,
                    vec![ContentBlock::text("and again")],
                    |_| {},
                    |_| async { PermissionOutcome::Cancelled },
                )
                .await
                .expect("session/prompt after session/load");
            assert_eq!(result.stop_reason, "end_turn");
            let text = streamed_message_text(&second, &session_id);
            assert!(text.contains("second answer"), "{text}");
            second.finish().await;
        });
    });
}

#[test]
fn session_resume_restores_a_saved_session_without_replaying_history() {
    hrdr_test_support::with_test_env(|tmp| {
        let server = MockServer::start(vec![
            text_turn("answer-1", "first answer"),
            text_turn("answer-2", "second answer"),
        ]);
        let project = setup_project(tmp.path(), &server);
        runtime().block_on(async {
            let first = spawn_acp(tmp.path(), &project).await;
            first.client.initialize().await.expect("initialize");
            let session = first
                .client
                .session_new(&project)
                .await
                .expect("session/new");
            let session_id = session.session_id.clone();
            let result = first
                .client
                .session_prompt(
                    &session_id,
                    vec![ContentBlock::text("first question")],
                    |_| {},
                    |_| async { PermissionOutcome::Cancelled },
                )
                .await
                .expect("session/prompt");
            assert_eq!(result.stop_reason, "end_turn");
            first
                .client
                .session_close(&session_id)
                .await
                .expect("session/close");
            first.finish().await;

            let second = spawn_acp(tmp.path(), &project).await;
            second.client.initialize().await.expect("initialize");
            second
                .client
                .session_resume(&session_id, &project)
                .await
                .expect("session/resume");
            assert!(
                session_updates(&second, &session_id).is_empty(),
                "session/resume replayed history: {:?}",
                session_updates(&second, &session_id)
            );

            let result = second
                .client
                .session_prompt(
                    &session_id,
                    vec![ContentBlock::text("second question")],
                    |_| {},
                    |_| async { PermissionOutcome::Cancelled },
                )
                .await
                .expect("session/prompt after session/resume");
            assert_eq!(result.stop_reason, "end_turn");
            assert!(
                streamed_message_text(&second, &session_id).contains("second answer"),
                "{:?}",
                session_updates(&second, &session_id)
            );
            let bodies = server.chat_bodies();
            assert_eq!(bodies.len(), 2, "{bodies:?}");
            assert!(
                bodies[1].to_string().contains("first answer"),
                "the resumed session carried its saved context: {}",
                bodies[1]
            );
            second.finish().await;
        });
    });
}

#[test]
fn session_close_cancels_an_active_turn_and_is_idempotent() {
    hrdr_test_support::with_test_env(|tmp| {
        let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let server = MockServer::start(vec![Chat::GatedOnRequest {
            arrived: arrived_tx,
            release: release_rx,
            lines: vec![
                text_chunk("mock-close", "partial"),
                stop_chunk("mock-close"),
                "[DONE]".to_string(),
            ],
        }]);
        let project = setup_project(tmp.path(), &server);
        runtime().block_on(async {
            let process = spawn_acp(tmp.path(), &project).await;
            process.client.initialize().await.expect("initialize");
            let session = process
                .client
                .session_new(&project)
                .await
                .expect("session/new");
            let client = Arc::clone(&process.client);
            let session_id = session.session_id.clone();
            let prompt_task = tokio::spawn(async move {
                client
                    .session_prompt(
                        &session_id,
                        vec![ContentBlock::text("wait for the model")],
                        |_| {},
                        |_| async { PermissionOutcome::Cancelled },
                    )
                    .await
            });
            tokio::task::spawn_blocking(move || arrived_rx.recv_timeout(Duration::from_secs(20)))
                .await
                .expect("arrival watcher")
                .expect("model request reached the mock");

            process
                .client
                .session_close(&session.session_id)
                .await
                .expect("session/close");
            let result = timeout(Duration::from_secs(20), prompt_task)
                .await
                .expect("prompt settles")
                .expect("prompt task")
                .expect("prompt response");
            assert_eq!(
                result.stop_reason, "cancelled",
                "session/close ends the active turn as cancelled"
            );

            // Idempotent: closing again, and closing an id this process never
            // opened, both succeed with `{}`.
            process
                .client
                .session_close(&session.session_id)
                .await
                .expect("session/close twice");
            process
                .client
                .session_close("no-such-session")
                .await
                .expect("closing an unknown session succeeds");
            let error = process
                .client
                .session_close("")
                .await
                .expect_err("an empty sessionId is refused");
            assert_rpc_error(error, -32602, "sessionId");

            // The closed session's lock is released, so it loads again here.
            process
                .client
                .session_load(&session.session_id, &project)
                .await
                .expect("the closed session loads again");
            let _ = release_tx.send(());
            process.finish().await;
        });
    });
}

#[test]
fn a_torn_transcript_still_loads_and_a_corrupt_snapshot_is_a_clean_error() {
    hrdr_test_support::with_test_env(|tmp| {
        let server = MockServer::start(vec![text_turn("saved-1", "saved answer")]);
        let project = setup_project(tmp.path(), &server);
        runtime().block_on(async {
            let first = spawn_acp(tmp.path(), &project).await;
            first.client.initialize().await.expect("initialize");
            let session = first
                .client
                .session_new(&project)
                .await
                .expect("session/new");
            let session_id = session.session_id.clone();
            let result = first
                .client
                .session_prompt(
                    &session_id,
                    vec![ContentBlock::text("hello")],
                    |_| {},
                    |_| async { PermissionOutcome::Cancelled },
                )
                .await
                .expect("session/prompt");
            assert_eq!(result.stop_reason, "end_turn");
            first
                .client
                .session_close(&session_id)
                .await
                .expect("session/close");
            first.finish().await;

            let (snapshot, transcript) = saved_session_files(tmp.path());
            let mut torn = std::fs::read_to_string(&transcript).expect("read transcript");
            torn.push_str("{\"t\":\"text\",\"chunk\":\"cut off mid-writ");
            std::fs::write(&transcript, torn).expect("write torn transcript");

            let second = spawn_acp(tmp.path(), &project).await;
            second.client.initialize().await.expect("initialize");
            second
                .client
                .session_load(&session_id, &project)
                .await
                .expect("a torn transcript line does not fail the load");
            let replayed = streamed_message_text(&second, &session_id);
            assert!(replayed.contains("saved answer"), "{replayed}");
            second.finish().await;

            std::fs::write(&snapshot, "{ not a session").expect("corrupt the snapshot");
            let third = spawn_acp(tmp.path(), &project).await;
            third.client.initialize().await.expect("initialize");
            let error = third
                .client
                .session_load(&session_id, &project)
                .await
                .expect_err("a corrupt snapshot is refused");
            match error {
                AcpError::Rpc(rpc) => assert_eq!(rpc.code, -32603, "{rpc:?}"),
                other => panic!("expected an RPC error, got {other}"),
            }
            // The refused load leaves the server serving.
            third
                .client
                .session_list(Some(&project), None)
                .await
                .expect("session/list still answers after a refused load");
            third.finish().await;
        });
    });
}

/// A `hrdr mcp` child driven over its stdio JSON-RPC for one test.
struct McpChild {
    child: Child,
    stdin: tokio::process::ChildStdin,
    lines: tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    next_id: u64,
    stderr: Arc<Mutex<String>>,
    stderr_task: JoinHandle<()>,
}

impl McpChild {
    /// Spawn `hrdr mcp` sharing the test's isolated home under `root`, with
    /// `ipc` as its owner-socket directory: a unix socket path must fit
    /// `SUN_LEN`, which a directory inside the temp home can exceed.
    async fn spawn(root: &Path, project: &Path, ipc: &Path) -> Self {
        let mut command = isolated_command(root, project, &["mcp"]);
        command.env("HRDR_IPC_DIR", ipc);
        let mut child = command.spawn().expect("spawn hrdr mcp");
        let stdin = child.stdin.take().expect("stdin pipe");
        let stdout = child.stdout.take().expect("stdout pipe");
        let stderr = child.stderr.take().expect("stderr pipe");
        let stderr_buf = Arc::new(Mutex::new(String::new()));
        let sink = Arc::clone(&stderr_buf);
        let stderr_task = tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let mut buf = sink.lock().unwrap_or_else(PoisonError::into_inner);
                buf.push_str(&line);
                buf.push('\n');
            }
        });
        Self {
            child,
            stdin,
            lines: BufReader::new(stdout).lines(),
            next_id: 1,
            stderr: stderr_buf,
            stderr_task,
        }
    }

    fn stderr_text(&self) -> String {
        self.stderr
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    async fn notify(&mut self, method: &str) {
        let frame = json!({ "jsonrpc": "2.0", "method": method });
        self.stdin
            .write_all(format!("{frame}\n").as_bytes())
            .await
            .expect("write mcp notification");
        self.stdin.flush().await.expect("flush mcp notification");
    }

    async fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let frame = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        self.stdin
            .write_all(format!("{frame}\n").as_bytes())
            .await
            .expect("write mcp request");
        self.stdin.flush().await.expect("flush mcp request");
        loop {
            let line = timeout(Duration::from_secs(30), self.lines.next_line())
                .await
                .unwrap_or_else(|_| {
                    panic!(
                        "timed out waiting for the hrdr mcp reply to {method}\nstderr:\n{}",
                        self.stderr_text()
                    )
                })
                .unwrap_or_else(|error| panic!("read hrdr mcp stdout: {error}"))
                .unwrap_or_else(|| {
                    panic!(
                        "hrdr mcp closed stdout before replying to {method}\nstderr:\n{}",
                        self.stderr_text()
                    )
                });
            let value: Value = serde_json::from_str(&line).unwrap_or_else(|error| {
                panic!("hrdr mcp stdout line is not JSON-RPC: {line:?} ({error})")
            });
            if value.get("id") == Some(&json!(id)) && value.get("method").is_none() {
                return value;
            }
        }
    }

    async fn call_tool(&mut self, name: &str, args: Value) -> Value {
        let reply = self
            .request("tools/call", json!({ "name": name, "arguments": args }))
            .await;
        let result = reply
            .get("result")
            .unwrap_or_else(|| panic!("tools/call {name} without a result: {reply}"));
        let text = result["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("tools/call {name} returned no text block: {result}"));
        serde_json::from_str(text).unwrap_or_else(|error| {
            panic!("tools/call {name} payload is not JSON: {text} ({error})")
        })
    }

    async fn finish(mut self) {
        let _ = self.stdin.shutdown().await;
        let status = timeout(Duration::from_secs(30), self.child.wait())
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "timed out waiting for hrdr mcp to exit\nstderr:\n{}",
                    self.stderr_text()
                )
            })
            .expect("wait hrdr mcp");
        assert!(
            status.success(),
            "hrdr mcp exited with {status}\nstderr:\n{}",
            self.stderr_text()
        );
        let _ = timeout(Duration::from_secs(5), &mut self.stderr_task).await;
    }
}

/// A session started by `hrdr mcp`, closed in it, loads in `hrdr acp` and its
/// history replays without re-running anything.
#[test]
fn a_session_started_by_hrdr_mcp_loads_in_hrdr_acp() {
    hrdr_test_support::with_test_env(|tmp| {
        let server = MockServer::start(vec![text_turn("mcp-1", "mcp session answer")]);
        let project = setup_project(tmp.path(), &server);
        runtime().block_on(async {
            let ipc = hrdr_test_support::ipc_tempdir();
            let mut mcp = McpChild::spawn(tmp.path(), &project, ipc.path()).await;
            let init = mcp
                .request(
                    "initialize",
                    json!({
                        "protocolVersion": "2025-06-18",
                        "capabilities": {},
                        "clientInfo": { "name": "acp-server-test", "version": "1.0" },
                    }),
                )
                .await;
            assert!(init.get("result").is_some(), "{init}");
            mcp.notify("notifications/initialized").await;
            let started = mcp
                .call_tool(
                    "session_start",
                    json!({ "cwd": project.display().to_string() }),
                )
                .await;
            let mcp_session_id = started["session_id"]
                .as_str()
                .unwrap_or_else(|| panic!("session_start returned no id: {started}"))
                .to_string();
            mcp.call_tool(
                "session_send",
                json!({ "session_id": mcp_session_id, "text": "mcp prompt" }),
            )
            .await;
            let mut cursor = 0;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
            loop {
                let page = mcp
                    .call_tool(
                        "session_wait",
                        json!({
                            "session_id": mcp_session_id,
                            "after_cursor": cursor,
                            "timeout_ms": 2000,
                        }),
                    )
                    .await;
                if let Some(next) = page["next_cursor"].as_u64() {
                    cursor = next;
                }
                if page["turn_ended"].is_object() {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "the mcp session turn never ended: {page}"
                );
            }
            let closed = mcp
                .call_tool("session_close", json!({ "session_id": mcp_session_id }))
                .await;
            assert_eq!(closed["closed"], json!(true), "{closed}");
            mcp.finish().await;

            let chats_before_load = server.chat_bodies().len();
            assert!(chats_before_load >= 1, "the mcp turn reached the model");

            let acp = spawn_acp(tmp.path(), &project).await;
            acp.client.initialize().await.expect("initialize");
            let listed = acp
                .client
                .session_list(Some(&project), None)
                .await
                .expect("session/list");
            assert_eq!(listed.sessions.len(), 1, "{listed:?}");
            let session_id = listed.sessions[0].session_id.clone();
            acp.client
                .session_load(&session_id, &project)
                .await
                .expect("session/load loads the hrdr mcp session");
            let replayed = streamed_message_text(&acp, &session_id);
            assert!(replayed.contains("mcp session answer"), "{replayed}");
            assert_eq!(
                server.chat_bodies().len(),
                chats_before_load,
                "session/load asked the model again"
            );
            acp.finish().await;
        });
    });
}
