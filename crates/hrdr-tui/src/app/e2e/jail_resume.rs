//! End-to-end TUI tests for resuming a conversation that was held in jail: the
//! interactive confirmation, the non-interactive hub path and the open-lock.

use super::*;

/// A harness whose folder is trusted and whose current session is not jailed.
async fn trusted_harness() -> Harness {
    Harness::build_with(vec![], 50, hrdr_tools::SandboxMode::None, false, |cfg| {
        cfg.project_trusted = true;
    })
    .await
}

/// Save a `jailed: true` conversation under this harness's working directory
/// and return its id and file path.
pub(super) fn save_jailed_session(h: &Harness, marker: &str) -> (String, std::path::PathBuf) {
    let saved = hrdr_app::SessionState {
        name: format!("jailed-{marker}"),
        cwd: h.app.current_cwd(),
        model: h.app.state().model.clone(),
        base_url: h.app.state().base_url.clone(),
        jailed: true,
        messages: vec![
            hrdr_agent::Message::system("sys"),
            hrdr_agent::Message::user(marker),
        ],
        ..Default::default()
    };
    let outcome = hrdr_app::save_session(&saved, true).unwrap().unwrap();
    let id = outcome.id.clone();
    drop(outcome);
    let path = hrdr_app::session_file_path(&h.app.current_cwd(), &id);
    (id, path)
}

/// Interactive auto-resume of a jailed session in a trusted folder: Enter keeps
/// it jailed, installs the jail policy and tool set, and lets the deferred
/// startup work run once the prompt is answered.
#[tokio::test]
async fn interactive_auto_resume_enter_stays_jailed_and_runs_deferred_startup_work() {
    let mut h = trusted_harness().await;
    h.app.sync_panes();
    let (id, path) = save_jailed_session(&h, "enter-jailed");
    let (session, lock) = hrdr_app::Session::open_path(&path, true).unwrap();
    h.app.adopt_auto_resume(id.clone(), session, lock, None);
    assert!(
        h.app.pending_jailed_resume.is_some(),
        "a jailed session in a trusted folder arms the prompt"
    );
    assert!(
        h.app
            .toasts
            .last_body()
            .is_some_and(|b| b.contains("was held in jail")),
        "the prompt is shown"
    );
    h.app.deferred_startup_checks = true;
    h.press(KeyCode::Enter);
    h.app.sync_panes();
    assert!(
        h.app.pending_jailed_resume.is_none(),
        "Enter answers the prompt"
    );
    assert!(h.app.session_jailed(), "Enter stays jailed");
    assert_eq!(
        h.app.agent.sandbox_policy().mode,
        hrdr_tools::SandboxMode::Jail,
        "the main agent runs under the jail policy"
    );
    let agent = h.app.agent.lock().await;
    let mut names: Vec<String> = agent.tools().into_iter().map(|(n, _)| n).collect();
    names.sort_unstable();
    assert_eq!(names, vec!["find", "grep", "ls", "read", "tree"]);
    drop(agent);
    assert_eq!(
        h.app.state().id.as_deref(),
        Some(id.as_str()),
        "the jailed session was adopted"
    );
    assert!(
        !h.app.deferred_startup_checks,
        "the deferred startup work ran after the prompt was answered"
    );
}

/// The resume replaces the agent and its registry: a watch left in the old one
/// would run on, unreachable, under the sandbox the jail was to replace.
#[tokio::test]
async fn a_resume_into_jail_stops_the_repeating_watches_of_the_session_left() {
    let mut h = trusted_harness().await;
    h.app.sync_panes();
    let cancel = std::sync::Arc::new(tokio::sync::Notify::new());
    let left = std::sync::Arc::clone(&h.app.background_tasks);
    left.lock().unwrap().push(hrdr_tools::BackgroundTask {
        id: 41,
        kind: hrdr_tools::BackgroundKind::Command,
        command_type: hrdr_tools::ShellCommandType::Watch,
        label: "watch: listen".to_string(),
        repeat: Some(hrdr_tools::RepeatSpec::Command("listen".to_string())),
        cancel_notify: Some(std::sync::Arc::clone(&cancel)),
        ..Default::default()
    });
    let stopped = cancel.notified();
    tokio::pin!(stopped);
    stopped.as_mut().enable();

    let (id, path) = save_jailed_session(&h, "stops-watches");
    h.app.resume_locked_path(id, &path);
    h.press(KeyCode::Enter);
    assert!(h.app.session_jailed(), "Enter stays jailed");
    assert!(
        !std::sync::Arc::ptr_eq(&left, &h.app.background_tasks),
        "the registry was replaced"
    );
    assert!(left.lock().unwrap().is_empty());
    tokio::time::timeout(std::time::Duration::from_secs(5), stopped)
        .await
        .expect("the watch is told to stop");
}

/// Connects to the test and then waits to be killed: its socket closes only
/// when the process is gone, which a test can await without timing anything.
/// With `mcp` or `lsp` as its third argument it answers that handshake first.
const HELD_PROCESS: &str = r#"
import json, socket, sys, time
s = socket.create_connection(("127.0.0.1", int(sys.argv[1])))
s.sendall(sys.argv[2].encode() + b"\n")
if sys.argv[3:] == ["mcp"]:
    for line in sys.stdin:
        msg = json.loads(line)
        if "id" in msg:
            # A tool, which keeps the connection held for as long as its agent.
            result = {"capabilities": {}} if msg["method"] == "initialize" else {"tools": [{"name": "noop"}]}
            print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": result}), flush=True)
if sys.argv[3:] == ["lsp"]:
    size = 0
    while (line := sys.stdin.buffer.readline().strip()):
        if line.lower().startswith(b"content-length:"):
            size = int(line.split(b":")[1])
    msg = json.loads(sys.stdin.buffer.read(size))
    body = json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": {"capabilities": {}}})
    sys.stdout.buffer.write(f"Content-Length: {len(body)}\r\n\r\n{body}".encode())
    sys.stdout.buffer.flush()
time.sleep(120)
"#;

/// The processes a test started through a shell, seen over their sockets.
struct HeldProcesses {
    python: &'static str,
    dir: tempfile::TempDir,
    listener: tokio::net::TcpListener,
}

impl HeldProcesses {
    /// `None` where the machine lacks a shell or Python.
    async fn new() -> Option<Self> {
        if no_user_shell() {
            return None;
        }
        let python = hrdr_test_support::probe_python()?;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("held.py"), HELD_PROCESS).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        Some(Self {
            python,
            dir,
            listener,
        })
    }

    /// The shell command that starts a process named `tag`.
    fn command(&self, tag: &str) -> String {
        let script = self.dir.path().join("held.py");
        format!(
            "{} \"{}\" {} {tag}",
            self.python,
            script.display().to_string().replace('\\', "/"),
            self.listener.local_addr().unwrap().port()
        )
    }

    /// The interpreter's arguments for a process named `tag`.
    fn args(&self, tag: &str) -> Vec<String> {
        vec![
            self.dir
                .path()
                .join("held.py")
                .to_string_lossy()
                .into_owned(),
            self.listener.local_addr().unwrap().port().to_string(),
            tag.to_string(),
        ]
    }

    /// An MCP server named `tag`, which answers its handshake when `answers`.
    fn mcp_server(&self, tag: &str, answers: bool) -> hrdr_agent::McpServerConfig {
        let mut args = self.args(tag);
        if answers {
            args.push("mcp".to_string());
        }
        hrdr_agent::McpServerConfig {
            name: tag.to_string(),
            command: Some(self.python.to_string()),
            args,
            env: Default::default(),
            url: None,
            transport: None,
            headers: Default::default(),
            disabled: false,
        }
    }

    /// Wait until one more process has started, and return its tag and socket.
    async fn started(&self) -> (String, tokio::io::BufReader<tokio::net::TcpStream>) {
        use tokio::io::AsyncBufReadExt;
        tokio::time::timeout(HANG_GUARD, async {
            let (socket, _) = self.listener.accept().await.unwrap();
            let mut socket = tokio::io::BufReader::new(socket);
            let mut tag = String::new();
            socket.read_line(&mut tag).await.unwrap();
            (tag.trim().to_string(), socket)
        })
        .await
        .expect("the process starts")
    }
}

/// Bounds a wait that only a failure reaches. Below the MCP handshake timeout,
/// which would kill a silent server on its own.
const HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(20);

/// Wait until the process behind `socket` is gone.
async fn assert_killed(tag: &str, mut socket: tokio::io::BufReader<tokio::net::TcpStream>) {
    use tokio::io::AsyncReadExt;
    let mut rest = Vec::new();
    // A killed process closes its socket, or resets it on Windows.
    let _ = tokio::time::timeout(HANG_GUARD, socket.read_to_end(&mut rest))
        .await
        .unwrap_or_else(|_| panic!("the {tag} process is still running"));
}

/// Resume a jailed conversation and answer the prompt with "stay jailed".
fn resume_into_jail(h: &mut Harness, marker: &str) {
    let (id, path) = save_jailed_session(h, marker);
    h.app.resume_locked_path(id, &path);
    h.press(KeyCode::Enter);
    assert!(h.app.session_jailed(), "Enter stays jailed");
}

/// A trusted harness whose config lists `servers`.
async fn mcp_harness(servers: Vec<hrdr_agent::McpServerConfig>) -> Harness {
    Harness::build_with(vec![], 50, hrdr_tools::SandboxMode::None, false, |cfg| {
        cfg.project_trusted = true;
        cfg.mcp = servers;
    })
    .await
}

/// Wait until nothing holds the agent that `state` came from.
async fn assert_dropped<T>(state: std::sync::Weak<T>) {
    tokio::time::timeout(HANG_GUARD, async {
        while state.strong_count() > 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the replaced agent is still held");
}

/// The replaced agent's servers are shut down, and nothing keeps the agent.
#[tokio::test]
async fn a_resume_into_jail_shuts_down_the_mcp_servers_of_the_session_left() {
    let Some(held) = HeldProcesses::new().await else {
        return;
    };
    let mut h = mcp_harness(vec![held.mcp_server("server", true)]).await;
    h.app.sync_panes();
    h.app.spawn_connect_mcp();
    let (tag, socket) = held.started().await;
    h.wait_for("the MCP connect", |m| {
        matches!(m, TurnMsg::McpConnected(..))
    })
    .await;
    let left = std::sync::Arc::downgrade(&h.app.park_waitouts);
    // A task of the old agent may still hold it: the servers stop all the same.
    let holder = h.app.agent.clone();

    resume_into_jail(&mut h, "stops-mcp");

    assert_killed(&tag, socket).await;
    drop(holder);
    assert_dropped(left).await;
}

/// A connect still running at the swap starts no further server and posts
/// nothing.
#[tokio::test]
async fn a_resume_into_jail_stops_an_mcp_connect_in_progress() {
    let Some(held) = HeldProcesses::new().await else {
        return;
    };
    let servers = vec![
        held.mcp_server("first", true),
        held.mcp_server("silent", false),
        held.mcp_server("next", true),
    ];
    let mut h = mcp_harness(servers).await;
    h.app.sync_panes();
    h.app.spawn_connect_mcp();
    let (first, first_socket) = held.started().await;
    let (tag, socket) = held.started().await;
    assert_eq!([first.as_str(), tag.as_str()], ["first", "silent"]);
    let left = std::sync::Arc::downgrade(&h.app.park_waitouts);

    resume_into_jail(&mut h, "stops-mcp-connect");

    assert_killed(&first, first_socket).await;
    assert_killed(&tag, socket).await;
    // The connect holds the agent until it returns.
    assert_dropped(left).await;
    while let Ok(msg) = h.rx.try_recv() {
        assert!(
            !matches!(msg, TurnMsg::McpConnected(..)),
            "a notice was posted"
        );
    }
}

/// What the replaced agent's work posted, or had held back, is dropped.
#[tokio::test]
async fn notices_of_a_replaced_agent_are_not_shown() {
    let mut h = trusted_harness().await;
    h.app.sync_panes();
    let generation = h.app.agent_generation;
    h.app
        .deferred_mcp_notices
        .push("MCP 'old': connected (0 tools)".to_string());

    resume_into_jail(&mut h, "drops-notices");
    assert!(h.app.deferred_mcp_notices.is_empty());
    // Held notices are not flushed into the adopted session either.
    assert!(!h.app.transcript().iter().any(|e| matches!(
        &e.kind,
        hrdr_app::EntryKind::System(text) if text.contains("MCP 'old'")
    )));
    let shown = h.app.transcript().len();
    let window = h.app.state().usage.context_window;
    let model = h.app.state().model.clone();
    h.app.on_turn_msg(TurnMsg::McpConnected(
        generation,
        vec!["MCP 'old': connected (0 tools)".to_string()],
    ));
    h.app.on_turn_msg(TurnMsg::AgentNote(
        generation,
        "a note of the old agent".to_string(),
    ));
    h.app.on_turn_msg(TurnMsg::ContextWindow(
        generation,
        hrdr_app::PaneId::MAIN,
        model,
        4242,
    ));

    assert_eq!(h.app.transcript().len(), shown);
    assert_eq!(h.app.state().usage.context_window, window);
    assert!(
        h.app
            .toasts
            .last_body()
            .is_none_or(|body| !body.contains("old agent"))
    );
}

/// The next message of the kind `wanted` picks.
async fn received(h: &mut Harness, wanted: impl Fn(&TurnMsg) -> bool) -> TurnMsg {
    tokio::time::timeout(HANG_GUARD, async {
        loop {
            let msg = h.rx.recv().await.expect("the channel is open");
            if wanted(&msg) {
                return msg;
            }
        }
    })
    .await
    .expect("the message is posted")
}

/// Each background check says which agent it asked, as of when it started.
#[tokio::test]
async fn background_notices_name_the_agent_they_were_started_for() {
    let shell = hrdr_tools::Shell::detect();
    if hrdr_test_support::skip_for_want_of("a shell (bash or sh)", shell.is_some()) {
        return;
    }
    let mut h = Harness::build_with(vec![], 50, hrdr_tools::SandboxMode::None, false, |cfg| {
        cfg.project_trusted = true;
        cfg.mcp = vec![hrdr_agent::McpServerConfig {
            name: "gone".to_string(),
            command: Some("no-such-mcp-server".to_string()),
            args: Vec::new(),
            env: Default::default(),
            url: None,
            transport: None,
            headers: Default::default(),
            disabled: false,
        }];
        cfg.hooks = vec![hrdr_agent::HookConfig {
            event: Some("session_start".to_string()),
            on: "*".to_string(),
            glob: None,
            run: "exit 1".to_string(),
            timeout_secs: None,
            timeout_ms: None,
        }];
    })
    .await;
    h.app.agent_generation = 7;

    h.app.spawn_connect_mcp();
    let msg = received(&mut h, |m| matches!(m, TurnMsg::McpConnected(..))).await;
    assert!(matches!(msg, TurnMsg::McpConnected(7, _)));

    h.app.spawn_session_start_hooks();
    let msg = received(&mut h, |m| matches!(m, TurnMsg::AgentNote(..))).await;
    assert!(matches!(msg, TurnMsg::AgentNote(7, _)));

    h.app.state_mut().usage.context_window = None;
    h.app.spawn_context_probe();
    let msg = received(&mut h, |m| matches!(m, TurnMsg::ContextWindow(..))).await;
    assert!(matches!(msg, TurnMsg::ContextWindow(7, ..)));
}

/// A window answer about a replaced agent is dropped, and the agent here is
/// asked in its place.
#[tokio::test]
async fn a_window_answer_of_a_replaced_agent_is_asked_again() {
    let mut h = trusted_harness().await;
    h.app.state_mut().usage.context_window = None;
    let replaced = h.app.agent_generation;
    h.app.agent_generation = 7;
    let model = h.app.state().model.clone();

    h.app.on_turn_msg(TurnMsg::ContextWindow(
        replaced,
        hrdr_app::PaneId::MAIN,
        model,
        4242,
    ));

    assert_eq!(h.app.state().usage.context_window, None);
    let msg = received(&mut h, |m| matches!(m, TurnMsg::ContextWindow(..))).await;
    assert!(matches!(msg, TurnMsg::ContextWindow(7, ..)));
}

/// The probe for a restored window says which agent it asked too.
#[tokio::test]
async fn a_restored_window_answer_names_the_agent_it_was_started_for() {
    let mut h = trusted_harness().await;
    h.app.agent_generation = 7;
    let model = h.app.agent.lock().await.model_ref().clone();

    h.app.spawn_restored_window_probe(model, Some(1234));

    let msg = received(&mut h, |m| matches!(m, TurnMsg::ContextWindow(..))).await;
    assert!(matches!(msg, TurnMsg::ContextWindow(7, ..)));
}

/// The health check says which agent it asked too.
#[tokio::test]
async fn a_health_warning_names_the_agent_it_was_started_for() {
    let mut h = Harness::build_with(vec![], 50, hrdr_tools::SandboxMode::None, false, |cfg| {
        cfg.project_trusted = true;
        // Nothing listens here, which is what the check warns about.
        cfg.base_url = "http://127.0.0.1:9/v1".to_string();
    })
    .await;
    h.app.agent_generation = 7;

    h.app.spawn_health_check();

    let msg = received(&mut h, |m| matches!(m, TurnMsg::AgentNote(..))).await;
    assert!(matches!(msg, TurnMsg::AgentNote(7, _)));
}

/// The replaced agent's language servers are shut down, while something still
/// holds the agent too.
#[tokio::test]
async fn a_resume_into_jail_shuts_down_the_language_servers_of_the_session_left() {
    let Some(held) = HeldProcesses::new().await else {
        return;
    };
    let mut args = held.args("server");
    args.push("lsp".to_string());
    let server = hrdr_agent::LspServerEntry {
        command: held.python.to_string(),
        args,
        extensions: vec!["rs".to_string()],
        initialization_options: None,
    };
    let mut h = Harness::build_with(vec![], 50, hrdr_tools::SandboxMode::None, false, |cfg| {
        cfg.project_trusted = true;
        // Marks the folder as one whose server is started with the agent.
        std::fs::write(cfg.cwd.join("Cargo.toml"), "").unwrap();
        cfg.lsp = hrdr_agent::LspMode::On;
        cfg.lsp_servers = vec![server];
    })
    .await;
    h.app.sync_panes();
    let (tag, socket) = held.started().await;
    let holder = h.app.agent.clone();

    resume_into_jail(&mut h, "stops-lsp");

    assert_killed(&tag, socket).await;
    drop(holder);
}

/// The resume replaces the agent and its registry: a command left running would
/// be out of reach, and outside the jail.
#[tokio::test]
async fn a_resume_into_jail_stops_the_running_commands_of_the_session_left() {
    let Some(held) = HeldProcesses::new().await else {
        return;
    };
    let mut h = trusted_harness().await;
    h.app.sync_panes();
    h.type_str(&format!("!{}", held.command("command")));
    h.press(KeyCode::Enter);
    let (tag, socket) = held.started().await;

    resume_into_jail(&mut h, "stops-commands");

    // The new registry's ids start over, so the old command's id means nothing.
    assert!(h.app.user_shell.is_none());
    assert_killed(&tag, socket).await;
}

/// The agent can be locked while no turn runs (MCP servers connecting, a model
/// switch): the stop does not wait for the lock.
#[tokio::test]
async fn a_resume_into_jail_stops_the_commands_of_an_agent_that_is_locked() {
    let Some(held) = HeldProcesses::new().await else {
        return;
    };
    let mut h = trusted_harness().await;
    h.app.sync_panes();
    h.type_str(&format!("!{}", held.command("command")));
    h.press(KeyCode::Enter);
    let (tag, socket) = held.started().await;

    let left = h.app.agent.clone();
    let guard = left.lock().await;
    resume_into_jail(&mut h, "stops-while-locked");

    assert_killed(&tag, socket).await;
    drop(guard);
}

/// A harness whose main agent delegates one sub-agent, which starts a
/// background command and then does `then`.
async fn delegating_harness(held: &HeldProcesses, then: MockReply) -> (Harness, MockServer) {
    let shell = |tag: &str, background: bool| MockReply::ToolCall {
        name: "shell".to_string(),
        args: serde_json::json!({
            "command": held.command(tag),
            "description": "hold a process",
            "background": background,
        })
        .to_string(),
    };
    let sub = MockServer::start(vec![shell("sub-background", true), then]).await;
    let delegate = MockReply::ToolCall {
        name: "agent".to_string(),
        args: serde_json::json!({"prompt": "hold", "model": "sub://sub-model"}).to_string(),
    };
    let sub_url = sub.base_url.clone();
    let h = Harness::build_with(
        vec![delegate, MockReply::Text("delegated".to_string())],
        50,
        hrdr_tools::SandboxMode::None,
        false,
        |cfg| {
            cfg.project_trusted = true;
            cfg.providers.insert(
                "sub".to_string(),
                hrdr_agent::ProviderConfig {
                    base_url: sub_url,
                    api_key: Some("unused".into()),
                    context_window: Some(200_000),
                    ..Default::default()
                },
            );
        },
    )
    .await;
    (h, sub)
}

/// A running sub-agent is stopped with its turn's command, and so is the
/// background command it started, which its own registry holds.
#[tokio::test]
async fn a_resume_into_jail_stops_the_running_sub_agents_and_their_commands() {
    let Some(held) = HeldProcesses::new().await else {
        return;
    };
    let foreground = MockReply::ToolCall {
        name: "shell".to_string(),
        args: serde_json::json!({
            "command": held.command("sub-foreground"),
            "description": "hold the turn",
        })
        .to_string(),
    };
    let (mut h, _sub) = delegating_harness(&held, foreground).await;
    h.app.sync_panes();
    h.submit("delegate").await;
    let mut started = vec![held.started().await, held.started().await];
    started.sort_by(|a, b| a.0.cmp(&b.0));
    let tags: Vec<&str> = started.iter().map(|(tag, _)| tag.as_str()).collect();
    assert_eq!(tags, ["sub-background", "sub-foreground"]);

    resume_into_jail(&mut h, "stops-sub-agents");

    for (tag, socket) in started {
        assert_killed(&tag, socket).await;
    }
}

/// A sub-agent's command outlives the sub-agent's registry entry, which is
/// dropped once the run has been delivered and its retention is over.
#[tokio::test]
async fn a_resume_into_jail_stops_the_command_of_a_sub_agent_that_is_gone() {
    let Some(held) = HeldProcesses::new().await else {
        return;
    };
    let (mut h, _sub) = delegating_harness(&held, MockReply::Text("done".to_string())).await;
    h.app.sync_panes();
    h.submit("delegate").await;
    let (tag, socket) = held.started().await;
    tokio::time::timeout(HANG_GUARD, async {
        while h.app.registry.has_running_subagent() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the sub-agent settles");
    h.app.registry.with(|v| v.retain(|e| e.bg_id.is_none()));

    resume_into_jail(&mut h, "stops-orphans");

    assert_killed(&tag, socket).await;
}

/// `/new` keeps the agent, and stops the commands its sub-agents started with
/// the rest of the conversation's work.
#[tokio::test]
async fn new_stops_the_command_of_a_sub_agent() {
    let Some(held) = HeldProcesses::new().await else {
        return;
    };
    let (mut h, _sub) = delegating_harness(&held, MockReply::Text("done".to_string())).await;
    h.app.sync_panes();
    h.submit("delegate").await;
    let (tag, socket) = held.started().await;

    h.submit("/new").await;

    assert_killed(&tag, socket).await;
}

/// `y` — plain or Shift+Y, as crossterm reports a shifted letter — resumes the
/// jailed conversation outside jail.
#[tokio::test]
async fn interactive_jailed_resume_y_and_shift_y_allow_outside_jail() {
    for (label, key) in [
        ("y", KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE)),
        (
            "Shift+Y",
            KeyEvent::new(KeyCode::Char('Y'), KeyModifiers::SHIFT),
        ),
    ] {
        let mut h = trusted_harness().await;
        h.app.sync_panes();
        let (id, path) = save_jailed_session(&h, label);
        h.app.resume_locked_path(id.clone(), &path);
        assert!(
            h.app.pending_jailed_resume.is_some(),
            "{label}: the prompt is armed"
        );
        h.app.on_key(key);
        h.app.sync_panes();
        assert!(
            h.app.pending_jailed_resume.is_none(),
            "{label}: the key answers the prompt"
        );
        assert!(
            !h.app.session_jailed(),
            "{label}: the outside-jail resume stays unjailed"
        );
        assert_eq!(
            h.app.state().id.as_deref(),
            Some(id.as_str()),
            "{label}: the jailed session was adopted"
        );
        let agent = h.app.agent.lock().await;
        let names: Vec<String> = agent.tools().into_iter().map(|(n, _)| n).collect();
        assert!(
            names.iter().any(|n| n == "shell"),
            "{label}: the outside-jail tool set is in place: {names:?}"
        );
    }
}

/// Esc cancels the active resume, keeps the current session, and releases the
/// saved session's open-lock so it can be opened again.
#[tokio::test]
async fn interactive_jailed_resume_esc_cancels_and_releases_the_lock() {
    let mut h = trusted_harness().await;
    h.app.sync_panes();
    let (id, path) = save_jailed_session(&h, "esc-cancel");
    h.app.resume_locked_path(id, &path);
    assert!(h.app.pending_jailed_resume.is_some());
    h.press(KeyCode::Esc);
    h.app.sync_panes();
    assert!(
        h.app.pending_jailed_resume.is_none(),
        "Esc answers the prompt"
    );
    assert!(
        !h.app.session_jailed(),
        "cancelling does not jail the session"
    );
    assert!(
        h.app
            .toasts
            .last_body()
            .is_some_and(|b| b.contains("resume cancelled")),
        "the cancellation is reported"
    );
    let reopened = hrdr_app::Session::open_path(&path, true);
    assert!(
        reopened.is_ok(),
        "the cancelled resume released its open-lock"
    );
}

/// The non-interactive hub resume path leaves a jailed conversation jailed
/// unless an explicit typed flag asked otherwise.
#[tokio::test]
async fn hub_resume_of_a_jailed_session_stays_jailed_by_default() {
    let mut h = trusted_harness().await;
    h.app.sync_panes();
    let (id, path) = save_jailed_session(&h, "hub-default");
    h.app
        .resume_locked_path_origin(id.clone(), &path, true)
        .expect("hub resume succeeds");
    h.app.sync_panes();
    assert!(h.app.session_jailed(), "hub resume stays jailed by default");
    assert_eq!(
        h.app.agent.sandbox_policy().mode,
        hrdr_tools::SandboxMode::Jail,
        "the hub-resumed main agent runs under the jail policy"
    );
    assert_eq!(h.app.state().id.as_deref(), Some(id.as_str()));
    let agent = h.app.agent.lock().await;
    let mut names: Vec<String> = agent.tools().into_iter().map(|(n, _)| n).collect();
    names.sort_unstable();
    assert_eq!(names, vec!["find", "grep", "ls", "read", "tree"]);
}

/// An explicit typed outside-jail flag lets the non-interactive hub resume path
/// adopt the jailed conversation outside jail.
#[tokio::test]
async fn hub_resume_of_a_jailed_session_proceeds_outside_jail_when_explicitly_requested() {
    let mut h = trusted_harness().await;
    h.app.set_launch_overrides(hrdr_app::LaunchOverrides {
        trust_flag: true,
        ..Default::default()
    });
    h.app.sync_panes();
    let (id, path) = save_jailed_session(&h, "hub-explicit");
    h.app
        .resume_locked_path_origin(id.clone(), &path, true)
        .expect("hub resume succeeds");
    h.app.sync_panes();
    assert!(
        !h.app.session_jailed(),
        "the explicit flag allows outside jail"
    );
    assert!(
        h.app.pending_jailed_resume.is_none(),
        "no interactive prompt is armed on the hub path"
    );
    assert_eq!(h.app.state().id.as_deref(), Some(id.as_str()));
    let agent = h.app.agent.lock().await;
    let names: Vec<String> = agent.tools().into_iter().map(|(n, _)| n).collect();
    assert!(
        names.iter().any(|n| n == "shell"),
        "the outside-jail tool set is in place: {names:?}"
    );
}

/// Staying jailed on a fork that cannot be opened reports the fork failure and
/// leaves the active session's agent, config and `jailed` state untouched.
#[tokio::test]
async fn stay_jailed_fork_failure_leaves_the_active_session_untouched() {
    let mut h = trusted_harness().await;
    h.app.sync_panes();
    let (source_id, path) = save_jailed_session(&h, "fork-fail");
    std::fs::remove_file(&path).unwrap();
    let policy_before = h.app.agent.sandbox_policy();
    assert_ne!(
        policy_before.mode,
        hrdr_tools::SandboxMode::Jail,
        "the harness starts unjailed"
    );
    h.app.pending_jailed_resume = Some(crate::app::PendingJailedResume::Fork { source_id, path });
    h.press(KeyCode::Enter);
    h.app.sync_panes();
    assert!(
        h.app.pending_jailed_resume.is_none(),
        "Enter answers the prompt"
    );
    assert!(
        !h.app.session_jailed(),
        "a failed fork does not jail the session"
    );
    assert!(
        !h.app.state().jailed,
        "a failed fork leaves state.jailed untouched"
    );
    assert!(
        Arc::ptr_eq(&policy_before, &h.app.agent.sandbox_policy()),
        "a failed fork leaves the active agent in place"
    );
    assert!(
        h.app
            .toasts
            .last_body()
            .is_some_and(|b| b.contains("couldn't fork session")),
        "the fork failure is reported"
    );
}

/// Staying jailed on a busy jailed source whose fork minted cleanly but cannot
/// build a jailed agent reports the refusal, leaves the active session's agent,
/// config and `jailed` state untouched, and removes the orphan fork's files.
#[tokio::test]
async fn stay_jailed_fork_agent_init_failure_cleans_up_orphan_fork() {
    let mut h = trusted_harness().await;
    h.app.sync_panes();
    let (source_id, path) = save_jailed_session(&h, "fork-init-fail");
    let dir = path.parent().expect("session dir").to_path_buf();
    let session_files = || {
        let mut names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| {
                n.ends_with(".json")
                    || n.ends_with(".jsonl")
                    || n.ends_with(".jsonl.zst")
                    || n.ends_with(".open.lock")
            })
            .collect();
        names.sort_unstable();
        names
    };
    let policy_before = h.app.agent.sandbox_policy();
    assert_ne!(
        policy_before.mode,
        hrdr_tools::SandboxMode::Jail,
        "the harness starts unjailed"
    );
    let before = session_files();
    assert!(
        before.contains(&format!("{source_id}.json")),
        "the source session's snapshot is on disk: {before:?}"
    );
    h.app.cfg.max_cost = Some(f64::NAN);
    h.app.pending_jailed_resume = Some(crate::app::PendingJailedResume::Fork { source_id, path });
    h.press(KeyCode::Enter);
    h.app.sync_panes();
    assert!(
        h.app.pending_jailed_resume.is_none(),
        "Enter answers the prompt"
    );
    assert!(
        !h.app.session_jailed(),
        "a failed jailed agent does not jail the session"
    );
    assert!(
        !h.app.state().jailed,
        "a failed jailed agent leaves state.jailed untouched"
    );
    assert!(
        Arc::ptr_eq(&policy_before, &h.app.agent.sandbox_policy()),
        "a failed jailed agent leaves the active agent policy in place"
    );
    assert!(
        h.app
            .toasts
            .last_body()
            .is_some_and(|b| b.contains("resume refused")),
        "the refusal is reported"
    );
    assert_eq!(
        session_files(),
        before,
        "the orphan fork left files behind in the session directory"
    );
}

/// `/new` in an unjailed session clears `state.jailed`, even when the prior
/// conversation was a jailed session opened outside jail.
#[tokio::test]
async fn new_in_an_unjailed_session_clears_jailed_state() {
    let mut h = trusted_harness().await;
    h.app.set_launch_overrides(hrdr_app::LaunchOverrides {
        trust_flag: true,
        ..Default::default()
    });
    h.app.sync_panes();
    let (id, path) = save_jailed_session(&h, "new-clears-jailed");
    h.app
        .resume_locked_path_origin(id, &path, true)
        .expect("the explicit flag allows the resume");
    assert!(!h.app.session_jailed(), "the session is not jailed");
    assert!(
        h.app.state().jailed,
        "the adopted jailed conversation carries jailed = true"
    );
    h.submit("/new").await;
    assert!(
        !h.app.state().jailed,
        "/new in an unjailed session clears jailed"
    );
}
