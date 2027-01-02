//! Tests for the session seam: startup, event paging, atomic submit, asks
//! failing closed, ask-queue inheritance and once-only close.

use std::path::Path;
use std::sync::{
    Arc,
    Mutex,
};
use std::time::Duration;

use hrdr_tools::{
    AskTool,
    Tool,
};
use serde_json::json;

use super::events::EVENT_PAGE_SIZE;
use super::*;
use crate::mock_server::{
    MockResp,
    MockServer,
    test_cfg,
};
use crate::{
    AgentConfig,
    AgentEvent,
    EventBody,
    HookConfig,
    MAIN_KEY,
    McpServerConfig,
    ModelRef,
    Steer,
    TurnEndReason,
};

async fn empty_server() -> MockServer {
    MockServer::start_with_body_hook(Vec::<MockResp>::new(), |_, _| {}).await
}

fn config_for(base_url: String, cwd: &Path) -> AgentConfig {
    let mut cfg = test_cfg(base_url, cwd);
    cfg.context_window = Some(8192);
    cfg
}

fn service(cfg: AgentConfig) -> SessionService {
    SessionService::new(SessionServiceConfig {
        config: cfg,
        trust: TrustMode::Trusted,
        ask_policy: AskPolicy::FailClosed,
    })
}

fn ephemeral_spec(cwd: &Path) -> SessionSpec {
    SessionSpec {
        cwd: cwd.to_path_buf(),
        model: None,
        name: None,
        profile: None,
        persistence: Persistence::Ephemeral,
        narrowing: Narrowing::default(),
        wait_for_subagents: false,
    }
}

fn mcp_without_transport(name: &str) -> McpServerConfig {
    McpServerConfig {
        name: name.to_string(),
        command: None,
        args: Vec::new(),
        env: Default::default(),
        url: None,
        transport: None,
        headers: Default::default(),
        disabled: false,
    }
}

fn append_marker_cmd(shell: hrdr_tools::Shell, marker: &Path) -> String {
    let quoted = shell.quote(&marker.to_string_lossy());
    match shell {
        hrdr_tools::Shell::Bash | hrdr_tools::Shell::Posix => format!("printf x >> {quoted}"),
        hrdr_tools::Shell::PowerShell => {
            format!("Add-Content -Path {quoted} -Value 'x' -NoNewline")
        }
    }
}

fn text_sse(id: &str, text: &str) -> MockResp {
    MockResp::Sse(vec![
        json!({
            "id": id,
            "choices": [{"index": 0, "delta": {"role": "assistant", "content": text},
                         "finish_reason": null}]
        })
        .to_string(),
        json!({
            "id": id,
            "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]
        })
        .to_string(),
        "[DONE]".to_string(),
    ])
}

fn tool_call_sse(id: &str, call_id: &str, name: &str, args: &str) -> MockResp {
    MockResp::Sse(vec![
        json!({
            "id": id,
            "choices": [{"index": 0, "delta": {
                "role": "assistant",
                "content": null,
                "tool_calls": [{"index": 0, "id": call_id, "type": "function",
                                "function": {"name": name, "arguments": ""}}]
            }, "finish_reason": null}]
        })
        .to_string(),
        json!({
            "id": id,
            "choices": [{"index": 0, "delta": {
                "tool_calls": [{"index": 0, "function": {"arguments": args}}]
            }, "finish_reason": null}]
        })
        .to_string(),
        json!({
            "id": id,
            "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]
        })
        .to_string(),
        "[DONE]".to_string(),
    ])
}

struct PendingTool;

#[async_trait::async_trait]
impl hrdr_tools::Tool for PendingTool {
    fn name(&self) -> &'static str {
        "wait"
    }

    fn description(&self) -> &'static str {
        "never returns until the turn is cancelled"
    }

    fn parameters(&self) -> serde_json::Value {
        json!({"type": "object", "properties": {}})
    }

    async fn execute(
        &self,
        _args: serde_json::Value,
        _ctx: &hrdr_tools::ToolContext,
    ) -> anyhow::Result<String> {
        std::future::pending::<()>().await;
        Ok(String::new())
    }
}

/// A tool that sends a blocking approval ask and waits for its reply, the way
/// the shell guardrail does.
struct ApprovalTool;

#[async_trait::async_trait]
impl hrdr_tools::Tool for ApprovalTool {
    fn name(&self) -> &'static str {
        "approve"
    }

    fn description(&self) -> &'static str {
        "asks for approval and waits for the answer"
    }

    fn parameters(&self) -> serde_json::Value {
        json!({"type": "object", "properties": {}})
    }

    async fn execute(
        &self,
        _args: serde_json::Value,
        ctx: &hrdr_tools::ToolContext,
    ) -> anyhow::Result<String> {
        let Some(queue) = &ctx.ask else {
            anyhow::bail!("no ask queue is attached");
        };
        let (reply, reply_rx) = tokio::sync::oneshot::channel();
        queue
            .send(hrdr_tools::AskRequest::new(
                hrdr_tools::AskKind::Guardrail {
                    command: "rm -rf build".to_string(),
                    reason: "destructive".to_string(),
                    repeat: false,
                },
                "Allow it?".to_string(),
                vec!["Deny".to_string(), "Allow once".to_string()],
                Some(reply),
            ))
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        match reply_rx.await {
            Ok(hrdr_tools::AskReply::Chosen { text, .. }) => Ok(format!("the user said {text}")),
            Ok(_) => anyhow::bail!("the user did not approve"),
            Err(_) => anyhow::bail!("the ask channel closed before an answer"),
        }
    }
}

async fn wait_for_snapshot(
    handle: &SessionHandle,
    mut predicate: impl FnMut(&SessionSnapshot) -> bool,
) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let snapshot = handle.snapshot();
        if predicate(&snapshot) {
            return;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("timed out waiting for snapshot: {snapshot:?}");
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn wait_for_event(
    handle: &SessionHandle,
    cursor: &mut EventCursor,
    mut predicate: impl FnMut(&SessionEvent) -> bool,
) -> Vec<SessionEvent> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut seen = Vec::new();
    loop {
        let page = handle
            .wait(*cursor, Duration::from_millis(100))
            .await
            .expect("wait succeeds");
        *cursor = page.next;
        let matched = page.events.iter().any(&mut predicate);
        seen.extend(page.events);
        if matched {
            return seen;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("timed out waiting for event");
        }
    }
}

#[tokio::test]
async fn start_reports_idle_and_records_startup_notices() {
    let server = empty_server().await;
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config_for(server.base_url(), dir.path());
    cfg.mcp = vec![
        mcp_without_transport("first"),
        mcp_without_transport("second"),
    ];
    let service = service(cfg);
    let handle = service
        .start(ephemeral_spec(dir.path()))
        .await
        .expect("session starts");
    let snapshot = handle.snapshot();
    assert_eq!(snapshot.status, SessionStatus::Idle);
    assert_eq!(snapshot.cwd.as_path(), dir.path());
    assert_eq!(
        snapshot.model,
        "local://test-model".parse::<ModelRef>().unwrap()
    );
    assert_eq!(snapshot.queued, 0);
    assert!(snapshot.last_turn.is_none());
    assert_eq!(snapshot.event_head, EventCursor::new(2));

    let page = handle
        .wait(EventCursor::new(0), Duration::from_secs(1))
        .await
        .expect("wait succeeds");
    assert_eq!(page.events.len(), 2);
    assert_eq!(page.next, EventCursor::new(2));
    assert!(!page.has_more);
    assert!(!page.timed_out);
    let notices: Vec<String> = page
        .events
        .iter()
        .filter_map(|event| match &event.body {
            SessionEventBody::Record {
                agent: AgentRef::Main,
                record,
            } => match &record.body {
                EventBody::Notice(msg) => Some(msg.clone()),
                _ => None,
            },
            _ => None,
        })
        .collect();
    assert_eq!(notices.len(), 2);
    assert!(notices[0].contains("MCP 'first' skipped"), "{notices:?}");
    assert!(notices[1].contains("MCP 'second' skipped"), "{notices:?}");
    assert!(page.events.iter().all(|event| matches!(
        &event.body,
        SessionEventBody::Record { record, .. } if record.seq > 0 && record.at_ms > 0
    )));
    handle.close().await.expect("close succeeds");
}

#[tokio::test]
async fn wait_pages_events_reports_has_more_and_surfaces_turn_end() {
    let server = empty_server().await;
    let dir = tempfile::tempdir().unwrap();
    let service = service(config_for(server.base_url(), dir.path()));
    let handle = service
        .start(ephemeral_spec(dir.path()))
        .await
        .expect("session starts");

    let quiet = handle
        .wait(EventCursor::new(0), Duration::from_millis(20))
        .await
        .expect("wait succeeds");
    assert!(quiet.events.is_empty());
    assert_eq!(quiet.next, EventCursor::new(0));
    assert!(quiet.timed_out);

    let total = EVENT_PAGE_SIZE + 4;
    for index in 0..total {
        handle.inner.events.push(SessionEventBody::Record {
            agent: AgentRef::Main,
            record: hrdr_transcript::Event {
                seq: (index + 1) as u64,
                at_ms: index as i64,
                body: EventBody::Text(format!("event {index}")),
            },
        });
    }
    handle.inner.events.push(SessionEventBody::TurnEnded {
        agent: AgentRef::Main,
        outcome: TurnOutcome::Ended(TurnEndReason::Completed),
        generation: 0,
    });

    let first = handle
        .wait(EventCursor::new(0), Duration::from_millis(50))
        .await
        .expect("wait succeeds");
    assert_eq!(first.events.len(), EVENT_PAGE_SIZE);
    assert_eq!(first.events[0].cursor, EventCursor::new(1));
    assert_eq!(first.next, EventCursor::new(EVENT_PAGE_SIZE as u64));
    assert!(first.has_more);
    assert!(!first.timed_out);
    assert!(first.turn_ended.is_none());

    let second = handle
        .wait(first.next, Duration::from_millis(50))
        .await
        .expect("wait succeeds");
    assert_eq!(second.events.len(), total + 1 - EVENT_PAGE_SIZE);
    assert_eq!(second.next, EventCursor::new((total + 1) as u64));
    assert!(!second.has_more);
    assert_eq!(
        second.turn_ended,
        Some(TurnOutcome::Ended(TurnEndReason::Completed))
    );

    let tail = handle
        .wait(second.next, Duration::from_millis(20))
        .await
        .expect("wait succeeds");
    assert!(tail.events.is_empty());
    assert_eq!(tail.next, second.next);
    assert!(tail.timed_out);
    assert!(!tail.has_more);
    handle.close().await.expect("close succeeds");
}

#[tokio::test]
async fn concurrent_submits_start_one_turn_and_queue_the_other() {
    let server = MockServer::start_with_body_hook(vec![MockResp::Hang], |_, _| {}).await;
    let dir = tempfile::tempdir().unwrap();
    let service = service(config_for(server.base_url(), dir.path()));
    let handle = service
        .start(ephemeral_spec(dir.path()))
        .await
        .expect("session starts");
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let submit = |text: &'static str| {
        let handle = handle.clone();
        let barrier = Arc::clone(&barrier);
        tokio::spawn(async move {
            barrier.wait().await;
            handle
                .command(SessionCommand::Submit {
                    to: AgentRef::Main,
                    steer: Steer::plain(text),
                })
                .await
        })
    };
    let first = submit("one");
    let second = submit("two");
    let (first, second) = tokio::join!(first, second);
    let first = first.expect("submit task finishes").expect("submit ok");
    let second = second.expect("submit task finishes").expect("submit ok");
    let outcomes: Vec<SubmitOutcome> = [first, second]
        .into_iter()
        .map(|ack| match ack {
            CommandAck::Accepted { submit } => submit,
            other => panic!("unexpected ack: {other:?}"),
        })
        .collect();
    assert_eq!(
        outcomes
            .iter()
            .filter(|outcome| **outcome == SubmitOutcome::Started)
            .count(),
        1,
        "{outcomes:?}"
    );
    assert_eq!(
        outcomes
            .iter()
            .filter(|outcome| **outcome == SubmitOutcome::Queued)
            .count(),
        1,
        "{outcomes:?}"
    );
    assert!(matches!(
        handle.snapshot().status,
        SessionStatus::Running { .. }
    ));
    handle.close().await.expect("close succeeds");
}

#[tokio::test]
async fn ask_fails_closed_promptly_without_an_interactive_client() {
    let server = empty_server().await;
    let dir = tempfile::tempdir().unwrap();
    let service = service(config_for(server.base_url(), dir.path()));
    let handle = service
        .start(ephemeral_spec(dir.path()))
        .await
        .expect("session starts");
    let guard = handle.inner.agent.lock().await;
    assert!(
        guard.ctx.ask.is_some(),
        "the host installs its ask queue on the main agent"
    );
    let tool = AskTool::default();
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        tool.execute(
            json!({"question": "Proceed?", "options": ["Yes", "No"]}),
            &guard.ctx,
        ),
    )
    .await
    .expect("ask returns promptly instead of hanging");
    let error = result.expect_err("no interactive user means ask fails");
    assert!(error.to_string().contains("no interactive user"), "{error}");
    drop(guard);
    handle.close().await.expect("close succeeds");
}

fn interactive_service(cfg: AgentConfig) -> SessionService {
    SessionService::new(SessionServiceConfig {
        config: cfg,
        trust: TrustMode::Trusted,
        ask_policy: AskPolicy::Interactive,
    })
}

/// Queue a blocking ask — a guardrail approval, as the shell tool sends it —
/// through the host's queue and return the pending ask plus the reply channel
/// the waiting tool reads.
async fn spawn_blocking_ask(
    handle: &SessionHandle,
    cursor: &mut EventCursor,
    question: &str,
    options: &[&str],
) -> (
    PendingAsk,
    tokio::sync::oneshot::Receiver<hrdr_tools::AskReply>,
) {
    let (reply, reply_rx) = tokio::sync::oneshot::channel();
    handle
        .inner
        .ask
        .queue()
        .send(hrdr_tools::AskRequest::new(
            hrdr_tools::AskKind::Guardrail {
                command: "rm -rf build".to_string(),
                reason: "destructive".to_string(),
                repeat: false,
            },
            question.to_string(),
            options.iter().map(|o| (*o).to_string()).collect(),
            Some(reply),
        ))
        .expect("the approval ask is queued");
    let events = wait_for_event(handle, cursor, |event| {
        matches!(event.body, SessionEventBody::Ask { .. })
    })
    .await;
    let ask = events
        .iter()
        .find_map(|event| match &event.body {
            SessionEventBody::Ask { ask } => Some(ask.clone()),
            _ => None,
        })
        .expect("the ask event is in the page");
    (ask, reply_rx)
}

/// Run the `ask` tool on the host's main agent, returning its result and the
/// question the host queued for the user.
async fn ask_question(
    handle: &SessionHandle,
    question: &str,
    options: &[&str],
) -> (String, PendingAsk) {
    let ctx = {
        let guard = handle.inner.agent.lock().await;
        guard.ctx.clone()
    };
    let result = AskTool::default()
        .execute(json!({"question": question, "options": options}), &ctx)
        .await
        .expect("ask returns as soon as the question is queued");
    wait_for_snapshot(handle, |snapshot| {
        snapshot
            .pending_asks
            .iter()
            .any(|ask| ask.question == question)
    })
    .await;
    let ask = handle
        .snapshot()
        .pending_asks
        .into_iter()
        .find(|ask| ask.question == question)
        .expect("the queued question is in the snapshot");
    (result, ask)
}

#[tokio::test]
async fn interactive_ask_accepts_the_first_valid_answer_and_closes_once() {
    let server = empty_server().await;
    let dir = tempfile::tempdir().unwrap();
    let service = interactive_service(config_for(server.base_url(), dir.path()));
    let handle = service
        .start(ephemeral_spec(dir.path()))
        .await
        .expect("session starts");
    let mut cursor = EventCursor::new(0);
    let (ask, reply) = spawn_blocking_ask(&handle, &mut cursor, "Ship it?", &["Yes", "No"]).await;
    assert_eq!(ask.agent, AgentRef::Main);
    assert!(matches!(ask.kind, AskKind::Guardrail { .. }));
    assert_eq!(ask.question, "Ship it?");
    assert_eq!(ask.options, vec!["Yes".to_string(), "No".to_string()]);
    assert_eq!(handle.snapshot().pending_asks, vec![ask.clone()]);

    let invalid = handle
        .command(SessionCommand::Answer {
            id: ask.id,
            reply: AskReply::Chosen {
                option: 3,
                text: "No".to_string(),
            },
        })
        .await
        .expect("command returns");
    assert!(
        matches!(invalid, CommandAck::Refused(SessionError::Refused(_))),
        "an out-of-range option is refused: {invalid:?}"
    );
    assert_eq!(
        handle.snapshot().pending_asks.len(),
        1,
        "an invalid answer leaves the ask open"
    );

    let ack = handle
        .command(SessionCommand::Answer {
            id: ask.id,
            reply: AskReply::Chosen {
                option: 2,
                text: "No".to_string(),
            },
        })
        .await
        .expect("command returns");
    assert_eq!(ack, CommandAck::Answered);
    assert_eq!(
        reply
            .await
            .expect("the waiting tool's reply channel closes"),
        AskReply::Chosen {
            option: 2,
            text: "No".to_string(),
        }
    );
    let closed = wait_for_event(
        &handle,
        &mut cursor,
        |event| matches!(event.body, SessionEventBody::AskClosed { id } if id == ask.id),
    )
    .await;
    assert!(
        closed
            .iter()
            .any(|event| matches!(event.body, SessionEventBody::AskClosed { id } if id == ask.id)),
        "AskClosed is emitted for the answered ask"
    );
    assert!(handle.snapshot().pending_asks.is_empty());

    let duplicate = handle
        .command(SessionCommand::Answer {
            id: ask.id,
            reply: AskReply::Cancelled,
        })
        .await
        .expect("command returns");
    assert_eq!(duplicate, CommandAck::Refused(SessionError::Unknown));
    let page = handle
        .wait(cursor, Duration::from_millis(50))
        .await
        .expect("wait succeeds");
    assert!(
        !page
            .events
            .iter()
            .any(|event| matches!(event.body, SessionEventBody::AskClosed { .. })),
        "a duplicate answer emits no second AskClosed"
    );
    handle.close().await.expect("close succeeds");
}

#[tokio::test]
async fn ask_returns_a_queued_result_and_the_turn_continues() {
    let server = MockServer::start_with_body_hook(
        vec![
            tool_call_sse(
                "c1",
                "call_ask",
                "ask",
                r#"{"question":"Which DB?","options":["SQLite","Postgres"]}"#,
            ),
            text_sse("c2", "carrying on"),
        ],
        |_, _| {},
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let service = interactive_service(config_for(server.base_url(), dir.path()));
    let handle = service
        .start(ephemeral_spec(dir.path()))
        .await
        .expect("session starts");
    handle
        .command(SessionCommand::Submit {
            to: AgentRef::Main,
            steer: Steer::plain("go"),
        })
        .await
        .expect("submit succeeds");

    // The question is queued and the turn still runs on to its next response.
    wait_for_snapshot(&handle, |snapshot| {
        snapshot.last_turn == Some(TurnOutcome::Ended(TurnEndReason::Completed))
    })
    .await;
    let pending = handle.snapshot().pending_asks;
    assert_eq!(
        pending.len(),
        1,
        "the question waits for the user: {pending:?}"
    );
    assert_eq!(pending[0].kind, AskKind::Question);
    assert_eq!(pending[0].question, "Which DB?");
    assert_eq!(pending[0].options, vec!["SQLite", "Postgres"]);

    let mut cursor = EventCursor::new(0);
    let events = wait_for_event(&handle, &mut cursor, |event| {
        matches!(
            &event.body,
            SessionEventBody::TurnEnded {
                agent: AgentRef::Main,
                outcome: TurnOutcome::Ended(TurnEndReason::Completed),
                ..
            }
        )
    })
    .await;
    let result = events
        .iter()
        .find_map(|event| match &event.body {
            SessionEventBody::Record { record, .. } => match &record.body {
                hrdr_transcript::EventBody::ToolEnd {
                    name, result, ok, ..
                } if name == "ask" => Some((result.clone(), *ok)),
                _ => None,
            },
            _ => None,
        })
        .expect("the ask tool's result is in the transcript");
    assert!(result.1, "the queued ask succeeded: {}", result.0);
    assert!(
        result.0.contains(&format!("question#{}", pending[0].id)),
        "the tool result names the queued question: {}",
        result.0
    );
    assert!(
        result.0.contains("there is no answer yet"),
        "the tool result says the question is queued, not answered: {}",
        result.0
    );
    handle.close().await.expect("close succeeds");
}

/// The delivered answer text for `ask` in `events`, when it landed there.
fn delivered_answer_text(events: &[SessionEvent], ask: &PendingAsk) -> Option<String> {
    events.iter().find_map(|event| match &event.body {
        SessionEventBody::Record { agent, record } if *agent == AgentRef::Main => {
            match &record.body {
                hrdr_transcript::EventBody::Steered(text)
                    if text.contains(&format!("question#{}", ask.id)) =>
                {
                    Some(text.clone())
                }
                _ => None,
            }
        }
        _ => None,
    })
}

#[tokio::test]
async fn queued_question_answer_is_delivered_to_the_asking_agent() {
    let server = MockServer::start_with_body_hook(
        vec![text_sse("c1", "received"), text_sse("c2", "noted")],
        |_, _| {},
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let service = interactive_service(config_for(server.base_url(), dir.path()));
    let handle = service
        .start(ephemeral_spec(dir.path()))
        .await
        .expect("session starts");

    // Two questions queue up: neither blocks, and both wait for the user.
    let (first_result, first) = ask_question(&handle, "Which DB?", &["SQLite", "Postgres"]).await;
    let (second_result, second) = ask_question(&handle, "Which cache?", &["Memory", "Redis"]).await;
    assert!(
        first_result.contains(&format!("question#{}", first.id)),
        "{first_result}"
    );
    assert!(
        second_result.contains(&format!("question#{}", second.id)),
        "{second_result}"
    );
    assert_ne!(first.id, second.id, "each question gets its own id");
    assert_eq!(
        handle.snapshot().pending_asks,
        vec![first.clone(), second.clone()]
    );

    // Answering the first delivers it to the asking agent as a user message
    // naming the question, and closes only that question.
    let ack = handle
        .command(SessionCommand::Answer {
            id: first.id,
            reply: AskReply::Chosen {
                option: 2,
                text: "ignored".to_string(),
            },
        })
        .await
        .expect("answer returns");
    assert_eq!(ack, CommandAck::Answered);
    let mut cursor = EventCursor::new(0);
    let events = wait_for_event(&handle, &mut cursor, |event| {
        delivered_answer_text(std::slice::from_ref(event), &first).is_some()
    })
    .await;
    let text = delivered_answer_text(&events, &first).expect("the answer reached the agent");
    assert!(text.contains("Which DB?"), "{text}");
    assert!(text.contains("option 2 of 2"), "{text}");
    assert!(text.contains("\"Postgres\""), "{text}");
    assert_eq!(
        handle.snapshot().pending_asks,
        vec![second.clone()],
        "the other question stays open"
    );

    // Dismissing the second tells the agent it was dismissed, not answered.
    let ack = handle
        .command(SessionCommand::Answer {
            id: second.id,
            reply: AskReply::Cancelled,
        })
        .await
        .expect("dismiss returns");
    assert_eq!(ack, CommandAck::Answered);
    let events = wait_for_event(&handle, &mut cursor, |event| {
        delivered_answer_text(std::slice::from_ref(event), &second).is_some()
    })
    .await;
    let text = delivered_answer_text(&events, &second).expect("the dismissal reached the agent");
    assert!(text.contains("dismissed"), "{text}");
    assert!(text.contains("Which cache?"), "{text}");
    assert!(handle.snapshot().pending_asks.is_empty());
    handle.close().await.expect("close succeeds");
}

/// An answer to a question a delegated agent asked cannot be delivered back to
/// it: the user is told, so the answer is never dropped in silence.
#[tokio::test]
async fn a_question_owned_by_a_delegated_agent_is_reported_undeliverable() {
    let server = empty_server().await;
    let dir = tempfile::tempdir().unwrap();
    let service = interactive_service(config_for(server.base_url(), dir.path()));
    let handle = service
        .start(ephemeral_spec(dir.path()))
        .await
        .expect("session starts");
    let owner = AgentRef::Sub(SubagentId::new("001-scan"));
    handle
        .inner
        .ask
        .queue()
        .with_owner(owner.clone())
        .send(hrdr_tools::AskRequest::new(
            hrdr_tools::AskKind::Question,
            "Which DB?".to_string(),
            vec!["SQLite".to_string(), "Postgres".to_string()],
            None,
        ))
        .expect("the question is queued");
    let mut cursor = EventCursor::new(0);
    wait_for_event(&handle, &mut cursor, |event| {
        matches!(event.body, SessionEventBody::Ask { .. })
    })
    .await;
    let ask = handle
        .snapshot()
        .pending_asks
        .into_iter()
        .next()
        .expect("the question is pending");
    assert_eq!(ask.agent, owner, "the ask carries the asking agent");

    let ack = handle
        .command(SessionCommand::Answer {
            id: ask.id,
            reply: AskReply::Chosen {
                option: 1,
                text: "ignored".to_string(),
            },
        })
        .await
        .expect("answer returns");
    assert_eq!(ack, CommandAck::Answered);
    let undelivered = |event: &SessionEvent| match &event.body {
        SessionEventBody::Record { record, .. } => match &record.body {
            EventBody::Notice(text) => text.contains(&format!("question#{}", ask.id)),
            _ => false,
        },
        _ => false,
    };
    let events = wait_for_event(&handle, &mut cursor, undelivered).await;
    let notice = events
        .iter()
        .find_map(|event| match &event.body {
            SessionEventBody::Record { record, .. } => match &record.body {
                EventBody::Notice(text) if text.contains(&format!("question#{}", ask.id)) => {
                    Some(text.clone())
                }
                _ => None,
            },
            _ => None,
        })
        .expect("the answer that could not be delivered is reported");
    assert!(
        notice.contains("could not be delivered"),
        "the notice says the answer was not delivered: {notice}"
    );
    assert!(
        notice.contains("a delegated agent is never asked a question"),
        "the notice names the reason: {notice}"
    );
    assert!(
        delivered_answer_text(&events, &ask).is_none(),
        "no answer message reaches the main agent: {events:?}"
    );
    assert!(handle.snapshot().pending_asks.is_empty());
    handle.close().await.expect("close succeeds");
}

#[tokio::test]
async fn fail_closed_policy_records_no_pending_ask_and_refuses_immediately() {
    let server = empty_server().await;
    let dir = tempfile::tempdir().unwrap();
    let service = service(config_for(server.base_url(), dir.path()));
    let handle = service
        .start(ephemeral_spec(dir.path()))
        .await
        .expect("session starts");
    let ctx = {
        let guard = handle.inner.agent.lock().await;
        guard.ctx.clone()
    };
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        AskTool::default().execute(
            json!({"question": "Proceed?", "options": ["Yes", "No"]}),
            &ctx,
        ),
    )
    .await
    .expect("ask returns promptly instead of hanging");
    let error = result.expect_err("ask fails closed");
    assert!(error.to_string().contains("no interactive user"), "{error}");
    assert!(handle.snapshot().pending_asks.is_empty());
    let page = handle
        .wait(EventCursor::new(0), Duration::from_millis(20))
        .await
        .expect("wait succeeds");
    assert!(
        !page
            .events
            .iter()
            .any(|event| matches!(event.body, SessionEventBody::Ask { .. })),
        "FailClosed emits no Ask event"
    );
    handle.close().await.expect("close succeeds");
}

#[tokio::test]
async fn closing_settles_pending_asks_as_cancelled_before_closed() {
    let server = empty_server().await;
    let dir = tempfile::tempdir().unwrap();
    let service = interactive_service(config_for(server.base_url(), dir.path()));
    let handle = service
        .start(ephemeral_spec(dir.path()))
        .await
        .expect("session starts");
    let mut cursor = EventCursor::new(0);
    let (ask, reply) = spawn_blocking_ask(&handle, &mut cursor, "Close?", &["A", "B"]).await;
    handle.close().await.expect("close succeeds");
    assert_eq!(
        reply
            .await
            .expect("the waiting tool's reply channel closes"),
        AskReply::Cancelled,
        "closing settles the ask fail-closed"
    );
    let page = handle
        .wait(EventCursor::new(0), Duration::from_millis(50))
        .await
        .expect("events before Closed are still served");
    let ask_closed = page
        .events
        .iter()
        .position(|event| matches!(event.body, SessionEventBody::AskClosed { id } if id == ask.id));
    let closed = page
        .events
        .iter()
        .position(|event| matches!(event.body, SessionEventBody::Closed));
    let ask_closed = ask_closed.expect("AskClosed was emitted on close");
    let closed = closed.expect("Closed event was emitted");
    assert!(ask_closed < closed, "AskClosed lands before Closed");
}

#[tokio::test]
async fn cancelling_settles_pending_asks_as_cancelled() {
    let server = empty_server().await;
    let dir = tempfile::tempdir().unwrap();
    let service = interactive_service(config_for(server.base_url(), dir.path()));
    let handle = service
        .start(ephemeral_spec(dir.path()))
        .await
        .expect("session starts");
    let mut cursor = EventCursor::new(0);
    let (ask, reply) = spawn_blocking_ask(&handle, &mut cursor, "Cancel?", &["A", "B"]).await;
    let ack = handle
        .command(SessionCommand::Cancel {
            to: AgentRef::Main,
            restore_queued: false,
        })
        .await
        .expect("cancel returns");
    assert!(matches!(ack, CommandAck::Cancelled { .. }), "{ack:?}");
    assert_eq!(
        reply
            .await
            .expect("the waiting tool's reply channel closes"),
        AskReply::Cancelled,
        "cancel settles the blocking ask fail-closed"
    );
    wait_for_event(
        &handle,
        &mut cursor,
        |event| matches!(event.body, SessionEventBody::AskClosed { id } if id == ask.id),
    )
    .await;
    assert!(handle.snapshot().pending_asks.is_empty());
    handle.close().await.expect("close succeeds");
}

#[tokio::test]
async fn cancelling_a_turn_with_a_pending_ask_closes_it_before_turn_ended() {
    let server = MockServer::start_with_body_hook(
        vec![
            tool_call_sse("c1", "call_approve", "approve", "{}"),
            text_sse("c2", "never reached"),
        ],
        |_, _| {},
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let service = interactive_service(config_for(server.base_url(), dir.path()));
    let handle = service
        .start(ephemeral_spec(dir.path()))
        .await
        .expect("session starts");
    {
        let mut agent = handle.inner.agent.lock().await;
        assert!(agent.register_tool(Arc::new(ApprovalTool)));
    }
    let ack = handle
        .command(SessionCommand::Submit {
            to: AgentRef::Main,
            steer: Steer::plain("go"),
        })
        .await
        .expect("submit succeeds");
    assert_eq!(
        ack,
        CommandAck::Accepted {
            submit: SubmitOutcome::Started
        }
    );
    let mut cursor = EventCursor::new(0);
    let events = wait_for_event(&handle, &mut cursor, |event| {
        matches!(event.body, SessionEventBody::Ask { .. })
    })
    .await;
    let ask = events
        .iter()
        .find_map(|event| match &event.body {
            SessionEventBody::Ask { ask } => Some(ask.clone()),
            _ => None,
        })
        .expect("ask event");
    let ack = handle
        .command(SessionCommand::Cancel {
            to: AgentRef::Main,
            restore_queued: false,
        })
        .await
        .expect("cancel returns");
    assert!(matches!(ack, CommandAck::Cancelled { .. }), "{ack:?}");
    let events = wait_for_event(&handle, &mut cursor, |event| {
        matches!(
            &event.body,
            SessionEventBody::TurnEnded {
                agent: AgentRef::Main,
                outcome: TurnOutcome::Cancelled,
                ..
            }
        )
    })
    .await;
    let ask_closed = events
        .iter()
        .position(|event| matches!(event.body, SessionEventBody::AskClosed { id } if id == ask.id))
        .expect("AskClosed was emitted on cancel");
    let turn_end = events
        .iter()
        .position(|event| {
            matches!(
                &event.body,
                SessionEventBody::TurnEnded {
                    agent: AgentRef::Main,
                    outcome: TurnOutcome::Cancelled,
                    ..
                }
            )
        })
        .expect("TurnEnded was emitted on cancel");
    assert!(
        ask_closed < turn_end,
        "AskClosed lands before TurnEnded: {events:?}"
    );
    assert!(handle.snapshot().pending_asks.is_empty());
    handle.close().await.expect("close succeeds");
}

#[tokio::test]
async fn answer_after_close_is_refused_and_closed_stays_last() {
    let server = empty_server().await;
    let dir = tempfile::tempdir().unwrap();
    let service = interactive_service(config_for(server.base_url(), dir.path()));
    let handle = service
        .start(ephemeral_spec(dir.path()))
        .await
        .expect("session starts");
    let mut cursor = EventCursor::new(0);
    let (ask, reply) = spawn_blocking_ask(&handle, &mut cursor, "Close?", &["A", "B"]).await;
    handle.close().await.expect("close succeeds");
    assert_eq!(
        reply
            .await
            .expect("the waiting tool's reply channel closes"),
        AskReply::Cancelled,
        "a closed host settles its blocking asks cancelled"
    );
    let error = handle
        .inner
        .answer(ask.id, AskReply::Cancelled)
        .expect_err("an answer after close is refused");
    assert_eq!(error, SessionError::Closed);

    let mut cursor = EventCursor::new(0);
    let mut events = Vec::new();
    loop {
        let page = handle
            .wait(cursor, Duration::from_millis(50))
            .await
            .expect("events before Closed are served");
        cursor = page.next;
        let saw_closed = page
            .events
            .iter()
            .any(|event| matches!(event.body, SessionEventBody::Closed));
        events.extend(page.events);
        if saw_closed {
            break;
        }
    }
    let last = events.last().expect("the log is not empty");
    assert!(
        matches!(last.body, SessionEventBody::Closed),
        "Closed is the last event: {events:?}"
    );
    let closed_pos = events
        .iter()
        .position(|event| matches!(event.body, SessionEventBody::Closed))
        .expect("Closed is in the log");
    assert!(
        !events
            .iter()
            .skip(closed_pos + 1)
            .any(|event| matches!(event.body, SessionEventBody::AskClosed { .. })),
        "no AskClosed follows Closed: {events:?}"
    );
}

#[tokio::test]
async fn ask_events_and_snapshot_redact_known_secrets() {
    let server = empty_server().await;
    let dir = tempfile::tempdir().unwrap();
    let secret = "sk-ask-redaction-secret-0123456789";
    let mut cfg = config_for(server.base_url(), dir.path());
    cfg.headers
        .push(("X-Secret-Header".to_string(), secret.to_string()));
    let service = interactive_service(cfg);
    let handle = service
        .start(ephemeral_spec(dir.path()))
        .await
        .expect("session starts");
    let (reply, _reply_rx) = tokio::sync::oneshot::channel();
    handle
        .inner
        .ask
        .queue()
        .send(hrdr_tools::AskRequest::new(
            hrdr_tools::AskKind::Guardrail {
                command: format!("echo {secret}"),
                reason: format!("token {secret} may leak"),
                repeat: false,
            },
            format!("Allow {secret}?"),
            vec![format!("Use {secret}"), "Deny".to_string()],
            Some(reply),
        ))
        .expect("ask queued");
    let mut cursor = EventCursor::new(0);
    let events = wait_for_event(&handle, &mut cursor, |event| {
        matches!(event.body, SessionEventBody::Ask { .. })
    })
    .await;
    let ask = events
        .iter()
        .find_map(|event| match &event.body {
            SessionEventBody::Ask { ask } => Some(ask.clone()),
            _ => None,
        })
        .expect("ask event");
    assert!(
        !ask.question.contains(secret),
        "question redacted: {}",
        ask.question
    );
    assert!(
        ask.options.iter().all(|option| !option.contains(secret)),
        "options redacted: {:?}",
        ask.options
    );
    match &ask.kind {
        hrdr_tools::AskKind::Guardrail {
            command, reason, ..
        } => {
            assert!(!command.contains(secret), "command redacted: {command}");
            assert!(!reason.contains(secret), "reason redacted: {reason}");
            assert!(command.contains("[redacted]"), "{command}");
            assert!(reason.contains("[redacted]"), "{reason}");
        }
        other => panic!("expected a guardrail ask, got {other:?}"),
    }
    let pending = handle.snapshot().pending_asks;
    assert_eq!(pending, vec![ask]);
    assert!(
        !format!("{pending:?}").contains(secret),
        "snapshot redacts the pending ask: {pending:?}"
    );
    handle.close().await.expect("close succeeds");
}

#[tokio::test]
async fn delegated_agents_inherit_the_host_ask_queue() {
    let server = empty_server().await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = config_for(server.base_url(), dir.path());
    let sub_cfg = crate::subagent_base_config(&cfg);
    let service = service(cfg);
    let handle = service
        .start(ephemeral_spec(dir.path()))
        .await
        .expect("session starts");
    let mut sub = crate::Agent::new(sub_cfg).expect("sub-agent builds");
    assert!(sub.ctx.ask.is_none(), "a fresh agent has no ask queue");
    sub.attach_live(handle.inner.registry.clone(), 7);
    assert!(
        sub.ctx.ask.is_some(),
        "attaching to the host registry inherits its ask queue"
    );
    handle.close().await.expect("close succeeds");
}

#[tokio::test]
async fn close_runs_session_end_once_and_is_idempotent() {
    let Some(shell) = hrdr_tools::Shell::detect() else {
        return;
    };
    let server = empty_server().await;
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("session-end.log");
    let mut cfg = config_for(server.base_url(), dir.path());
    cfg.hooks = vec![HookConfig {
        event: Some("session_end".to_string()),
        on: "*".to_string(),
        glob: None,
        run: append_marker_cmd(shell, &marker),
        timeout_secs: None,
        timeout_ms: None,
    }];
    let service = service(cfg);
    let handle = service
        .start(ephemeral_spec(dir.path()))
        .await
        .expect("session starts");
    let first = handle.close().await.expect("close succeeds");
    assert!(first.is_empty(), "the hook exits cleanly: {first:?}");
    let second = handle.close().await.expect("second close succeeds");
    assert_eq!(second, first, "a repeated close returns the same notes");
    let runs = std::fs::read_to_string(&marker).expect("hook wrote its marker");
    assert_eq!(
        runs.chars().filter(|c| *c == 'x').count(),
        1,
        "SessionEnd runs exactly once: {runs:?}"
    );
    let table = handle
        .inner
        .live_hosts
        .upgrade()
        .expect("the service table is alive");
    let hosts = table
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    assert!(
        !hosts.contains_key(&handle.inner.live_key),
        "close removes the host from the service table"
    );
}

#[tokio::test]
async fn queued_submit_during_a_turn_starts_a_follow_up_turn() {
    let arrived = Arc::new(tokio::sync::Notify::new());
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = Mutex::new(Some(release_rx));
    let hook_arrived = Arc::clone(&arrived);
    let server = MockServer::start_with_body_hook(
        vec![
            text_sse("c1", "first answer"),
            text_sse("c2", "second answer"),
        ],
        move |idx, _| {
            if idx == 0 {
                let rx = release_rx
                    .lock()
                    .unwrap()
                    .take()
                    .expect("one first request");
                hook_arrived.notify_one();
                let _ = rx.recv_timeout(Duration::from_secs(10));
            }
        },
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let service = service(config_for(server.base_url(), dir.path()));
    let handle = service
        .start(ephemeral_spec(dir.path()))
        .await
        .expect("session starts");

    let first = handle
        .command(SessionCommand::Submit {
            to: AgentRef::Main,
            steer: Steer::plain("one"),
        })
        .await
        .expect("submit succeeds");
    assert_eq!(
        first,
        CommandAck::Accepted {
            submit: SubmitOutcome::Started
        }
    );
    arrived.notified().await;
    let second = handle
        .command(SessionCommand::Submit {
            to: AgentRef::Main,
            steer: Steer::plain("two"),
        })
        .await
        .expect("submit succeeds");
    assert_eq!(
        second,
        CommandAck::Accepted {
            submit: SubmitOutcome::Queued
        }
    );
    assert_eq!(handle.snapshot().queued, 1);
    release_tx
        .send(())
        .expect("the first turn is still waiting");

    let mut cursor = EventCursor::new(0);
    let mut ended = 0usize;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let page = handle
            .wait(cursor, Duration::from_millis(100))
            .await
            .expect("wait succeeds");
        cursor = page.next;
        ended += page
            .events
            .iter()
            .filter(|event| {
                matches!(
                    &event.body,
                    SessionEventBody::TurnEnded {
                        agent: AgentRef::Main,
                        ..
                    }
                )
            })
            .count();
        if ended == 2 {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!(
                "queued submit was stranded: ended={ended}, snapshot={:?}",
                handle.snapshot()
            );
        }
    }
    wait_for_snapshot(&handle, |snapshot| {
        snapshot.status == SessionStatus::Idle
            && snapshot.last_turn == Some(TurnOutcome::Ended(TurnEndReason::Completed))
    })
    .await;
    assert_eq!(
        handle.snapshot().queued,
        0,
        "the follow-up turn drained the queued message"
    );
    handle.close().await.expect("close succeeds");
}

#[tokio::test]
async fn close_after_a_failed_turn_runs_session_end_once() {
    let Some(shell) = hrdr_tools::Shell::detect() else {
        return;
    };
    let server = MockServer::start_with_body_hook(vec![MockResp::HttpError(400)], |_, _| {}).await;
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("session-end.log");
    let mut cfg = config_for(server.base_url(), dir.path());
    cfg.hooks = vec![HookConfig {
        event: Some("session_end".to_string()),
        on: "*".to_string(),
        glob: None,
        run: append_marker_cmd(shell, &marker),
        timeout_secs: None,
        timeout_ms: None,
    }];
    let service = service(cfg);
    let handle = service
        .start(ephemeral_spec(dir.path()))
        .await
        .expect("session starts");
    let ack = handle
        .command(SessionCommand::Submit {
            to: AgentRef::Main,
            steer: Steer::plain("fail"),
        })
        .await
        .expect("submit succeeds");
    assert_eq!(
        ack,
        CommandAck::Accepted {
            submit: SubmitOutcome::Started
        }
    );
    wait_for_snapshot(&handle, |snapshot| {
        matches!(
            snapshot.last_turn,
            Some(TurnOutcome::Failed {
                kind: FailureKind::Provider,
                ..
            })
        )
    })
    .await;
    let (first, second) = tokio::join!(handle.close(), handle.close());
    let first = first.expect("close succeeds");
    let second = second.expect("second close succeeds");
    assert_eq!(second, first, "a repeated close returns the same notes");
    let runs = std::fs::read_to_string(&marker).expect("hook wrote its marker");
    assert_eq!(
        runs.chars().filter(|c| *c == 'x').count(),
        1,
        "SessionEnd runs exactly once after a failed turn: {runs:?}"
    );
}

#[tokio::test]
async fn cancel_settles_tools_before_turn_ended_and_restores_only_user_steers() {
    let server = MockServer::start_with_body_hook(
        vec![
            tool_call_sse("c1", "call_wait", "wait", "{}"),
            text_sse("c2", "never reached"),
        ],
        |_, _| {},
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let service = service(config_for(server.base_url(), dir.path()));
    let handle = service
        .start(ephemeral_spec(dir.path()))
        .await
        .expect("session starts");
    {
        let mut agent = handle.inner.agent.lock().await;
        assert!(agent.register_tool(Arc::new(PendingTool)));
    }
    let ack = handle
        .command(SessionCommand::Submit {
            to: AgentRef::Main,
            steer: Steer::plain("go"),
        })
        .await
        .expect("submit succeeds");
    assert_eq!(
        ack,
        CommandAck::Accepted {
            submit: SubmitOutcome::Started
        }
    );
    let mut cursor = EventCursor::new(0);
    wait_for_event(&handle, &mut cursor, |event| {
        matches!(
            &event.body,
            SessionEventBody::Record {
                agent: AgentRef::Main,
                record,
            } if matches!(&record.body, EventBody::ToolStart { id, .. } if id == "call_wait")
        )
    })
    .await;

    let queued = handle
        .command(SessionCommand::Submit {
            to: AgentRef::Main,
            steer: Steer::plain("queued user"),
        })
        .await
        .expect("submit succeeds");
    assert_eq!(
        queued,
        CommandAck::Accepted {
            submit: SubmitOutcome::Queued
        }
    );
    let report = crate::Envelope {
        from: crate::Origin::Tool(7),
        body: Steer::plain("background report"),
        content_type: None,
        peer_attachments: Vec::new(),
    };
    assert_eq!(
        handle.inner.registry.enqueue(MAIN_KEY, report),
        crate::messaging::SendStatus::Accepted
    );
    assert_eq!(
        handle
            .inner
            .registry
            .enqueue(MAIN_KEY, crate::Envelope::system("harness nudge")),
        crate::messaging::SendStatus::Accepted
    );
    assert_eq!(handle.snapshot().queued, 3);

    let cancel = handle
        .command(SessionCommand::Cancel {
            to: AgentRef::Main,
            restore_queued: true,
        })
        .await
        .expect("cancel succeeds");
    let CommandAck::Cancelled { restored } = cancel else {
        panic!("expected Cancelled, got {cancel:?}");
    };
    assert_eq!(restored.len(), 1, "only the user steer is restored");
    assert_eq!(restored[0].display, "queued user");
    assert_eq!(
        handle.snapshot().queued,
        2,
        "the tool report and the harness note stay queued for the next turn"
    );

    let events = wait_for_event(&handle, &mut cursor, |event| {
        matches!(
            &event.body,
            SessionEventBody::TurnEnded {
                agent: AgentRef::Main,
                outcome: TurnOutcome::Cancelled,
                ..
            }
        )
    })
    .await;
    let tool_end = events.iter().position(|event| {
        matches!(
            &event.body,
            SessionEventBody::Record {
                agent: AgentRef::Main,
                record,
            } if matches!(&record.body, EventBody::ToolEnd { id, ok: false, .. } if id == "call_wait")
        )
    });
    let turn_end = events.iter().position(|event| {
        matches!(
            &event.body,
            SessionEventBody::TurnEnded {
                agent: AgentRef::Main,
                outcome: TurnOutcome::Cancelled,
                ..
            }
        )
    });
    let tool_end = tool_end.expect("the open tool was settled on cancel");
    let turn_end = turn_end.expect("TurnEnded(Cancelled) was emitted");
    assert!(
        tool_end < turn_end,
        "ToolEnd must precede TurnEnded(Cancelled): {events:?}"
    );
    handle.close().await.expect("close succeeds");
}

#[test]
fn ephemeral_session_keeps_a_configured_child_transcript_dir_and_writes_no_session_files() {
    hrdr_test_support::with_test_env(|tmp| {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime builds");
        runtime.block_on(async {
            let server =
                MockServer::start_with_body_hook(vec![text_sse("c1", "hello")], |_, _| {}).await;
            let dir = tempfile::tempdir().unwrap();
            let child_dir = dir.path().join("child-transcripts");
            let mut cfg = config_for(server.base_url(), dir.path());
            cfg.child_transcript_dir = Some(Arc::new(Mutex::new(Some(
                crate::ChildTranscriptDir::new(dir.path(), child_dir.clone())
                    .expect("under the temp dir"),
            ))));

            let store = crate::SessionStore::at_default();
            let mut ephemeral = cfg.clone();
            super::startup::apply_persistence(
                &mut ephemeral,
                Persistence::Ephemeral,
                &SessionId::new("run-check"),
                &store,
            );
            assert!(
                ephemeral.child_transcript_dir.is_some(),
                "ephemeral sessions keep a caller-configured child transcript dir"
            );
            let mut unset = config_for(server.base_url(), dir.path());
            unset.child_transcript_dir = None;
            super::startup::apply_persistence(
                &mut unset,
                Persistence::Ephemeral,
                &SessionId::new("run-unset"),
                &store,
            );
            assert!(
                unset.child_transcript_dir.is_none(),
                "ephemeral sessions leave an unset child transcript dir unset"
            );
            let mut saved = cfg.clone();
            super::startup::apply_persistence(
                &mut saved,
                Persistence::Save,
                &SessionId::new("saved-check"),
                &store,
            );
            assert!(
                saved.child_transcript_dir.is_some(),
                "persisted sessions keep a child transcript dir"
            );

            let service = service(cfg);
            let handle = service
                .start(ephemeral_spec(dir.path()))
                .await
                .expect("session starts");
            assert!(handle.snapshot().id.as_str().starts_with("run-"));
            handle
                .command(SessionCommand::Submit {
                    to: AgentRef::Main,
                    steer: Steer::plain("hi"),
                })
                .await
                .expect("submit succeeds");
            wait_for_snapshot(&handle, |snapshot| {
                snapshot.status == SessionStatus::Idle && snapshot.last_turn.is_some()
            })
            .await;
            let sessions = tmp.path().join("data").join("hrdr").join("sessions");
            assert!(
                !sessions.exists(),
                "ephemeral session wrote session files under {}",
                sessions.display()
            );
            assert!(
                !child_dir.exists(),
                "ephemeral session wrote child transcript files"
            );
            handle.close().await.expect("close succeeds");
            assert!(
                !sessions.exists(),
                "closing the ephemeral session wrote session files"
            );
        });
    });
}

#[test]
fn ephemeral_and_opt_in_saved_sessions_set_waited_for_and_plain_saved_does_not() {
    hrdr_test_support::with_test_env(|_tmp| {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime builds");
        runtime.block_on(async {
            let server = empty_server().await;
            let dir = tempfile::tempdir().unwrap();
            let ephemeral_service = service(config_for(server.base_url(), dir.path()));
            let ephemeral = ephemeral_service
                .start(ephemeral_spec(dir.path()))
                .await
                .expect("ephemeral session starts");
            assert_eq!(
                ephemeral.inner.agent.lock().await.after_turn_end(),
                hrdr_tools::AfterTurnEnd::WaitedFor
            );
            ephemeral.close().await.expect("close succeeds");

            let saved_dir = tempfile::tempdir().unwrap();
            let saved_service = service(config_for(server.base_url(), saved_dir.path()));
            let saved = saved_service
                .start(SessionSpec {
                    cwd: saved_dir.path().to_path_buf(),
                    model: None,
                    name: None,
                    profile: None,
                    persistence: Persistence::Save,
                    narrowing: Narrowing::default(),
                    wait_for_subagents: false,
                })
                .await
                .expect("saved session starts");
            assert_eq!(
                saved.inner.agent.lock().await.after_turn_end(),
                hrdr_tools::AfterTurnEnd::NotWoken
            );
            saved.close().await.expect("close succeeds");

            let waiting_dir = tempfile::tempdir().unwrap();
            let waiting_service = service(config_for(server.base_url(), waiting_dir.path()));
            let waiting = waiting_service
                .start(SessionSpec {
                    cwd: waiting_dir.path().to_path_buf(),
                    model: None,
                    name: None,
                    profile: None,
                    persistence: Persistence::Save,
                    narrowing: Narrowing::default(),
                    wait_for_subagents: true,
                })
                .await
                .expect("waiting saved session starts");
            assert_eq!(
                waiting.inner.agent.lock().await.after_turn_end(),
                hrdr_tools::AfterTurnEnd::WaitedFor
            );
            waiting.close().await.expect("close succeeds");
        });
    });
}

#[tokio::test]
async fn a_failed_turn_leaves_queued_input_without_starting_a_follow_up_turn() {
    let arrived = Arc::new(tokio::sync::Notify::new());
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = Mutex::new(Some(release_rx));
    let hook_arrived = Arc::clone(&arrived);
    let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let hook_requests = Arc::clone(&requests);
    let server = MockServer::start_with_body_hook(
        vec![MockResp::HttpError(400), text_sse("c2", "should not run")],
        move |idx, _| {
            hook_requests.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if idx == 0 {
                let rx = release_rx
                    .lock()
                    .unwrap()
                    .take()
                    .expect("one first request");
                hook_arrived.notify_one();
                let _ = rx.recv_timeout(Duration::from_secs(10));
            }
        },
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let service = service(config_for(server.base_url(), dir.path()));
    let handle = service
        .start(ephemeral_spec(dir.path()))
        .await
        .expect("session starts");
    let ack = handle
        .command(SessionCommand::Submit {
            to: AgentRef::Main,
            steer: Steer::plain("one"),
        })
        .await
        .expect("submit succeeds");
    assert_eq!(
        ack,
        CommandAck::Accepted {
            submit: SubmitOutcome::Started
        }
    );
    arrived.notified().await;
    let queued = handle
        .command(SessionCommand::Submit {
            to: AgentRef::Main,
            steer: Steer::plain("two"),
        })
        .await
        .expect("submit succeeds");
    assert_eq!(
        queued,
        CommandAck::Accepted {
            submit: SubmitOutcome::Queued
        }
    );
    release_tx.send(()).expect("the first turn is waiting");

    wait_for_snapshot(&handle, |snapshot| {
        matches!(
            snapshot.last_turn,
            Some(TurnOutcome::Failed {
                kind: FailureKind::Provider,
                ..
            })
        ) && snapshot.status == SessionStatus::Idle
    })
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let snapshot = handle.snapshot();
    assert_eq!(snapshot.status, SessionStatus::Idle);
    assert_eq!(
        snapshot.queued, 1,
        "the queued message was not consumed by a follow-up turn"
    );
    assert_eq!(
        requests.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "no second provider request ran after the failed turn"
    );
    handle.close().await.expect("close succeeds");
}

#[tokio::test]
async fn held_notices_released_on_turn_done_and_end_turn_reach_wait() {
    let server = empty_server().await;
    let dir = tempfile::tempdir().unwrap();
    let service = service(config_for(server.base_url(), dir.path()));
    let handle = service
        .start(ephemeral_spec(dir.path()))
        .await
        .expect("session starts");
    let registry = handle.inner.registry.clone();
    let is_notice = |event: &SessionEvent, text: &str| {
        matches!(
            &event.body,
            SessionEventBody::Record { record, .. }
                if matches!(&record.body, EventBody::Notice(msg) if msg == text)
        )
    };

    registry.record(MAIN_KEY, AgentEvent::Reasoning("thinking".to_string()));
    registry.record(
        MAIN_KEY,
        AgentEvent::Notice("held on turn done".to_string()),
    );
    let quiet = handle
        .wait(EventCursor::new(0), Duration::from_millis(20))
        .await
        .expect("wait succeeds");
    assert!(
        quiet
            .events
            .iter()
            .all(|event| !is_notice(event, "held on turn done")),
        "the notice is held behind the open reasoning stream: {:?}",
        quiet.events
    );
    let mut cursor = quiet.next;
    registry.record(MAIN_KEY, AgentEvent::TurnDone);
    wait_for_event(&handle, &mut cursor, |event| {
        is_notice(event, "held on turn done")
    })
    .await;

    registry.record(
        MAIN_KEY,
        AgentEvent::Reasoning("thinking again".to_string()),
    );
    registry.record(MAIN_KEY, AgentEvent::Notice("held on end turn".to_string()));
    registry.end_turn(MAIN_KEY);
    wait_for_event(&handle, &mut cursor, |event| {
        is_notice(event, "held on end turn")
    })
    .await;
    handle.close().await.expect("close succeeds");
}

#[tokio::test]
async fn untrusted_trust_mode_applies_the_jail() {
    let server = empty_server().await;
    let dir = tempfile::tempdir().unwrap();
    let service = SessionService::new(SessionServiceConfig {
        config: config_for(server.base_url(), dir.path()),
        trust: TrustMode::Untrusted,
        ask_policy: AskPolicy::FailClosed,
    });
    let handle = service
        .start(ephemeral_spec(dir.path()))
        .await
        .expect("session starts");
    assert_eq!(
        handle.inner.agent.sandbox_policy().mode,
        hrdr_tools::SandboxMode::Jail
    );
    handle.close().await.expect("close succeeds");
}

#[tokio::test]
async fn an_unknown_spec_model_is_a_config_error() {
    let server = empty_server().await;
    let dir = tempfile::tempdir().unwrap();
    let service = service(config_for(server.base_url(), dir.path()));
    let spec = SessionSpec {
        cwd: dir.path().to_path_buf(),
        model: Some("ghost://model".parse().expect("model parses")),
        name: None,
        profile: None,
        persistence: Persistence::Ephemeral,
        narrowing: Narrowing::default(),
        wait_for_subagents: false,
    };
    match service.start(spec).await {
        Err(SessionError::Config(message)) => {
            assert!(message.contains("unknown provider"), "{message}");
        }
        Ok(_) => panic!("expected a config error, got a started session"),
        Err(other) => panic!("expected a config error, got {other:?}"),
    }
}

#[tokio::test]
async fn sub_agent_submit_is_refused() {
    let server = empty_server().await;
    let dir = tempfile::tempdir().unwrap();
    let service = service(config_for(server.base_url(), dir.path()));
    let handle = service
        .start(ephemeral_spec(dir.path()))
        .await
        .expect("session starts");
    let ack = handle
        .command(SessionCommand::Submit {
            to: AgentRef::Sub(SubagentId::new("000-task")),
            steer: Steer::plain("hi"),
        })
        .await
        .expect("command returns");
    assert_eq!(
        ack,
        CommandAck::Refused(SessionError::Refused(
            "sub-agent submit is not supported yet".to_string()
        ))
    );
    handle.close().await.expect("close succeeds");
}

#[tokio::test]
async fn session_client_trait_serves_through_session_handle() {
    let server = empty_server().await;
    let dir = tempfile::tempdir().unwrap();
    let service = service(config_for(server.base_url(), dir.path()));
    let handle = service
        .start(ephemeral_spec(dir.path()))
        .await
        .expect("session starts");
    let client: &dyn SessionClient = &handle;
    assert_eq!(client.snapshot().status, SessionStatus::Idle);
    let page = client
        .wait(EventCursor::new(0), Duration::from_millis(20))
        .await
        .expect("wait succeeds");
    assert_eq!(
        page.next,
        page.events
            .last()
            .map_or(EventCursor::new(0), |event| event.cursor)
    );
    let ack = client
        .command(SessionCommand::Cancel {
            to: AgentRef::Main,
            restore_queued: false,
        })
        .await
        .expect("command succeeds");
    assert_eq!(
        ack,
        CommandAck::Cancelled {
            restored: Vec::new()
        }
    );
    let _ = client.close().await.expect("close succeeds");
}

#[tokio::test]
async fn wait_page_stops_right_after_the_first_turn_ended() {
    let server = empty_server().await;
    let dir = tempfile::tempdir().unwrap();
    let service = service(config_for(server.base_url(), dir.path()));
    let handle = service
        .start(ephemeral_spec(dir.path()))
        .await
        .expect("session starts");
    let first = TurnOutcome::Ended(TurnEndReason::Completed);
    let second = TurnOutcome::Cancelled;
    handle.inner.events.push(SessionEventBody::TurnEnded {
        agent: AgentRef::Main,
        outcome: first.clone(),
        generation: 0,
    });
    handle.inner.events.push(SessionEventBody::Record {
        agent: AgentRef::Main,
        record: hrdr_transcript::Event {
            seq: 1,
            at_ms: 1,
            body: EventBody::Text("between".to_string()),
        },
    });
    handle.inner.events.push(SessionEventBody::TurnEnded {
        agent: AgentRef::Main,
        outcome: second.clone(),
        generation: 0,
    });

    let page = handle
        .wait(EventCursor::new(0), Duration::from_millis(50))
        .await
        .expect("wait succeeds");
    assert_eq!(page.events.len(), 1, "page stops after the first TurnEnded");
    assert_eq!(page.next, EventCursor::new(1));
    assert!(page.has_more);
    assert_eq!(page.turn_ended, Some(first));

    let rest = handle
        .wait(page.next, Duration::from_millis(50))
        .await
        .expect("wait succeeds");
    assert_eq!(rest.events.len(), 2);
    assert_eq!(rest.next, EventCursor::new(3));
    assert!(!rest.has_more);
    assert_eq!(rest.turn_ended, Some(second));
    handle.close().await.expect("close succeeds");
}

#[tokio::test]
async fn close_retires_the_agent_and_breaks_the_registry_cycle() {
    let server = empty_server().await;
    let dir = tempfile::tempdir().unwrap();
    let service = service(config_for(server.base_url(), dir.path()));
    let handle = service
        .start(ephemeral_spec(dir.path()))
        .await
        .expect("session starts");
    let registry = handle.inner.registry.clone();
    assert!(
        registry.handle(MAIN_KEY).is_some(),
        "a live host registers its agent"
    );
    handle.close().await.expect("close succeeds");
    assert!(
        registry.handle(MAIN_KEY).is_none(),
        "close retires the agent and releases the registry's handle"
    );
}

#[tokio::test]
async fn dropping_a_host_without_close_still_retires_the_agent() {
    let server = empty_server().await;
    let dir = tempfile::tempdir().unwrap();
    let service = service(config_for(server.base_url(), dir.path()));
    let handle = service
        .start(ephemeral_spec(dir.path()))
        .await
        .expect("session starts");
    let registry = handle.inner.registry.clone();
    assert!(registry.handle(MAIN_KEY).is_some());
    drop(handle);
    drop(service);
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(
        registry.handle(MAIN_KEY).is_none(),
        "the drop backstop retired the agent"
    );
    assert!(
        registry.event_tap().is_none(),
        "the drop backstop breaks the registry/event-tap cycle"
    );
}

#[tokio::test]
async fn background_wait_reports_waiting_and_runs_a_delivery_turn_for_an_owed_report() {
    let server =
        MockServer::start_with_body_hook(vec![text_sse("delivery", "report folded")], |_, _| {})
            .await;
    let dir = tempfile::tempdir().unwrap();
    let service = service(config_for(server.base_url(), dir.path()));
    let handle = service
        .start(ephemeral_spec(dir.path()))
        .await
        .expect("session starts");
    let tasks = handle
        .inner
        .registry
        .with(|entries| {
            entries
                .iter()
                .find(|entry| entry.key == MAIN_KEY)
                .map(|entry| Arc::clone(&entry.background_tasks))
        })
        .expect("main entry is registered");
    tasks.lock().unwrap().push(hrdr_tools::BackgroundTask {
        id: 9,
        kind: hrdr_tools::BackgroundKind::Command,
        label: "cargo test".to_string(),
        ..Default::default()
    });
    super::wait::start(&handle.inner);
    wait_for_snapshot(&handle, |snapshot| {
        matches!(
            &snapshot.status,
            SessionStatus::Waiting { on }
                if on.iter().any(|item| item.contains("command #9") && item.contains("cargo test"))
        )
    })
    .await;

    let mut cursor = handle.snapshot().event_head;
    {
        let mut tasks = tasks.lock().unwrap();
        tasks[0].done = true;
        tasks[0].result = Some("finished".to_string());
        tasks[0].finished_at = Some(std::time::SystemTime::now());
    }
    wait_for_event(&handle, &mut cursor, |event| {
        matches!(
            &event.body,
            SessionEventBody::TurnEnded {
                agent: AgentRef::Main,
                outcome: TurnOutcome::Ended(_),
                ..
            }
        )
    })
    .await;
    wait_for_snapshot(&handle, |snapshot| {
        snapshot.status == SessionStatus::Idle
            && matches!(snapshot.last_turn, Some(TurnOutcome::Ended(_)))
    })
    .await;
    handle.close().await.expect("close succeeds");
}

#[tokio::test]
async fn wait_wakes_when_the_wait_task_returns_to_idle() {
    let server = empty_server().await;
    let dir = tempfile::tempdir().unwrap();
    let service = service(config_for(server.base_url(), dir.path()));
    let handle = service
        .start(ephemeral_spec(dir.path()))
        .await
        .expect("session starts");
    let tasks = handle
        .inner
        .registry
        .with(|entries| {
            entries
                .iter()
                .find(|entry| entry.key == MAIN_KEY)
                .map(|entry| Arc::clone(&entry.background_tasks))
        })
        .expect("main entry is registered");
    tasks.lock().unwrap().push(hrdr_tools::BackgroundTask {
        id: 9,
        kind: hrdr_tools::BackgroundKind::Command,
        label: "cargo test".to_string(),
        ..Default::default()
    });
    super::wait::start(&handle.inner);
    wait_for_snapshot(&handle, |snapshot| {
        matches!(snapshot.status, SessionStatus::Waiting { .. })
    })
    .await;

    let cursor = handle.snapshot().event_head;
    let (page, ()) = tokio::join!(handle.wait(cursor, Duration::from_secs(5)), async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let mut tasks = tasks.lock().unwrap();
        tasks[0].done = true;
        tasks[0].finished_at = Some(std::time::SystemTime::now());
    });
    let page = page.expect("wait succeeds");
    assert!(!page.timed_out, "the wake returned before the wait timeout");
    assert!(page.events.is_empty());
    assert_eq!(page.next, cursor);
    assert_eq!(page.snapshot.status, SessionStatus::Idle);
    handle.close().await.expect("close succeeds");
}

#[tokio::test]
async fn idle_nudge_records_a_notice_and_delivers_its_system_envelope() {
    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_bodies = Arc::clone(&bodies);
    let server = MockServer::start_with_body_hook(
        vec![
            text_sse("nudge-answer-1", "checking in"),
            text_sse("nudge-answer-2", "still waiting"),
        ],
        move |_, body| seen_bodies.lock().unwrap().push(body.to_string()),
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config_for(server.base_url(), dir.path());
    cfg.idle_nudge_timeout_secs = Some(1);
    let service = service(cfg);
    let handle = service
        .start(ephemeral_spec(dir.path()))
        .await
        .expect("session starts");
    let (tasks, todos) = handle.inner.registry.with(|entries| {
        let entry = entries
            .iter()
            .find(|entry| entry.key == MAIN_KEY)
            .expect("main entry is registered");
        (
            Arc::clone(&entry.background_tasks),
            Arc::clone(&entry.todos),
        )
    });
    tasks.lock().unwrap().push(hrdr_tools::BackgroundTask {
        id: 9,
        kind: hrdr_tools::BackgroundKind::Command,
        label: "cargo test".to_string(),
        ..Default::default()
    });
    todos.lock().unwrap().push(hrdr_tools::TodoItem {
        content: "wait for the build".to_string(),
        id: 10,
        status: "pending".to_string(),
        evidence: None,
        waits_on: None,
    });

    let mut cursor = handle.snapshot().event_head;
    super::wait::start(&handle.inner);
    let events = wait_for_event(&handle, &mut cursor, |event| {
        matches!(
            &event.body,
            SessionEventBody::TurnEnded {
                agent: AgentRef::Main,
                outcome: TurnOutcome::Ended(_),
                ..
            }
        )
    })
    .await;
    let notice_at = events
        .iter()
        .position(|event| {
            matches!(
                &event.body,
                SessionEventBody::Record {
                    agent: AgentRef::Main,
                    record,
                } if matches!(
                    &record.body,
                    EventBody::Notice(text) if text == crate::IDLE_NUDGE_NOTICE
                )
            )
        })
        .expect("the idle nudge recorded its notice on the host stream");
    let turn_end_at = events
        .iter()
        .position(|event| {
            matches!(
                &event.body,
                SessionEventBody::TurnEnded {
                    agent: AgentRef::Main,
                    outcome: TurnOutcome::Ended(_),
                    ..
                }
            )
        })
        .expect("the nudge delivery turn ended");
    assert!(
        notice_at < turn_end_at,
        "the notice lands before the delivery turn ends: {:?}",
        events
            .iter()
            .map(|event| format!("{:?}", event.body))
            .collect::<Vec<_>>()
    );
    {
        let bodies = bodies.lock().unwrap();
        assert!(
            bodies.iter().any(|body| body.contains("Idle nudge")),
            "the system envelope opened the delivery turn: {bodies:?}"
        );
    }
    handle.close().await.expect("close succeeds");
}

#[tokio::test]
async fn wait_page_ignores_a_subagents_turn_ended_while_the_main_turn_runs() {
    let server = empty_server().await;
    let dir = tempfile::tempdir().unwrap();
    let service = service(config_for(server.base_url(), dir.path()));
    let handle = service
        .start(ephemeral_spec(dir.path()))
        .await
        .expect("session starts");
    let sub = AgentRef::Sub(SubagentId::new("000-task"));
    handle.inner.events.push(SessionEventBody::TurnEnded {
        agent: sub,
        outcome: TurnOutcome::Ended(TurnEndReason::Completed),
        generation: 0,
    });
    handle.inner.events.push(SessionEventBody::Record {
        agent: AgentRef::Main,
        record: hrdr_transcript::Event {
            seq: 1,
            at_ms: 1,
            body: EventBody::Text("still running".to_string()),
        },
    });

    let page = handle
        .wait(EventCursor::new(0), Duration::from_millis(50))
        .await
        .expect("wait succeeds");
    assert_eq!(
        page.events.len(),
        2,
        "a sub-agent TurnEnded must not terminate the page"
    );
    assert!(
        page.turn_ended.is_none(),
        "a sub-agent ending is not the main turn ending"
    );
    assert!(!page.has_more);

    handle.inner.events.push(SessionEventBody::TurnEnded {
        agent: AgentRef::Main,
        outcome: TurnOutcome::Ended(TurnEndReason::Completed),
        generation: 0,
    });
    let page = handle
        .wait(page.next, Duration::from_millis(50))
        .await
        .expect("wait succeeds");
    assert_eq!(
        page.turn_ended,
        Some(TurnOutcome::Ended(TurnEndReason::Completed)),
        "the main turn's TurnEnded still terminates the page"
    );
    handle.close().await.expect("close succeeds");
}

#[tokio::test]
async fn report_drops_a_failed_tool_error_after_a_later_clean_turn() {
    let server = empty_server().await;
    let dir = tempfile::tempdir().unwrap();
    let service = service(config_for(server.base_url(), dir.path()));
    let handle = service
        .start(ephemeral_spec(dir.path()))
        .await
        .expect("session starts");
    let record = |seq: u64, body: EventBody| SessionEventBody::Record {
        agent: AgentRef::Main,
        record: hrdr_transcript::Event {
            seq,
            at_ms: seq as i64,
            body,
        },
    };
    handle
        .inner
        .events
        .push(record(1, EventBody::Steered("one".to_string())));
    handle.inner.events.push(record(
        2,
        EventBody::ToolEnd {
            id: "c1".to_string(),
            name: "shell".to_string(),
            result: "denied".to_string(),
            ok: false,
        },
    ));
    handle
        .inner
        .events
        .push(record(3, EventBody::Text("first answer".to_string())));
    handle.inner.events.push(SessionEventBody::TurnEnded {
        agent: AgentRef::Main,
        outcome: TurnOutcome::Ended(TurnEndReason::Completed),
        generation: 0,
    });
    let first = handle.report(None);
    assert_eq!(first.final_text, "first answer");
    assert!(
        first
            .error
            .as_deref()
            .is_some_and(|error| error.contains("shell") && error.contains("failed")),
        "a failed tool in the ended turn is reported: {:?}",
        first.error
    );

    handle
        .inner
        .events
        .push(record(4, EventBody::Steered("two".to_string())));
    handle
        .inner
        .events
        .push(record(5, EventBody::Text("second answer".to_string())));
    handle.inner.events.push(SessionEventBody::TurnEnded {
        agent: AgentRef::Main,
        outcome: TurnOutcome::Ended(TurnEndReason::Completed),
        generation: 0,
    });
    let second = handle.report(None);
    assert_eq!(second.final_text, "second answer");
    assert!(
        second.error.is_none(),
        "a failed tool from an earlier turn must not leak into a clean turn's report: {:?}",
        second.error
    );
    handle.close().await.expect("close succeeds");
}

#[tokio::test]
async fn report_keeps_final_text_across_a_notice() {
    let server = empty_server().await;
    let dir = tempfile::tempdir().unwrap();
    let service = service(config_for(server.base_url(), dir.path()));
    let handle = service
        .start(ephemeral_spec(dir.path()))
        .await
        .expect("session starts");
    let record = |seq: u64, body: EventBody| SessionEventBody::Record {
        agent: AgentRef::Main,
        record: hrdr_transcript::Event {
            seq,
            at_ms: seq as i64,
            body,
        },
    };
    handle
        .inner
        .events
        .push(record(1, EventBody::Text("final answer".to_string())));
    handle.inner.events.push(record(
        2,
        EventBody::Notice("out-of-band system line".to_string()),
    ));
    let report = handle.report(None);
    assert_eq!(
        report.final_text, "final answer",
        "a Notice is out-of-band and must not clear the assistant's final text"
    );
    handle.close().await.expect("close succeeds");
}

#[tokio::test]
async fn event_log_redacts_secrets_in_notices_and_failed_tool_results() {
    const SECRET: &str = "sk-event-log-secret-0123456789";
    let server = empty_server().await;
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config_for(server.base_url(), dir.path());
    cfg.api_key = Some(SECRET.to_string());
    let service = service(cfg);
    let handle = service
        .start(ephemeral_spec(dir.path()))
        .await
        .expect("session starts");
    let record = |seq: u64, body: EventBody| SessionEventBody::Record {
        agent: AgentRef::Main,
        record: hrdr_transcript::Event {
            seq,
            at_ms: seq as i64,
            body,
        },
    };
    handle.inner.events.push(record(
        1,
        EventBody::Notice(format!("provider failed with {SECRET}")),
    ));
    handle.inner.events.push(record(
        2,
        EventBody::ToolEnd {
            id: "c1".to_string(),
            name: "shell".to_string(),
            result: format!("denied: {SECRET}"),
            ok: false,
        },
    ));

    let page = handle
        .wait(EventCursor::new(0), Duration::from_millis(50))
        .await
        .expect("wait succeeds");
    let mut saw_notice = false;
    let mut saw_tool_error = false;
    for event in &page.events {
        if let SessionEventBody::Record { record, .. } = &event.body {
            match &record.body {
                EventBody::Notice(text) => {
                    assert!(text.contains("[redacted]"), "{text}");
                    assert!(!text.contains(SECRET), "{text}");
                    saw_notice = true;
                }
                EventBody::ToolEnd {
                    ok: false, result, ..
                } => {
                    assert!(result.contains("[redacted]"), "{result}");
                    assert!(!result.contains(SECRET), "{result}");
                    saw_tool_error = true;
                }
                _ => {}
            }
        }
    }
    assert!(saw_notice, "the notice was recorded: {:?}", page.events);
    assert!(
        saw_tool_error,
        "the failed tool result was recorded: {:?}",
        page.events
    );

    let report = handle.report(None);
    let error = report.error.expect("the failed tool is reported");
    assert!(error.contains("[redacted]"), "{error}");
    assert!(!error.contains(SECRET), "{error}");
    handle.close().await.expect("close succeeds");
}

#[tokio::test]
async fn a_page_from_an_owner_that_counts_no_missed_events_still_parses() {
    let server = empty_server().await;
    let dir = tempfile::tempdir().unwrap();
    let service = service(config_for(server.base_url(), dir.path()));
    let handle = service
        .start(ephemeral_spec(dir.path()))
        .await
        .expect("session starts");
    let outcome = handle
        .wait(EventCursor::new(0), Duration::ZERO)
        .await
        .expect("wait succeeds");
    let mut page =
        serde_json::to_value(super::ipc::WireWaitOutcome::from(outcome)).expect("serializes");
    assert!(
        page.as_object_mut()
            .expect("an object")
            .remove("missed_events")
            .is_some()
    );
    let page: super::ipc::WireWaitOutcome = serde_json::from_value(page).expect("parses");
    assert_eq!(WaitOutcome::from(page).missed_events, 0);
    handle.close().await.expect("close succeeds");
}

/// Sub-agents share the log's window with the main agent, so their output can
/// push its answer and its failed tool out. A report still has both.
#[tokio::test]
async fn a_report_keeps_the_main_answer_that_sub_agent_output_pushed_out() {
    let server = empty_server().await;
    let dir = tempfile::tempdir().unwrap();
    let service = service(config_for(server.base_url(), dir.path()));
    let handle = service
        .start(ephemeral_spec(dir.path()))
        .await
        .expect("session starts");
    let push = |agent: AgentRef, body: EventBody| {
        handle.inner.events.push(SessionEventBody::Record {
            agent,
            record: hrdr_transcript::Event {
                seq: 1,
                at_ms: 1,
                body,
            },
        });
    };
    push(
        AgentRef::Main,
        EventBody::ToolEnd {
            id: "call_1".to_string(),
            name: "shell".to_string(),
            result: "boom".to_string(),
            ok: false,
        },
    );
    push(AgentRef::Main, EventBody::Text("the answer".to_string()));
    handle.inner.events.push(SessionEventBody::TurnEnded {
        agent: AgentRef::Main,
        outcome: TurnOutcome::Ended(TurnEndReason::Completed),
        generation: 0,
    });
    let sub = AgentRef::Sub(SubagentId::new("000-task"));
    for _ in 0..40 {
        push(sub.clone(), EventBody::Text("x".repeat(1024 * 1024)));
    }

    let report = handle.report(None);
    assert!(report.missed_events > 0, "the flood dropped nothing");
    assert_eq!(report.final_text, "the answer");
    assert!(report.turn_end.is_some());
    assert!(
        report.error.as_deref().is_some_and(|e| e.contains("boom")),
        "{:?}",
        report.error
    );
    handle.close().await.expect("close succeeds");
}
