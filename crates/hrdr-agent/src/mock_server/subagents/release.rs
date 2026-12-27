//! Retaining, cancelling and releasing runs, and the write cap.

use super::*;

use crate::TaskCancelTool;
use crate::delegation::slot_tree;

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

/// A write-capable sub-agent shares the parent's working dir, and the
/// acknowledgement says so — there is nothing to merge, its edits are
/// simply there. Each tree takes one writer and the cap counts writers
/// over all trees; the refusal names which of the two rules fired. The
/// tool's cap is two here so both can fire: the tree refusal needs room
/// under the cap, which the shipped cap of one never leaves.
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
    let mut cfg = test_cfg(server.base_url(), cwd.path());
    cfg.max_write_subagents = 2;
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

    // The caller's own tree held with room left under the cap: the tree
    // refusal comes, not the cap's.
    let held = tool
        .slots
        .acquire(true, Some(2), &slot_tree(ctx.resolved_cwd.as_path()))
        .expect("the caller's tree writer");
    let err = tool
        .execute(json!({"prompt": "p2", "description": "d2"}), &ctx)
        .await
        .unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("is already running in"),
        "the tree refusal says which tree: {msg}"
    );
    assert!(
        !msg.contains("too many sub-agents"),
        "the tree refusal, not the cap's: {msg}"
    );
    drop(held);

    // The cap is full with the caller's own tree among the holders: the
    // cap's refusal comes first, even in a busy tree.
    let other = tempfile::tempdir().unwrap();
    let held_a = tool
        .slots
        .acquire(true, Some(2), &slot_tree(ctx.resolved_cwd.as_path()))
        .expect("the caller's tree writer again");
    let held_b = tool
        .slots
        .acquire(
            true,
            Some(2),
            &slot_tree(&hrdr_tools::canonicalize_nearest(other.path())),
        )
        .expect("another tree's writer");
    let err = tool
        .execute(json!({"prompt": "p3", "description": "d3"}), &ctx)
        .await
        .unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("too many sub-agents"),
        "the cap refusal says the limit: {msg}"
    );
    assert!(
        !msg.contains("is already running in"),
        "the cap refusal, not the tree's: {msg}"
    );
    drop(held_a);
    drop(held_b);

    // Two other trees hold the cap while the caller's tree is free: the cap
    // refusal again, and it names no tree either way.
    let other2 = tempfile::tempdir().unwrap();
    let held_a = tool
        .slots
        .acquire(
            true,
            Some(2),
            &slot_tree(&hrdr_tools::canonicalize_nearest(other.path())),
        )
        .expect("the first other tree's writer");
    let held_b = tool
        .slots
        .acquire(
            true,
            Some(2),
            &slot_tree(&hrdr_tools::canonicalize_nearest(other2.path())),
        )
        .expect("the second other tree's writer");
    let err = tool
        .execute(json!({"prompt": "p4", "description": "d4"}), &ctx)
        .await
        .unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("too many sub-agents"),
        "the cap refusal says the limit: {msg}"
    );
    assert!(
        !msg.contains("is already running in"),
        "the cap refusal, not the tree's: {msg}"
    );
    drop(held_a);
    drop(held_b);

    // The holder's root differs from this call's own tree but contains its
    // cwd, and the cap has room: the tree refusal names both, so the block
    // still makes sense.
    let parent = cwd.path().parent().expect("the tempdir has a parent");
    let held = tool
        .slots
        .acquire(
            true,
            Some(2),
            &slot_tree(&hrdr_tools::canonicalize_nearest(parent)),
        )
        .expect("take the tree above the caller's");
    let err = tool
        .execute(json!({"prompt": "p5", "description": "d5"}), &ctx)
        .await
        .unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("is already running in") && msg.contains("which shares files with"),
        "the refusal names the busy tree and the caller's cwd: {msg}"
    );
    drop(held);
}

/// Run `git` in `dir`. Returns `false` when git is not installed, so the
/// calling test can skip — the gate `hrdr-tools`' git tests use, in one helper
/// rather than a copy per test.
fn git(dir: &std::path::Path, args: &[&str]) -> bool {
    let out = match std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
    {
        Ok(out) => out,
        Err(_) => return false,
    };
    assert!(out.status.success(), "git {args:?}: {out:?}");
    true
}

/// Turn `dir` into a git checkout holding the two `cwd` shapes a spawn's
/// acknowledgement has to tell apart: a subfolder of the checkout, and a linked
/// worktree inside it. `false` when git is not installed, so the caller skips.
fn checkout_for_acknowledgement(dir: &std::path::Path) -> bool {
    if !git(dir, &["init", "-q"]) {
        return false;
    }
    git(
        dir,
        &[
            "-c",
            "user.email=t@example.com",
            "-c",
            "user.name=t",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "init",
        ],
    );
    std::fs::create_dir_all(dir.join("crates").join("foo")).unwrap();
    let wt = dir.join("wt");
    git(
        dir,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "inside",
            wt.to_str().unwrap(),
        ],
    );
    true
}

/// A write-capable `task` tool whose sub-agents talk to `base_url` and work in
/// `cwd`.
fn write_tool(base_url: String, cwd: &std::path::Path) -> SubagentTool {
    let cfg = test_cfg(base_url, cwd);
    let runtime = super::new_delegation_runtime(&cfg, &super::ResolvedModel::from_config(&cfg));
    SubagentTool::new(
        cfg,
        runtime,
        Vec::new(),
        std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
        std::sync::Arc::new(std::sync::Mutex::new(0.0f64)),
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        None,
        None,
        super::AgentRegistry::new(),
    )
}

/// The spawn acknowledgement decides by the TREE, not by folder equality: a
/// `cwd` that is a subfolder of the parent's checkout shares that tree, so the
/// run is told its edits land in YOUR working directory with nothing to merge.
/// The folder equality this replaced named the folder instead, because the two
/// paths differ.
#[tokio::test]
async fn a_subfolder_of_the_parent_checkout_shares_its_acknowledgement() {
    use hrdr_tools::Tool;
    let server = MockServer::start(vec![MockResp::Sse(vec![
        text_chunk("c1", "subfolder report"),
        stop_chunk("c1"),
        "[DONE]".to_string(),
    ])])
    .await;
    let cwd = tempfile::tempdir().unwrap();
    if !checkout_for_acknowledgement(cwd.path()) {
        return;
    }
    let tool = write_tool(server.base_url(), cwd.path());
    let ctx = hrdr_tools::ToolContext::new(cwd.path());

    let ack = tool
        .execute(
            json!({"prompt": "p", "description": "d", "cwd": "crates/foo"}),
            &ctx,
        )
        .await
        .unwrap();
    assert!(
        ack.contains("YOUR working directory"),
        "a subfolder of the checkout shares its tree: {ack}"
    );
    assert!(
        !ack.contains("merge them"),
        "nothing to merge inside the parent's tree: {ack}"
    );
    assert!(
        await_background(&tool, &ctx)
            .await
            .starts_with("subfolder report"),
        "the run settled with its report"
    );
}

/// A linked worktree inside the parent's checkout is another tree, so the
/// acknowledgement names its folder and the merge instruction with it — the
/// tree rule never lets a worktree pass as "your working directory".
#[tokio::test]
async fn a_linked_worktree_inside_the_checkout_names_its_folder() {
    use hrdr_tools::Tool;
    let server = MockServer::start(vec![MockResp::Sse(vec![
        text_chunk("c1", "worktree report"),
        stop_chunk("c1"),
        "[DONE]".to_string(),
    ])])
    .await;
    let cwd = tempfile::tempdir().unwrap();
    if !checkout_for_acknowledgement(cwd.path()) {
        return;
    }
    let tool = write_tool(server.base_url(), cwd.path());
    let ctx = hrdr_tools::ToolContext::new(cwd.path());

    let ack = tool
        .execute(
            json!({"prompt": "p", "description": "d", "cwd": "wt"}),
            &ctx,
        )
        .await
        .unwrap();
    let wt = hrdr_tools::plain_spelling(&hrdr_tools::canonicalize_nearest(&cwd.path().join("wt")));
    let shown = hrdr_tools::display_path(&wt, true);
    assert!(
        !ack.contains("YOUR working directory"),
        "a linked worktree is another tree: {ack}"
    );
    assert!(
        ack.contains(&shown),
        "the acknowledgement names the worktree's folder: {ack}"
    );
    assert!(
        ack.contains("merge them if it is a worktree of your repository"),
        "another tree's edits are merged back only when it is a worktree: {ack}"
    );
    assert!(
        await_background(&tool, &ctx)
            .await
            .starts_with("worktree report"),
        "the run settled with its report"
    );
}

/// The parent is outside git and the sub-agent's `cwd` is a repository below
/// its folder: that is a working tree of its own, so the acknowledgement names
/// the folder instead of saying "YOUR working directory" — `git diff` there
/// would not show the edits.
#[tokio::test]
async fn a_repository_below_a_non_git_parent_names_its_folder() {
    use hrdr_tools::Tool;
    let server = MockServer::start(vec![MockResp::Sse(vec![
        text_chunk("c1", "nested repo report"),
        stop_chunk("c1"),
        "[DONE]".to_string(),
    ])])
    .await;
    let cwd = tempfile::tempdir().unwrap(); // deliberately NOT a git repo
    let repo = cwd.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    if !git(&repo, &["init", "-q"]) {
        return;
    }
    let tool = write_tool(server.base_url(), cwd.path());
    let ctx = hrdr_tools::ToolContext::new(cwd.path());

    let ack = tool
        .execute(
            json!({"prompt": "p", "description": "d", "cwd": "repo"}),
            &ctx,
        )
        .await
        .unwrap();
    assert!(
        !ack.contains("YOUR working directory"),
        "a nested repository is a working tree of its own: {ack}"
    );
    let shown = hrdr_tools::display_path(
        &hrdr_tools::plain_spelling(&hrdr_tools::canonicalize_nearest(&repo)),
        true,
    );
    assert!(
        ack.contains(&shown),
        "the acknowledgement names the repository's folder: {ack}"
    );
    assert!(
        ack.contains("merge them if it is a worktree of your repository"),
        "another tree's edits are merged back only when it is a worktree: {ack}"
    );
    assert!(
        await_background(&tool, &ctx)
            .await
            .starts_with("nested repo report"),
        "the run settled with its report"
    );
}

/// A plain folder below a parent that is outside git is still the parent's
/// tree: outside git the root is the folder itself, so the run is told its
/// edits land in YOUR working directory with nothing to merge.
#[tokio::test]
async fn a_plain_folder_below_a_non_git_parent_shares_its_acknowledgement() {
    use hrdr_tools::Tool;
    let server = MockServer::start(vec![MockResp::Sse(vec![
        text_chunk("c1", "plain folder report"),
        stop_chunk("c1"),
        "[DONE]".to_string(),
    ])])
    .await;
    let cwd = tempfile::tempdir().unwrap(); // deliberately NOT a git repo
    std::fs::create_dir_all(cwd.path().join("sub")).unwrap();
    let tool = write_tool(server.base_url(), cwd.path());
    let ctx = hrdr_tools::ToolContext::new(cwd.path());

    let ack = tool
        .execute(
            json!({"prompt": "p", "description": "d", "cwd": "sub"}),
            &ctx,
        )
        .await
        .unwrap();
    assert!(
        ack.contains("YOUR working directory"),
        "a plain folder below the non-git parent shares its tree: {ack}"
    );
    assert!(
        !ack.contains("merge them"),
        "nothing to merge inside the parent's tree: {ack}"
    );
    assert!(
        await_background(&tool, &ctx)
            .await
            .starts_with("plain folder report"),
        "the run settled with its report"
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
        if let Ok(slot) = tool
            .slots
            .acquire(true, Some(1), &slot_tree(ctx.resolved_cwd.as_path()))
        {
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
        if let Ok(slot) = tool
            .slots
            .acquire(true, Some(1), &slot_tree(ctx.resolved_cwd.as_path()))
        {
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
