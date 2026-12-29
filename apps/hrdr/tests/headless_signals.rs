//! `hrdr run` ended by a signal, across real processes: what it started goes with
//! it, and its status is the signal's.
#![cfg(unix)]

// Its own test binary: it links the sandbox ctor itself (see `headless.rs`).
extern crate hrdr_test_support;

mod common;

use std::os::unix::process::ExitStatusExt as _;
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
    hrdr_command,
    seed_trusted,
    tool_args_chunk,
    tool_calls_stop_chunk,
    tool_start_chunk,
    write_config_with,
};

const SIGHUP: i32 = 1;
const SIGINT: i32 = 2;
const SIGTERM: i32 = 15;

/// Bounds a wait that only a failure reaches.
const HANG_GUARD: Duration = Duration::from_secs(60);

fn wait_until<T>(what: &str, mut ready: impl FnMut() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(value) = ready() {
            return value;
        }
        assert!(start.elapsed() < HANG_GUARD, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn kill(signal: i32, pid: u32) {
    let status = Command::new("kill")
        .arg(format!("-{signal}"))
        .arg(pid.to_string())
        .status()
        .expect("run kill");
    assert!(status.success(), "kill -{signal} {pid}");
}

/// A running `hrdr` and the process it started, both killed on scope exit.
struct Run {
    hrdr: Child,
    started: u32,
    _home: tempfile::TempDir,
}

impl Run {
    /// Start `hrdr run <args>` in `project`, and wait for the process it starts
    /// to write its pid to `project/started.pid`.
    fn start(
        server: &MockServer,
        config: &str,
        args: &[&str],
        project: &Path,
        sigint: fn(&mut Command) -> &mut Command,
    ) -> Run {
        let home = tempfile::tempdir().expect("temp home");
        write_config_with(home.path(), &server.base_url(), config);
        seed_trusted(home.path(), project);
        let mut args_in = vec!["run"];
        args_in.extend_from_slice(args);
        let mut cmd = hrdr_command(home.path(), project, &args_in, &[]);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        sigint(&mut cmd);
        let mut run = Run {
            hrdr: cmd.spawn().expect("spawn hrdr"),
            started: 0,
            _home: home,
        };
        run.started = wait_until("the process to start", || {
            assert!(
                run.hrdr.try_wait().expect("poll hrdr").is_none(),
                "hrdr exited"
            );
            std::fs::read_to_string(project.join("started.pid"))
                .ok()?
                .strip_suffix('\n')?
                .parse()
                .ok()
        });
        run
    }

    /// Send `signal`, and check that hrdr ends by it and takes what it started.
    fn assert_ended_by(mut self, signal: i32) {
        kill(signal, self.hrdr.id());
        let status = wait_until("hrdr to end", || self.hrdr.try_wait().expect("poll hrdr"));
        assert_eq!(status.signal(), Some(signal), "{status:?}");
        wait_until("what hrdr started to end", || {
            (!hrdr_tools::process_alive(self.started)).then_some(())
        });
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        let _ = self.hrdr.kill();
        let _ = self.hrdr.wait();
        if self.started > 1 && hrdr_tools::process_alive(self.started) {
            kill(9, self.started);
        }
    }
}

/// A run whose model starts a command that sleeps, and writes the pid of the
/// `sleep`: a child of the shell, in the command's group.
fn sleeping_command(sigint: fn(&mut Command) -> &mut Command) -> Option<(Run, MockServer)> {
    if hrdr_test_support::skip_for_want_of(
        "a POSIX shell",
        hrdr_tools::Shell::detect().is_some_and(|sh| !sh.is_powershell()),
    ) {
        return None;
    }
    let project = tempfile::tempdir().expect("temp project");
    let shell_args = serde_json::json!({
        "command": "sleep 120 & echo $! > started.pid; wait",
        "description": "long command",
    })
    .to_string();
    let server = MockServer::start(vec![Chat::Sse(vec![
        tool_start_chunk("c1", "call_1", "shell"),
        tool_args_chunk("c1", &shell_args),
        tool_calls_stop_chunk("c1"),
        "[DONE]".to_string(),
    ])]);
    let run = Run::start(&server, "", &["sleep"], project.path(), sigint);
    Some((run, server))
}

#[test]
fn a_terminated_run_takes_its_command_with_it() {
    for signal in [SIGTERM, SIGINT, SIGHUP] {
        let Some((run, _server)) = sleeping_command(hrdr_test_support::with_default_sigint) else {
            return;
        };
        run.assert_ended_by(signal);
    }
}

/// A run started with `SIGINT` ignored goes on through one.
#[test]
fn an_ignored_interrupt_stays_ignored() {
    let Some((mut run, _server)) = sleeping_command(hrdr_test_support::with_ignored_sigint) else {
        return;
    };
    kill(SIGINT, run.hrdr.id());
    // A signal that ends the run does so well within this.
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(1) {
        assert!(
            run.hrdr.try_wait().expect("poll hrdr").is_none(),
            "it ended"
        );
        assert!(hrdr_tools::process_alive(run.started), "its command ended");
        std::thread::sleep(Duration::from_millis(20));
    }
    run.assert_ended_by(SIGTERM);
}

/// An ACP agent that reads nothing more once it has the prompt.
const STUBBORN_AGENT: &str = r#"
import json, os, sys, time
results = {"initialize": {"protocolVersion": 1, "capabilities": {}},
           "session/new": {"sessionId": "s"}}
for line in sys.stdin:
    msg = json.loads(line)
    if "id" in msg and msg.get("method") in results:
        reply = {"jsonrpc": "2.0", "id": msg["id"], "result": results[msg["method"]]}
        print(json.dumps(reply), flush=True)
    if msg.get("method") == "session/prompt":
        with open("started.pid", "w") as f:
            f.write("%d\n" % os.getpid())
        time.sleep(120)
"#;

#[test]
fn a_terminated_run_takes_its_acp_agent_with_it() {
    let Some(python) = hrdr_test_support::probe_python() else {
        return;
    };
    let project = tempfile::tempdir().expect("temp project");
    std::fs::write(project.path().join("agent.py"), STUBBORN_AGENT).expect("write agent");
    let config = format!(
        "[providers.held]\nkind = \"acp\"\ncommand = \"{python}\"\nargs = [\"agent.py\"]\n"
    );
    let server = MockServer::start(vec![]);
    Run::start(
        &server,
        &config,
        &["--model", "held://default", "hello"],
        project.path(),
        hrdr_test_support::with_default_sigint,
    )
    .assert_ended_by(SIGTERM);
}
