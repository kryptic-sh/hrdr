//! `hrdr hub` real-process tests: Unix SIGTERM triggers the graceful shutdown
//! path and prints the shutdown summary without leaking the bearer token.

extern crate hrdr_test_support;

#[cfg(unix)]
mod unix {
    use std::fs;
    use std::io::{
        BufRead,
        BufReader,
    };
    use std::os::unix::fs::PermissionsExt;
    use std::process::{
        Child,
        Command,
        ExitStatus,
        Stdio,
    };
    use std::sync::mpsc;
    use std::sync::{
        Arc,
        Mutex,
    };
    use std::thread;
    use std::time::{
        Duration,
        Instant,
    };

    const TOKEN: &str = "hub-cli-sigterm-test-token-value";

    struct KillOnDrop {
        child: Option<Child>,
    }

    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            if let Some(mut child) = self.child.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    fn base_command(config_root: &std::path::Path) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_hrdr"));
        command
            .env("XDG_CONFIG_HOME", config_root)
            .env_remove("HRDR_HUB_TOKEN")
            .env_remove("HRDR_HUB_LISTEN_ADDR")
            .env_remove("HRDR_HUB_HTTP_LISTEN_ADDR")
            .env_remove("HRDR_HUB_ADVERTISE_ADDR")
            .env_remove("HRDR_HUB_STATE_DIR")
            .env_remove("RUST_LOG");
        command
    }

    fn wait_for_exit(child: &mut Child, limit: Duration) -> Option<ExitStatus> {
        let started = Instant::now();
        loop {
            match child.try_wait().expect("wait for hrdr hub child") {
                Some(status) => return Some(status),
                None if started.elapsed() >= limit => return None,
                None => thread::sleep(Duration::from_millis(20)),
            }
        }
    }

    #[test]
    fn hub_cli_handles_sigterm_with_graceful_shutdown() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let config_root = dir.path().join("config");
        fs::create_dir_all(&config_root).expect("create config root");

        let print_node = base_command(&config_root)
            .args(["hub", "--print-node"])
            .output()
            .expect("run hrdr hub --print-node");
        assert!(
            print_node.status.success(),
            "print-node failed: {}",
            String::from_utf8_lossy(&print_node.stderr)
        );
        let print_node_stdout = String::from_utf8_lossy(&print_node.stdout);
        let fingerprint = print_node_stdout
            .lines()
            .find_map(|line| line.strip_prefix("node Noise fingerprint: "))
            .map(str::trim)
            .filter(|fp| !fp.is_empty())
            .unwrap_or_else(|| {
                panic!("missing node Noise fingerprint in print-node output:\n{print_node_stdout}")
            })
            .to_string();

        let token_path = dir.path().join("hub-token");
        fs::write(&token_path, format!("{TOKEN}\n")).expect("write token file");
        fs::set_permissions(&token_path, fs::Permissions::from_mode(0o600))
            .expect("set token file permissions");

        let mut command = base_command(&config_root);
        command
            .args([
                "hub",
                "--listen",
                "127.0.0.1:0",
                "--http-listen",
                "127.0.0.1:0",
                "--advertise-addr",
                "hub.example:45850",
                "--token-file",
            ])
            .arg(&token_path)
            .arg("--allow-node")
            .arg(&fingerprint)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut guard = KillOnDrop {
            child: Some(command.spawn().expect("spawn hrdr hub")),
        };
        let child = guard.child.as_mut().expect("spawned child");
        let pid = child.id();
        let stdout = child.stdout.take().expect("capture hub stdout");
        let stderr = child.stderr.take().expect("capture hub stderr");

        let stdout_buf = Arc::new(Mutex::new(String::new()));
        let stderr_buf = Arc::new(Mutex::new(String::new()));
        let (ready_tx, ready_rx) = mpsc::channel::<()>();

        let stdout_thread = {
            let buffer = Arc::clone(&stdout_buf);
            thread::spawn(move || {
                let reader = BufReader::new(stdout);
                for line in reader.lines().map_while(Result::ok) {
                    if line.contains("Press Ctrl+C or send SIGTERM to stop.") {
                        let _ = ready_tx.send(());
                    }
                    let mut out = buffer.lock().unwrap();
                    out.push_str(&line);
                    out.push('\n');
                }
            })
        };
        let stderr_thread = {
            let buffer = Arc::clone(&stderr_buf);
            thread::spawn(move || {
                let reader = BufReader::new(stderr);
                for line in reader.lines().map_while(Result::ok) {
                    let mut out = buffer.lock().unwrap();
                    out.push_str(&line);
                    out.push('\n');
                }
            })
        };

        ready_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("hrdr hub printed its startup summary and readiness hint");

        let kill_status = Command::new("kill")
            .arg("-TERM")
            .arg(pid.to_string())
            .status()
            .expect("run kill -TERM");
        assert!(kill_status.success(), "kill -TERM failed");

        let status = {
            let child = guard.child.as_mut().expect("child still owned");
            match wait_for_exit(child, Duration::from_secs(15)) {
                Some(status) => status,
                None => {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("hrdr hub did not exit after SIGTERM");
                }
            }
        };
        guard.child = None;
        drop(guard);
        stdout_thread.join().expect("join stdout reader");
        stderr_thread.join().expect("join stderr reader");

        let stdout_text = stdout_buf.lock().unwrap().clone();
        let stderr_text = stderr_buf.lock().unwrap().clone();
        assert!(
            status.success(),
            "hrdr hub exited with {status:?}\nstdout:\n{stdout_text}\nstderr:\n{stderr_text}"
        );
        assert!(
            stdout_text.contains("hrdr hub listening:"),
            "missing listening summary:\n{stdout_text}"
        );
        assert!(
            stdout_text.contains("advertise addr:  hub.example:45850"),
            "missing advertised address:\n{stdout_text}"
        );
        assert!(
            stdout_text.contains("hrdr hub shutting down (SIGTERM)..."),
            "missing SIGTERM shutdown notice:\n{stdout_text}"
        );
        assert!(
            stdout_text.contains("hrdr hub stopped."),
            "missing stopped notice:\n{stdout_text}"
        );
        assert!(
            !stdout_text.contains(TOKEN),
            "token leaked in stdout:\n{stdout_text}"
        );
        assert!(
            !stderr_text.contains(TOKEN),
            "token leaked in stderr:\n{stderr_text}"
        );
        assert!(
            !stderr_text.contains("WARNING: --token-file"),
            "0600 token file must not warn:\n{stderr_text}"
        );
    }
}
