use super::*;

// ── (c) turn-end nudge for unfinished TODOs ─────────────────────────────

/// A degraded model ends its turn with no tool calls while the TODO list
/// still has unfinished items — the harness nudges it once: a synthetic
/// message naming the unfinished items is injected, a Notice explains why,
/// and one more model round runs. That round is also text-only (a model
/// still blocked/deferring after the nudge), so the turn then ends
/// normally — no second nudge.
#[tokio::test]
async fn agent_run_nudges_once_then_ends_on_pending_todos() {
    let server = MockServer::start(vec![
        // Round 1: the promise-then-stop pattern — text, no tool calls.
        MockResp::Sse(vec![
            text_chunk("c1", "I'll implement this now."),
            stop_chunk("c1"),
            "[DONE]".to_string(),
        ]),
        // Round 2 (post-nudge): still text-only — a genuinely blocked or
        // deferring model must be able to stop after its one nudge.
        MockResp::Sse(vec![
            text_chunk("c2", "Still blocked, deferring."),
            stop_chunk("c2"),
            "[DONE]".to_string(),
        ]),
    ])
    .await;

    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    *agent.todos().lock().unwrap() = vec![
        TodoItem {
            content: "write the fix".to_string(),
            id: 1,
            status: "in_progress".to_string(),
            evidence: None,
            waits_on: None,
        },
        TodoItem {
            content: "add a test".to_string(),
            id: 2,
            status: "pending".to_string(),
            evidence: None,
            waits_on: None,
        },
    ];

    let mut events: Vec<AgentEvent> = Vec::new();
    agent
        .run_input("do the thing", |ev| events.push(ev.into_event()))
        .await
        .unwrap();

    // Exactly one nudge message, naming both unfinished items and
    // carrying the defer instruction.
    let nudges: Vec<&ChatMessage> = agent
        .messages()
        .iter()
        .filter(|m| m.origin == MessageOrigin::Nudge)
        .collect();
    assert_eq!(nudges.len(), 1, "exactly one nudge injected: {nudges:?}");
    let body = nudges[0].content.as_deref().unwrap();
    assert!(body.contains("write the fix"), "{body}");
    assert!(body.contains("add a test"), "{body}");
    assert!(
        body.contains("not finished"),
        "states the turn was about to end early: {body}"
    );
    // Per-item reconciliation through `todo_update`, each item named by the
    // id the nudge shows.
    assert!(
        body.contains("reconcile them item by item with `todo_update`"),
        "carries the per-item reconcile instruction: {body}"
    );
    assert!(
        body.contains("#1 [~] write the fix") && body.contains("#2 [ ] add a test"),
        "each item carries the id `todo_update` names it by: {body}"
    );
    assert!(
        body.contains("`completed`") && body.contains("`cancelled`"),
        "names the states the todo tools actually have: {body}"
    );
    assert_eq!(nudges[0].role, Role::User);
    // Not a genuine user turn.
    assert_ne!(nudges[0].origin, MessageOrigin::User);

    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::Notice(n) if n.contains("unfinished TODOs"))),
        "a Notice explains the nudge: {events:?}"
    );

    // Both rounds actually ran, and the turn ended normally afterward.
    let texts: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::Text(t) => Some(t.as_str()),
            _ => None,
        })
        .collect();
    assert!(texts.iter().any(|t| t.contains("implement")), "{texts:?}");
    assert!(texts.iter().any(|t| t.contains("deferring")), "{texts:?}");
    assert!(events.iter().any(|e| matches!(e, AgentEvent::TurnDone)));
}

/// No pending TODOs (empty list, or every item already `completed`) means
/// nothing to nudge about — the turn ends on the first text-only reply,
/// same as before this defense existed. The mock server has only one
/// response queued, so a second round (were one wrongly triggered) would
/// hang the request and fail the `.unwrap()` below.
#[tokio::test]
async fn agent_run_nudges_once_then_ends_on_a_pending_goal() {
    let server = MockServer::start(vec![
        // Round 1: text-only, no tool calls, the goal still pending.
        MockResp::Sse(vec![
            text_chunk("c1", "I've done what I can for now."),
            stop_chunk("c1"),
            "[DONE]".to_string(),
        ]),
        // Round 2 (post-nudge): still text-only — a genuinely blocked or
        // deferring model must be able to stop after its one nudge.
        MockResp::Sse(vec![
            text_chunk("c2", "Still blocked, deferring."),
            stop_chunk("c2"),
            "[DONE]".to_string(),
        ]),
    ])
    .await;

    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    *agent.goal().lock().unwrap() = Some(Goal::new("ship the release".to_string()));

    let mut events: Vec<AgentEvent> = Vec::new();
    agent
        .run_input("do the thing", |ev| events.push(ev.into_event()))
        .await
        .unwrap();

    // Exactly one nudge message, naming the pending goal and carrying the
    // clear instruction.
    let nudges: Vec<&ChatMessage> = agent
        .messages()
        .iter()
        .filter(|m| m.origin == MessageOrigin::Nudge)
        .collect();
    assert_eq!(nudges.len(), 1, "exactly one nudge injected: {nudges:?}");
    let body = nudges[0].content.as_deref().unwrap();
    assert!(body.contains("○ ship the release\n"), "{body}");
    assert!(
        body.contains("not yet achieved"),
        "states the turn was about to end early: {body}"
    );
    assert!(
        body.contains("`goal_clear` (with a `reason`") && body.contains("`goal_pause`"),
        "tells the model how to clear or pause it, with no id: {body}"
    );
    assert!(!body.contains("<id>"), "{body}");
    assert_ne!(nudges[0].origin, MessageOrigin::User);

    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::Notice(n) if n.contains("the goal pending"))),
        "a Notice explains the nudge: {events:?}"
    );

    // Both rounds actually ran, and the turn ended normally afterward.
    let texts: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::Text(t) => Some(t.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        texts.iter().any(|t| t.contains("done what I can")),
        "{texts:?}"
    );
    assert!(texts.iter().any(|t| t.contains("deferring")), "{texts:?}");
    assert!(events.iter().any(|e| matches!(e, AgentEvent::TurnDone)));
}

/// A cleared goal is a resolved goal — the nudge stays silent, exactly
/// as a completed/cancelled TODO does. One mock response queued, so a
/// wrongly-triggered second round would hang the `.unwrap()`.
#[tokio::test]
async fn agent_run_no_nudge_when_the_goal_is_cleared() {
    let server = MockServer::start(vec![MockResp::Sse(vec![
        text_chunk("c1", "All goals resolved."),
        stop_chunk("c1"),
        "[DONE]".to_string(),
    ])])
    .await;

    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    let goal = agent.goal();
    *goal.lock().unwrap() = Some(Goal::new("was the goal".to_string()));
    assert!(matches!(
        crate::apply_goal_op(&goal, crate::GoalOp::Clear),
        crate::GoalOutcome::Cleared(_)
    ));

    let mut events: Vec<AgentEvent> = Vec::new();
    agent
        .run_input("do the thing", |ev| events.push(ev.into_event()))
        .await
        .unwrap();

    assert!(
        !agent
            .messages()
            .iter()
            .any(|m| m.origin == MessageOrigin::Nudge),
        "a cleared goal must not nudge"
    );
    assert!(events.iter().any(|e| matches!(e, AgentEvent::TurnDone)));
}

/// A tool that sleeps past a one-second `goal_nudge_timeout_secs`, so a
/// tool-calling turn is guaranteed to cross the reminder deadline at least once.
/// The sleep is a lower bound on elapsed monotonic time, not an upper one: a
/// loaded machine can stretch the round far enough to cross the deadline again,
/// which is why the tests below assert at least the first reminder rather than an
/// exact count.
struct SlowTool;

#[async_trait::async_trait]
impl hrdr_tools::Tool for SlowTool {
    fn name(&self) -> &'static str {
        "slow"
    }
    fn description(&self) -> &'static str {
        "wait, then return"
    }
    fn parameters(&self) -> serde_json::Value {
        json!({"type": "object", "properties": {}})
    }
    async fn execute(
        &self,
        _args: serde_json::Value,
        _ctx: &hrdr_tools::ToolContext,
    ) -> anyhow::Result<String> {
        tokio::time::sleep(std::time::Duration::from_millis(1_100)).await;
        Ok("done".to_string())
    }
}

/// A long tool-calling turn with an active goal gets the goal reminder
/// *mid-turn*, on its own wall-clock timer — naming the goal and asking for a
/// two-sentence progress update. That is the case the turn-end nudge can never
/// reach.
#[tokio::test]
async fn agent_run_reminds_mid_turn_when_a_goal_is_active() {
    let dir = tempfile::tempdir().unwrap();
    let bodies = Arc::new(std::sync::Mutex::new(Vec::new()));
    let captured = bodies.clone();
    let server = MockServer::start_with_body_hook(
        vec![
            // Round 1: one tool call that outlasts the 1s reminder interval.
            MockResp::Sse(vec![
                tool_start_chunk("c1", "call_1", "slow"),
                tool_args_chunk("c1", "{}"),
                tool_calls_stop_chunk("c1"),
                "[DONE]".to_string(),
            ]),
            // Round 2 (after the mid-turn reminder): text-only, which triggers
            // the ordinary turn-end nudge.
            MockResp::Sse(vec![
                text_chunk("c2", "Progress: half done."),
                stop_chunk("c2"),
                "[DONE]".to_string(),
            ]),
            // Round 3: text-only again — the turn-end nudge already fired once.
            MockResp::Sse(vec![
                text_chunk("c3", "Still working."),
                stop_chunk("c3"),
                "[DONE]".to_string(),
            ]),
        ],
        move |_, body| captured.lock().unwrap().push(body.to_string()),
    )
    .await;

    let mut cfg = test_cfg(server.base_url(), dir.path());
    cfg.goal_nudge_timeout_secs = Some(1);
    let mut agent = Agent::new(cfg).unwrap();
    assert!(agent.register_tool(Arc::new(SlowTool)));
    *agent.goal().lock().unwrap() = Some(Goal {
        content: "ship the release".to_string(),
        status: GoalStatus::Pending,
    });

    let mut events: Vec<AgentEvent> = Vec::new();
    agent
        .run_input("do the thing", |ev| events.push(ev.into_event()))
        .await
        .unwrap();

    let nudges: Vec<&ChatMessage> = agent
        .messages()
        .iter()
        .filter(|m| m.origin == MessageOrigin::Nudge)
        .collect();
    assert!(
        nudges.len() >= 2,
        "at least one mid-turn and one turn-end nudge: {nudges:?}"
    );
    let mid_turn = nudges[0].content.as_deref().unwrap();
    assert!(
        mid_turn.contains("still running"),
        "the first nudge is the mid-turn one: {mid_turn}"
    );
    assert!(
        mid_turn.contains("ship the release"),
        "it names the active goal: {mid_turn}"
    );
    assert!(
        mid_turn.contains("two-sentence") && mid_turn.contains("progress update"),
        "it asks for a two-sentence progress update: {mid_turn}"
    );
    // A loaded machine can cross the 1s deadline again at the top of round 3,
    // after the round-2 turn-end nudge — so identify the turn-end nudge by its
    // text rather than by position, and require it to be the only one.
    let contents: Vec<&str> = nudges
        .iter()
        .map(|n| n.content.as_deref().unwrap())
        .collect();
    let turn_ends = contents
        .iter()
        .filter(|c| c.contains("Your turn was about to end"))
        .count();
    assert_eq!(turn_ends, 1, "exactly one turn-end nudge: {contents:?}");
    let turn_end = contents
        .iter()
        .find(|c| c.contains("Your turn was about to end"))
        .unwrap();
    assert!(
        !turn_end.contains("still running"),
        "the turn-end nudge is not a mid-turn one: {turn_end}"
    );
    assert!(
        contents
            .iter()
            .all(|c| c.contains("still running") || c.contains("Your turn was about to end")),
        "every nudge is one or the other: {contents:?}"
    );

    // The reminder must have reached the model, not merely been pushed after the
    // last request: request 1 is the first one issued after it, so its body
    // carries the text.
    let bodies = bodies.lock().unwrap();
    assert!(
        bodies.len() >= 2,
        "the reminder needs a request to travel on: {bodies:?}"
    );
    assert!(
        bodies[1].contains("Goal reminder while this turn is still running"),
        "the mid-turn reminder is in the second request body: {}",
        bodies[1]
    );

    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::Notice(n) if n.contains("mid-turn goal reminder"))),
        "a Notice explains the mid-turn reminder: {events:?}"
    );
    assert!(events.iter().any(|e| matches!(e, AgentEvent::TurnDone)));
}

/// Without an active goal the same long tool round is silent: no mid-turn
/// reminder, and the text-only reply ends the turn on its own.
#[tokio::test]
async fn agent_run_no_mid_turn_reminder_without_a_goal() {
    let dir = tempfile::tempdir().unwrap();
    let server = MockServer::start(vec![
        MockResp::Sse(vec![
            tool_start_chunk("c1", "call_1", "slow"),
            tool_args_chunk("c1", "{}"),
            tool_calls_stop_chunk("c1"),
            "[DONE]".to_string(),
        ]),
        MockResp::Sse(vec![
            text_chunk("c2", "Done."),
            stop_chunk("c2"),
            "[DONE]".to_string(),
        ]),
    ])
    .await;

    let mut cfg = test_cfg(server.base_url(), dir.path());
    cfg.goal_nudge_timeout_secs = Some(1);
    let mut agent = Agent::new(cfg).unwrap();
    assert!(agent.register_tool(Arc::new(SlowTool)));

    let mut events: Vec<AgentEvent> = Vec::new();
    agent
        .run_input("do the thing", |ev| events.push(ev.into_event()))
        .await
        .unwrap();

    assert!(
        !agent
            .messages()
            .iter()
            .any(|m| m.origin == MessageOrigin::Nudge),
        "no goal, no reminder"
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, AgentEvent::Notice(n) if n.contains("goal reminder"))),
        "{events:?}"
    );
    assert!(events.iter().any(|e| matches!(e, AgentEvent::TurnDone)));
}

/// A paused goal is not active, so it must not draw a mid-turn reminder either
/// — the same exclusion the turn-end nudge applies.
#[tokio::test]
async fn agent_run_no_mid_turn_reminder_for_a_paused_goal() {
    let dir = tempfile::tempdir().unwrap();
    let server = MockServer::start(vec![
        MockResp::Sse(vec![
            tool_start_chunk("c1", "call_1", "slow"),
            tool_args_chunk("c1", "{}"),
            tool_calls_stop_chunk("c1"),
            "[DONE]".to_string(),
        ]),
        MockResp::Sse(vec![
            text_chunk("c2", "Done."),
            stop_chunk("c2"),
            "[DONE]".to_string(),
        ]),
    ])
    .await;

    let mut cfg = test_cfg(server.base_url(), dir.path());
    cfg.goal_nudge_timeout_secs = Some(1);
    let mut agent = Agent::new(cfg).unwrap();
    assert!(agent.register_tool(Arc::new(SlowTool)));
    *agent.goal().lock().unwrap() = Some(Goal {
        content: "later".to_string(),
        status: GoalStatus::Paused,
    });

    let mut events: Vec<AgentEvent> = Vec::new();
    agent
        .run_input("do the thing", |ev| events.push(ev.into_event()))
        .await
        .unwrap();

    assert!(
        !agent
            .messages()
            .iter()
            .any(|m| m.origin == MessageOrigin::Nudge),
        "a paused goal must not nudge"
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, AgentEvent::Notice(n) if n.contains("goal reminder"))),
        "{events:?}"
    );
    assert!(events.iter().any(|e| matches!(e, AgentEvent::TurnDone)));
}

/// `goal_set` works through the model's own tool call: the model
/// sets a goal, and when it then tries to end the turn text-only, the
/// turn-end nudge names the goal it just set. Three rounds: the tool
/// call, the text-only "done" that triggers the nudge, and the reply
/// after the nudge.
#[tokio::test]
async fn agent_run_goal_tool_call_then_turn_end_nudges_with_the_new_goal() {
    let set_args = serde_json::to_string(&json!({
        "content": "ship the release",
    }))
    .unwrap();
    let server = MockServer::start(vec![
        // Round 1: the model calls `goal_set`.
        MockResp::Sse(vec![
            tool_start_chunk("c1", "call_goal", "goal_set"),
            tool_args_chunk("c1", &set_args),
            tool_calls_stop_chunk("c1"),
            "[DONE]".to_string(),
        ]),
        // Round 2: text-only end attempt — must trigger the goal nudge.
        MockResp::Sse(vec![
            text_chunk("c2", "I've done what I can."),
            stop_chunk("c2"),
            "[DONE]".to_string(),
        ]),
        // Round 3 (post-nudge): still text-only, the turn may end.
        MockResp::Sse(vec![
            text_chunk("c3", "Understood."),
            stop_chunk("c3"),
            "[DONE]".to_string(),
        ]),
    ])
    .await;

    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    let mut events: Vec<AgentEvent> = Vec::new();
    agent
        .run_input("plan the work", |ev| events.push(ev.into_event()))
        .await
        .unwrap();

    // The tool call ran and stored the goal.
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::ToolEnd { name, ok: true, .. } if name == "goal_set")),
        "goal tool must have run ok: {events:?}"
    );
    assert_eq!(
        *agent.goal().lock().unwrap(),
        Some(Goal::new("ship the release".to_string())),
        "the goal is stored"
    );

    // The turn-end nudge names the goal the model itself just set.
    let nudges: Vec<&ChatMessage> = agent
        .messages()
        .iter()
        .filter(|m| m.origin == MessageOrigin::Nudge)
        .collect();
    assert_eq!(nudges.len(), 1, "exactly one nudge: {nudges:?}");
    let body = nudges[0].content.as_deref().unwrap();
    assert!(body.contains("ship the release"), "{body}");
    assert!(body.contains("`goal_clear` (with a `reason`"), "{body}");
}

/// Pausing a goal via `goal_pause` lets the turn end cleanly without a
/// pending-goal nudge, and calling `goal_resume` restores the pending-goal nudge
/// on the next turn.
#[tokio::test]
async fn agent_run_goal_pause_suppresses_nudge_and_resume_restores_it() {
    let set_args = serde_json::to_string(&json!({
        "content": "ship the release",
    }))
    .unwrap();
    let no_args = "{}";
    let server = MockServer::start(vec![
        // Turn 1, round 1: set the goal.
        MockResp::Sse(vec![
            tool_start_chunk("c1", "call_set", "goal_set"),
            tool_args_chunk("c1", &set_args),
            tool_calls_stop_chunk("c1"),
            "[DONE]".to_string(),
        ]),
        // Turn 1, round 2: pause the goal.
        MockResp::Sse(vec![
            tool_start_chunk("c2", "call_pause", "goal_pause"),
            tool_args_chunk("c2", no_args),
            tool_calls_stop_chunk("c2"),
            "[DONE]".to_string(),
        ]),
        // Turn 1, round 3: text-only end — paused goal must NOT nudge.
        MockResp::Sse(vec![
            text_chunk("c3", "Paused for now."),
            stop_chunk("c3"),
            "[DONE]".to_string(),
        ]),
        // Turn 2, round 1: resume the goal.
        MockResp::Sse(vec![
            tool_start_chunk("c4", "call_resume", "goal_resume"),
            tool_args_chunk("c4", no_args),
            tool_calls_stop_chunk("c4"),
            "[DONE]".to_string(),
        ]),
        // Turn 2, round 2: text-only end — resumed goal must trigger a nudge.
        MockResp::Sse(vec![
            text_chunk("c5", "Still working."),
            stop_chunk("c5"),
            "[DONE]".to_string(),
        ]),
        // Turn 2, round 3 (post-nudge): text-only end.
        MockResp::Sse(vec![
            text_chunk("c6", "Understood."),
            stop_chunk("c6"),
            "[DONE]".to_string(),
        ]),
    ])
    .await;

    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();

    // Turn 1: set + pause ends cleanly without nudging.
    let mut turn1_events: Vec<AgentEvent> = Vec::new();
    agent
        .run_input("set a goal then park it", |ev| {
            turn1_events.push(ev.into_event())
        })
        .await
        .unwrap();

    {
        let goal = agent.goal().lock().unwrap().clone();
        assert!(
            goal.as_ref().is_some_and(Goal::is_paused),
            "the paused goal stays stored: {goal:?}, events: {turn1_events:?}"
        );
    }
    assert!(
        !agent
            .messages()
            .iter()
            .any(|m| m.origin == MessageOrigin::Nudge),
        "a paused goal must not nudge"
    );
    assert!(
        turn1_events
            .iter()
            .any(|e| matches!(e, AgentEvent::TurnDone))
    );

    // Turn 2: resume restores the pending-goal nudge.
    let mut turn2_events: Vec<AgentEvent> = Vec::new();
    agent
        .run_input("pick the goal back up", |ev| {
            turn2_events.push(ev.into_event())
        })
        .await
        .unwrap();

    {
        let goal = agent.goal().lock().unwrap().clone();
        assert!(
            goal.as_ref().is_some_and(Goal::is_active),
            "the resumed goal stays stored and active: {goal:?}"
        );
    }
    let nudges: Vec<&ChatMessage> = agent
        .messages()
        .iter()
        .filter(|m| m.origin == MessageOrigin::Nudge)
        .collect();
    assert_eq!(nudges.len(), 1, "resumed goal must nudge once: {nudges:?}");
    let body = nudges[0].content.as_deref().unwrap();
    assert!(body.contains("ship the release"), "{body}");
    assert!(
        turn2_events
            .iter()
            .any(|e| matches!(e, AgentEvent::TurnDone))
    );
}

fn running_watch(id: u64) -> hrdr_tools::BackgroundTask {
    hrdr_tools::BackgroundTask {
        id,
        kind: hrdr_tools::BackgroundKind::Command,
        command_type: hrdr_tools::ShellCommandType::Watch,
        label: "watch: ci".to_string(),
        ..Default::default()
    }
}

/// A repeating watch as the shell tool registers it: one row that stays running
/// between runs, each run reporting on a row of its own.
fn repeating_watch(id: u64) -> hrdr_tools::BackgroundTask {
    hrdr_tools::BackgroundTask {
        repeat: Some(hrdr_tools::RepeatSpec::Command("listen".to_string())),
        label: "watch: listen".to_string(),
        ..running_watch(id)
    }
}

pub(super) fn todo_item(content: &str, status: &str, waits_on: Option<u64>) -> TodoItem {
    TodoItem {
        content: content.to_string(),
        id: 0,
        status: status.to_string(),
        evidence: None,
        waits_on,
    }
}

/// While a one-shot watch runs, the turn-end nudge stays quiet — for an item
/// linked to the watch and for an open item that links nothing: ending the turn
/// to wait for background work is the right move, and the watch's report wakes
/// the agent to the list. The idle-wait nudge is the one that still arms in that
/// state, so a stuck command cannot leave the session idle forever.
#[tokio::test]
async fn agent_run_no_todo_nudge_while_a_watch_runs_and_the_idle_nudge_stays_armed() {
    let server = MockServer::start(vec![MockResp::Sse(vec![
        text_chunk("c1", "Waiting on CI."),
        stop_chunk("c1"),
        "[DONE]".to_string(),
    ])])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    agent
        .background_tasks()
        .lock()
        .unwrap()
        .push(running_watch(70));
    *agent.todos().lock().unwrap() = vec![
        todo_item("confirm the release published", "in_progress", Some(70)),
        todo_item("write release notes", "pending", None),
    ];
    assert!(agent.has_running_background_work(), "the watch is running");

    let mut events: Vec<AgentEvent> = Vec::new();
    agent
        .run_input("release it", |ev| events.push(ev.into_event()))
        .await
        .unwrap();

    assert!(
        !agent
            .messages()
            .iter()
            .any(|m| m.origin == MessageOrigin::Nudge),
        "no turn-end nudge while a watch runs"
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, AgentEvent::Notice(n) if n.contains("unfinished TODOs"))),
        "no nudge Notice: {events:?}"
    );
    assert!(events.iter().any(|e| matches!(e, AgentEvent::TurnDone)));
    assert!(
        IdleNudgeSnapshot::from_state(
            &agent.todos(),
            &agent.goal(),
            &agent.background_tasks(),
            &agent.registry,
        )
        .is_some(),
        "the idle-wait nudge stays armed while the watch runs"
    );
}

/// A repeating watch holds the turn-end nudge back the same way — for the open
/// item that links nothing too, so the gate and not the link rule is what
/// keeps the turn quiet. The idle-wait nudge does not arm on it either: a watch
/// that listens for hours says nothing about being stuck. A session whose only
/// background work is a repeating watch is woken by the watch's own runs
/// instead.
#[tokio::test]
async fn agent_run_no_todo_nudge_while_a_repeating_watch_listens() {
    let server = MockServer::start(vec![MockResp::Sse(vec![
        text_chunk("c1", "Waiting for a message."),
        stop_chunk("c1"),
        "[DONE]".to_string(),
    ])])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    agent
        .background_tasks()
        .lock()
        .unwrap()
        .push(repeating_watch(74));
    *agent.todos().lock().unwrap() = vec![
        todo_item("answer the message", "in_progress", Some(74)),
        todo_item("write release notes", "pending", None),
    ];
    assert!(
        agent.has_running_background_work(),
        "the watch is listening"
    );

    let mut events: Vec<AgentEvent> = Vec::new();
    agent
        .run_input("wait for it", |ev| events.push(ev.into_event()))
        .await
        .unwrap();

    assert!(
        !agent
            .messages()
            .iter()
            .any(|m| m.origin == MessageOrigin::Nudge),
        "no turn-end nudge while a repeating watch listens"
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, AgentEvent::Notice(n) if n.contains("unfinished TODOs"))),
        "no nudge Notice: {events:?}"
    );
    assert!(events.iter().any(|e| matches!(e, AgentEvent::TurnDone)));
    assert!(
        IdleNudgeSnapshot::from_state(
            &agent.todos(),
            &agent.goal(),
            &agent.background_tasks(),
            &agent.registry,
        )
        .is_none(),
        "a repeating watch never arms the idle-wait nudge"
    );
}

/// The same gate for a running background `shell` command: an open item that
/// links nothing is not nudged while the command runs, and the idle-wait nudge
/// stays armed so a stuck command is still noticed.
#[tokio::test]
async fn agent_run_no_todo_nudge_while_a_background_shell_command_runs() {
    let server = MockServer::start(vec![MockResp::Sse(vec![
        text_chunk("c1", "The gate is still running."),
        stop_chunk("c1"),
        "[DONE]".to_string(),
    ])])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    agent
        .background_tasks()
        .lock()
        .unwrap()
        .push(background_shell(36, false));
    *agent.todos().lock().unwrap() = vec![todo_item("write release notes", "pending", None)];
    assert!(agent.has_running_background_work());

    let mut events: Vec<AgentEvent> = Vec::new();
    agent
        .run_input("run the gate", |ev| events.push(ev.into_event()))
        .await
        .unwrap();

    assert!(
        !agent
            .messages()
            .iter()
            .any(|m| m.origin == MessageOrigin::Nudge),
        "no turn-end nudge while a background shell command runs"
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, AgentEvent::Notice(n) if n.contains("unfinished TODOs"))),
        "no nudge Notice: {events:?}"
    );
    assert!(events.iter().any(|e| matches!(e, AgentEvent::TurnDone)));
    assert!(
        IdleNudgeSnapshot::from_state(
            &agent.todos(),
            &agent.goal(),
            &agent.background_tasks(),
            &agent.registry,
        )
        .is_some(),
        "the idle-wait nudge stays armed while the command runs"
    );
}

/// Once the background command has finished, nothing is running, so the
/// unfinished TODO is nudged again as usual.
#[tokio::test]
async fn agent_run_nudges_unfinished_todos_once_the_background_shell_command_finished() {
    let server = MockServer::start(vec![
        MockResp::Sse(vec![
            text_chunk("c1", "The gate passed."),
            stop_chunk("c1"),
            "[DONE]".to_string(),
        ]),
        MockResp::Sse(vec![
            text_chunk("c2", "Deferring the notes."),
            stop_chunk("c2"),
            "[DONE]".to_string(),
        ]),
    ])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    agent
        .background_tasks()
        .lock()
        .unwrap()
        .push(background_shell(36, true));
    *agent.todos().lock().unwrap() = vec![todo_item("write release notes", "pending", None)];
    assert!(!agent.has_running_background_work());

    agent.run_input("check the gate", |_| {}).await.unwrap();

    let nudges: Vec<&ChatMessage> = agent
        .messages()
        .iter()
        .filter(|m| m.origin == MessageOrigin::Nudge)
        .collect();
    assert_eq!(nudges.len(), 1, "exactly one TODO nudge: {nudges:?}");
    let body = nudges[0].content.as_deref().unwrap_or_default();
    assert!(body.contains("write release notes"), "{body}");
}

/// A repeating watch's run reports on a row of its own, while the items that
/// wait name the watch's row: the run's report still names them, so the agent
/// reassesses them instead of leaving them parked. The note says the watch is
/// still listening and keeps the link — it must not read as the watch's end,
/// which the same message contradicts.
#[tokio::test]
async fn a_delivered_watch_run_names_the_items_waiting_on_its_watch() {
    let mut agent = Agent::new(AgentConfig::default()).unwrap();
    agent
        .background_tasks()
        .lock()
        .unwrap()
        .push(repeating_watch(81));
    agent
        .background_tasks()
        .lock()
        .unwrap()
        .push(hrdr_tools::BackgroundTask {
            id: 82,
            kind: hrdr_tools::BackgroundKind::WatchRun { watch: 81 },
            label: "watch #81 run 1: listen".to_string(),
            done: true,
            result: Some("a message arrived".to_string()),
            finished_at: Some(std::time::SystemTime::now()),
            ..Default::default()
        });
    *agent.todos().lock().unwrap() = vec![
        todo_item("answer the message", "in_progress", Some(81)),
        todo_item("unrelated", "pending", None),
    ];

    agent.drain_background(&mut |_| {}).await;

    let delivered = agent
        .messages()
        .last()
        .and_then(|m| m.content.as_deref())
        .unwrap_or_default()
        .to_string();
    assert!(delivered.contains("a message arrived"), "{delivered}");
    assert!(
        delivered.contains("waiting on #81, which just reported a run and is still listening"),
        "the run's report names the items waiting on its watch, as still \
         listening: {delivered}"
    );
    assert!(
        delivered.contains("keep its `waits_on`"),
        "the link the report just made valid stays: {delivered}"
    );
    assert!(
        !delivered.contains("which has ended"),
        "the watch has not ended: {delivered}"
    );
    assert!(delivered.contains("answer the message"), "{delivered}");
    assert!(!delivered.contains("unrelated"), "{delivered}");
}

/// A link to a watch that has already ended blocks nothing: the item is nudged
/// like any other unfinished one.
#[tokio::test]
async fn agent_run_nudges_an_item_whose_watch_has_ended() {
    let server = MockServer::start(vec![
        MockResp::Sse(vec![
            text_chunk("c1", "Done for now."),
            stop_chunk("c1"),
            "[DONE]".to_string(),
        ]),
        MockResp::Sse(vec![
            text_chunk("c2", "Deferring."),
            stop_chunk("c2"),
            "[DONE]".to_string(),
        ]),
    ])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    let mut ended = running_watch(72);
    ended.done = true;
    ended.delivered = true;
    agent.background_tasks().lock().unwrap().push(ended);
    *agent.todos().lock().unwrap() = vec![todo_item(
        "confirm the release published",
        "in_progress",
        Some(72),
    )];

    agent.run_input("release it", |_| {}).await.unwrap();

    assert!(
        agent
            .messages()
            .iter()
            .any(|m| m.origin == MessageOrigin::Nudge),
        "a stale link must not leave the item blocked forever"
    );
}

/// In a chain the prerequisite is still open work, so it is nudged; the
/// dependent that waits on it is left alone.
#[tokio::test]
async fn agent_run_nudges_the_open_prerequisite_of_a_chain_but_not_the_dependent() {
    let server = MockServer::start(vec![
        MockResp::Sse(vec![
            text_chunk("c1", "Working on the prerequisite."),
            stop_chunk("c1"),
            "[DONE]".to_string(),
        ]),
        MockResp::Sse(vec![
            text_chunk("c2", "Still working."),
            stop_chunk("c2"),
            "[DONE]".to_string(),
        ]),
    ])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    let mut prerequisite = todo_item("write the fix", "in_progress", None);
    prerequisite.id = 1;
    let mut dependent = todo_item("add a test", "pending", None);
    dependent.id = 2;
    dependent.waits_on = Some(1);
    *agent.todos().lock().unwrap() = vec![prerequisite, dependent];

    agent.run_input("fix it", |_| {}).await.unwrap();

    let nudge = agent
        .messages()
        .iter()
        .find(|m| m.origin == MessageOrigin::Nudge)
        .expect("the open prerequisite is still work to finish");
    let body = nudge.content.clone().unwrap_or_default();
    let (unfinished, waiting) = body
        .split_once("Waiting, not unfinished")
        .unwrap_or((body.as_str(), ""));
    assert!(unfinished.contains("write the fix"), "{body}");
    assert!(
        !unfinished.contains("add a test"),
        "the dependent is blocked, not unfinished: {body}"
    );
    assert!(
        waiting.contains("#2 add a test (waits on #1)"),
        "the dependent is waiting and must stay visible: {body}"
    );
}

/// Once the prerequisite is done the link is inert, so the dependent is nudged
/// like any other unfinished item.
#[tokio::test]
async fn agent_run_nudges_an_item_whose_prerequisite_completed() {
    let server = MockServer::start(vec![
        MockResp::Sse(vec![
            text_chunk("c1", "The prerequisite is done."),
            stop_chunk("c1"),
            "[DONE]".to_string(),
        ]),
        MockResp::Sse(vec![
            text_chunk("c2", "Deferring the chained item."),
            stop_chunk("c2"),
            "[DONE]".to_string(),
        ]),
    ])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    let mut prerequisite = todo_item("write the fix", "completed", None);
    prerequisite.id = 1;
    prerequisite.evidence = Some("cargo test: 155 passed".into());
    let mut dependent = todo_item("add a test", "pending", None);
    dependent.id = 2;
    dependent.waits_on = Some(1);
    *agent.todos().lock().unwrap() = vec![prerequisite, dependent];

    agent.run_input("fix it", |_| {}).await.unwrap();

    let nudge = agent
        .messages()
        .iter()
        .find(|m| m.origin == MessageOrigin::Nudge)
        .expect("a completed prerequisite must not leave the item blocked");
    let body = nudge.content.clone().unwrap_or_default();
    assert!(body.contains("add a test"), "{body}");
}

/// The watch's delivery names the items that waited on it, whatever its
/// outcome, so the agent reassesses them instead of leaving them parked.
#[tokio::test]
async fn a_delivered_watch_names_the_items_waiting_on_it() {
    let mut agent = Agent::new(AgentConfig::default()).unwrap();
    let mut finished = running_watch(73);
    finished.done = true;
    finished.result = Some("watch #73 timed out after 60s".to_string());
    agent.background_tasks().lock().unwrap().push(finished);
    *agent.todos().lock().unwrap() = vec![
        todo_item("confirm the release published", "in_progress", Some(73)),
        todo_item("unrelated", "pending", None),
    ];

    agent.drain_background(&mut |_| {}).await;

    let delivered = agent
        .messages()
        .last()
        .and_then(|m| m.content.as_deref())
        .unwrap_or_default()
        .to_string();
    assert!(delivered.contains("timed out"), "{delivered}");
    assert!(delivered.contains("waiting on #73"), "{delivered}");
    assert!(
        delivered.contains("confirm the release published"),
        "{delivered}"
    );
    assert!(!delivered.contains("unrelated"), "{delivered}");
}

/// No pending TODOs (empty list, or every item already `completed`) means
/// nothing to nudge about — the turn ends on the first text-only reply,
/// same as before this defense existed. The mock server has only one
/// response queued, so a second round (were one wrongly triggered) would
/// hang the request and fail the `.unwrap()` below.
#[tokio::test]
async fn agent_run_no_nudge_when_todos_all_completed() {
    let server = MockServer::start(vec![MockResp::Sse(vec![
        text_chunk("c1", "All done."),
        stop_chunk("c1"),
        "[DONE]".to_string(),
    ])])
    .await;

    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    *agent.todos().lock().unwrap() = vec![TodoItem {
        content: "write the fix".to_string(),
        id: 0,
        status: "completed".to_string(),
        evidence: None,
        waits_on: None,
    }];

    let mut events: Vec<AgentEvent> = Vec::new();
    agent
        .run_input("do the thing", |ev| events.push(ev.into_event()))
        .await
        .unwrap();

    assert!(
        !agent
            .messages()
            .iter()
            .any(|m| m.origin == MessageOrigin::Nudge),
        "no nudge when every TODO is completed"
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, AgentEvent::Notice(n) if n.contains("unfinished TODOs"))),
        "no nudge Notice: {events:?}"
    );
    assert!(events.iter().any(|e| matches!(e, AgentEvent::TurnDone)));
}

/// No nudge when every TODO is either completed or cancelled.
#[tokio::test]
async fn agent_run_no_nudge_when_todos_completed_or_cancelled() {
    let server = MockServer::start(vec![MockResp::Sse(vec![
        text_chunk("c1", "All done."),
        stop_chunk("c1"),
        "[DONE]".to_string(),
    ])])
    .await;

    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    *agent.todos().lock().unwrap() = vec![
        TodoItem {
            content: "write the fix".to_string(),
            id: 0,
            status: "completed".to_string(),
            evidence: None,
            waits_on: None,
        },
        TodoItem {
            content: "skip the other".to_string(),
            id: 0,
            status: "cancelled".to_string(),
            evidence: None,
            waits_on: None,
        },
    ];

    let mut events: Vec<AgentEvent> = Vec::new();
    agent
        .run_input("do the thing", |ev| events.push(ev.into_event()))
        .await
        .unwrap();

    assert!(
        !agent
            .messages()
            .iter()
            .any(|m| m.origin == MessageOrigin::Nudge),
        "no nudge when every TODO is completed or cancelled"
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, AgentEvent::Notice(n) if n.contains("unfinished TODOs"))),
        "no nudge Notice: {events:?}"
    );
    assert!(events.iter().any(|e| matches!(e, AgentEvent::TurnDone)));
}

/// Register a running background sub-agent entry (`bg_id = Some(bg_id)`,
/// `running = true`) in `agent.registry` for turn-loop nudge tests.
fn register_background_subagent(agent: &Agent, key: u64, bg_id: u64, dir: &std::path::Path) {
    let sub = Agent::new(test_cfg("http://127.0.0.1:1".to_string(), dir)).unwrap();
    agent.registry.register(crate::AgentEntry {
        key,
        bg_id: Some(bg_id),
        tool_id: None,
        label: "bg-subagent".to_string(),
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
        usage: crate::AgentUsage::default(),
        events: crate::event_log(),
        stamp: std::sync::Arc::new(crate::StampSource::new()),
        reasoning_open: false,
        pending_notices: Vec::new(),
        turn: crate::TurnStats::default(),
        agent: crate::AgentState::Loaded(AgentHandle::new(sub)),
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
        residency: None,
    });
}

/// Pending TODOs may describe work delegated to a background sub-agent.
/// While one is running, a text-only response ends normally instead of
/// injecting a false "continue now" nudge.
#[tokio::test]
async fn agent_run_no_nudge_while_a_background_subagent_is_running() {
    let server = MockServer::start(vec![MockResp::Sse(vec![
        text_chunk("c1", "The review agent is still running."),
        stop_chunk("c1"),
        "[DONE]".to_string(),
    ])])
    .await;

    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    *agent.todos().lock().unwrap() = vec![TodoItem {
        content: "review the change".to_string(),
        id: 0,
        status: "in_progress".to_string(),
        evidence: None,
        waits_on: None,
    }];
    let handle = tokio::spawn(async {
        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
    });
    agent.bg_handles.lock().unwrap().push((1, handle));
    register_background_subagent(&agent, 1, 1, dir.path());
    assert!(agent.has_running_subagent());

    let mut events: Vec<AgentEvent> = Vec::new();
    agent
        .run_input("review it", |ev| events.push(ev.into_event()))
        .await
        .unwrap();

    assert!(
        !agent
            .messages()
            .iter()
            .any(|m| m.origin == MessageOrigin::Nudge),
        "no nudge while delegated work is running"
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, AgentEvent::Notice(n) if n.contains("unfinished TODOs"))),
        "no nudge Notice: {events:?}"
    );
    assert!(events.iter().any(|e| matches!(e, AgentEvent::TurnDone)));
}

/// A pending goal does not fire a turn-end nudge while a background sub-agent
/// is still running.
#[tokio::test]
async fn agent_run_no_goal_nudge_while_a_background_subagent_is_running() {
    let server = MockServer::start(vec![MockResp::Sse(vec![
        text_chunk("c1", "Waiting on the sub-agent."),
        stop_chunk("c1"),
        "[DONE]".to_string(),
    ])])
    .await;

    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    *agent.goal().lock().unwrap() = Some(Goal {
        content: "ship the fix".to_string(),
        status: GoalStatus::Pending,
    });
    register_background_subagent(&agent, 1, 1, dir.path());
    assert!(agent.has_running_subagent());

    let mut events: Vec<AgentEvent> = Vec::new();
    agent
        .run_input("check status", |ev| events.push(ev.into_event()))
        .await
        .unwrap();

    assert!(
        !agent
            .messages()
            .iter()
            .any(|m| m.origin == MessageOrigin::Nudge),
        "no goal nudge while delegated work is running"
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, AgentEvent::Notice(n) if n.contains("the goal pending"))),
        "no goal nudge Notice: {events:?}"
    );
    assert!(events.iter().any(|e| matches!(e, AgentEvent::TurnDone)));
}

fn background_shell(id: u64, done: bool) -> hrdr_tools::BackgroundTask {
    hrdr_tools::BackgroundTask {
        id,
        kind: hrdr_tools::BackgroundKind::Command,
        label: "shell: gatr job -- cargo nextest run".to_string(),
        done,
        // A finished row's report has already been read, so the turn does not
        // fold it in: the row is only there to be finished.
        result: done.then(|| "[exit status: 0]".to_string()),
        delivered: done,
        ..Default::default()
    }
}

/// A pending goal does not fire a turn-end nudge while a background `shell`
/// command is still running: the model is waiting for it, and in an
/// interactive session its delivery wakes the agent to reconsider the goal.
#[tokio::test]
async fn agent_run_no_goal_nudge_while_a_background_shell_command_is_running() {
    let server = MockServer::start(vec![MockResp::Sse(vec![
        text_chunk("c1", "Waiting on the gate."),
        stop_chunk("c1"),
        "[DONE]".to_string(),
    ])])
    .await;

    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    *agent.goal().lock().unwrap() = Some(Goal {
        content: "ship the fix".to_string(),
        status: GoalStatus::Pending,
    });
    agent
        .background_tasks()
        .lock()
        .unwrap()
        .push(background_shell(36, false));
    assert!(!agent.has_running_subagent());
    assert!(agent.has_running_background_work());

    let mut events: Vec<AgentEvent> = Vec::new();
    agent
        .run_input("run the gate", |ev| events.push(ev.into_event()))
        .await
        .unwrap();

    assert!(
        !agent
            .messages()
            .iter()
            .any(|m| m.origin == MessageOrigin::Nudge),
        "no goal nudge while a background shell command is running"
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, AgentEvent::Notice(n) if n.contains("the goal pending"))),
        "no goal nudge Notice: {events:?}"
    );
    assert!(events.iter().any(|e| matches!(e, AgentEvent::TurnDone)));
}

/// Once the background `shell` command has finished, nothing is running, so a
/// turn that ends with a goal still pending is nudged as usual.
#[tokio::test]
async fn agent_run_nudges_pending_goals_once_the_background_shell_command_has_finished() {
    let server = MockServer::start(vec![
        MockResp::Sse(vec![
            text_chunk("c1", "The gate passed."),
            stop_chunk("c1"),
            "[DONE]".to_string(),
        ]),
        MockResp::Sse(vec![
            text_chunk("c2", "Continuing."),
            stop_chunk("c2"),
            "[DONE]".to_string(),
        ]),
    ])
    .await;

    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    *agent.goal().lock().unwrap() = Some(Goal {
        content: "ship the fix".to_string(),
        status: GoalStatus::Pending,
    });
    agent
        .background_tasks()
        .lock()
        .unwrap()
        .push(background_shell(36, true));
    assert!(!agent.has_running_background_work());

    let mut events: Vec<AgentEvent> = Vec::new();
    agent
        .run_input("check the gate", |ev| events.push(ev.into_event()))
        .await
        .unwrap();

    let nudges: Vec<&ChatMessage> = agent
        .messages()
        .iter()
        .filter(|m| m.origin == MessageOrigin::Nudge)
        .collect();
    assert_eq!(nudges.len(), 1, "exactly one goal nudge: {nudges:?}");
    assert!(
        nudges[0]
            .content
            .as_deref()
            .unwrap_or("")
            .contains("ship the fix"),
        "nudge must name the pending goal: {:?}",
        nudges[0].content
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::Notice(n) if n.contains("the goal pending"))),
        "expected a goal-pending Notice: {events:?}"
    );
    assert!(events.iter().any(|e| matches!(e, AgentEvent::TurnDone)));
}

/// A settled, retained sub-agent still has a lingering background task handle
/// (`bg_handle_count() > 0`), but it is no longer running — so an unfinished
/// TODO must still trigger the turn-end nudge.
#[tokio::test]
async fn agent_run_nudges_unfinished_todo_when_subagent_is_settled_and_retained() {
    let server = MockServer::start(vec![
        MockResp::Sse(vec![
            text_chunk("c1", "I'll finish reviewing shortly."),
            stop_chunk("c1"),
            "[DONE]".to_string(),
        ]),
        MockResp::Sse(vec![
            text_chunk("c2", "Understood, continuing."),
            stop_chunk("c2"),
            "[DONE]".to_string(),
        ]),
    ])
    .await;

    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    *agent.todos().lock().unwrap() = vec![TodoItem {
        content: "review the change".to_string(),
        id: 0,
        status: "in_progress".to_string(),
        evidence: None,
        waits_on: None,
    }];
    let handle = tokio::spawn(async {
        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
    });
    agent.bg_handles.lock().unwrap().push((1, handle));
    register_background_subagent(&agent, 1, 1, dir.path());
    assert!(matches!(
        agent.registry.continue_or_finish(1),
        crate::TurnEnd::Retained(_)
    ));
    assert_eq!(
        agent.bg_handle_count(),
        1,
        "lingering retention task keeps bg_handle_count > 0"
    );
    assert!(
        !agent.has_running_subagent(),
        "settled retained sub-agent is not running"
    );

    let mut events: Vec<AgentEvent> = Vec::new();
    agent
        .run_input("review it", |ev| events.push(ev.into_event()))
        .await
        .unwrap();

    let nudges: Vec<&ChatMessage> = agent
        .messages()
        .iter()
        .filter(|m| m.origin == MessageOrigin::Nudge)
        .collect();
    assert_eq!(
        nudges.len(),
        1,
        "settled retained sub-agent must not suppress TODO nudge: {nudges:?}"
    );
    assert!(
        nudges[0]
            .content
            .as_deref()
            .unwrap_or("")
            .contains("review the change"),
        "nudge must name the unfinished TODO: {:?}",
        nudges[0].content
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::Notice(n) if n.contains("unfinished TODOs"))),
        "expected unfinished TODOs Notice: {events:?}"
    );
    assert!(events.iter().any(|e| matches!(e, AgentEvent::TurnDone)));
}

/// A settled, retained sub-agent with a lingering task handle must not suppress
/// the turn-end goal nudge either.
#[tokio::test]
async fn agent_run_nudges_pending_goal_when_subagent_is_settled_and_retained() {
    let server = MockServer::start(vec![
        MockResp::Sse(vec![
            text_chunk("c1", "Done for now."),
            stop_chunk("c1"),
            "[DONE]".to_string(),
        ]),
        MockResp::Sse(vec![
            text_chunk("c2", "Continuing toward the goal."),
            stop_chunk("c2"),
            "[DONE]".to_string(),
        ]),
    ])
    .await;

    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(test_cfg(server.base_url(), dir.path())).unwrap();
    *agent.goal().lock().unwrap() = Some(Goal {
        content: "ship the fix".to_string(),
        status: GoalStatus::Pending,
    });
    let handle = tokio::spawn(async {
        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
    });
    agent.bg_handles.lock().unwrap().push((1, handle));
    register_background_subagent(&agent, 1, 1, dir.path());
    assert!(matches!(
        agent.registry.continue_or_finish(1),
        crate::TurnEnd::Retained(_)
    ));
    assert_eq!(
        agent.bg_handle_count(),
        1,
        "lingering retention task keeps bg_handle_count > 0"
    );
    assert!(
        !agent.has_running_subagent(),
        "settled retained sub-agent is not running"
    );

    let mut events: Vec<AgentEvent> = Vec::new();
    agent
        .run_input("check status", |ev| events.push(ev.into_event()))
        .await
        .unwrap();

    let nudges: Vec<&ChatMessage> = agent
        .messages()
        .iter()
        .filter(|m| m.origin == MessageOrigin::Nudge)
        .collect();
    assert_eq!(
        nudges.len(),
        1,
        "settled retained sub-agent must not suppress goal nudge: {nudges:?}"
    );
    assert!(
        nudges[0]
            .content
            .as_deref()
            .unwrap_or("")
            .contains("ship the fix"),
        "nudge must name the pending goal: {:?}",
        nudges[0].content
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::Notice(n) if n.contains("the goal pending"))),
        "expected a goal-pending Notice: {events:?}"
    );
    assert!(events.iter().any(|e| matches!(e, AgentEvent::TurnDone)));
}

/// End to end through the real dispatch: the same `read` three times over,
/// succeeding every time, and the third result carries the nudge. Guards
/// the wiring (`finish_tool_call` asking the registry for the opt-out) that
/// the `RepeatGuard` unit tests can't see.
#[tokio::test]
async fn agent_run_nudges_an_identical_call_that_keeps_succeeding() {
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
        MockResp::Sse(vec![
            text_chunk("c4", "Done."),
            stop_chunk("c4"),
            "[DONE]".to_string(),
        ]),
    ])
    .await;

    let mut cfg = test_cfg(server.base_url(), dir.path());
    cfg.max_steps = 5;
    let mut agent = Agent::new(cfg).unwrap();
    agent.run_input("read it", |_| {}).await.unwrap();

    let nudged: Vec<&str> = agent
        .messages()
        .iter()
        .filter(|m| m.role == Role::Tool)
        .filter_map(|m| m.content.as_deref())
        .filter(|c| c.contains("cannot tell you anything new"))
        .collect();
    assert_eq!(
        nudged.len(),
        1,
        "only the third identical call is nudged: {nudged:?}"
    );
    assert!(
        nudged[0].contains("this exact read call 3 times"),
        "{nudged:?}"
    );
}

/// The mid-turn memory reminder's exact wording, pinned here the way the
/// goal-reminder tests pin theirs.
const MID_TURN_MEMORY_NUDGE: &str = "[Memory reminder while this turn is still \
running. Save anything durable you learned with `memory_write` now — user \
preferences, corrections, decisions, gotchas — and nothing the repo, git \
history or AGENTS.md already records.]";

fn memory_nudges(agent: &Agent) -> Vec<&ChatMessage> {
    agent
        .messages()
        .iter()
        .filter(|m| m.origin == MessageOrigin::Nudge)
        .collect()
}

/// A long tool-calling turn is reminded to save durable facts on the same
/// wall-clock cadence as the goal reminder: not before the interval elapses,
/// and again after each reset timer elapses. A loaded machine can cross the
/// one-second deadline at the top of the first round too, so the count is a
/// lower bound and the reminders are identified by their text, as in the
/// goal-reminder test.
#[tokio::test]
async fn agent_run_mid_turn_memory_reminder_fires_on_the_interval() {
    let dir = tempfile::tempdir().unwrap();
    let bodies = Arc::new(std::sync::Mutex::new(Vec::new()));
    let captured = bodies.clone();
    let slow_round = |id: &str, call: &str| {
        MockResp::Sse(vec![
            tool_start_chunk(id, call, "slow"),
            tool_args_chunk(id, "{}"),
            tool_calls_stop_chunk(id),
            "[DONE]".to_string(),
        ])
    };
    let server = MockServer::start_with_body_hook(
        vec![
            slow_round("c1", "call_1"),
            slow_round("c2", "call_2"),
            MockResp::Sse(vec![
                text_chunk("c3", "Done."),
                stop_chunk("c3"),
                "[DONE]".to_string(),
            ]),
        ],
        move |_, body| captured.lock().unwrap().push(body.to_string()),
    )
    .await;

    let mut cfg = memory_test_cfg(server.base_url(), dir.path());
    cfg.memory_nudge_timeout_secs = Some(1);
    let mut agent = Agent::new(cfg).unwrap();
    assert!(
        agent.has_memory_write(),
        "control: memory_write is registered"
    );
    assert!(agent.register_tool(Arc::new(SlowTool)));

    let mut events: Vec<AgentEvent> = Vec::new();
    agent
        .run_input("do the thing", |ev| events.push(ev.into_event()))
        .await
        .unwrap();

    let nudges = memory_nudges(&agent);
    assert!(
        nudges.len() >= 2,
        "at least one reminder per elapsed interval: {nudges:?}"
    );
    for nudge in &nudges {
        assert_eq!(nudge.role, Role::User);
        assert_eq!(
            crate::strip_user_timestamp(nudge.content.as_deref().unwrap()),
            MID_TURN_MEMORY_NUDGE
        );
    }
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, AgentEvent::Notice(n)
                if n == "mid-turn memory reminder sent — saving durable facts"))
            .count(),
        nudges.len(),
        "each reminder has its own Notice: {events:?}"
    );

    let bodies = bodies.lock().unwrap();
    assert_eq!(bodies.len(), 3, "three rounds ran: {bodies:?}");
    assert!(
        bodies[1].contains("Memory reminder while this turn is still running"),
        "the reminder travels on the round after the interval: {}",
        bodies[1]
    );
    assert!(
        bodies[1].contains(MID_TURN_MEMORY_NUDGE),
        "the request carries the exact text: {}",
        bodies[1]
    );
    assert!(
        bodies[2].contains("Memory reminder while this turn is still running"),
        "and again after the reset timer elapses: {}",
        bodies[2]
    );
}

/// A turn shorter than `memory_nudge_timeout_secs` is never nudged to save
/// memories, however many rounds it runs inside the interval.
#[tokio::test]
async fn agent_run_no_mid_turn_memory_reminder_before_the_interval() {
    let dir = tempfile::tempdir().unwrap();
    let server = MockServer::start(vec![
        MockResp::Sse(vec![
            tool_start_chunk("c1", "call_1", "slow"),
            tool_args_chunk("c1", "{}"),
            tool_calls_stop_chunk("c1"),
            "[DONE]".to_string(),
        ]),
        MockResp::Sse(vec![
            text_chunk("c2", "Done."),
            stop_chunk("c2"),
            "[DONE]".to_string(),
        ]),
    ])
    .await;

    let mut cfg = memory_test_cfg(server.base_url(), dir.path());
    cfg.memory_nudge_timeout_secs = Some(3_600);
    let mut agent = Agent::new(cfg).unwrap();
    assert!(
        agent.has_memory_write(),
        "control: memory_write is registered"
    );
    assert!(agent.register_tool(Arc::new(SlowTool)));

    let mut events: Vec<AgentEvent> = Vec::new();
    agent
        .run_input("do the thing", |ev| events.push(ev.into_event()))
        .await
        .unwrap();

    assert!(
        memory_nudges(&agent).is_empty(),
        "one slow round is far short of the interval: {:?}",
        memory_nudges(&agent)
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, AgentEvent::Notice(n) if n.contains("memory reminder"))),
        "{events:?}"
    );
}

/// An agent without `memory_write` is never reminded to call it, however long
/// the turn runs.
#[tokio::test]
async fn agent_run_no_mid_turn_memory_reminder_without_memory_write() {
    let dir = tempfile::tempdir().unwrap();
    let server = MockServer::start(vec![
        MockResp::Sse(vec![
            tool_start_chunk("c1", "call_1", "slow"),
            tool_args_chunk("c1", "{}"),
            tool_calls_stop_chunk("c1"),
            "[DONE]".to_string(),
        ]),
        MockResp::Sse(vec![
            text_chunk("c2", "Done."),
            stop_chunk("c2"),
            "[DONE]".to_string(),
        ]),
    ])
    .await;

    let mut cfg = test_cfg(server.base_url(), dir.path());
    cfg.memory_nudge_timeout_secs = Some(1);
    let mut agent = Agent::new(cfg).unwrap();
    assert!(
        !agent.has_memory_write(),
        "control: memory is off, so there is no memory_write"
    );
    assert!(agent.register_tool(Arc::new(SlowTool)));

    let mut events: Vec<AgentEvent> = Vec::new();
    agent
        .run_input("do the thing", |ev| events.push(ev.into_event()))
        .await
        .unwrap();

    assert!(
        memory_nudges(&agent).is_empty(),
        "a tool the agent lacks is never asked for: {:?}",
        memory_nudges(&agent)
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, AgentEvent::Notice(n) if n.contains("memory reminder"))),
        "{events:?}"
    );
}

/// `memory_nudge_timeout_secs = 0` disables the mid-turn reminder outright.
#[tokio::test]
async fn agent_run_mid_turn_memory_reminder_is_disabled_by_zero() {
    let dir = tempfile::tempdir().unwrap();
    let server = MockServer::start(vec![
        MockResp::Sse(vec![
            tool_start_chunk("c1", "call_1", "slow"),
            tool_args_chunk("c1", "{}"),
            tool_calls_stop_chunk("c1"),
            "[DONE]".to_string(),
        ]),
        MockResp::Sse(vec![
            text_chunk("c2", "Done."),
            stop_chunk("c2"),
            "[DONE]".to_string(),
        ]),
    ])
    .await;

    let mut cfg = memory_test_cfg(server.base_url(), dir.path());
    cfg.memory_nudge_timeout_secs = Some(0);
    let mut agent = Agent::new(cfg).unwrap();
    assert!(
        agent.has_memory_write(),
        "control: memory_write is registered"
    );
    assert!(agent.register_tool(Arc::new(SlowTool)));

    let mut events: Vec<AgentEvent> = Vec::new();
    agent
        .run_input("do the thing", |ev| events.push(ev.into_event()))
        .await
        .unwrap();

    assert!(
        memory_nudges(&agent).is_empty(),
        "zero disables the reminder: {:?}",
        memory_nudges(&agent)
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, AgentEvent::Notice(n) if n.contains("memory reminder"))),
        "{events:?}"
    );
}

/// A tool that takes past the one-second memory reminder interval and returns
/// a body large enough to cross the compaction trigger, so the round after it
/// is the pre-compaction nudge's round.
struct SlowGrowTool;

#[async_trait::async_trait]
impl hrdr_tools::Tool for SlowGrowTool {
    fn name(&self) -> &'static str {
        "slow_grow"
    }
    fn description(&self) -> &'static str {
        "wait, then return a large body"
    }
    fn parameters(&self) -> serde_json::Value {
        json!({"type": "object", "properties": {}})
    }
    fn read_only(&self) -> bool {
        true
    }
    async fn execute(
        &self,
        _args: serde_json::Value,
        _ctx: &hrdr_tools::ToolContext,
    ) -> anyhow::Result<String> {
        tokio::time::sleep(std::time::Duration::from_millis(1_100)).await;
        Ok("z".repeat(500_000))
    }
}

/// The pre-compaction reminder's exact wording, pinned here as well.
const PRE_COMPACTION_NUDGE: &str = "[Harness: this conversation is about to be \
compacted, which summarizes this history away. This reply: call `memory_write` \
before any other tool call to save anything durable you learned — user \
preferences, corrections, decisions, gotchas — and nothing the repo, git \
history or AGENTS.md already records. If there is nothing to save, reply with \
no tool call. Compaction runs on the next round once you have answered, and \
regardless after a few reminders.]";

/// A memory nudge resets the mid-turn timer: when the interval has already
/// elapsed and the pre-compaction heads-up fires in that same round, the
/// pre-compaction nudge is the newest message the next request carries — the
/// interval reminder is not pushed behind it in that round.
#[tokio::test]
async fn memory_pre_compaction_nudge_resets_the_interval_timer() {
    let dir = tempfile::tempdir().unwrap();
    let bodies = Arc::new(std::sync::Mutex::new(Vec::new()));
    let captured = bodies.clone();
    let server = MockServer::start_with_body_hook(
        vec![
            MockResp::Sse(vec![
                tool_start_chunk("c1", "call_1", "slow_grow"),
                tool_args_chunk("c1", "{}"),
                tool_calls_stop_chunk("c1"),
                "[DONE]".to_string(),
            ]),
            MockResp::Sse(vec![
                text_chunk("c2", "Done."),
                stop_chunk("c2"),
                "[DONE]".to_string(),
            ]),
        ],
        move |_, body| {
            captured
                .lock()
                .unwrap()
                .push(serde_json::from_str::<serde_json::Value>(body).unwrap());
        },
    )
    .await;

    let mut cfg = memory_test_cfg(server.base_url(), dir.path());
    cfg.memory_nudge_timeout_secs = Some(1);
    let mut agent = Agent::new(cfg).unwrap();
    assert!(
        agent.has_memory_write(),
        "control: memory_write is registered"
    );
    assert!(agent.register_tool(Arc::new(SlowGrowTool)));
    agent.context_window = Some(200_000);
    agent.context_window_probed = true;
    agent.compaction_tail_turns = 0;
    agent.preserve_recent_tokens = 0;
    agent.set_auto_compact_size(Some(crate::AutoCompactSize::Tokens(100_000)));
    // Round 1 starts just under the configured size, and its slow tool result —
    // past the one-second reminder interval too — pushes the round after it
    // well over.
    agent.last_prompt_tokens = Some(99_999);

    let mut events: Vec<AgentEvent> = Vec::new();
    agent
        .run_input("go", |ev| events.push(ev.into_event()))
        .await
        .expect("the ordinary round and the nudge round succeed");

    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, AgentEvent::Notice(n)
                if n == "pre-compaction memory reminder sent — saving durable facts before the \
                      history is summarized"))
            .count(),
        1,
        "exactly one pre-compaction notice: {events:?}"
    );

    let bodies = bodies.lock().unwrap();
    assert_eq!(bodies.len(), 2, "two rounds ran: {bodies:#?}");

    // Round 1 is still under the threshold: no pre-compaction nudge yet.
    let first = bodies[0]["messages"].as_array().unwrap();
    assert!(
        !first.iter().any(|message| message["content"]
            .as_str()
            .is_some_and(|content| content.contains(PRE_COMPACTION_NUDGE))),
        "round one is not over the trigger yet: {}",
        bodies[0]
    );

    // Round 2: the pre-compaction nudge is the newest message the request
    // carries. The interval had already elapsed by this round (the slow tool
    // slept longer than it), so without the reset the mid-turn reminder would
    // have been pushed after the pre-compaction one and been newest instead.
    let second = bodies[1]["messages"].as_array().unwrap();
    let last = second.last().expect("a request has messages");
    assert_eq!(last["role"], "user");
    assert_eq!(
        crate::strip_user_timestamp(last["content"].as_str().unwrap()),
        PRE_COMPACTION_NUDGE
    );
    assert_eq!(
        second
            .iter()
            .filter_map(|message| message["content"].as_str())
            .filter(|content| content.contains(PRE_COMPACTION_NUDGE))
            .count(),
        1,
        "the cycle carries the pre-compaction nudge once: {}",
        bodies[1]
    );
    assert!(
        memory_nudges(&agent).iter().any(|nudge| {
            crate::strip_user_timestamp(nudge.content.as_deref().unwrap()) == PRE_COMPACTION_NUDGE
        }),
        "the pre-compaction reminder was pushed: {:?}",
        memory_nudges(&agent)
    );
    assert!(agent.compaction_memory_nudge.is_some());
}
