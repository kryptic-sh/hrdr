//! The records and session state a sub-agent leaves behind.

use super::*;

// ── (e) sub-agent transcript persistence ──────────────────────────────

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

/// A `task` call given a `cwd` below the session stores that folder relative
/// to the session's working directory — through a symlinked session cwd too —
/// and it resolves back to the same folder.
#[tokio::test]
async fn a_task_cwd_below_the_session_is_recorded_relative_to_the_session_cwd() {
    use hrdr_tools::Tool;
    let server = MockServer::start(vec![MockResp::Sse(vec![
        text_chunk("c1", "report"),
        stop_chunk("c1"),
        "[DONE]".to_string(),
    ])])
    .await;
    let root = tempfile::tempdir().unwrap();
    let real = root.path().join("real");
    let sub = real.join("sub");
    let ts_dir = root.path().join("subagents");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::create_dir_all(&ts_dir).unwrap();
    let link = root.path().join("link");
    if !hrdr_test_support::symlink_or_skip(&real, &link) {
        return;
    }
    let live = super::AgentRegistry::new();
    let mut cfg = test_cfg(server.base_url(), &link);
    cfg.read_only = true;
    let runtime = super::new_delegation_runtime(&cfg, &super::ResolvedModel::from_config(&cfg));
    let cell: ChildDirCell = Some(std::sync::Arc::new(std::sync::Mutex::new(Some(
        super::test_child_dir(&ts_dir),
    ))));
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
    // The session opened in the symlinked folder; its stored cwd is the link.
    let ctx = hrdr_tools::ToolContext::new(link.clone());
    tool.execute(
        json!({"prompt": "p", "description": "d", "cwd": "sub"}),
        &ctx,
    )
    .await
    .unwrap();
    let result = await_background(&tool, &ctx).await;
    assert_eq!(result, "report", "the run settled with its report");

    let runs = live.subagent_runs();
    assert_eq!(runs.len(), 1, "the spawn recorded one run: {runs:?}");
    assert_eq!(
        runs[0].cwd.to_string(),
        "sub",
        "the folder is stored relative to the session's cwd: {runs:?}"
    );
    assert_eq!(
        runs[0].resolve_cwd(&link),
        link.join("sub"),
        "and resolves under the session's cwd"
    );
    assert_eq!(
        hrdr_tools::canonicalize_nearest(&runs[0].resolve_cwd(&link)),
        hrdr_tools::canonicalize_nearest(&sub),
        "which is the folder the symlink names"
    );
}

/// Every kept `History` once held a copy of the whole history, one per tool
/// round. A delegated run now leaves none, in its own log or in the host's tap.
#[tokio::test]
async fn a_delegated_run_of_many_rounds_records_no_history_event() {
    use hrdr_tools::Tool;
    let dir = tempfile::tempdir().unwrap();
    let test_file = dir.path().join("data.txt");
    std::fs::write(&test_file, "file content").unwrap();
    let args_json = serde_json::to_string(&json!({"path": test_file.to_string_lossy()})).unwrap();
    let mut responses: Vec<MockResp> = (0..3)
        .map(|round| {
            MockResp::Sse(vec![
                tool_start_chunk("c", &format!("call_{round}"), "read"),
                tool_args_chunk("c", &args_json),
                tool_calls_stop_chunk("c"),
                "[DONE]".to_string(),
            ])
        })
        .collect();
    responses.push(MockResp::Sse(vec![
        text_chunk("c", "the report"),
        stop_chunk("c"),
        "[DONE]".to_string(),
    ]));
    let server = MockServer::start(responses).await;
    let ts_dir = tempfile::tempdir().unwrap();
    let live = super::AgentRegistry::new();
    // A real spawn's config: it is what says the run is delegated.
    let mut cfg = crate::subagent_base_config(&test_cfg(server.base_url(), dir.path()));
    cfg.read_only = true;
    let tool = transcript_tool_on(cfg, ts_dir.path(), live.clone());
    let tapped = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = std::sync::Arc::clone(&tapped);
    live.set_event_tap(Some(std::sync::Arc::new(
        move |_key: u64, event: &crate::StampedEvent| {
            sink.lock().unwrap().push(event.event().clone());
        },
    )));
    let ctx = hrdr_tools::ToolContext::new(dir.path());

    tool.execute(json!({"prompt": "read it"}), &ctx)
        .await
        .unwrap();
    assert_eq!(await_background(&tool, &ctx).await, "the report");

    let tapped = tapped.lock().unwrap();
    assert_eq!(
        tapped
            .iter()
            .filter(|e| matches!(e, AgentEvent::ToolEnd { .. }))
            .count(),
        3,
        "three rounds ran under the tap"
    );
    assert!(
        !tapped
            .iter()
            .any(|e| matches!(e, AgentEvent::History { .. })),
        "the tap saw a History from a delegated run"
    );
    let key = live.with(|entries| entries[0].key);
    let (logged, _) = live.events_since(key, 0).unwrap();
    assert!(
        !logged
            .iter()
            .any(|e| matches!(e, AgentEvent::History { .. })),
        "the run's own log kept a History"
    );
}
