use super::*;

use super::nudges::todo_item;

/// The cron tools work through the model's own tool calls: `cron_create`
/// stores the cron and returns an ack naming the cancel path; a
/// subsequent `cron_cancel` removes it. Two turns, each a tool call
/// followed by a text-only end (a cron does not itself nudge at turn
/// end).
#[tokio::test]
async fn agent_run_cron_tool_call_creates_and_cancels() {
    let create_args = serde_json::to_string(&json!({
        "schedule": "0 9 * * 1-5",
        "content": "check the release CI",
    }))
    .unwrap();
    let cancel_args = serde_json::to_string(&json!({
        "id": 1,
    }))
    .unwrap();
    let server = MockServer::start(vec![
        // Turn 1, round 1: the model calls `cron_create`.
        MockResp::Sse(vec![
            tool_start_chunk("c1", "call_create", "cron_create"),
            tool_args_chunk("c1", &create_args),
            tool_calls_stop_chunk("c1"),
            "[DONE]".to_string(),
        ]),
        // Turn 1, round 2: text-only end.
        MockResp::Sse(vec![
            text_chunk("c2", "Scheduled."),
            stop_chunk("c2"),
            "[DONE]".to_string(),
        ]),
        // Turn 2, round 1: the model cancels the cron it just made.
        MockResp::Sse(vec![
            tool_start_chunk("c3", "call_cancel", "cron_cancel"),
            tool_args_chunk("c3", &cancel_args),
            tool_calls_stop_chunk("c3"),
            "[DONE]".to_string(),
        ]),
        // Turn 2, round 2: final text-only end.
        MockResp::Sse(vec![
            text_chunk("c4", "Done."),
            stop_chunk("c4"),
            "[DONE]".to_string(),
        ]),
    ])
    .await;

    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    let mut events: Vec<AgentEvent> = Vec::new();
    agent
        .run_input("set up the reminder", |ev| events.push(ev))
        .await
        .unwrap();
    agent
        .run_input("cancel it now", |ev| events.push(ev))
        .await
        .unwrap();

    // The create ran, stored the cron, and the ack named the cancel.
    assert!(
        events.iter().any(|e| matches!(
            e,
            AgentEvent::ToolEnd { name, ok: true, .. } if name == "cron_create"
        )),
        "cron_create must have run ok: {events:?}"
    );
    assert!(
        events.iter().any(|e| matches!(e, AgentEvent::ToolEnd {
                    name: n, ok: true, result, ..
                } if n == "cron_create" && result.contains("`cron_cancel` (`id: 1`)"))),
        "the create ack names the cancel path"
    );

    // The cancel removed the cron.
    let binding = agent.crons();
    let crons = binding.lock().unwrap();
    assert!(
        crons.is_empty(),
        "the cron was cancelled and removed: {crons:?}"
    );
    drop(crons);
    drop(binding);
}

/// A fired cron delivers its reminder into the conversation exactly like
/// a finished background task: a done `BackgroundKind::Cron` entry in
/// the registry is drained into a user message carrying the reminder
/// content and the cancel-if-done hint. This is the delivery half of
/// the cron lifecycle — the fire itself is the scheduler sleeping to
/// `next_fire` (unit-tested in hrdr-tools); here the entry is seeded
/// done, as the scheduler leaves it.
#[tokio::test]
async fn agent_run_a_fired_cron_delivers_its_reminder_with_the_cancel_hint() {
    let server = MockServer::start(vec![
        // Round 1: the turn opens with nothing to deliver; the fired
        // cron's done entry is drained before the request, so this
        // reply is the model reacting to the reminder.
        MockResp::Sse(vec![
            text_chunk("c1", "I'll check the CI now."),
            stop_chunk("c1"),
            "[DONE]".to_string(),
        ]),
    ])
    .await;

    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    // Seed the fired reminder exactly as the cron scheduler leaves it:
    // done, kind Cron, with the reminder text.
    agent
        .background_tasks()
        .lock()
        .unwrap()
        .push(hrdr_tools::BackgroundTask {
            id: agent.registry().next_id(),
            kind: hrdr_tools::BackgroundKind::Cron,
            tool_id: None,
            label: "cron #1: check the release CI".to_string(),
            log: String::new(),
            done: true,
            result: Some(
                "[Cron reminder #1] check the release CI\n\nIf the goal behind this \
                         reminder is already achieved, cancel this cron with \
                         `cron_cancel` (`id: 1`) — say plainly why."
                    .to_string(),
            ),
            delivered: false,
            cancelled: false,
            ..Default::default()
        });

    let mut events: Vec<AgentEvent> = Vec::new();
    // Opener-less turn: nothing to deliver, so `run` proceeds straight
    // to the loop, which drains the background entry before the request.
    agent
        .run(Mailbox::new(), |ev| events.push(ev))
        .await
        .unwrap();

    // The reminder landed as a user message with the content + hint.
    let delivered: Vec<&ChatMessage> = agent
        .messages()
        .iter()
        .filter(|m| {
            m.origin == MessageOrigin::Tool
                && m.content
                    .as_deref()
                    .is_some_and(|c| c.contains("check the release CI"))
        })
        .collect();
    assert_eq!(delivered.len(), 1, "the reminder was delivered once");
    let body = delivered[0].content.as_deref().unwrap();
    assert!(
        body.contains("`cron_cancel` (`id: 1`)"),
        "the cancel-if-done hint rides the delivered reminder: {body}"
    );
    // And the registry entry was pruned after delivery.
    let remaining = agent
        .background_tasks()
        .lock()
        .unwrap()
        .iter()
        .filter(|t| t.kind == hrdr_tools::BackgroundKind::Cron)
        .count();
    assert_eq!(remaining, 0, "the delivered entry is pruned");
    assert!(events.iter().any(|e| matches!(e, AgentEvent::TurnDone)));
}

/// A resumed session re-arms its restored crons: `Agent::run` starts by
/// arming every cron in the shared list, so a cron persisted to the
/// session file and loaded back keeps firing. The armed-mark set is the
/// observable (the scheduler task itself is the unit-tested half in
/// hrdr-tools; here we prove the resume path calls the arm).
#[tokio::test]
async fn agent_run_resume_re_arms_restored_crons() {
    let server = MockServer::start(vec![MockResp::Sse(vec![
        text_chunk("c1", "Resumed."),
        stop_chunk("c1"),
        "[DONE]".to_string(),
    ])])
    .await;

    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    // What a resume restores into the shared list: the persisted crons.
    let binding = agent.crons();
    binding.lock().unwrap().push(hrdr_tools::CronItem {
        id: 7,
        schedule: "0 9 * * 1-5".to_string(),
        content: "morning standup".to_string(),
    });
    drop(binding);

    let mut events: Vec<AgentEvent> = Vec::new();
    agent
        .run_input("resume the session", |ev| events.push(ev))
        .await
        .unwrap();

    // The turn start armed the restored cron.
    assert!(
        agent.armed_crons_for_test().contains(&7),
        "the resumed cron's scheduler was re-armed"
    );
    assert!(events.iter().any(|e| matches!(e, AgentEvent::TurnDone)));
}

/// A `todo_update` call reaches every listener as a `TodoUpdated` event
/// carrying the whole list, the item it changed and the ones it did not.
#[tokio::test]
async fn a_todo_update_call_emits_the_whole_list() {
    let change = serde_json::to_string(&json!({"updates": [
        {"id": 1, "status": "in_progress"}
    ]}))
    .unwrap();
    let server = MockServer::start(vec![
        MockResp::Sse(vec![
            tool_start_chunk("c1", "call_1", "todo_update"),
            tool_args_chunk("c1", &change),
            tool_calls_stop_chunk("c1"),
            "[DONE]".to_string(),
        ]),
        MockResp::Sse(vec![
            text_chunk("c2", "Started."),
            stop_chunk("c2"),
            "[DONE]".to_string(),
        ]),
        // The turn-end nudge about the still-open items gets one more round.
        MockResp::Sse(vec![
            text_chunk("c3", "Deferring."),
            stop_chunk("c3"),
            "[DONE]".to_string(),
        ]),
    ])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    let mut first = todo_item("write the fix", "pending", None);
    first.id = 1;
    let mut second = todo_item("add a test", "pending", None);
    second.id = 2;
    *agent.todos().lock().unwrap() = vec![first, second];

    let mut events: Vec<AgentEvent> = Vec::new();
    agent
        .run_input("start", |ev| events.push(ev))
        .await
        .unwrap();

    let lists: Vec<&Vec<TodoItem>> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::TodoUpdated(list) => Some(list),
            _ => None,
        })
        .collect();
    assert_eq!(lists.len(), 1, "one event for one call: {events:?}");
    let statuses: Vec<(u64, &str)> = lists[0].iter().map(|t| (t.id, t.status.as_str())).collect();
    assert_eq!(statuses, [(1, "in_progress"), (2, "pending")]);
}
