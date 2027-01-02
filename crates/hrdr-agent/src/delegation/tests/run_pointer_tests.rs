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
    let (id, stem, log) = mint_subagent_run(&ids, Some(dir.path()), "next");
    let log = log.expect("a free id in a writable dir");
    assert_eq!(
        log.path().file_stem().and_then(|s| s.to_str()),
        Some("008-next"),
        "the id after the highest one on disk"
    );
    assert_eq!(stem.as_str(), "008-next", "the minted id matches the file");
    assert_eq!(id, 8, "the run's id is its transcript number");
}

/// What a spawn call shares with its test.
struct SpawnCall {
    dir: tempfile::TempDir,
    live: AgentRegistry,
    handles: BgHandles,
    slots: Arc<SubagentSlots>,
    rows: Arc<std::sync::Mutex<Vec<hrdr_tools::BackgroundTask>>>,
    /// Accepts and never answers: a worker that started would connect.
    silent: std::net::TcpListener,
}

impl SpawnCall {
    fn new() -> Self {
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        silent.set_nonblocking(true).unwrap();
        Self {
            dir: tempfile::tempdir().unwrap(),
            live: AgentRegistry::new(),
            handles: bg_handles(),
            slots: Arc::new(SubagentSlots::default()),
            rows: Default::default(),
            silent,
        }
    }

    fn config(&self) -> AgentConfig {
        AgentConfig {
            cwd: self.dir.path().to_path_buf(),
            base_url: format!("http://{}/v1", self.silent.local_addr().unwrap()),
            read_only: true,
            sandbox: hrdr_tools::SandboxMode::Read,
            ..Default::default()
        }
    }

    fn spawn(
        &self,
        cfg: AgentConfig,
        gate: hrdr_tools::BackgroundGate,
    ) -> impl Future<Output = anyhow::Result<String>> + Send + 'static + use<> {
        let tree = slot_tree(&hrdr_tools::canonicalize_nearest(self.dir.path()));
        let slot = self
            .slots
            .acquire(false, Some(1), &tree)
            .expect("a free read-only slot");
        // The run has a transcript, so it has a pointer to take back.
        let child_dir = ChildTranscriptDir::new(self.dir.path(), self.dir.path().join("subagents"))
            .expect("the temp dir is the session dir");
        let cell: ChildDirCell = Some(Arc::new(std::sync::Mutex::new(Some(child_dir))));
        let (slots, rows) = (Arc::clone(&self.slots), Arc::clone(&self.rows));
        let (handles, live) = (Arc::clone(&self.handles), self.live.clone());
        async move {
            spawn_background(
                cfg.cwd.clone(),
                cfg,
                SessionRelativePath::default(),
                "look".to_string(),
                Vec::new(),
                "sub-task".to_string(),
                None,
                None,
                slot,
                slots,
                Some(1),
                &rows,
                &handles,
                Arc::new(std::sync::Mutex::new(0.0)),
                Arc::new(std::sync::atomic::AtomicBool::new(false)),
                None,
                cell,
                live,
                false,
                gate,
                true,
            )
            .await
        }
    }

    fn assert_nothing_started(&self, refused: anyhow::Result<String>) {
        let error = refused.expect_err("the call is refused");
        assert_eq!(error.to_string(), SPAWN_REFUSED);
        assert!(self.handles.lock().unwrap().is_empty());
        assert!(self.rows.lock().unwrap().is_empty());
        assert!(self.live.is_empty());
        assert!(self.live.subagent_runs().is_empty());
        assert_eq!(self.slots.live(false), 0);
        let transcripts = std::fs::read_dir(self.dir.path().join("subagents"))
            .map(Iterator::count)
            .unwrap_or(0);
        assert_eq!(transcripts, 0);
        let connected = self.silent.accept().map(|_| ());
        assert_eq!(
            connected.map_err(|e| e.kind()),
            Err(std::io::ErrorKind::WouldBlock)
        );
    }
}

/// A gate its conversation's clear has moved on from.
fn cleared_gate() -> hrdr_tools::BackgroundGate {
    let gate = hrdr_tools::BackgroundGate::default();
    gate.advance();
    gate
}

/// The `agent` call of a cleared conversation builds nothing: not even the
/// config that cannot build is looked at, and no id is minted.
#[tokio::test]
async fn a_spawn_from_before_a_clear_starts_nothing() {
    let call = SpawnCall::new();
    let mut unbuildable = call.config();
    unbuildable.max_cost = Some(-1.0);
    let refused = call.spawn(unbuildable, cleared_gate()).await;
    call.assert_nothing_started(refused);

    let next = call.live.next_id();
    let refused = call.spawn(call.config(), cleared_gate()).await;
    call.assert_nothing_started(refused);
    assert_eq!(call.live.next_id(), next + 1);
}

/// A clear that lands as the sub-agent is being set up is seen where its row
/// would go in: no worker starts, and what was set up is taken back.
#[test]
fn a_spawn_overtaken_by_a_clear_starts_no_worker() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let call = SpawnCall::new();
    let gate = hrdr_tools::BackgroundGate::default();
    // Held as a stop holds it: the spawn waits here to put its row in.
    let rows = call.rows.lock().unwrap();
    let spawning = runtime.spawn(call.spawn(call.config(), gate.clone()));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let sub_agent = loop {
        if let Some(sub_agent) = call.live.delegated_background().pop() {
            break sub_agent;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the sub-agent is built"
        );
        std::thread::yield_now();
    };
    gate.advance();
    drop(rows);

    let refused = runtime.block_on(spawning).unwrap();

    call.assert_nothing_started(refused);
    let (_tasks, sub_gate) = sub_agent;
    assert!(sub_gate.is_closed(), "the sub-agent is retired");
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
    let slot = slots
        .acquire(
            false,
            Some(1),
            &slot_tree(&hrdr_tools::canonicalize_nearest(dir.path())),
        )
        .expect("a free read-only slot");
    let cell: ChildDirCell = Some(Arc::new(std::sync::Mutex::new(Some(
        ChildTranscriptDir::new(dir.path(), subagents.clone()).expect("under the temp dir"),
    ))));

    spawn_background(
        cfg.cwd.clone(),
        cfg,
        SessionRelativePath::default(),
        "look".to_string(),
        Vec::new(),
        "sub-task".to_string(),
        None,
        None,
        slot,
        Arc::clone(&slots),
        Some(1),
        &tasks,
        &handles,
        Arc::new(std::sync::Mutex::new(0.0)),
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
        None,
        cell,
        live.clone(),
        false,
        Default::default(),
        true,
    )
    .await
    .expect("the spawn returns its acknowledgement");

    let runs = live.subagent_runs();
    assert_eq!(runs.len(), 1, "the spawn recorded exactly one run");
    let run = &runs[0];
    assert_eq!(run.label, "sub-task");
    assert_eq!(
        run.transcript_dir.to_string(),
        "subagents",
        "the recorded dir is the session sub-agent dir, relative to the session dir: {run:?}"
    );
    assert_eq!(
        run.transcript_dir_in(dir.path()),
        subagents,
        "and it resolves to the dir the transcript is in"
    );
    assert!(
        subagents
            .join(format!("{}.jsonl", run.transcript_stem))
            .exists(),
        "the recorded stem names the transcript the spawn opened: {run:?}"
    );
    assert_eq!(
        run.cwd,
        SessionRelativePath::default(),
        "scoped to the session's own tree, stored relative to its cwd"
    );
    assert_eq!(run.resolve_cwd(dir.path()), dir.path());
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
    let slot = slots
        .acquire(
            false,
            Some(1),
            &slot_tree(&hrdr_tools::canonicalize_nearest(dir.path())),
        )
        .expect("a free read-only slot");
    let cell: ChildDirCell = Some(Arc::new(std::sync::Mutex::new(Some(
        ChildTranscriptDir::new(dir.path(), subagents.clone()).expect("under the temp dir"),
    ))));

    let ack = spawn_background(
        cfg.cwd.clone(),
        cfg,
        SessionRelativePath::default(),
        "look".to_string(),
        Vec::new(),
        "sub-task".to_string(),
        None,
        None,
        slot,
        Arc::clone(&slots),
        Some(1),
        &tasks,
        &handles,
        Arc::new(std::sync::Mutex::new(0.0)),
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
        None,
        cell,
        live.clone(),
        false,
        Default::default(),
        true,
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

/// A sub-agent spawned through a symlinked folder records its folder relative
/// to the session's cwd — never the machine's absolute spelling — and a
/// restore resolves it to the canonical folder (see
/// `a_symlinked_project_folder_restores_as_the_resolved_folder`).
#[tokio::test]
async fn a_spawn_through_a_symlinked_folder_stores_a_session_relative_cwd() {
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
    let slot = slots
        .acquire(
            false,
            Some(1),
            &slot_tree(&hrdr_tools::canonicalize_nearest(dir.path())),
        )
        .expect("a free read-only slot");
    let cell: ChildDirCell = Some(Arc::new(std::sync::Mutex::new(Some(
        ChildTranscriptDir::new(dir.path(), subagents.clone()).expect("under the temp dir"),
    ))));

    spawn_background(
        cfg.cwd.clone(),
        cfg,
        SessionRelativePath::default(),
        "look".to_string(),
        Vec::new(),
        "sub-task".to_string(),
        None,
        None,
        slot,
        Arc::clone(&slots),
        Some(1),
        &tasks,
        &handles,
        Arc::new(std::sync::Mutex::new(0.0)),
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
        None,
        cell,
        live.clone(),
        false,
        Default::default(),
        true,
    )
    .await
    .expect("the spawn returns its acknowledgement");

    let runs = live.subagent_runs();
    assert_eq!(runs.len(), 1, "the spawn recorded exactly one run");
    assert_eq!(
        runs[0].cwd,
        SessionRelativePath::default(),
        "the folder is stored relative to the session cwd, so neither spelling is in the record"
    );
    assert_eq!(
        runs[0].transcript_dir.to_string(),
        "subagents",
        "and the transcript dir is session-relative too"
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
        transcript_dir: SessionRelativePath::parse("subagents").unwrap(),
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
        transcript_dir: SessionRelativePath::parse("subagents").unwrap(),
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

/// `agent_release` marks the persisted run `released: true` so a resume skips
/// it, while its transcript file on disk is left untouched.
#[tokio::test]
async fn agent_release_marks_the_persisted_run_released_and_keeps_its_transcript() {
    let dir = tempfile::tempdir().unwrap();
    let live = AgentRegistry::new();
    let sub_dir = dir.path().join("subagents");
    std::fs::create_dir_all(&sub_dir).unwrap();
    let jsonl = sub_dir.join("012-sub-task.jsonl");
    let transcript = "{\"t\":\"text\",\"chunk\":\"kept\"}\n";
    std::fs::write(&jsonl, transcript).unwrap();
    live.record_subagent_run(crate::PersistedSubagentRun {
        spawn_bg_id: 12,
        label: "sub-task".to_string(),
        transcript_dir: SessionRelativePath::parse("subagents").unwrap(),
        transcript_stem: "012-sub-task".to_string(),
        ..Default::default()
    });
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
            ..Default::default()
        });

    TaskReleaseTool {
        bg_handles: bg_handles(),
        live: live.clone(),
    }
    .execute(serde_json::json!({"id": 12}), &ctx)
    .await
    .expect("a finished, delivered run releases");

    let runs = live.subagent_runs();
    assert_eq!(runs.len(), 1);
    assert!(runs[0].released, "the released run is marked released");
    assert!(jsonl.exists(), "the transcript on disk remains");
    assert_eq!(
        std::fs::read_to_string(&jsonl).unwrap(),
        transcript,
        "the transcript bytes are untouched"
    );
}

/// A persisted record adopted from an earlier process — its `spawn_bg_id` is
/// not the live entry's `bg_id` — is released through the live entry's
/// transcript identity, marking it `released: true` while the transcript stays
/// on disk.
#[tokio::test]
async fn agent_release_marks_a_restored_run_by_its_transcript_identity() {
    let dir = tempfile::tempdir().unwrap();
    let live = AgentRegistry::new();
    let sub_dir = dir.path().join("subagents");
    std::fs::create_dir_all(&sub_dir).unwrap();
    let jsonl = sub_dir.join("099-restored.jsonl");
    let transcript = "{\"t\":\"text\",\"chunk\":\"restored\"}\n";
    std::fs::write(&jsonl, transcript).unwrap();
    live.set_subagent_runs(vec![crate::PersistedSubagentRun {
        spawn_bg_id: 7,
        label: "restored".to_string(),
        transcript_dir: SessionRelativePath::parse("subagents").unwrap(),
        transcript_stem: "099-restored".to_string(),
        ..Default::default()
    }]);

    let ctx = hrdr_tools::ToolContext::new(dir.path());
    let handles = bg_handles();
    let key = super::recorded_default_tests::register_bg_subagent(
        &live, &ctx, &handles, 42, "restored", false, true,
    );
    live.update(key, |e| {
        e.transcript_dir =
            Some(ChildTranscriptDir::new(dir.path(), sub_dir.clone()).expect("under the temp dir"));
        e.transcript_stem = Some(crate::SubagentId::new("099-restored"));
    });

    TaskReleaseTool {
        bg_handles: Arc::clone(&handles),
        live: live.clone(),
    }
    .execute(serde_json::json!({"id": 42}), &ctx)
    .await
    .expect("a finished, delivered run releases");

    let runs = live.subagent_runs();
    assert_eq!(runs.len(), 1);
    assert_eq!(
        runs[0].spawn_bg_id, 7,
        "the persisted record is the one kept"
    );
    assert!(
        runs[0].released,
        "the released record is marked by its transcript identity"
    );
    assert_eq!(
        std::fs::read_to_string(&jsonl).unwrap(),
        transcript,
        "the transcript on disk is untouched"
    );
}
