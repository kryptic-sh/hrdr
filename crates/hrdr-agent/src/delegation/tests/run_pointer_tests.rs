use super::super::*;
use hrdr_tools::Tool;

/// A transcript dir can hold runs the session file never recorded (a crash
/// before the save), so a new run mints past the ids already there rather
/// than `create` onto one and walk forward from a collision.
#[test]
fn the_file_id_counter_walks_past_the_runs_already_on_disk() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("000-a.jsonl"), "").unwrap();
    std::fs::write(dir.path().join("007-b.jsonl"), "").unwrap();
    std::fs::write(dir.path().join("007-b.json"), "{}").unwrap();

    let ids = hrdr_tools::SessionIds::new();
    let (id, log) = mint_subagent_run(&ids, Some(dir.path()), "next");
    let log = log.expect("a free id in a writable dir");
    assert_eq!(
        log.path().file_stem().and_then(|s| s.to_str()),
        Some("008-next"),
        "the id after the highest one on disk"
    );
    assert_eq!(id, 8, "the run's id is its transcript number");
}

/// An `agent` call can finish spawning after its agent was replaced: the run it
/// publishes then is aborted, as nothing could stop it later.
#[tokio::test]
async fn a_spawn_by_a_replaced_agent_keeps_no_worker() {
    let dir = tempfile::tempdir().unwrap();
    let live = AgentRegistry::new();
    let handles = bg_handles();
    let slots = Arc::new(SubagentSlots::default());
    let slot = slots.acquire(false, 1).expect("a free read-only slot");
    live.background_gate().close();
    // Accepts and never answers: a worker that goes on stays in its request.
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();

    spawn_background(
        AgentConfig {
            cwd: dir.path().to_path_buf(),
            base_url: format!("http://{}/v1", silent.local_addr().unwrap()),
            read_only: true,
            sandbox: hrdr_tools::SandboxMode::Read,
            ..Default::default()
        },
        "look".to_string(),
        Vec::new(),
        "sub-task".to_string(),
        None,
        slot,
        Arc::clone(&slots),
        1,
        &Default::default(),
        &handles,
        Arc::new(std::sync::Mutex::new(0.0)),
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
        None,
        None,
        live,
        false,
    )
    .await
    .expect("the spawn returns its acknowledgement");

    assert!(handles.lock().unwrap().is_empty());
    // An aborted worker drops its slot; a detached one would keep it.
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while slots.live(false) > 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the worker is aborted");
}

/// A background spawn records the run it just started, naming the very
/// transcript file it opened — the pointer a session save carries. Cancelling
/// it stamps the end time on that same record.
#[tokio::test]
async fn a_spawn_records_the_transcript_it_opened() {
    let dir = tempfile::tempdir().unwrap();
    let subagents = dir.path().join("subagents");
    std::fs::create_dir_all(&subagents).unwrap();
    let live = AgentRegistry::new();
    let tasks: Arc<Mutex<Vec<hrdr_tools::BackgroundTask>>> = Arc::new(Mutex::new(Vec::new()));
    let handles = bg_handles();
    let cfg = AgentConfig {
        cwd: dir.path().to_path_buf(),
        // Nothing listens here. The run is cancelled before its first
        // request, and a refused connection is not what this test is about.
        base_url: "http://127.0.0.1:9/v1".to_string(),
        read_only: true,
        sandbox: hrdr_tools::SandboxMode::Read,
        ..Default::default()
    };
    let slots = Arc::new(SubagentSlots::default());
    let slot = slots.acquire(false, 1).expect("a free read-only slot");
    let cell: ChildDirCell = Some(Arc::new(std::sync::Mutex::new(Some(subagents.clone()))));

    spawn_background(
        cfg,
        "look".to_string(),
        Vec::new(),
        "sub-task".to_string(),
        None,
        slot,
        Arc::clone(&slots),
        1,
        &tasks,
        &handles,
        Arc::new(std::sync::Mutex::new(0.0)),
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
        None,
        cell,
        live.clone(),
        false,
    )
    .await
    .expect("the spawn returns its acknowledgement");

    let runs = live.subagent_runs();
    assert_eq!(runs.len(), 1, "the spawn recorded exactly one run");
    let run = &runs[0];
    assert_eq!(run.label, "sub-task");
    assert_eq!(
        run.transcript_dir, subagents,
        "the recorded dir is the session sub-agent dir the file is in: {run:?}"
    );
    assert!(
        subagents
            .join(format!("{}.jsonl", run.transcript_stem))
            .exists(),
        "the recorded stem names the transcript the spawn opened: {run:?}"
    );
    assert_eq!(
        run.snapshot,
        Some(subagents.join(format!("{}.json", run.transcript_stem))),
        "and the snapshot beside it"
    );
    assert_eq!(
        run.cwd,
        hrdr_tools::canonical_cwd_or_nearest(dir.path()),
        "scoped to the cwd it was spawned with"
    );
    assert!(run.read_only, "a read-only run is recorded as one");
    assert_eq!(
        run.sandbox,
        hrdr_tools::SandboxMode::Read,
        "the confinement the run was actually given, not the lock-free fallback"
    );
    assert!(
        run.unix_style_paths,
        "the path style the run renders in is recorded with it"
    );
    assert!(
        run.finished_at.is_none(),
        "nothing has settled yet: {run:?}"
    );

    // Cancelling records the end on the same pointer — the abort drops the
    // run's own settle path, so this is the only place it could be stamped.
    let cancel = TaskCancelTool {
        bg_handles: Arc::clone(&handles),
        live: live.clone(),
    };
    cancel
        .execute(
            serde_json::json!({"id": run.spawn_bg_id}),
            &hrdr_tools::ToolContext {
                background_tasks: Arc::clone(&tasks),
                ..hrdr_tools::ToolContext::new(dir.path())
            },
        )
        .await
        .expect("the run cancels");
    let runs = live.subagent_runs();
    assert_eq!(runs.len(), 1, "still one run, not a second record");
    assert!(
        runs[0].finished_at.is_some(),
        "the cancel time is on the persisted pointer: {:?}",
        runs[0]
    );
}

/// A new sub-agent's `task#N`, its registry (pane) key and its transcript
/// file number are one id from the session's counter — no matter what that
/// counter had already handed out to other kinds.
#[tokio::test]
async fn a_new_subagents_task_id_pane_key_and_transcript_number_are_one_id() {
    let dir = tempfile::tempdir().unwrap();
    let subagents = dir.path().join("subagents");
    std::fs::create_dir_all(&subagents).unwrap();
    let live = AgentRegistry::new();
    // Ids already spent elsewhere in the session (a command, a detached call).
    live.next_id();
    live.next_id();
    let tasks: Arc<Mutex<Vec<hrdr_tools::BackgroundTask>>> = Arc::new(Mutex::new(Vec::new()));
    let handles = bg_handles();
    let cfg = AgentConfig {
        cwd: dir.path().to_path_buf(),
        // Nothing listens here; the run is cancelled before it matters.
        base_url: "http://127.0.0.1:9/v1".to_string(),
        read_only: true,
        sandbox: hrdr_tools::SandboxMode::Read,
        ..Default::default()
    };
    let slots = Arc::new(SubagentSlots::default());
    let slot = slots.acquire(false, 1).expect("a free read-only slot");
    let cell: ChildDirCell = Some(Arc::new(std::sync::Mutex::new(Some(subagents.clone()))));

    let ack = spawn_background(
        cfg,
        "look".to_string(),
        Vec::new(),
        "sub-task".to_string(),
        None,
        slot,
        Arc::clone(&slots),
        1,
        &tasks,
        &handles,
        Arc::new(std::sync::Mutex::new(0.0)),
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
        None,
        cell,
        live.clone(),
        false,
    )
    .await
    .expect("the spawn returns its acknowledgement");

    assert!(
        ack.starts_with("Started background task #3 "),
        "the model is handed task#3, the session's next id: {ack}"
    );
    assert_eq!(live.key_for_bg(3), Some(3), "its pane key is the same id");
    let runs = live.subagent_runs();
    assert_eq!(runs[0].spawn_bg_id, 3);
    assert_eq!(
        runs[0].transcript_stem, "003-sub-task",
        "its transcript file carries the same number"
    );

    let ctx = hrdr_tools::ToolContext {
        background_tasks: Arc::clone(&tasks),
        ..hrdr_tools::ToolContext::new(dir.path())
    };
    TaskCancelTool {
        bg_handles: Arc::clone(&handles),
        live: live.clone(),
    }
    .execute(serde_json::json!({"id": 3}), &ctx)
    .await
    .expect("the run cancels");
}

/// A sub-agent spawned through a symlinked folder records the folder it
/// resolves to, so a later restore can tell the record from a link swapped in.
#[tokio::test]
async fn a_spawn_records_the_canonical_cwd_through_a_symlink() {
    let dir = tempfile::tempdir().unwrap();
    let subagents = dir.path().join("subagents");
    let real = dir.path().join("real");
    std::fs::create_dir_all(&subagents).unwrap();
    std::fs::create_dir_all(&real).unwrap();
    let link = dir.path().join("link");
    if !hrdr_test_support::symlink_or_skip(&real, &link) {
        return;
    }
    let live = AgentRegistry::new();
    let tasks: Arc<Mutex<Vec<hrdr_tools::BackgroundTask>>> = Arc::new(Mutex::new(Vec::new()));
    let handles = bg_handles();
    let cfg = AgentConfig {
        cwd: link,
        base_url: "http://127.0.0.1:9/v1".to_string(),
        read_only: true,
        sandbox: hrdr_tools::SandboxMode::Read,
        ..Default::default()
    };
    let slots = Arc::new(SubagentSlots::default());
    let slot = slots.acquire(false, 1).expect("a free read-only slot");
    let cell: ChildDirCell = Some(Arc::new(std::sync::Mutex::new(Some(subagents.clone()))));

    spawn_background(
        cfg,
        "look".to_string(),
        Vec::new(),
        "sub-task".to_string(),
        None,
        slot,
        Arc::clone(&slots),
        1,
        &tasks,
        &handles,
        Arc::new(std::sync::Mutex::new(0.0)),
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
        None,
        cell,
        live.clone(),
        false,
    )
    .await
    .expect("the spawn returns its acknowledgement");

    let runs = live.subagent_runs();
    assert_eq!(runs.len(), 1, "the spawn recorded exactly one run");
    assert_eq!(
        runs[0].cwd,
        hrdr_tools::canonical_cwd_or_nearest(&real),
        "the recorded folder is canonical, not the symlink that named it"
    );

    let ctx = hrdr_tools::ToolContext {
        background_tasks: Arc::clone(&tasks),
        ..hrdr_tools::ToolContext::new(dir.path())
    };
    TaskCancelTool {
        bg_handles: Arc::clone(&handles),
        live: live.clone(),
    }
    .execute(serde_json::json!({"id": runs[0].spawn_bg_id}), &ctx)
    .await
    .expect("the run cancels");
}

/// The session-36 collision: cancelling a background shell must never
/// stamp a sub-agent record, even one that carries the very same id.
#[tokio::test]
async fn a_cancelled_background_shell_never_stamps_a_subagent_record() {
    let dir = tempfile::tempdir().unwrap();
    let live = AgentRegistry::new();
    live.record_subagent_run(crate::PersistedSubagentRun {
        spawn_bg_id: 35,
        label: "sub-task".to_string(),
        transcript_dir: dir.path().join("subagents"),
        transcript_stem: "035-sub-task".to_string(),
        ..Default::default()
    });
    let ctx = hrdr_tools::ToolContext::new(dir.path());
    ctx.background_tasks
        .lock()
        .unwrap()
        .push(hrdr_tools::BackgroundTask {
            id: 35,
            kind: hrdr_tools::BackgroundKind::Command,
            label: "shell: sleep 600".to_string(),
            cancel_notify: Some(Arc::new(tokio::sync::Notify::new())),
            ..Default::default()
        });

    let out = TaskCancelTool {
        bg_handles: bg_handles(),
        live: live.clone(),
    }
    .execute(serde_json::json!({"id": 35}), &ctx)
    .await
    .expect("the command cancels");

    assert!(
        out.starts_with("Cancelled background command #35."),
        "it was the command that was cancelled: {out}"
    );
    assert_eq!(
        live.subagent_runs()[0].finished_at,
        None,
        "the sub-agent record is not the command that ended"
    );
}

/// `"26"`, `"#26"`, `"task#26"` and `26` all name task 26 for
/// `agent_cancel` and `agent_release` — the spellings a model copies out of
/// `task#26` and `#26` in tool output.
#[tokio::test]
async fn agent_cancel_and_agent_release_take_a_number_or_a_string_holding_one() {
    for form in [
        serde_json::json!(26),
        serde_json::json!("26"),
        serde_json::json!("#26"),
        serde_json::json!("task#26"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let ctx = hrdr_tools::ToolContext::new(dir.path());
        ctx.background_tasks
            .lock()
            .unwrap()
            .push(hrdr_tools::BackgroundTask {
                id: 26,
                kind: hrdr_tools::BackgroundKind::Command,
                label: "shell: sleep 600".to_string(),
                cancel_notify: Some(Arc::new(tokio::sync::Notify::new())),
                ..Default::default()
            });
        let out = TaskCancelTool {
            bg_handles: bg_handles(),
            live: AgentRegistry::new(),
        }
        .execute(serde_json::json!({"id": form}), &ctx)
        .await
        .unwrap_or_else(|e| panic!("agent_cancel {form}: {e:#}"));
        assert!(
            out.starts_with("Cancelled background command #26."),
            "agent_cancel {form}: {out}"
        );

        let ctx = hrdr_tools::ToolContext::new(dir.path());
        ctx.background_tasks
            .lock()
            .unwrap()
            .push(hrdr_tools::BackgroundTask {
                id: 26,
                kind: hrdr_tools::BackgroundKind::Task,
                label: "sub-task".to_string(),
                done: true,
                delivered: true,
                result: Some("the report".to_string()),
                ..Default::default()
            });
        let out = TaskReleaseTool {
            bg_handles: bg_handles(),
            live: AgentRegistry::new(),
        }
        .execute(serde_json::json!({"id": form}), &ctx)
        .await
        .unwrap_or_else(|e| panic!("agent_release {form}: {e:#}"));
        assert!(
            ctx.background_tasks.lock().unwrap().is_empty(),
            "agent_release {form} released the run: {out}"
        );
    }

    // Not an id: refused with what was received, and the ids that work.
    let ctx = hrdr_tools::ToolContext::new(".");
    let error = TaskCancelTool {
        bg_handles: bg_handles(),
        live: AgentRegistry::new(),
    }
    .execute(serde_json::json!({"id": "the build"}), &ctx)
    .await
    .unwrap_err()
    .to_string();
    assert!(
        error.contains("agent_cancel `id`: expected an id")
            && error.contains("a string: \"the build\"")
            && error.contains("no id will work"),
        "{error}"
    );
}

/// Releasing a finished run aborts its lingering worker, whose settle-time
/// stamp never runs — so the release stamps the record, with the time the
/// run settled.
#[tokio::test]
async fn a_released_run_gets_finished_at_from_when_it_settled() {
    let dir = tempfile::tempdir().unwrap();
    let live = AgentRegistry::new();
    live.record_subagent_run(crate::PersistedSubagentRun {
        spawn_bg_id: 12,
        label: "sub-task".to_string(),
        transcript_dir: dir.path().join("subagents"),
        transcript_stem: "012-sub-task".to_string(),
        ..Default::default()
    });
    let settled = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
    let ctx = hrdr_tools::ToolContext::new(dir.path());
    ctx.background_tasks
        .lock()
        .unwrap()
        .push(hrdr_tools::BackgroundTask {
            id: 12,
            kind: hrdr_tools::BackgroundKind::Task,
            label: "sub-task".to_string(),
            done: true,
            delivered: true,
            result: Some("the report".to_string()),
            finished_at: Some(settled),
            ..Default::default()
        });

    TaskReleaseTool {
        bg_handles: bg_handles(),
        live: live.clone(),
    }
    .execute(serde_json::json!({"id": 12}), &ctx)
    .await
    .expect("a finished, delivered run releases");

    assert_eq!(
        live.subagent_runs()[0].finished_at,
        Some(settled),
        "the released run's record says when it settled"
    );
}
