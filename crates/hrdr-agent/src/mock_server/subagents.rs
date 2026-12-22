use super::*;

use crate::{ChildDirCell, SubagentTool, TaskCancelTool, transcript_log};

// ── (e) sub-agent transcript persistence ──────────────────────────────

/// Build a `task` tool whose spawned sub-agents talk to `base_url` and
/// whose transcripts land in `ts_dir`.
fn transcript_tool(
    base_url: String,
    cwd: &std::path::Path,
    ts_dir: &std::path::Path,
) -> SubagentTool {
    let cell: ChildDirCell = Some(std::sync::Arc::new(std::sync::Mutex::new(Some(
        ts_dir.to_path_buf(),
    ))));
    let mut cfg = test_cfg(base_url, cwd);
    // Read-only: the mock sub-agent only streams text, and a read-only
    // sub-agent shares the cwd (no git worktree is set up), keeping the
    // test's tempdir free of git plumbing.
    cfg.read_only = true;
    let runtime = super::new_delegation_runtime(&cfg, &super::ResolvedModel::from_config(&cfg));
    SubagentTool::new(
        cfg,
        runtime,
        Vec::new(),
        std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
        std::sync::Arc::new(std::sync::Mutex::new(0.0f64)),
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        None,
        cell,
        super::AgentRegistry::new(),
    )
}

/// Drive a just-spawned background sub-agent to its first report: wait for the
/// row to settle, then return the delivered result recorded on the registry.
///
/// Deliberately not "await the task": a settled run stays addressable for its
/// retention window, so its task keeps waiting for one more prompt and outlives
/// the report it already published.
async fn await_background(_tool: &SubagentTool, ctx: &hrdr_tools::ToolContext) -> String {
    for _ in 0..3_000 {
        if let Ok(v) = ctx.background_tasks.lock()
            && let Some(result) = v.iter().find(|t| t.done).and_then(|t| t.result.clone())
        {
            return result;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("the background task settled within the timeout");
}

fn read_events(ts_dir: &std::path::Path) -> (std::path::PathBuf, Vec<transcript_log::Record>) {
    let files: Vec<std::path::PathBuf> = std::fs::read_dir(ts_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        // The sub-agent now writes a sibling `<stem>.json` state snapshot
        // next to its `<stem>.jsonl` crash-trail; this helper reads the
        // jsonl record stream only.
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("jsonl"))
        .collect();
    assert_eq!(files.len(), 1, "exactly one transcript file: {files:?}");
    let body = std::fs::read_to_string(&files[0]).unwrap();
    let events = body
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    (files[0].clone(), events)
}

#[tokio::test]
async fn path_style_agent_constructor_and_live_tool_results() {
    let cwd = tempfile::tempdir().unwrap();
    let mut cfg = test_cfg("http://127.0.0.1:1/v1".into(), cwd.path());
    cfg.unix_style_paths = false;
    let mut agent = Agent::new(cfg).unwrap();
    for style in [false, true, false] {
        assert_eq!(agent.unix_style_paths(), style);
        let error = agent
            .tools
            .get("read")
            .unwrap()
            .execute(json!({"path": "nested/missing"}), &agent.ctx)
            .await
            .unwrap_err()
            .to_string();
        let suffix = if cfg!(windows) && !style {
            r"nested\missing"
        } else {
            "nested/missing"
        };
        assert!(error.ends_with(suffix), "{error}");
        agent.set_unix_style_paths(!style);
    }
}

#[tokio::test]
async fn path_style_new_child_inherits_invocation_not_startup() {
    use hrdr_tools::Tool;
    for style in [false, true] {
        let server = MockServer::start(vec![MockResp::Sse(vec![
            text_chunk("c1", "done"),
            stop_chunk("c1"),
            "[DONE]".into(),
        ])])
        .await;
        let cwd = tempfile::tempdir().unwrap();
        let live = super::AgentRegistry::new();
        let mut cfg = test_cfg(server.base_url(), cwd.path());
        cfg.read_only = true;
        cfg.unix_style_paths = !style;
        let runtime = super::new_delegation_runtime(&cfg, &super::ResolvedModel::from_config(&cfg));
        let tool = SubagentTool::new(
            cfg,
            runtime,
            Vec::new(),
            Default::default(),
            Default::default(),
            Default::default(),
            None,
            None,
            live.clone(),
        );
        let mut ctx = hrdr_tools::ToolContext::new(cwd.path());
        ctx.unix_style_paths = style;
        tool.execute(json!({"prompt": "p", "description": "path style"}), &ctx)
            .await
            .unwrap();
        await_background(&tool, &ctx).await;
        let child = live.with(|entries| {
            assert_eq!(entries.len(), 1);
            entries[0].agent.clone().expect("a spawned run is live")
        });
        // Later parent changes do not rewrite a retained child's settings.
        ctx.unix_style_paths = !style;
        let child = child.lock().await;
        assert_eq!(child.unix_style_paths(), style);
        let error = child
            .tools
            .get("read")
            .unwrap()
            .execute(json!({"path": "nested/missing"}), &child.ctx)
            .await
            .unwrap_err()
            .to_string();
        let suffix = if cfg!(windows) && !style {
            r"nested\missing"
        } else {
            "nested/missing"
        };
        assert!(error.ends_with(suffix), "{error}");
    }
}

/// A delegated sub-agent stays addressable: registered while it runs, and once
/// its answer has reached the main agent it survives the prune only while a
/// frontend is looking at it.
///
/// The retention window is zeroed here so the run's task does not sit waiting for
/// a prompt after its settle: this test is about the prune, not the window, and
/// `a_retained_sub_agent_takes_more_work_and_keeps_its_context` covers the window
/// itself.
#[tokio::test]
async fn a_delegated_subagent_is_retained_then_pruned_unless_pinned() {
    use super::AgentRegistry;
    use hrdr_tools::Tool;
    let server = MockServer::start(vec![MockResp::Sse(vec![
        text_chunk("c1", "sub work done"),
        stop_chunk("c1"),
        "[DONE]".to_string(),
    ])])
    .await;
    let cwd = tempfile::tempdir().unwrap();
    let live = AgentRegistry::new();
    live.set_retention_window(std::time::Duration::ZERO);
    let mut cfg = test_cfg(server.base_url(), cwd.path());
    // Read-only: shares the cwd, so no git worktree is needed.
    cfg.read_only = true;
    let runtime = super::new_delegation_runtime(&cfg, &super::ResolvedModel::from_config(&cfg));
    let bg_handles = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let tool = SubagentTool::new(
        cfg,
        runtime,
        Vec::new(),
        bg_handles.clone(),
        std::sync::Arc::new(std::sync::Mutex::new(0.0f64)),
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        None,
        None,
        live.clone(),
    );
    let ctx = hrdr_tools::ToolContext::new(cwd.path());

    let ack = tool
        .execute(json!({"prompt": "p", "description": "probe"}), &ctx)
        .await
        .unwrap();
    assert!(ack.starts_with("Started background task"), "{ack}");
    // Drive the detached task to completion.
    let handle = bg_handles.lock().unwrap().pop().unwrap().1;
    handle.await.unwrap();

    // Retained and idle. A background sub-agent's answer is owed until the
    // run loop delivers it, so it is NOT delivered yet.
    let (key, bg_id, running, done, delivered) = live.with(|v| {
        assert_eq!(v.len(), 1, "the delegated sub-agent is registered");
        let e = &v[0];
        (e.key, e.bg_id, e.running, e.done, e.delivered)
    });
    assert!(bg_id.is_some(), "a delegated run is detached and named");
    assert!(!running && done && !delivered, "done but still owed");

    // Undelivered → survives the prune even unpinned (its answer is owed).
    live.prune();
    assert_eq!(live.len(), 1, "an undelivered sub-agent is retained");

    // Deliver it (what `drain_background` does), then it's freed unless pinned.
    live.update(key, |e| e.delivered = true);
    live.update(key, |e| e.pinned = true);
    live.prune();
    assert_eq!(live.len(), 1, "a pinned sub-agent survives the prune");
    assert!(live.handle(key).is_some(), "and is still addressable");

    // Stop viewing it: finished, delivered, unwatched → released.
    live.update(key, |e| e.pinned = false);
    live.prune();
    assert!(
        live.is_empty(),
        "an unwatched, delivered sub-agent is freed"
    );
}

/// A spawned sub-agent's opening context carries the verified workspace
/// map appended to the brief — it starts cold, so this is the only thing
/// standing between it and invented crate paths. The transcript's `Start`
/// record IS that opening context (the prompt enqueued as the run's first
/// turn), so asserting on it asserts on what the model was handed.
#[tokio::test]
async fn subagent_prompt_carries_the_workspace_map() {
    use hrdr_tools::Tool;
    let server = MockServer::start(vec![MockResp::Sse(vec![
        text_chunk("c1", "ok"),
        stop_chunk("c1"),
        "[DONE]".to_string(),
    ])])
    .await;
    let cwd = tempfile::tempdir().unwrap();
    let ts_dir = tempfile::tempdir().unwrap();
    // A cargo workspace with one oddly-named crate — exactly the shape a
    // sub-agent gets wrong when it guesses.
    std::fs::create_dir_all(cwd.path().join("crates/hjkl-keymap/src")).unwrap();
    std::fs::write(
        cwd.path().join("crates/hjkl-keymap/Cargo.toml"),
        "[package]\nname = \"hjkl-keymap\"\n",
    )
    .unwrap();
    std::fs::write(
        cwd.path().join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/*\"]\n",
    )
    .unwrap();
    let tool = transcript_tool(server.base_url(), cwd.path(), ts_dir.path());
    let ctx = hrdr_tools::ToolContext::new(cwd.path());

    tool.execute(
        json!({"prompt": "fix the keymap", "description": "probe"}),
        &ctx,
    )
    .await
    .unwrap();
    await_background(&tool, &ctx).await;

    let (_, events) = read_events(ts_dir.path());
    let transcript_log::Record::Start { prompt, .. } = &events[0] else {
        panic!("first event is a Start: {:?}", events[0]);
    };
    assert!(
        prompt.starts_with("fix the keymap"),
        "the brief comes first: {prompt}"
    );
    assert!(
        prompt.contains("Workspace layout (verified"),
        "the layout section is appended: {prompt}"
    );
    assert!(
        prompt.contains("crates/hjkl-keymap"),
        "with the verified crate path: {prompt}"
    );
    assert!(
        prompt.len() - "fix the keymap".len() <= crate::delegation::WORKSPACE_MAP_MAX + 2,
        "and it stays within the cap: {prompt}"
    );
}

/// **A jailed sub-agent's workspace map is built from its own `cwd`** —
/// the resolved scope, not the parent's tree. `prisoner cwd=vendor/sketchy`
/// is told about `vendor/sketchy`'s layout; the parent's crates and any
/// sibling directories are context it cannot read and must not trust, so
/// they must not ride in the brief.
#[tokio::test]
async fn a_jailed_subagents_prompt_maps_only_its_own_cwd() {
    use hrdr_tools::Tool;
    let server = MockServer::start(vec![MockResp::Sse(vec![
        text_chunk("c1", "ok"),
        stop_chunk("c1"),
        "[DONE]".to_string(),
    ])])
    .await;
    let root = tempfile::tempdir().unwrap();
    let ts_dir = tempfile::tempdir().unwrap();
    // The parent's tree: a crate and a sibling directory the jailed agent
    // may not read.
    std::fs::create_dir_all(root.path().join("crates/hjkl-keymap/src")).unwrap();
    std::fs::create_dir_all(root.path().join("secret")).unwrap();
    // The scoped agent's own world.
    std::fs::create_dir_all(root.path().join("vendor/sketchy/src")).unwrap();
    std::fs::create_dir_all(root.path().join("vendor/sketchy/docs")).unwrap();

    let cell: ChildDirCell = Some(std::sync::Arc::new(std::sync::Mutex::new(Some(
        ts_dir.path().to_path_buf(),
    ))));
    let mut cfg = test_cfg(server.base_url(), root.path());
    cfg.read_only = true;
    cfg.sandbox = hrdr_tools::SandboxMode::Jail;
    let runtime = super::new_delegation_runtime(&cfg, &super::ResolvedModel::from_config(&cfg));
    let tool = SubagentTool::new(
        cfg,
        runtime,
        Vec::new(),
        std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
        std::sync::Arc::new(std::sync::Mutex::new(0.0f64)),
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        None,
        cell,
        super::AgentRegistry::new(),
    );
    let ctx = hrdr_tools::ToolContext::new(root.path());

    tool.execute(
        json!({"prompt": "audit this", "cwd": "vendor/sketchy", "description": "probe"}),
        &ctx,
    )
    .await
    .unwrap();
    await_background(&tool, &ctx).await;

    let (_, events) = read_events(ts_dir.path());
    let transcript_log::Record::Start { prompt, .. } = &events[0] else {
        panic!("first event is a Start: {:?}", events[0]);
    };
    assert!(
        prompt.contains("Workspace layout (verified"),
        "the layout section is appended: {prompt}"
    );
    assert!(
        prompt.contains("src") && prompt.contains("docs"),
        "the scoped cwd's own layout is mapped: {prompt}"
    );
    assert!(
        !prompt.contains("hjkl-keymap"),
        "the parent's crate tree must not leak into a jailed brief: {prompt}"
    );
    assert!(
        !prompt.contains("secret"),
        "sibling directories of the scope must not leak: {prompt}"
    );
}

/// **A delegated sub-agent SEES the image it was handed.** The whole
/// point of the model-facing `attachments` argument: the file the parent
/// named is read, put on the sub-agent's opening user message as bytes
/// (not as a description of bytes), labelled so the sub-agent can tell
/// which file it is looking at — and persisted with that message, so the
/// snapshot beside its transcript loads back carrying the same image.
///
/// Asserted on the sibling `<stem>.json` because that is the sub-agent's
/// own model-facing history round-tripped through the real save/load
/// path: it proves both that the message carried the attachment and that
/// a resume gets it back.
#[tokio::test]
async fn a_delegated_subagent_is_handed_the_image_it_was_given() {
    use hrdr_tools::Tool;
    let server = MockServer::start(vec![MockResp::Sse(vec![
        text_chunk("c1", "I see it"),
        stop_chunk("c1"),
        "[DONE]".to_string(),
    ])])
    .await;
    let cwd = tempfile::tempdir().unwrap();
    let ts_dir = tempfile::tempdir().unwrap();
    let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
    bytes.resize(bytes.len() + 64, 7);
    std::fs::write(cwd.path().join("shot.png"), &bytes).unwrap();
    let tool = transcript_tool(server.base_url(), cwd.path(), ts_dir.path());
    let ctx = hrdr_tools::ToolContext::new(cwd.path());

    tool.execute(
        json!({
            "prompt": "what is wrong in this screenshot?",
            "description": "probe",
            "attachments": ["shot.png"],
        }),
        &ctx,
    )
    .await
    .unwrap();
    let result = await_background(&tool, &ctx).await;
    assert!(result.contains("I see it"), "delivered: {result}");

    let json_path = std::fs::read_dir(ts_dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
        .expect("a sibling <stem>.json state file was written");
    let session = crate::Session::load_path(&json_path, true).expect("the snapshot loads back");
    assert!(
        session.state.attachment_losses.is_empty(),
        "nothing was lost on the way back: {:?}",
        session.state.attachment_losses
    );
    let opening = session
        .state
        .messages
        .iter()
        .find(|m| m.role == hrdr_llm::Role::User)
        .expect("the sub-agent's opening user message");
    assert_eq!(
        opening.attachments.len(),
        1,
        "the image is ON the message, not described in it: {opening:?}"
    );
    assert_eq!(opening.attachments[0].filename(), "shot.png");
    assert_eq!(
        opening.attachments[0].media_type(),
        hrdr_llm::media::MediaType::Png
    );
    assert_eq!(
        opening.attachments[0].bytes(),
        bytes.as_slice(),
        "the same bytes that were on disk"
    );
    let text = opening.content.as_deref().unwrap_or_default();
    // The brief comes first (behind the timestamp every user message
    // carries), the label block after it.
    let brief = text
        .find("what is wrong in this screenshot?")
        .expect("the brief is in the message");
    assert!(
        brief < text.find("--- Attached files ---").unwrap_or(usize::MAX),
        "the brief comes before the label block: {text}"
    );
    assert!(
        text.contains("Image 1: `shot.png`"),
        "and the image is named (as opaque data in backticks), since every dialect \
                 renders it before the text: {text}"
    );
}

/// A sub-agent records Start (full prompt) → Text → End(ok), and the file
/// reads back as complete. Every task is background now, so drive it to
/// completion before reading the transcript.
#[tokio::test]
async fn subagent_records_start_text_end_ok() {
    use hrdr_tools::Tool;
    let server = MockServer::start(vec![MockResp::Sse(vec![
        text_chunk("c1", "sub work done"),
        stop_chunk("c1"),
        "[DONE]".to_string(),
    ])])
    .await;
    let cwd = tempfile::tempdir().unwrap();
    let ts_dir = tempfile::tempdir().unwrap();
    let tool = transcript_tool(server.base_url(), cwd.path(), ts_dir.path());
    let ctx = hrdr_tools::ToolContext::new(cwd.path());
    let args = json!({"prompt": "do the sub task", "description": "probe"});

    let ack = tool.execute(args, &ctx).await.unwrap();
    assert!(ack.starts_with("Started background task"), "{ack}");
    let result = await_background(&tool, &ctx).await;
    assert!(
        result.contains("sub work done"),
        "delivered result: {result}"
    );

    let (_path, events) = read_events(ts_dir.path());
    assert!(
        matches!(&events[0], transcript_log::Record::Start { prompt, .. } if prompt == "do the sub task"),
        "first event is a background Start with the full prompt: {:?}",
        events[0]
    );
    assert!(
                events.iter().any(|e| matches!(e, transcript_log::Record::Text { chunk } if chunk.contains("sub work done"))),
                "text chunk recorded: {events:?}"
            );
    assert!(
        matches!(
            events.last().unwrap(),
            transcript_log::Record::End {
                status: transcript_log::EndStatus::Ok,
                ..
            }
        ),
        "ends ok: {events:?}"
    );
}

/// A sub-agent whose model call fails records Error then End(failed) — the
/// failure cause is durable, and the failure text is delivered as the
/// task's result (spawning still succeeded, so `execute` returns Ok).
#[tokio::test]
async fn subagent_failure_records_error_end_failed() {
    use hrdr_tools::Tool;
    // 400 is non-transient, so the run errors on the first attempt.
    let server = MockServer::start(vec![MockResp::HttpError(400)]).await;
    let cwd = tempfile::tempdir().unwrap();
    let ts_dir = tempfile::tempdir().unwrap();
    let tool = transcript_tool(server.base_url(), cwd.path(), ts_dir.path());
    let ctx = hrdr_tools::ToolContext::new(cwd.path());
    let args = json!({"prompt": "will fail", "description": "probe"});

    let ack = tool.execute(args, &ctx).await.unwrap();
    assert!(ack.starts_with("Started background task"), "{ack}");
    let result = await_background(&tool, &ctx).await;
    assert!(
        result.contains("failed"),
        "the failure is delivered as the result: {result}"
    );

    let (_path, events) = read_events(ts_dir.path());
    assert!(
        events
            .iter()
            .any(|e| matches!(e, transcript_log::Record::Error { .. })),
        "error recorded: {events:?}"
    );
    assert!(
        matches!(
            events.last().unwrap(),
            transcript_log::Record::End {
                status: transcript_log::EndStatus::Failed,
                ..
            }
        ),
        "ends failed: {events:?}"
    );
    // A written End line means the reader sees it as complete (failed, not orphaned).
}

/// A background (`background: true`) sub-agent records its own transcript
/// from the detached task: Start(background) → Text → End(ok).
#[tokio::test]
async fn background_subagent_records_its_own_transcript() {
    use hrdr_tools::Tool;
    let server = MockServer::start(vec![MockResp::Sse(vec![
        text_chunk("c1", "bg work done"),
        stop_chunk("c1"),
        "[DONE]".to_string(),
    ])])
    .await;
    let cwd = tempfile::tempdir().unwrap();
    let ts_dir = tempfile::tempdir().unwrap();
    let tool = transcript_tool(server.base_url(), cwd.path(), ts_dir.path());
    let ctx = hrdr_tools::ToolContext::new(cwd.path());
    let args = json!({"prompt": "bg task", "description": "probe"});

    let out = tool.execute(args, &ctx).await.unwrap();
    assert!(
        out.starts_with("Started background task"),
        "returns immediately: {out}"
    );
    // The contract: the delegating agent sees (a) it started + runs
    // concurrently, and (b) it will be woken automatically — so it
    // must end its turn rather than continue working, but only once
    // it has spawned every task it wants running in parallel.
    assert!(
        out.contains("runs concurrently in the background"),
        "contract (a): concurrent background execution: {out}"
    );
    assert!(
        out.contains("will be woken automatically"),
        "contract (b): auto-wake: {out}"
    );
    assert!(
        out.contains("End your turn once you have spawned everything"),
        "contract (b): end the turn, after batching parallel spawns: {out}"
    );
    // Nested/sub-agent delegation is structurally impossible: a
    // sub-agent's config sets `subagents = false` (no task tool), so a
    // background sub-agent cannot spawn another — the contract is
    // trivially upheld for nested cases.

    // Drive the detached task to completion via the shared registry.
    let mut done = false;
    for _ in 0..300 {
        if let Ok(v) = ctx.background_tasks.lock()
            && v.iter().any(|t| t.done)
        {
            done = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(done, "background task finished within the timeout");

    let (_path, events) = read_events(ts_dir.path());
    assert!(
        matches!(&events[0], transcript_log::Record::Start { prompt, .. } if prompt == "bg task"),
        "first event is a background Start with the full prompt: {:?}",
        events[0]
    );
    assert!(
                events.iter().any(|e| matches!(e, transcript_log::Record::Text { chunk } if chunk.contains("bg work done"))),
                "text chunk recorded: {events:?}"
            );
    assert!(
        matches!(
            events.last().unwrap(),
            transcript_log::Record::End {
                status: transcript_log::EndStatus::Ok,
                ..
            }
        ),
        "ends ok: {events:?}"
    );
}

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

/// A delegated sub-agent persists its OWN `SessionState` next to its jsonl
/// crash-trail: the sibling `<stem>.json` loads back with the sub-agent's
/// turn in `messages` AND a `Tool` entry (with non-empty args) in
/// `transcript` — the full, non-lossy snapshot, written through the same
/// core save the main agent uses.
#[tokio::test]
async fn background_subagent_persists_its_own_session_state() {
    use hrdr_tools::Tool;
    let dir = tempfile::tempdir().unwrap();
    let test_file = dir.path().join("data.txt");
    std::fs::write(&test_file, "file content").unwrap();
    let file_path = test_file.to_string_lossy().to_string();
    let args_json = serde_json::to_string(&json!({"path": file_path})).unwrap();

    let server = MockServer::start(vec![
        // Turn 1: a tool round (read the file) — emits a `History` event.
        MockResp::Sse(vec![
            tool_start_chunk("c1", "call_1", "read"),
            tool_args_chunk("c1", &args_json),
            tool_calls_stop_chunk("c1"),
            "[DONE]".to_string(),
        ]),
        // Turn 2: the closing report text (lands after the last History,
        // so only the completion-time final persist captures it).
        MockResp::Sse(vec![
            text_chunk("c2", "sub turn done"),
            stop_chunk("c2"),
            "[DONE]".to_string(),
        ]),
    ])
    .await;
    let ts_dir = tempfile::tempdir().unwrap();
    let tool = transcript_tool(server.base_url(), dir.path(), ts_dir.path());
    let ctx = hrdr_tools::ToolContext::new(dir.path());
    let args = json!({"prompt": "read the file and report", "description": "probe"});

    tool.execute(args, &ctx).await.unwrap();
    let result = await_background(&tool, &ctx).await;
    assert!(result.contains("sub turn done"), "delivered: {result}");

    // The sibling `<stem>.json` snapshot exists next to the jsonl.
    let json_path = std::fs::read_dir(ts_dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
        .expect("a sibling <stem>.json state file was written");

    let session = crate::Session::load_path(&json_path, true).expect("the snapshot loads back");
    // The sub-agent's own turn is in the model-facing history.
    assert!(
        session
            .state
            .messages
            .iter()
            .any(|m| m.role == hrdr_llm::Role::Assistant),
        "the sub-agent's turn is in messages: {:?}",
        session.state.messages
    );
    // The `.json` snapshot does NOT embed the transcript — that lives in the
    // sibling jsonl, so a round never re-serializes it. But `load_path`
    // rebuilds it from that jsonl on the way back (the SAME path the main
    // agent's resume takes), so the loaded state has a folded transcript,
    // carrying the tool call WITH its args — proof the record is the
    // complete stream, not a lossy summary. (The `.json` alone is empty:
    // pinned by `session::tests::save_to_path_round_trips_through_load_path`.)
    assert!(
        session.state.transcript.iter().any(|e| matches!(
            &e.kind,
            crate::EntryKind::Tool { name, args, .. }
                if name == "read" && !args.is_empty()
        )),
        "load_path rebuilt the transcript from the sibling jsonl, tool args intact: {:?}",
        session.state.transcript
    );
}

/// A background run cancelled during a STEERED CONTINUATION is released: its
/// entry ends neither running nor stuck in flight.
///
/// The delegation loop must hand the continuation's turn to its `RunGuard`
/// (`begin_next_turn`); starting the turn any other way leaves the guard on the
/// first turn's generation, and the abort then skips the cleanup. The steer is
/// enqueued while turn 1's request is in flight — after the last point `run`
/// drains steering — so turn 1's text-only answer ends `run` with it pending and
/// `continue_or_finish` continues. The continuation's request never gets an
/// answer, so the run is cancelled there.
#[tokio::test]
async fn a_run_cancelled_in_a_steered_continuation_is_released() {
    use super::AgentRegistry;
    use hrdr_tools::Tool;
    let live = AgentRegistry::new();
    let continuation = Arc::new(tokio::sync::Notify::new());
    let server = {
        let live = live.clone();
        let continuation = Arc::clone(&continuation);
        MockServer::start_with_hook(
            vec![
                MockResp::Sse(vec![
                    text_chunk("c1", "first answer"),
                    stop_chunk("c1"),
                    "[DONE]".to_string(),
                ]),
                MockResp::Hang,
            ],
            move |idx| match idx {
                0 => {
                    let key = live.with(|v| v[0].key);
                    live.enqueue(
                        key,
                        crate::Envelope::user(crate::Steer::plain("and one more thing")),
                    );
                }
                1 => continuation.notify_one(),
                _ => {}
            },
        )
        .await
    };
    let cwd = tempfile::tempdir().unwrap();
    let mut cfg = test_cfg(server.base_url(), cwd.path());
    cfg.read_only = true;
    let runtime = super::new_delegation_runtime(&cfg, &super::ResolvedModel::from_config(&cfg));
    let tool = SubagentTool::new(
        cfg,
        runtime,
        Vec::new(),
        std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
        std::sync::Arc::new(std::sync::Mutex::new(0.0f64)),
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        None,
        None,
        live.clone(),
    );
    let ctx = hrdr_tools::ToolContext::new(cwd.path());
    tool.execute(
        json!({"prompt": "do the sub task", "description": "probe"}),
        &ctx,
    )
    .await
    .unwrap();

    // The continuation's request is in flight: the steer took the run past
    // turn 1. Cancel it there, as `task_cancel` does — abort, then await.
    tokio::time::timeout(std::time::Duration::from_secs(30), continuation.notified())
        .await
        .expect("the steer started a continuation turn");
    let handle = tool
        .bg_handles
        .lock()
        .unwrap()
        .pop()
        .expect("a background task handle")
        .1;
    handle.abort();
    let _ = handle.await;

    let (running, done) = live.with(|v| (v[0].running, v[0].done));
    assert!(!running, "the cancelled continuation is not still running");
    assert!(done, "and the sub-agent is finished, not stuck in flight");
}

/// A STEERED turn on a finished sub-agent persists to the SAME durable
/// jsonl, AFTER the delegated run's `End`.
///
/// Regression: the per-event writer used to live inside the delegated
/// run's `sub.run(...)` callback, so only the delegated run was written —
/// a later turn (driven through `start_turn`, a different task)
/// vanished from the on-disk transcript. The writer now rides on the live
/// registry entry and is driven from `record`, which BOTH paths call, so
/// the durable transcript is complete regardless of which drove the turn.
#[tokio::test]
async fn a_steered_turn_persists_to_the_durable_transcript() {
    use super::AgentRegistry;
    use hrdr_tools::Tool;
    let server = MockServer::start(vec![
        // Delegated run: one text turn, then stop.
        MockResp::Sse(vec![
            text_chunk("c1", "delegated answer"),
            stop_chunk("c1"),
            "[DONE]".to_string(),
        ]),
        // Steered turn: the reply to a further prompt on the same agent.
        MockResp::Sse(vec![
            text_chunk("c2", "steered reply"),
            stop_chunk("c2"),
            "[DONE]".to_string(),
        ]),
    ])
    .await;
    let cwd = tempfile::tempdir().unwrap();
    let ts_dir = tempfile::tempdir().unwrap();
    // Build the tool by hand (not via `transcript_tool`) so the test keeps
    // a handle on the live registry — it needs it to drive the steered turn.
    let live = AgentRegistry::new();
    let cell: ChildDirCell = Some(std::sync::Arc::new(std::sync::Mutex::new(Some(
        ts_dir.path().to_path_buf(),
    ))));
    let mut cfg = test_cfg(server.base_url(), cwd.path());
    cfg.read_only = true;
    let runtime = super::new_delegation_runtime(&cfg, &super::ResolvedModel::from_config(&cfg));
    let tool = SubagentTool::new(
        cfg,
        runtime,
        Vec::new(),
        std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
        std::sync::Arc::new(std::sync::Mutex::new(0.0f64)),
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        None,
        cell,
        live.clone(),
    );
    let ctx = hrdr_tools::ToolContext::new(cwd.path());

    // Delegated run to completion.
    tool.execute(
        json!({"prompt": "do the sub task", "description": "probe"}),
        &ctx,
    )
    .await
    .unwrap();
    let result = await_background(&tool, &ctx).await;
    assert!(result.contains("delegated answer"), "delivered: {result}");

    // The sub-agent is idle and still registered — drive a FURTHER turn on
    // it, the way the registry drives any turn: the prompt onto the queue
    // `run` drains, then `start_turn`. The closure signals when its
    // `TurnDone` lands, so the assertions run only after the reply is
    // recorded (and flushed).
    let key = live.with(|v| v[0].key);
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let mut tx = Some(tx);
    live.enqueue(
        key,
        crate::Envelope::user(crate::Steer::plain("now summarise")),
    );
    live.start_turn(
        key,
        move |ev| {
            if matches!(ev, crate::AgentEvent::TurnDone)
                && let Some(tx) = tx.take()
            {
                let _ = tx.send(());
            }
        },
        |_| async {},
    )
    .expect("the retained sub-agent can be driven again");
    rx.await.expect("the steered turn runs to completion");

    // The jsonl now carries the steered turn AFTER the delegated run's End
    // — one file, appended to by both paths.
    let (_, events) = read_events(ts_dir.path());
    let end_at = events
        .iter()
        .position(|e| matches!(e, transcript_log::Record::End { .. }))
        .expect("the delegated run wrote an End frame");
    let tail = &events[end_at + 1..];
    assert!(
        tail.iter().any(|e| matches!(
            e,
            transcript_log::Record::Steered { text } if text == "now summarise"
        )),
        "the steered prompt persists after the run's End: {events:?}"
    );
    assert!(
        tail.iter().any(|e| matches!(
            e,
            transcript_log::Record::Text { chunk } if chunk.contains("steered reply")
        )),
        "the steered reply persists after the run's End: {events:?}"
    );
}

/// **Slice 2's point.** A finished sub-agent is still addressable inside its
/// retention window: `session_message` is accepted, its waiting run starts another
/// turn **on the same `Agent`**, and that turn's request carries the first
/// turn's messages — the context is preserved, nothing is rehydrated.
///
/// The first report is delivered the moment the first turn settles, not when the
/// window closes: the parent's wake-up never waits on the retention timer.
#[tokio::test]
async fn a_retained_sub_agent_takes_more_work_and_keeps_its_context() {
    use super::AgentRegistry;
    use hrdr_tools::Tool;
    let bodies = Arc::new(std::sync::Mutex::new(Vec::new()));
    let captured = Arc::clone(&bodies);
    let server = MockServer::start_with_body_hook(
        vec![
            // Turn 1: the delegated task.
            MockResp::Sse(vec![
                text_chunk("c1", "first report"),
                stop_chunk("c1"),
                "[DONE]".to_string(),
            ]),
            // Turn 2: the steered follow-up, on the same agent.
            MockResp::Sse(vec![
                text_chunk("c2", "second report"),
                stop_chunk("c2"),
                "[DONE]".to_string(),
            ]),
        ],
        move |_, body| captured.lock().unwrap().push(body.to_string()),
    )
    .await;
    let cwd = tempfile::tempdir().unwrap();
    let live = AgentRegistry::new();
    let mut cfg = test_cfg(server.base_url(), cwd.path());
    cfg.read_only = true;
    let runtime = super::new_delegation_runtime(&cfg, &super::ResolvedModel::from_config(&cfg));
    let tool = SubagentTool::new(
        cfg,
        runtime,
        Vec::new(),
        std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
        std::sync::Arc::new(std::sync::Mutex::new(0.0f64)),
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        None,
        None,
        live.clone(),
    );
    let ctx = hrdr_tools::ToolContext::new(cwd.path());

    tool.execute(
        json!({"prompt": "do the sub task", "description": "probe"}),
        &ctx,
    )
    .await
    .unwrap();
    let first = await_background(&tool, &ctx).await;
    assert_eq!(
        first, "first report",
        "the first report is the parent's at once"
    );
    let (key, id) = live.with(|v| {
        let e = v.first().expect("the run is registered");
        (e.key, e.bg_id.expect("a delegated run is named"))
    });
    // Settled and waiting: registered idle, with the run still holding its context.
    assert!(
        live.with(|v| !v[0].running
            && v[0].done
            && v[0].retention.finished_at.is_some()
            && v[0].retention.linger.is_some()),
        "the report is out and the agent is still addressable"
    );

    let steer = crate::session_tools::SessionMessageTool {
        live: live.clone(),
        caller: crate::session_tools::CallerRole::Main,
        max_attachment_bytes: None,
    };
    let out = steer
        .execute(
            json!({"target": format!("task#{id}"), "message": "and now do more"}),
            &ctx,
        )
        .await
        .expect("a finished run inside its window is steerable");
    assert_eq!(
        out,
        format!("Queued instruction for background task #{id}.")
    );

    // The waiting run drains the prompt as the next turn's opening and runs it.
    let mut second = String::new();
    for _ in 0..3_000 {
        if let Ok(v) = ctx.background_tasks.lock()
            && let Some(result) = v.iter().find(|t| t.id == id).and_then(|t| t.result.clone())
            && result.contains("second report")
        {
            second = result;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    // Both stretches are owed: the parent never drained the first, so the settle
    // merged the steered turn's report after it.
    assert!(
        second.starts_with("first report\n\n") && second.ends_with("second report"),
        "the steered turn's report is owed too, after the one nobody read"
    );
    assert!(
        live.with(|v| v.iter().any(|e| e.key == key)),
        "same agent, not a new run"
    );

    // The context is preserved: the second request carries the first turn's
    // prompt and answer, so the follow-up is a continuation and not a fresh start.
    let bodies = bodies.lock().unwrap();
    assert_eq!(bodies.len(), 2, "one request per turn: {bodies:#?}");
    assert!(
        bodies[1].contains("do the sub task") && bodies[1].contains("first report"),
        "the second turn's request carries the first turn's messages: {}",
        bodies[1]
    );
    assert!(
        bodies[1].contains("and now do more"),
        "and the steered prompt itself: {}",
        bodies[1]
    );
}

/// A steer that lands **before the parent drains** must not erase the report the
/// run already published: the parent reads both stretches, in order.
///
/// The second stretch's reply is held by the mock until the parent has drained the
/// first one — that ordering is the bug's exact shape (settle, steer, then drain)
/// and the only place the second settle can be made to wait for it. The first
/// report survives because the resume path no longer clears `result`/`delivered`,
/// and the second is owed again because `publish_background_report` puts every
/// settled stretch back to `delivered = false`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_steer_before_the_parent_drains_keeps_the_first_stretch_report() {
    use hrdr_tools::Tool;
    use std::sync::atomic::{AtomicBool, Ordering};

    let second_started = Arc::new(AtomicBool::new(false));
    let drained = Arc::new(AtomicBool::new(false));
    let started_hook = Arc::clone(&second_started);
    let drained_hook = Arc::clone(&drained);
    let server = MockServer::start_with_hook(
        vec![
            MockResp::Sse(vec![
                text_chunk("c1", "first report"),
                stop_chunk("c1"),
                "[DONE]".to_string(),
            ]),
            MockResp::Sse(vec![
                text_chunk("c2", "second report"),
                stop_chunk("c2"),
                "[DONE]".to_string(),
            ]),
        ],
        move |idx| {
            if idx != 1 {
                return;
            }
            started_hook.store(true, Ordering::SeqCst);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !drained_hook.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
                // The hook runs off the async runtime, so a blocking wait here
                // is safe; sleeping hands the CPU back while the reply is held.
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        },
    )
    .await;
    let cwd = tempfile::tempdir().unwrap();
    let live = super::AgentRegistry::new();
    let mut cfg = test_cfg(server.base_url(), cwd.path());
    cfg.read_only = true;
    let runtime = super::new_delegation_runtime(&cfg, &super::ResolvedModel::from_config(&cfg));
    let tool = SubagentTool::new(
        cfg,
        runtime,
        Vec::new(),
        std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
        std::sync::Arc::new(std::sync::Mutex::new(0.0f64)),
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        None,
        None,
        live.clone(),
    );
    // The parent whose `drain_background` is tested: the spawn publishes into its
    // `ToolContext`, exactly as it does in a session.
    let mut parent = Agent::new(AgentConfig::default()).unwrap();
    let tasks = parent.ctx.background_tasks.clone();

    tool.execute(
        json!({"prompt": "do the sub task", "description": "probe"}),
        &parent.ctx,
    )
    .await
    .unwrap();
    assert_eq!(
        await_background(&tool, &parent.ctx).await,
        "first report",
        "the first stretch settled"
    );
    let id = live.with(|v| v[0].bg_id.expect("a delegated run is named"));

    // The steer lands BEFORE the parent drains: with the report owed but not yet
    // read, this is the moment the answer used to be wiped.
    let steer = crate::session_tools::SessionMessageTool {
        live: live.clone(),
        caller: crate::session_tools::CallerRole::Main,
        max_attachment_bytes: None,
    };
    assert_eq!(
        steer
            .execute(
                json!({"target": format!("task#{id}"), "message": "and now do more"}),
                &parent.ctx
            )
            .await
            .expect("a retained run is steerable inside its window"),
        format!("Queued instruction for background task #{id}.")
    );

    // Wait until the steered stretch is in flight — its request is the point by
    // which the resume path has run — then drain.
    for _ in 0..1_000 {
        if second_started.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        second_started.load(Ordering::SeqCst),
        "the steered stretch started"
    );
    let before = parent.message_count();
    parent.drain_background(&mut |_| {}).await;
    assert_eq!(
        parent.message_count(),
        before + 1,
        "the first stretch's report is delivered after the steer"
    );
    let first = parent
        .messages()
        .last()
        .and_then(|m| m.content.clone())
        .unwrap_or_default();
    assert!(first.contains("first report"), "{first}");
    drained.store(true, Ordering::SeqCst);

    // The second stretch settles as a NEW answer, owed even though a report was
    // delivered before it.
    let mut second = String::new();
    for _ in 0..1_000 {
        if let Ok(v) = tasks.lock()
            && let Some(t) = v.iter().find(|t| t.id == id)
            && t.done
            && !t.delivered
        {
            second = t.result.clone().unwrap_or_default();
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        second.contains("second report"),
        "the second stretch settled with its own report: {second}"
    );
    let before = parent.message_count();
    parent.drain_background(&mut |_| {}).await;
    assert_eq!(
        parent.message_count(),
        before + 1,
        "the second stretch's report is delivered too"
    );
    let second = parent
        .messages()
        .last()
        .and_then(|m| m.content.clone())
        .unwrap_or_default();
    assert!(second.contains("second report"), "{second}");
}

/// A continuation that settles **before the parent drains** must not overwrite the
/// earlier stretch's answer.
///
/// Batch calls run concurrently with the parent, so this needs no exotic timing:
/// the first stretch's report is published and still unread when the steered
/// stretch settles over it. Both are owed at once, and the parent reads them
/// merged in the order they settled.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_continuation_settling_before_the_drain_keeps_both_reports() {
    use hrdr_tools::Tool;

    let server = MockServer::start(vec![
        MockResp::Sse(vec![
            text_chunk("c1", "first report"),
            stop_chunk("c1"),
            "[DONE]".to_string(),
        ]),
        MockResp::Sse(vec![
            text_chunk("c2", "second report"),
            stop_chunk("c2"),
            "[DONE]".to_string(),
        ]),
    ])
    .await;
    let cwd = tempfile::tempdir().unwrap();
    let live = super::AgentRegistry::new();
    let mut cfg = test_cfg(server.base_url(), cwd.path());
    cfg.read_only = true;
    let runtime = super::new_delegation_runtime(&cfg, &super::ResolvedModel::from_config(&cfg));
    let tool = SubagentTool::new(
        cfg,
        runtime,
        Vec::new(),
        std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
        std::sync::Arc::new(std::sync::Mutex::new(0.0f64)),
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        None,
        None,
        live.clone(),
    );
    let mut parent = Agent::new(AgentConfig::default()).unwrap();
    let tasks = parent.ctx.background_tasks.clone();

    tool.execute(
        json!({"prompt": "do the sub task", "description": "probe"}),
        &parent.ctx,
    )
    .await
    .unwrap();
    assert_eq!(
        await_background(&tool, &parent.ctx).await,
        "first report",
        "the first stretch settled"
    );
    let id = live.with(|v| v[0].bg_id.expect("a delegated run is named"));

    let steer = crate::session_tools::SessionMessageTool {
        live: live.clone(),
        caller: crate::session_tools::CallerRole::Main,
        max_attachment_bytes: None,
    };
    assert_eq!(
        steer
            .execute(
                json!({"target": format!("task#{id}"), "message": "and now do more"}),
                &parent.ctx
            )
            .await
            .expect("a retained run is steerable inside its window"),
        format!("Queued instruction for background task #{id}.")
    );

    // The second stretch settles with nothing delivered in between: the row is
    // `done` again while the first report is still owed.
    let mut owed = String::new();
    for _ in 0..1_000 {
        if let Ok(v) = tasks.lock()
            && let Some(t) = v.iter().find(|t| t.id == id)
            && t.done
            && !t.delivered
            && t.result
                .as_deref()
                .is_some_and(|r| r.contains("second report"))
        {
            owed = t.result.clone().unwrap_or_default();
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        owed.contains("first report") && owed.contains("second report"),
        "the settle kept both stretches: {owed:?}"
    );

    let before = parent.message_count();
    parent.drain_background(&mut |_| {}).await;
    assert_eq!(
        parent.message_count(),
        before + 1,
        "one delivery carries both answers, not one message per stretch"
    );
    let delivered = parent
        .messages()
        .last()
        .and_then(|m| m.content.clone())
        .unwrap_or_default();
    let first = delivered
        .find("first report")
        .unwrap_or_else(|| panic!("the earlier stretch is present: {delivered}"));
    let second = delivered
        .find("second report")
        .unwrap_or_else(|| panic!("the later stretch is present: {delivered}"));
    assert!(
        first < second,
        "the stretches read in the order they settled: {delivered}"
    );
}

/// Cancelling a run that has **already settled but not been drained** stops its
/// retention without discarding the report it produced: the parent still receives
/// it, and the tool says so rather than claiming the result was thrown away.
#[tokio::test]
async fn cancelling_a_settled_run_still_delivers_its_report() {
    use hrdr_tools::Tool;
    let server = MockServer::start(vec![MockResp::Sse(vec![
        text_chunk("c1", "settled report"),
        stop_chunk("c1"),
        "[DONE]".to_string(),
    ])])
    .await;
    let cwd = tempfile::tempdir().unwrap();
    let live = super::AgentRegistry::new();
    // Long enough that the run is still retained (and its report still owed) when
    // the cancel lands.
    live.set_retention_window(std::time::Duration::from_secs(60));
    let mut cfg = test_cfg(server.base_url(), cwd.path());
    cfg.read_only = true;
    let runtime = super::new_delegation_runtime(&cfg, &super::ResolvedModel::from_config(&cfg));
    let bg_handles = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let tool = SubagentTool::new(
        cfg,
        runtime,
        Vec::new(),
        bg_handles.clone(),
        std::sync::Arc::new(std::sync::Mutex::new(0.0f64)),
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        None,
        None,
        live.clone(),
    );
    let mut parent = Agent::new(AgentConfig::default()).unwrap();
    let ctx = &parent.ctx;

    tool.execute(
        json!({"prompt": "do the sub task", "description": "probe"}),
        ctx,
    )
    .await
    .unwrap();
    assert_eq!(await_background(&tool, ctx).await, "settled report");
    let id = live.with(|v| v[0].bg_id.expect("a delegated run is named"));

    let cancel = TaskCancelTool {
        bg_handles: bg_handles.clone(),
        live: live.clone(),
    };
    let out = cancel
        .execute(json!({"id": id}), ctx)
        .await
        .expect("a settled run can have its retention cancelled");
    assert!(
        out.contains("still owed"),
        "the tool says the report is coming: {out}"
    );
    assert!(
        out.contains("Stopped retaining") && out.contains("nothing was discarded"),
        "the settled-undrained reply says nothing was lost: {out}"
    );
    assert!(
        !out.contains("will not be delivered"),
        "and never claims it was discarded: {out}"
    );

    // A second cancel has nothing left to stop: the row is terminal and its entry
    // no longer waits, so it must not slide either retention window forward or
    // repeat the first cancel's story.
    let (row_finished, entry_finished) = {
        let v = ctx.background_tasks.lock().unwrap();
        let row = v.iter().find(|t| t.id == id).expect("the row survives");
        (row.finished_at, live.with(|e| e[0].retention.finished_at))
    };
    let again = cancel
        .execute(json!({"id": id}), ctx)
        .await
        .expect("a repeated cancel is answered, not refused");
    assert!(
        again.contains("already stopped") && again.contains("still owed"),
        "it answers that the report is still owed and the run is released: {again}"
    );
    assert!(
        !again.contains("nothing was discarded"),
        "and does not re-run the first cancel's wording: {again}"
    );
    assert!(
        !again.contains("again"),
        "nor call itself a repeat — the same arm serves a first cancel whose window \
         already closed: {again}"
    );
    let (row_after, entry_after) = {
        let v = ctx.background_tasks.lock().unwrap();
        let row = v.iter().find(|t| t.id == id).expect("the row survives");
        (row.finished_at, live.with(|e| e[0].retention.finished_at))
    };
    assert_eq!(
        row_after, row_finished,
        "the repeated cancel did not re-stamp the row's window"
    );
    assert_eq!(entry_after, entry_finished, "nor the entry's");

    // Cancelled only in the retention sense: the row is not marked cancelled and
    // it still carries the answer the parent has not read.
    let (done, delivered, cancelled, result) = {
        let v = ctx.background_tasks.lock().unwrap();
        let t = v.iter().find(|t| t.id == id).expect("the row survives");
        (t.done, t.delivered, t.cancelled, t.result.clone())
    };
    assert!(done, "the run had settled");
    assert!(!delivered, "and its report was not read yet");
    assert!(!cancelled, "so the report was not cancelled with it");
    assert_eq!(result.as_deref(), Some("settled report"));

    // The next drain delivers what the run produced.
    let before = parent.message_count();
    parent.drain_background(&mut |_| {}).await;
    assert_eq!(
        parent.message_count(),
        before + 1,
        "the settled report is delivered after the cancellation"
    );
    let delivered = parent
        .messages()
        .last()
        .and_then(|m| m.content.clone())
        .unwrap_or_default();
    assert!(delivered.contains("settled report"), "{delivered}");
}

/// Cancelling a run whose **steered continuation is still in flight** must not
/// discard the answer the earlier stretch produced.
///
/// A reopened row keeps `done` clear for the new stretch while the earlier
/// report stays owed, so `task_cancel` must read the report — not `done` — to
/// decide what it is cancelling. The row it leaves behind is terminal (the worker
/// is aborted, so no settle will ever stamp it) and still owed, so the next drain
/// delivers the report the parent never read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelling_a_running_continuation_keeps_its_owed_report() {
    use hrdr_tools::Tool;
    use std::sync::atomic::{AtomicBool, Ordering};

    let second_started = Arc::new(AtomicBool::new(false));
    let release = Arc::new(AtomicBool::new(false));
    let started_hook = Arc::clone(&second_started);
    let release_hook = Arc::clone(&release);
    let server = MockServer::start_with_hook(
        vec![
            MockResp::Sse(vec![
                text_chunk("c1", "first report"),
                stop_chunk("c1"),
                "[DONE]".to_string(),
            ]),
            MockResp::Sse(vec![
                text_chunk("c2", "second report"),
                stop_chunk("c2"),
                "[DONE]".to_string(),
            ]),
        ],
        move |idx| {
            if idx != 1 {
                return;
            }
            // The continuation's request is held in flight, so the run is running
            // with the earlier report still owed — the state the cancel lands on.
            started_hook.store(true, Ordering::SeqCst);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !release_hook.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
                // The hook runs off the async runtime, so a blocking wait here
                // is safe; sleeping hands the CPU back while the reply is held.
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        },
    )
    .await;
    let cwd = tempfile::tempdir().unwrap();
    let live = super::AgentRegistry::new();
    let mut cfg = test_cfg(server.base_url(), cwd.path());
    cfg.read_only = true;
    let runtime = super::new_delegation_runtime(&cfg, &super::ResolvedModel::from_config(&cfg));
    let bg_handles = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let tool = SubagentTool::new(
        cfg,
        runtime,
        Vec::new(),
        bg_handles.clone(),
        std::sync::Arc::new(std::sync::Mutex::new(0.0f64)),
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        None,
        None,
        live.clone(),
    );
    let mut parent = Agent::new(AgentConfig::default()).unwrap();
    let ctx = &parent.ctx;
    let tasks = ctx.background_tasks.clone();

    tool.execute(
        json!({"prompt": "do the sub task", "description": "probe"}),
        ctx,
    )
    .await
    .unwrap();
    assert_eq!(await_background(&tool, ctx).await, "first report");
    let id = live.with(|v| v[0].bg_id.expect("a delegated run is named"));

    let steer = crate::session_tools::SessionMessageTool {
        live: live.clone(),
        caller: crate::session_tools::CallerRole::Main,
        max_attachment_bytes: None,
    };
    assert_eq!(
        steer
            .execute(
                json!({"target": format!("task#{id}"), "message": "and now do more"}),
                ctx
            )
            .await
            .expect("a retained run is steerable inside its window"),
        format!("Queued instruction for background task #{id}.")
    );
    for _ in 0..1_000 {
        if second_started.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        second_started.load(Ordering::SeqCst),
        "the steered stretch is in flight"
    );
    {
        let v = tasks.lock().unwrap();
        let t = v.iter().find(|t| t.id == id).expect("the row survives");
        assert!(
            !t.done,
            "the continuation cleared `done` for its own stretch"
        );
        assert!(!t.cancelled, "and nothing is cancelled yet");
        assert_eq!(t.result.as_deref(), Some("first report"));
    }

    let cancel = TaskCancelTool {
        bg_handles: bg_handles.clone(),
        live: live.clone(),
    };
    let out = cancel
        .execute(json!({"id": id}), ctx)
        .await
        .expect("a running continuation can be cancelled");
    release.store(true, Ordering::SeqCst);
    assert!(
        out.contains("still owed"),
        "the tool says the earlier report is coming: {out}"
    );
    assert!(
        !out.contains("will not be delivered"),
        "and never claims it was discarded: {out}"
    );
    assert!(
        out.contains("aborted"),
        "it does say the stretch it was running is gone: {out}"
    );
    assert!(
        !out.contains("nothing was discarded"),
        "the settled run's wording would be a lie for a discarded stretch: {out}"
    );

    // The row the abort left behind is terminal — no settle will stamp it — and
    // still carries the answer the parent has not read.
    let (done, delivered, cancelled, result) = {
        let v = tasks.lock().unwrap();
        let t = v.iter().find(|t| t.id == id).expect("the row survives");
        (t.done, t.delivered, t.cancelled, t.result.clone())
    };
    assert!(
        done,
        "the aborted row is terminal, not left claiming to run"
    );
    assert!(!delivered, "the earlier report was not read yet");
    assert!(!cancelled, "so it was not cancelled with the run");
    assert_eq!(result.as_deref(), Some("first report"));

    let before = parent.message_count();
    parent.drain_background(&mut |_| {}).await;
    assert_eq!(
        parent.message_count(),
        before + 1,
        "the owed report is delivered after the cancellation"
    );
    let delivered = parent
        .messages()
        .last()
        .and_then(|m| m.content.clone())
        .unwrap_or_default();
    assert!(delivered.contains("first report"), "{delivered}");
}

/// A run whose registry entry is **released mid-turn** still closes its transcript
/// and writes its snapshot: `TurnEnd::Gone` takes the same exit as every other
/// stretch, rather than leaving the jsonl without an `End` frame.
#[tokio::test]
async fn a_run_released_mid_turn_still_closes_its_transcript() {
    use hrdr_tools::Tool;
    let live = super::AgentRegistry::new();
    let server = {
        let live = live.clone();
        MockServer::start_with_hook(
            vec![MockResp::Sse(vec![
                text_chunk("c1", "an answer nobody can take"),
                stop_chunk("c1"),
                "[DONE]".to_string(),
            ])],
            move |idx| {
                // The entry is released while its turn is in flight, so the
                // delegation loop's next boundary is `TurnEnd::Gone`.
                if idx == 0 {
                    live.with(|v| v.clear());
                }
            },
        )
        .await
    };
    let cwd = tempfile::tempdir().unwrap();
    let ts_dir = tempfile::tempdir().unwrap();
    let cell: ChildDirCell = Some(Arc::new(std::sync::Mutex::new(Some(
        ts_dir.path().to_path_buf(),
    ))));
    let mut cfg = test_cfg(server.base_url(), cwd.path());
    cfg.read_only = true;
    let runtime = super::new_delegation_runtime(&cfg, &super::ResolvedModel::from_config(&cfg));
    let bg_handles = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let tool = SubagentTool::new(
        cfg,
        runtime,
        Vec::new(),
        bg_handles.clone(),
        std::sync::Arc::new(std::sync::Mutex::new(0.0f64)),
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        None,
        cell,
        live.clone(),
    );
    let ctx = hrdr_tools::ToolContext::new(cwd.path());
    tool.execute(
        json!({"prompt": "do the sub task", "description": "probe"}),
        &ctx,
    )
    .await
    .unwrap();

    // A released run has nothing to wait for a prompt with, so its task ends.
    let handle = bg_handles
        .lock()
        .unwrap()
        .pop()
        .expect("a background task handle")
        .1;
    handle.await.unwrap();

    let (_, events) = read_events(ts_dir.path());
    assert!(
        events
            .iter()
            .any(|e| matches!(e, transcript_log::Record::End { .. })),
        "the transcript is closed even though the entry was released: {events:?}"
    );
    assert!(
        std::fs::read_dir(ts_dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .any(|e| e.path().extension().and_then(|s| s.to_str()) == Some("json")),
        "and the snapshot is written"
    );

    // The row is the only record left of the run: no settle of its own was ever
    // going to stamp it, so the exit has to publish what the stretch produced or
    // the row sits there claiming to run, owed nothing, for the rest of the
    // session.
    let rows = ctx.background_tasks.lock().unwrap();
    assert_eq!(rows.len(), 1, "one row for the spawned run");
    let row = &rows[0];
    assert!(
        row.done,
        "the released run's row is settled, not left claiming to run"
    );
    assert!(!row.delivered, "with its answer still owed to the reader");
    assert!(
        row.result
            .as_deref()
            .is_some_and(|r| r.contains("an answer nobody can take")),
        "the report reached the row: {:?}",
        row.result
    );
}

/// A steered continuation is counted against the cap again. The retained run
/// released its write slot at its first settle, so before running another turn
/// it waits for a free one — otherwise a resumed writer, which is a live run
/// again, would run beside a newly spawned one, which is exactly what the cap
/// exists to prevent.
///
/// The test holds the only write slot (cap 1) across a `session_message`: the queued
/// follow-up must not reach the model while it is held, and must run as soon as
/// it is handed back.
#[tokio::test]
async fn a_steered_write_sub_agent_waits_for_the_cap_before_its_turn() {
    use super::AgentRegistry;
    use hrdr_tools::Tool;
    let bodies = Arc::new(std::sync::Mutex::new(Vec::new()));
    let captured = Arc::clone(&bodies);
    let server = MockServer::start_with_body_hook(
        vec![
            // Turn 1: the delegated task.
            MockResp::Sse(vec![
                text_chunk("c1", "first report"),
                stop_chunk("c1"),
                "[DONE]".to_string(),
            ]),
            // Turn 2: the steered follow-up.
            MockResp::Sse(vec![
                text_chunk("c2", "second report"),
                stop_chunk("c2"),
                "[DONE]".to_string(),
            ]),
        ],
        move |_, body| captured.lock().unwrap().push(body.to_string()),
    )
    .await;
    let cwd = tempfile::tempdir().unwrap();
    let live = AgentRegistry::new();
    // Long enough that the run is still waiting for its steer while the slot is
    // held, short enough that a leaked wait does not outlive the test.
    let window = std::time::Duration::from_secs(5);
    live.set_retention_window(window);
    // `test_cfg` leaves `read_only = false`: this is a write agent, so the slot
    // below is the write cap.
    let cfg = test_cfg(server.base_url(), cwd.path());
    let runtime = super::new_delegation_runtime(&cfg, &super::ResolvedModel::from_config(&cfg));
    let tool = SubagentTool::new(
        cfg,
        runtime,
        Vec::new(),
        std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
        std::sync::Arc::new(std::sync::Mutex::new(0.0f64)),
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        None,
        None,
        live.clone(),
    );
    let ctx = hrdr_tools::ToolContext::new(cwd.path());

    tool.execute(
        json!({"prompt": "do the sub task", "description": "probe"}),
        &ctx,
    )
    .await
    .unwrap();
    assert!(
        await_background(&tool, &ctx)
            .await
            .starts_with("first report"),
        "the first turn settled with its report"
    );
    let id = live.with(|v| v[0].bg_id.expect("a delegated run is named"));

    // Take the single write slot the settle just released. Polled: the run drops
    // its own slot a moment after the report is published.
    let mut held = None;
    for _ in 0..300 {
        if let Some(slot) = tool.slots.acquire(true, 1) {
            held = Some(slot);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let held = held.expect("the settled run hands its write slot back");

    let steer = crate::session_tools::SessionMessageTool {
        live: live.clone(),
        caller: crate::session_tools::CallerRole::Main,
        max_attachment_bytes: None,
    };
    let out = steer
        .execute(
            json!({"target": format!("task#{id}"), "message": "and now do more"}),
            &ctx,
        )
        .await
        .expect("a retained run is steerable inside its window");
    assert_eq!(
        out,
        format!("Queued instruction for background task #{id}.")
    );

    // Queued, but it cannot run while the cap is spent: no second request
    // exists, and the agent is not running.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_eq!(
        bodies.lock().unwrap().len(),
        1,
        "the continuation ran uncounted, beside the holder of the only write slot"
    );
    assert!(
        live.with(|v| !v[0].running),
        "a continuation with no slot is not running"
    );

    // Hand the slot back: the waiting turn takes it and runs.
    drop(held);
    let mut second = String::new();
    for _ in 0..300 {
        if let Ok(v) = ctx.background_tasks.lock()
            && let Some(result) = v.iter().find(|t| t.id == id).and_then(|t| t.result.clone())
            && result.contains("second report")
        {
            second = result;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    // The continuation ran and its report is owed: merged after the earlier
    // stretch's answer, which the parent has still not read.
    assert!(
        second.find("first report").is_some_and(|first| second
            .find("second report")
            .is_some_and(|later| later > first)),
        "the queued turn ran once the slot was free: {second}"
    );
    assert_eq!(bodies.lock().unwrap().len(), 2, "one request per turn");
    // That turn held the slot it waited for, and handed it back at its settle.
    let mut released = false;
    for _ in 0..300 {
        if tool.slots.live(true) == 0 {
            released = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        released,
        "the steered turn's slot is released at its own settle"
    );
}

/// A continuation waiting for a cap slot can outlast the run's first retention
/// window, and its report must still reach the parent when it finally runs.
///
/// The cap wait is unbounded by design, and while it runs the row still carries
/// the first stretch's `done`/`finished_at` — so a drain in that gap must not prune
/// the row the continuation is about to publish into. If it does, the report is
/// written nowhere and the parent is never told; the entry then sits finished and
/// undelivered forever.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_continuation_waiting_for_the_cap_keeps_its_row_past_the_window() {
    use hrdr_tools::Tool;
    let server = MockServer::start(vec![
        MockResp::Sse(vec![
            text_chunk("c1", "first report"),
            stop_chunk("c1"),
            "[DONE]".to_string(),
        ]),
        MockResp::Sse(vec![
            text_chunk("c2", "second report"),
            stop_chunk("c2"),
            "[DONE]".to_string(),
        ]),
    ])
    .await;
    let cwd = tempfile::tempdir().unwrap();
    // The parent's own registry, as in a session: the run registers its live entry
    // here and `drain_background` reads it, so the shortened window below governs
    // the row's prune as well as the run's own wait.
    let mut parent = Agent::new(AgentConfig::default()).unwrap();
    let live = parent.registry();
    // Short enough that the cap wait outlasts the row's window, long enough that
    // the steer below still lands inside it.
    let window = std::time::Duration::from_secs(2);
    live.set_retention_window(window);
    // `test_cfg` leaves `read_only = false`: this is a write agent, so the slot
    // below is the (single-slot) write cap.
    let cfg = test_cfg(server.base_url(), cwd.path());
    let runtime = super::new_delegation_runtime(&cfg, &super::ResolvedModel::from_config(&cfg));
    let tool = SubagentTool::new(
        cfg,
        runtime,
        Vec::new(),
        std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
        std::sync::Arc::new(std::sync::Mutex::new(0.0f64)),
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        None,
        None,
        live.clone(),
    );
    let ctx = &parent.ctx;

    tool.execute(
        json!({"prompt": "do the sub task", "description": "probe"}),
        ctx,
    )
    .await
    .unwrap();
    // The write stretch's result carries the hand-back note, so match its start.
    assert!(
        await_background(&tool, ctx)
            .await
            .starts_with("first report"),
        "the first turn settled with its report"
    );
    let id = live.with(|v| v[0].bg_id.expect("a delegated run is named"));
    // Take the write slot the settle released, so the steered continuation cannot
    // start its turn.
    let mut held = None;
    for _ in 0..300 {
        if let Some(slot) = tool.slots.acquire(true, 1) {
            held = Some(slot);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let held = held.expect("the settled run hands its write slot back");

    let steer = crate::session_tools::SessionMessageTool {
        live: live.clone(),
        caller: crate::session_tools::CallerRole::Main,
        max_attachment_bytes: None,
    };
    assert_eq!(
        steer
            .execute(
                json!({"target": format!("task#{id}"), "message": "and now do more"}),
                ctx
            )
            .await
            .expect("a retained run is steerable inside its window"),
        format!("Queued instruction for background task #{id}.")
    );

    // The window closes while the continuation is still waiting for the slot.
    tokio::time::sleep(window + std::time::Duration::from_millis(300)).await;
    assert_eq!(
        tool.slots.live(true),
        1,
        "the continuation is still waiting for the slot, not running"
    );
    let before = parent.message_count();
    parent.drain_background(&mut |_| {}).await;
    assert_eq!(
        parent.message_count(),
        before + 1,
        "the first stretch's report is delivered"
    );
    assert!(
        parent
            .ctx
            .background_tasks
            .lock()
            .unwrap()
            .iter()
            .any(|t| t.id == id),
        "the row the continuation will publish into survives a drain past its window"
    );

    // Hand the slot back: the continuation runs, and its report is delivered like
    // any other settle instead of being written into a pruned row.
    drop(held);
    let mut second = String::new();
    for _ in 0..300 {
        if let Ok(v) = parent.ctx.background_tasks.lock()
            && let Some(t) = v.iter().find(|t| t.id == id)
            && t.done
            && !t.delivered
            && t.result
                .as_deref()
                .is_some_and(|r| r.contains("second report"))
        {
            second = t.result.clone().unwrap_or_default();
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        second.contains("second report"),
        "the continuation ran and published its report: {second:?}"
    );
    let before = parent.message_count();
    parent.drain_background(&mut |_| {}).await;
    assert_eq!(
        parent.message_count(),
        before + 1,
        "and the parent is woken with it, not left without a report"
    );
    let delivered = parent
        .messages()
        .last()
        .and_then(|m| m.content.clone())
        .unwrap_or_default();
    assert!(delivered.contains("second report"), "{delivered}");
}

/// The window is a window: once it closes the run is released, and the same
/// `session_message` is refused with the retention named — nothing is queued into a
/// task that has left.
#[tokio::test]
async fn a_retained_sub_agent_is_released_when_its_window_closes() {
    use super::AgentRegistry;
    use hrdr_tools::Tool;
    let server = MockServer::start(vec![MockResp::Sse(vec![
        text_chunk("c1", "done already"),
        stop_chunk("c1"),
        "[DONE]".to_string(),
    ])])
    .await;
    let cwd = tempfile::tempdir().unwrap();
    let live = AgentRegistry::new();
    // Short enough to reach the expiry in a test, long enough that the settle
    // below is observed inside it.
    let window = std::time::Duration::from_millis(300);
    live.set_retention_window(window);
    let mut cfg = test_cfg(server.base_url(), cwd.path());
    cfg.read_only = true;
    let runtime = super::new_delegation_runtime(&cfg, &super::ResolvedModel::from_config(&cfg));
    let tool = SubagentTool::new(
        cfg,
        runtime,
        Vec::new(),
        std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
        std::sync::Arc::new(std::sync::Mutex::new(0.0f64)),
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        None,
        None,
        live.clone(),
    );
    let ctx = hrdr_tools::ToolContext::new(cwd.path());
    tool.execute(
        json!({"prompt": "do the sub task", "description": "probe"}),
        &ctx,
    )
    .await
    .unwrap();
    assert_eq!(await_background(&tool, &ctx).await, "done already");
    let id = live.with(|v| v[0].bg_id.expect("a delegated run is named"));

    // The settle marks the run addressable; the window then runs out and the
    // run's own task drops the marker.
    let mut marked = false;
    for _ in 0..300 {
        if live.with(|v| v[0].retention.linger.is_some()) {
            marked = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(marked, "the settle retains the run");
    tokio::time::sleep(window + std::time::Duration::from_millis(200)).await;
    assert!(
        live.with(|v| v[0].retention.linger.is_none()),
        "the run stops waiting when its window closes"
    );

    let steer = crate::session_tools::SessionMessageTool {
        live: live.clone(),
        caller: crate::session_tools::CallerRole::Main,
        max_attachment_bytes: None,
    };
    let err = steer
        .execute(
            json!({"target": format!("task#{id}"), "message": "too late"}),
            &ctx,
        )
        .await
        .expect_err("a released run cannot be steered")
        .to_string();
    assert!(
        err.contains("has finished and is no longer retained"),
        "{err}"
    );
    assert!(
        !err.contains("window has passed"),
        "the refusal must not date it as expiry — a cancel ends retention too: {err}"
    );
    assert!(
        err.contains("from the moment it settles"),
        "the window counts from the settle, not from when the report was read: {err}"
    );
    assert!(
        err.contains("delivered"),
        "a finished run's report was delivered, and it says so: {err}"
    );
    assert!(
        live.with(|v| v[0].mailbox.is_empty()),
        "nothing was queued into a task that has left"
    );
    // And it is no longer held: the prune collects it once delivered.
    live.update(live.with(|v| v[0].key), |e| e.delivered = true);
    live.prune();
    assert!(live.is_empty(), "the window was what kept it");
}

/// The delegation loop's CONTINUE branch (`continue_or_finish` → true): a
/// message that lands on the sub-agent's steering queue AFTER a turn's last
/// drain drives a SECOND delegated turn rather than folding into the first.
///
/// Made deterministic by the mock's request hook, which enqueues the
/// follow-up the instant turn 1's request arrives: that is strictly AFTER
/// `run`'s only `drain_steering` for a single-step text turn (the drain
/// precedes the request) and BEFORE the response is written (so it
/// happens-before `run` returns, hence before `continue_or_finish` reads the
/// queue). A text turn never drains again after its request, so the queued
/// message can only be consumed as the NEXT turn's opener — exactly the
/// continue branch. (The finish branch is covered by the completion tests
/// above; the branch decision itself by `continue_or_finish`'s unit tests.)
#[tokio::test]
async fn a_message_queued_after_a_turn_drives_a_second_delegated_turn() {
    use super::AgentRegistry;
    use hrdr_tools::Tool;

    let live = AgentRegistry::new();
    let live_hook = live.clone();
    let server = MockServer::start_with_hook(
        vec![
            // Turn 1 (the delegated task): one text turn, then stop.
            MockResp::Sse(vec![
                text_chunk("c1", "delegated answer"),
                stop_chunk("c1"),
                "[DONE]".to_string(),
            ]),
            // Turn 2 (the continuation): the reply to the queued follow-up.
            MockResp::Sse(vec![
                text_chunk("c2", "continuation answer"),
                stop_chunk("c2"),
                "[DONE]".to_string(),
            ]),
        ],
        move |req_idx| {
            // On turn 1's request only — after `run`'s sole drain, before its
            // response is written — queue a follow-up for the same sub-agent.
            if req_idx == 0
                && let Some(key) = live_hook.with(|v| v.first().map(|e| e.key))
            {
                live_hook.enqueue(
                    key,
                    crate::Envelope::user(crate::Steer::plain("and now summarise")),
                );
            }
        },
    )
    .await;

    let cwd = tempfile::tempdir().unwrap();
    let ts_dir = tempfile::tempdir().unwrap();
    let cell: ChildDirCell = Some(std::sync::Arc::new(std::sync::Mutex::new(Some(
        ts_dir.path().to_path_buf(),
    ))));
    let mut cfg = test_cfg(server.base_url(), cwd.path());
    cfg.read_only = true;
    let runtime = super::new_delegation_runtime(&cfg, &super::ResolvedModel::from_config(&cfg));
    let tool = SubagentTool::new(
        cfg,
        runtime,
        Vec::new(),
        std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
        std::sync::Arc::new(std::sync::Mutex::new(0.0f64)),
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        None,
        cell,
        live.clone(),
    );
    let ctx = hrdr_tools::ToolContext::new(cwd.path());

    tool.execute(
        json!({"prompt": "do the sub task", "description": "probe"}),
        &ctx,
    )
    .await
    .unwrap();
    let result = await_background(&tool, &ctx).await;

    // Turn 2 runs ONLY if `continue_or_finish` saw the queued message and
    // returned true. The mock serves the "continuation answer" response
    // exactly once — on that second request — so its delivery is the proof
    // the continue branch fired (a single turn makes a single request).
    assert!(
        result.contains("continuation answer"),
        "the continuation turn ran and its answer was delivered: {result}"
    );

    let (_, events) = read_events(ts_dir.path());
    // The follow-up opened turn 2 — recorded as that turn's Steered opener.
    assert!(
        events.iter().any(|e| matches!(
            e,
            transcript_log::Record::Steered { text } if text == "and now summarise"
        )),
        "the queued follow-up opened a second turn: {events:?}"
    );
    // Both turns' answers are in the one durable transcript.
    assert!(
        events.iter().any(|e| matches!(
            e,
            transcript_log::Record::Text { chunk } if chunk.contains("delegated answer")
        )),
        "turn 1's answer persists: {events:?}"
    );
    assert!(
        events.iter().any(|e| matches!(
            e,
            transcript_log::Record::Text { chunk }
                if chunk.contains("continuation answer")
        )),
        "turn 2's answer persists: {events:?}"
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

/// A write-capable sub-agent shares the parent's working dir, and the
/// acknowledgement says so — there is nothing to merge, its edits are
/// simply there. Only ONE runs at a time by default: the cap is the only
/// thing standing between two writers and the same file.
#[tokio::test]
async fn a_write_subagent_shares_the_dir_and_writers_serialize() {
    use super::SubagentTool;
    use hrdr_tools::Tool;
    let server = MockServer::start(vec![MockResp::Sse(vec![
        text_chunk("c1", "edited a file"),
        stop_chunk("c1"),
        "[DONE]".to_string(),
    ])])
    .await;
    let cwd = tempfile::tempdir().unwrap(); // deliberately NOT a git repo
    // Write-capable (test_cfg leaves read_only = false).
    let cfg = test_cfg(server.base_url(), cwd.path());
    let runtime = super::new_delegation_runtime(&cfg, &super::ResolvedModel::from_config(&cfg));
    let bg_handles = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let tool = SubagentTool::new(
        cfg,
        runtime,
        Vec::new(),
        bg_handles.clone(),
        std::sync::Arc::new(std::sync::Mutex::new(0.0f64)),
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        None,
        None,
        super::AgentRegistry::new(),
    );
    let ctx = hrdr_tools::ToolContext::new(cwd.path());

    // The writer spawns and shares the cwd — no worktree.
    let ack = tool
        .execute(json!({"prompt": "p", "description": "d"}), &ctx)
        .await
        .unwrap();
    assert!(ack.starts_with("Started background task"), "{ack}");
    assert!(
        ack.contains("YOUR working directory"),
        "the ack says where its edits land: {ack}"
    );
    // Drive the run to its settle — not "await the task", which now stays alive
    // for the retention window. The settle is also what releases its write slot.
    let result = await_background(&tool, &ctx).await;
    assert!(
        result.starts_with("edited a file"),
        "the run settled with its report: {result}"
    );

    // With one write slot held, a second writer is refused (limit 1).
    let _held = tool
        .slots
        .acquire(true, 1)
        .expect("take the single write slot");
    let err = tool
        .execute(json!({"prompt": "p2", "description": "d2"}), &ctx)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("share your working directory"),
        "the refusal says why writers serialize: {err}"
    );
}

/// A `SubagentTool` over `cfg`, with the background handles reachable so a test
/// can inspect them beside the live registry.
fn subagent_tool_from(cfg: AgentConfig) -> SubagentTool {
    subagent_tool_with_live(cfg, super::AgentRegistry::new(), None)
}

/// [`subagent_tool_from`] over a caller-held live registry, so a test can read
/// the sub-agent's own pane events, and with an optional transcript directory
/// so it can also read the durable record back.
fn subagent_tool_with_live(
    cfg: AgentConfig,
    live: super::AgentRegistry,
    transcript_dir: Option<std::path::PathBuf>,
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
        .with(|entries| entries.first().and_then(|e| e.agent.clone()))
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
/// turn's `start_turn` does.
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
    let tool = subagent_tool_with_live(cfg, live.clone(), Some(ts_dir.path().to_path_buf()));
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
    assert!(
        events.iter().any(|e| matches!(
            e,
            AgentEvent::Notice(n)
                if n.starts_with("[error]") && n.contains("cost budget exhausted")
        )),
        "the failed run lands as an [error] notice on its pane: {events:?}"
    );
    let (_path, records) = read_events(ts_dir.path());
    let replayed_errors = records
        .iter()
        .filter_map(transcript_log::Record::as_event)
        .filter(|ev| {
            matches!(
                ev,
                AgentEvent::Notice(n) if n.contains("cost budget exhausted")
            )
        })
        .count();
    assert_eq!(
        replayed_errors, 1,
        "replay shows the failure once, not as a live notice plus Record::Error: {records:?}"
    );
    assert_eq!(
        requests.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "the cap stopped the sub-agent before any model call"
    );
}
