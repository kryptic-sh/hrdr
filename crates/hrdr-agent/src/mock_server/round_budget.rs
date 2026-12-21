use super::*;

/// The max-steps wrap-up round — the final, tools-stripped round the
/// harness itself forces once the tool-round budget is exhausted — must
/// never be mistaken for the promise-then-stop failure mode: it is
/// structurally outside the `for step in 0..self.max_steps` loop the
/// nudge lives in, so it can't trigger one even with pending TODOs.
#[tokio::test]
async fn agent_run_wrap_up_round_never_nudges() {
    let dir = tempfile::tempdir().unwrap();
    let test_file = dir.path().join("data.txt");
    std::fs::write(&test_file, "content").unwrap();
    let args_json = serde_json::to_string(&json!({"path": test_file.to_string_lossy()})).unwrap();

    let server = MockServer::start(vec![
        // The single tool round the 1-step budget allows.
        MockResp::Sse(vec![
            tool_start_chunk("c1", "call_1", "read"),
            tool_args_chunk("c1", &args_json),
            tool_calls_stop_chunk("c1"),
            "[DONE]".to_string(),
        ]),
        // The forced wrap-up round: no tools sent, model answers in text.
        MockResp::Sse(vec![
            text_chunk("c2", "Ran out of rounds."),
            stop_chunk("c2"),
            "[DONE]".to_string(),
        ]),
    ])
    .await;

    let mut cfg = test_cfg(server.base_url(), dir.path());
    cfg.max_steps = 1;
    let mut agent = Agent::new(cfg).unwrap();
    *agent.todos().lock().unwrap() = vec![TodoItem {
        content: "unfinished work".to_string(),
        id: 0,
        status: "pending".to_string(),
        evidence: None,
        waits_on: None,
    }];

    let mut events: Vec<AgentEvent> = Vec::new();
    agent
        .run_input("do the thing", |ev| events.push(ev))
        .await
        .unwrap();

    // The one harness prompt in history is the wrap-up itself — tagged as the
    // harness speaking, so compaction does not count it as a user turn — and
    // not the TODO turn-end nudge.
    let nudges: Vec<&ChatMessage> = agent
        .messages()
        .iter()
        .filter(|m| m.origin == MessageOrigin::Nudge)
        .collect();
    assert_eq!(nudges.len(), 1, "{nudges:?}");
    assert!(
        nudges[0]
            .content
            .as_deref()
            .is_some_and(|c| c.contains(crate::turn_loop::WRAP_UP_PROMPT)),
        "the wrap-up round must never trigger a turn-end nudge: {nudges:?}"
    );
    assert!(!crate::compaction::is_user_turn(nudges[0]));
    assert!(
        events.iter().any(|e| matches!(
            e,
            AgentEvent::Notice(n) if n.contains("tool-round limit reached")
        )),
        "the wrap-up Notice fires instead: {events:?}"
    );
    assert!(events.iter().any(|e| matches!(e, AgentEvent::TurnDone)));
}

#[tokio::test]
async fn forced_wrap_up_overflow_compacts_canonical_history() {
    let dir = tempfile::tempdir().unwrap();
    let test_file = dir.path().join("data.txt");
    std::fs::write(&test_file, "content").unwrap();
    let args_json = serde_json::to_string(&json!({"path": test_file.to_string_lossy()})).unwrap();

    let server = MockServer::start(vec![
        MockResp::Sse(vec![
            tool_start_chunk("c1", "call_1", "read"),
            tool_args_chunk("c1", &args_json),
            tool_calls_stop_chunk("c1"),
            "[DONE]".to_string(),
        ]),
        MockResp::Sse(vec![
            json!({
                "error": {
                    "code": "context_length_exceeded",
                    "message": "context_length_exceeded"
                }
            })
            .to_string(),
        ]),
        MockResp::Sse(vec![
            text_chunk("s1", "Summary of the conversation so far."),
            stop_chunk("s1"),
            "[DONE]".to_string(),
        ]),
        MockResp::Sse(vec![
            text_chunk("c2", "Wrapped up after compaction."),
            stop_chunk("c2"),
            "[DONE]".to_string(),
        ]),
    ])
    .await;

    let mut cfg = test_cfg(server.base_url(), dir.path());
    cfg.max_steps = 1;
    let mut agent = Agent::new(cfg).unwrap();
    for i in 0..8 {
        Arc::make_mut(&mut agent.messages).push(ChatMessage::user(format!("turn {i}")));
        Arc::make_mut(&mut agent.messages).push(ChatMessage::assistant(format!("reply {i}")));
    }
    let before = agent.messages.len();
    let mut events = Vec::new();

    agent
        .run_input("read the file", |event| events.push(event))
        .await
        .expect("wrap-up overflow should compact canonical history and retry");

    assert!(
        agent.messages.len() < before,
        "canonical history must retain successful compaction: {before} -> {}",
        agent.messages.len()
    );
    assert_eq!(
        agent
            .messages
            .last()
            .and_then(|message| message.content.as_deref()),
        Some("Wrapped up after compaction.")
    );
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::Text(text) if text.contains("Wrapped up after compaction.")
    )));
}

/// Crossing 80% of the tool-round budget earns exactly one soft warning,
/// and the turn carries on to the hard cap unchanged.
///
/// The hard stop is not something a model can plan around after the fact:
/// transcripts show it landing mid-plan with uncommitted work and nothing
/// sequenced. `WRAP_UP_WARNING_ROUNDS` (3 left) is only enough to write a
/// summary; this one arrives with a fifth of the budget still to spend.
/// A 5-round budget puts the mark on round 4, so one turn exercises the
/// warning, the rounds after it, and the wrap-up that still follows.
#[tokio::test]
async fn agent_run_warns_once_at_eighty_percent_of_the_round_budget() {
    let dir = tempfile::tempdir().unwrap();
    let test_file = dir.path().join("data.txt");
    std::fs::write(&test_file, "content").unwrap();
    let args_json = serde_json::to_string(&json!({"path": test_file.to_string_lossy()})).unwrap();
    let round = |n: usize| {
        MockResp::Sse(vec![
            tool_start_chunk(&format!("c{n}"), &format!("call_{n}"), "read"),
            tool_args_chunk(&format!("c{n}"), &args_json),
            tool_calls_stop_chunk(&format!("c{n}")),
            "[DONE]".to_string(),
        ])
    };
    let server = MockServer::start(vec![
        round(1),
        round(2),
        round(3),
        // Round 4 is the 80% mark — the warning rides its results.
        round(4),
        // …and the model keeps going: the warning is advice, not a stop.
        round(5),
        // The forced wrap-up round once the budget is spent.
        MockResp::Sse(vec![
            text_chunk("c6", "Out of rounds."),
            stop_chunk("c6"),
            "[DONE]".to_string(),
        ]),
    ])
    .await;

    let mut cfg = test_cfg(server.base_url(), dir.path());
    cfg.max_steps = 5;
    let mut agent = Agent::new(cfg).unwrap();

    let mut events: Vec<AgentEvent> = Vec::new();
    agent
        .run_input("do the thing", |ev| events.push(ev))
        .await
        .unwrap();

    let warned: Vec<&str> = agent
        .messages()
        .iter()
        .filter_map(|m| m.content.as_deref())
        .filter(|c| c.contains("checkpoint your work"))
        .collect();
    assert_eq!(
        warned.len(),
        1,
        "exactly one checkpoint warning per turn: {warned:?}"
    );
    // It names where it is and where the wall is, and what to do with the
    // remaining budget.
    assert!(warned[0].contains("used 4 of 5 tool rounds"), "{warned:?}");
    assert!(
        warned[0].contains("the turn ends at 5 unless a new user message resets the count"),
        "{warned:?}"
    );
    assert!(warned[0].contains("sequence what remains"), "{warned:?}");

    // Nothing about the hard cap changed: all five rounds ran and the
    // tools-stripped wrap-up round still closed the turn.
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, AgentEvent::ToolEnd { .. }))
            .count(),
        5,
        "the warning must not cut the turn short: {events:?}"
    );
    assert!(
        events.iter().any(|e| matches!(
            e,
            AgentEvent::Notice(n) if n.contains("tool-round limit reached")
        )),
        "{events:?}"
    );
    assert!(events.iter().any(|e| matches!(e, AgentEvent::TurnDone)));
}

/// A budget too small for the 80% mark to mean anything stays quiet: the
/// mark would land on the last round, where the wrap-up note already
/// speaks, so a second note there is pure noise.
#[test]
fn the_checkpoint_warning_needs_a_budget_worth_checkpointing() {
    use crate::turn_loop::checkpoint_warning_round;
    for tiny in 1..=4 {
        assert_eq!(checkpoint_warning_round(tiny), None, "max_steps = {tiny}");
    }
    assert_eq!(checkpoint_warning_round(5), Some(4));
    assert_eq!(checkpoint_warning_round(10), Some(8));
    assert_eq!(checkpoint_warning_round(300), Some(240));
}

/// The wrap-up user message (pushed when the tool-round budget is
/// exhausted) is a user turn the round's snapshot — emitted at the top
/// of the loop, before the push — does not cover. It is snapshotted
/// again right after the push, so a FAILING wrap-up round still leaves
/// agent history and the persisted transcript in agreement: `run`
/// returns `Err` with that message already in `self.messages`, and the
/// extra snapshot is the only thing that carried it to the frontend.
#[tokio::test]
async fn wrap_up_round_failure_snapshots_the_wrap_up_message() {
    let dir = tempfile::tempdir().unwrap();
    let test_file = dir.path().join("data.txt");
    std::fs::write(&test_file, "content").unwrap();
    let args_json = serde_json::to_string(&json!({"path": test_file.to_string_lossy()})).unwrap();

    let server = MockServer::start(vec![
        // One tool round, so the budget (max_steps = 1) is exhausted
        // with the loop still going; the wrap-up round's request then
        // finds the queue empty, so the connection closes with no
        // response — a transport error mid-round, like any other.
        MockResp::Sse(vec![
            tool_start_chunk("c1", "call_1", "read"),
            tool_args_chunk("c1", &args_json),
            tool_calls_stop_chunk("c1"),
            "[DONE]".to_string(),
        ]),
    ])
    .await;

    let mut cfg = test_cfg(server.base_url(), dir.path());
    cfg.max_steps = 1;
    let mut agent = Agent::new(cfg).unwrap();

    let mut events: Vec<AgentEvent> = Vec::new();
    let err = agent
        .run_input("hello", |ev| events.push(ev))
        .await
        .expect_err("the wrap-up round fails: no response is queued for it");
    assert!(
        !err.to_string().is_empty(),
        "the failure is a real error, not a silent success"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::Notice(n) if n.contains("tool-round limit reached"))),
        "the wrap-up path was reached: {events:?}"
    );

    let last_history = events
        .iter()
        .rev()
        .find_map(|e| match e {
            AgentEvent::History(msgs) => Some(msgs),
            _ => None,
        })
        .expect("a History event snapshots the wrap-up push");
    let snapshotted = last_history.iter().any(|m| {
        m.role == Role::User
            && m.content
                .as_deref()
                .is_some_and(|c| c.contains("tool-call budget"))
    });
    assert!(
        snapshotted,
        "the failing wrap-up round must still be snapshotted, carrying its message: {events:?}"
    );
}
