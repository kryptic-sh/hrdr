use super::*;

/// Compaction is "a fresh session plus a summary", so the project instructions
/// it rebuilds into `messages[0]` must be read from disk at that moment. Carrying
/// the launch-time snapshot forward left an `AGENTS.md` edited mid-session
/// invisible to every prompt after the compaction that was supposed to re-seed
/// it.
#[tokio::test]
async fn compaction_rereads_the_project_instructions_from_disk() {
    let server = MockServer::start(vec![MockResp::Sse(vec![
        text_chunk("s1", "Summary of the conversation so far."),
        stop_chunk("s1"),
        "[DONE]".to_string(),
    ])])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let agents = dir.path().join("AGENTS.md");
    std::fs::write(&agents, "# Project\n\nRULE_BEFORE: always use tabs.\n").unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    assert!(
        agent.messages[0]
            .content
            .as_deref()
            .unwrap_or_default()
            .contains("RULE_BEFORE"),
        "control: the launch-time prompt carried the file: {}",
        agent.messages[0].content.as_deref().unwrap_or_default()
    );
    for i in 0..8 {
        Arc::make_mut(&mut agent.messages)
            .push(ChatMessage::user(format!("turn {i} {}", "x".repeat(400))));
        Arc::make_mut(&mut agent.messages).push(ChatMessage::assistant(format!(
            "reply {i} {}",
            "x".repeat(400)
        )));
    }
    // Keep the tail budget out of the way so the pass really summarizes.
    agent.compaction_tail_turns = 1;
    agent.preserve_recent_tokens = 0;

    std::fs::write(&agents, "# Project\n\nRULE_AFTER: always use spaces.\n").unwrap();

    let report = agent
        .compact(crate::CompactionReason::UserRequested, None, &mut |_| {})
        .await
        .expect("the summarizer succeeds");
    // Controls: the pass replaced the history and kept the summary the mock
    // returned, rather than returning early and leaving the old prompt in place.
    assert!(report.shrank());
    assert!(
        agent.messages[1]
            .content
            .as_deref()
            .unwrap_or_default()
            .contains("Summary of the conversation so far."),
        "the summary is at index 1 of the rebuilt history"
    );

    let system = agent.messages.first().expect("a system prompt remains");
    assert_eq!(system.role, Role::System);
    let prompt = system.content.as_deref().unwrap_or_default();
    assert!(
        prompt.contains("RULE_AFTER"),
        "the edited AGENTS.md is in the post-compaction prompt: {prompt}"
    );
    assert!(
        !prompt.contains("RULE_BEFORE"),
        "the launch-time snapshot is gone, not carried forward"
    );
}

/// After a compaction the model's view of its todo list and goal came only
/// from the summary, so it rebuilt the list from memory and the replacing call
/// dropped every open item the summary left out. The continuation message now
/// carries the live lists from the store — here through a shrunk (elided)
/// stage, since every stage installs the same continuation.
#[tokio::test]
async fn a_compaction_carries_the_open_todos_and_the_goal_into_the_continuation() {
    let server = MockServer::start(vec![
        MockResp::HttpErrorBody(
            400,
            json!({
                "error": {
                    "code": "context_length_exceeded",
                    "message": "context_length_exceeded"
                }
            })
            .to_string(),
        ),
        MockResp::Sse(vec![
            text_chunk("s1", "Summary that mentions no todo at all."),
            stop_chunk("s1"),
            "[DONE]".to_string(),
        ]),
    ])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let mut agent = agent_with_history_to_compact(server.base_url(), dir.path());
    // An unknown window starts the ladder at Full, so the overflow above moves
    // it to Elided rather than pre-sizing past it.
    agent.set_context_window(None);
    *agent.todos().lock().unwrap() = vec![
        TodoItem {
            content: "OPEN_TODO_IN_PROGRESS".to_string(),
            id: 41,
            status: "in_progress".to_string(),
            evidence: None,
            waits_on: Some(40),
        },
        TodoItem {
            content: "DONE_TODO".to_string(),
            id: 42,
            status: "completed".to_string(),
            evidence: Some("cargo test: ok".to_string()),
            waits_on: None,
        },
    ];
    *agent.goal().lock().unwrap() = Some(Goal {
        content: "PENDING_GOAL".to_string(),
        status: GoalStatus::Pending,
    });

    let report = agent
        .compact(crate::CompactionReason::ContextOverflow, None, &mut |_| {})
        .await
        .expect("the elided request succeeds");
    assert_eq!(report.stage, crate::ShrinkStage::Elided);

    let continuation = &agent.messages[1];
    assert_eq!(
        continuation.origin,
        MessageOrigin::Summary(crate::CompactionReason::ContextOverflow)
    );
    let text = continuation.content.as_deref().unwrap_or_default();
    let summary_at = text
        .find("Summary that mentions no todo at all.")
        .expect("the summary is carried");
    let lists_at = text.find("<session_lists>").expect("the lists are carried");
    assert!(
        summary_at < lists_at,
        "the lists follow the summary: {text}"
    );
    assert!(
        text.contains("- #41 [in_progress] OPEN_TODO_IN_PROGRESS (waits on #40)\n"),
        "{text}"
    );
    assert!(!text.contains("DONE_TODO"), "{text}");
    assert!(
        text.contains("1 completed or cancelled todo is not shown."),
        "{text}"
    );
    assert!(
        text.contains("\nGoal:\n- [pending] PENDING_GOAL\n"),
        "{text}"
    );
    assert!(text.contains("authoritative"), "{text}");
}

/// The frontend's `/goal pause|resume|clear` writes the shared goal while
/// a turn runs, so a goal cleared while the summary was being written must not
/// come back in the continuation. The request hook clears it as the summarizer
/// call arrives, before the summary is answered, so the order is fixed.
#[tokio::test]
async fn a_goal_cleared_during_the_summary_is_not_carried() {
    let dir = tempfile::tempdir().unwrap();
    let goal: Arc<std::sync::Mutex<Option<Goal>>> = Default::default();
    let cleared = Arc::clone(&goal);
    let server = MockServer::start_with_body_hook(
        vec![MockResp::Sse(vec![
            text_chunk("s1", "Summary of the conversation so far."),
            stop_chunk("s1"),
            "[DONE]".to_string(),
        ])],
        move |_, _| *cleared.lock().unwrap() = None,
    )
    .await;
    let mut agent = agent_with_history_to_compact(server.base_url(), dir.path());
    agent.ctx.goal = Arc::clone(&goal);
    *goal.lock().unwrap() = Some(Goal::new("CLEARED_GOAL".to_string()));
    agent
        .compact(crate::CompactionReason::UserRequested, None, &mut |_| {})
        .await
        .expect("the summarizer succeeds");
    assert!(goal.lock().unwrap().is_none(), "control: the hook ran");
    let text = agent.messages[1].content.as_deref().unwrap_or_default();
    assert!(!text.contains("CLEARED_GOAL"), "{text}");
    assert!(!text.contains("<session_lists>"), "{text}");
}

/// With nothing open and no goal set, the continuation is the framing and the
/// summary alone — no empty lists section.
#[tokio::test]
async fn a_compaction_with_no_open_todos_or_goals_carries_no_lists_section() {
    let server = MockServer::start(vec![MockResp::Sse(vec![
        text_chunk("s1", "Summary of the conversation so far."),
        stop_chunk("s1"),
        "[DONE]".to_string(),
    ])])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let mut agent = agent_with_history_to_compact(server.base_url(), dir.path());

    let report = agent
        .compact(crate::CompactionReason::UserRequested, None, &mut |_| {})
        .await
        .expect("the summarizer succeeds");
    assert!(report.shrank());
    let text = agent.messages[1].content.as_deref().unwrap_or_default();
    assert!(
        text.ends_with("Summary of the conversation so far."),
        "the summary ends the continuation: {text}"
    );
    assert!(!text.contains("<session_lists>"), "{text}");
}

/// A delegated sub-agent inherits its parent's memory roots while its own cwd is
/// narrower (`delegation/task_tool.rs`). Compaction rebuilds the prompt like a fresh
/// session, and must keep those explicit roots: re-deriving them from the narrow
/// cwd would move the sub-agent's project memory, dropping notes it already saved
/// from the index and sending later saves to a scope the parent never reads.
#[tokio::test]
async fn compaction_keeps_explicitly_set_memory_roots() {
    let server = MockServer::start(vec![MockResp::Sse(vec![
        text_chunk("s1", "Summary of the conversation so far."),
        stop_chunk("s1"),
        "[DONE]".to_string(),
    ])])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let narrow = dir.path().join("crates").join("foo");
    std::fs::create_dir_all(&narrow).unwrap();
    let proj = dir.path().join("inherited-project");
    let glob = dir.path().join("inherited-global");
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::create_dir_all(&glob).unwrap();
    std::fs::write(proj.join("MEMORY.md"), "- INHERITED_MEMORY_FACT\n").unwrap();

    let mut cfg = test_cfg(server.base_url(), &narrow);
    cfg.memory = true;
    cfg.memory_roots = Some((proj.clone(), glob.clone()));
    let mut agent = Agent::new(cfg).unwrap();
    assert_eq!(
        agent.ctx.memory_project.as_deref(),
        Some(proj.as_path()),
        "control: construction honours the explicit roots"
    );

    for i in 0..8 {
        Arc::make_mut(&mut agent.messages)
            .push(ChatMessage::user(format!("turn {i} {}", "x".repeat(400))));
        Arc::make_mut(&mut agent.messages).push(ChatMessage::assistant(format!(
            "reply {i} {}",
            "x".repeat(400)
        )));
    }
    agent.compaction_tail_turns = 1;
    agent.preserve_recent_tokens = 0;

    agent
        .compact(crate::CompactionReason::UserRequested, None, &mut |_| {})
        .await
        .expect("the summarizer succeeds");

    assert_eq!(
        agent.ctx.memory_project.as_deref(),
        Some(proj.as_path()),
        "compaction must not re-derive the project root from the narrow cwd"
    );
    assert_eq!(
        agent.ctx.memory_global.as_deref(),
        Some(glob.as_path()),
        "and the global root moves with it"
    );
    let prompt = agent.messages[0]
        .content
        .as_deref()
        .unwrap_or_default()
        .to_string();
    assert!(
        prompt.contains("INHERITED_MEMORY_FACT"),
        "the inherited project memory is still in the rebuilt prompt: {prompt}"
    );
}

/// A session is told once that its `AGENTS.md` is too large to inject. Compaction
/// re-gathers the docs, and it runs repeatedly on one session — it must not
/// re-raise a warning the user has already read.
#[tokio::test]
async fn compaction_does_not_repeat_an_oversized_agents_md_notice() {
    let server = MockServer::start(vec![MockResp::Sse(vec![
        text_chunk("s1", "Summary of the conversation so far."),
        stop_chunk("s1"),
        "[DONE]".to_string(),
    ])])
    .await;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("AGENTS.md"), "x".repeat(140 * 1024)).unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    let first = agent.take_pending_notices();
    assert!(
        first.iter().any(|n| n.contains("AGENTS.md")),
        "control: launching with an over-cap file says so once: {first:?}"
    );

    for i in 0..8 {
        Arc::make_mut(&mut agent.messages)
            .push(ChatMessage::user(format!("turn {i} {}", "x".repeat(400))));
        Arc::make_mut(&mut agent.messages).push(ChatMessage::assistant(format!(
            "reply {i} {}",
            "x".repeat(400)
        )));
    }
    agent.compaction_tail_turns = 1;
    agent.preserve_recent_tokens = 0;
    let report = agent
        .compact(crate::CompactionReason::UserRequested, None, &mut |_| {})
        .await
        .expect("the summarizer succeeds");
    assert!(
        report.shrank(),
        "control: compaction really rebuilt the history"
    );
    let repeated = agent.take_pending_notices();
    assert!(
        !repeated.iter().any(|n| n.contains("AGENTS.md")),
        "compaction must not re-raise a notice already shown: {repeated:?}"
    );
}

/// The other half of the skip notice: an `AGENTS.md` that was fine at launch and
/// crossed the cap mid-session has never been announced, and compaction is the
/// boundary that would otherwise drop its instructions silently.
#[tokio::test]
async fn compaction_announces_a_file_that_crossed_the_cap_mid_session() {
    let server = MockServer::start(vec![MockResp::Sse(vec![
        text_chunk("s1", "Summary of the conversation so far."),
        stop_chunk("s1"),
        "[DONE]".to_string(),
    ])])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let agents = dir.path().join("AGENTS.md");
    std::fs::write(&agents, "keep it short").unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    assert!(
        !agent
            .take_pending_notices()
            .iter()
            .any(|n| n.contains("AGENTS.md")),
        "control: the launch file fits and says nothing"
    );

    for i in 0..8 {
        Arc::make_mut(&mut agent.messages)
            .push(ChatMessage::user(format!("turn {i} {}", "x".repeat(400))));
        Arc::make_mut(&mut agent.messages).push(ChatMessage::assistant(format!(
            "reply {i} {}",
            "x".repeat(400)
        )));
    }
    agent.compaction_tail_turns = 1;
    agent.preserve_recent_tokens = 0;
    std::fs::write(&agents, "x".repeat(140 * 1024)).unwrap();

    let report = agent
        .compact(crate::CompactionReason::UserRequested, None, &mut |_| {})
        .await
        .expect("the summarizer succeeds");
    assert!(
        report.shrank(),
        "control: compaction really rebuilt the history"
    );
    let notices = agent.take_pending_notices();
    assert!(
        notices.iter().any(|n| n.contains("AGENTS.md")),
        "a file that crossed the cap before this compaction is announced: {notices:?}"
    );
}

/// Minimal stdio MCP server for the notice-repeat test: initializes, lists no
/// tools, and stays up for the session.
const MCP_STUB: &str = r#"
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
        r = {"jsonrpc": "2.0", "id": i, "result": {"tools": []}}
    elif i is None:
        continue
    else:
        r = {"jsonrpc": "2.0", "id": i, "error": {"code": -32601, "message": "not found"}}
    sys.stdout.write(json.dumps(r) + "\n")
    sys.stdout.flush()
"#;

/// The over-size `AGENTS.md` notice is shown once across an MCP server that
/// connects (which rebuilds the prompt), the first turn (which shows the
/// notice), and a resume (which rebuilds the prompt again). The announced set
/// remembers what was shown after the queue has been drained.
#[tokio::test]
async fn a_doc_notice_is_not_repeated_after_mcp_connect_a_turn_and_a_resume() {
    let Some(py) = hrdr_test_support::probe_python() else {
        return;
    };
    let server = MockServer::start(vec![
        MockResp::Sse(vec![
            text_chunk("c1", "ok"),
            stop_chunk("c1"),
            "[DONE]".to_string(),
        ]),
        MockResp::Sse(vec![
            text_chunk("c2", "ok"),
            stop_chunk("c2"),
            "[DONE]".to_string(),
        ]),
    ])
    .await;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("AGENTS.md"), "x".repeat(140 * 1024)).unwrap();
    let script = dir.path().join("mcp_stub.py");
    std::fs::write(&script, MCP_STUB).unwrap();
    let mut cfg = test_cfg(server.base_url(), dir.path());
    cfg.mcp.push(crate::McpServerConfig {
        name: "stub".to_string(),
        command: Some(py.to_string()),
        args: vec!["-u".to_string(), script.display().to_string()],
        env: std::collections::HashMap::new(),
        url: None,
        transport: None,
        headers: std::collections::HashMap::new(),
        disabled: false,
    });
    let mut agent = Agent::new(cfg).unwrap();

    let mcp_notices = agent.connect_mcp().await;
    assert!(
        mcp_notices
            .iter()
            .any(|n| n.contains("MCP 'stub': connected")),
        "control: the MCP server really connects: {mcp_notices:?}"
    );

    let mut first = Vec::new();
    agent
        .run_input("first turn", |ev| {
            if let AgentEvent::Notice(n) = ev.into_event() {
                first.push(n);
            }
        })
        .await
        .unwrap();
    assert_eq!(
        first.iter().filter(|n| n.contains("AGENTS.md")).count(),
        1,
        "the over-size notice is shown on the first turn: {first:?}"
    );

    agent.set_messages(vec![
        ChatMessage::system("sys"),
        ChatMessage::user("earlier question"),
        ChatMessage::assistant("earlier reply"),
    ]);
    let mut resumed = Vec::new();
    agent
        .run_input("after resume", |ev| {
            if let AgentEvent::Notice(n) = ev.into_event() {
                resumed.push(n);
            }
        })
        .await
        .unwrap();
    assert_eq!(
        resumed.iter().filter(|n| n.contains("AGENTS.md")).count(),
        0,
        "a resume must not repeat the notice: {resumed:?}"
    );
}

// ── compaction refreshes OAuth before its first request ───────────────

/// REGRESSION: a resumed ChatGPT OAuth session can compact before any
/// normal turn reaches `connect_stream`. The summarizer's first request
/// must receive the stored bearer and account header itself rather than
/// inheriting an unauthenticated client and failing 401.
#[tokio::test]
async fn first_compaction_request_injects_chatgpt_oauth() {
    let headers = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let seen = headers.clone();
    let server = MockServer::start_with_headers_hook(
        vec![
            MockResp::HttpErrorBody(
                400,
                json!({"error": {"message": "Unsupported parameter: max_output_tokens"}})
                    .to_string(),
            ),
            MockResp::Sse(vec![
                text_chunk("s1", "Summary of the conversation so far."),
                stop_chunk("s1"),
                "[DONE]".to_string(),
            ]),
        ],
        move |_, request_headers| {
            seen.lock().unwrap().push(request_headers.to_string());
        },
    )
    .await;

    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    let oauth_resolved = super::resolve(
        &"openai://gpt-5.5".parse().unwrap(),
        &AgentConfig {
            base_url: server.base_url(),
            model: "openai://gpt-5.5".parse().unwrap(),
            cwd: dir.path().to_path_buf(),
            subagents: false,
            memory: false,
            ..Default::default()
        },
        None,
    )
    .unwrap();
    agent.resolved = super::resolve::oauth_derived_with(oauth_resolved, true);
    assert!(agent.resolved.is_codex_oauth());
    assert!(
        !agent.client.has_api_key(),
        "precondition: no bearer on client"
    );
    for i in 0..8 {
        Arc::make_mut(&mut agent.messages).push(ChatMessage::user(format!("turn {i}")));
        Arc::make_mut(&mut agent.messages).push(ChatMessage::assistant(format!("reply {i}")));
    }

    crate::oauth::with_test_oauth_access(
        "test-oauth-bearer".to_string(),
        Some("acct-test".to_string()),
        agent.compact(crate::CompactionReason::UserRequested, None, &mut |_| {}),
    )
    .await
    .expect("compaction succeeds with injected OAuth");

    let headers = headers.lock().unwrap();
    assert_eq!(headers.len(), 2, "capped request plus uncapped fallback");
    for request_headers in headers.iter() {
        let normalized = request_headers.to_ascii_lowercase();
        assert!(
            normalized.contains("authorization: bearer test-oauth-bearer\r\n"),
            "summarizer request must carry the fresh bearer: {request_headers}"
        );
        assert!(
            normalized.contains("chatgpt-account-id: acct-test\r\n"),
            "summarizer request must carry the account routing header: {request_headers}"
        );
    }
}

/// REGRESSION: a note saved *during* a session must survive compaction.
///
/// The agent's own `memory_write` call is visible to it only as a tool
/// exchange in the history — and compaction is precisely the moment that
/// exchange is summarized away. The system prompt used to be cloned
/// forward verbatim, so the note ended up on disk, absent from the index,
/// and gone from the conversation: saved and then invisible. This drives
/// the real `compact()` end to end through the summarization call.
#[tokio::test]
async fn compaction_carries_a_note_saved_this_session_into_the_prompt() {
    let server = MockServer::start(vec![MockResp::Sse(vec![
        text_chunk("s1", "Summary of the conversation so far."),
        stop_chunk("s1"),
        "[DONE]".to_string(),
    ])])
    .await;

    let dir = tempfile::tempdir().unwrap();
    // The paths compaction's refresh re-resolves must be the ones the note is
    // written to, so the base override goes on the config rather than the
    // resolved roots: `refresh_system` re-derives them from cwd + override.
    let base = dir.path().join("memory-base");
    let roots = crate::memory_dirs(dir.path(), Some(&base)).expect("a memory base");
    let (proj, glob) = (roots.project, roots.global);
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::create_dir_all(&glob).unwrap();

    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    // `test_cfg` disables memory for isolation; this test is about it.
    agent.memory_enabled = true;
    agent.memory_dir = Some(base);
    agent.ctx.memory_project = Some(proj.clone());
    agent.ctx.memory_global = Some(glob.clone());
    for i in 0..8 {
        Arc::make_mut(&mut agent.messages).push(ChatMessage::user(format!("turn {i}")));
        Arc::make_mut(&mut agent.messages).push(ChatMessage::assistant(format!("reply {i}")));
    }
    assert!(
        !agent.messages[0]
            .content
            .as_deref()
            .unwrap_or_default()
            .contains("SAVED_MID_SESSION"),
        "precondition: the note is not in the prompt yet"
    );

    // The agent saves a note, the way `memory_write` writes one.
    std::fs::write(
        proj.join("MEMORY.md"),
        "- [Pin](pin.md) — SAVED_MID_SESSION\n",
    )
    .unwrap();

    agent
        .compact(crate::CompactionReason::UserRequested, None, &mut |_| {})
        .await
        .expect("compaction succeeds");

    assert!(
        agent.messages[0]
            .content
            .as_deref()
            .unwrap_or_default()
            .contains("SAVED_MID_SESSION"),
        "the post-compaction prompt must carry the note saved this session"
    );
}

/// The compaction request IS an ordinary turn, so the provider's prefix
/// cache still matches it.
///
/// This is the whole economic case for compacting in place, and a cache
/// hit is not unit-testable — it needs a real provider and two
/// sequential requests. What IS testable is the property that causes
/// one: same system prompt, same `tools[]`, and a messages array that
/// extends the previous request's rather than replacing it. This goes
/// red the moment anyone reintroduces a separate summarizer prompt or
/// strips the tools, which is the regression that would silently put
/// the old full-rate upload back.
#[tokio::test]
async fn the_compaction_request_keeps_the_live_prefix_byte_for_byte() {
    let bodies: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = bodies.clone();
    let server = MockServer::start_with_body_hook(
        vec![
            MockResp::Sse(vec![
                text_chunk("s1", "done"),
                stop_chunk("s1"),
                "[DONE]".to_string(),
            ]),
            MockResp::Sse(vec![
                text_chunk("s2", "A summary."),
                stop_chunk("s2"),
                "[DONE]".to_string(),
            ]),
        ],
        move |_idx, body| seen.lock().unwrap().push(body.to_string()),
    )
    .await;

    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    // A session that actually caps its output, so the parameter check
    // below compares two real values rather than two absent ones.
    agent.client.set_params(hrdr_llm::RequestParams {
        max_tokens: Some(4_096),
        ..Default::default()
    });
    for i in 0..8 {
        Arc::make_mut(&mut agent.messages).push(ChatMessage::user(format!("turn {i}")));
        Arc::make_mut(&mut agent.messages).push(ChatMessage::assistant(format!("reply {i}")));
    }
    agent.run_input("do the thing", |_| {}).await.unwrap();
    agent
        .compact(crate::CompactionReason::UserRequested, None, &mut |_| {})
        .await
        .expect("compaction succeeds");

    let bodies = bodies.lock().unwrap();
    assert_eq!(bodies.len(), 2, "one normal turn, then one compaction");
    let turn: serde_json::Value = serde_json::from_str(&bodies[0]).unwrap();
    let compaction: serde_json::Value = serde_json::from_str(&bodies[1]).unwrap();

    assert!(
        turn["tools"].as_array().is_some_and(|t| !t.is_empty()),
        "precondition: the normal turn advertises tools"
    );
    assert_eq!(
        compaction["tools"], turn["tools"],
        "the compaction request carries the session's own tools[]"
    );

    // Request PARAMETERS have to match too, not just the prompt. On the
    // manual thinking dialect `thinking.budget_tokens` is derived from
    // `max_tokens`, so a compaction-only output cap rewrites the
    // thinking block — and Anthropic documents a changed thinking config
    // as always invalidating message blocks. Compaction therefore
    // overrides nothing.
    assert!(
        turn["max_tokens"].is_number(),
        "precondition: the normal turn sends a cap: {turn}"
    );
    assert_eq!(
        compaction["max_tokens"], turn["max_tokens"],
        "the compaction request must not cap output differently"
    );

    let turn_msgs = turn["messages"].as_array().unwrap();
    let compaction_msgs = compaction["messages"].as_array().unwrap();
    assert_eq!(
        compaction_msgs[0], turn_msgs[0],
        "the session's own system prompt, not a summarizer one"
    );
    // The turn's whole request is a PREFIX of the compaction request:
    // the cache matches up to where they diverge, so anything short of
    // this is paid for at full rate.
    assert!(
        compaction_msgs.len() > turn_msgs.len(),
        "compaction extends the history, it does not replace it"
    );
    assert_eq!(
        &compaction_msgs[..turn_msgs.len()],
        &turn_msgs[..],
        "the compaction request must extend the previous request byte for byte"
    );
    // …and what it adds is the instruction, and nothing else.
    let added = &compaction_msgs[turn_msgs.len()..];
    let (last, appended) = added.split_last().unwrap();
    assert_eq!(
        appended.len(),
        1,
        "only the assistant's reply and the instruction were added: {added:?}"
    );
    assert_eq!(appended[0]["role"], "assistant");
    assert_eq!(last["role"], "user");
    assert!(
        last["content"]
            .as_str()
            .unwrap()
            .contains("Summarize the conversation so far"),
        "the appended message is the compaction instruction: {last}"
    );

    // The instruction exists only in the request — a fake user turn
    // asking for a summary must never end up in the session.
    assert!(
        !agent.messages.iter().any(|m| m
            .content
            .as_deref()
            .unwrap_or_default()
            .contains("Summarize the conversation so far")),
        "the appended instruction must not survive into the rebuilt history"
    );
}

/// Manual compaction uses the session client's native request path rather than
/// constructing an OpenAI-shaped summarizer request beside it.
#[tokio::test]
async fn manual_compaction_uses_each_backends_ordinary_native_request_shape() {
    for backend in [
        hrdr_llm::Backend::OpenAi,
        hrdr_llm::Backend::Anthropic,
        hrdr_llm::Backend::Responses,
    ] {
        let bodies = Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured = bodies.clone();
        let server = MockServer::start_with_body_hook(
            vec![native_summary_response(backend)],
            move |_, body| {
                captured
                    .lock()
                    .unwrap()
                    .push(serde_json::from_str::<serde_json::Value>(body).unwrap());
            },
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
        agent.client.set_backend_for_test(backend);
        agent.client.model = "claude-3-haiku".to_string();
        agent.set_temperature(Some(0.7));
        agent
            .client
            .set_prompt_cache_key(Some("session-key".into()));
        agent.client.set_params(hrdr_llm::RequestParams {
            max_tokens: Some(1_234),
            top_p: Some(0.8),
            ..Default::default()
        });
        agent.compaction_tail_turns = 1;
        agent.preserve_recent_tokens = 0;
        for i in 0..8 {
            Arc::make_mut(&mut agent.messages)
                .push(ChatMessage::user(format!("native-history-user-{i}")));
            Arc::make_mut(&mut agent.messages).push(ChatMessage::assistant(format!(
                "native-history-assistant-{i}"
            )));
        }
        let system = agent.messages[0].content.clone().unwrap();
        let tool_names: Vec<String> = agent
            .tools
            .defs()
            .into_iter()
            .map(|tool| tool.function.name)
            .collect();

        let report = agent
            .compact(crate::CompactionReason::UserRequested, None, &mut |_| {})
            .await
            .unwrap_or_else(|error| panic!("{backend:?} compaction failed: {error:#}"));
        assert!(report.shrank(), "{backend:?} must replace old history");

        let bodies = bodies.lock().unwrap();
        assert_eq!(bodies.len(), 1, "{backend:?} issued one request");
        let body = &bodies[0];
        let encoded = body.to_string();
        assert!(
            encoded.contains("native-history-user-0")
                && encoded.contains("native-history-assistant-7"),
            "{backend:?} retained the live history: {body}"
        );
        assert!(
            encoded.contains("Summarize the conversation so far"),
            "{backend:?} appended the compaction instruction: {body}"
        );
        assert!(
            body["tools"]
                .as_array()
                .is_some_and(|tools| !tools.is_empty())
                || body["input"].as_array().is_some_and(|input| {
                    input.iter().any(|item| item["type"] == "additional_tools")
                }),
            "{backend:?} retained the session tools: {body}"
        );
        assert!(
            tool_names.iter().all(|name| encoded.contains(name)),
            "{backend:?} retained every session tool: {body}"
        );
        assert!(
            (body["temperature"].as_f64().unwrap() - 0.7).abs() < 1e-6,
            "{backend:?} retained temperature: {body}"
        );
        assert!(
            (body["top_p"].as_f64().unwrap() - 0.8).abs() < 1e-6,
            "{backend:?} retained top_p: {body}"
        );
        assert_eq!(body["stream"], true);

        match backend {
            hrdr_llm::Backend::OpenAi => {
                assert!(body["messages"].is_array(), "OpenAI uses messages: {body}");
                assert_eq!(body["messages"][0]["role"], "system");
                assert_eq!(body["messages"][0]["content"], system);
                assert!(body.get("input").is_none());
                assert!(body.get("instructions").is_none());
                assert_eq!(body["max_tokens"], 1_234);
                assert_eq!(body["tools"][0]["type"], "function");
                assert!(body["tools"][0]["function"]["parameters"].is_object());
            }
            hrdr_llm::Backend::Anthropic => {
                assert!(body["system"].is_array(), "Anthropic hoists system: {body}");
                let sent_system: String = body["system"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(|block| block["text"].as_str())
                    .collect();
                assert_eq!(sent_system, system);
                assert!(body["messages"].as_array().is_some_and(|messages| {
                    messages.iter().all(|message| message["role"] != "system")
                }));
                assert_eq!(body["max_tokens"], 1_234);
                assert!(body["tools"][0]["name"].is_string());
                assert!(body["tools"][0]["input_schema"].is_object());
                assert!(
                    body.get("prompt_cache_key").is_none(),
                    "Anthropic must never receive OpenAI's prompt_cache_key: {body}"
                );
                assert!(body.get("stream_options").is_none());
            }
            hrdr_llm::Backend::Responses => {
                assert!(
                    body["instructions"].is_string(),
                    "Codex hoists system: {body}"
                );
                assert_eq!(body["instructions"], system);
                assert!(
                    body["input"].is_array(),
                    "Codex uses Responses input: {body}"
                );
                assert!(body.get("messages").is_none());
                assert_eq!(body["max_output_tokens"], 1_234);
                assert_eq!(body["prompt_cache_key"], "session-key");
                assert_eq!(body["store"], false);
            }
        }
    }
}

/// Compaction reports its own cache saving.
///
/// A cache hit cannot be asserted in a unit test, so the mechanism
/// reports on itself in normal use instead: every compaction puts its
/// cache-read fraction in the transcript. A run where that stays near
/// zero says compacting against the live prefix stopped working — on the
/// first compaction, rather than at the end of a billing period.
///
/// The figures describe the summarization request only. The turn AFTER a
/// compaction starts cold whatever this says, because compaction
/// rewrites the history and refreshes the system prompt.
#[tokio::test]
async fn a_compaction_reports_what_the_prompt_cache_saved() {
    let summarize = |cached: Option<u32>| {
        let mut usage = serde_json::json!({
            "prompt_tokens": 1_000,
            "completion_tokens": 40,
        });
        if let Some(cached) = cached {
            usage["prompt_tokens_details"] = serde_json::json!({
                "cached_tokens": cached
            });
        }
        MockResp::Sse(vec![
            text_chunk("s1", "A summary."),
            stop_chunk("s1"),
            serde_json::to_string(&serde_json::json!({
                "id": "s1", "choices": [], "usage": usage
            }))
            .unwrap(),
            "[DONE]".to_string(),
        ])
    };

    let compact_once = async |resp: MockResp| {
        let server = MockServer::start(vec![resp]).await;
        let dir = tempfile::tempdir().unwrap();
        let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
        for i in 0..8 {
            Arc::make_mut(&mut agent.messages).push(ChatMessage::user(format!("turn {i}")));
            Arc::make_mut(&mut agent.messages).push(ChatMessage::assistant(format!("reply {i}")));
        }
        agent
            .compact(crate::CompactionReason::ContextFilling, None, &mut |_| {})
            .await
            .expect("compaction succeeds")
    };

    let report = compact_once(summarize(Some(900))).await;
    assert_eq!(report.prompt_tokens, 1_000);
    assert_eq!(report.cached_prompt_tokens, Some(900));
    assert_eq!(report.output_tokens, 40);
    let notice = report.notice();
    assert!(
        notice.starts_with("context was filling up — compacted"),
        "{notice}"
    );
    assert!(notice.contains("90% from cache"), "{notice}");
    assert!(notice.contains("40 output"), "{notice}");
    // Scoped to the summarization request. Unqualified, those figures
    // read as a claim about the session — and the turn after this one
    // starts cold, because compaction rewrites the history and
    // refreshes the system prompt.
    assert!(
        notice.contains("summary call: 1000 prompt tokens, 90% from cache, 40 output"),
        "the figures must be scoped to the call they describe: {notice}"
    );

    // A provider that reports no cache figure at all must not be
    // rendered as one reporting zero: absent and zero mean opposite
    // things, and one of them reads as "the change failed".
    let report = compact_once(summarize(None)).await;
    assert_eq!(report.cached_prompt_tokens, None);
    let notice = report.notice();
    assert!(notice.contains("cache not reported"), "{notice}");
    assert!(!notice.contains("0% from cache"), "{notice}");
}

/// A compaction's model calls are accounted like any other call.
///
/// They were not. `plain_completion_inner` called `account_usage` — so
/// the money reached `cost_total` — and then emitted nothing, and
/// `AgentUsage` only ever counts what it is handed as an event. So every
/// compaction's tokens were missing from the counters `/cost` and
/// `/status` read, and a summarization request carries the whole
/// history: the gap was made of a session's LARGEST calls, and grew
/// with each one.
///
/// One event per attempt, not one per compaction — a tool-call retry is
/// a billed call too.
#[tokio::test]
async fn a_compaction_reports_its_own_model_calls() {
    let summary = |id: &str, text: &str, prompt: u32| {
        MockResp::Sse(vec![
            text_chunk(id, text),
            stop_chunk(id),
            serde_json::to_string(&serde_json::json!({
                "id": id, "choices": [], "usage": {
                    "prompt_tokens": prompt,
                    "completion_tokens": 25,
                    "prompt_tokens_details": {"cached_tokens": prompt / 2},
                }
            }))
            .unwrap(),
            "[DONE]".to_string(),
        ])
    };
    // A refused tool call, then the summary: two billed calls, and the
    // counters must see both.
    let server = MockServer::start(vec![
        MockResp::Sse(vec![
            tool_start_chunk("s1", "call-1", "read"),
            tool_args_chunk("s1", r#"{"path":"README.md"}"#),
            tool_calls_stop_chunk("s1"),
            serde_json::to_string(&serde_json::json!({
                "id": "s1", "choices": [], "usage": {
                    "prompt_tokens": 1_000, "completion_tokens": 25,
                    "prompt_tokens_details": {"cached_tokens": 500},
                }
            }))
            .unwrap(),
            "[DONE]".to_string(),
        ]),
        summary("s2", "A summary.", 1_000),
    ])
    .await;

    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    for i in 0..8 {
        Arc::make_mut(&mut agent.messages).push(ChatMessage::user(format!("turn {i}")));
        Arc::make_mut(&mut agent.messages).push(ChatMessage::assistant(format!("reply {i}")));
    }

    let mut events: Vec<AgentEvent> = Vec::new();
    let report = agent
        .compact(crate::CompactionReason::UserRequested, None, &mut |ev| {
            events.push(ev)
        })
        .await
        .expect("compaction succeeds");

    let usage: Vec<&AgentEvent> = events
        .iter()
        .filter(|e| matches!(e, AgentEvent::Usage { .. }))
        .collect();
    assert_eq!(
        usage.len(),
        2,
        "one Usage per attempt, refused tool call included: {events:?}"
    );
    // Nothing else escapes: the summary's text is not the user's to
    // read, and compaction stays silent about it.
    assert_eq!(
        events.len(),
        usage.len(),
        "compaction emits accounting and nothing else: {events:?}"
    );

    // The counters an agent keeps for itself see both calls, with the
    // cache halves intact.
    let mut counters = crate::AgentUsage::default();
    for ev in &events {
        counters.record_event(ev);
    }
    assert_eq!(counters.tokens_in, 2_000);
    assert_eq!(counters.tokens_out, 50);
    assert_eq!(counters.cache_hit_rate(), Some(0.5));

    // …and the report still describes only the attempt that produced
    // the summary, which is a different question from what was spent.
    assert_eq!(report.prompt_tokens, 1_000);
    assert_eq!(report.output_tokens, 25);
    // It DOES carry what it took, though — the refused tool call is why
    // the winning attempt found a warm cache, and the notice has to be
    // able to say so.
    assert_eq!(report.attempts, 2);
    assert_eq!(report.stage, crate::ShrinkStage::Full);
    assert!(
        report.notice().contains("2 attempts"),
        "{}",
        report.notice()
    );
}
