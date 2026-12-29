use super::*;

use super::nudges::todo_item;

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
        .run_input("start", |ev| events.push(ev.into_event()))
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
