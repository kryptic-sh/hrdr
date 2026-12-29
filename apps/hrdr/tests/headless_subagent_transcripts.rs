//! Process-level coverage for headless sub-agent transcript persistence:
//! `hrdr run` sets `child_transcript_dir` (even when session messaging is off)
//! so delegated sub-agents write their `.jsonl` display transcript and `.json`
//! state snapshot under `<XDG_DATA_HOME>/hrdr/sessions/<cwd_slug>/subagents/<session_id>/`.

extern crate hrdr_test_support;

mod common;

use std::io::{
    Read,
    Write,
};
use std::net::{
    TcpListener,
    TcpStream,
};
use std::path::{
    Path,
    PathBuf,
};
use std::process::{
    Command,
    Stdio,
};
use std::sync::atomic::{
    AtomicUsize,
    Ordering,
};
use std::sync::{
    Arc,
    Mutex,
};
use std::thread;
use std::time::{
    Duration,
    Instant,
};

use common::{
    stop_chunk,
    text_chunk,
    tool_args_chunk,
    tool_calls_stop_chunk,
    tool_start_chunk,
    write_config,
};

const PARENT_MARKER: &str = "delegate-parent-marker";
const SUBAGENT_REPLY: &str = "subagent finished report";
const WAIT: Duration = Duration::from_secs(30);

/// Minimal routing mock server that distinguishes the parent turn from the
/// delegated sub-agent by request body and holds the parent's post-tool reply
/// until both the sub-agent's `.json` snapshot and its `.jsonl` `"end"` frame
/// have landed on disk.
struct DelegationMockServer {
    port: u16,
    stop: Arc<Mutex<bool>>,
    subagent_dir: Arc<Mutex<Option<PathBuf>>>,
}

impl DelegationMockServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock");
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(Mutex::new(false));
        let stop_thread = Arc::clone(&stop);
        let subagent_dir: Arc<Mutex<Option<PathBuf>>> = Arc::new(Mutex::new(None));
        let subagent_dir_thread = Arc::clone(&subagent_dir);
        let parent_calls = Arc::new(AtomicUsize::new(0));
        thread::spawn(move || {
            for conn in listener.incoming() {
                if *stop_thread.lock().unwrap() {
                    break;
                }
                let Ok(stream) = conn else { break };
                let dir = Arc::clone(&subagent_dir_thread);
                let parent_calls = Arc::clone(&parent_calls);
                thread::spawn(move || handle_connection(stream, &dir, &parent_calls));
            }
        });
        Self {
            port,
            stop,
            subagent_dir,
        }
    }

    fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}/v1", self.port)
    }

    fn set_subagent_dir(&self, dir: PathBuf) {
        *self.subagent_dir.lock().unwrap() = Some(dir);
    }
}

impl Drop for DelegationMockServer {
    fn drop(&mut self) {
        *self.stop.lock().unwrap() = true;
    }
}

fn handle_connection(
    mut stream: TcpStream,
    subagent_dir: &Mutex<Option<PathBuf>>,
    parent_calls: &AtomicUsize,
) {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let headers_end = loop {
        match stream.read(&mut tmp) {
            Ok(0) | Err(_) => return,
            Ok(n) => {
                buf.extend_from_slice(&tmp[..n]);
                if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break p + 4;
                }
            }
        }
    };
    let head = String::from_utf8_lossy(&buf[..headers_end]).to_string();
    let path = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or("");
    let content_len: usize = head
        .lines()
        .find_map(|line| {
            line.to_ascii_lowercase()
                .strip_prefix("content-length:")
                .map(|v| v.trim().parse::<usize>().unwrap_or(0))
        })
        .unwrap_or(0);
    let have = buf.len().saturating_sub(headers_end);
    let mut remaining = content_len.saturating_sub(have);
    while remaining > 0 {
        match stream.read(&mut tmp) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                buf.extend_from_slice(&tmp[..n]);
                remaining = remaining.saturating_sub(n);
            }
        }
    }

    if path.contains("/chat/completions") {
        let end = (headers_end + content_len).min(buf.len());
        let body = String::from_utf8_lossy(&buf[headers_end..end]);
        let lines = if !body.contains(PARENT_MARKER) {
            // Sub-agent request: reply immediately so it settles and writes its snapshot.
            vec![
                text_chunk("sub", SUBAGENT_REPLY),
                stop_chunk("sub"),
                "[DONE]".to_string(),
            ]
        } else if parent_calls.fetch_add(1, Ordering::SeqCst) == 0 {
            // Parent's opening turn: delegate a background task.
            let args = serde_json::json!({
                "agent": "explorer",
                "description": "scout work",
                "prompt": "inspect and report back"
            })
            .to_string();
            vec![
                tool_start_chunk("p1", "call_1", "agent"),
                tool_args_chunk("p1", &args),
                tool_calls_stop_chunk("p1"),
                "[DONE]".to_string(),
            ]
        } else {
            // Parent's post-tool turn: hold until both the sub-agent's `.json`
            // snapshot and its `.jsonl` `"end"` frame have been written, so the
            // process does not exit mid-settle.
            wait_for_settled_artifacts(subagent_dir, WAIT);
            vec![
                text_chunk("p2", "delegated and done"),
                stop_chunk("p2"),
                "[DONE]".to_string(),
            ]
        };
        write_sse(&mut stream, &lines);
    } else if path.contains("/models") {
        let body = r#"{"object":"list","data":[{"id":"mock-model","object":"model"}]}"#;
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
    } else {
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
    }
    let _ = stream.flush();
}

fn write_sse(stream: &mut TcpStream, lines: &[String]) {
    let mut body = String::new();
    for line in lines {
        body.push_str("data: ");
        body.push_str(line);
        body.push_str("\n\n");
    }
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{body}"
    );
}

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

fn wait_for_settled_artifacts(subagent_dir: &Mutex<Option<PathBuf>>, limit: Duration) {
    let start = Instant::now();
    while start.elapsed() < limit {
        let dir = subagent_dir.lock().unwrap().clone();
        if let Some(dir) = dir
            && has_settled_artifacts(&dir)
        {
            return;
        }
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn headless_run_persists_subagent_transcript_and_snapshot_without_messaging() {
    let server = DelegationMockServer::start();
    let home = tempfile::tempdir().expect("temp home");
    write_config(home.path(), &server.base_url());
    let project = tempfile::tempdir().expect("temp project");
    // Resolve symlinks (e.g. macOS `/var` -> `/private/var`) so parent and
    // child compute the exact same `cwd_slug`; skip `canonicalize` on Windows
    // where it prepends `\\?\`.
    #[cfg(unix)]
    let cwd = project
        .path()
        .canonicalize()
        .unwrap_or_else(|_| project.path().to_path_buf());
    #[cfg(not(unix))]
    let cwd = project.path().to_path_buf();
    // Pre-trust the project dir so `hrdr run` starts normally rather than
    // refusing in an untrusted directory.
    let canonical_cwd = std::fs::canonicalize(&cwd).unwrap_or_else(|_| cwd.clone());
    std::fs::write(
        home.path().join("hrdr").join("trusted-dirs"),
        format!("{}\n", canonical_cwd.display()),
    )
    .expect("seed trusted-dirs");

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_hrdr"));
    cmd.args(["run", PARENT_MARKER])
        .current_dir(&cwd)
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
        cmd.env(key, home.path());
    }
    for key in ["HRDR_MODEL", "HRDR_API_KEY", "RUST_LOG"] {
        cmd.env_remove(key);
    }
    // Disable IPC session messaging explicitly: sub-agent persistence must not
    // depend on it.
    cmd.env("HRDR_SESSION_MESSAGING", "0");

    let child = cmd.spawn().expect("spawn hrdr run");
    let pid = child.id();
    let session_id = format!("run-{pid}");

    // Mirror `hrdr_agent::child_transcript_dir` under the child's isolated
    // `XDG_DATA_HOME` (`home.path()`).
    let rel = hrdr_agent::child_transcript_dir(&cwd.display().to_string(), &session_id)
        .strip_prefix(hrdr_agent::sessions_dir())
        .expect("child_transcript_dir nests under sessions_dir")
        .to_path_buf();
    let expected_dir = home.path().join("hrdr").join("sessions").join(&rel);
    server.set_subagent_dir(expected_dir.clone());

    let output = child.wait_with_output().expect("wait for hrdr run");
    assert!(
        output.status.success(),
        "hrdr run failed.\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    assert!(
        expected_dir.is_dir(),
        "expected sub-agent transcript dir to exist: {}\nstdout: {}\nstderr: {}",
        expected_dir.display(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );

    let entries: Vec<PathBuf> = std::fs::read_dir(&expected_dir)
        .expect("read sub-agent dir")
        .map(|e| e.expect("dir entry").path())
        .collect();
    let jsonl = entries
        .iter()
        .find(|p| p.extension().is_some_and(|e| e == "jsonl"))
        .unwrap_or_else(|| {
            panic!(
                "expected a .jsonl transcript in {}, found: {entries:?}",
                expected_dir.display()
            )
        });
    let snapshot = entries
        .iter()
        .find(|p| p.extension().is_some_and(|e| e == "json"))
        .unwrap_or_else(|| {
            panic!(
                "expected a .json snapshot in {}, found: {entries:?}",
                expected_dir.display()
            )
        });
    assert_eq!(
        jsonl.file_stem(),
        snapshot.file_stem(),
        "transcript and snapshot share the same durable stem"
    );

    let raw_jsonl = std::fs::read_to_string(jsonl).expect("read .jsonl transcript");
    assert!(
        raw_jsonl.contains("\"t\":\"start\""),
        "transcript records start frame: {raw_jsonl}"
    );
    assert!(
        raw_jsonl.contains(SUBAGENT_REPLY),
        "transcript records sub-agent output: {raw_jsonl}"
    );
    assert!(
        raw_jsonl.contains("\"t\":\"end\""),
        "transcript records end frame: {raw_jsonl}"
    );

    let loaded =
        hrdr_agent::Session::load_path(snapshot, false).expect("load sub-agent .json snapshot");
    assert!(
        loaded.state.messages.iter().any(|m| {
            m.content
                .as_deref()
                .is_some_and(|c| c.contains(SUBAGENT_REPLY))
        }),
        "snapshot carries the sub-agent's reply in its message history: {:?}",
        loaded.state.messages
    );
}
