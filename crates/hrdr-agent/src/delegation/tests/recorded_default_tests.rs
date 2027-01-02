use super::super::*;

/// A `task` tool whose agent runs on `model`, built the way the agent builds
/// one — no defaults invented here that production would not use.
fn task_tool(model: &str) -> SubagentTool {
    let base = crate::config::AgentConfig {
        model: model.parse().expect("a model ref"),
        ..Default::default()
    };
    let runtime = crate::new_delegation_runtime(&base, &crate::ResolvedModel::from_config(&base));
    SubagentTool::new(
        base,
        runtime,
        Vec::new(),
        Arc::new(std::sync::Mutex::new(Vec::new())),
        Arc::new(std::sync::Mutex::new(0.0f64)),
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
        None,
        None,
        AgentRegistry::new(),
    )
}

/// A `task` call that names neither `cwd` nor `model` records both — the
/// directory it ran in and the model it resolved to.
///
/// The reason it is recorded rather than resolved at display time: a session
/// file read back next year must say which model actually answered, not which
/// model that profile name happens to mean by then.
#[test]
fn a_task_call_records_the_cwd_and_model_it_resolved() {
    let dir = tempfile::tempdir().unwrap();
    let tool = task_tool("openai://gpt-main");
    let ctx = hrdr_tools::ToolContext::new(dir.path().to_path_buf());

    let recorded = hrdr_tools::Tool::recorded_args(
        &tool,
        &serde_json::json!({"prompt": "do the thing"}),
        &ctx,
    );

    assert_eq!(
        recorded.get("cwd").and_then(|v| v.as_str()),
        Some(dir.path().display().to_string().as_str()),
        "the directory the sub-agent actually ran in: {recorded}"
    );
    assert_eq!(
        recorded.get("model").and_then(|v| v.as_str()),
        Some("openai://gpt-main"),
        "the model the chain actually resolved to: {recorded}"
    );
    assert_eq!(
        recorded.get("prompt").and_then(|v| v.as_str()),
        Some("do the thing"),
        "and what the caller did pass is untouched"
    );
}

/// A value the caller gave is recorded as given — this freezes defaults, it
/// does not overwrite arguments.
#[test]
fn a_given_cwd_and_model_are_recorded_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let tool = task_tool("openai://gpt-main");
    let ctx = hrdr_tools::ToolContext::new(dir.path().to_path_buf());

    let recorded = hrdr_tools::Tool::recorded_args(
        &tool,
        &serde_json::json!({"prompt": "x", "cwd": "vendor/dep", "model": "local://tiny"}),
        &ctx,
    );
    assert_eq!(recorded.get("cwd").unwrap(), "vendor/dep");
    assert_eq!(recorded.get("model").unwrap(), "local://tiny");
}

pub(super) fn register_bg_subagent(
    live: &AgentRegistry,
    ctx: &hrdr_tools::ToolContext,
    handles: &BgHandles,
    bg_id: u64,
    label: &str,
    running: bool,
    delivered: bool,
) -> u64 {
    let key = live.next_id();
    let agent = Agent::new(AgentConfig::default()).unwrap();
    let linger = (!running).then(|| Arc::new(tokio::sync::Notify::new()));
    live.register(crate::AgentEntry {
        key,
        bg_id: Some(bg_id),
        tool_id: None,
        label: label.to_string(),
        profile: None,
        model: "test-model".to_string(),
        provider: None,
        base_url: String::new(),
        effort: None,
        auto_compact: true,
        compaction_reserved: 0,
        auto_compact_at: None,
        sandbox: hrdr_tools::SandboxMode::None,
        todos: Default::default(),
        goal: Default::default(),
        background_tasks: Default::default(),
        usage: crate::AgentUsage::default(),
        events: crate::event_log(),
        stamp: std::sync::Arc::new(crate::StampSource::new()),
        chatgpt_plan: false,
        reasoning_open: false,
        pending_notices: Vec::new(),
        turn: crate::TurnStats::default(),
        agent: Some(AgentHandle::new(agent)),
        mailbox: crate::Mailbox::new(),
        running,
        compacting: false,
        done: !running,
        delivered,
        pinned: false,
        transcript: None,
        transcript_dir: None,
        transcript_stem: None,
        restored: None,
        retention: crate::Retention {
            finished_at: (!running).then(std::time::SystemTime::now),
            cancelled: false,
            linger,
            armed_window: (!running).then(|| live.retention_window()),
        },
        peer_access: false,
    });
    ctx.background_tasks
        .lock()
        .unwrap()
        .push(hrdr_tools::BackgroundTask {
            id: bg_id,
            tool_id: None,
            kind: hrdr_tools::BackgroundKind::Task,
            label: label.to_string(),
            log: String::new(),
            done: !running,
            result: (!running).then(|| format!("result for #{bg_id}")),
            delivered,
            cancelled: false,
            finished_at: (!running).then(std::time::SystemTime::now),
            ..Default::default()
        });
    let handle = tokio::spawn(std::future::pending::<()>());
    handles.lock().unwrap().push((bg_id, handle));
    key
}

#[tokio::test]
async fn task_release_drops_a_settled_run_and_message_reports_it_gone() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = hrdr_tools::ToolContext::new(dir.path().to_path_buf());
    let live = AgentRegistry::new();
    let handles = bg_handles();
    let key = register_bg_subagent(&live, &ctx, &handles, 42, "explorer", false, true);

    let release = TaskReleaseTool {
        bg_handles: Arc::clone(&handles),
        live: live.clone(),
    };
    let out = hrdr_tools::Tool::execute(&release, serde_json::json!({ "id": 42 }), &ctx)
        .await
        .expect("settled delivered run releases cleanly");
    assert!(
        out.contains("Released") && out.contains("#42") && out.contains("transcript on disk"),
        "result names what was released and what remains: {out}"
    );
    assert_eq!(live.key_for_bg(42), None, "registry entry was dropped");
    assert!(live.handle(key).is_none(), "live Agent handle is gone");
    assert!(
        ctx.background_tasks.lock().unwrap().is_empty(),
        "BackgroundTask row was removed"
    );
    assert!(
        handles.lock().unwrap().is_empty(),
        "lingering worker handle was removed and aborted"
    );

    let steer = crate::session_tools::SessionMessageTool {
        live: live.clone(),
        caller: crate::session_tools::CallerRole::Main,
        max_attachment_bytes: None,
    };
    let err = hrdr_tools::Tool::execute(
        &steer,
        serde_json::json!({ "target": "task#42", "message": "follow up" }),
        &ctx,
    )
    .await
    .expect_err("steering a released id fails");
    assert!(
        err.to_string().contains("no background task #42"),
        "session_message reports the released id as gone: {err}"
    );
}

#[tokio::test]
async fn task_release_refuses_a_running_run_and_names_task_cancel() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = hrdr_tools::ToolContext::new(dir.path().to_path_buf());
    let live = AgentRegistry::new();
    let handles = bg_handles();
    register_bg_subagent(&live, &ctx, &handles, 5, "coder", true, false);

    let release = TaskReleaseTool {
        bg_handles: Arc::clone(&handles),
        live: live.clone(),
    };
    let err = hrdr_tools::Tool::execute(&release, serde_json::json!({ "id": 5 }), &ctx)
        .await
        .expect_err("running sub-agent must not be released");
    let msg = err.to_string();
    assert!(
        msg.contains("agent_cancel"),
        "refusal names agent_cancel: {msg}"
    );
    assert!(live.key_for_bg(5).is_some(), "registry entry is untouched");
    assert_eq!(ctx.background_tasks.lock().unwrap().len(), 1);
    assert_eq!(handles.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn task_release_refuses_a_run_whose_report_is_still_owed() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = hrdr_tools::ToolContext::new(dir.path().to_path_buf());
    let live = AgentRegistry::new();
    let handles = bg_handles();
    register_bg_subagent(&live, &ctx, &handles, 6, "reviewer", false, false);

    let release = TaskReleaseTool {
        bg_handles: Arc::clone(&handles),
        live: live.clone(),
    };
    let err = hrdr_tools::Tool::execute(&release, serde_json::json!({ "id": 6 }), &ctx)
        .await
        .expect_err("owed report must not be released");
    let msg = err.to_string();
    assert!(
        msg.contains("its report has not been delivered yet"),
        "refusal names the undelivered report: {msg}"
    );
    assert!(live.key_for_bg(6).is_some(), "registry entry is untouched");
    assert_eq!(ctx.background_tasks.lock().unwrap().len(), 1);
    assert_eq!(handles.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn task_release_is_idempotent_when_id_is_already_gone() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = hrdr_tools::ToolContext::new(dir.path().to_path_buf());
    let live = AgentRegistry::new();
    let handles = bg_handles();
    let release = TaskReleaseTool {
        bg_handles: Arc::clone(&handles),
        live: live.clone(),
    };
    let out = hrdr_tools::Tool::execute(&release, serde_json::json!({ "id": 99 }), &ctx)
        .await
        .expect("missing id succeeds idempotently");
    assert!(
        out.contains("#99") && out.contains("already gone"),
        "reply says task is already gone: {out}"
    );
}

#[tokio::test]
async fn task_release_refuses_non_subagent_background_kinds() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = hrdr_tools::ToolContext::new(dir.path().to_path_buf());
    let live = AgentRegistry::new();
    let handles = bg_handles();
    {
        let mut tasks = ctx.background_tasks.lock().unwrap();
        tasks.push(hrdr_tools::BackgroundTask {
            id: 10,
            kind: hrdr_tools::BackgroundKind::Command,
            label: "cargo test".to_string(),
            done: true,
            delivered: true,
            ..Default::default()
        });
        tasks.push(hrdr_tools::BackgroundTask {
            id: 11,
            kind: hrdr_tools::BackgroundKind::Tool,
            label: "detached call".to_string(),
            done: true,
            delivered: true,
            ..Default::default()
        });
    }
    let release = TaskReleaseTool {
        bg_handles: Arc::clone(&handles),
        live: live.clone(),
    };
    for id in [10u64, 11u64] {
        let err = hrdr_tools::Tool::execute(&release, serde_json::json!({ "id": id }), &ctx)
            .await
            .expect_err("non-subagent background rows must be refused");
        assert!(
            err.to_string()
                .contains("only applies to finished sub-agents"),
            "clear kind refusal for #{id}: {err}"
        );
    }
    assert_eq!(
        ctx.background_tasks.lock().unwrap().len(),
        2,
        "neither non-subagent row was removed"
    );
}

#[tokio::test]
async fn task_release_all_releases_only_releasable_runs_and_reports_exact_count() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = hrdr_tools::ToolContext::new(dir.path().to_path_buf());
    let live = AgentRegistry::new();
    let handles = bg_handles();
    register_bg_subagent(&live, &ctx, &handles, 1, "done-a", false, true);
    register_bg_subagent(&live, &ctx, &handles, 2, "running-b", true, false);
    register_bg_subagent(&live, &ctx, &handles, 3, "owed-c", false, false);
    register_bg_subagent(&live, &ctx, &handles, 4, "done-d", false, true);
    ctx.background_tasks
        .lock()
        .unwrap()
        .push(hrdr_tools::BackgroundTask {
            id: 5,
            kind: hrdr_tools::BackgroundKind::Command,
            label: "shell".to_string(),
            done: true,
            delivered: true,
            ..Default::default()
        });

    let release = TaskReleaseTool {
        bg_handles: Arc::clone(&handles),
        live: live.clone(),
    };
    let out = hrdr_tools::Tool::execute(&release, serde_json::json!({ "all": true }), &ctx)
        .await
        .expect("all: true succeeds");
    assert!(
        out.contains("Released 2 sub-agents (#1, #4)"),
        "reports exact count and ids: {out}"
    );
    assert!(
        out.contains("1 still running") && out.contains("1 with an undelivered report"),
        "reports skipped running and owed runs: {out}"
    );
    assert!(live.key_for_bg(1).is_none());
    assert!(live.key_for_bg(4).is_none());
    assert!(live.key_for_bg(2).is_some(), "running sub-agent kept");
    assert!(live.key_for_bg(3).is_some(), "owed sub-agent kept");
    let remaining_ids: Vec<u64> = ctx
        .background_tasks
        .lock()
        .unwrap()
        .iter()
        .map(|t| t.id)
        .collect();
    assert_eq!(
        remaining_ids,
        vec![2, 3, 5],
        "only the two releasable sub-agents were removed"
    );
}

#[tokio::test]
async fn task_release_requires_id_or_all_and_rejects_both() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = hrdr_tools::ToolContext::new(dir.path().to_path_buf());
    let release = TaskReleaseTool {
        bg_handles: bg_handles(),
        live: AgentRegistry::new(),
    };
    let missing = hrdr_tools::Tool::execute(&release, serde_json::json!({}), &ctx)
        .await
        .expect_err("empty args rejected");
    assert!(
        missing.to_string().contains("`id`") && missing.to_string().contains("`all: true`"),
        "usage error names id and all: {missing}"
    );
    let both =
        hrdr_tools::Tool::execute(&release, serde_json::json!({ "id": 1, "all": true }), &ctx)
            .await
            .expect_err("both id and all: true rejected");
    assert!(
        both.to_string().contains("`id`") && both.to_string().contains("`all: true`"),
        "conflict error names id and all: {both}"
    );
}

#[expect(
    clippy::too_many_arguments,
    reason = "a fixture writing every field it persists"
)]
pub(super) fn write_settled_subagent_fixture(
    dir: &std::path::Path,
    session_cwd: &std::path::Path,
    stem: &str,
    cwd: &std::path::Path,
    base_url: &str,
    spawn_bg_id: u64,
    prior_user: &str,
    prior_assistant: &str,
) -> (crate::PersistedSubagentRun, crate::Session) {
    std::fs::create_dir_all(dir).unwrap();
    let session_dir = dir
        .parent()
        .expect("a sub-agent dir sits under its session dir");
    let jsonl = dir.join(format!("{stem}.jsonl"));
    std::fs::write(
        &jsonl,
        format!(
            "{}\n{}\n{}\n",
            serde_json::to_string(&transcript_log::Record::Start {
                model: "m".into(),
                label: "explorer".into(),
                prompt: prior_user.into(),
                ts: 1,
                attachments: Vec::new(),
            })
            .unwrap(),
            serde_json::to_string(&transcript_log::Record::Text {
                chunk: prior_assistant.into(),
            })
            .unwrap(),
            serde_json::to_string(&transcript_log::Record::End {
                status: transcript_log::EndStatus::Ok,
                bytes: prior_assistant.len(),
                ts: 2,
            })
            .unwrap(),
        ),
    )
    .unwrap();
    let model: crate::ModelRef = "local://m".parse().unwrap();
    let snapshot_path = dir.join(format!("{stem}.json"));
    let state = crate::SessionState {
        name: "explorer".into(),
        read_only: true,
        model: model.clone(),
        base_url: base_url.to_string(),
        cwd: cwd.display().to_string(),
        messages: vec![
            ChatMessage::system("sys"),
            ChatMessage::user(prior_user),
            ChatMessage::assistant(prior_assistant),
        ],
        ..Default::default()
    };
    crate::Session::new(state.persisted())
        .save_to_path(&snapshot_path, true)
        .unwrap();
    let record = crate::PersistedSubagentRun {
        spawn_bg_id,
        label: "explorer".into(),
        profile: None,
        transcript_dir: crate::SessionRelativePath::relative_to(session_dir, dir).unwrap(),
        transcript_stem: stem.to_string(),
        model,
        base_url: base_url.to_string(),
        cwd: crate::SessionRelativePath::relative_to(session_cwd, cwd).unwrap(),
        read_only: true,
        allowed_tools: Some(vec!["read".to_string()]),
        sandbox: hrdr_tools::SandboxMode::Read,
        builtin_prisoner: Some(false),
        unix_style_paths: true,
        finished_at: Some(std::time::SystemTime::now()),
        released: false,
        legacy_paths: crate::LegacyRunPaths::default(),
    };
    let saved = record
        .load(session_dir, true)
        .unwrap()
        .expect("fixture snapshot loads");
    (record, saved)
}

/// [`rebuild_restored_agent`] for these fixtures: the session's directory is
/// the parent config's working directory, which the fixtures also record the
/// run's `cwd` against.
fn rebuild(
    parent_cfg: &AgentConfig,
    parent_resolved: &std::path::Path,
    record: &crate::PersistedSubagentRun,
    saved: &crate::Session,
) -> std::result::Result<Agent, String> {
    crate::delegation::restore::rebuild_restored_agent(
        parent_cfg,
        parent_resolved,
        &parent_cfg.cwd,
        &parent_cfg.cwd,
        record,
        saved,
    )
}

#[tokio::test]
async fn an_endpoint_mismatch_names_a_tool_the_session_has() {
    let work = tempfile::tempdir().unwrap();
    let base_url = "http://127.0.0.1:9/v1";
    let parent_cfg = AgentConfig {
        base_url: base_url.to_string(),
        model: "local://m".parse().unwrap(),
        cwd: work.path().to_path_buf(),
        sandbox: hrdr_tools::SandboxMode::Write,
        subagents: true,
        ..Default::default()
    };
    let (mut record, saved) = write_settled_subagent_fixture(
        &work.path().join("subagents"),
        work.path(),
        "000-explore",
        work.path(),
        base_url,
        7,
        "inspect auth",
        "found bug in auth.rs",
    );
    record.base_url = "http://127.0.0.1:1/v1".to_string();

    let err = rebuild(
        &parent_cfg,
        &hrdr_tools::canonicalize_nearest(&parent_cfg.cwd),
        &record,
        &saved,
    )
    .err()
    .expect("another endpoint must fail closed");
    assert!(err.contains("does not match provider"), "{err}");
    let named = err.split('`').nth(1).expect("a tool is named");
    let session = Agent::new(parent_cfg).unwrap();
    assert!(
        session
            .tools
            .defs()
            .iter()
            .any(|d| d.function.name == named),
        "{err}"
    );
}

#[tokio::test]
async fn rebuild_restored_agent_fails_closed_on_mismatched_scope_and_reports_reason() {
    let work = tempfile::tempdir().unwrap();
    let sub_dir = work.path().join("subagents");
    let base_url = "http://127.0.0.1:9/v1";
    let mut parent_cfg = AgentConfig {
        base_url: base_url.to_string(),
        model: "local://m".parse().unwrap(),
        cwd: work.path().to_path_buf(),
        sandbox: hrdr_tools::SandboxMode::Write,
        ..Default::default()
    };
    let (record, saved) = write_settled_subagent_fixture(
        &sub_dir,
        work.path(),
        "000-explore",
        work.path(),
        base_url,
        7,
        "inspect auth",
        "found bug in auth.rs",
    );

    // 1. Missing cwd fails closed.
    let mut bad_cwd = record.clone();
    bad_cwd.cwd = crate::SessionRelativePath::parse("does-not-exist").unwrap();
    let err = rebuild(
        &parent_cfg,
        &hrdr_tools::canonicalize_nearest(&parent_cfg.cwd),
        &bad_cwd,
        &saved,
    )
    .err()
    .expect("missing cwd must fail closed");
    assert!(
        err.contains("working directory"),
        "missing cwd reason should be explicit: {err}"
    );

    // 2. Unknown tool in allowed_tools fails closed.
    let mut bad_tool = record.clone();
    bad_tool.allowed_tools = Some(vec!["read".to_string(), "nonexistent_tool".to_string()]);
    let err = rebuild(
        &parent_cfg,
        &hrdr_tools::canonicalize_nearest(&parent_cfg.cwd),
        &bad_tool,
        &saved,
    )
    .err()
    .expect("unknown allowed tool must fail closed");
    assert!(
        err.contains("nonexistent_tool"),
        "unknown tool reason should name the tool: {err}"
    );

    // 3. Wider sandbox than a jailed parent fails closed.
    parent_cfg.sandbox = hrdr_tools::SandboxMode::Jail;
    let mut weak_none = record.clone();
    weak_none.sandbox = hrdr_tools::SandboxMode::None;
    let err = rebuild(
        &parent_cfg,
        &hrdr_tools::canonicalize_nearest(&parent_cfg.cwd),
        &weak_none,
        &saved,
    )
    .err()
    .expect("SandboxMode::None under jailed parent must fail closed");
    assert!(
        err.contains("sandbox"),
        "sandbox weakening reason should name sandbox: {err}"
    );
    let mut weak_write = record.clone();
    weak_write.read_only = false;
    weak_write.sandbox = hrdr_tools::SandboxMode::Write;
    let err = rebuild(
        &parent_cfg,
        &hrdr_tools::canonicalize_nearest(&parent_cfg.cwd),
        &weak_write,
        &saved,
    )
    .err()
    .expect("SandboxMode::Write under jailed parent must fail closed");
    assert!(
        err.contains("sandbox"),
        "sandbox weakening reason should name sandbox: {err}"
    );
    let mut weak_jail = record.clone();
    weak_jail.read_only = false;
    weak_jail.sandbox = hrdr_tools::SandboxMode::Jail;
    let err = rebuild(
        &parent_cfg,
        &hrdr_tools::canonicalize_nearest(&parent_cfg.cwd),
        &weak_jail,
        &saved,
    )
    .err()
    .expect("write-capable record under jailed parent must fail closed");
    assert!(
        err.contains("write-capable") && err.contains("jailed"),
        "write-capable rejection under a jailed parent should name the cause: {err}"
    );

    // 3b. Read-only parent with SandboxMode::None refuses a write-capable restored run.
    let mut ro_parent_cfg = parent_cfg.clone();
    ro_parent_cfg.sandbox = hrdr_tools::SandboxMode::None;
    ro_parent_cfg.read_only = true;
    let mut write_record = record.clone();
    write_record.read_only = false;
    write_record.sandbox = hrdr_tools::SandboxMode::None;
    let err = rebuild(
        &ro_parent_cfg,
        &hrdr_tools::canonicalize_nearest(&ro_parent_cfg.cwd),
        &write_record,
        &saved,
    )
    .err()
    .expect("write-capable run under read-only parent must fail closed");
    assert!(
        err.contains("read-only"),
        "read-only parent rejection should say read-only: {err}"
    );

    // 4. Crash-only .jsonl with no .json snapshot fails closed.
    parent_cfg.sandbox = hrdr_tools::SandboxMode::Write;
    let crash_dir = work.path().join("crash-subagents");
    std::fs::create_dir_all(&crash_dir).unwrap();
    std::fs::write(
        crash_dir.join("001-crash.jsonl"),
        r#"{"t":"start","model":"m","label":"crash","prompt":"hi"}"#,
    )
    .unwrap();
    let mut crash_record = record.clone();
    crash_record.transcript_dir = crate::SessionRelativePath::parse("crash-subagents").unwrap();
    crash_record.transcript_stem = "001-crash".to_string();
    let crash_saved = crash_record
        .load(work.path(), true)
        .unwrap()
        .expect("jsonl loads");
    let err = rebuild(
        &parent_cfg,
        &hrdr_tools::canonicalize_nearest(&parent_cfg.cwd),
        &crash_record,
        &crash_saved,
    )
    .err()
    .expect("crash-only jsonl without .json snapshot must fail closed");
    assert!(
        err.contains(".json"),
        "missing snapshot reason should mention .json: {err}"
    );

    // 5. session_message reports the exact view-only reason for the failed run.
    let live = AgentRegistry::new();
    live.register_restored_run_with_reason(
        bad_tool.clone(),
        saved.state.transcript.clone(),
        saved.state.usage,
        Some("recorded allowed tool 'nonexistent_tool' is not available".to_string()),
        work.path(),
    );
    let steer = crate::session_tools::SessionMessageTool {
        live,
        caller: crate::session_tools::CallerRole::Main,
        max_attachment_bytes: None,
    };
    let ctx = hrdr_tools::ToolContext::new(work.path().to_path_buf());
    let steer_err = hrdr_tools::Tool::execute(
        &steer,
        serde_json::json!({ "target": "task#7", "message": "keep going" }),
        &ctx,
    )
    .await
    .expect_err("steering a view-only restored run must fail");
    assert!(
        steer_err.to_string().contains("view-only:")
            && steer_err.to_string().contains("nonexistent_tool"),
        "session_message should surface view-only reason: {steer_err}"
    );
}

/// A recorded folder swapped for a symlink out of the parent's cwd is refused
/// on restore, naming the folder.
#[tokio::test]
async fn rebuild_restored_agent_refuses_a_recorded_cwd_swapped_out_of_the_parent() {
    let work = tempfile::tempdir().unwrap();
    let sub_dir = work.path().join("subagents");
    let base_url = "http://127.0.0.1:9/v1";
    let parent_cfg = AgentConfig {
        base_url: base_url.to_string(),
        model: "local://m".parse().unwrap(),
        cwd: work.path().to_path_buf(),
        sandbox: hrdr_tools::SandboxMode::Write,
        ..Default::default()
    };
    let sub = work.path().join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    let (record, saved) = write_settled_subagent_fixture(
        &sub_dir,
        work.path(),
        "000-explore",
        &sub,
        base_url,
        13,
        "inspect auth",
        "done",
    );
    let private = hjkl_xdg::data_dir("hrdr").expect("the test sandbox sets a data dir");
    std::fs::create_dir_all(&private).unwrap();
    std::fs::rename(&sub, work.path().join("sub-moved")).unwrap();
    if !hrdr_test_support::symlink_or_skip(&private, &sub) {
        return;
    }
    let err = rebuild(
        &parent_cfg,
        &hrdr_tools::canonicalize_nearest(&parent_cfg.cwd),
        &record,
        &saved,
    )
    .err()
    .expect("a recorded folder now outside the parent must be refused");
    assert!(
        err.contains(&record.resolve_cwd(work.path()).display().to_string()),
        "{err}"
    );
}

/// A session folder swapped for a link elsewhere is compared against the
/// stored folder passed in, not resolved again: an uncanonical record inside
/// the link's new target is refused.
#[tokio::test]
async fn rebuild_restored_agent_refuses_an_uncanonical_record_once_the_stored_folder_is_swapped() {
    let work = tempfile::tempdir().unwrap();
    let root = hrdr_tools::canonicalize_nearest(work.path());
    let session = root.join("session");
    let real = session.join("real");
    std::fs::create_dir_all(&real).unwrap();
    let link = session.join("link");
    if !hrdr_test_support::symlink_or_skip(&real, &link) {
        return;
    }
    let elsewhere = root.join("elsewhere");
    std::fs::create_dir_all(elsewhere.join("real")).unwrap();
    if !hrdr_test_support::symlink_or_skip(&elsewhere.join("real"), &elsewhere.join("link")) {
        return;
    }
    let sub_dir = root.join("subagents");
    let base_url = "http://127.0.0.1:9/v1";
    let parent_cfg = AgentConfig {
        base_url: base_url.to_string(),
        model: "local://m".parse().unwrap(),
        cwd: session.clone(),
        sandbox: hrdr_tools::SandboxMode::Write,
        ..Default::default()
    };
    let stored_parent = hrdr_tools::canonicalize_nearest(&session);
    let record_cwd = link.clone();
    let (record, saved) = write_settled_subagent_fixture(
        &sub_dir,
        &session,
        "000-explore",
        &record_cwd,
        base_url,
        37,
        "inspect auth",
        "done",
    );
    let resolved_cwd = record.resolve_cwd(&session);
    assert_ne!(
        resolved_cwd,
        hrdr_tools::canonicalize_nearest(&resolved_cwd),
        "the resolved record is uncanonical"
    );
    std::fs::rename(&session, root.join("session-moved")).unwrap();
    if !hrdr_test_support::symlink_or_skip(&elsewhere, &session) {
        return;
    }
    let err = crate::delegation::restore::rebuild_restored_agent(
        &parent_cfg,
        &stored_parent,
        &session,
        &root,
        &record,
        &saved,
    )
    .err()
    .expect("a stored folder swapped away must refuse a record inside the link target");
    assert!(
        err.contains("outside parent") && err.contains(&resolved_cwd.display().to_string()),
        "{err}"
    );
}

/// A persisted run's durable transcript stamps its events; restoring the run
/// seeds the sub-agent's stamp source above the highest persisted sequence so
/// its new events never reuse a key.
#[tokio::test]
async fn a_restored_subagent_continues_above_its_persisted_sequence() {
    let work = tempfile::tempdir().unwrap();
    let sub_dir = work.path().join("subagents");
    let sub = work.path().join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    let base_url = "http://127.0.0.1:9/v1";
    let here = hrdr_tools::canonical_cwd_or_nearest(work.path());
    let parent_cfg = AgentConfig {
        base_url: base_url.to_string(),
        model: "local://m".parse().unwrap(),
        cwd: here.clone(),
        sandbox: hrdr_tools::SandboxMode::Write,
        ..Default::default()
    };
    let canonical_sub = hrdr_tools::canonical_cwd_or_nearest(&sub);
    let (record, saved) = write_settled_subagent_fixture(
        &sub_dir,
        &here,
        "000-explore",
        &canonical_sub,
        base_url,
        17,
        "inspect auth",
        "done",
    );
    let start = transcript_log::Record::Start {
        model: "m".into(),
        label: "explorer".into(),
        prompt: "inspect auth".into(),
        ts: 1,
        attachments: Vec::new(),
    };
    let text = transcript_log::Record::Text {
        chunk: "prior".into(),
    };
    let end = transcript_log::Record::End {
        status: transcript_log::EndStatus::Ok,
        bytes: 5,
        ts: 2,
    };
    std::fs::write(
        sub_dir.join("000-explore.jsonl"),
        format!(
            "{}\n{}\n{}\n",
            serde_json::to_string(&transcript_log::Line::framing(&start)).unwrap(),
            serde_json::to_string(&transcript_log::Line::stamped(&text, 37, 1_000)).unwrap(),
            serde_json::to_string(&transcript_log::Line::framing(&end)).unwrap(),
        ),
    )
    .unwrap();
    let parent = Agent::new(parent_cfg.clone()).unwrap();
    let (live_key, _) = parent
        .restore_subagent_run(&parent_cfg, &record, &saved, Some(&sub_dir), work.path())
        .expect("restore succeeds")
        .expect("restored run registers");
    let source = parent
        .registry
        .stamp_source(live_key)
        .expect("restored entry registered");
    let next = source.stamp(crate::AgentEvent::Text("after restore".into()));
    assert_eq!(
        next.stamp().expect("stamped").seq,
        38,
        "the restored sub-agent continues above persisted sequence 37"
    );
}

/// A record `agent_release` marked released never comes back as a live
/// sub-agent, even when a caller tries to restore it directly.
#[tokio::test]
async fn restore_subagent_run_skips_a_released_record() {
    let work = tempfile::tempdir().unwrap();
    let sub_dir = work.path().join("subagents");
    let base_url = "http://127.0.0.1:9/v1";
    let parent_cfg = AgentConfig {
        base_url: base_url.to_string(),
        model: "local://m".parse().unwrap(),
        cwd: work.path().to_path_buf(),
        sandbox: hrdr_tools::SandboxMode::Write,
        ..Default::default()
    };
    let (mut record, saved) = write_settled_subagent_fixture(
        &sub_dir,
        work.path(),
        "000-explore",
        work.path(),
        base_url,
        7,
        "inspect auth",
        "found bug in auth.rs",
    );
    record.released = true;
    let parent = Agent::new(parent_cfg.clone()).unwrap();
    let before = parent.registry.with(|v| v.len());
    let restored = parent
        .restore_subagent_run(&parent_cfg, &record, &saved, Some(&sub_dir), work.path())
        .expect("a released record is skipped, not an error");
    assert!(restored.is_none(), "a released run is not restored");
    assert_eq!(
        parent.registry.with(|v| v.len()),
        before,
        "no live entry was registered"
    );
}

/// A session resumed in another folder still restores a canonical recorded
/// folder, even when hrdr was started somewhere else.
#[tokio::test]
async fn a_restored_subagent_keeps_its_canonical_folder_when_resumed_elsewhere() {
    let work = tempfile::tempdir().unwrap();
    let sub_dir = work.path().join("subagents");
    let launch = work.path().join("a");
    let session = work.path().join("b");
    let sub = session.join("sub");
    std::fs::create_dir_all(&launch).unwrap();
    std::fs::create_dir_all(&sub).unwrap();
    let base_url = "http://127.0.0.1:9/v1";
    let parent_cfg = AgentConfig {
        base_url: base_url.to_string(),
        model: "local://m".parse().unwrap(),
        cwd: launch.clone(),
        sandbox: hrdr_tools::SandboxMode::Write,
        ..Default::default()
    };
    let canonical_sub = hrdr_tools::canonical_cwd_or_nearest(&sub);
    let (record, saved) = write_settled_subagent_fixture(
        &sub_dir,
        &hrdr_tools::canonical_cwd_or_nearest(&session),
        "000-explore",
        &canonical_sub,
        base_url,
        17,
        "inspect auth",
        "done",
    );
    let mut parent = Agent::new(parent_cfg.clone()).unwrap();
    parent.set_cwd(hrdr_tools::canonical_cwd_or_nearest(&session));
    let (live_key, _) = parent
        .restore_subagent_run(&parent_cfg, &record, &saved, Some(&sub_dir), work.path())
        .expect("a canonical recorded folder restores after a resume elsewhere")
        .expect("restored run registers");
    let restored = parent
        .registry
        .with(|entries| {
            entries
                .iter()
                .find(|e| e.key == live_key)
                .and_then(|e| e.agent.clone())
        })
        .expect("the restored run is registered");
    let restored = restored.lock().await;
    assert_eq!(restored.ctx.cwd, canonical_sub);
}

/// A run recorded against a folder the session later left with `/cwd` no
/// longer resolves: `cwd` is stored relative to the session's working
/// directory, so under the new folder that relative path names nothing and the
/// restore fails closed rather than reaching back into the old folder.
#[tokio::test]
async fn a_restored_subagent_of_the_old_folder_fails_closed_after_the_parent_changes_folder() {
    let work = tempfile::tempdir().unwrap();
    let sub_dir = work.path().join("subagents");
    let old = work.path().join("a");
    let sub = old.join("sub");
    let current = work.path().join("b");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::create_dir_all(&current).unwrap();
    let base_url = "http://127.0.0.1:9/v1";
    let canonical_sub = hrdr_tools::canonical_cwd_or_nearest(&sub);
    let canonical_current = hrdr_tools::canonical_cwd_or_nearest(&current);
    let parent_cfg = AgentConfig {
        base_url: base_url.to_string(),
        model: "local://m".parse().unwrap(),
        cwd: canonical_current.clone(),
        sandbox: hrdr_tools::SandboxMode::Write,
        ..Default::default()
    };
    let (record, saved) = write_settled_subagent_fixture(
        &sub_dir,
        &hrdr_tools::canonical_cwd_or_nearest(&old),
        "000-explore",
        &canonical_sub,
        base_url,
        19,
        "inspect auth",
        "done",
    );
    assert_eq!(record.cwd.to_string(), "sub");
    let parent = Agent::new(parent_cfg.clone()).unwrap();
    assert_eq!(parent.ctx.cwd, canonical_current);
    let err = parent
        .restore_subagent_run(&parent_cfg, &record, &saved, Some(&sub_dir), work.path())
        .expect_err("a run relative to the folder the session left fails closed");
    assert!(
        err.contains("does not exist or is not a directory"),
        "{err}"
    );
}

/// An older, uncanonical record is still accepted when it resolves inside the
/// session's current folder — the live folder, not the one hrdr launched in —
/// and the restored agent gets the resolved path.
#[tokio::test]
async fn an_uncanonical_record_inside_the_live_folder_restores_to_the_resolved_path() {
    let work = tempfile::tempdir().unwrap();
    let sub_dir = work.path().join("subagents");
    let launch = work.path().join("a");
    let session = work.path().join("b");
    let real = session.join("real");
    std::fs::create_dir_all(&launch).unwrap();
    std::fs::create_dir_all(&real).unwrap();
    let link = session.join("link");
    if !hrdr_test_support::symlink_or_skip(&real, &link) {
        return;
    }
    let base_url = "http://127.0.0.1:9/v1";
    let parent_cfg = AgentConfig {
        base_url: base_url.to_string(),
        model: "local://m".parse().unwrap(),
        cwd: launch,
        sandbox: hrdr_tools::SandboxMode::Write,
        ..Default::default()
    };
    let canonical_real = hrdr_tools::canonical_cwd_or_nearest(&real);
    let (record, saved) = write_settled_subagent_fixture(
        &sub_dir,
        &session,
        "000-explore",
        &link,
        base_url,
        21,
        "inspect auth",
        "done",
    );
    let resolved = record.resolve_cwd(&session);
    assert_ne!(
        resolved, canonical_real,
        "the resolved record is uncanonical"
    );
    let mut parent = Agent::new(parent_cfg.clone()).unwrap();
    parent.set_cwd(hrdr_tools::canonical_cwd_or_nearest(&session));
    let (live_key, _) = parent
        .restore_subagent_run(&parent_cfg, &record, &saved, Some(&sub_dir), work.path())
        .expect("an uncanonical record inside the live folder restores")
        .expect("restored run registers");
    let restored = parent
        .registry
        .with(|entries| {
            entries
                .iter()
                .find(|e| e.key == live_key)
                .and_then(|e| e.agent.clone())
        })
        .expect("the restored run is registered");
    let restored = restored.lock().await;
    assert_eq!(
        restored.ctx.cwd, canonical_real,
        "the restored agent gets the resolved folder"
    );
}

/// A session folder swapped for a link after the session opened refuses a new
/// sub-agent, whether `cwd` is omitted or names the session folder itself.
#[test]
fn swapping_the_session_folder_refuses_starting_a_subagent() {
    let work = tempfile::tempdir().unwrap();
    let session = work.path().join("session");
    std::fs::create_dir_all(&session).unwrap();
    let parent = Agent::new(AgentConfig {
        base_url: "http://127.0.0.1:9/v1".to_string(),
        model: "local://m".parse().unwrap(),
        cwd: session.clone(),
        sandbox: hrdr_tools::SandboxMode::Write,
        ..Default::default()
    })
    .unwrap();
    let elsewhere = work.path().join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    std::fs::rename(&session, work.path().join("session-moved")).unwrap();
    if !hrdr_test_support::symlink_or_skip(&elsewhere, &session) {
        return;
    }
    for requested in [None, Some(".")] {
        let err = resolve_subagent_cwd(
            requested,
            &parent.ctx.cwd,
            &parent.ctx.resolved_cwd,
            hrdr_tools::SandboxMode::Write,
            false,
        )
        .expect_err("a replaced session folder refuses a new sub-agent");
        assert!(
            err.to_string()
                .contains("replaced since the session opened"),
            "{requested:?}: {err}"
        );
    }
}

/// A session folder swapped for a link after the session opened refuses a
/// restored sub-agent recorded in it.
#[tokio::test]
async fn swapping_the_session_folder_refuses_restoring_a_recorded_subagent() {
    let work = tempfile::tempdir().unwrap();
    let session = work.path().join("session");
    let sub = session.join("sub");
    let sub_dir = work.path().join("subagents");
    std::fs::create_dir_all(&sub).unwrap();
    let base_url = "http://127.0.0.1:9/v1";
    let parent_cfg = AgentConfig {
        base_url: base_url.to_string(),
        model: "local://m".parse().unwrap(),
        cwd: hrdr_tools::canonical_cwd(&session).unwrap(),
        sandbox: hrdr_tools::SandboxMode::Write,
        ..Default::default()
    };
    let recorded = hrdr_tools::canonical_cwd(&sub).unwrap();
    let (record, saved) = write_settled_subagent_fixture(
        &sub_dir,
        &hrdr_tools::canonical_cwd(&session).unwrap(),
        "000-explore",
        &recorded,
        base_url,
        31,
        "inspect auth",
        "done",
    );
    let parent = Agent::new(parent_cfg.clone()).unwrap();
    let elsewhere = work.path().join("elsewhere");
    std::fs::create_dir_all(elsewhere.join("sub")).unwrap();
    std::fs::rename(&session, work.path().join("session-moved")).unwrap();
    if !hrdr_test_support::symlink_or_skip(&elsewhere, &session) {
        return;
    }
    let err = parent
        .restore_subagent_run(&parent_cfg, &record, &saved, Some(&sub_dir), work.path())
        .expect_err("a replaced session folder refuses a restored sub-agent");
    assert!(err.contains("replaced since the session opened"), "{err}");
}

/// `contained_cwd` compares against the stored parent as given: once that
/// folder has been swapped for a link elsewhere, a `cwd` inside the link's
/// target is outside the stored parent and refused.
#[test]
fn contained_cwd_refuses_a_cwd_inside_a_stored_parent_swapped_for_a_link_elsewhere() {
    use super::super::task_tool::contained_cwd;

    let work = tempfile::tempdir().unwrap();
    let root = hrdr_tools::canonicalize_nearest(work.path());
    let session = root.join("session");
    let child = session.join("sub");
    std::fs::create_dir_all(&child).unwrap();
    let stored_parent = hrdr_tools::canonicalize_nearest(&session);
    let elsewhere = root.join("elsewhere");
    std::fs::create_dir_all(elsewhere.join("sub")).unwrap();

    contained_cwd(&child, &stored_parent).expect("a cwd inside the stored parent is accepted");

    std::fs::rename(&session, root.join("session-moved")).unwrap();
    if !hrdr_test_support::symlink_or_skip(&elsewhere, &session) {
        return;
    }
    contained_cwd(&child, &stored_parent)
        .expect_err("a cwd reached through the swapped parent is outside the stored parent");
}

/// A session opened through a symlink keeps its resolved folder: sub-agents
/// start inside it and a recorded sub-agent restores.
#[tokio::test]
async fn a_session_opened_through_a_symlink_starts_and_restores_subagents() {
    let work = tempfile::tempdir().unwrap();
    let real = work.path().join("real");
    let sub = real.join("sub");
    let sub_dir = work.path().join("subagents");
    std::fs::create_dir_all(&sub).unwrap();
    let link = work.path().join("link");
    if !hrdr_test_support::symlink_or_skip(&real, &link) {
        return;
    }
    let base_url = "http://127.0.0.1:9/v1";
    let parent_cfg = AgentConfig {
        base_url: base_url.to_string(),
        model: "local://m".parse().unwrap(),
        cwd: link.clone(),
        sandbox: hrdr_tools::SandboxMode::Write,
        ..Default::default()
    };
    let canonical_real = hrdr_tools::canonical_cwd(&real).unwrap();
    let canonical_sub = hrdr_tools::canonical_cwd(&sub).unwrap();
    let parent = Agent::new(parent_cfg.clone()).unwrap();
    let inherited = resolve_subagent_cwd(
        None,
        &parent.ctx.cwd,
        &parent.ctx.resolved_cwd,
        hrdr_tools::SandboxMode::Write,
        false,
    )
    .unwrap();
    assert_eq!(
        inherited.plain, canonical_real,
        "starting without `cwd` resolves the symlinked session folder"
    );
    assert_eq!(
        inherited.canonical,
        hrdr_tools::canonicalize_nearest(&canonical_real)
    );
    let sub_resolved = resolve_subagent_cwd(
        Some("sub"),
        &parent.ctx.cwd,
        &parent.ctx.resolved_cwd,
        hrdr_tools::SandboxMode::Write,
        false,
    )
    .unwrap();
    assert_eq!(
        sub_resolved.plain, canonical_sub,
        "a relative `cwd` resolves through the symlinked session folder"
    );
    assert_eq!(
        sub_resolved.canonical,
        hrdr_tools::canonicalize_nearest(&canonical_sub)
    );
    let (record, saved) = write_settled_subagent_fixture(
        &sub_dir,
        &canonical_real,
        "000-explore",
        &canonical_sub,
        base_url,
        33,
        "inspect auth",
        "done",
    );
    let (live_key, _) = parent
        .restore_subagent_run(&parent_cfg, &record, &saved, Some(&sub_dir), work.path())
        .expect("a session opened through a symlink restores its sub-agent")
        .expect("restored run registers");
    let restored = parent
        .registry
        .with(|entries| {
            entries
                .iter()
                .find(|e| e.key == live_key)
                .and_then(|e| e.agent.clone())
        })
        .expect("the restored run is registered");
    let restored = restored.lock().await;
    assert_eq!(restored.ctx.cwd, canonical_sub);
}

/// After `/cwd` the new folder is the stored one: the old folder no longer
/// matters, and swapping the new folder refuses starting or restoring.
#[tokio::test]
async fn after_a_cwd_change_the_new_folder_is_the_one_subagents_are_held_to() {
    let work = tempfile::tempdir().unwrap();
    let old = work.path().join("old");
    let new = work.path().join("new");
    let new_sub = new.join("sub");
    let sub_dir = work.path().join("subagents");
    std::fs::create_dir_all(&old).unwrap();
    std::fs::create_dir_all(&new_sub).unwrap();
    let base_url = "http://127.0.0.1:9/v1";
    let parent_cfg = AgentConfig {
        base_url: base_url.to_string(),
        model: "local://m".parse().unwrap(),
        cwd: hrdr_tools::canonical_cwd(&old).unwrap(),
        sandbox: hrdr_tools::SandboxMode::Write,
        ..Default::default()
    };
    let canonical_new = hrdr_tools::canonical_cwd(&new).unwrap();
    let canonical_new_sub = hrdr_tools::canonical_cwd(&new_sub).unwrap();
    let mut parent = Agent::new(parent_cfg.clone()).unwrap();
    parent.set_cwd(canonical_new.clone());
    let old_elsewhere = work.path().join("old-elsewhere");
    std::fs::create_dir_all(&old_elsewhere).unwrap();
    std::fs::rename(&old, work.path().join("old-moved")).unwrap();
    if !hrdr_test_support::symlink_or_skip(&old_elsewhere, &old) {
        return;
    }
    let current = resolve_subagent_cwd(
        None,
        &parent.ctx.cwd,
        &parent.ctx.resolved_cwd,
        hrdr_tools::SandboxMode::Write,
        false,
    )
    .unwrap();
    assert_eq!(
        current.plain, canonical_new,
        "the old folder no longer bounds the session"
    );
    assert_eq!(
        current.canonical,
        hrdr_tools::canonicalize_nearest(&canonical_new)
    );
    let (record, saved) = write_settled_subagent_fixture(
        &sub_dir,
        &canonical_new,
        "000-explore",
        &canonical_new_sub,
        base_url,
        35,
        "inspect auth",
        "done",
    );
    let (live_key, _) = parent
        .restore_subagent_run(&parent_cfg, &record, &saved, Some(&sub_dir), work.path())
        .expect("a sub-agent recorded in the new folder restores")
        .expect("restored run registers");
    let restored = parent
        .registry
        .with(|entries| {
            entries
                .iter()
                .find(|e| e.key == live_key)
                .and_then(|e| e.agent.clone())
        })
        .expect("the restored run is registered");
    assert_eq!(restored.lock().await.ctx.cwd, canonical_new_sub);

    let new_elsewhere = work.path().join("new-elsewhere");
    std::fs::create_dir_all(new_elsewhere.join("sub")).unwrap();
    std::fs::rename(&new, work.path().join("new-moved")).unwrap();
    if !hrdr_test_support::symlink_or_skip(&new_elsewhere, &new) {
        return;
    }
    for requested in [None, Some(".")] {
        let err = resolve_subagent_cwd(
            requested,
            &parent.ctx.cwd,
            &parent.ctx.resolved_cwd,
            hrdr_tools::SandboxMode::Write,
            false,
        )
        .expect_err("a replaced new folder refuses a new sub-agent");
        assert!(
            err.to_string()
                .contains("replaced since the session opened"),
            "{requested:?}: {err}"
        );
    }
    let err = parent
        .restore_subagent_run(&parent_cfg, &record, &saved, Some(&sub_dir), work.path())
        .expect_err("a replaced new folder refuses a restored sub-agent");
    assert!(err.contains("replaced since the session opened"), "{err}");
}

/// A symlinked project folder is recorded canonical and restored as the
/// folder it resolves to.
#[tokio::test]
async fn a_symlinked_project_folder_restores_as_the_resolved_folder() {
    let work = tempfile::tempdir().unwrap();
    let sub_dir = work.path().join("subagents");
    let real = work.path().join("real");
    std::fs::create_dir_all(&real).unwrap();
    let link = work.path().join("link");
    if !hrdr_test_support::symlink_or_skip(&real, &link) {
        return;
    }
    let base_url = "http://127.0.0.1:9/v1";
    let parent_cfg = AgentConfig {
        base_url: base_url.to_string(),
        model: "local://m".parse().unwrap(),
        cwd: link.clone(),
        sandbox: hrdr_tools::SandboxMode::Write,
        ..Default::default()
    };
    let canonical_real = hrdr_tools::canonical_cwd_or_nearest(&real);
    let (record, saved) = write_settled_subagent_fixture(
        &sub_dir,
        &canonical_real,
        "000-explore",
        &canonical_real,
        base_url,
        23,
        "inspect auth",
        "done",
    );
    let restored = crate::delegation::restore::rebuild_restored_agent(
        &parent_cfg,
        &hrdr_tools::canonicalize_nearest(&parent_cfg.cwd),
        &link,
        work.path(),
        &record,
        &saved,
    )
    .expect("a canonical folder under a symlinked parent restores");
    assert_eq!(restored.ctx.cwd, canonical_real);
}

/// A restored `explorer` run under a `write` parent runs under the recorded
/// `read` mode and announces nothing: it declared no mode, so no declaration
/// displaced the parent's session.
#[tokio::test]
async fn a_restored_read_agent_under_a_write_parent_keeps_read_without_a_notice() {
    let work = tempfile::tempdir().unwrap();
    let sub_dir = work.path().join("subagents");
    let base_url = "http://127.0.0.1:9/v1";
    let parent_cfg = AgentConfig {
        base_url: base_url.to_string(),
        model: "local://m".parse().unwrap(),
        cwd: work.path().to_path_buf(),
        sandbox: hrdr_tools::SandboxMode::Write,
        ..Default::default()
    };
    let (record, saved) = write_settled_subagent_fixture(
        &sub_dir,
        work.path(),
        "000-explore",
        work.path(),
        base_url,
        11,
        "inspect auth",
        "found bug in auth.rs",
    );
    assert_eq!(record.sandbox, hrdr_tools::SandboxMode::Read);
    let mut restored = rebuild(
        &parent_cfg,
        &hrdr_tools::canonicalize_nearest(&parent_cfg.cwd),
        &record,
        &saved,
    )
    .expect("a read record under a write parent restores");
    assert_eq!(restored.ctx.sandbox.mode, hrdr_tools::SandboxMode::Read);
    assert!(
        !restored
            .take_pending_notices()
            .iter()
            .any(|n| n.starts_with("sandbox:")),
        "no declaration was made, so no sandbox notice is printed"
    );
}

/// A restored sub-agent under a parent running `--agent` with a declared mode
/// and no command-line flag keeps the recorded mode and passes the restore
/// scope checks unchanged.
#[tokio::test]
async fn rebuild_restored_agent_keeps_the_recorded_mode_under_a_declared_parent() {
    use crate::{
        builtin_subagent_profiles,
        config_for_agent_profile,
    };
    let work = tempfile::tempdir().unwrap();
    let sub_dir = work.path().join("subagents");
    let base_url = "http://127.0.0.1:9/v1";
    let session = AgentConfig {
        base_url: base_url.to_string(),
        model: "local://m".parse().unwrap(),
        cwd: work.path().to_path_buf(),
        sandbox: hrdr_tools::SandboxMode::Write,
        ..Default::default()
    };
    let prisoner = builtin_subagent_profiles()
        .into_iter()
        .find(|p| p.name == "prisoner")
        .unwrap();
    let parent_cfg = config_for_agent_profile(&session, &prisoner).unwrap();
    assert_eq!(
        parent_cfg.declared_sandbox,
        Some(hrdr_tools::SandboxMode::Jail)
    );
    let (mut record, saved) = write_settled_subagent_fixture(
        &sub_dir,
        work.path(),
        "000-explore",
        work.path(),
        base_url,
        9,
        "inspect auth",
        "found bug in auth.rs",
    );
    record.sandbox = hrdr_tools::SandboxMode::Jail;
    let mut restored = rebuild(
        &parent_cfg,
        &hrdr_tools::canonicalize_nearest(&parent_cfg.cwd),
        &record,
        &saved,
    )
    .expect("recorded jail matches the declared parent jail");
    assert_eq!(restored.ctx.sandbox.mode, hrdr_tools::SandboxMode::Jail);
    assert!(
        !restored
            .take_pending_notices()
            .iter()
            .any(|n| n.contains("declares")),
        "the restored agent claims no declaration"
    );

    let mut weak = record.clone();
    weak.sandbox = hrdr_tools::SandboxMode::Write;
    let err = rebuild(
        &parent_cfg,
        &hrdr_tools::canonicalize_nearest(&parent_cfg.cwd),
        &weak,
        &saved,
    )
    .err()
    .expect("weaker recorded mode still fails closed");
    assert!(err.contains("sandbox"), "{err}");
}

/// A restored jailed sub-agent gets no language servers from its parent either:
/// resume goes through the same jail gate as a fresh spawn.
#[tokio::test]
async fn a_restored_jailed_subagent_gets_no_language_server_from_its_parent() {
    let work = tempfile::tempdir().unwrap();
    let sub_dir = work.path().join("subagents");
    let base_url = "http://127.0.0.1:9/v1";
    let parent_cfg = AgentConfig {
        base_url: base_url.to_string(),
        model: "local://m".parse().unwrap(),
        cwd: work.path().to_path_buf(),
        sandbox: hrdr_tools::SandboxMode::Write,
        lsp: crate::LspMode::Auto,
        ..Default::default()
    };
    let (mut record, saved) = write_settled_subagent_fixture(
        &sub_dir,
        work.path(),
        "000-prisoner",
        work.path(),
        base_url,
        11,
        "audit this",
        "clean",
    );
    record.sandbox = hrdr_tools::SandboxMode::Jail;
    let parent = Agent::new(parent_cfg.clone()).unwrap();
    assert!(
        parent.ctx.lsp.is_some(),
        "control: the parent built a language-server registry"
    );
    let (live_key, _) = parent
        .restore_subagent_run(&parent_cfg, &record, &saved, Some(&sub_dir), work.path())
        .expect("jailed record restores")
        .expect("first restore registers");
    let agent = parent
        .registry
        .with(|entries| {
            entries
                .iter()
                .find(|e| e.key == live_key)
                .and_then(|e| e.agent.clone())
        })
        .expect("the restored run is registered");
    let agent = agent.lock().await;
    assert!(
        agent.ctx.lsp.is_none(),
        "a restored jailed sub-agent must not inherit the parent's language servers"
    );
}

#[tokio::test]
async fn restored_subagent_fails_closed_when_transcript_is_compressed() {
    let work = tempfile::tempdir().unwrap();
    let sub_dir = work.path().join("subagents");
    let base_url = "http://127.0.0.1:9/v1";
    let parent_cfg = AgentConfig {
        base_url: base_url.to_string(),
        model: "local://m".parse().unwrap(),
        cwd: work.path().to_path_buf(),
        sandbox: hrdr_tools::SandboxMode::Write,
        ..Default::default()
    };
    let (record, saved) = write_settled_subagent_fixture(
        &sub_dir,
        work.path(),
        "000-compressed",
        work.path(),
        base_url,
        3,
        "check logs",
        "done",
    );
    // Replace plaintext .jsonl with a .jsonl.zst file.
    let jsonl = sub_dir.join("000-compressed.jsonl");
    let raw = std::fs::read(&jsonl).unwrap();
    std::fs::remove_file(&jsonl).unwrap();
    let zst = sub_dir.join("000-compressed.jsonl.zst");
    let compressed = zstd::stream::encode_all(raw.as_slice(), 1).unwrap();
    std::fs::write(&zst, compressed).unwrap();

    let parent = Agent::new(parent_cfg.clone()).unwrap();
    let err = parent
        .restore_subagent_run(&parent_cfg, &record, &saved, Some(&sub_dir), work.path())
        .expect_err("compressed transcript must fail closed to view-only");
    assert!(
        err.contains(".jsonl.zst"),
        "reason should explain compressed transcript: {err}"
    );
    assert!(
        !jsonl.exists(),
        "failing closed must not create a conflicting plaintext .jsonl"
    );
}

#[tokio::test]
async fn restored_subagent_mints_fresh_bg_id_and_cannot_alias_spawn_bg_id() {
    let work = tempfile::tempdir().unwrap();
    let sub_dir = work.path().join("subagents");
    let base_url = "http://127.0.0.1:9/v1";
    let parent_cfg = AgentConfig {
        base_url: base_url.to_string(),
        model: "local://m".parse().unwrap(),
        cwd: work.path().to_path_buf(),
        sandbox: hrdr_tools::SandboxMode::Write,
        ..Default::default()
    };
    let parent = Agent::new(parent_cfg.clone()).unwrap();

    // Simulate a newly spawned run that happens to hold bg_id == collided_id.
    let collided_id = parent.registry.next_id();
    let (record, saved) = write_settled_subagent_fixture(
        &sub_dir,
        work.path(),
        "000-explore",
        work.path(),
        base_url,
        collided_id,
        "prior question",
        "prior answer",
    );

    let (live_key, fresh_bg_id) = parent
        .restore_subagent_run(&parent_cfg, &record, &saved, Some(&sub_dir), work.path())
        .expect("valid scope restores live")
        .expect("first restore registers");
    assert_ne!(
        fresh_bg_id, collided_id,
        "restored run must mint a fresh bg_id rather than reusing spawn_bg_id"
    );
    assert_eq!(parent.registry.key_for_bg(fresh_bg_id), Some(live_key));
    assert_eq!(
        parent.registry.key_for_bg(collided_id),
        None,
        "old spawn_bg_id must not address the restored run"
    );

    // Adopting the same run a second time is a no-op (no duplicate entry).
    let second = parent
        .restore_subagent_run(&parent_cfg, &record, &saved, Some(&sub_dir), work.path())
        .expect("second restore succeeds");
    assert!(
        second.is_none(),
        "second restore must not duplicate the run"
    );

    // Steering by the old spawn_bg_id fails rather than reaching the restored run.
    let steer = crate::session_tools::SessionMessageTool {
        live: parent.registry.clone(),
        caller: crate::session_tools::CallerRole::Main,
        max_attachment_bytes: None,
    };
    let ctx = hrdr_tools::ToolContext::new(work.path().to_path_buf());
    let err = hrdr_tools::Tool::execute(
        &steer,
        serde_json::json!({ "target": format!("task#{collided_id}"), "message": "wrong target" }),
        &ctx,
    )
    .await
    .expect_err("old spawn_bg_id must not reach the restored run");
    assert!(
        err.to_string().contains(&format!("#{fresh_bg_id}")),
        "error hint should advertise the fresh steerable id: {err}"
    );
}

#[tokio::test]
async fn restored_subagent_followed_up_after_restart_carries_history_and_appends_transcript() {
    use tokio::io::{
        AsyncReadExt,
        AsyncWriteExt,
    };

    // Minimal local mock server that records the raw HTTP request body and
    // returns one OpenAI-compatible SSE assistant reply.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let captured = Arc::new(Mutex::new(Vec::<String>::new()));
    let captured_srv = Arc::clone(&captured);
    let server = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let header_end = loop {
            let n = sock.read(&mut tmp).await.unwrap();
            if n == 0 {
                break buf.len();
            }
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
        let content_len = headers
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.eq_ignore_ascii_case("content-length")
                    .then(|| v.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        while buf.len() < header_end + content_len {
            let n = sock.read(&mut tmp).await.unwrap();
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        let body = String::from_utf8_lossy(&buf[header_end..]).to_string();
        captured_srv.lock().unwrap().push(body);

        let sse = concat!(
            "data: {\"id\":\"1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"follow-up confirmed after restart\"},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        let resp = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{sse}",
            sse.len()
        );
        sock.write_all(resp.as_bytes()).await.unwrap();
    });

    let work = tempfile::tempdir().unwrap();
    let sub_dir = work.path().join("subagents");
    let base_url = format!("http://{addr}/v1");
    let parent_cfg = AgentConfig {
        base_url: base_url.clone(),
        model: "local://m".parse().unwrap(),
        cwd: work.path().to_path_buf(),
        sandbox: hrdr_tools::SandboxMode::Write,
        ..Default::default()
    };
    let (record, saved) = write_settled_subagent_fixture(
        &sub_dir,
        work.path(),
        "000-explore",
        work.path(),
        &base_url,
        99,
        "SENTINEL_PRIOR_PROMPT_XYZ",
        "SENTINEL_PRIOR_ANSWER_XYZ",
    );

    let parent = Agent::new(parent_cfg.clone()).unwrap();
    let (_live_key, fresh_bg_id) = parent
        .restore_subagent_run(&parent_cfg, &record, &saved, Some(&sub_dir), work.path())
        .expect("valid scope restores live")
        .expect("restored run registers");

    let steer = crate::session_tools::SessionMessageTool {
        live: parent.registry.clone(),
        caller: crate::session_tools::CallerRole::Main,
        max_attachment_bytes: None,
    };
    let ctx = hrdr_tools::ToolContext::new(work.path().to_path_buf());
    let reply = hrdr_tools::Tool::execute(
        &steer,
        serde_json::json!({
            "target": format!("task#{fresh_bg_id}"),
            "message": "SENTINEL_STEER_FOLLOWUP_XYZ"
        }),
        &ctx,
    )
    .await
    .expect("steering restored run succeeds");
    assert!(reply.contains(&format!("#{fresh_bg_id}")));

    // Wait for the steered turn to settle and publish its report.
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let settled = parent.ctx.background_tasks.lock().unwrap().iter().any(|t| {
                t.id == fresh_bg_id
                    && t.done
                    && t.result
                        .as_deref()
                        .is_some_and(|r| r.contains("follow-up confirmed after restart"))
            });
            if settled {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("restored run should settle its steered turn");

    server.await.unwrap();

    // 1. Verify the LLM request carried the snapshot's prior messages AND the new steer.
    let bodies = captured.lock().unwrap();
    assert_eq!(bodies.len(), 1, "exactly one LLM request sent");
    assert!(
        bodies[0].contains("SENTINEL_PRIOR_PROMPT_XYZ")
            && bodies[0].contains("SENTINEL_PRIOR_ANSWER_XYZ"),
        "steered request must carry prior snapshot messages: {}",
        bodies[0]
    );
    assert!(
        bodies[0].contains("SENTINEL_STEER_FOLLOWUP_XYZ"),
        "steered request must carry the new prompt: {}",
        bodies[0]
    );

    // 2. Verify the .jsonl transcript on disk preserved prior lines AND appended new ones.
    let jsonl = std::fs::read_to_string(sub_dir.join("000-explore.jsonl")).unwrap();
    assert!(
        jsonl.contains("SENTINEL_PRIOR_ANSWER_XYZ"),
        "prior transcript content preserved: {jsonl}"
    );
    assert!(
        jsonl.contains("SENTINEL_STEER_FOLLOWUP_XYZ")
            && jsonl.contains("follow-up confirmed after restart"),
        "new steered turn events appended to .jsonl: {jsonl}"
    );
}

fn register_peer_test_entry(live: &AgentRegistry, bg_id: u64, label: &str) -> u64 {
    let key = live.next_id();
    live.register(crate::AgentEntry {
        key,
        bg_id: Some(bg_id),
        tool_id: None,
        label: label.to_string(),
        profile: None,
        model: "m".to_string(),
        provider: None,
        base_url: String::new(),
        effort: None,
        auto_compact: true,
        compaction_reserved: 0,
        auto_compact_at: None,
        sandbox: hrdr_tools::SandboxMode::None,
        todos: Default::default(),
        goal: Default::default(),
        background_tasks: Default::default(),
        usage: AgentUsage::default(),
        events: crate::event_log(),
        stamp: std::sync::Arc::new(crate::StampSource::new()),
        chatgpt_plan: false,
        reasoning_open: false,
        pending_notices: Vec::new(),
        turn: TurnStats::default(),
        agent: Some(AgentHandle::new(
            Agent::new(AgentConfig::default()).unwrap(),
        )),
        mailbox: Mailbox::new(),
        running: true,
        compacting: false,
        done: false,
        delivered: false,
        pinned: false,
        transcript: None,
        transcript_dir: None,
        transcript_stem: None,
        restored: None,
        retention: Default::default(),
        peer_access: false,
    });
    key
}

#[tokio::test]
async fn task_peer_access_grants_and_revokes_sibling_sessions_and_message_session_tools() {
    use hrdr_tools::Tool;

    let dir = tempfile::tempdir().unwrap();
    let ctx = hrdr_tools::ToolContext::new(dir.path().to_path_buf());
    let live = AgentRegistry::new();
    let main_mailbox = register_main_for_peer_test(&live);

    let key_a = register_peer_test_entry(&live, 11, "researcher");
    let key_b = register_peer_test_entry(&live, 12, "coder");
    let key_c = register_peer_test_entry(&live, 13, "reviewer");

    let grant_tool = TaskPeerAccessTool { live: live.clone() };
    let sessions_a = crate::session_tools::SessionListTool {
        live: live.clone(),
        caller: crate::session_tools::CallerRole::Subagent { key: key_a },
    };
    let dm_a = crate::session_tools::SessionMessageTool {
        live: live.clone(),
        caller: crate::session_tools::CallerRole::Subagent { key: key_a },
        max_attachment_bytes: None,
    };

    // Default off: sessions explains peer access is not granted; sibling message refused.
    let before = sessions_a
        .execute(serde_json::json!({}), &ctx)
        .await
        .unwrap();
    assert!(
        before.contains("Peer access is not granted"),
        "got {before}"
    );
    assert!(
        before.contains("\"main\""),
        "main is always a target: {before}"
    );
    let refused = dm_a
        .execute(
            serde_json::json!({"target": "task#12", "message": "hi coder"}),
            &ctx,
        )
        .await
        .unwrap_err();
    assert!(
        refused.to_string().contains("peer access is not granted"),
        "got {refused}"
    );

    // Grant via task_peer_access.
    let granted = grant_tool
        .execute(serde_json::json!({"id": 11, "grant": true}), &ctx)
        .await
        .unwrap();
    assert!(granted.contains("Granted"), "got {granted}");
    assert!(live.has_peer_access(key_a));

    // Now sibling A lists sibling B and C via `sessions` (not itself, not main).
    let listed = sessions_a
        .execute(serde_json::json!({}), &ctx)
        .await
        .unwrap();
    assert!(
        listed.contains("task#12") && listed.contains("coder"),
        "{listed}"
    );
    assert!(
        listed.contains("task#13") && listed.contains("reviewer"),
        "{listed}"
    );
    assert!(
        !listed.contains("task#11"),
        "caller must not list itself: {listed}"
    );

    // Sibling A DMs sibling B via `session_message`.
    let sent = dm_a
        .execute(
            serde_json::json!({"target": "task#12", "message": "found the root cause"}),
            &ctx,
        )
        .await
        .unwrap();
    let sent_json: serde_json::Value = serde_json::from_str(&sent).unwrap();
    assert_eq!(sent_json["status"], "accepted");
    assert_eq!(sent_json["target"], "task#12");

    // B received Origin::Peer with A's identity; C received nothing; MAIN_KEY
    // recorded PeerRelayed entry and kept its mailbox empty.
    let b_inbox = live.drain_pending(key_b);
    assert_eq!(b_inbox.len(), 1);
    assert!(matches!(
        &b_inbox[0].from,
        crate::Origin::Peer(id, crate::PeerKind::SiblingToSibling)
            if id.agent == "task#11" && id.session_name == "researcher"
    ));
    assert_eq!(b_inbox[0].body.sent, "found the root cause");
    assert!(live.drain_pending(key_c).is_empty());
    assert!(main_mailbox.is_empty());
    let (main_events, _) = live.events_since(crate::MAIN_KEY, 0).unwrap();
    assert!(matches!(
        main_events.as_slice(),
        [AgentEvent::PeerRelayed { from, to, text }]
            if from == "task#11" && to == "task#12" && text == "found the root cause"
    ));

    // Revoke via task_peer_access -> subsequent sibling DMs are refused.
    let revoked = grant_tool
        .execute(serde_json::json!({"id": 11, "grant": false}), &ctx)
        .await
        .unwrap();
    assert!(revoked.contains("Revoked"), "got {revoked}");
    assert!(!live.has_peer_access(key_a));
    assert!(
        dm_a.execute(
            serde_json::json!({"target": "task#12", "message": "after revoke"}),
            &ctx,
        )
        .await
        .is_err()
    );

    // Main is reachable without peer access and is marked subagent-to-main.
    let sent_main = dm_a
        .execute(
            serde_json::json!({"target": "main", "message": "progress update"}),
            &ctx,
        )
        .await
        .unwrap();
    let sent_main_json: serde_json::Value = serde_json::from_str(&sent_main).unwrap();
    assert_eq!(sent_main_json["status"], "accepted");
    assert_eq!(sent_main_json["target"], "main");
    let main_msg = main_mailbox.try_recv().expect("main receives the message");
    match &main_msg.from {
        crate::Origin::Peer(id, crate::PeerKind::SubagentToMain) => {
            assert_eq!(id.agent, "task#11");
            assert_eq!(id.session_name, "researcher");
        }
        other => panic!("expected subagent-to-main Origin::Peer, got {other:?}"),
    }
    assert_eq!(main_msg.body.sent, "progress update");
}

/// `"26"`, `"#26"`, `"task#26"` and `26` all name sub-agent 26 for
/// `agent_peer_access`, and a sub-agent's `session_message` takes a sibling
/// `target` given as a bare number too.
#[tokio::test]
async fn agent_peer_access_and_a_sibling_target_take_a_number_or_a_string_holding_one() {
    use hrdr_tools::Tool;

    for form in [
        serde_json::json!(26),
        serde_json::json!("26"),
        serde_json::json!("#26"),
        serde_json::json!("task#26"),
    ] {
        let ctx = hrdr_tools::ToolContext::new(".");
        let live = AgentRegistry::new();
        register_main_for_peer_test(&live);
        let key = register_peer_test_entry(&live, 26, "researcher");
        register_peer_test_entry(&live, 27, "coder");
        TaskPeerAccessTool { live: live.clone() }
            .execute(serde_json::json!({"id": form, "grant": true}), &ctx)
            .await
            .unwrap_or_else(|e| panic!("agent_peer_access {form}: {e:#}"));
        assert!(live.has_peer_access(key), "{form}");

        crate::session_tools::SessionMessageTool {
            live: live.clone(),
            caller: crate::session_tools::CallerRole::Subagent { key },
            max_attachment_bytes: None,
        }
        .execute(
            serde_json::json!({"target": 27, "message": "hi coder"}),
            &ctx,
        )
        .await
        .expect("a sibling target given as a number is delivered");
    }
}

/// A `session_message` `target` that is not an id is refused with its JSON
/// type and value echoed, from the main agent and from a sub-agent alike.
#[tokio::test]
async fn a_session_message_target_that_is_not_an_id_is_refused_with_what_was_sent() {
    use hrdr_tools::Tool;

    let ctx = hrdr_tools::ToolContext::new(".");
    let live = AgentRegistry::new();
    register_main_for_peer_test(&live);
    let key = register_peer_test_entry(&live, 26, "researcher");
    for (caller, why) in [
        (crate::session_tools::CallerRole::Main, "main"),
        (
            crate::session_tools::CallerRole::Subagent { key },
            "sub-agent",
        ),
    ] {
        let error = crate::session_tools::SessionMessageTool {
            live: live.clone(),
            caller,
            max_attachment_bytes: None,
        }
        .execute(
            serde_json::json!({"target": "the coder", "message": "hi"}),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("`target`: expected an id") && error.contains("a string: \"the coder\""),
            "{why}: {error}"
        );
    }
}

#[tokio::test]
async fn task_peer_access_refuses_unknown_non_subagent_and_jailed_ids() {
    use hrdr_tools::Tool;

    let dir = tempfile::tempdir().unwrap();
    let ctx = hrdr_tools::ToolContext::new(dir.path().to_path_buf());
    let live = AgentRegistry::new();
    let grant_tool = TaskPeerAccessTool { live: live.clone() };

    // Unknown id.
    let err = grant_tool
        .execute(serde_json::json!({"id": 999, "grant": true}), &ctx)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("no live background sub-agent"),
        "got {err}"
    );

    // Non-subagent background command row.
    ctx.background_tasks
        .lock()
        .unwrap()
        .push(hrdr_tools::BackgroundTask {
            id: 50,
            kind: hrdr_tools::BackgroundKind::Command,
            label: "cargo test".into(),
            ..Default::default()
        });
    let err = grant_tool
        .execute(serde_json::json!({"id": 50, "grant": true}), &ctx)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("not a sub-agent"), "got {err}");

    // Jailed sub-agent cannot be granted peer access.
    let jailed_key = register_peer_test_entry(&live, 60, "prisoner");
    live.update(jailed_key, |e| {
        e.sandbox = hrdr_tools::SandboxMode::Jail;
    });
    let err = grant_tool
        .execute(serde_json::json!({"id": 60, "grant": true}), &ctx)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("jailed"), "got {err}");
    assert!(!live.has_peer_access(jailed_key));

    // Ended (non-retained) sub-agent cannot be granted peer access.
    let ended_key = register_peer_test_entry(&live, 61, "finished");
    live.update(ended_key, |e| {
        e.running = false;
        e.done = true;
        e.retention.linger = None;
    });
    let err = grant_tool
        .execute(serde_json::json!({"id": 61, "grant": true}), &ctx)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("has ended"), "got {err}");
    assert!(!live.has_peer_access(ended_key));
}

#[test]
fn subagent_peer_tools_are_registered_for_non_jailed_and_omitted_for_jailed_subagents() {
    let dir = tempfile::tempdir().unwrap();
    let live = AgentRegistry::new();

    // Read-only non-jailed sub-agent receives `sessions` and `message_session`.
    let mut ro_sub = Agent::new(AgentConfig {
        cwd: dir.path().to_path_buf(),
        delegated: true,
        read_only: true,
        subagents: false,
        ..Default::default()
    })
    .unwrap();
    register_subagent_peer_tools(&mut ro_sub, live.clone(), 1);
    let ro_names: Vec<String> = ro_sub.tools().into_iter().map(|(n, _)| n).collect();
    assert!(ro_names.iter().any(|n| n == "session_list"));
    assert!(ro_names.iter().any(|n| n == "session_message"));

    // Jailed sub-agent does NOT receive peer tools.
    let mut jailed_sub = Agent::new(AgentConfig {
        cwd: dir.path().to_path_buf(),
        delegated: true,
        read_only: true,
        sandbox: hrdr_tools::SandboxMode::Jail,
        subagents: false,
        ..Default::default()
    })
    .unwrap();
    register_subagent_peer_tools(&mut jailed_sub, live, 2);
    let jailed_names: Vec<String> = jailed_sub.tools().into_iter().map(|(n, _)| n).collect();
    assert!(!jailed_names.iter().any(|n| n == "session_list"));
    assert!(!jailed_names.iter().any(|n| n == "session_message"));
}

#[test]
fn a_resolved_cwd_is_used_as_the_agent_policy_root() {
    let work = tempfile::tempdir().unwrap();
    let chosen = work.path().join("chosen");
    let elsewhere = work.path().join("elsewhere");
    std::fs::create_dir_all(&chosen).unwrap();
    std::fs::create_dir_all(&elsewhere).unwrap();
    let link = work.path().join("swap");
    if !hrdr_test_support::symlink_or_skip(&elsewhere, &link) {
        return;
    }
    let canonical = hrdr_tools::canonicalize_nearest(&chosen);
    let agent = Agent::new(AgentConfig {
        base_url: "http://127.0.0.1:9/v1".to_string(),
        model: "local://m".parse().unwrap(),
        cwd: link,
        resolved_cwd: Some(canonical.clone()),
        sandbox: hrdr_tools::SandboxMode::Write,
        ..Default::default()
    })
    .unwrap();
    assert_eq!(agent.ctx.resolved_cwd, canonical);
    assert_eq!(
        agent.ctx.sandbox.writable_roots.first(),
        Some(&canonical),
        "the policy roots at the validated canonical cwd, not the swapped link target"
    );
}

#[tokio::test]
async fn a_restored_subagent_roots_its_policy_at_the_validated_cwd() {
    let work = tempfile::tempdir().unwrap();
    let session = work.path().join("session");
    let sub = session.join("sub");
    let sub_dir = work.path().join("subagents");
    std::fs::create_dir_all(&sub).unwrap();
    let base_url = "http://127.0.0.1:9/v1";
    let parent_cfg = AgentConfig {
        base_url: base_url.to_string(),
        model: "local://m".parse().unwrap(),
        cwd: hrdr_tools::canonicalize_nearest(&session),
        sandbox: hrdr_tools::SandboxMode::Write,
        ..Default::default()
    };
    let recorded = hrdr_tools::canonical_cwd(&sub).unwrap();
    let (record, saved) = write_settled_subagent_fixture(
        &sub_dir,
        &hrdr_tools::canonicalize_nearest(&session),
        "000-explore",
        &recorded,
        base_url,
        32,
        "inspect",
        "done",
    );
    let parent = Agent::new(parent_cfg.clone()).unwrap();
    parent
        .restore_subagent_run(&parent_cfg, &record, &saved, Some(&sub_dir), work.path())
        .expect("the restored run registers");
    let restored = parent
        .registry
        .with(|v| {
            v.iter()
                .find(|e| e.restored.is_some())
                .and_then(|e| e.agent.clone())
        })
        .expect("the restored run is live");
    let restored = restored.lock().await;
    let expected = hrdr_tools::canonicalize_nearest(&sub);
    assert_eq!(restored.ctx.resolved_cwd, expected);
    assert_eq!(restored.ctx.cwd, recorded);
    assert_eq!(restored.ctx.sandbox.mode, hrdr_tools::SandboxMode::Read);
    assert_eq!(
        restored.ctx.sandbox.readable_roots.first(),
        Some(&expected),
        "the restored sandbox policy roots reads at the validated cwd"
    );
    assert_eq!(
        restored.ctx.sandbox.writable_roots, restored.ctx.sandbox.cache_roots,
        "read mode's only writable root is its private cache root"
    );
    assert!(
        restored.ctx.sandbox.project_writable_roots().is_empty(),
        "read mode never grants the restored workspace as writable"
    );
    assert!(
        !restored
            .ctx
            .sandbox
            .writable_roots
            .iter()
            .any(|r| r.starts_with(&expected)),
        "no writable root may sit inside the audited cwd"
    );
}

#[test]
fn agent_config_is_read_only_reflects_profile_and_jail() {
    let base = AgentConfig {
        sandbox: hrdr_tools::SandboxMode::Write,
        ..Default::default()
    };
    let write = crate::config_for_agent_profile(
        &base,
        &crate::SubagentProfile {
            name: "coder".into(),
            read_only: Some(false),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        !write.is_read_only(),
        "a write-capable profile derives write capability from the profile"
    );
    let read = crate::config_for_agent_profile(
        &base,
        &crate::SubagentProfile {
            name: "explorer".into(),
            read_only: Some(true),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        read.is_read_only(),
        "a read-only profile derives read-only from the profile"
    );
    let mut jailed = base.clone();
    jailed.sandbox = hrdr_tools::SandboxMode::Jail;
    assert!(
        jailed.is_read_only(),
        "jail is always read-only without read_only: true"
    );
}

#[tokio::test]
async fn a_restored_run_cannot_widen_past_a_read_only_or_jailed_parent() {
    let server = crate::mock_server::MockServer::start_with_body_hook(
        vec![crate::mock_server::MockResp::Sse(vec![
            crate::mock_server::text_chunk("c1", "follow-up complete"),
            crate::mock_server::stop_chunk("c1"),
            "[DONE]".to_string(),
        ])],
        |_, _| {},
    )
    .await;
    let work = tempfile::tempdir().unwrap();
    let sub_dir = work.path().join("subagents");
    let base_url = server.base_url();
    let (record, saved) = write_settled_subagent_fixture(
        &sub_dir,
        work.path(),
        "000-explore",
        work.path(),
        &base_url,
        41,
        "inspect",
        "done",
    );
    let mut tampered = record.clone();
    tampered.read_only = false;
    tampered.allowed_tools = None;
    tampered.sandbox = hrdr_tools::SandboxMode::None;
    let parent = AgentConfig {
        base_url: base_url.to_string(),
        model: "local://m".parse().unwrap(),
        cwd: work.path().to_path_buf(),
        sandbox: hrdr_tools::SandboxMode::Write,
        ..Default::default()
    };
    let mut read_only_parent = parent.clone();
    read_only_parent.read_only = true;
    let err = rebuild(
        &read_only_parent,
        &hrdr_tools::canonicalize_nearest(&read_only_parent.cwd),
        &tampered,
        &saved,
    )
    .err()
    .expect("a tampered write flag cannot widen past a read-only parent");
    assert!(err.contains("read-only"), "{err}");
    let mut jailed_parent = parent.clone();
    jailed_parent.sandbox = hrdr_tools::SandboxMode::Jail;
    let err = rebuild(
        &jailed_parent,
        &hrdr_tools::canonicalize_nearest(&jailed_parent.cwd),
        &tampered,
        &saved,
    )
    .err()
    .expect("a tampered write flag cannot widen past jail");
    assert!(err.contains("jailed"), "{err}");
    let mut write_record = record.clone();
    write_record.read_only = false;
    write_record.allowed_tools = None;
    write_record.sandbox = hrdr_tools::SandboxMode::Write;
    let agent = rebuild(
        &parent,
        &hrdr_tools::canonicalize_nearest(&parent.cwd),
        &write_record,
        &saved,
    )
    .expect("a write-capable config restores a write-capable run");
    assert!(!agent.read_only());

    // a tampered write flag on a jailed record cannot widen past jail,
    // even under a writable, non-jailed parent: it restores read-only, saves a
    // read-only snapshot, and takes a read-only slot when steered.
    let mut jailed_tampered = record.clone();
    jailed_tampered.read_only = false;
    jailed_tampered.allowed_tools = None;
    jailed_tampered.sandbox = hrdr_tools::SandboxMode::Jail;
    let mut restore_parent_cfg = parent.clone();
    restore_parent_cfg.max_readonly_subagents = Some(1);
    let parent_agent = Agent::new(restore_parent_cfg.clone()).unwrap();
    let (live_key, bg_id) = parent_agent
        .restore_subagent_run(
            &restore_parent_cfg,
            &jailed_tampered,
            &saved,
            Some(&sub_dir),
            work.path(),
        )
        .expect("a tampered jailed record restores read-only")
        .expect("the restored run registers");
    let restored = parent_agent
        .registry
        .with(|v| {
            v.iter()
                .find(|e| e.key == live_key)
                .and_then(|e| e.agent.clone())
        })
        .expect("the restored run is live");
    assert!(
        restored.lock().await.read_only(),
        "a jailed record restores read-only even with read_only: false on disk"
    );

    let held = parent_agent
        .subagent_slots
        .acquire(false, Some(1), &slot_tree(&parent_agent.ctx.resolved_cwd))
        .expect("the only read-only slot");
    let steer = crate::session_tools::SessionMessageTool {
        live: parent_agent.registry.clone(),
        caller: crate::session_tools::CallerRole::Main,
        max_attachment_bytes: None,
    };
    let ctx = hrdr_tools::ToolContext::new(work.path().to_path_buf());
    hrdr_tools::Tool::execute(
        &steer,
        serde_json::json!({
            "target": format!("task#{bg_id}"),
            "message": "follow up on the audited code"
        }),
        &ctx,
    )
    .await
    .expect("the retained jailed run is steerable");
    for _ in 0..30 {
        let ran = parent_agent
            .ctx
            .background_tasks
            .lock()
            .unwrap()
            .iter()
            .any(|t| t.id == bg_id && t.result.is_some());
        assert!(
            !ran,
            "a read-only restored run must wait for the read-only slot"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    drop(held);
    let mut settled = false;
    for _ in 0..300 {
        if parent_agent
            .ctx
            .background_tasks
            .lock()
            .unwrap()
            .iter()
            .any(|t| t.id == bg_id && t.done && t.result.is_some())
        {
            settled = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(settled, "the steered run settles after the slot is freed");
    let snapshot_path = sub_dir.join("000-explore.json");
    let saved_after = crate::Session::load_path(&snapshot_path, true)
        .expect("the restored run's snapshot is readable");
    assert!(
        saved_after.state.read_only,
        "the restored run's snapshot records read_only: true"
    );
}

/// A restored write-capable run waits for its TREE when steered, even with
/// room left under the cap: another writer holds the same tree, so letting
/// the continuation in would put two writers in one tree — exactly what the
/// tree rule exists to prevent. The wait ends when the holder lets go.
#[tokio::test]
async fn a_restored_writer_waits_for_its_tree_while_the_cap_has_room() {
    let server = crate::mock_server::MockServer::start_with_body_hook(
        vec![crate::mock_server::MockResp::Sse(vec![
            crate::mock_server::text_chunk("c1", "follow-up complete"),
            crate::mock_server::stop_chunk("c1"),
            "[DONE]".to_string(),
        ])],
        |_, _| {},
    )
    .await;
    let work = tempfile::tempdir().unwrap();
    let sub_dir = work.path().join("subagents");
    let base_url = server.base_url();
    let (record, saved) = write_settled_subagent_fixture(
        &sub_dir,
        work.path(),
        "000-coder",
        work.path(),
        &base_url,
        41,
        "inspect",
        "done",
    );
    let mut write_record = record.clone();
    write_record.read_only = false;
    write_record.allowed_tools = None;
    write_record.sandbox = hrdr_tools::SandboxMode::Write;
    let parent_cfg = AgentConfig {
        base_url: base_url.to_string(),
        model: "local://m".parse().unwrap(),
        cwd: work.path().to_path_buf(),
        sandbox: hrdr_tools::SandboxMode::Write,
        // Room for a second writer: what blocks the continuation below is
        // its tree, not the cap.
        max_write_subagents: Some(2),
        ..Default::default()
    };
    let parent_agent = Agent::new(parent_cfg.clone()).unwrap();
    let (live_key, bg_id) = parent_agent
        .restore_subagent_run(
            &parent_cfg,
            &write_record,
            &saved,
            Some(&sub_dir),
            work.path(),
        )
        .expect("a write-capable record restores")
        .expect("the restored run registers");
    let restored = parent_agent
        .registry
        .with(|v| {
            v.iter()
                .find(|e| e.key == live_key)
                .and_then(|e| e.agent.clone())
        })
        .expect("the restored run is live");
    assert!(
        !restored.lock().await.read_only(),
        "the restored run is write-capable"
    );

    // Another writer holds the run's own tree; the cap still has room.
    let held = parent_agent
        .subagent_slots
        .acquire(true, Some(2), &slot_tree(&parent_agent.ctx.resolved_cwd))
        .expect("the tree's first writer");
    assert_eq!(
        parent_agent.subagent_slots.live(true),
        1,
        "one writer live under a cap of two: the cap has room"
    );

    let steer = crate::session_tools::SessionMessageTool {
        live: parent_agent.registry.clone(),
        caller: crate::session_tools::CallerRole::Main,
        max_attachment_bytes: None,
    };
    let ctx = hrdr_tools::ToolContext::new(work.path().to_path_buf());
    hrdr_tools::Tool::execute(
        &steer,
        serde_json::json!({
            "target": format!("task#{bg_id}"),
            "message": "write the fix"
        }),
        &ctx,
    )
    .await
    .expect("the restored run is steerable");
    for _ in 0..30 {
        let ran = parent_agent
            .ctx
            .background_tasks
            .lock()
            .unwrap()
            .iter()
            .any(|t| t.id == bg_id && t.result.is_some());
        assert!(
            !ran,
            "a restored writer must wait for its tree although the cap has room"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    drop(held);
    let mut settled = false;
    for _ in 0..300 {
        if parent_agent
            .ctx
            .background_tasks
            .lock()
            .unwrap()
            .iter()
            .any(|t| t.id == bg_id && t.done && t.result.is_some())
        {
            settled = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(settled, "the steered run settles once its tree is free");
}

fn register_main_for_peer_test(live: &AgentRegistry) -> Arc<Mailbox> {
    let main_agent = AgentHandle::new(Agent::new(AgentConfig::default()).unwrap());
    let main_mailbox = Mailbox::new();
    live.register_session(
        main_agent,
        Arc::clone(&main_mailbox),
        "m".into(),
        None,
        String::new(),
        AgentUsage::default(),
    );
    main_mailbox
}

async fn start_test_messaging(
    ipc_root: &std::path::Path,
    session_id: &str,
    session_name: &str,
    cwd: &str,
) -> (Arc<crate::messaging::Messaging>, Arc<Mailbox>) {
    let dir = hrdr_tools::local_ipc::UserDirectory::open_in(ipc_root).unwrap();
    let mailbox = Mailbox::new();
    let install_key = Arc::new(crate::messaging::InstallKey::generate());
    let runtime = crate::messaging::Messaging::start_with_install_key(
        dir,
        session_id.to_string(),
        session_name.to_string(),
        cwd.to_string(),
        Arc::clone(&mailbox),
        install_key,
    )
    .await
    .unwrap();
    (Arc::new(runtime), mailbox)
}

#[tokio::test]
async fn subagent_tools_expose_main_only_without_peer_access_and_refuse_cross_session_fields() {
    use hrdr_tools::Tool;

    let ipc_root = hrdr_test_support::ipc_tempdir();
    let (rt_a, _mb_a) =
        start_test_messaging(ipc_root.path(), "session-a", "backend", "/repo-a").await;
    let (rt_b, mb_b) =
        start_test_messaging(ipc_root.path(), "session-b", "frontend", "/repo-b").await;

    let live_a = AgentRegistry::new();
    let main_mb = register_main_for_peer_test(&live_a);
    let (_tx, rx) = tokio::sync::watch::channel(Some(Arc::clone(&rt_a)));
    live_a.set_cross_session_messaging(Some(crate::CrossSessionPeerContext {
        messaging: rx,
        peer_discovery: None,
        remote: None,
    }));
    let key_sub = register_peer_test_entry(&live_a, 21, "worker");

    let ctx = hrdr_tools::ToolContext::new(ipc_root.path().to_path_buf());
    let sessions = crate::session_tools::SessionListTool {
        live: live_a.clone(),
        caller: crate::session_tools::CallerRole::Subagent { key: key_sub },
    };
    let msg_tool = crate::session_tools::SessionMessageTool {
        live: live_a.clone(),
        caller: crate::session_tools::CallerRole::Subagent { key: key_sub },
        max_attachment_bytes: None,
    };

    let listed = sessions.execute(serde_json::json!({}), &ctx).await.unwrap();
    assert!(
        listed.contains("Peer access is not granted"),
        "ungranted sub-agent must get refusal notice: {listed}"
    );
    assert!(
        listed.contains("\"target\": \"main\""),
        "main is always listed: {listed}"
    );
    assert!(
        !listed.contains("session-b"),
        "sub-agent session_list never exposes cross-session peers: {listed}"
    );

    // target main works without peer access.
    let sent = msg_tool
        .execute(
            serde_json::json!({"target": "main", "message": "status from worker"}),
            &ctx,
        )
        .await
        .unwrap();
    let sent_json: serde_json::Value = serde_json::from_str(&sent).unwrap();
    assert_eq!(sent_json["status"], "accepted");
    assert_eq!(sent_json["target"], "main");
    let to_main = main_mb.try_recv().expect("own main receives the message");
    assert!(matches!(
        &to_main.from,
        crate::Origin::Peer(_, crate::PeerKind::SubagentToMain)
    ));

    // Cross-session fields are refused at the role boundary, never delivered.
    let err = msg_tool
        .execute(
            serde_json::json!({
                "session_id": "session-b",
                "cwd": "/repo-b",
                "message": "should be refused",
            }),
            &ctx,
        )
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("cross-session field `session_id`"),
        "unexpected error: {err}"
    );
    assert!(mb_b.is_empty());
    let _ = rt_a.close().await;
    let _ = rt_b.close().await;
}

#[tokio::test]
async fn granted_subagent_lists_siblings_and_messages_sibling_and_main_but_never_cross_session() {
    use hrdr_tools::Tool;

    let ipc_root = hrdr_test_support::ipc_tempdir();
    let (rt_a, _mb_a) =
        start_test_messaging(ipc_root.path(), "session-a", "backend", "/repo-a").await;
    let (rt_b, mb_b) =
        start_test_messaging(ipc_root.path(), "session-b", "frontend", "/repo-b").await;

    let live_a = AgentRegistry::new();
    let main_mb_a = register_main_for_peer_test(&live_a);
    let (_tx, rx) = tokio::sync::watch::channel(Some(Arc::clone(&rt_a)));
    live_a.set_cross_session_messaging(Some(crate::CrossSessionPeerContext {
        messaging: rx,
        peer_discovery: None,
        remote: None,
    }));
    let key_sub = register_peer_test_entry(&live_a, 21, "researcher");
    let _key_sib = register_peer_test_entry(&live_a, 22, "coder");

    let ctx = hrdr_tools::ToolContext::new(ipc_root.path().to_path_buf());
    let grant_tool = TaskPeerAccessTool {
        live: live_a.clone(),
    };
    grant_tool
        .execute(serde_json::json!({"id": 21, "grant": true}), &ctx)
        .await
        .unwrap();

    let sessions = crate::session_tools::SessionListTool {
        live: live_a.clone(),
        caller: crate::session_tools::CallerRole::Subagent { key: key_sub },
    };
    let msg_tool = crate::session_tools::SessionMessageTool {
        live: live_a.clone(),
        caller: crate::session_tools::CallerRole::Subagent { key: key_sub },
        max_attachment_bytes: None,
    };

    // Lists main and same-session sibling, never cross-session peers.
    let listed = sessions.execute(serde_json::json!({}), &ctx).await.unwrap();
    assert!(
        listed.contains("task#22") && listed.contains("coder"),
        "must list same-session sibling: {listed}"
    );
    assert!(
        listed.contains("\"target\": \"main\""),
        "must list main: {listed}"
    );
    assert!(
        !listed.contains("session-b"),
        "sub-agent must never list cross-session peers: {listed}"
    );

    // Cross-session message is refused at the role boundary.
    let err = msg_tool
        .execute(
            serde_json::json!({
                "session_id": "session-b",
                "cwd": "/repo-b",
                "message": "api schema bumped to v3",
            }),
            &ctx,
        )
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("cross-session field `session_id`"),
        "unexpected error: {err}"
    );
    assert!(mb_b.is_empty(), "nothing reaches the other session");
    let (main_events, _) = live_a.events_since(crate::MAIN_KEY, 0).unwrap();
    assert!(main_events.is_empty());

    // Sibling DM works and carries the sibling-to-sibling trust scenario.
    let sent = msg_tool
        .execute(
            serde_json::json!({"target": "task#22", "message": "schema settled"}),
            &ctx,
        )
        .await
        .unwrap();
    let sent_json: serde_json::Value = serde_json::from_str(&sent).unwrap();
    assert_eq!(sent_json["status"], "accepted");
    assert_eq!(sent_json["target"], "task#22");
    let sib_inbox = live_a.drain_pending(_key_sib);
    assert_eq!(sib_inbox.len(), 1);
    assert!(matches!(
        &sib_inbox[0].from,
        crate::Origin::Peer(id, crate::PeerKind::SiblingToSibling)
            if id.agent == "task#21" && id.session_name == "researcher"
    ));
    assert_eq!(sib_inbox[0].body.sent, "schema settled");

    // Self-DM is rejected.
    let self_err = msg_tool
        .execute(
            serde_json::json!({"target": "task#21", "message": "talking to myself"}),
            &ctx,
        )
        .await
        .unwrap_err();
    assert!(self_err.to_string().contains("yourself"), "{self_err}");

    // Main receives a subagent-to-main verified message.
    let to_main = msg_tool
        .execute(
            serde_json::json!({"target": "main", "message": "finished research"}),
            &ctx,
        )
        .await
        .unwrap();
    let to_main_json: serde_json::Value = serde_json::from_str(&to_main).unwrap();
    assert_eq!(to_main_json["status"], "accepted");
    assert_eq!(to_main_json["target"], "main");
    let main_msg = main_mb_a.try_recv().expect("main receives the message");
    assert!(matches!(
        &main_msg.from,
        crate::Origin::Peer(id, crate::PeerKind::SubagentToMain)
            if id.agent == "task#21" && id.session_name == "researcher"
    ));
    let (main_events, _) = live_a.events_since(crate::MAIN_KEY, 0).unwrap();
    assert!(matches!(
        main_events.last(),
        Some(AgentEvent::PeerRelayed { from, to, text })
            if from == "task#21" && to == "main" && text == "finished research"
    ));

    let _ = rt_a.close().await;
    let _ = rt_b.close().await;
}

#[tokio::test]
async fn cross_session_messages_to_subagent_targets_are_refused_without_touching_mailboxes_or_attachments()
 {
    let ipc_root = hrdr_test_support::ipc_tempdir();
    let (rt_a, mb_a) =
        start_test_messaging(ipc_root.path(), "session-a", "backend", "/repo-a").await;
    let (rt_b, _mb_b) =
        start_test_messaging(ipc_root.path(), "session-b", "frontend", "/repo-b").await;

    let live_a = AgentRegistry::new();
    let _main_mb_a = register_main_for_peer_test(&live_a);
    let key_granted = register_peer_test_entry(&live_a, 31, "researcher");
    let key_ungranted = register_peer_test_entry(&live_a, 32, "private-worker");
    assert!(live_a.set_peer_access(key_granted, true));
    let desc_a = rt_a.descriptor();

    // 1. A cross-session task# target is refused regardless of peer_access.
    for target in [
        "task#31",
        "task#41",
        "task#32",
        "task#999",
        "not-a-valid-agent",
    ] {
        let status = rt_b
            .send_as(
                &desc_a,
                None,
                target,
                crate::messaging::DEFAULT_CONTENT_TYPE,
                "direct to sub-agent".to_string(),
            )
            .await
            .unwrap();
        assert_eq!(
            status,
            crate::messaging::SendStatus::Unauthorized,
            "target {target} must be refused"
        );
        assert!(live_a.drain_pending(key_granted).is_empty());
        assert!(live_a.drain_pending(key_ungranted).is_empty());
        assert!(mb_a.is_empty(), "main mailbox untouched for {target}");
    }

    // 2. Session-rename control targeting a sub-agent is refused too.
    let status = rt_b
        .send_as(
            &desc_a,
            None,
            "task#31",
            crate::messaging::CONTENT_TYPE_SESSION_RENAME,
            r#"{"name":"hijack"}"#.to_string(),
        )
        .await
        .unwrap();
    assert_eq!(status, crate::messaging::SendStatus::Unauthorized);
    assert!(live_a.drain_pending(key_granted).is_empty());

    // 3. Attachment envelopes to a task target are refused before transfer.
    let attachment = crate::messaging::OutgoingAttachment::from_bytes(
        "report.txt",
        "text/plain",
        b"malware".to_vec(),
    )
    .unwrap();
    for target in ["task#31", "task#999"] {
        let status = rt_b
            .send_with_attachments_as(
                &desc_a,
                None,
                target,
                "with attachment".to_string(),
                std::slice::from_ref(&attachment),
            )
            .await
            .unwrap();
        assert_eq!(status, crate::messaging::SendStatus::Unauthorized);
        assert!(live_a.drain_pending(key_granted).is_empty());
        assert!(mb_a.is_empty());
    }
    let (main_events, _) = live_a.events_since(crate::MAIN_KEY, 0).unwrap();
    assert!(
        main_events.is_empty(),
        "no relay notice for refused targets"
    );

    let _ = rt_a.close().await;
    let _ = rt_b.close().await;
}

#[tokio::test]
async fn subagent_session_message_refuses_cross_session_fields_and_attachments_with_role_boundary_errors()
 {
    let dir = tempfile::tempdir().unwrap();
    let ctx = hrdr_tools::ToolContext::new(dir.path().to_path_buf());
    let live = AgentRegistry::new();
    let _main_mb = register_main_for_peer_test(&live);
    let key_a = register_peer_test_entry(&live, 41, "sender");
    let key_b = register_peer_test_entry(&live, 42, "sibling");
    assert!(live.set_peer_access(key_a, true));

    // Through the registry, as a model's call goes: its unknown-key check
    // must let these through to the role boundary's own refusals.
    let mut msg_tool = hrdr_tools::ToolRegistry::new();
    msg_tool.register(Arc::new(crate::session_tools::SessionMessageTool {
        live: live.clone(),
        caller: crate::session_tools::CallerRole::Subagent { key: key_a },
        max_attachment_bytes: None,
    }));

    for (field, value, message) in [
        ("peer", serde_json::json!("gpu-box"), "mixed peer"),
        (
            "session_id",
            serde_json::json!("other-session"),
            "mixed session_id",
        ),
        ("cwd", serde_json::json!("/repo"), "mixed cwd"),
    ] {
        let mut args = serde_json::json!({
            "target": "task#42",
            "message": message,
        });
        args[field] = value;
        let err = msg_tool
            .execute("session_message", args, &ctx)
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains(&format!("cross-session field `{field}`")),
            "field {field} must hit the role boundary: {err}"
        );
    }
    let err = msg_tool
        .execute(
            "session_message",
            serde_json::json!({
                "target": "task#42",
                "attachments": ["/tmp/example.txt"],
                "message": "mixed attachment",
            }),
            &ctx,
        )
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("does not accept `attachments`"),
        "{err}"
    );
    assert!(live.drain_pending(key_b).is_empty());

    // An empty `attachments` sends nothing extra, so it is not refused.
    msg_tool
        .execute(
            "session_message",
            serde_json::json!({
                "target": "task#42",
                "attachments": [],
                "message": "no attachment",
            }),
            &ctx,
        )
        .await
        .unwrap();
    assert_eq!(live.drain_pending(key_b).len(), 1);
}

#[tokio::test]
async fn cross_session_subagent_targets_are_refused_without_attachments_or_wake() {
    let ipc_root = hrdr_test_support::ipc_tempdir();
    let (rt_a, mb_a) =
        start_test_messaging(ipc_root.path(), "session-a", "backend", "/repo-a").await;
    let (rt_b, _mb_b) =
        start_test_messaging(ipc_root.path(), "session-b", "frontend", "/repo-b").await;

    let live_a = AgentRegistry::new();
    let _main_mb_a = register_main_for_peer_test(&live_a);
    let key_retained = register_peer_test_entry(&live_a, 51, "retained-worker");
    let key_ungranted = register_peer_test_entry(&live_a, 52, "ungranted-worker");

    let linger = Arc::new(tokio::sync::Notify::new());
    live_a.update(key_retained, |e| {
        e.running = false;
        e.done = true;
        e.retention.linger = Some(Arc::clone(&linger));
    });
    assert!(live_a.set_peer_access(key_retained, true));
    let desc_a = rt_a.descriptor();

    let status = rt_b
        .send_as(
            &desc_a,
            None,
            "task#51",
            crate::messaging::DEFAULT_CONTENT_TYPE,
            "wake up retained worker".to_string(),
        )
        .await
        .unwrap();
    assert_eq!(status, crate::messaging::SendStatus::Unauthorized);
    assert!(live_a.drain_pending(key_retained).is_empty());
    assert!(
        mb_a.is_empty(),
        "refused target must not touch MAIN_KEY mailbox"
    );
    let (main_events, _) = live_a.events_since(crate::MAIN_KEY, 0).unwrap();
    assert!(main_events.is_empty());

    // Attachment envelopes to granted, ungranted or missing sub-agents are
    // refused before begin_transfer (never AwaitingAttachments).
    let attachment = crate::messaging::OutgoingAttachment::from_bytes(
        "report.txt",
        "text/plain",
        b"diagnostic payload".to_vec(),
    )
    .unwrap();
    for target in ["task#51", "task#52", "task#999"] {
        let status = rt_b
            .send_with_attachments_as(
                &desc_a,
                None,
                target,
                "with attachment".to_string(),
                std::slice::from_ref(&attachment),
            )
            .await
            .unwrap();
        assert_eq!(status, crate::messaging::SendStatus::Unauthorized);
        assert!(live_a.drain_pending(key_retained).is_empty());
        assert!(live_a.drain_pending(key_ungranted).is_empty());
        assert!(mb_a.is_empty());
    }

    let _ = rt_a.close().await;
    let _ = rt_b.close().await;
}

/// A launch flag (`AgentConfig::sandbox_flag`) sets the mode of a restored
/// sub-agent in both directions:
/// - a recorded `Read` run restores as `None` / `Read` / `Jail` under `--yolo` /
///   `--sandbox write` / `--sandbox jail` flags (and `read_only` follows the
///   record);
/// - a recorded `None` run (weaker than a `Write` parent) restores under a
///   `write` flag — rank checks that refuse it without a flag do not refuse it
///   when a flag governs;
/// - a run originally in `jail` (with `read_only: false` on disk) restores
///   read-only (`effective_sandbox(flag, true)`) because jail made it read-only;
/// - `restore_subagent_run` registers `AgentEntry.sandbox` as the ACTUAL rebuilt
///   mode, not `record.sandbox`;
/// - a built-in `prisoner` record (`builtin_prisoner: true`, `sandbox: Jail`)
///   stays jailed under every flag, whereas a custom record of `jail` with
///   `builtin_prisoner: false` follows the flag.
#[tokio::test]
async fn a_launch_flag_sets_the_mode_of_a_restored_subagent() {
    use hrdr_tools::SandboxMode;
    let work = tempfile::tempdir().unwrap();
    let sub_dir = work.path().join("subagents");
    let base_url = "http://127.0.0.1:9/v1";

    for (recorded_mode, recorded_ro, flag) in [
        (SandboxMode::Read, true, SandboxMode::None),
        (SandboxMode::Read, true, SandboxMode::Write),
        (SandboxMode::Read, true, SandboxMode::Jail),
        (SandboxMode::None, false, SandboxMode::Write),
        (SandboxMode::None, false, SandboxMode::Read),
        (SandboxMode::Jail, false, SandboxMode::None),
        (SandboxMode::Jail, false, SandboxMode::Write),
    ] {
        let mut parent_cfg = AgentConfig {
            base_url: base_url.to_string(),
            model: "local://m".parse().unwrap(),
            cwd: work.path().to_path_buf(),
            sandbox: flag,
            session_sandbox: flag,
            sandbox_flag: Some(flag),
            ..Default::default()
        };
        // A write-capable record under a read-only parent still refuses.
        if recorded_ro {
            parent_cfg.read_only = true;
        }
        let (mut record, saved) = write_settled_subagent_fixture(
            &sub_dir,
            work.path(),
            "000-flagged",
            work.path(),
            base_url,
            71,
            "inspect",
            "done",
        );
        record.sandbox = recorded_mode;
        record.read_only = recorded_ro;

        let mut restored = rebuild(
            &parent_cfg,
            &hrdr_tools::canonicalize_nearest(work.path()),
            &record,
            &saved,
        )
        .unwrap_or_else(|e| {
            panic!("record {recorded_mode:?} (ro={recorded_ro}) under flag {flag:?} restores: {e}")
        });
        let expected_ro = recorded_ro || recorded_mode == SandboxMode::Jail;
        let expected_mode = crate::config::effective_sandbox(flag, expected_ro);
        assert_eq!(
            restored.sandbox_policy().mode,
            expected_mode,
            "record {recorded_mode:?} (ro={recorded_ro}) under flag {flag:?}"
        );
        assert_eq!(
            restored.read_only(),
            expected_ro || expected_mode == SandboxMode::Jail,
            "read_only posture kept"
        );
        let decl_notices: Vec<String> = restored
            .take_pending_notices()
            .into_iter()
            .filter(|n| n.contains("declares") || n.contains("overriding"))
            .collect();
        assert!(
            decl_notices.is_empty(),
            "a flag-resolved restore announces no profile declaration: {decl_notices:?}"
        );

        // Registry badge reflects actual mode via `restore_subagent_run` on a
        // non-read-only parent for write-capable records.
        if !recorded_ro {
            parent_cfg.read_only = false;
            let parent = Agent::new(parent_cfg.clone()).unwrap();
            let (live_key, _) = parent
                .restore_subagent_run(&parent_cfg, &record, &saved, Some(&sub_dir), work.path())
                .expect("flagged restore succeeds")
                .expect("registers a new entry");
            let badge = parent
                .registry
                .with(|v| v.iter().find(|e| e.key == live_key).map(|e| e.sandbox));
            assert_eq!(
                badge,
                Some(expected_mode),
                "AgentEntry.sandbox badge is the actual rebuilt mode, not record.sandbox ({recorded_mode:?})"
            );
        }
    }

    // Without a flag, a `None` record under a `Write` parent is still refused by
    // the rank check (unchanged no-flag rule).
    let write_parent = AgentConfig {
        base_url: base_url.to_string(),
        model: "local://m".parse().unwrap(),
        cwd: work.path().to_path_buf(),
        sandbox: SandboxMode::Write,
        ..Default::default()
    };
    let (mut weak_rec, saved) = write_settled_subagent_fixture(
        &sub_dir,
        work.path(),
        "000-weak",
        work.path(),
        base_url,
        72,
        "inspect",
        "done",
    );
    weak_rec.sandbox = SandboxMode::None;
    weak_rec.read_only = false;
    assert!(
        rebuild(
            &write_parent,
            &hrdr_tools::canonicalize_nearest(work.path()),
            &weak_rec,
            &saved,
        )
        .is_err(),
        "without a flag a weaker recorded mode still fails closed"
    );

    // A weaker record (`None`) also restores under a flag from a `Read`-mode
    // parent config (where no-flag rank checks would refuse `None` as weaker
    // than parent `Read`), proving the flag skips the record-vs-parent rank check.
    let read_parent_with_flag = AgentConfig {
        sandbox: SandboxMode::Read,
        session_sandbox: SandboxMode::Read,
        sandbox_flag: Some(SandboxMode::None),
        ..write_parent.clone()
    };
    let mut read_rec_weak = weak_rec.clone();
    read_rec_weak.sandbox = SandboxMode::None;
    read_rec_weak.read_only = false;
    read_rec_weak.allowed_tools = None;
    let restored_under_flag = rebuild(
        &read_parent_with_flag,
        &hrdr_tools::canonicalize_nearest(work.path()),
        &read_rec_weak,
        &saved,
    )
    .expect("a flag overrides record-vs-parent rank refusal");
    assert_eq!(restored_under_flag.sandbox_policy().mode, SandboxMode::None);
    let mut read_parent_no_flag = read_parent_with_flag.clone();
    read_parent_no_flag.sandbox_flag = None;
    assert!(
        rebuild(
            &read_parent_no_flag,
            &hrdr_tools::canonicalize_nearest(work.path()),
            &read_rec_weak,
            &saved,
        )
        .is_err(),
        "same parent without the flag refuses the weaker record"
    );

    // Built-in `prisoner` provenance keeps restored runs jailed under every flag,
    // while an ordinary `jail` record (`builtin_prisoner: false`) follows the flag.
    let none_flag_parent = AgentConfig {
        sandbox: SandboxMode::None,
        session_sandbox: SandboxMode::None,
        sandbox_flag: Some(SandboxMode::None),
        ..write_parent.clone()
    };
    for (builtin_prisoner, expected) in [(true, SandboxMode::Jail), (false, SandboxMode::None)] {
        let (mut rec, saved) = write_settled_subagent_fixture(
            &sub_dir,
            work.path(),
            "000-prisoner-provenance",
            work.path(),
            base_url,
            73,
            "audit",
            "clean",
        );
        rec.sandbox = SandboxMode::Jail;
        rec.read_only = true;
        rec.builtin_prisoner = Some(builtin_prisoner);
        rec.allowed_tools = None;
        let restored = rebuild(
            &none_flag_parent,
            &hrdr_tools::canonicalize_nearest(work.path()),
            &rec,
            &saved,
        )
        .expect("restores");
        assert_eq!(
            restored.sandbox_policy().mode,
            expected,
            "builtin_prisoner={builtin_prisoner} under --yolo"
        );
        assert!(restored.read_only(), "prisoner/jail record stays read-only");
    }
}

/// `a_trust_jail_cannot_be_overridden_by_a_stale_flag`: when the live parent is
/// jailed (a trust-gate or forced jail, or `apply_jail`), a stale non-jail
/// `sandbox_flag` on `parent_cfg` never overtakes it — restored runs come up
/// jailed, never unconfined, and a write-capable record under a jailed parent is
/// refused.
#[tokio::test]
async fn a_trust_jail_cannot_be_overridden_by_a_stale_flag() {
    use hrdr_tools::SandboxMode;
    let work = tempfile::tempdir().unwrap();
    let sub_dir = work.path().join("subagents");
    let base_url = "http://127.0.0.1:9/v1";

    // Build a real jailed parent (`apply_untrusted_jail` clears sandbox_flag on
    // the live agent's config, then simulate a caller passing a stale
    // `parent_cfg` whose `sandbox_flag` still holds `Some(None)`).
    let mut clean_parent = AgentConfig {
        base_url: base_url.to_string(),
        model: "local://m".parse().unwrap(),
        cwd: work.path().to_path_buf(),
        sandbox: SandboxMode::Jail,
        session_sandbox: SandboxMode::Jail,
        ..Default::default()
    };
    clean_parent.apply_jail();
    assert_eq!(clean_parent.sandbox_flag, None);
    let live_jailed_parent = Agent::new(clean_parent).unwrap();
    assert_eq!(live_jailed_parent.sandbox_policy().mode, SandboxMode::Jail);

    // Stale `parent_cfg` claims flag `none` while live parent is jailed.
    let mut stale_cfg = AgentConfig {
        base_url: base_url.to_string(),
        model: "local://m".parse().unwrap(),
        cwd: work.path().to_path_buf(),
        sandbox: SandboxMode::None,
        session_sandbox: SandboxMode::None,
        sandbox_flag: Some(SandboxMode::None),
        project_trusted: false,
        ..Default::default()
    };
    // Live agent's own sandbox_mode is Jail, so restore_subagent_run sets
    // `sandbox = Jail` on `effective_parent` and `rebuild_restored_agent`
    // ignores the stale non-jail `sandbox_flag`: a weaker `Read` record is
    // refused (never run unjailed or under `read`), and a `Jail` record
    // restores jailed.
    let (mut read_rec, saved) = write_settled_subagent_fixture(
        &sub_dir,
        work.path(),
        "000-stale-flag-read",
        work.path(),
        base_url,
        81,
        "look",
        "ok",
    );
    read_rec.sandbox = SandboxMode::Read;
    read_rec.read_only = true;
    read_rec.allowed_tools = None;

    let read_err = live_jailed_parent
        .restore_subagent_run(&stale_cfg, &read_rec, &saved, Some(&sub_dir), work.path())
        .expect_err("weaker record under jailed parent with stale flag must not restore");
    assert!(read_err.contains("sandbox"), "{read_err}");

    let mut jail_rec = read_rec.clone();
    jail_rec.sandbox = SandboxMode::Jail;
    jail_rec.transcript_stem = "000-stale-flag-jail".to_string();
    // Copy fixture files under the jail stem so `resolve_transcript` finds them.
    std::fs::copy(
        sub_dir.join("000-stale-flag-read.jsonl"),
        sub_dir.join("000-stale-flag-jail.jsonl"),
    )
    .unwrap();
    std::fs::copy(
        sub_dir.join("000-stale-flag-read.json"),
        sub_dir.join("000-stale-flag-jail.json"),
    )
    .unwrap();

    let (live_key, _) = live_jailed_parent
        .restore_subagent_run(&stale_cfg, &jail_rec, &saved, Some(&sub_dir), work.path())
        .expect("jail record restores under jailed live parent")
        .expect("registers");
    let entry_sandbox = live_jailed_parent
        .registry
        .with(|v| v.iter().find(|e| e.key == live_key).map(|e| e.sandbox))
        .expect("entry exists");
    assert_eq!(
        entry_sandbox,
        SandboxMode::Jail,
        "a restored sub-agent under a jailed live parent runs in jail despite stale flag"
    );
    let restored_handle = live_jailed_parent
        .registry
        .with(|v| {
            v.iter()
                .find(|e| e.key == live_key)
                .and_then(|e| e.agent.clone())
        })
        .expect("agent handle");
    assert_eq!(
        restored_handle.lock().await.sandbox_policy().mode,
        SandboxMode::Jail,
        "the restored agent is actually jailed, never unconfined"
    );

    // Direct `rebuild_restored_agent` with a jailed `parent_cfg` and stale flag:
    // parent_effective is Jail, so the non-jail flag is ignored and today's
    // no-flag checks apply (a `Jail` record rebuilds jailed; `Read` fails rank).
    stale_cfg.sandbox = SandboxMode::Jail;
    stale_cfg.session_sandbox = SandboxMode::Jail;
    let rebuilt = rebuild(
        &stale_cfg,
        &hrdr_tools::canonicalize_nearest(work.path()),
        &jail_rec,
        &saved,
    )
    .expect("jail record rebuilds under jailed parent");
    assert_eq!(rebuilt.sandbox_policy().mode, SandboxMode::Jail);
    assert!(
        rebuild(
            &stale_cfg,
            &hrdr_tools::canonicalize_nearest(work.path()),
            &read_rec,
            &saved,
        )
        .is_err(),
        "a weaker Read record under jailed parent is refused even with stale flag"
    );

    // A write-capable record still fails closed under a jailed parent.
    let mut write_rec = read_rec.clone();
    write_rec.read_only = false;
    write_rec.sandbox = SandboxMode::Write;
    let err = rebuild(
        &stale_cfg,
        &hrdr_tools::canonicalize_nearest(work.path()),
        &write_rec,
        &saved,
    )
    .err()
    .expect("write-capable record refused under jailed parent");
    assert!(
        err.contains("write-capable") || err.contains("read-only"),
        "{err}"
    );
}

/// The record as it is read from a session file: a jailed run with no
/// `builtin_prisoner` field predates it and keeps its jail under every flag,
/// as `true` does; only `false` lets a flag move it.
#[tokio::test]
async fn a_jailed_record_without_builtin_prisoner_stays_jailed_under_a_flag() {
    use hrdr_tools::SandboxMode;
    let work = tempfile::tempdir().unwrap();
    let base_url = "http://127.0.0.1:9/v1";
    let (mut record, saved) = write_settled_subagent_fixture(
        &work.path().join("subagents"),
        work.path(),
        "000-provenance",
        work.path(),
        base_url,
        91,
        "audit",
        "clean",
    );
    record.sandbox = SandboxMode::Jail;
    record.read_only = true;
    record.allowed_tools = None;
    record.builtin_prisoner = None;
    let absent = serde_json::to_string(&record).unwrap();
    assert!(!absent.contains("builtin_prisoner"), "{absent}");
    let with = |value: &str| {
        format!(
            "{},\"builtin_prisoner\":{value}}}",
            absent.strip_suffix('}').unwrap()
        )
    };

    for flag in [SandboxMode::None, SandboxMode::Write] {
        let parent_cfg = AgentConfig {
            base_url: base_url.to_string(),
            model: "local://m".parse().unwrap(),
            cwd: work.path().to_path_buf(),
            sandbox: flag,
            session_sandbox: flag,
            sandbox_flag: Some(flag),
            ..Default::default()
        };
        for (json, expected) in [
            (absent.clone(), SandboxMode::Jail),
            (with("true"), SandboxMode::Jail),
            // A read-only agent's `write` is `read`.
            (with("false"), crate::config::effective_sandbox(flag, true)),
        ] {
            let record: crate::PersistedSubagentRun = serde_json::from_str(&json).unwrap();
            let restored = rebuild(
                &parent_cfg,
                &hrdr_tools::canonicalize_nearest(work.path()),
                &record,
                &saved,
            )
            .expect("restores");
            assert_eq!(
                restored.sandbox_policy().mode,
                expected,
                "flag {flag:?}: {json}"
            );
        }
    }
}

/// A jailed parent refuses a write-capable record whatever flag it carries,
/// `--sandbox jail` included, as it refuses a fresh write-capable delegation.
#[tokio::test]
async fn a_jailed_parent_refuses_a_write_capable_record_under_every_flag() {
    use hrdr_tools::SandboxMode;
    let work = tempfile::tempdir().unwrap();
    let base_url = "http://127.0.0.1:9/v1";
    let (mut record, saved) = write_settled_subagent_fixture(
        &work.path().join("subagents"),
        work.path(),
        "000-writer",
        work.path(),
        base_url,
        92,
        "edit",
        "done",
    );
    record.sandbox = SandboxMode::Write;
    record.read_only = false;
    record.allowed_tools = None;

    for flag in [
        None,
        Some(SandboxMode::None),
        Some(SandboxMode::Write),
        Some(SandboxMode::Read),
        Some(SandboxMode::Jail),
    ] {
        let parent_cfg = AgentConfig {
            base_url: base_url.to_string(),
            model: "local://m".parse().unwrap(),
            cwd: work.path().to_path_buf(),
            sandbox: SandboxMode::Jail,
            session_sandbox: SandboxMode::Jail,
            sandbox_flag: flag,
            ..Default::default()
        };
        let error = rebuild(
            &parent_cfg,
            &hrdr_tools::canonicalize_nearest(work.path()),
            &record,
            &saved,
        )
        .err()
        .unwrap_or_else(|| panic!("flag {flag:?} restored a writer under a jailed parent"));
        assert!(
            error.contains("write-capable under a jailed parent"),
            "flag {flag:?}: {error}"
        );
    }
}

/// A flag that changes a restored run's mode keeps its recorded allow-list,
/// tools registered outside the default registry included.
#[tokio::test]
async fn a_flag_restore_keeps_allowed_tools_outside_the_default_registry() {
    use hrdr_tools::SandboxMode;
    let work = tempfile::tempdir().unwrap();
    let base_url = "http://127.0.0.1:9/v1";
    let (mut record, saved) = write_settled_subagent_fixture(
        &work.path().join("subagents"),
        work.path(),
        "000-skill",
        work.path(),
        base_url,
        93,
        "look",
        "done",
    );
    record.sandbox = SandboxMode::Read;
    record.read_only = true;
    record.allowed_tools = Some(vec!["read".to_string(), "skill".to_string()]);
    let parent_cfg = AgentConfig {
        base_url: base_url.to_string(),
        model: "local://m".parse().unwrap(),
        cwd: work.path().to_path_buf(),
        sandbox: SandboxMode::None,
        session_sandbox: SandboxMode::None,
        sandbox_flag: Some(SandboxMode::None),
        ..Default::default()
    };
    let restored = rebuild(
        &parent_cfg,
        &hrdr_tools::canonicalize_nearest(work.path()),
        &record,
        &saved,
    )
    .expect("restores");
    let mut tools: Vec<String> = restored.tools().into_iter().map(|(n, _)| n).collect();
    tools.sort();
    assert_eq!(tools, ["read", "skill"]);
}

/// A record whose stem is not one writer-minted `NNN-<slug>` file name is
/// refused: a restore fails closed instead of joining a path that would leave
/// the session directory.
#[tokio::test]
async fn restore_refuses_a_traversing_transcript_stem() {
    let work = tempfile::tempdir().unwrap();
    let session_dir = work.path().join("session");
    let sub_dir = session_dir.join("subagents");
    std::fs::create_dir_all(&session_dir).unwrap();
    let base_url = "http://127.0.0.1:9/v1";
    let parent_cfg = AgentConfig {
        base_url: base_url.to_string(),
        model: "local://m".parse().unwrap(),
        cwd: work.path().to_path_buf(),
        sandbox: hrdr_tools::SandboxMode::Write,
        ..Default::default()
    };
    let (mut record, saved) = write_settled_subagent_fixture(
        &sub_dir,
        work.path(),
        "000-explore",
        work.path(),
        base_url,
        41,
        "inspect auth",
        "done",
    );
    // A valid snapshot one level above the session dir, where an unvalidated
    // join of `../escape` would land.
    crate::Session::new(crate::SessionState {
        name: "escaped".into(),
        model: "local://m".parse().unwrap(),
        messages: vec![crate::Message::user("escaped")],
        ..Default::default()
    })
    .save_to_path(&work.path().join("escape.json"), true)
    .unwrap();
    record.transcript_dir = crate::SessionRelativePath::default();
    record.transcript_stem = "../escape".to_string();
    assert_eq!(
        record.resolve_transcript(&session_dir),
        None,
        "the traversing stem resolves no transcript"
    );
    assert!(
        matches!(record.load(&session_dir, true), Ok(None)),
        "the traversing stem loads as gone"
    );

    let parent = Agent::new(parent_cfg.clone()).unwrap();
    let err = parent
        .restore_subagent_run(&parent_cfg, &record, &saved, Some(&sub_dir), &session_dir)
        .expect_err("an invalid stem must fail closed");
    assert!(err.contains("invalid transcript stem"), "{err}");
}

#[tokio::test]
async fn a_saved_run_holds_no_endpoint_credential_and_restores_with_the_configured_one() {
    let work = tempfile::tempdir().unwrap();
    let base_url = "http://127.0.0.1:9/v1?key=fake-query-key";
    let parent_cfg = AgentConfig {
        base_url: base_url.to_string(),
        model: "local://m".parse().unwrap(),
        cwd: work.path().to_path_buf(),
        sandbox: hrdr_tools::SandboxMode::Write,
        ..Default::default()
    };
    let (record, saved) = write_settled_subagent_fixture(
        &work.path().join("subagents"),
        work.path(),
        "000-explore",
        work.path(),
        base_url,
        7,
        "inspect auth",
        "found bug in auth.rs",
    );
    let json = serde_json::to_string(&record).unwrap();
    assert!(!json.contains("fake-query-key"), "{json}");
    let loaded: crate::PersistedSubagentRun = serde_json::from_str(&json).unwrap();

    let restored = rebuild(
        &parent_cfg,
        &hrdr_tools::canonicalize_nearest(&parent_cfg.cwd),
        &loaded,
        &saved,
    )
    .expect("the saved run restores");
    assert_eq!(restored.resolved().base_url(), base_url);
}

/// A session with providers `a` and `b` at these endpoints, each with a key of
/// its own, launched on `a`.
fn two_keyed_providers(work: &std::path::Path, a: &str, b: &str) -> AgentConfig {
    AgentConfig {
        base_url: a.to_string(),
        api_key: Some("fake-a-api".to_string()),
        model: "a://m".parse().unwrap(),
        providers: [("a", a, "fake-a-api"), ("b", b, "fake-b-api")]
            .into_iter()
            .map(|(name, url, key)| {
                let mut provider = crate::config::provider_config(url);
                provider.api_key = Some(key.to_string());
                (name.to_string(), provider)
            })
            .collect(),
        cwd: work.to_path_buf(),
        sandbox: hrdr_tools::SandboxMode::Write,
        ..Default::default()
    }
}

/// A settled run of `model`, recorded on `base_url`, as a session file loads it.
fn saved_run(
    work: &std::path::Path,
    model: &str,
    base_url: &str,
) -> (crate::PersistedSubagentRun, crate::Session) {
    let (mut record, saved) = write_settled_subagent_fixture(
        &work.join("subagents"),
        work,
        "000-explore",
        work,
        base_url,
        7,
        "inspect auth",
        "found bug in auth.rs",
    );
    record.model = model.parse().unwrap();
    let json = serde_json::to_string(&record).unwrap();
    (serde_json::from_str(&json).unwrap(), saved)
}

#[tokio::test]
async fn a_run_of_another_provider_never_takes_the_parents_url() {
    let work = tempfile::tempdir().unwrap();
    let a = "http://127.0.0.1:9/v1";
    let b = "http://127.0.0.1:9/v1?key=fake-b-key";
    let parent_cfg = two_keyed_providers(work.path(), a, b);
    let (record, saved) = saved_run(work.path(), "b://m", b);

    let restored = rebuild(
        &parent_cfg,
        &hrdr_tools::canonicalize_nearest(work.path()),
        &record,
        &saved,
    )
    .expect("b is configured");
    assert_eq!(restored.resolved().base_url(), b);
    assert_eq!(restored.resolved().api_key(), Some("fake-b-api"));
}

#[tokio::test]
async fn a_run_takes_its_own_providers_key_at_a_shared_url() {
    let work = tempfile::tempdir().unwrap();
    let url = "http://127.0.0.1:9/v1";
    let parent_cfg = two_keyed_providers(work.path(), url, url);
    let (record, saved) = saved_run(work.path(), "b://m", url);

    let restored = rebuild(
        &parent_cfg,
        &hrdr_tools::canonicalize_nearest(work.path()),
        &record,
        &saved,
    )
    .expect("b is configured");
    assert_eq!(restored.resolved().api_key(), Some("fake-b-api"));
}

#[tokio::test]
async fn a_restore_after_a_model_switch_keeps_the_runs_own_provider() {
    let work = tempfile::tempdir().unwrap();
    let a = "http://127.0.0.1:9/v1?key=fake-a-key";
    let b = "http://127.0.0.1:9/v1?key=fake-b-key";
    let launch_cfg = two_keyed_providers(work.path(), a, b);
    let (record, saved) = saved_run(work.path(), "a://m", a);
    // The live agent has moved to `b`; the config it is handed has not.
    let mut switched = launch_cfg.clone();
    switched.model = "b://m".parse().unwrap();
    switched.base_url = b.to_string();
    switched.api_key = Some("fake-b-api".to_string());
    let parent = Agent::new(switched).unwrap();

    let (live_key, _) = parent
        .restore_subagent_run(
            &launch_cfg,
            &record,
            &saved,
            Some(&work.path().join("subagents")),
            work.path(),
        )
        .expect("restore succeeds")
        .expect("restored run registers");
    let restored = parent
        .registry
        .with(|entries| {
            entries
                .iter()
                .find(|e| e.key == live_key)
                .and_then(|e| e.agent.clone())
        })
        .expect("a live agent");
    let restored = restored.lock().await;
    assert_eq!(restored.resolved().base_url(), a);
    assert_eq!(restored.resolved().api_key(), Some("fake-a-api"));
}

#[tokio::test]
async fn a_run_whose_endpoint_cannot_be_identified_is_refused() {
    let work = tempfile::tempdir().unwrap();
    let a = "http://127.0.0.1:9/v1";
    let parent_cfg = two_keyed_providers(work.path(), a, a);
    // The parent's host and path, with a query of its own.
    let recorded = "http://127.0.0.1:9/v1?key=fake-gone-key";
    let (record, saved) = saved_run(work.path(), "gone://m", recorded);

    let error = rebuild(
        &parent_cfg,
        &hrdr_tools::canonicalize_nearest(work.path()),
        &record,
        &saved,
    )
    .err()
    .expect("nothing says where the run was");
    assert!(error.contains("'gone' is not configured"), "{error}");
}
