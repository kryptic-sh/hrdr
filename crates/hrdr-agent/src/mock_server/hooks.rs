use super::*;

/// Whether the hook tests below must skip for want of a shell to run hooks
/// through — locally only; on CI a missing shell fails them.
fn no_hook_shell() -> bool {
    hrdr_test_support::skip_for_want_of(
        "a shell (PowerShell, bash, or sh)",
        hrdr_tools::Shell::detect().is_some(),
    )
}

fn hook_stdout(text: &str) -> String {
    match hrdr_tools::Shell::detect().expect("a shell to run hooks with") {
        hrdr_tools::Shell::Bash | hrdr_tools::Shell::Posix => format!("echo {text}"),
        hrdr_tools::Shell::PowerShell => format!("Write-Output '{text}'"),
    }
}

fn hook_stderr_exit(text: &str, code: u8) -> String {
    match hrdr_tools::Shell::detect().expect("a shell to run hooks with") {
        hrdr_tools::Shell::Bash | hrdr_tools::Shell::Posix => {
            format!("echo {text} >&2; exit {code}")
        }
        hrdr_tools::Shell::PowerShell => {
            format!("[Console]::Error.WriteLine('{text}'); exit {code}")
        }
    }
}

/// One `[[hooks]]` entry with an `event`, for the lifecycle tests.
fn event_hook_cfg(event: &str, on: &str, run: &str) -> crate::HookConfig {
    crate::HookConfig {
        timeout_ms: None,
        event: Some(event.to_string()),
        on: on.to_string(),
        glob: None,
        run: run.to_string(),
        timeout_secs: None,
    }
}

/// A post-edit file hook entry for the jail tests.
fn file_hook_cfg(on: &str, run: &str) -> crate::HookConfig {
    crate::HookConfig {
        timeout_ms: None,
        event: None,
        on: on.to_string(),
        glob: None,
        run: run.to_string(),
        timeout_secs: None,
    }
}

/// A shell command that creates `marker`, portable across the detected shell.
fn marker_cmd(shell: hrdr_tools::Shell, marker: &std::path::Path) -> String {
    let quoted = shell.quote(&marker.to_string_lossy());
    match shell {
        hrdr_tools::Shell::Bash | hrdr_tools::Shell::Posix => format!("touch {quoted}"),
        hrdr_tools::Shell::PowerShell => {
            format!("New-Item -ItemType File -Path {quoted} -Force | Out-Null")
        }
    }
}

/// A blocking (`exit 2`) hook command that also creates `marker`.
fn blocking_marker_cmd(shell: hrdr_tools::Shell, marker: &std::path::Path) -> String {
    let quoted = shell.quote(&marker.to_string_lossy());
    match shell {
        hrdr_tools::Shell::Bash | hrdr_tools::Shell::Posix => {
            format!("touch {quoted}; echo denied >&2; exit 2")
        }
        hrdr_tools::Shell::PowerShell => format!(
            "New-Item -ItemType File -Path {quoted} -Force | Out-Null; \
             [Console]::Error.WriteLine('denied'); exit 2"
        ),
    }
}

/// A jailed config for the mock server: effective mode `jail`.
fn jailed_cfg(base_url: String, cwd: &std::path::Path) -> crate::AgentConfig {
    let mut cfg = test_cfg(base_url, cwd);
    cfg.sandbox = hrdr_tools::SandboxMode::Jail;
    cfg.session_sandbox = hrdr_tools::SandboxMode::Jail;
    cfg.read_only = true;
    cfg
}

/// A write-mode config for the control tests.
fn write_cfg(base_url: String, cwd: &std::path::Path) -> crate::AgentConfig {
    let mut cfg = test_cfg(base_url, cwd);
    cfg.sandbox = hrdr_tools::SandboxMode::Write;
    cfg.read_only = false;
    cfg
}

/// A `pre_tool` hook exiting 2 vetoes the call: the tool never runs and
/// the model sees the hook's stderr as the tool error. A `post_tool`
/// hook's failure rides back appended to the (successful) result.
#[tokio::test]
async fn tool_hooks_block_and_annotate() {
    if no_hook_shell() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let test_file = dir.path().join("data.txt");
    std::fs::write(&test_file, "file content").unwrap();
    let args_json = serde_json::to_string(&json!({"path": test_file.to_string_lossy()})).unwrap();

    let tool_round = |id: &str| {
        MockResp::Sse(vec![
            tool_start_chunk(id, &format!("call_{id}"), "read"),
            tool_args_chunk(id, &args_json),
            tool_calls_stop_chunk(id),
            "[DONE]".to_string(),
        ])
    };
    let server = MockServer::start(vec![
        tool_round("c1"),
        MockResp::Sse(vec![
            text_chunk("c2", "Done"),
            stop_chunk("c2"),
            "[DONE]".to_string(),
        ]),
    ])
    .await;

    let mut cfg = test_cfg(server.base_url(), dir.path());
    cfg.hooks = vec![
        // Vetoes the read…
        event_hook_cfg("pre_tool", "read", &hook_stderr_exit("not-allowed", 2)),
        // …so this one must never fire for the blocked call.
        event_hook_cfg("post_tool", "read", &hook_stderr_exit("lint-warning", 1)),
    ];
    let mut agent = Agent::new(cfg).unwrap();
    let mut events: Vec<AgentEvent> = Vec::new();
    agent
        .run_input("read the file", |ev| events.push(ev.into_event()))
        .await
        .unwrap();
    let blocked = events.iter().any(|e| {
        matches!(e, AgentEvent::ToolEnd { name, ok: false, result, .. }
                    if name == "read" && result.contains("blocked by pre_tool hook: not-allowed"))
    });
    assert!(blocked, "the pre_tool hook vetoed the call: {events:?}");

    // Same shape without the veto: the post_tool note rides the result.
    let server = MockServer::start(vec![
        tool_round("c1"),
        MockResp::Sse(vec![
            text_chunk("c2", "Done"),
            stop_chunk("c2"),
            "[DONE]".to_string(),
        ]),
    ])
    .await;
    let mut cfg = test_cfg(server.base_url(), dir.path());
    cfg.hooks = vec![event_hook_cfg(
        "post_tool",
        "*",
        &hook_stderr_exit("lint-warning", 1),
    )];
    let mut agent = Agent::new(cfg).unwrap();
    let mut events: Vec<AgentEvent> = Vec::new();
    agent
        .run_input("read the file", |ev| events.push(ev.into_event()))
        .await
        .unwrap();
    let annotated = events.iter().any(|e| {
        matches!(e, AgentEvent::ToolEnd { name, ok: true, result, .. }
                    if name == "read"
                        && result.contains("file content")
                        && result.contains("lint-warning"))
    });
    assert!(annotated, "the post_tool note rides the result: {events:?}");
}

/// `user_prompt` hooks bracket the message: stdout is injected as
/// context for the model (the history's user message carries it), and
/// exit 2 blocks the turn before anything enters history.
#[tokio::test]
async fn user_prompt_hooks_inject_and_block() {
    if no_hook_shell() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let server = MockServer::start(vec![MockResp::Sse(vec![
        text_chunk("c1", "ok"),
        stop_chunk("c1"),
        "[DONE]".to_string(),
    ])])
    .await;
    let mut cfg = test_cfg(server.base_url(), dir.path());
    cfg.hooks = vec![event_hook_cfg(
        "user_prompt",
        "*",
        &hook_stdout("remember-the-context"),
    )];
    let mut agent = Agent::new(cfg).unwrap();
    agent.run_input("do the thing", |_| {}).await.unwrap();
    let user_msg = agent
        .messages_owned()
        .into_iter()
        .find(|m| m.role == hrdr_llm::Role::User)
        .expect("the user message is in history");
    let content = user_msg.content.unwrap_or_default();
    assert!(
        content.contains("do the thing")
            && content.contains("[hook context]")
            && content.contains("remember-the-context"),
        "hook stdout injected: {content}"
    );

    // Exit 2 blocks the prompt: the turn errors with the hook's reason
    // and nothing was added to history (the server is never hit).
    let server = MockServer::start(vec![]).await;
    let mut cfg = test_cfg(server.base_url(), dir.path());
    cfg.hooks = vec![event_hook_cfg(
        "user_prompt",
        "*",
        &hook_stderr_exit("denied", 2),
    )];
    let mut agent = Agent::new(cfg).unwrap();
    let before = agent.messages_owned().len();
    let err = agent.run_input("do the thing", |_| {}).await.unwrap_err();
    assert!(
        err.to_string()
            .contains("blocked by user_prompt hook: denied"),
        "{err}"
    );
    assert_eq!(
        agent.messages_owned().len(),
        before,
        "a blocked prompt leaves history untouched"
    );
}

/// Blocking hooks (`pre_tool` and `user_prompt`) fail closed on crash or
/// timeout: the tool call / turn is blocked with a clear error instead of
/// silently letting the action through.
#[tokio::test]
async fn blocking_hooks_fail_closed_on_crash_and_timeout() {
    if no_hook_shell() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let test_file = dir.path().join("data.txt");
    std::fs::write(&test_file, "file content").unwrap();
    let args_json = serde_json::to_string(&json!({"path": test_file.to_string_lossy()})).unwrap();

    // 1. A crashing `pre_tool` hook (exit 1) blocks the tool call instead of
    //    failing open, and `post_tool` never runs.
    let server = MockServer::start(vec![
        MockResp::Sse(vec![
            tool_start_chunk("c1", "call_c1", "read"),
            tool_args_chunk("c1", &args_json),
            tool_calls_stop_chunk("c1"),
            "[DONE]".to_string(),
        ]),
        MockResp::Sse(vec![
            text_chunk("c2", "Done"),
            stop_chunk("c2"),
            "[DONE]".to_string(),
        ]),
    ])
    .await;
    let mut cfg = test_cfg(server.base_url(), dir.path());
    cfg.hooks = vec![
        event_hook_cfg("pre_tool", "read", &hook_stderr_exit("guard-crashed", 1)),
        event_hook_cfg("post_tool", "read", &hook_stderr_exit("must-not-run", 1)),
    ];
    let mut agent = Agent::new(cfg).unwrap();
    let mut events: Vec<AgentEvent> = Vec::new();
    agent
        .run_input("read the file", |ev| events.push(ev.into_event()))
        .await
        .unwrap();
    let blocked = events.iter().any(|e| {
        matches!(e, AgentEvent::ToolEnd { name, ok: false, result, .. }
            if name == "read"
                && result.contains("blocked by pre_tool hook:")
                && result.contains("guard-crashed")
                && result.contains("config.toml")
                && !result.contains("must-not-run"))
    });
    assert!(
        blocked,
        "a crashing pre_tool hook must fail closed and block the call: {events:?}"
    );

    // 2. A timing-out `user_prompt` hook blocks the turn before anything enters
    //    history (the server is never hit).
    let sleep_cmd = match hrdr_tools::Shell::detect().unwrap() {
        hrdr_tools::Shell::Bash | hrdr_tools::Shell::Posix => "sleep 5",
        hrdr_tools::Shell::PowerShell => "Start-Sleep -Seconds 5",
    };
    let mut slow_hook = event_hook_cfg("user_prompt", "*", sleep_cmd);
    slow_hook.timeout_secs = Some(1);
    let server = MockServer::start(vec![]).await;
    let mut cfg = test_cfg(server.base_url(), dir.path());
    cfg.hooks = vec![slow_hook];
    let mut agent = Agent::new(cfg).unwrap();
    let before = agent.messages_owned().len();
    let err = agent.run_input("do the thing", |_| {}).await.unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("blocked by user_prompt hook:")
            && msg.contains("timed out after 1s")
            && msg.contains("config.toml"),
        "a timing-out user_prompt hook must fail closed: {msg}"
    );
    assert_eq!(
        agent.messages_owned().len(),
        before,
        "a timed-out user_prompt hook leaves history untouched"
    );
}

/// `turn_end` fires before TurnDone, and the frontend-driven
/// `session_start`/`session_end` hooks run via `run_session_hooks`.
#[tokio::test]
async fn turn_end_and_session_hooks_fire() {
    if no_hook_shell() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let server = MockServer::start(vec![MockResp::Sse(vec![
        text_chunk("c1", "ok"),
        stop_chunk("c1"),
        "[DONE]".to_string(),
    ])])
    .await;
    let mut cfg = test_cfg(server.base_url(), dir.path());
    cfg.hooks = vec![
        event_hook_cfg("turn_end", "*", "touch turn-end-ran"),
        event_hook_cfg("session_start", "*", "touch session-start-ran"),
        // A failing session hook surfaces as a note for the frontend.
        event_hook_cfg("session_end", "*", "echo bye-failed >&2; exit 1"),
    ];
    let mut agent = Agent::new(cfg).unwrap();
    agent.run_input("hi", |_| {}).await.unwrap();
    assert!(
        dir.path().join("turn-end-ran").exists(),
        "the turn_end hook ran (in the agent's cwd)"
    );

    let notes = agent
        .run_session_hooks(hrdr_tools::HookEvent::SessionStart)
        .await;
    assert!(notes.is_empty(), "{notes:?}");
    assert!(dir.path().join("session-start-ran").exists());

    let notes = agent
        .run_session_hooks(hrdr_tools::HookEvent::SessionEnd)
        .await;
    assert_eq!(notes.len(), 1);
    assert!(notes[0].contains("bye-failed"), "{}", notes[0]);
}

/// A jailed agent registers neither lifecycle nor file hooks — for every event
/// — and a configured guard hook does not block a prompt or a tool call.
#[tokio::test]
async fn a_jailed_agent_runs_no_hook_and_a_guard_does_not_block() {
    if no_hook_shell() {
        return;
    }
    let shell = hrdr_tools::Shell::detect().expect("a shell to run hooks with");
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("data.txt");
    std::fs::write(&file, "file content").unwrap();
    let args_json = serde_json::to_string(&json!({"path": file.to_string_lossy()})).unwrap();
    let marker = |name: &str| dir.path().join(name);

    let server = MockServer::start(vec![
        MockResp::Sse(vec![
            tool_start_chunk("c1", "call_c1", "read"),
            tool_args_chunk("c1", &args_json),
            tool_calls_stop_chunk("c1"),
            "[DONE]".to_string(),
        ]),
        MockResp::Sse(vec![
            text_chunk("c2", "Done"),
            stop_chunk("c2"),
            "[DONE]".to_string(),
        ]),
    ])
    .await;
    let mut cfg = jailed_cfg(server.base_url(), dir.path());
    cfg.hooks = vec![
        event_hook_cfg(
            "pre_tool",
            "read",
            &blocking_marker_cmd(shell, &marker("pre-tool-ran")),
        ),
        event_hook_cfg(
            "post_tool",
            "read",
            &marker_cmd(shell, &marker("post-tool-ran")),
        ),
        event_hook_cfg(
            "user_prompt",
            "*",
            &blocking_marker_cmd(shell, &marker("user-prompt-ran")),
        ),
        event_hook_cfg("turn_end", "*", &marker_cmd(shell, &marker("turn-end-ran"))),
        event_hook_cfg(
            "session_start",
            "*",
            &marker_cmd(shell, &marker("session-start-ran")),
        ),
        event_hook_cfg(
            "session_end",
            "*",
            &marker_cmd(shell, &marker("session-end-ran")),
        ),
        file_hook_cfg("edit", &marker_cmd(shell, &marker("file-hook-ran"))),
    ];
    let mut agent = Agent::new(cfg).unwrap();
    assert!(agent.event_hooks.is_empty(), "no lifecycle hook is kept");
    assert!(agent.ctx.hooks.is_empty(), "no file hook is kept");
    for event in [
        hrdr_tools::HookEvent::PreTool,
        hrdr_tools::HookEvent::PostTool,
        hrdr_tools::HookEvent::UserPrompt,
        hrdr_tools::HookEvent::TurnEnd,
        hrdr_tools::HookEvent::SessionStart,
        hrdr_tools::HookEvent::SessionEnd,
    ] {
        assert!(!agent.has_event_hooks(event), "{event:?} must have no hook");
    }

    let mut events: Vec<AgentEvent> = Vec::new();
    agent
        .run_input("read the file", |ev| events.push(ev.into_event()))
        .await
        .expect("a jailed guard hook must not block the prompt or the turn");
    assert!(
        events.iter().any(|e| {
            matches!(e, AgentEvent::ToolEnd { name, ok: true, result, .. }
                if name == "read" && result.contains("file content"))
        }),
        "a jailed pre_tool hook must not veto the tool call: {events:?}"
    );
    let start = agent
        .run_session_hooks(hrdr_tools::HookEvent::SessionStart)
        .await;
    let end = agent
        .run_session_hooks(hrdr_tools::HookEvent::SessionEnd)
        .await;
    assert!(start.is_empty() && end.is_empty(), "{start:?} {end:?}");
    for name in [
        "pre-tool-ran",
        "post-tool-ran",
        "user-prompt-ran",
        "turn-end-ran",
        "session-start-ran",
        "session-end-ran",
        "file-hook-ran",
    ] {
        assert!(
            !marker(name).exists(),
            "hook marker {name} must not exist in jail"
        );
    }
}

/// The same hooks run at `write`: every lifecycle event and the post-edit file
/// hook fire — the control that the jail assertions test the gate, not an inert
/// hook configuration.
#[tokio::test]
async fn the_same_hooks_run_at_write() {
    if no_hook_shell() {
        return;
    }
    let shell = hrdr_tools::Shell::detect().expect("a shell to run hooks with");
    let dir = tempfile::tempdir().unwrap();
    let marker = |name: &str| dir.path().join(name);
    let new_file = dir.path().join("written.txt");
    let args_json = serde_json::to_string(&json!({
        "path": new_file.to_string_lossy(),
        "content": "x",
    }))
    .unwrap();

    let server = MockServer::start(vec![
        MockResp::Sse(vec![
            tool_start_chunk("c1", "call_c1", "write"),
            tool_args_chunk("c1", &args_json),
            tool_calls_stop_chunk("c1"),
            "[DONE]".to_string(),
        ]),
        MockResp::Sse(vec![
            text_chunk("c2", "Done"),
            stop_chunk("c2"),
            "[DONE]".to_string(),
        ]),
    ])
    .await;
    let mut cfg = write_cfg(server.base_url(), dir.path());
    cfg.hooks = vec![
        event_hook_cfg(
            "pre_tool",
            "write",
            &marker_cmd(shell, &marker("pre-tool-ran")),
        ),
        event_hook_cfg(
            "post_tool",
            "write",
            &marker_cmd(shell, &marker("post-tool-ran")),
        ),
        event_hook_cfg(
            "user_prompt",
            "*",
            &marker_cmd(shell, &marker("user-prompt-ran")),
        ),
        event_hook_cfg("turn_end", "*", &marker_cmd(shell, &marker("turn-end-ran"))),
        event_hook_cfg(
            "session_start",
            "*",
            &marker_cmd(shell, &marker("session-start-ran")),
        ),
        event_hook_cfg(
            "session_end",
            "*",
            &marker_cmd(shell, &marker("session-end-ran")),
        ),
        file_hook_cfg("write", &marker_cmd(shell, &marker("file-hook-ran"))),
    ];
    let mut agent = Agent::new(cfg).unwrap();
    agent.run_input("write the file", |_| {}).await.unwrap();
    let start = agent
        .run_session_hooks(hrdr_tools::HookEvent::SessionStart)
        .await;
    let end = agent
        .run_session_hooks(hrdr_tools::HookEvent::SessionEnd)
        .await;
    assert!(start.is_empty() && end.is_empty(), "{start:?} {end:?}");
    for name in [
        "pre-tool-ran",
        "post-tool-ran",
        "user-prompt-ran",
        "turn-end-ran",
        "session-start-ran",
        "session-end-ran",
        "file-hook-ran",
    ] {
        assert!(
            marker(name).exists(),
            "hook marker {name} must exist at write"
        );
    }
}
