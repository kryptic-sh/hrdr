use super::super::*;
use hrdr_tools::Tool;
use std::sync::atomic::{
    AtomicUsize,
    Ordering,
};

static TEST_LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();

/// A cancel that sees a background row while its worker is being published
/// must wait for that handle, then abort it before reporting success.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancellation_waits_for_worker_publication_before_returning() {
    let _test_lock = TEST_LOCK
        .get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await;
    let ctx = hrdr_tools::ToolContext::new(tempfile::tempdir().unwrap().path());
    let registry = Arc::clone(&ctx.background_tasks);
    let handles = bg_handles();
    let id = 4242;
    let publication = register_background_task(
        &registry,
        &handles,
        &ctx.background_gate,
        hrdr_tools::BackgroundTask {
            id,
            kind: hrdr_tools::BackgroundKind::Task,
            tool_id: None,
            label: "publication-race".to_string(),
            log: String::new(),
            done: false,
            result: None,
            delivered: false,
            cancelled: false,
            ..Default::default()
        },
    )
    .expect("the row is accepted");
    assert!(
        registry.lock().unwrap().iter().any(|task| task.id == id),
        "the task row is visible before cancellation starts"
    );

    let may_mutate = Arc::new(tokio::sync::Notify::new());
    let mutations = Arc::new(AtomicUsize::new(0));
    let (ready, ready_wait) = tokio::sync::oneshot::channel();
    let (mutated, mutation_wait) = tokio::sync::oneshot::channel();
    let worker = {
        let may_mutate = Arc::clone(&may_mutate);
        let mutations = Arc::clone(&mutations);
        tokio::spawn(async move {
            let _ = ready.send(());
            may_mutate.notified().await;
            mutations.fetch_add(1, Ordering::SeqCst);
            let _ = mutated.send(());
        })
    };
    ready_wait.await.expect("worker is waiting to mutate");
    let cancel_tool = TaskCancelTool {
        bg_handles: Arc::clone(&handles),
        live: AgentRegistry::new(),
    };
    let (handle_lock_contended, handle_lock_contended_wait) = tokio::sync::oneshot::channel();
    *TASK_CANCEL_HANDLE_LOCK_ATTEMPT
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(TaskCancelHandleLockAttempt {
        id,
        contended: handle_lock_contended,
    });
    let cancel_ctx = ctx.clone();
    let cancel = tokio::spawn(async move {
        cancel_tool
            .execute(serde_json::json!({"id": id}), &cancel_ctx)
            .await
    });

    assert!(
        handle_lock_contended_wait
            .await
            .expect("cancellation measured handle-lock contention"),
        "cancellation did not contend with handle publication"
    );
    assert!(
        !cancel.is_finished(),
        "cancel returned while publication still held the handle lock"
    );

    publication.publish(id, worker);
    let result = cancel
        .await
        .expect("cancel task completes")
        .expect("cancel succeeds");
    assert!(
        result.contains("Cancelled background task #4242"),
        "{result}"
    );
    assert!(
        handles.lock().unwrap().is_empty(),
        "cancellation removes the published worker handle"
    );
    let task = registry
        .lock()
        .unwrap()
        .iter()
        .find(|task| task.id == id)
        .cloned()
        .expect("the cancelled row remains visible");
    assert!(task.cancelled && task.done, "{task:?}");

    // Cancellation awaited the abort before returning, so releasing this
    // signal cannot let the dropped worker mutate observable state.
    may_mutate.notify_one();
    assert!(
        mutation_wait.await.is_err(),
        "the worker mutated after cancellation returned"
    );
    assert_eq!(mutations.load(Ordering::SeqCst), 0);
}

/// **One delivery, one budget, one hand-back note.** A stretch is capped on
/// its own, but the parent reads the merged answer as a single message: two
/// stretches that were never drained must not add up to two budgets, and the
/// hand-back note describes the delivery — appended per stretch it would repeat
/// mid-text, after the truncation note of a stretch that is no longer the end
/// of what the parent reads.
#[tokio::test]
async fn a_merged_delivery_carries_one_budget_and_one_hand_back_note() {
    let ctx = hrdr_tools::ToolContext::new(tempfile::tempdir().unwrap().path());
    let registry = Arc::clone(&ctx.background_tasks);
    let id = 5150;
    registry.lock().unwrap().push(hrdr_tools::BackgroundTask {
        id,
        kind: hrdr_tools::BackgroundKind::Task,
        label: "explorer".to_string(),
        ..Default::default()
    });

    // Each stretch alone is over half the budget, so the two together are over
    // one — with neither drained in between, as a steered continuation settling
    // before the parent reads shows up here. Distinct fills so each stretch's
    // own text can be looked for: the merge keeps the head of the earlier one
    // and the tail of the later one, and an overwrite would leave only the
    // later.
    let stretch = |tag: &str, fill: char| {
        format!(
            "{tag}{}",
            fill.to_string()
                .repeat(BACKGROUND_REPORT_MAX_BYTES / 2 + 1_000)
        )
    };
    publish_background_report(&registry, id, stretch("first: ", 'a'), false);
    publish_background_report(&registry, id, stretch("second: ", 'b'), false);

    let delivered = registry.lock().unwrap()[0]
        .result
        .clone()
        .expect("the row carries the merged report");
    assert!(
        delivered.starts_with("first: "),
        "the earlier stretch's text survived the merge: {:.80}",
        delivered
    );
    assert!(
        delivered.contains(&"b".repeat(64)),
        "and so did the later stretch's, not just its tag: {:.80}",
        delivered
    );
    assert!(
        delivered.len() <= BACKGROUND_REPORT_MAX_BYTES + 200,
        "one delivery is one budget, its truncation marker aside: {} bytes",
        delivered.len()
    );
    assert_eq!(
        delivered.matches(WRITE_HANDBACK_NOTE).count(),
        1,
        "the hand-back note rides once, on the delivery"
    );
}

/// **A cancelled row never gains a result.** The cancel took what the row had
/// and its outcome is the terminal word on it; a settle that reaches the
/// publisher afterwards — a worker whose bounded abort-await timed out — must
/// not revive the row and make `CancelledBackground::finished_on_its_own`
/// describe state that arrived after the cancel.
#[test]
fn a_settle_after_the_cancel_does_not_revive_the_row() {
    let ctx = hrdr_tools::ToolContext::new(tempfile::tempdir().unwrap().path());
    let registry = Arc::clone(&ctx.background_tasks);
    let id = 5151;
    let finished_at = std::time::SystemTime::now()
        .checked_sub(std::time::Duration::from_secs(30))
        .expect("the system clock is after 1970");
    registry.lock().unwrap().push(hrdr_tools::BackgroundTask {
        id,
        kind: hrdr_tools::BackgroundKind::Task,
        label: "explorer".to_string(),
        done: true,
        cancelled: true,
        delivered: true,
        result: Some("taken by the cancel".to_string()),
        finished_at: Some(finished_at),
        ..Default::default()
    });

    publish_background_report(&registry, id, "late settle".to_string(), false);

    let row = registry.lock().unwrap()[0].clone();
    assert_eq!(
        row.result.as_deref(),
        Some("taken by the cancel"),
        "the late settle is not written onto a row the cancel finished"
    );
    assert!(
        !hrdr_tools::report_is_owed(&row),
        "so the cancelled row stays undeliverable: {row:?}"
    );
    assert_eq!(
        row.finished_at,
        Some(finished_at),
        "nor does it move the time the row ended at"
    );
}

/// A brief the mailbox refuses must not become a ghost run. The run stops
/// before its loop, so nothing has published a stretch: the task still owes
/// the parent a failure report, the entry must not stay `running` (no
/// `RunGuard` was ever built), and the transcript must close.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_brief_is_reported_and_settles_the_run() {
    let dir = tempfile::tempdir().unwrap();
    let subagents = dir.path().join("subagents");
    std::fs::create_dir_all(&subagents).unwrap();
    let live = AgentRegistry::new();
    let tasks: Arc<Mutex<Vec<hrdr_tools::BackgroundTask>>> = Arc::new(Mutex::new(Vec::new()));
    let handles = bg_handles();
    let cfg = AgentConfig {
        cwd: dir.path().to_path_buf(),
        // Nothing listens here; the run is refused before its first request.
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
    // `Envelope::len_bytes` counts `sent` + `display` and not attachments, so the
    // brief's own text past the byte bound is what gets the opening refused.
    let brief = "x".repeat(crate::seam::MAX_INBOX_BYTES);

    spawn_background(
        cfg.cwd.clone(),
        cfg,
        SessionRelativePath::default(),
        brief,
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
    .expect("the spawn acknowledges the task it started");
    let id = tasks.lock().unwrap()[0].id;

    // Await the run's own task: it settles the row, the entry and the
    // transcript before it exits, so this is the deterministic point at which
    // all three can be read.
    let handle = {
        let mut published = handles.lock().unwrap();
        let index = published
            .iter()
            .position(|(task_id, _)| *task_id == id)
            .expect("the run's handle is published");
        published.swap_remove(index).1
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), handle)
        .await
        .expect("a refused run publishes its failure instead of hanging")
        .expect("the run task does not panic");

    let row = tasks
        .lock()
        .unwrap()
        .iter()
        .find(|task| task.id == id)
        .cloned()
        .expect("the row is still registered");

    let result = row.result.as_deref().expect("the row carries a report");
    assert!(result.starts_with("(background task failed: "), "{result}");
    assert!(result.contains("too large"), "{result}");
    assert!(!row.cancelled, "nothing cancelled it: {row:?}");
    assert!(
        hrdr_tools::report_is_owed(&row),
        "the main agent is owed this report: {row:?}"
    );

    live.with(|entries| {
        let entry = entries
            .iter()
            .find(|e| e.bg_id == Some(id))
            .expect("the run's entry is registered");
        assert!(!entry.running, "the run is not left running");
        assert!(entry.done, "and it is marked finished");
        assert!(
            entry.retention.finished_at.is_some(),
            "the settle stamped its finish time"
        );
    });

    // The transcript opened with `Start` and closes with the failed `End`,
    // with the reason between them — the same `Error` record a failed turn
    // writes, so a replayed run says why it failed.
    let stem = live.subagent_runs()[0].transcript_stem.clone();
    let text = std::fs::read_to_string(subagents.join(format!("{stem}.jsonl")))
        .expect("the run wrote its transcript");
    assert!(text.contains("\"t\":\"start\""), "{text}");
    assert!(
        text.lines()
            .any(|line| line.contains("\"t\":\"error\"") && line.contains("too large")),
        "the transcript carries the reason, not just the failed status: {text}"
    );
    assert!(text.contains("\"t\":\"end\""), "{text}");
    assert!(text.contains("\"status\":\"failed\""), "{text}");
}

/// A detached tool call is not a sub-agent or a command: its cancel reply
/// says exactly what it is.
#[tokio::test]
async fn cancelling_a_detached_tool_call_describes_it_as_one() {
    let ctx = hrdr_tools::ToolContext::new(tempfile::tempdir().unwrap().path());
    let id = ctx.ids.next();
    ctx.background_tasks
        .lock()
        .unwrap()
        .push(hrdr_tools::BackgroundTask {
            id,
            kind: hrdr_tools::BackgroundKind::Tool,
            label: "shell: cargo test".to_string(),
            ..Default::default()
        });
    let cancel_tool = TaskCancelTool {
        bg_handles: bg_handles(),
        live: AgentRegistry::new(),
    };

    let out = cancel_tool
        .execute(serde_json::json!({"id": id}), &ctx)
        .await
        .expect("cancelling a known entry succeeds");

    assert_eq!(
        out,
        format!("Cancelled detached tool call #{id}. Its result will not be delivered.")
    );
    let entry = ctx
        .background_tasks
        .lock()
        .unwrap()
        .iter()
        .find(|task| task.id == id)
        .cloned()
        .expect("the cancelled entry remains visible");
    assert!(entry.cancelled && entry.done);
}
