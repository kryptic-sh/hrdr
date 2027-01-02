//! End-to-end TUI tests for startup notices: where they land around
//! auto-resume, and that a notice is shown once across a session.

use super::*;

/// Build a harness whose `App` took the deferred-startup path `hrdr_tui::run`
/// takes, so `spawn_auto_resume` runs asynchronously.
fn deferred_harness(
    mock: MockServer,
    tmp: tempfile::TempDir,
    config: AgentConfig,
    auto_resume: bool,
) -> Harness {
    let ui = hrdr_app::UiConfig {
        auto_resume,
        glyph_mode: Some("unicode".to_string()),
        color: Some("always".to_string()),
        ..Default::default()
    };
    let env = shared_data_home();
    let mut app =
        App::new_with_options(config, ui, TEST_LOGO, false, true, test_clipboard).unwrap();
    let rx = app.rx.take().expect("fresh app has its receiver");
    Harness {
        app,
        rx,
        _mock: mock,
        _tmp: tmp,
        _env: env,
    }
}

/// A jailed session with hooks configured and no saved session: enough to
/// produce the hooks-off-in-jail notice at startup.
fn jailed_hooks_config(mock: &MockServer, cwd: &std::path::Path) -> AgentConfig {
    AgentConfig {
        base_url: mock.base_url.clone(),
        model: "local://test-model".parse().unwrap(),
        cwd: cwd.to_path_buf(),
        context_window: Some(1000),
        sandbox: hrdr_tools::SandboxMode::Jail,
        session_sandbox: hrdr_tools::SandboxMode::Jail,
        read_only: true,
        hooks: vec![hrdr_agent::HookConfig {
            timeout_ms: None,
            event: Some("user_prompt".to_string()),
            on: "*".to_string(),
            glob: None,
            run: "echo denied >&2; exit 2".to_string(),
            timeout_secs: None,
        }],
        ..Default::default()
    }
}

/// A jailed session with hooks and a saved session that auto-resumes shows the
/// hooks notice once, after the resumed entries, and only once auto-resume has
/// replaced the transcript — the startup notice cannot be lost by that swap.
#[tokio::test]
async fn a_jailed_resumed_session_shows_the_hooks_notice_once_after_the_resumed_entries() {
    let _data_home = isolated_data_home();
    let mock = MockServer::start(vec![]).await;
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().to_path_buf();
    let saved_id = save_hub_test_session(&mock.base_url, &cwd.display().to_string(), "Jailed");
    let jsonl_path = hrdr_app::session_transcript_path(&cwd.display().to_string(), &saved_id);
    let start = serde_json::json!({
        "t": "start",
        "model": "local://test-model",
        "label": "main",
        "prompt": "earlier prompt",
        "ts": 1_700_000_000u64,
    });
    let text = serde_json::json!({"t": "text", "chunk": "earlier reply"});
    let end = serde_json::json!({
        "t": "end",
        "status": "ok",
        "bytes": 13,
        "ts": 1_700_000_100u64,
    });
    std::fs::write(&jsonl_path, format!("{start}\n{text}\n{end}\n")).unwrap();

    let config = jailed_hooks_config(&mock, &cwd);
    let mut h = deferred_harness(mock, tmp, config, true);
    h.app.spawn_connect_mcp();
    // The connection's notice lands while auto-resume is still pending, so it
    // is held for the resumed transcript rather than shown now.
    h.wait_for("the hooks notice", |msg| {
        matches!(msg, TurnMsg::McpConnected(..))
    })
    .await;
    assert!(
        !h.app
            .transcript()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::System(s) if s.contains("hooks:"))),
        "the jail notice waits for auto-resume to settle"
    );

    h.app.spawn_auto_resume();
    h.wait_for("auto-resume", |msg| {
        matches!(msg, TurnMsg::AutoResumeLoaded { .. })
    })
    .await;
    assert_eq!(h.app.state().id.as_deref(), Some(saved_id.as_str()));
    let transcript = h.app.transcript();
    let hooks: Vec<usize> = transcript
        .iter()
        .enumerate()
        .filter_map(|(i, e)| match &e.kind {
            EntryKind::System(s) if s == hrdr_agent::HOOKS_OFF_IN_JAIL_NOTICE => Some(i),
            _ => None,
        })
        .collect();
    assert_eq!(hooks.len(), 1, "one hooks notice: {transcript:?}");
    let resumed = transcript
        .iter()
        .position(|e| matches!(&e.kind, EntryKind::User(s) if s == "earlier prompt"))
        .expect("the resumed transcript has its saved entry");
    let last_resumed = transcript
        .iter()
        .rposition(|e| {
            matches!(
                &e.kind,
                EntryKind::User(_) | EntryKind::Assistant(_) | EntryKind::Tool { .. }
            )
        })
        .expect("resumed entries exist");
    assert!(
        hooks[0] > resumed && hooks[0] > last_resumed,
        "the hooks notice lands after the resumed entries"
    );

    // Starting the startup connect again must not surface it a second time.
    h.app.spawn_connect_mcp();
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    while let Ok(msg) = h.rx.try_recv() {
        h.app.on_turn_msg(msg);
    }
    assert_eq!(
        h.app
            .transcript()
            .iter()
            .filter(|e| matches!(&e.kind, EntryKind::System(s) if s == hrdr_agent::HOOKS_OFF_IN_JAIL_NOTICE))
            .count(),
        1,
        "the hooks notice is not repeated"
    );
}

/// An unjailed app with an invalid guardrail and a session that auto-resumes
/// keeps the guardrail notice: it stays queued in the agent and reaches the
/// transcript on the first turn instead of being lost with the replaced
/// startup transcript.
#[tokio::test]
async fn an_invalid_guardrail_notice_survives_auto_resume() {
    let _data_home = isolated_data_home();
    let mock = MockServer::start(vec![MockReply::Text("ok".to_string())]).await;
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().to_path_buf();
    let saved_id = save_hub_test_session(&mock.base_url, &cwd.display().to_string(), "Guardrail");

    let config = AgentConfig {
        base_url: mock.base_url.clone(),
        model: "local://test-model".parse().unwrap(),
        cwd,
        context_window: Some(1000),
        sandbox: hrdr_tools::SandboxMode::None,
        guardrails: vec![hrdr_agent::GuardrailConfig {
            pattern: "[unclosed".to_string(),
            message: "must not match".to_string(),
        }],
        ..Default::default()
    };
    let mut h = deferred_harness(mock, tmp, config, true);
    h.app.spawn_auto_resume();
    h.wait_for("auto-resume", |msg| {
        matches!(msg, TurnMsg::AutoResumeLoaded { .. })
    })
    .await;
    assert_eq!(h.app.state().id.as_deref(), Some(saved_id.as_str()));

    h.submit("hello").await;
    let notices: Vec<&str> = h
        .app
        .transcript()
        .iter()
        .filter_map(|e| match &e.kind {
            EntryKind::System(s) if s.contains("guardrail:") && s.contains("[unclosed") => {
                Some(s.as_str())
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        notices.len(),
        1,
        "the invalid guardrail notice is shown once after the resume: {:?}",
        h.app.transcript()
    );
}

/// Minimal stdio MCP server that advertises one tool, `ping`.
const MCP_TOOL_STUB: &str = r#"
import json, sys
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    m = json.loads(line)
    i = m.get("id")
    method = m.get("method")
    if method == "initialize":
        r = {"jsonrpc": "2.0", "id": i, "result": {
            "protocolVersion": "2025-06-18",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "stub", "version": "0"},
        }}
    elif method == "tools/list":
        r = {"jsonrpc": "2.0", "id": i, "result": {"tools": [{
            "name": "ping",
            "description": "probe tool",
            "inputSchema": {"type": "object"},
        }]}}
    elif i is None:
        continue
    else:
        r = {"jsonrpc": "2.0", "id": i, "error": {"code": -32601, "message": "not found"}}
    sys.stdout.write(json.dumps(r) + "\n")
    sys.stdout.flush()
"#;

/// Config for a harness with a configured MCP server that advertises
/// `stub_ping`.
fn mcp_config(tmp: &tempfile::TempDir, mock: &MockServer, py: &str) -> AgentConfig {
    let base_url = mock.base_url.clone();
    let script = tmp.path().join("mcp_stub.py");
    std::fs::write(&script, MCP_TOOL_STUB).unwrap();
    AgentConfig {
        base_url,
        model: "local://test-model".parse().unwrap(),
        cwd: tmp.path().to_path_buf(),
        context_window: Some(1000),
        sandbox: hrdr_tools::SandboxMode::None,
        mcp: vec![hrdr_agent::McpServerConfig {
            name: "stub".to_string(),
            command: Some(py.to_string()),
            args: vec!["-u".to_string(), script.display().to_string()],
            env: std::collections::HashMap::new(),
            url: None,
            transport: None,
            headers: std::collections::HashMap::new(),
            disabled: false,
        }],
        ..Default::default()
    }
}

/// A harness with a configured MCP server that advertises `stub_ping`, whose
/// startup `spawn_connect_mcp` was called while auto-resume is pending.
fn mcp_harness(tmp: tempfile::TempDir, mock: MockServer, py: &str) -> Harness {
    let config = mcp_config(&tmp, &mock, py);
    let h = deferred_harness(mock, tmp, config, true);
    h.app.spawn_connect_mcp();
    h
}

/// A prompt submitted while startup auto-resume is pending still connects the
/// configured MCP server first: its tool is on the first model request.
#[tokio::test]
async fn a_prompt_submitted_while_auto_resume_is_pending_sends_the_mcp_tool() {
    let _data_home = isolated_data_home();
    let Some(py) = hrdr_test_support::probe_python() else {
        return;
    };
    let mock = MockServer::start(vec![MockReply::Text("ok".into())]).await;
    let tmp = tempfile::tempdir().unwrap();
    let mut h = mcp_harness(tmp, mock, py);
    assert!(
        h.app.auto_resume_pending(),
        "control: auto-resume is pending when the prompt is submitted"
    );

    h.submit("hello").await;
    let bodies = h._mock.bodies();
    assert_eq!(bodies.len(), 1, "one model request: {bodies:?}");
    assert!(
        bodies[0].contains("stub_ping"),
        "the first request lists the configured MCP server's tool: {}",
        bodies[0]
    );
}

/// `/init` starts a hidden turn without waiting for auto-resume; the configured
/// MCP server's tool is still on its first model request.
#[tokio::test]
async fn init_while_auto_resume_is_pending_sends_the_mcp_tool() {
    let _data_home = isolated_data_home();
    let Some(py) = hrdr_test_support::probe_python() else {
        return;
    };
    let mock = MockServer::start(vec![MockReply::Text("wrote AGENTS.md".into())]).await;
    let tmp = tempfile::tempdir().unwrap();
    let mut h = mcp_harness(tmp, mock, py);
    assert!(
        h.app.auto_resume_pending(),
        "control: auto-resume is pending when /init is submitted"
    );

    h.submit("/init").await;
    let bodies = h._mock.bodies();
    assert_eq!(bodies.len(), 1, "one model request: {bodies:?}");
    assert!(
        bodies[0].contains("stub_ping"),
        "/init's first request lists the configured MCP server's tool: {}",
        bodies[0]
    );
}

/// A prompt submitted while an adoption switch runs still has the configured
/// MCP server's tool on its first model request.
#[tokio::test]
async fn a_prompt_submitted_while_an_adoption_switch_runs_sends_the_mcp_tool() {
    let _data_home = isolated_data_home();
    let Some(py) = hrdr_test_support::probe_python() else {
        return;
    };
    let mock = MockServer::start(vec![MockReply::Text("ok".into())]).await;
    let tmp = tempfile::tempdir().unwrap();
    let config = mcp_config(&tmp, &mock, py);
    let mut h = deferred_harness(mock, tmp, config, false);
    h.app.adoption_switch = Some(7);
    h.app.spawn_connect_mcp();
    h.wait_for("mcp connected", |msg| {
        matches!(msg, TurnMsg::McpConnected(..))
    })
    .await;
    assert!(
        h.app.adoption_switch.is_some(),
        "control: an adoption switch is still running when the prompt is submitted"
    );

    h.submit("hello").await;
    let bodies = h._mock.bodies();
    assert_eq!(bodies.len(), 1, "one model request: {bodies:?}");
    assert!(
        bodies[0].contains("stub_ping"),
        "the first request lists the configured MCP server's tool: {}",
        bodies[0]
    );
}

/// A notice that arrives while an adoption switch runs is held and shown once
/// after the switch settles.
#[tokio::test]
async fn a_notice_during_an_adoption_switch_is_shown_once_after_it() {
    let _data_home = isolated_data_home();
    let mock = MockServer::start(vec![]).await;
    let tmp = tempfile::tempdir().unwrap();
    let config = jailed_hooks_config(&mock, tmp.path());
    let mut h = deferred_harness(mock, tmp, config, false);
    h.app.adoption_switch = Some(7);
    h.app.spawn_connect_mcp();
    h.wait_for("the hooks notice", |msg| {
        matches!(msg, TurnMsg::McpConnected(..))
    })
    .await;
    assert!(
        !h.app.transcript().iter().any(|e| matches!(
            &e.kind,
            EntryKind::System(s) if s == hrdr_agent::HOOKS_OFF_IN_JAIL_NOTICE
        )),
        "the notice waits while the adoption switch runs"
    );

    h.app.on_turn_msg(TurnMsg::SwitchComplete(
        hrdr_app::PaneId::MAIN,
        7,
        hrdr_app::SwitchCompletion::default(),
    ));
    assert_eq!(
        h.app
            .transcript()
            .iter()
            .filter(|e| matches!(
                &e.kind,
                EntryKind::System(s) if s == hrdr_agent::HOOKS_OFF_IN_JAIL_NOTICE
            ))
            .count(),
        1,
        "one notice after the switch settles: {:?}",
        h.app.transcript()
    );
}

/// A startup notice (for example a migration line) is a toast, not a
/// transcript entry, so an auto-resume that replaces the transcript leaves it
/// on screen instead of dropping it.
#[tokio::test]
async fn startup_notices_survive_auto_resume_as_toasts() {
    let _data_home = isolated_data_home();
    let mock = MockServer::start(vec![]).await;
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().to_path_buf();
    let saved_id = save_hub_test_session(&mock.base_url, &cwd.display().to_string(), "Resume");
    let config = AgentConfig {
        base_url: mock.base_url.clone(),
        model: "local://test-model".parse().unwrap(),
        cwd,
        context_window: Some(1000),
        sandbox: hrdr_tools::SandboxMode::None,
        ..Default::default()
    };
    let mut h = deferred_harness(mock, tmp, config, true);
    let startup = crate::StartupInput {
        notices: vec!["migrated an old session folder".to_string()],
        ..Default::default()
    };
    h.app.show_startup_notices(&startup.notices);
    h.app.spawn_auto_resume();
    h.wait_for("auto-resume", |msg| {
        matches!(msg, TurnMsg::AutoResumeLoaded { .. })
    })
    .await;
    assert_eq!(h.app.state().id.as_deref(), Some(saved_id.as_str()));
    let bodies: Vec<&str> = h
        .app
        .toasts
        .history()
        .map(|toast| toast.body.as_str())
        .collect();
    assert!(
        bodies.contains(&"migrated an old session folder"),
        "the startup notice is still a toast after the resume: {bodies:?}"
    );
    assert!(
        !h.app.transcript().iter().any(|e| matches!(
            &e.kind,
            EntryKind::System(s) | EntryKind::Notice(s) if s == "migrated an old session folder"
        )),
        "and not a transcript entry that the resume would drop"
    );
}

/// `/new` while startup notices are held drops nothing: the held notice is
/// shown once on the new conversation's transcript.
#[tokio::test]
async fn new_while_notices_are_held_shows_them_once() {
    let _data_home = isolated_data_home();
    let mock = MockServer::start(vec![]).await;
    let tmp = tempfile::tempdir().unwrap();
    let config = jailed_hooks_config(&mock, tmp.path());
    let mut h = deferred_harness(mock, tmp, config, true);
    h.app.spawn_connect_mcp();
    h.wait_for("the hooks notice", |msg| {
        matches!(msg, TurnMsg::McpConnected(..))
    })
    .await;
    assert!(
        !h.app.transcript().iter().any(|e| matches!(
            &e.kind,
            EntryKind::System(s) if s == hrdr_agent::HOOKS_OFF_IN_JAIL_NOTICE
        )),
        "the notice is held while auto-resume is pending"
    );

    h.submit("/new").await;
    assert_eq!(
        h.app
            .transcript()
            .iter()
            .filter(|e| matches!(
                &e.kind,
                EntryKind::System(s) if s == hrdr_agent::HOOKS_OFF_IN_JAIL_NOTICE
            ))
            .count(),
        1,
        "the held notice is shown once after /new: {:?}",
        h.app.transcript()
    );
}
