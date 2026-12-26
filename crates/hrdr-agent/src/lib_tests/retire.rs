//! Retiring an agent stops what it runs beside its turns.

/// Bounds a wait that only a failure reaches.
const HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(30);

/// Connects to the test and names itself, then answers the handshake and prompt
/// of an ACP or MCP client when its second argument is `acp`, and waits to be
/// killed: its socket closes only when the process is gone.
const HELD: &str = r#"
import json, socket, sys, time
held = socket.create_connection(("127.0.0.1", int(sys.argv[1])))
held.sendall(b"up\n")
if sys.argv[2] == "acp":
    results = {"initialize": {"protocolVersion": 1, "capabilities": {}},
               "tools/list": {"tools": []},
               "session/new": {"sessionId": "held"},
               "session/prompt": {"stopReason": "end_turn"}}
    for line in sys.stdin:
        msg = json.loads(line)
        if "id" in msg:
            reply = {"jsonrpc": "2.0", "id": msg["id"], "result": results.get(msg.get("method"), {})}
            print(json.dumps(reply), flush=True)
time.sleep(120)
"#;

/// The held processes of one test.
struct Held {
    python: &'static str,
    dir: tempfile::TempDir,
    listener: tokio::net::TcpListener,
}

impl Held {
    async fn new() -> Option<Self> {
        let python = hrdr_test_support::probe_python()?;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("held.py"), HELD).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        Some(Self {
            python,
            dir,
            listener,
        })
    }

    /// The arguments that run `HELD` in `mode`.
    fn args(&self, mode: &str) -> Vec<String> {
        vec![
            self.dir
                .path()
                .join("held.py")
                .to_string_lossy()
                .into_owned(),
            self.listener.local_addr().unwrap().port().to_string(),
            mode.to_string(),
        ]
    }

    /// Wait until one more process is up.
    async fn started(&self) -> tokio::net::TcpStream {
        use tokio::io::AsyncReadExt;
        tokio::time::timeout(HANG_GUARD, async {
            let (mut socket, _) = self.listener.accept().await.unwrap();
            socket.read_exact(&mut [0; 3]).await.unwrap();
            socket
        })
        .await
        .expect("the process starts")
    }
}

/// Wait until the process behind `socket` is gone.
async fn assert_killed(mut socket: tokio::net::TcpStream) {
    use tokio::io::AsyncReadExt;
    let mut rest = Vec::new();
    // A killed process closes its socket, or resets it on Windows.
    let _ = tokio::time::timeout(HANG_GUARD, socket.read_to_end(&mut rest))
        .await
        .expect("the process is still running");
}

/// Runs `held.py` as a child of its own on the same pipes, as a launcher does.
const WRAPPER: &str = r#"
import os, subprocess, sys
held = os.path.join(os.path.dirname(os.path.abspath(__file__)), "held.py")
sys.exit(subprocess.call([sys.executable, held] + sys.argv[1:]))
"#;

/// The arguments that run `HELD` in `mode` behind `WRAPPER`.
fn wrapped_args(held: &Held, mode: &str) -> Vec<String> {
    let wrapper = held.dir.path().join("wrapper.py");
    std::fs::write(&wrapper, WRAPPER).unwrap();
    let mut args = held.args(mode);
    args[0] = wrapper.to_string_lossy().into_owned();
    args
}

/// Shutting a client down, or dropping it, ends what its launcher started.
#[tokio::test]
async fn a_closed_acp_client_leaves_no_process_behind() {
    let Some(held) = Held::new().await else {
        return;
    };
    let spec = crate::acp::AcpServerSpec {
        name: "held".to_string(),
        command: held.python.to_string(),
        args: wrapped_args(&held, "hold"),
        env: Default::default(),
        billing: crate::acp::PROVISIONAL_ACP_BILLING,
    };
    let spawn = || {
        crate::acp::AcpClient::spawn(&spec, held.dir.path(), hrdr_tools::SandboxMode::Write)
            .expect("the launcher starts")
    };

    let client = spawn();
    let socket = held.started().await;
    client.shutdown().await;
    assert_killed(socket).await;

    let client = spawn();
    let socket = held.started().await;
    drop(client);
    assert_killed(socket).await;
}
