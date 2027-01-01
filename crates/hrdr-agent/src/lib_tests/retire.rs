//! Retiring an agent stops what it runs beside its turns.

use super::*;

/// Bounds a wait that only a failure reaches.
const HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(30);

/// Connects to the test and names itself, then answers the handshake and prompt
/// of an ACP or MCP client when its second argument is `acp`, and waits to be
/// killed: its socket closes only when the process is gone.
const HELD: &str = r#"
import json, os, socket, sys, time
held = socket.create_connection(("127.0.0.1", int(sys.argv[1])))
held.sendall(b"up\n")
if sys.argv[2] == "acp":
    http = {"mcpCapabilities": {"http": True}}
    results = {"initialize": {"protocolVersion": 1, "agentCapabilities": http},
               "tools/list": {"tools": []},
               "session/new": {"sessionId": "held"},
               "session/prompt": {"stopReason": "end_turn"}}
    for line in sys.stdin:
        msg = json.loads(line)
        if msg.get("method") == "session/new":
            here = os.path.dirname(os.path.abspath(__file__))
            with open(os.path.join(here, "bridge"), "w") as f:
                f.write(msg["params"]["mcpServers"][0]["url"])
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

/// The session-start hook in progress is killed, and neither the hooks after it
/// nor a later run of them starts.
#[tokio::test]
async fn retiring_an_agent_stops_its_hooks() {
    let shell = hrdr_tools::Shell::detect();
    if hrdr_test_support::skip_for_want_of("a shell (bash or sh)", shell.is_some()) {
        return;
    }
    let Some(held) = Held::new().await else {
        return;
    };
    let hold = format!(
        "{} {}",
        held.python,
        held.args("hold")
            .iter()
            .map(|arg| format!("\"{}\"", arg.replace('\\', "/")))
            .collect::<Vec<_>>()
            .join(" ")
    );
    let hook = |run: String| crate::HookConfig {
        event: Some("session_start".to_string()),
        on: "*".to_string(),
        glob: None,
        run,
        timeout_secs: Some(120),
        timeout_ms: None,
    };
    let marker = held.dir.path().join("ran");
    let next = format!(
        "{} -c \"open('{}', 'w')\"",
        held.python,
        marker.to_string_lossy().replace('\\', "/")
    );
    let agent = crate::AgentHandle::new(
        Agent::new(AgentConfig {
            cwd: held.dir.path().to_path_buf(),
            hooks: vec![hook(hold), hook(next)],
            project_trusted: true,
            ..Default::default()
        })
        .unwrap(),
    );
    let running = agent.clone();
    let hooks = tokio::spawn(async move {
        running
            .lock()
            .await
            .run_session_hooks(hrdr_tools::HookEvent::SessionStart)
            .await
    });
    let socket = held.started().await;

    agent.retire();

    assert_killed(socket).await;
    let notes = tokio::time::timeout(HANG_GUARD, hooks)
        .await
        .expect("the run gives up")
        .unwrap();
    assert_eq!(notes, Vec::<String>::new());
    let again = agent
        .lock()
        .await
        .run_session_hooks(hrdr_tools::HookEvent::SessionStart)
        .await;
    assert_eq!(again, Vec::<String>::new());
    assert!(!marker.exists(), "a later hook ran");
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

/// An agent whose model is the ACP agent `command` runs.
fn acp_agent(held: &Held, command: &str, args: Vec<String>) -> crate::AgentHandle {
    let mut cfg = AgentConfig {
        cwd: held.dir.path().to_path_buf(),
        model: "held://default".parse().unwrap(),
        ..Default::default()
    };
    cfg.providers.insert(
        "held".to_string(),
        crate::ProviderConfig {
            kind: Some(crate::ProviderProtocol::Acp),
            command: Some(command.to_string()),
            args,
            ..Default::default()
        },
    );
    crate::AgentHandle::new(Agent::new(cfg).unwrap())
}

/// One turn of `agent`.
async fn turn(agent: crate::AgentHandle) -> anyhow::Result<()> {
    let mut agent = agent.lock().await;
    agent.push_user_note("hello");
    tokio::time::timeout(HANG_GUARD, agent.run(crate::Mailbox::new(), |_| {}))
        .await
        .expect("the turn ends")
}

/// The ACP agent a turn left running is killed, the process its launcher
/// started with it.
#[tokio::test]
async fn retiring_an_agent_stops_its_acp_agent() {
    let Some(held) = Held::new().await else {
        return;
    };
    let agent = acp_agent(&held, held.python, wrapped_args(&held, "acp"));
    let running = tokio::spawn(turn(agent.clone()));
    let socket = held.started().await;
    running.await.unwrap().unwrap();

    agent.retire();

    assert_killed(socket).await;
    // The session kept from that turn is not used again.
    let error = turn(agent).await.expect_err("the turn is refused");
    let error = format!("{error:#}");
    assert!(error.contains("the agent was replaced"), "{error}");
}

/// The tool bridge offered to the ACP agent stops listening, while the agent
/// that offered it is still held.
#[tokio::test]
async fn retiring_an_agent_stops_its_tool_bridge() {
    let Some(held) = Held::new().await else {
        return;
    };
    let agent = acp_agent(&held, held.python, held.args("acp"));
    turn(agent.clone()).await.unwrap();
    let url = std::fs::read_to_string(held.dir.path().join("bridge")).unwrap();
    let addr: std::net::SocketAddr = url
        .strip_prefix("http://")
        .and_then(|rest| rest.strip_suffix("/mcp"))
        .expect("a bridge url")
        .parse()
        .unwrap();
    tokio::net::TcpStream::connect(addr)
        .await
        .expect("it listens");

    agent.retire();

    tokio::time::timeout(HANG_GUARD, async {
        while tokio::net::TcpStream::connect(addr).await.is_ok() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the bridge is still listening");
}

/// A bridge handed to a retired agent to hold is stopped at once.
#[tokio::test]
async fn a_bridge_held_after_the_retirement_is_stopped() {
    let task = tokio::spawn(std::future::pending::<()>());
    let servers = crate::servers::Servers::default();
    servers.shut_down();

    servers.hold_bridge(task.abort_handle());

    let error = tokio::time::timeout(HANG_GUARD, task)
        .await
        .expect("the task ends")
        .expect_err("it is aborted");
    assert!(error.is_cancelled());
}

/// A client handed to a retired agent to hold is stopped at once.
#[tokio::test]
async fn an_acp_client_held_after_the_retirement_is_killed() {
    let (ours, _theirs) = tokio::io::duplex(1024);
    let (read, write) = tokio::io::split(ours);
    let client = std::sync::Arc::new(crate::acp::AcpClient::from_io(
        tokio::io::BufReader::new(read),
        write,
    ));
    let servers = crate::servers::Servers::default();
    servers.shut_down();

    servers.hold_acp(&client);

    let error = tokio::time::timeout(HANG_GUARD, client.initialize())
        .await
        .expect("the request ends")
        .expect_err("it fails");
    assert!(
        matches!(error, crate::acp::AcpError::TransportClosed(_)),
        "{error}"
    );
}

/// A retired agent starts no ACP process: a command that does not exist is not
/// even looked up.
#[tokio::test]
async fn a_retired_agent_gets_no_acp_agent() {
    let Some(held) = Held::new().await else {
        return;
    };
    let agent = acp_agent(&held, "no-such-acp-agent", Vec::new());

    agent.retire();

    let error = turn(agent).await.expect_err("the turn is refused");
    let error = format!("{error:#}");
    assert!(error.contains("the agent was replaced"), "{error}");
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
        billing_configured: false,
        reports_cost: true,
        auth_methods: Vec::new(),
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

/// A connect that lands as the agent is retired leaves no server behind.
#[tokio::test]
async fn a_server_connected_after_the_retirement_is_shut_down() {
    let Some(held) = Held::new().await else {
        return;
    };
    let connecting = {
        let (python, args) = (held.python, held.args("acp"));
        tokio::spawn(async move {
            hrdr_tools::McpClient::connect_stdio("late", python, &args, &[]).await
        })
    };
    let socket = held.started().await;
    let (client, _tools) = tokio::time::timeout(HANG_GUARD, connecting)
        .await
        .expect("the handshake ends")
        .unwrap()
        .unwrap();
    let servers = crate::servers::Servers::default();
    servers.shut_down();

    assert!(!servers.hold_mcp(client));

    assert_killed(socket).await;
}
