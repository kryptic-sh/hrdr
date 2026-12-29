//! `hrdr run` and background `shell` commands, across real processes: the run
//! waits for them after a turn ends and gives their reports a turn, within the
//! step and cost limits, and an error or a signal still ends it at once.

// Its own test binary: it links the sandbox ctor itself (see `headless.rs`).
extern crate hrdr_test_support;

mod common;

use common::{
    Chat,
    MockServer,
    hrdr_command,
    json_events,
    json_events_from_str,
    run_hrdr_trusted,
    stop_chunk,
    text_chunk,
    tool_args_chunk,
    tool_calls_stop_chunk,
    tool_start_chunk,
    write_config,
};

/// Spawn `hrdr` with piped output and `Stdio::null()` stdin, returning the child
/// plus its temp HOME kept alive for the caller's lifetime.
fn spawn_hrdr_child(
    server: &MockServer,
    args: &[&str],
    project: &std::path::Path,
) -> (std::process::Child, tempfile::TempDir) {
    let home = tempfile::tempdir().expect("temp home");
    write_config(home.path(), &server.base_url());
    let mut with_trust = vec!["--trust"];
    with_trust.extend_from_slice(args);
    let mut cmd = hrdr_command(home.path(), project, &with_trust, &[]);
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(unix)]
    hrdr_test_support::with_default_sigint(&mut cmd);
    let child = cmd.spawn().expect("spawn hrdr");
    (child, home)
}

/// Collect a child whose stdout/stderr are drained on threads so pipes never
/// fill, failing (after killing the child) if it outlives `timeout`.
fn finish_child_bounded(
    mut child: std::process::Child,
    timeout: std::time::Duration,
) -> (std::process::ExitStatus, String, String) {
    use std::io::Read as _;
    let mut stdout_pipe = child.stdout.take().expect("stdout piped");
    let mut stderr_pipe = child.stderr.take().expect("stderr piped");
    let out_reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stdout_pipe.read_to_string(&mut s);
        s
    });
    let err_reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stderr_pipe.read_to_string(&mut s);
        s
    });
    let start = std::time::Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().expect("try_wait hrdr") {
            break status;
        }
        if start.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            panic!("hrdr did not exit within {timeout:?}");
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    };
    let stdout = out_reader.join().expect("join stdout reader");
    let stderr = err_reader.join().expect("join stderr reader");
    (status, stdout, stderr)
}

/// A background `shell` command started in the first turn keeps `hrdr run`
/// alive until it finishes: the run gets one more turn whose request carries
/// the command's report, instead of exiting and dropping it.
#[test]
fn run_waits_for_a_background_command_and_delivers_its_report_in_the_next_turn() {
    if hrdr_test_support::skip_for_want_of(
        "a POSIX shell",
        hrdr_tools::Shell::detect().is_some_and(|sh| !sh.is_powershell()),
    ) {
        return;
    }
    // Sleeps 2 s: a run that exits at turn end never delivers the report.
    let shell_args = serde_json::json!({
        "command": "sleep 2; echo bg-report-marker",
        "background": true,
        "description": "prove the run waits for the report",
    })
    .to_string();
    let server = MockServer::start(vec![
        Chat::Sse(vec![
            tool_start_chunk("c1", "call_1", "shell"),
            tool_args_chunk("c1", &shell_args),
            tool_calls_stop_chunk("c1"),
            "[DONE]".to_string(),
        ]),
        Chat::Sse(vec![
            text_chunk("c2", "started, ending the turn"),
            stop_chunk("c2"),
            "[DONE]".to_string(),
        ]),
        Chat::When {
            matches: Box::new(|body: &str| {
                body.contains("[Background task #") && body.contains("bg-report-marker")
            }),
            lines: vec![
                text_chunk("c3", "report received"),
                stop_chunk("c3"),
                "[DONE]".to_string(),
            ],
        },
    ]);
    let project = tempfile::tempdir().expect("temp project");
    let out = run_hrdr_trusted(
        &server,
        &["run", "--json", "start the background command and stop"],
        project.path(),
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "exit {:?}\nstderr: {stderr}\nstdout: {stdout}",
        out.status.code()
    );
    let bodies = server.chat_bodies();
    assert_eq!(bodies.len(), 3, "one extra turn for the report: {bodies:?}");
    let third = bodies[2].to_string();
    assert!(
        third.contains("[Background task #") && third.contains("bg-report-marker"),
        "the report reached the extra turn's request: {third}"
    );
    let events = json_events(&out);
    assert!(
        events.iter().any(|e| e["type"] == "text"
            && e["text"]
                .as_str()
                .is_some_and(|t| t.contains("report received"))),
        "the extra turn ran: {events:?}"
    );
    assert!(
        events.iter().any(|e| e["type"] == "tool_end"
            && e["result"]
                .as_str()
                .is_some_and(|r| r.contains("`hrdr run` waits for it"))),
        "hrdr run's main agent gets the WaitedFor acknowledgement: {events:?}"
    );
}

/// Regression guard for the wait loop's `if result.is_err() { break; }` branch:
/// a turn that fails while its background command is still running ends the run
/// with the provider error class (exit 5) instead of waiting for the command
/// and running more turns. The pre-wait code also exited 5 with two chat
/// bodies, so this guards only that branch of the new loop, not the whole
/// feature.
#[test]
fn run_error_with_a_running_background_command_still_ends_the_run() {
    if hrdr_test_support::skip_for_want_of(
        "a POSIX shell",
        hrdr_tools::Shell::detect().is_some_and(|sh| !sh.is_powershell()),
    ) {
        return;
    }
    let shell_args = serde_json::json!({
        "command": "sleep 30; echo bg-report-marker",
        "background": true,
        "description": "outlives the failed turn",
    })
    .to_string();
    let server = MockServer::start(vec![
        Chat::Sse(vec![
            tool_start_chunk("c1", "call_1", "shell"),
            tool_args_chunk("c1", &shell_args),
            tool_calls_stop_chunk("c1"),
            "[DONE]".to_string(),
        ]),
        Chat::Status(400),
    ]);
    let project = tempfile::tempdir().expect("temp project");
    let started = std::time::Instant::now();
    let (child, _home) = spawn_hrdr_child(
        &server,
        &["run", "--json", "start a background command"],
        project.path(),
    );
    let (status, stdout, stderr) = finish_child_bounded(child, std::time::Duration::from_secs(15));
    assert_eq!(status.code(), Some(5), "provider error exit: {stderr}");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(10),
        "the run did not wait out the 30 s command: {:?}",
        started.elapsed()
    );
    assert_eq!(
        server.chat_bodies().len(),
        2,
        "no delivery turn ran after the failed turn: {stdout}"
    );
}

/// Kills the background command's process group and `hrdr` on scope exit, so a
/// failed assertion (or a panic) never leaves either running.
#[cfg(unix)]
struct SigintCleanup {
    child: std::process::Child,
    group_pid_file: std::path::PathBuf,
}

#[cfg(unix)]
impl SigintCleanup {
    fn kill_background_group(&self) {
        let Ok(text) = std::fs::read_to_string(&self.group_pid_file) else {
            return;
        };
        let Ok(pid) = text.trim().parse::<u32>() else {
            return;
        };
        if pid > 1 {
            let _ = std::process::Command::new("kill")
                .arg("-KILL")
                .arg(format!("-{pid}"))
                .status();
        }
    }
}

#[cfg(unix)]
impl Drop for SigintCleanup {
    fn drop(&mut self) {
        self.kill_background_group();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Ctrl+C (SIGINT) while `hrdr run` is waiting on a background command still
/// ends the process by signal: the wait does not swallow or defer the signal.
/// `spawn_hrdr_child` starts it with the signal at its default.
#[cfg(unix)]
#[test]
fn sigint_during_background_command_wait_ends_the_run() {
    use std::io::BufRead as _;
    use std::os::unix::process::ExitStatusExt as _;

    if hrdr_test_support::skip_for_want_of(
        "a POSIX shell and kill(1)",
        hrdr_tools::Shell::detect().is_some_and(|sh| !sh.is_powershell())
            && std::process::Command::new("kill")
                .arg("-l")
                .output()
                .is_ok_and(|o| o.status.success()),
    ) {
        return;
    }
    let project = tempfile::tempdir().expect("temp project");
    let pid_file = project.path().join("bg.pid");
    let shell_args = serde_json::json!({
        "command": "echo $$ > bg.pid; sleep 30",
        "background": true,
        "description": "long background command",
    })
    .to_string();
    let server = MockServer::start(vec![
        Chat::Sse(vec![
            tool_start_chunk("c1", "call_1", "shell"),
            tool_args_chunk("c1", &shell_args),
            tool_calls_stop_chunk("c1"),
            "[DONE]".to_string(),
        ]),
        Chat::Sse(vec![
            text_chunk("c2", "waiting"),
            stop_chunk("c2"),
            "[DONE]".to_string(),
        ]),
    ]);
    let (child, _home) = spawn_hrdr_child(
        &server,
        &["run", "--json", "start a long background command"],
        project.path(),
    );
    let pid = child.id();
    let mut guard = SigintCleanup {
        child,
        group_pid_file: pid_file.clone(),
    };
    let stdout_pipe = guard.child.stdout.take().expect("stdout piped");
    let stderr_pipe = guard.child.stderr.take().expect("stderr piped");
    let (line_tx, line_rx) = std::sync::mpsc::channel::<String>();
    let stdout_reader = std::thread::spawn(move || {
        let mut reader = std::io::BufReader::new(stdout_pipe);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if line_tx.send(line.trim_end().to_string()).is_err() {
                        break;
                    }
                }
            }
        }
    });
    let stderr_reader = std::thread::spawn(move || {
        use std::io::Read as _;
        let mut buf = String::new();
        let mut reader = stderr_pipe;
        let _ = reader.read_to_string(&mut buf);
        buf
    });

    // Failures are returned rather than asserted, so that each one can carry
    // the stderr that is only complete once the processes are gone.
    let mut interrupt = || -> Result<std::process::ExitStatus, String> {
        // Wait for the turn's own `done` event on the `--json` stream: hrdr
        // emits it after `agent.run` returns and enters its post-turn wait
        // before running another model call, so the process is in the wait
        // (with `sleep 30` still running), not merely part-way through its
        // second model call.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        let mut saw_turn_done = false;
        while std::time::Instant::now() < deadline {
            if let Some(status) = guard.child.try_wait().expect("try_wait hrdr") {
                return Err(format!(
                    "hrdr exited before the turn's done event: {status}"
                ));
            }
            match line_rx.recv_timeout(std::time::Duration::from_millis(50)) {
                Ok(line) => {
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&line)
                        && v["type"] == "done"
                    {
                        if v["reason"] != "completed" {
                            return Err(format!("turn did not end completed: {v}"));
                        }
                        saw_turn_done = true;
                        break;
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        if !saw_turn_done {
            return Err("the prompt's turn emitted no `done` on --json stdout".into());
        }

        // The command may not have written its pid file yet.
        let bg_pid = loop {
            let pid = std::fs::read_to_string(&pid_file)
                .ok()
                .and_then(|text| text.trim().parse::<u32>().ok());
            if let Some(pid) = pid {
                break pid;
            }
            if std::time::Instant::now() >= deadline {
                return Err("the background command wrote no numeric bg.pid".into());
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        if bg_pid <= 1 {
            return Err(format!("background pid is a reserved pid: {bg_pid}"));
        }
        if guard.child.try_wait().expect("try_wait hrdr").is_some() {
            return Err("hrdr left its post-turn wait for the 30 s command".into());
        }
        let calls = server.chat_bodies().len();
        if calls != 2 {
            return Err(format!(
                "expected no delivery turn yet: {calls} model calls"
            ));
        }

        let killed = std::process::Command::new("kill")
            .arg("-INT")
            .arg(pid.to_string())
            .status()
            .expect("run kill -INT");
        if !killed.success() {
            return Err("kill -INT failed".into());
        }

        let exit_deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        loop {
            if let Some(status) = guard.child.try_wait().expect("try_wait hrdr") {
                return Ok(status);
            }
            if std::time::Instant::now() >= exit_deadline {
                return Err("hrdr did not exit on SIGINT during the background wait".into());
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    };
    let outcome = interrupt();

    // Kills what is left, which closes the pipes the readers are on.
    drop(guard);
    let _ = stdout_reader.join();
    let stderr = stderr_reader.join().expect("join stderr reader");
    let status = outcome.unwrap_or_else(|e| panic!("{e}\nstderr: {stderr}"));
    // SIGINT is signal 2 on POSIX; hrdr run ends what it started and then ends
    // by the signal itself.
    assert_eq!(
        status.signal(),
        Some(2),
        "killed by SIGINT: {status:?}\nstderr: {stderr}"
    );
}

/// `--max-steps` bounds each turn's tool rounds, not the run: after a turn
/// hits the step limit with a background command still running, `hrdr run`
/// still waits for the command, gives its report a delivery turn, and exits 3
/// (`hit_max_steps`) once that turn completes.
#[test]
fn run_hits_max_steps_then_waits_for_a_background_command_and_delivers_its_report() {
    if hrdr_test_support::skip_for_want_of(
        "a POSIX shell",
        hrdr_tools::Shell::detect().is_some_and(|sh| !sh.is_powershell()),
    ) {
        return;
    }
    let shell_args = serde_json::json!({
        "command": "sleep 2; echo bg-report-after-limit",
        "background": true,
        "description": "outlives the step-limited turn",
    })
    .to_string();
    let turn =
        |id: &str, text: &str| vec![text_chunk(id, text), stop_chunk(id), "[DONE]".to_string()];
    let server = MockServer::start(vec![
        Chat::Sse(vec![
            tool_start_chunk("c1", "call_1", "shell"),
            tool_args_chunk("c1", &shell_args),
            tool_calls_stop_chunk("c1"),
            "[DONE]".to_string(),
        ]),
        Chat::When {
            matches: Box::new(|body: &str| {
                body.contains("tool-call budget for this turn is exhausted")
            }),
            lines: turn("c2", "step-limited wrap-up"),
        },
        Chat::When {
            matches: Box::new(|body: &str| body.contains("bg-report-after-limit")),
            lines: turn("c3", "report delivered after step limit"),
        },
    ]);
    let project = tempfile::tempdir().expect("temp project");
    let (child, _home) = spawn_hrdr_child(
        &server,
        &[
            "run",
            "--json",
            "--max-steps",
            "1",
            "start the background command and keep calling tools",
        ],
        project.path(),
    );
    let (status, stdout, stderr) = finish_child_bounded(child, std::time::Duration::from_secs(30));
    assert_eq!(
        status.code(),
        Some(3),
        "exit {status}\nstdout: {stdout}\nstderr: {stderr}"
    );

    let bodies: Vec<String> = server
        .chat_bodies()
        .into_iter()
        .map(|b| b.to_string())
        .collect();
    assert_eq!(
        bodies.len(),
        3,
        "tool round, wrap-up round, report turn: {bodies:?}"
    );
    assert!(
        !bodies[1].contains("[Background task #"),
        "the command was still running when turn 1 wrapped up: {}",
        bodies[1]
    );
    assert!(
        bodies[2].contains("[Background task #") && bodies[2].contains("bg-report-after-limit"),
        "the report was folded into the follow-up turn: {}",
        bodies[2]
    );

    let events = json_events_from_str(&stdout);
    let dones: Vec<_> = events.iter().filter(|e| e["type"] == "done").collect();
    assert_eq!(dones.len(), 2, "both turns emitted `done`: {events:?}");
    assert_eq!(dones[0]["reason"], "max_steps", "{dones:?}");
    assert_eq!(dones[1]["reason"], "completed", "{dones:?}");
    assert!(
        stdout.contains("report delivered after step limit"),
        "the report's turn produced its reply on stdout: {stdout}"
    );
}

/// When a turn's spend crosses `--max-cost` while a background command is
/// still running, the run still waits for the command and gives its report a
/// turn: the cap is refused before the next model call (`budget_preflight`),
/// so the report is folded in and the run exits 4 (`max_cost`).
#[test]
fn run_crossing_max_cost_waits_then_refuses_the_next_model_call_with_exit_4() {
    if hrdr_test_support::skip_for_want_of(
        "a POSIX shell",
        hrdr_tools::Shell::detect().is_some_and(|sh| !sh.is_powershell()),
    ) {
        return;
    }
    let catalog_dir = tempfile::tempdir().expect("catalog dir");
    let catalog_path = catalog_dir.path().join("models.json");
    std::fs::write(
        &catalog_path,
        serde_json::json!({
            "mock": {
                "models": {
                    "mock-model": {
                        "cost": {"input": 10.0, "output": 10.0}
                    }
                }
            }
        })
        .to_string(),
    )
    .expect("write pinned models catalog");

    let shell_args = serde_json::json!({
        "command": "sleep 1; echo bg-report-before-cap",
        "background": true,
        "description": "outlives the cap-crossing call",
    })
    .to_string();
    let usage = |id: &str, prompt_tokens: u32| {
        serde_json::json!({
            "id": id,
            "choices": [],
            "usage": {"prompt_tokens": prompt_tokens, "completion_tokens": 10}
        })
        .to_string()
    };
    let server = MockServer::start(vec![
        Chat::Sse(vec![
            tool_start_chunk("c1", "call_1", "shell"),
            tool_args_chunk("c1", &shell_args),
            tool_calls_stop_chunk("c1"),
            usage("u1", 1_000),
            "[DONE]".to_string(),
        ]),
        Chat::Sse(vec![
            text_chunk("c2", "started background command"),
            stop_chunk("c2"),
            usage("u2", 1_000_000),
            "[DONE]".to_string(),
        ]),
    ]);
    let project = tempfile::tempdir().expect("temp project");
    let home = tempfile::tempdir().expect("temp home");
    write_config(home.path(), &server.base_url());
    let catalog = catalog_path.to_str().expect("utf-8 temp path");
    let mut cmd = hrdr_command(
        home.path(),
        project.path(),
        &[
            "--trust",
            "run",
            "--json",
            "--max-cost",
            "5",
            "start a background command",
        ],
        &[("HRDR_MODELS_PATH", catalog)],
    );
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let child = cmd.spawn().expect("spawn hrdr");
    let (status, stdout, stderr) = finish_child_bounded(child, std::time::Duration::from_secs(30));

    assert_eq!(
        status.code(),
        Some(4),
        "cost cap exits 4\nstdout: {stdout}\nstderr: {stderr}"
    );
    let events = json_events_from_str(&stdout);
    let errs: Vec<_> = events.iter().filter(|e| e["type"] == "error").collect();
    assert_eq!(errs.len(), 1, "one error event: {events:?}");
    assert_eq!(errs[0]["kind"], "max_cost", "cap error kind: {errs:?}");
    assert!(
        events.iter().any(|e| {
            e["type"] == "notice"
                && e["text"]
                    .as_str()
                    .is_some_and(|t| t.contains("background task #") && t.contains("finished"))
        }),
        "the background report was folded into the delivery turn before preflight refused it: {events:?}"
    );
    let dones: Vec<_> = events.iter().filter(|e| e["type"] == "done").collect();
    assert_eq!(dones.len(), 1, "only turn 1 completed: {events:?}");
    assert_eq!(
        server.chat_bodies().len(),
        2,
        "no third model call was made once the cap was reached"
    );
}
