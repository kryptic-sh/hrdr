//! What the `task` result tells the parent, the jail and the cost cap.

use super::*;

/// The delivered result is the sub-agent's FINAL REPORT — the contiguous
/// assistant text after its last tool call — not the whole prose stream.
/// Narration between tool calls ("thinking…", "more…") must not reach
/// the parent's context; only the durable transcript keeps that.
#[tokio::test]
async fn background_task_delivers_final_segment_not_full_stream() {
    use hrdr_tools::Tool;
    let dir = tempfile::tempdir().unwrap();
    let test_file = dir.path().join("data.txt");
    std::fs::write(&test_file, "file content").unwrap();
    let file_path = test_file.to_string_lossy().to_string();
    let args_json = serde_json::to_string(&json!({"path": file_path})).unwrap();

    let server = MockServer::start(vec![
        // Turn 1: narration, then a tool call.
        MockResp::Sse(vec![
            text_chunk("c1", "thinking…"),
            tool_start_chunk("c1", "call_1", "read"),
            tool_args_chunk("c1", &args_json),
            tool_calls_stop_chunk("c1"),
            "[DONE]".to_string(),
        ]),
        // Turn 2: more narration, another tool call.
        MockResp::Sse(vec![
            text_chunk("c2", "more…"),
            tool_start_chunk("c2", "call_2", "read"),
            tool_args_chunk("c2", &args_json),
            tool_calls_stop_chunk("c2"),
            "[DONE]".to_string(),
        ]),
        // Turn 3: the final report, no further tool call.
        MockResp::Sse(vec![
            text_chunk("c3", "the report"),
            stop_chunk("c3"),
            "[DONE]".to_string(),
        ]),
    ])
    .await;
    let ts_dir = tempfile::tempdir().unwrap();
    let tool = transcript_tool(server.base_url(), dir.path(), ts_dir.path());
    let ctx = hrdr_tools::ToolContext::new(dir.path());
    let args = json!({"prompt": "explore the file", "description": "probe"});

    tool.execute(args, &ctx).await.unwrap();
    let result = await_background(&tool, &ctx).await;

    assert_eq!(
        result, "the report",
        "only the text after the last tool call is delivered"
    );
}

/// When the run ends ON a tool call — no assistant text follows the last
/// tool result — the final-segment buffer is empty, so delivery falls back
/// to the full accumulated stream rather than delivering nothing.
#[tokio::test]
async fn background_task_falls_back_to_accumulated_text_with_no_trailing_report() {
    use hrdr_tools::Tool;
    let dir = tempfile::tempdir().unwrap();
    let test_file = dir.path().join("data.txt");
    std::fs::write(&test_file, "file content").unwrap();
    let file_path = test_file.to_string_lossy().to_string();
    let args_json = serde_json::to_string(&json!({"path": file_path})).unwrap();

    let server = MockServer::start(vec![
        // Turn 1: narration, then a tool call.
        MockResp::Sse(vec![
            text_chunk("c1", "gathering context"),
            tool_start_chunk("c1", "call_1", "read"),
            tool_args_chunk("c1", &args_json),
            tool_calls_stop_chunk("c1"),
            "[DONE]".to_string(),
        ]),
        // Turn 2: no text at all — an immediate stop right after the tool
        // result, so the final segment stays empty.
        MockResp::Sse(vec![stop_chunk("c2"), "[DONE]".to_string()]),
    ])
    .await;
    let ts_dir = tempfile::tempdir().unwrap();
    let tool = transcript_tool(server.base_url(), dir.path(), ts_dir.path());
    let ctx = hrdr_tools::ToolContext::new(dir.path());
    let args = json!({"prompt": "explore the file", "description": "probe"});

    tool.execute(args, &ctx).await.unwrap();
    let result = await_background(&tool, &ctx).await;

    assert_eq!(
        result, "gathering context",
        "the final segment was empty, so the full accumulated stream is the fallback"
    );
}

/// An oversized report is middle-truncated to
/// [`super::BACKGROUND_REPORT_MAX_BYTES`] and, since it actually
/// got cut, carries a pointer at the durable transcript for the rest.
#[tokio::test]
async fn background_task_oversized_report_is_middle_truncated_and_points_at_the_tree() {
    use super::BACKGROUND_REPORT_MAX_BYTES;
    use hrdr_tools::Tool;
    let big = "y".repeat(BACKGROUND_REPORT_MAX_BYTES + 5_000);
    let server = MockServer::start(vec![MockResp::Sse(vec![
        text_chunk("c1", &big),
        stop_chunk("c1"),
        "[DONE]".to_string(),
    ])])
    .await;
    let cwd = tempfile::tempdir().unwrap();
    let ts_dir = tempfile::tempdir().unwrap();
    let tool = transcript_tool(server.base_url(), cwd.path(), ts_dir.path());
    let ctx = hrdr_tools::ToolContext::new(cwd.path());
    let args = json!({"prompt": "big task", "description": "probe"});

    tool.execute(args, &ctx).await.unwrap();
    let result = await_background(&tool, &ctx).await;

    // The budget is the delivery's, so the hand-back note and the truncation
    // marker have to fit inside it too — one message, one cap.
    assert!(
        result.len() <= BACKGROUND_REPORT_MAX_BYTES + 200,
        "middle-truncated to the byte budget, marker and note aside: {} bytes",
        result.len()
    );
    assert!(
        result.starts_with(&big[..1_000]),
        "the head of the report survives: {}",
        &result[..result.len().min(200)]
    );
    assert!(
        result.contains("bytes omitted from the middle"),
        "carries truncate_middle's marker: {}",
        &result[..result.len().min(200)]
    );
    // It points at the WORKING TREE, not at the raw jsonl. There is no
    // transcript tool to render that file any more, and pointing at the file
    // itself would invite a `read` of one JSON record per streamed token —
    // the same run at many times the size. What the over-long report could
    // not say is answered better by the diff anyway.
    let tail = &result[result.len().saturating_sub(300)..];
    assert!(tail.contains("git diff"), "{tail}");
    assert!(!tail.contains(".jsonl"), "{tail}");
    assert!(!tail.contains("task_transcript"), "{tail}");
}

/// A `SubagentTool` over `cfg`, with the background handles reachable so a test
/// can inspect them beside the live registry.
pub(super) fn subagent_tool_from(cfg: AgentConfig) -> SubagentTool {
    subagent_tool_with_live(cfg, super::AgentRegistry::new(), None)
}

/// [`subagent_tool_from`] over a caller-held live registry, so a test can read
/// the sub-agent's own pane events, and with an optional transcript directory
/// so it can also read the durable record back.
fn subagent_tool_with_live(
    cfg: AgentConfig,
    live: super::AgentRegistry,
    transcript_dir: Option<crate::ChildTranscriptDir>,
) -> SubagentTool {
    let runtime = super::new_delegation_runtime(&cfg, &super::ResolvedModel::from_config(&cfg));
    let cell: ChildDirCell = transcript_dir.map(|dir| Arc::new(std::sync::Mutex::new(Some(dir))));
    SubagentTool::new(
        cfg,
        runtime,
        Vec::new(),
        std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
        std::sync::Arc::new(std::sync::Mutex::new(0.0f64)),
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        None,
        cell,
        live,
    )
}

/// One mock run, returning the result the parent is handed.
async fn one_task_result(read_only: bool, reply: &str) -> String {
    use hrdr_tools::Tool;
    let server = MockServer::start(vec![MockResp::Sse(vec![
        text_chunk("c1", reply),
        stop_chunk("c1"),
        "[DONE]".to_string(),
    ])])
    .await;
    let cwd = tempfile::tempdir().unwrap();
    let mut cfg = test_cfg(server.base_url(), cwd.path());
    cfg.read_only = read_only;
    let tool = subagent_tool_from(cfg);
    let ctx = hrdr_tools::ToolContext::new(cwd.path());
    tool.execute(json!({"prompt": "p", "description": "d"}), &ctx)
        .await
        .unwrap();
    await_background(&tool, &ctx).await
}

/// The parent decides whether to trust the work when it reads the RESULT,
/// which is many turns past the spawn acknowledgement that said the same
/// thing. So the result carries the instruction itself.
#[tokio::test]
async fn a_write_task_result_tells_the_parent_to_review_and_verify() {
    let result = one_task_result(false, "edited a file").await;
    assert!(
        result.starts_with("edited a file"),
        "the sub-agent's own report comes first: {result}"
    );
    assert!(
        result.contains("REVIEW THEM LIKE A PR"),
        "the result asks for a real review: {result}"
    );
    assert!(
        result.contains("verification gate"),
        "and names the gate to run: {result}"
    );
    assert!(
        result.contains("can still report success"),
        "and says why the report alone is not enough: {result}"
    );
}

/// A prisoner sub-agent gets no language servers from its parent: its effective
/// mode is jail, so the parent's registry is not handed down, and its tool set
/// is exactly the jail set.
#[tokio::test]
async fn a_prisoner_subagent_gets_no_language_server_and_keeps_the_jail_tool_set() {
    use super::AgentRegistry;
    use hrdr_tools::Tool;
    let server = MockServer::start(vec![MockResp::Sse(vec![
        text_chunk("p1", "clean"),
        stop_chunk("p1"),
        "[DONE]".to_string(),
    ])])
    .await;
    let cwd = tempfile::tempdir().unwrap();
    let mut parent_cfg = test_cfg(server.base_url(), cwd.path());
    parent_cfg.lsp = crate::LspMode::On;
    let base = crate::subagent_base_config(&parent_cfg);
    let runtime = super::new_delegation_runtime(&base, &super::ResolvedModel::from_config(&base));
    let live = AgentRegistry::new();
    let parent_lsp = Arc::new(hrdr_tools::LspRegistry::new(
        cwd.path().to_path_buf(),
        Vec::new(),
        None,
        None,
    ));
    let tool = SubagentTool::new(
        base,
        runtime,
        crate::builtin_subagent_profiles(),
        Arc::new(std::sync::Mutex::new(Vec::new())),
        Arc::new(std::sync::Mutex::new(0.0f64)),
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
        Some(parent_lsp),
        None,
        live.clone(),
    );
    let ctx = hrdr_tools::ToolContext::new(cwd.path());
    tool.execute(
        json!({
            "agent": "prisoner",
            "prompt": "audit this",
            "description": "audit",
            "cwd": "."
        }),
        &ctx,
    )
    .await
    .unwrap();
    let _ = await_background(&tool, &ctx).await;

    let agent = live
        .with(|entries| entries.first().and_then(|e| e.agent.loaded().cloned()))
        .expect("the prisoner run is registered");
    let agent = agent.lock().await;
    assert!(
        agent.ctx.lsp.is_none(),
        "a jailed sub-agent must not inherit the parent's language servers"
    );
    let mut tools: Vec<String> = agent.tools().into_iter().map(|(n, _)| n).collect();
    tools.sort();
    assert_eq!(tools, ["find", "grep", "ls", "read", "tree"]);
}

/// A delegated `prisoner` under an ACP parent has an effective mode of jail, so
/// its turn is refused with the same ACP reason a jailed main agent gets,
/// instead of running the parent's ACP provider.
#[tokio::test]
async fn a_prisoner_subagent_under_an_acp_parent_fails_with_the_jail_reason() {
    use hrdr_tools::Tool;
    let cwd = tempfile::tempdir().unwrap();
    let mut parent_cfg = test_cfg("http://127.0.0.1:9/v1".to_string(), cwd.path());
    parent_cfg.model = "probe://model-a".parse().unwrap();
    parent_cfg.providers.insert(
        "probe".to_string(),
        crate::ProviderConfig {
            kind: Some(crate::ProviderProtocol::Acp),
            command: Some("nonexistent-fake-acp-binary".to_string()),
            args: vec!["acp".to_string()],
            ..Default::default()
        },
    );
    let base = crate::subagent_base_config(&parent_cfg);
    let runtime = super::new_delegation_runtime(&base, &super::ResolvedModel::from_config(&base));
    let tool = SubagentTool::new(
        base,
        runtime,
        crate::builtin_subagent_profiles(),
        Arc::new(std::sync::Mutex::new(Vec::new())),
        Arc::new(std::sync::Mutex::new(0.0f64)),
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
        None,
        None,
        super::AgentRegistry::new(),
    );
    let ctx = hrdr_tools::ToolContext::new(cwd.path());
    tool.execute(
        json!({
            "agent": "prisoner",
            "prompt": "audit this",
            "description": "audit",
            "cwd": "."
        }),
        &ctx,
    )
    .await
    .unwrap();
    let result = await_background(&tool, &ctx).await;
    assert!(
        result.contains("background task failed"),
        "the failed run is reported to the parent: {result}"
    );
    assert!(
        result.contains(
            "ACP provider 'probe' runs its own agent outside hrdr's jail — pick another model."
        ),
        "the failure carries the jail reason: {result}"
    );
}

/// A read-only task changed nothing. Telling its parent to review a diff
/// that cannot exist trains it to skim the instruction when it matters.
#[tokio::test]
async fn a_read_only_task_result_carries_no_review_note() {
    let result = one_task_result(true, "found three call sites").await;
    assert_eq!(
        result, "found three call sites",
        "a read-only result is the report and nothing else"
    );
}

/// The failure and panic paths are exactly where a partial edit is most
/// likely and the report least likely to mention it, so they carry it too.
#[tokio::test]
async fn a_failed_write_task_still_carries_the_review_note() {
    use hrdr_tools::Tool;
    // No mock responses queued: the run errors instead of reporting.
    let server = MockServer::start(vec![MockResp::HttpError(500)]).await;
    let cwd = tempfile::tempdir().unwrap();
    let cfg = test_cfg(server.base_url(), cwd.path());
    let tool = subagent_tool_from(cfg);
    let ctx = hrdr_tools::ToolContext::new(cwd.path());
    tool.execute(json!({"prompt": "p", "description": "d"}), &ctx)
        .await
        .unwrap();
    let result = await_background(&tool, &ctx).await;
    assert!(
        result.contains("background task failed"),
        "the failure is reported: {result}"
    );
    assert_eq!(
        result.matches("background task failed").count(),
        1,
        "and reported once: the loop published this stretch, so the fail-once arm \
         must not publish it again: {result}"
    );
    assert!(
        result.contains("REVIEW THEM LIKE A PR"),
        "a half-finished write task still leaves a tree to review: {result}"
    );
}

/// A sub-agent stopped by the cost cap still shows why in its own pane: the
/// failed run records an `[error] …` notice on its live entry, as the main
/// turn's `start_turn` does — and the durable `Record::Error` replays as that
/// same notice, once.
#[tokio::test]
async fn a_subagent_stopped_by_the_cost_cap_records_an_error_notice_on_its_entry() {
    use hrdr_tools::Tool;
    let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = Arc::clone(&requests);
    let server = MockServer::start_with_body_hook(vec![], move |_, _| {
        counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    })
    .await;
    let cwd = tempfile::tempdir().unwrap();
    let ts_dir = tempfile::tempdir().unwrap();
    let mut cfg = test_cfg(server.base_url(), cwd.path());
    cfg.read_only = true;
    cfg.max_cost = Some(0.0);
    let live = super::AgentRegistry::new();
    let tool = subagent_tool_with_live(
        cfg,
        live.clone(),
        Some(
            crate::ChildTranscriptDir::new(
                ts_dir.path().parent().expect("a temp dir has a parent"),
                ts_dir.path().to_path_buf(),
            )
            .expect("a temp dir is under its parent"),
        ),
    );
    let ctx = hrdr_tools::ToolContext::new(cwd.path());
    tool.execute(json!({"prompt": "p", "description": "d"}), &ctx)
        .await
        .unwrap();
    let result = await_background(&tool, &ctx).await;
    assert!(
        result.contains("background task failed"),
        "the failure is reported to the parent: {result}"
    );
    let key = live
        .with(|entries| entries.iter().find(|e| e.bg_id.is_some()).map(|e| e.key))
        .expect("the sub-agent has a live entry");
    let (events, _) = live.events_since(key, 0).expect("its events are recorded");
    let live_errors: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::Notice(n) if n.contains("cost budget exhausted") => Some(n.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        live_errors.len(),
        1,
        "the failed run lands as one notice on its pane: {events:?}"
    );
    assert!(
        live_errors[0].starts_with("[error]"),
        "the live notice carries the marker: {:?}",
        live_errors[0]
    );
    let (_path, records) = read_events(ts_dir.path());
    let replayed: Vec<String> = records
        .iter()
        .filter_map(|rec| match rec {
            transcript_log::Record::Error { msg, .. } => Some(transcript_log::error_notice(msg)),
            _ => rec.as_transcript().and_then(|ev| match ev {
                hrdr_transcript::EventBody::Notice(n) => Some(n),
                _ => None,
            }),
        })
        .filter(|n| n.contains("cost budget exhausted"))
        .collect();
    assert_eq!(
        replayed, live_errors,
        "the replayed entry is the same notice the live pane showed, once: {records:?}"
    );
    assert_eq!(
        requests.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "the cap stopped the sub-agent before any model call"
    );
}

/// A real `SubagentTool::execute` delegation under command-line sandbox flags:
/// - built-in `prisoner` stays jailed under `--yolo` and `--sandbox write`
///   (with `cwd` required, the jail tool set, `AgentEntry.sandbox == Jail`, and
///   `PersistedSubagentRun.builtin_prisoner == Some(true)`);
/// - a custom profile declaring `sandbox: jail` follows the flag in both
///   directions (`none` under `--yolo`, `read` under `--sandbox write` when
///   read-only, `jail` under `--sandbox jail` when declared `none`), and
///   records `Some(false)` on its persisted run.
#[tokio::test]
async fn delegated_prisoner_and_custom_profiles_follow_flags_via_the_agent_tool() {
    use crate::SubagentProfile;
    use hrdr_tools::{
        SandboxMode,
        Tool,
    };
    // (profile, read_only, declared, flag, expected mode), every profile read-only.
    let cases = [
        ("prisoner", None, None, SandboxMode::None, SandboxMode::Jail),
        (
            "prisoner",
            None,
            None,
            SandboxMode::Write,
            SandboxMode::Jail,
        ),
        ("prisoner", None, None, SandboxMode::Jail, SandboxMode::Jail),
        (
            "warden",
            Some(true),
            Some(SandboxMode::Jail),
            SandboxMode::None,
            SandboxMode::None,
        ),
        (
            "warden",
            Some(true),
            Some(SandboxMode::Jail),
            SandboxMode::Write,
            SandboxMode::Read,
        ),
        (
            "warden",
            Some(true),
            Some(SandboxMode::Jail),
            SandboxMode::Jail,
            SandboxMode::Jail,
        ),
        (
            "loose",
            Some(true),
            Some(SandboxMode::None),
            SandboxMode::Jail,
            SandboxMode::Jail,
        ),
    ];
    for (name, read_only, declared, flag, expected_mode) in cases {
        let server = MockServer::start(vec![MockResp::Sse(vec![
            text_chunk("p1", "done"),
            stop_chunk("p1"),
            "[DONE]".to_string(),
        ])])
        .await;
        let cwd = tempfile::tempdir().unwrap();
        let mut parent_cfg = test_cfg(server.base_url(), cwd.path());
        parent_cfg.sandbox = flag;
        parent_cfg.sandbox_flag = Some(flag);
        let base = crate::subagent_base_config(&parent_cfg);
        let runtime =
            super::new_delegation_runtime(&base, &super::ResolvedModel::from_config(&base));
        let live = AgentRegistry::new();
        let mut profiles = crate::builtin_subagent_profiles();
        if name != "prisoner" {
            profiles.push(SubagentProfile {
                name: name.to_string(),
                read_only,
                sandbox: declared,
                ..Default::default()
            });
        }
        let sub_dir = cwd.path().join("subagents");
        let cell: crate::ChildDirCell = Some(std::sync::Arc::new(std::sync::Mutex::new(Some(
            super::test_child_dir(&sub_dir),
        ))));
        let tool = SubagentTool::new(
            base,
            runtime,
            profiles,
            Arc::new(std::sync::Mutex::new(Vec::new())),
            Arc::new(std::sync::Mutex::new(0.0f64)),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            None,
            cell,
            live.clone(),
        );
        let ctx = hrdr_tools::ToolContext::new(cwd.path());
        let label = format!("run-{name}-{flag:?}");
        let args = serde_json::json!({
            "agent": name,
            "prompt": "audit this",
            "description": label.clone(),
            "cwd": ".",
        });
        tool.execute(args, &ctx).await.unwrap();
        let _ = await_background(&tool, &ctx).await;

        let (entry_mode, handle) = live
            .with(|entries| {
                entries
                    .last()
                    .map(|e| (e.sandbox, e.agent.loaded().cloned().expect("agent handle")))
            })
            .expect("registered entry");
        assert_eq!(
            entry_mode, expected_mode,
            "{name} flag={flag:?}: registry badge"
        );
        let agent = handle.lock().await;
        assert_eq!(
            agent.sandbox_policy().mode,
            expected_mode,
            "{name} flag={flag:?}: actual policy mode"
        );
        let mut tools: Vec<String> = agent.tools().into_iter().map(|(n, _)| n).collect();
        tools.sort();
        if expected_mode == SandboxMode::Jail {
            assert_eq!(
                tools,
                ["find", "grep", "ls", "read", "tree"],
                "{name}: jail tools"
            );
        } else {
            assert!(
                !tools.iter().any(|t| t == "write" || t == "edit"),
                "{name}: {tools:?}"
            );
        }
        let recorded = live.subagent_runs();
        let rec = recorded
            .iter()
            .find(|r| r.label == label)
            .expect("recorded run");
        assert_eq!(
            rec.builtin_prisoner,
            Some(name == "prisoner"),
            "{name}: builtin_prisoner provenance only for built-in prisoner"
        );
        assert_eq!(
            rec.profile.as_deref(),
            Some(name),
            "{name}: the recorded run names the profile it was spawned as"
        );
    }

    // Jail `cwd` requirement follows the actual built mode: built-in `prisoner`
    // requires `cwd` even under `--yolo` (stays jailed), whereas custom `warden`
    // under `--yolo` is NOT jailed and defaults `cwd` to the parent's cwd.
    let server = MockServer::start(vec![MockResp::Sse(vec![
        text_chunk("p1", "done"),
        stop_chunk("p1"),
        "[DONE]".to_string(),
    ])])
    .await;
    let cwd = tempfile::tempdir().unwrap();
    let mut parent_cfg = test_cfg(server.base_url(), cwd.path());
    parent_cfg.sandbox = SandboxMode::None;
    parent_cfg.sandbox_flag = Some(SandboxMode::None);
    let base = crate::subagent_base_config(&parent_cfg);
    let runtime = super::new_delegation_runtime(&base, &super::ResolvedModel::from_config(&base));
    let live = AgentRegistry::new();
    let mut profiles = crate::builtin_subagent_profiles();
    profiles.push(SubagentProfile {
        name: "warden".to_string(),
        read_only: Some(true),
        sandbox: Some(SandboxMode::Jail),
        ..Default::default()
    });
    let tool = SubagentTool::new(
        base,
        runtime,
        profiles,
        Arc::new(std::sync::Mutex::new(Vec::new())),
        Arc::new(std::sync::Mutex::new(0.0f64)),
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
        None,
        None,
        live,
    );
    let ctx = hrdr_tools::ToolContext::new(cwd.path());
    let err = tool
        .execute(
            serde_json::json!({"agent": "prisoner", "prompt": "audit"}),
            &ctx,
        )
        .await
        .expect_err("jailed prisoner requires cwd under --yolo")
        .to_string();
    assert!(err.contains("`cwd` is required"), "{err}");

    tool.execute(
        serde_json::json!({"agent": "warden", "prompt": "audit"}),
        &ctx,
    )
    .await
    .expect("warden under --yolo is not jailed so cwd is optional");
    let _ = await_background(&tool, &ctx).await;
}

/// A sub-agent's type is the profile its `agent` call named: the run's registry
/// entry — what the agent switcher reads it from — carries that profile, and a
/// call that named none records none rather than guessing one from the task's
/// own text.
#[tokio::test]
async fn a_delegated_runs_entry_carries_the_profile_the_agent_call_named() {
    use hrdr_tools::Tool;
    let server = MockServer::start(vec![
        MockResp::Sse(vec![
            text_chunk("p1", "found it"),
            stop_chunk("p1"),
            "[DONE]".to_string(),
        ]),
        MockResp::Sse(vec![
            text_chunk("p2", "changed it"),
            stop_chunk("p2"),
            "[DONE]".to_string(),
        ]),
    ])
    .await;
    let cwd = tempfile::tempdir().unwrap();
    let mut parent_cfg = test_cfg(server.base_url(), cwd.path());
    // Read-only, so both runs share the cwd without taking a writer's slot.
    parent_cfg.read_only = true;
    let base = crate::subagent_base_config(&parent_cfg);
    let runtime = super::new_delegation_runtime(&base, &super::ResolvedModel::from_config(&base));
    let live = AgentRegistry::new();
    let tool = SubagentTool::new(
        base,
        runtime,
        crate::builtin_subagent_profiles(),
        Arc::new(std::sync::Mutex::new(Vec::new())),
        Arc::new(std::sync::Mutex::new(0.0f64)),
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
        None,
        None,
        live.clone(),
    );
    let ctx = hrdr_tools::ToolContext::new(cwd.path());
    for args in [
        serde_json::json!({
            "agent": "explorer",
            "prompt": "find it",
            "description": "audit the auth module",
        }),
        serde_json::json!({
            "prompt": "fix it",
            "description": "fix the build",
        }),
    ] {
        tool.execute(args, &ctx).await.unwrap();
        let _ = await_background(&tool, &ctx).await;
    }

    let entries: Vec<(String, Option<String>)> = live.with(|entries| {
        entries
            .iter()
            .map(|e| (e.label.clone(), e.profile.clone()))
            .collect()
    });
    assert_eq!(
        entries,
        vec![
            (
                "audit the auth module".to_string(),
                Some("explorer".to_string())
            ),
            ("fix the build".to_string(), None),
        ]
    );
}

/// A sub-agent that ends its run on its own keeps its background commands:
/// their reports still reach the session.
#[tokio::test]
async fn a_sub_agent_that_ends_on_its_own_keeps_its_commands() {
    use hrdr_tools::Tool;
    let live = super::AgentRegistry::new();
    let held = live.clone();
    // A command row in the sub-agent's own list, put there while its run is on.
    let server = MockServer::start_with_hook(
        vec![MockResp::Sse(vec![
            text_chunk("c1", "done"),
            stop_chunk("c1"),
            "[DONE]".to_string(),
        ])],
        move |_| {
            for (tasks, _) in held.delegated_background() {
                tasks.lock().unwrap().push(hrdr_tools::BackgroundTask {
                    id: 900,
                    kind: hrdr_tools::BackgroundKind::Command,
                    ..Default::default()
                });
            }
        },
    )
    .await;
    let cwd = tempfile::tempdir().unwrap();
    let mut cfg = test_cfg(server.base_url(), cwd.path());
    cfg.read_only = true;
    let tool = subagent_tool_with_live(cfg, live.clone(), None);
    let ctx = hrdr_tools::ToolContext::new(cwd.path());

    tool.execute(json!({"prompt": "p", "description": "d"}), &ctx)
        .await
        .unwrap();
    let result = await_background(&tool, &ctx).await;

    assert_eq!(result, "done");
    let (tasks, gate) = live
        .delegated_background()
        .pop()
        .expect("the sub-agent is retained");
    assert!(tasks.lock().unwrap().iter().any(|t| t.id == 900));
    assert!(!gate.is_closed());
}
