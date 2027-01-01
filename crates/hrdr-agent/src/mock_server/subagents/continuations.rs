//! Steered and follow-up turns of a retained sub-agent, and their reports.

use super::*;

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
        super::test_child_dir(ts_dir.path()),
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
            if matches!(ev.event(), crate::AgentEvent::TurnDone)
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
            transcript_log::Record::Steered { text, .. } if text == "now summarise"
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
    use std::sync::atomic::{
        AtomicBool,
        Ordering,
    };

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
/// in `transcripts`; the branch decision itself by `continue_or_finish`'s unit tests.)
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
        super::test_child_dir(ts_dir.path()),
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
            transcript_log::Record::Steered { text, .. } if text == "and now summarise"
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
