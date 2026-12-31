//! `hrdr run` and session messaging, across real processes: a headless run is
//! discoverable while its prompt's turn runs, takes a peer's message into that
//! turn's queue, still exits once the accepted work drains, and stays hidden
//! when messaging is off.
//!
//! The peer is a messaging runtime in this test process. Both sides use the
//! suite's private discovery directory: `HRDR_IPC_DIR`, set by the sandbox ctor
//! and inherited by the child.

extern crate hrdr_test_support;

mod common;

use std::path::Path;
use std::process::{
    Child,
    Command,
    Stdio,
};
use std::time::{
    Duration,
    Instant,
};

use common::{
    Chat,
    MockServer,
    stop_chunk,
    text_chunk,
    tool_args_chunk,
    tool_calls_stop_chunk,
    tool_start_chunk,
    write_config,
};
use hrdr_agent::messaging::{
    Messaging,
    SendStatus,
};
use hrdr_tools::local_ipc::{
    SessionDescriptor,
    UserDirectory,
};

const WAIT: Duration = Duration::from_secs(60);

/// Returns `true` once `dir` contains a `.json` snapshot AND its matching-stem
/// `.jsonl` transcript already carries the `"t":"end"` settle frame.
fn has_settled_artifacts(dir: &Path) -> bool {
    std::fs::read_dir(dir).ok().is_some_and(|entries| {
        entries.flatten().any(|entry| {
            let path = entry.path();
            if path.extension().is_none_or(|ext| ext != "json") {
                return false;
            }
            let jsonl = path.with_extension("jsonl");
            std::fs::read_to_string(&jsonl)
                .ok()
                .is_some_and(|raw| raw.contains("\"t\":\"end\""))
        })
    })
}

fn text(id: &str, reply: &str) -> Vec<String> {
    vec![text_chunk(id, reply), stop_chunk(id), "[DONE]".to_string()]
}

struct Run {
    child: Child,
    _home: tempfile::TempDir,
    _project: tempfile::TempDir,
}

fn spawn_run(server: &MockServer, env: &[(&str, &str)]) -> Run {
    spawn_run_args(server, env, &["run", "summarize the repository"])
}

fn spawn_run_args(server: &MockServer, env: &[(&str, &str)], args: &[&str]) -> Run {
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), &server.base_url());
    let project = tempfile::tempdir().unwrap();
    // `trust::key` stores verified entries canonicalized, which on Windows
    // adds the `\\?\` verbatim prefix; seed the same spelling on every OS.
    let canonical =
        std::fs::canonicalize(project.path()).unwrap_or_else(|_| project.path().to_path_buf());
    std::fs::create_dir_all(home.path().join("hrdr")).unwrap();
    std::fs::write(
        home.path().join("hrdr").join("trusted-dirs"),
        format!("{}\n", canonical.display()),
    )
    .expect("seed trusted-dirs");
    let mut command = Command::new(env!("CARGO_BIN_EXE_hrdr"));
    command
        .args(args)
        .current_dir(project.path())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for key in [
        "HOME",
        "USERPROFILE",
        "APPDATA",
        "LOCALAPPDATA",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_STATE_HOME",
        "XDG_CACHE_HOME",
    ] {
        command.env(key, home.path());
    }
    for key in ["HRDR_MODEL", "HRDR_API_KEY", "RUST_LOG"] {
        command.env_remove(key);
    }
    for (key, value) in env {
        command.env(key, value);
    }
    Run {
        child: command.spawn().expect("spawn hrdr run"),
        _home: home,
        _project: project,
    }
}

async fn peer() -> Messaging {
    Messaging::start(
        UserDirectory::open().unwrap(),
        format!("headless-peer-{}", std::process::id()),
        "peer".into(),
        "/peer".into(),
        hrdr_agent::Mailbox::new(),
    )
    .await
    .unwrap()
}

async fn find_run(peer: &Messaging, pid: u32) -> Option<SessionDescriptor> {
    peer.discover()
        .await
        .unwrap()
        .into_iter()
        .find(|session| session.session_id == format!("run-{pid}"))
}

async fn wait_for_request(server: &MockServer) {
    let start = Instant::now();
    while server.chat_bodies().is_empty() {
        assert!(start.elapsed() < WAIT, "the run never reached the model");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn finish(run: Run) -> std::process::Output {
    tokio::time::timeout(
        WAIT,
        tokio::task::spawn_blocking(move || run.child.wait_with_output()),
    )
    .await
    .expect("the run ends once its accepted work drains")
    .unwrap()
    .unwrap()
}

/// Every `peer` and `peer_relayed` line on the `--json` stream carries an
/// integer `seq` and `at_ms`, with `seq` strictly increasing in stream order,
/// and both kinds are present.
fn assert_peer_lines_stamped(stdout: &str) {
    let events = common::json_events_from_str(stdout);
    let mut last_seq = 0;
    let mut kinds = Vec::new();
    for ev in &events {
        let kind = ev["type"].as_str().unwrap_or_default();
        if !matches!(kind, "peer" | "peer_relayed") {
            continue;
        }
        let seq = ev["seq"]
            .as_u64()
            .unwrap_or_else(|| panic!("{kind} carries an integer seq: {ev}"));
        assert!(
            ev["at_ms"].as_i64().is_some(),
            "{kind} carries an integer at_ms: {ev}"
        );
        assert!(
            seq > last_seq,
            "{kind} seq advances: {seq} after {last_seq} in {events:?}"
        );
        last_seq = seq;
        kinds.push(kind.to_string());
    }
    assert!(
        kinds.iter().any(|k| k == "peer_relayed") && kinds.iter().any(|k| k == "peer"),
        "both peer lines carry stamps: {events:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_peer_message_joins_a_running_headless_turn_and_the_run_still_ends() {
    let (release, released) = std::sync::mpsc::channel();
    let server = MockServer::start(vec![
        Chat::Gated(released, text("first", "summary written")),
        Chat::Sse(text("second", "peer request handled")),
    ]);
    let run = spawn_run(&server, &[]);
    let pid = run.child.id();
    wait_for_request(&server).await;

    let peer = peer().await;
    let target = find_run(&peer, pid)
        .await
        .expect("the running headless turn is discoverable");
    assert_eq!(target.session_name, "summarize the repository");
    let mut run = run;
    let sent = peer.send(&target, "also list the open TODOs".into()).await;
    let sent = match sent {
        Ok(status) => status,
        Err(error) => {
            // Say what the run itself reported; a bare transport error does not.
            let _ = run.child.kill();
            let output = run
                .child
                .wait_with_output()
                .expect("collect the run's output");
            panic!(
                "sending to the headless run failed: {error}\nrun stderr:\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    };
    assert_eq!(sent, SendStatus::Accepted);
    release.send(()).unwrap();

    let output = finish(run).await;
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("summary written"), "{stdout}");
    assert!(stdout.contains("peer request handled"), "{stdout}");
    let bodies = server.chat_bodies();
    assert_eq!(bodies.len(), 2, "the prompt's turn, then one for the peer");
    let second = bodies[1].to_string();
    assert!(second.contains("also list the open TODOs"), "{second}");
    assert!(second.contains("not human input"), "{second}");
    assert!(
        second.contains("headless-peer-"),
        "the sender is named: {second}"
    );
    peer.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_headless_run_with_messaging_off_is_not_discoverable() {
    let (release, released) = std::sync::mpsc::channel();
    let server = MockServer::start(vec![Chat::Gated(released, text("only", "done"))]);
    let run = spawn_run(&server, &[("HRDR_SESSION_MESSAGING", "0")]);
    let pid = run.child.id();
    // Registration happens before the first request, so by now it would exist.
    wait_for_request(&server).await;
    let peer = peer().await;
    assert!(find_run(&peer, pid).await.is_none());
    release.send(()).unwrap();
    assert!(finish(run).await.status.success());
    peer.close().await;
}

/// A mock server scripted for a main agent that spawns a sub-agent, which sends
/// it one `session_message` progress note and then finishes.
fn subagent_progress_server() -> MockServer {
    let agent_call_args = serde_json::json!({
        "agent": "explorer",
        "description": "worker",
        "prompt": "SUBAGENT_WORKER_PROMPT"
    })
    .to_string();
    let message_call_args = serde_json::json!({
        "target": "main",
        "message": "progress from worker"
    })
    .to_string();
    let sse = |lines: Vec<String>| Chat::Sse(lines);
    MockServer::start(vec![
        Chat::When {
            matches: Box::new(|body: &str| {
                body.contains("spawn a worker")
                    && !body.contains("Started background task")
                    && !body.contains("progress from worker")
            }),
            lines: vec![
                tool_start_chunk("m1", "call_agent", "agent"),
                tool_args_chunk("m1", &agent_call_args),
                tool_calls_stop_chunk("m1"),
                "[DONE]".to_string(),
            ],
        },
        Chat::When {
            matches: Box::new(|body: &str| {
                body.contains("spawn a worker") && body.contains("progress from worker")
            }),
            lines: vec![
                text_chunk("m3", "main handled worker progress"),
                stop_chunk("m3"),
                "[DONE]".to_string(),
            ],
        },
        Chat::When {
            matches: Box::new(|body: &str| {
                body.contains("spawn a worker")
                    && body.contains("Started background task")
                    && !body.contains("progress from worker")
            }),
            lines: vec![
                text_chunk("m2", "main first turn done"),
                stop_chunk("m2"),
                "[DONE]".to_string(),
            ],
        },
        Chat::When {
            matches: Box::new(|body: &str| {
                !body.contains("spawn a worker")
                    && body.contains("SUBAGENT_WORKER_PROMPT")
                    && !body.contains("progress from worker")
            }),
            lines: vec![
                tool_start_chunk("s1", "call_message", "session_message"),
                tool_args_chunk("s1", &message_call_args),
                tool_calls_stop_chunk("s1"),
                "[DONE]".to_string(),
            ],
        },
        Chat::When {
            matches: Box::new(|body: &str| {
                !body.contains("spawn a worker")
                    && body.contains("SUBAGENT_WORKER_PROMPT")
                    && body.contains("progress from worker")
            }),
            lines: vec![
                text_chunk("s2", "worker done"),
                stop_chunk("s2"),
                "[DONE]".to_string(),
            ],
        },
        sse(vec![
            text_chunk("x", "fallback"),
            stop_chunk("x"),
            "[DONE]".to_string(),
        ]),
    ])
}

/// A delegated sub-agent's `session_message` to its own main agent wakes an
/// idle headless run, is delivered into the model request with the verified
/// sub-agent framing (not the external untrusted wrapper), and records the
/// `PeerRelayed`/`PeerDelivered` entries even with cross-session messaging off.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_subagent_message_wakes_headless_main_and_records_verified_delivery() {
    let server = subagent_progress_server();

    let run = spawn_run_args(
        &server,
        &[("HRDR_SESSION_MESSAGING", "0")],
        &["run", "--json", "spawn a worker"],
    );
    let output = finish(run).await;
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("main handled worker progress"),
        "main processed the sub-agent message: {stdout}"
    );
    assert!(
        stdout.contains("\"type\":\"peer_relayed\"")
            && stdout.contains("\"to\":\"main\"")
            && stdout.contains("progress from worker"),
        "PeerRelayed event recorded/emitted: {stdout}"
    );
    assert!(
        stdout.contains("\"type\":\"peer\"") && stdout.contains("[Verified sub-agent message"),
        "PeerDelivered recorded/emitted: {stdout}"
    );
    let events: Vec<serde_json::Value> = stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("each stdout line is a JSON event"))
        .collect();
    let canonical = [
        "prompt",
        "steer",
        "text",
        "reasoning",
        "tool_start",
        "tool_output",
        "tool_end",
        "notice",
        "peer",
        "peer_relayed",
    ];
    let mut last_turn_seq = 0u64;
    let mut seqs: Vec<u64> = Vec::new();
    let mut peer_seq = None;
    let mut relayed_seq = None;
    for ev in &events {
        let ty = ev["type"].as_str().unwrap_or_default();
        if !canonical.contains(&ty) {
            continue;
        }
        let seq = ev["seq"]
            .as_u64()
            .unwrap_or_else(|| panic!("{ty} carries integer seq: {ev}"));
        assert!(ev["at_ms"].is_i64(), "{ty} carries integer at_ms: {ev}");
        seqs.push(seq);
        match ty {
            "peer_relayed" => relayed_seq = Some(seq),
            "peer" => peer_seq = Some(seq),
            _ => {}
        }
        if ty != "peer_relayed" {
            assert!(
                seq > last_turn_seq,
                "{ty} seq {seq} must be greater than {last_turn_seq}: {events:?}"
            );
            last_turn_seq = seq;
        }
    }
    let mut distinct = seqs.clone();
    distinct.sort_unstable();
    distinct.dedup();
    assert_eq!(
        distinct.len(),
        seqs.len(),
        "canonical seqs must be distinct: {seqs:?}"
    );
    let peer_seq = peer_seq.unwrap_or_else(|| panic!("peer line observed: {events:?}"));
    let relayed_seq =
        relayed_seq.unwrap_or_else(|| panic!("peer_relayed line observed: {events:?}"));
    assert!(
        relayed_seq < peer_seq,
        "peer_relayed seq {relayed_seq} must be less than peer seq {peer_seq}: {events:?}"
    );
    let bodies = server.chat_bodies();
    let delivered = bodies.iter().find_map(|json| {
        json["messages"]
            .as_array()?
            .iter()
            .filter_map(|m| m["content"].as_str())
            .find(|c| c.contains("[Verified sub-agent message"))
            .map(str::to_string)
    });
    let delivered = delivered.unwrap_or_else(|| panic!("no verified subagent request: {bodies:?}"));
    assert!(
        delivered.contains("semi-trusted coordination input")
            && delivered.contains("progress from worker")
            && !delivered.contains("<untrusted-content-"),
        "{delivered}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_finished_subagent_normal_report_reaches_headless_main() {
    let agent_args = serde_json::json!({
        "agent": "explorer",
        "description": "reporter",
        "prompt": "NORMAL_REPORT_TASK"
    })
    .to_string();
    let server = MockServer::start(vec![
        Chat::When {
            matches: Box::new(|body: &str| {
                body.contains("spawn a reporter")
                    && !body.contains("Started background task")
                    && !body.contains("normal worker report")
            }),
            lines: vec![
                tool_start_chunk("m1", "call_agent", "agent"),
                tool_args_chunk("m1", &agent_args),
                tool_calls_stop_chunk("m1"),
                "[DONE]".to_string(),
            ],
        },
        Chat::When {
            matches: Box::new(|body: &str| {
                body.contains("spawn a reporter") && body.contains("normal worker report")
            }),
            lines: vec![
                text_chunk("m3", "main handled normal report"),
                stop_chunk("m3"),
                "[DONE]".to_string(),
            ],
        },
        Chat::When {
            matches: Box::new(|body: &str| {
                body.contains("spawn a reporter")
                    && body.contains("Started background task")
                    && !body.contains("normal worker report")
            }),
            lines: vec![
                text_chunk("m2", "main first turn done"),
                stop_chunk("m2"),
                "[DONE]".to_string(),
            ],
        },
        Chat::When {
            matches: Box::new(|body: &str| {
                !body.contains("spawn a reporter") && body.contains("NORMAL_REPORT_TASK")
            }),
            lines: vec![
                text_chunk("s1", "normal worker report"),
                stop_chunk("s1"),
                "[DONE]".to_string(),
            ],
        },
    ]);

    let run = spawn_run_args(
        &server,
        &[("HRDR_SESSION_MESSAGING", "0")],
        &["run", "--json", "spawn a reporter"],
    );
    let output = finish(run).await;
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("main handled normal report"),
        "headless main must run a drain turn for the owed sub-agent report: {stdout}"
    );
    let bodies = server.chat_bodies();
    let delivered_report = bodies.iter().any(|body| {
        let body = body.to_string();
        body.contains("spawn a reporter") && body.contains("normal worker report")
    });
    assert!(
        delivered_report,
        "the main model request must carry the sub-agent's normal report: {bodies:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_retained_subagent_followup_runs_before_headless_exit_and_delivers_progress_and_report() {
    let agent_args = serde_json::json!({
        "agent": "explorer",
        "description": "retained worker",
        "prompt": "RETAINED_WORKER_TASK"
    })
    .to_string();
    let followup_args = serde_json::json!({
        "target": "task#1",
        "message": "follow up work"
    })
    .to_string();
    let progress_args = serde_json::json!({
        "target": "main",
        "message": "follow-up progress"
    })
    .to_string();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let server = MockServer::start(vec![
        Chat::When {
            matches: Box::new(|body: &str| {
                body.contains("spawn retained worker")
                    && !body.contains("Started background task")
                    && !body.contains("follow up work")
            }),
            lines: vec![
                tool_start_chunk("m1", "call_agent", "agent"),
                tool_args_chunk("m1", &agent_args),
                tool_calls_stop_chunk("m1"),
                "[DONE]".to_string(),
            ],
        },
        Chat::WhenGated {
            matches: Box::new(|body: &str| {
                body.contains("spawn retained worker")
                    && body.contains("Started background task")
                    && !body.contains("follow up work")
            }),
            release: release_rx,
            lines: vec![
                tool_start_chunk("m2", "call_followup", "session_message"),
                tool_args_chunk("m2", &followup_args),
                tool_calls_stop_chunk("m2"),
                "[DONE]".to_string(),
            ],
        },
        Chat::When {
            matches: Box::new(|body: &str| {
                body.contains("spawn retained worker") && body.contains("follow-up final report")
            }),
            lines: vec![
                text_chunk("m5", "main handled final follow-up report"),
                stop_chunk("m5"),
                "[DONE]".to_string(),
            ],
        },
        Chat::When {
            matches: Box::new(|body: &str| {
                body.contains("spawn retained worker") && body.contains("follow-up progress")
            }),
            lines: vec![
                text_chunk("m4", "main handled follow-up progress"),
                stop_chunk("m4"),
                "[DONE]".to_string(),
            ],
        },
        Chat::When {
            matches: Box::new(|body: &str| {
                body.contains("spawn retained worker") && body.contains("follow up work")
            }),
            lines: vec![
                text_chunk("m3", "main after followup tool"),
                stop_chunk("m3"),
                "[DONE]".to_string(),
            ],
        },
        Chat::When {
            matches: Box::new(|body: &str| {
                !body.contains("spawn retained worker")
                    && body.contains("RETAINED_WORKER_TASK")
                    && !body.contains("follow up work")
            }),
            lines: vec![
                text_chunk("s1", "worker first report"),
                stop_chunk("s1"),
                "[DONE]".to_string(),
            ],
        },
        Chat::When {
            matches: Box::new(|body: &str| {
                !body.contains("spawn retained worker")
                    && body.contains("RETAINED_WORKER_TASK")
                    && body.contains("follow up work")
                    && !body.contains("follow-up progress")
            }),
            lines: vec![
                tool_start_chunk("s2", "call_progress", "session_message"),
                tool_args_chunk("s2", &progress_args),
                tool_calls_stop_chunk("s2"),
                "[DONE]".to_string(),
            ],
        },
        Chat::When {
            matches: Box::new(|body: &str| {
                !body.contains("spawn retained worker")
                    && body.contains("RETAINED_WORKER_TASK")
                    && body.contains("follow-up progress")
            }),
            lines: vec![
                text_chunk("s3", "follow-up final report"),
                stop_chunk("s3"),
                "[DONE]".to_string(),
            ],
        },
        Chat::When {
            matches: Box::new(|_| true),
            lines: vec![
                text_chunk("x", "UNROUTED_REQUEST"),
                stop_chunk("x"),
                "[DONE]".to_string(),
            ],
        },
    ]);

    let run = spawn_run_args(
        &server,
        &[("HRDR_SESSION_MESSAGING", "0")],
        &["run", "--json", "spawn retained worker"],
    );
    // Wait until the worker has made its first request and main is sitting in
    // its gated post-tool request, then wait for the worker's settled transcript
    // and snapshot artifacts — proving it reached retention (running=false,
    // linger armed) — before releasing main's follow-up.
    let pid = run.child.id();
    let session_id = format!("run-{pid}");
    #[cfg(unix)]
    let cwd = std::fs::canonicalize(run._project.path())
        .unwrap_or_else(|_| run._project.path().to_path_buf());
    #[cfg(not(unix))]
    let cwd = run._project.path().to_path_buf();
    let rel = hrdr_agent::child_transcript_dir(&cwd.display().to_string(), &session_id)
        .strip_prefix(hrdr_agent::sessions_dir())
        .expect("child_transcript_dir nests under sessions_dir")
        .to_path_buf();
    let subagent_dir = run._home.path().join("hrdr").join("sessions").join(&rel);
    let deadline = Instant::now() + WAIT;
    loop {
        let bodies = server.chat_bodies();
        let worker_seen = bodies.iter().any(|body| {
            let body = body.to_string();
            body.contains("RETAINED_WORKER_TASK")
                && !body.contains("spawn retained worker")
                && !body.contains("follow up work")
        });
        let main_post_tool = bodies.iter().any(|body| {
            let body = body.to_string();
            body.contains("spawn retained worker")
                && body.contains("Started background task")
                && !body.contains("follow up work")
        });
        if worker_seen && main_post_tool {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for worker/main"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let settle_deadline = Instant::now() + WAIT;
    while !has_settled_artifacts(&subagent_dir) {
        assert!(
            Instant::now() < settle_deadline,
            "timed out waiting for retained worker to settle in {}",
            subagent_dir.display()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    release_tx.send(()).unwrap();

    let output = finish(run).await;
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !stdout.contains("UNROUTED_REQUEST"),
        "all model requests must take a scripted route: {stdout}"
    );
    assert!(
        stdout.contains("main handled final follow-up report"),
        "headless main must receive the follow-up's final report: {stdout}"
    );
    let relayed = stdout
        .find("\"type\":\"peer_relayed\"")
        .expect("PeerRelayed event emitted");
    let delivered = stdout
        .find("\"type\":\"peer\"")
        .expect("PeerDelivered event emitted");
    assert!(
        relayed < delivered,
        "PeerRelayed must precede PeerDelivered: {stdout}"
    );
    assert_peer_lines_stamped(&stdout);

    let bodies = server.chat_bodies();
    let has = |needle_a: &str, needle_b: &str| {
        bodies.iter().any(|body| {
            let body = body.to_string();
            body.contains(needle_a) && body.contains(needle_b)
        })
    };
    assert!(
        has("RETAINED_WORKER_TASK", "follow up work"),
        "the retained worker ran the queued follow-up: {bodies:?}"
    );
    assert!(
        has("spawn retained worker", "follow-up progress"),
        "main received the follow-up progress message: {bodies:?}"
    );
    assert!(
        has("spawn retained worker", "follow-up final report"),
        "main received the follow-up final report: {bodies:?}"
    );
}

/// The human chrome reports a relayed peer message on stderr with the clean
/// direction line, not the old raw `[peer DM …]` framing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn headless_human_chrome_reports_a_relayed_peer_message_cleanly() {
    let server = subagent_progress_server();
    let run = spawn_run_args(
        &server,
        &[("HRDR_SESSION_MESSAGING", "0")],
        &["run", "spawn a worker"],
    );
    let output = finish(run).await;
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("main handled worker progress"),
        "main processed the sub-agent message: {stdout}"
    );
    assert!(
        !stdout.contains("[Verified"),
        "human stdout shows no model wrapper: {stdout}"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    let line = stderr
        .lines()
        .find(|line| line.contains("→ peer message from "))
        .unwrap_or_else(|| panic!("the relayed peer chrome renders: {stderr}"));
    assert!(line.starts_with("→ peer message from task#"), "{line}");
    assert!(
        line.ends_with(" to main: progress from worker"),
        "the chrome names both endpoints and the message: {line}"
    );
    assert!(
        !stderr.contains("[peer DM"),
        "old framing is gone: {stderr}"
    );
}
