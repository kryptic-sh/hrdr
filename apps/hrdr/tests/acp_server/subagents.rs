//! Delegated sub-agent runs and the child sessions an ACP client sees
//! for them.

use std::sync::{
    Arc,
    Mutex,
    PoisonError,
};
use std::time::Duration;

use hrdr_agent::acp::{
    ClientCapabilities,
    ContentBlock,
    PermissionOutcome,
};
use serde_json::{
    Value,
    json,
};
use tokio::time::timeout;

use crate::common::{
    Chat,
    MockServer,
    stop_chunk,
    text_chunk,
    tool_args_chunk,
    tool_calls_stop_chunk,
    tool_start_chunk,
};
use crate::harness::{
    AcpProcess,
    message_text,
    runtime,
    setup_project,
    spawn_acp,
    stdout_frames,
    wait_for_message,
};

#[test]
fn a_subagent_guardrail_ask_after_cancel_does_not_hang_the_session() {
    hrdr_test_support::with_test_env(|tmp| {
        let agent_args = json!({ "prompt": "subtask-marker", "description": "probe" }).to_string();
        let shell_args = json!({
            "command": "git branch -D feature",
            "timeout_secs": 30
        })
        .to_string();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let server = MockServer::start(vec![
            Chat::When {
                matches: Box::new(|body| body.contains("user cancelled approval")),
                lines: vec![
                    text_chunk("report", "subagent final report"),
                    stop_chunk("report"),
                    "[DONE]".to_string(),
                ],
            },
            Chat::When {
                matches: Box::new(|body| body.contains("second prompt")),
                lines: vec![
                    text_chunk("second", "second answer"),
                    stop_chunk("second"),
                    "[DONE]".to_string(),
                ],
            },
            Chat::WhenGated {
                matches: Box::new(|body| {
                    body.contains("subtask-marker") && !body.contains("delegate-please")
                }),
                release: release_rx,
                lines: vec![
                    tool_start_chunk("shell-1", "call_1", "shell"),
                    tool_args_chunk("shell-1", &shell_args),
                    tool_calls_stop_chunk("shell-1"),
                    "[DONE]".to_string(),
                ],
            },
            Chat::When {
                matches: Box::new(|body| {
                    body.contains("delegate-please")
                        && body.contains("subtask-marker")
                        && !body.contains("subagent final report")
                }),
                lines: vec![
                    text_chunk("waiting", "main waiting on the sub-agent"),
                    stop_chunk("waiting"),
                    "[DONE]".to_string(),
                ],
            },
            Chat::When {
                matches: Box::new(|body| body.contains("delegate-please")),
                lines: vec![
                    tool_start_chunk("delegate-1", "call_1", "agent"),
                    tool_args_chunk("delegate-1", &agent_args),
                    tool_calls_stop_chunk("delegate-1"),
                    "[DONE]".to_string(),
                ],
            },
        ]);
        let project = setup_project(tmp.path(), &server);
        runtime().block_on(async {
            let process = spawn_acp(tmp.path(), &project).await;
            process.client.initialize().await.expect("initialize");
            let session = process
                .client
                .session_new(&project)
                .await
                .expect("session/new");
            let permission_requests = Arc::new(Mutex::new(Vec::new()));
            let sink = Arc::clone(&permission_requests);
            let mut updates = Vec::new();
            let prompt_task = {
                let client = Arc::clone(&process.client);
                let session_id = session.session_id.clone();
                tokio::spawn(async move {
                    client
                        .session_prompt(
                            &session_id,
                            vec![ContentBlock::text("delegate-please")],
                            |notification| updates.push(notification),
                            move |params| {
                                sink.lock()
                                    .unwrap_or_else(PoisonError::into_inner)
                                    .push(params);
                                async { PermissionOutcome::Cancelled }
                            },
                        )
                        .await
                })
            };
            // Wait until the delegated sub-agent's first model request is at
            // the mock (holding its response), then cancel the main turn.
            let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
            loop {
                let arrived = server.chat_bodies().iter().any(|body| {
                    let body = body.to_string();
                    body.contains("subtask-marker") && !body.contains("delegate-please")
                });
                if arrived {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "the sub-agent never asked the model: {:?}",
                    server.chat_bodies()
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            process
                .client
                .session_cancel(&session.session_id)
                .await
                .expect("session/cancel");
            let result = timeout(Duration::from_secs(30), prompt_task)
                .await
                .expect("first prompt settles")
                .expect("prompt task")
                .expect("session/prompt");
            assert_eq!(result.stop_reason, "cancelled");

            // Let the detached sub-agent run its guardrail-tripping shell call.
            let _ = release_tx.send(());
            let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
            loop {
                let answered = server
                    .chat_bodies()
                    .iter()
                    .any(|body| body.to_string().contains("user cancelled approval"));
                if answered {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "the sub-agent's guardrail ask was never answered: {:?}",
                    server.chat_bodies()
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert!(
                permission_requests
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .is_empty(),
                "no permission request goes to a client with no prompt in flight"
            );

            // The next prompt completes instead of waiting forever on the
            // sub-agent whose ask had no prompt loop to bridge it.
            let raw = Arc::clone(&process.stdout);
            let mut second_updates = Vec::new();
            let result = timeout(
                Duration::from_secs(30),
                process.client.session_prompt(
                    &session.session_id,
                    vec![ContentBlock::text("second prompt")],
                    |notification| second_updates.push(notification),
                    |_| async { PermissionOutcome::Cancelled },
                ),
            )
            .await
            .expect("the second prompt completes")
            .expect("second session/prompt");
            assert_eq!(result.stop_reason, "end_turn");
            assert!(
                message_text(&second_updates).contains("second answer"),
                "{second_updates:?}"
            );

            let raw = String::from_utf8_lossy(&raw.lock().unwrap_or_else(PoisonError::into_inner))
                .into_owned();
            process.finish().await;
            assert!(
                !raw.contains("session/request_permission"),
                "the whole run sent no permission request: {raw}"
            );
        });
    });
}

/// The scripted model turns of one delegated sub-agent report turn: the main
/// turn delegates, the sub-agent's report is held until `release_sub`, the
/// main turn's second request is held until `release_main`, and the delivery
/// turn answers once the report has arrived.
struct DelegatedReportScript {
    server: MockServer,
    release_sub: std::sync::mpsc::Sender<()>,
    release_main: std::sync::mpsc::Sender<()>,
}

fn delegated_report_script() -> DelegatedReportScript {
    let agent_args = json!({ "prompt": "subtask-marker", "description": "probe" }).to_string();
    let (sub_release_tx, sub_release_rx) = std::sync::mpsc::channel();
    let (main2_release_tx, main2_release_rx) = std::sync::mpsc::channel();
    let server = MockServer::start(vec![
        Chat::When {
            matches: Box::new(|body| {
                body.contains("delegate-please") && !body.contains("subtask-marker")
            }),
            lines: vec![
                tool_start_chunk("delegate-1", "call_1", "agent"),
                tool_args_chunk("delegate-1", &agent_args),
                tool_calls_stop_chunk("delegate-1"),
                "[DONE]".to_string(),
            ],
        },
        Chat::WhenGated {
            matches: Box::new(|body| {
                body.contains("subtask-marker") && !body.contains("delegate-please")
            }),
            release: sub_release_rx,
            lines: vec![
                text_chunk("subagent-1", "subagent final report"),
                stop_chunk("subagent-1"),
                "[DONE]".to_string(),
            ],
        },
        Chat::WhenGated {
            matches: Box::new(|body| {
                body.contains("delegate-please") && body.contains("subtask-marker")
            }),
            release: main2_release_rx,
            lines: vec![
                text_chunk("delegate-2", "main delegated"),
                stop_chunk("delegate-2"),
                "[DONE]".to_string(),
            ],
        },
        Chat::When {
            matches: Box::new(|body| {
                body.contains("delegate-please") && body.contains("subagent final report")
            }),
            lines: vec![
                text_chunk("delegate-3", "delivery complete"),
                stop_chunk("delegate-3"),
                "[DONE]".to_string(),
            ],
        },
    ]);
    DelegatedReportScript {
        server,
        release_sub: sub_release_tx,
        release_main: main2_release_tx,
    }
}

/// Run one delegated-report prompt turn on the open session `session_id` and
/// assert the prompt stays open until the sub-agent's report is delivered.
async fn assert_prompt_waits_for_delegated_report(
    process: &AcpProcess,
    session_id: &str,
    script: &DelegatedReportScript,
) {
    let updates = Arc::new(Mutex::new(Vec::new()));
    let client = Arc::clone(&process.client);
    let sink = Arc::clone(&updates);
    let session_id = session_id.to_string();
    let prompt_task = tokio::spawn(async move {
        client
            .session_prompt(
                &session_id,
                vec![ContentBlock::text("delegate-please")],
                move |notification| {
                    sink.lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push(notification);
                },
                |_| async { PermissionOutcome::Cancelled },
            )
            .await
    });
    let _ = script.release_main.send(());
    wait_for_message(&updates, "main delegated").await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        !prompt_task.is_finished(),
        "session/prompt returned before the delegated sub-agent report turn completed"
    );
    let _ = script.release_sub.send(());
    let result = timeout(Duration::from_secs(30), prompt_task)
        .await
        .expect("prompt settles")
        .expect("prompt task")
        .expect("prompt response");
    assert_eq!(result.stop_reason, "end_turn");
    let text = {
        let guard = updates.lock().unwrap_or_else(PoisonError::into_inner);
        message_text(&guard)
    };
    assert!(text.contains("delivery complete"), "{text}");
    assert!(
        script
            .server
            .chat_bodies()
            .iter()
            .any(|body| body.to_string().contains("subagent final report")),
        "the report reached a main-agent model request"
    );
}

#[test]
fn prompt_waits_for_a_delegated_subagent_report_turn() {
    hrdr_test_support::with_test_env(|tmp| {
        let script = delegated_report_script();
        let project = setup_project(tmp.path(), &script.server);
        runtime().block_on(async {
            let process = spawn_acp(tmp.path(), &project).await;
            process.client.initialize().await.expect("initialize");
            let session = process
                .client
                .session_new(&project)
                .await
                .expect("session/new");
            assert_prompt_waits_for_delegated_report(&process, &session.session_id, &script).await;
            process.finish().await;
        });
    });
}

/// A session reopened by `session/load` awaits its delegated sub-agent reports
/// exactly as a started one does: waiting is not a property of how the session
/// was opened.
#[test]
fn a_loaded_session_prompt_waits_for_a_delegated_subagent_report_turn() {
    hrdr_test_support::with_test_env(|tmp| {
        let script = delegated_report_script();
        let project = setup_project(tmp.path(), &script.server);
        runtime().block_on(async {
            let process = spawn_acp(tmp.path(), &project).await;
            process.client.initialize().await.expect("initialize");
            let session = process
                .client
                .session_new(&project)
                .await
                .expect("session/new");
            process
                .client
                .session_close(&session.session_id)
                .await
                .expect("session/close");
            process
                .client
                .session_load(&session.session_id, &project)
                .await
                .expect("session/load");
            assert_prompt_waits_for_delegated_report(&process, &session.session_id, &script).await;
            process.finish().await;
        });
    });
}

/// With `subagents` advertised, each hrdr sub-agent is an ACP child session
/// named by its parent ACP session id and its durable `SubagentId`, announced
/// by a `subagent_update` on the parent before any update on the child, and
/// carrying its own updates.
#[test]
fn subagent_updates_announce_a_child_session_for_a_client_with_the_capability() {
    hrdr_test_support::with_test_env(|tmp| {
        let script = delegated_report_script();
        let project = setup_project(tmp.path(), &script.server);
        runtime().block_on(async {
            let process = spawn_acp(tmp.path(), &project).await;
            process
                .client
                .initialize_with_capabilities(&ClientCapabilities {
                    subagents: true,
                    ..Default::default()
                })
                .await
                .expect("initialize");
            let session = process
                .client
                .session_new(&project)
                .await
                .expect("session/new");
            assert_prompt_waits_for_delegated_report(&process, &session.session_id, &script).await;

            let frames = stdout_frames(&process);
            let parent = json!(session.session_id);
            let announcements: Vec<&Value> = frames
                .iter()
                .filter(|frame| {
                    frame["method"] == json!("session/update")
                        && frame["params"]["sessionId"] == parent
                        && frame["params"]["update"]["sessionUpdate"] == json!("subagent_update")
                })
                .collect();
            assert_eq!(
                announcements.len(),
                1,
                "one child session announced: {announcements:?}"
            );
            let update = &announcements[0]["params"]["update"];
            let child = update["sessionId"]
                .as_str()
                .expect("the child session id")
                .to_string();
            let subagent_id = child
                .strip_prefix(&format!("{}.", session.session_id))
                .unwrap_or_else(|| {
                    panic!("the child session id is scoped to its parent session: {child}")
                });
            assert!(
                subagent_id.starts_with(|c: char| c.is_ascii_digit())
                    && subagent_id.ends_with("-probe"),
                "the child's own part is the durable SubagentId, never the ephemeral task#N: {child}"
            );
            assert!(!child.contains("task#"), "{child}");
            assert_eq!(update["title"], json!("probe"));
            assert_eq!(update["state"], json!({ "state": "running" }));

            let announced_at = frames
                .iter()
                .position(|frame| {
                    frame["params"]["update"]["sessionUpdate"] == json!("subagent_update")
                })
                .expect("the announcement position");
            let first_child_update = frames
                .iter()
                .position(|frame| {
                    frame["method"] == json!("session/update")
                        && frame["params"]["sessionId"] == json!(child)
                })
                .expect("the child session carried updates");
            assert!(
                announced_at < first_child_update,
                "the child is announced before any update on it"
            );
            let child_text: String = frames
                .iter()
                .filter(|frame| {
                    frame["method"] == json!("session/update")
                        && frame["params"]["sessionId"] == json!(child)
                        && frame["params"]["update"]["sessionUpdate"]
                            == json!("agent_message_chunk")
                })
                .filter_map(|frame| frame["params"]["update"]["content"]["text"].as_str())
                .collect();
            assert!(
                child_text.contains("subagent final report"),
                "the child's own records stream on its session: {child_text}"
            );
            process.finish().await;
        });
    });
}

/// Without `subagents`, the parent's `task` tool call carries progress and
/// result only: no child is announced and no update names a child session.
#[test]
fn child_session_updates_are_absent_without_the_subagents_capability() {
    hrdr_test_support::with_test_env(|tmp| {
        let script = delegated_report_script();
        let project = setup_project(tmp.path(), &script.server);
        runtime().block_on(async {
            let process = spawn_acp(tmp.path(), &project).await;
            process.client.initialize().await.expect("initialize");
            let session = process
                .client
                .session_new(&project)
                .await
                .expect("session/new");
            assert_prompt_waits_for_delegated_report(&process, &session.session_id, &script).await;

            let frames = stdout_frames(&process);
            assert!(
                !frames.iter().any(|frame| {
                    frame["params"]["update"]["sessionUpdate"] == json!("subagent_update")
                }),
                "no child session is announced without the capability"
            );
            assert!(
                frames
                    .iter()
                    .filter(|frame| frame["method"] == json!("session/update"))
                    .all(|frame| frame["params"]["sessionId"] == json!(session.session_id)),
                "no update arrives on a child session without the capability"
            );
            process.finish().await;
        });
    });
}
