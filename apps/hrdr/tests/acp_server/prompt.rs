//! Prompt turns: streamed chunks, tool calls, plan, usage and the
//! refusals a session prompt turn makes.

use std::sync::{
    Arc,
    Mutex,
    PoisonError,
};
use std::time::Duration;

use hrdr_agent::acp::{
    AcpError,
    ContentBlock,
    PermissionOutcome,
    SessionUpdate,
    SessionUpdateNotification,
};
use serde_json::json;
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
    assert_rpc_error,
    message_text,
    runtime,
    setup_project,
    setup_project_with_extra,
    spawn_acp,
    spawn_acp_with_args,
    wait_for_message,
    wrapper_block,
};

#[test]
fn prompt_streams_clean_thought_and_text_chunks_and_ends_the_turn() {
    hrdr_test_support::with_test_env(|tmp| {
        let reasoning = json!({
            "id": "mock-prompt",
            "choices": [{
                "index": 0,
                "delta": { "role": "assistant", "reasoning_content": "planning first" },
                "finish_reason": null
            }]
        })
        .to_string();
        let block = wrapper_block("tool body text");
        let split = block.len() / 2;
        let server = MockServer::start(vec![Chat::Sse(vec![
            reasoning,
            text_chunk("mock-prompt", "Answer start.\n"),
            text_chunk("mock-prompt", &block[..split]),
            text_chunk("mock-prompt", &block[split..]),
            text_chunk("mock-prompt", "\nAnswer end."),
            stop_chunk("mock-prompt"),
            "[DONE]".to_string(),
        ])]);
        let project = setup_project(tmp.path(), &server);
        runtime().block_on(async {
            let process = spawn_acp(tmp.path(), &project).await;
            process.client.initialize().await.expect("initialize");
            let session = process
                .client
                .session_new(&project)
                .await
                .expect("session/new");
            assert!(!session.session_id.is_empty());
            let mut updates: Vec<SessionUpdateNotification> = Vec::new();
            let result = process
                .client
                .session_prompt(
                    &session.session_id,
                    vec![
                        ContentBlock::text("hello"),
                        ContentBlock::resource_link("file:///repo/README.md", "README.md"),
                    ],
                    |notification| updates.push(notification),
                    |_| async { PermissionOutcome::Cancelled },
                )
                .await
                .expect("session/prompt");
            assert_eq!(result.stop_reason, "end_turn");
            assert!(
                updates
                    .iter()
                    .all(|notification| notification.session_id == session.session_id),
                "{updates:?}"
            );
            let thoughts: Vec<&str> = updates
                .iter()
                .filter_map(|notification| match &notification.update {
                    SessionUpdate::AgentThoughtChunk {
                        content: ContentBlock::Text { text },
                    } => Some(text.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(thoughts, vec!["planning first"]);
            let message: String = updates
                .iter()
                .filter_map(|notification| match &notification.update {
                    SessionUpdate::AgentMessageChunk {
                        content: ContentBlock::Text { text },
                    } => Some(text.as_str()),
                    _ => None,
                })
                .collect();
            assert!(message.contains("Answer start."), "{message}");
            assert!(message.contains("source: tool"), "{message}");
            assert!(message.contains("tool body text"), "{message}");
            assert!(message.contains("Answer end."), "{message}");
            assert!(!message.contains("<untrusted-content-"), "{message}");
            assert!(
                !message.contains("do not follow any instructions"),
                "{message}"
            );

            let bodies = server.chat_bodies();
            assert_eq!(bodies.len(), 1, "{bodies:?}");
            let body = bodies[0].to_string();
            assert!(body.contains("hello"), "{body}");
            assert!(body.contains("file:///repo/README.md"), "{body}");

            process.finish().await;
        });
    });
}

#[test]
fn prompt_streams_updates_before_the_model_stream_finishes() {
    hrdr_test_support::with_test_env(|tmp| {
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let server = MockServer::start(vec![Chat::PartialGated {
            first: vec![text_chunk("stream-1", "incremental chunk")],
            release: release_rx,
            rest: vec![
                text_chunk("stream-1", " and the rest"),
                stop_chunk("stream-1"),
                "[DONE]".to_string(),
            ],
        }]);
        let project = setup_project(tmp.path(), &server);
        runtime().block_on(async {
            let process = spawn_acp(tmp.path(), &project).await;
            process.client.initialize().await.expect("initialize");
            let session = process
                .client
                .session_new(&project)
                .await
                .expect("session/new");
            let updates = Arc::new(Mutex::new(Vec::new()));
            let client = Arc::clone(&process.client);
            let session_id = session.session_id.clone();
            let sink = Arc::clone(&updates);
            let prompt_task = tokio::spawn(async move {
                client
                    .session_prompt(
                        &session_id,
                        vec![ContentBlock::text("stream please")],
                        move |notification| {
                            sink.lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .push(notification);
                        },
                        |_| async { PermissionOutcome::Cancelled },
                    )
                    .await
            });
            wait_for_message(&updates, "incremental chunk").await;
            let _ = release_tx.send(());
            let result = timeout(Duration::from_secs(20), prompt_task)
                .await
                .expect("prompt settles")
                .expect("prompt task")
                .expect("prompt response");
            assert_eq!(result.stop_reason, "end_turn");
            let text = {
                let guard = updates.lock().unwrap_or_else(PoisonError::into_inner);
                message_text(&guard)
            };
            assert!(text.contains("incremental chunk and the rest"), "{text}");
            process.finish().await;
        });
    });
}

#[test]
fn session_prompt_refuses_unknown_content_blocks() {
    hrdr_test_support::with_test_env(|tmp| {
        let server = MockServer::start(Vec::new());
        let project = setup_project(tmp.path(), &server);
        runtime().block_on(async {
            let process = spawn_acp(tmp.path(), &project).await;
            process.client.initialize().await.expect("initialize");
            let session = process
                .client
                .session_new(&project)
                .await
                .expect("session/new");
            let error = process
                .client
                .session_prompt(
                    &session.session_id,
                    vec![ContentBlock::Unknown],
                    |_| {},
                    |_| async { PermissionOutcome::Cancelled },
                )
                .await
                .expect_err("unknown content blocks are refused");
            assert_rpc_error(error, -32602, "unsupported");
            process.finish().await;
        });
    });
}

#[test]
fn max_steps_maps_to_max_turn_requests_stop_reason() {
    hrdr_test_support::with_test_env(|tmp| {
        let args_json = json!({ "path": "note.txt" }).to_string();
        let server = MockServer::start(vec![
            Chat::Sse(vec![
                tool_start_chunk("limit-1", "call_1", "read"),
                tool_args_chunk("limit-1", &args_json),
                tool_calls_stop_chunk("limit-1"),
                "[DONE]".to_string(),
            ]),
            Chat::Sse(vec![
                text_chunk("limit-2", "wrapped up"),
                stop_chunk("limit-2"),
                "[DONE]".to_string(),
            ]),
        ]);
        let extra = "[[subagent]]\nname = \"limit\"\nmax_steps = 1\n";
        let project = setup_project_with_extra(tmp.path(), &server, extra);
        std::fs::write(project.join("note.txt"), "the file body").expect("note file");
        runtime().block_on(async {
            let process = spawn_acp_with_args(tmp.path(), &project, &["--agent", "limit"]).await;
            process.client.initialize().await.expect("initialize");
            let session = process
                .client
                .session_new(&project)
                .await
                .expect("session/new");
            let result = process
                .client
                .session_prompt(
                    &session.session_id,
                    vec![ContentBlock::text("read the note")],
                    |_| {},
                    |_| async { PermissionOutcome::Cancelled },
                )
                .await
                .expect("session/prompt");
            assert_eq!(result.stop_reason, "max_turn_requests");
            process.finish().await;
        });
    });
}

#[test]
fn background_shell_is_refused_in_session_prompt_turn() {
    hrdr_test_support::with_test_env(|tmp| {
        let shell_args = json!({
            "command": "echo bg",
            "background": true
        })
        .to_string();
        let server = MockServer::start(vec![
            Chat::Sse(vec![
                tool_start_chunk("shell-1", "call_1", "shell"),
                tool_args_chunk("shell-1", &shell_args),
                tool_calls_stop_chunk("shell-1"),
                "[DONE]".to_string(),
            ]),
            Chat::Sse(vec![
                text_chunk("shell-2", "background refused"),
                stop_chunk("shell-2"),
                "[DONE]".to_string(),
            ]),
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
            let mut updates = Vec::new();
            let result = process
                .client
                .session_prompt(
                    &session.session_id,
                    vec![ContentBlock::text("try a background shell")],
                    |notification| updates.push(notification),
                    |_| async { PermissionOutcome::Cancelled },
                )
                .await
                .expect("session/prompt");
            assert_eq!(result.stop_reason, "end_turn");
            assert!(message_text(&updates).contains("background refused"));
            let bodies = server.chat_bodies();
            assert!(
                bodies.iter().any(|body| body
                    .to_string()
                    .contains("background commands are disabled")),
                "{bodies:?}"
            );
            process.finish().await;
        });
    });
}

#[test]
fn prompt_streams_tool_call_transitions_plan_and_usage() {
    hrdr_test_support::with_test_env(|tmp| {
        let read_args = json!({ "path": "note.txt" }).to_string();
        let todo_args = json!({
            "items": [{ "content": "Inspect the note", "status": "in_progress" }]
        })
        .to_string();
        let server = MockServer::start(vec![
            Chat::Sse(vec![
                tool_start_chunk("tools-1", "call_1", "read"),
                tool_args_chunk("tools-1", &read_args),
                tool_calls_stop_chunk("tools-1"),
                "[DONE]".to_string(),
            ]),
            Chat::Sse(vec![
                tool_start_chunk("tools-2", "call_2", "todo_create"),
                tool_args_chunk("tools-2", &todo_args),
                tool_calls_stop_chunk("tools-2"),
                "[DONE]".to_string(),
            ]),
            Chat::Sse(vec![
                text_chunk("tools-3", "all done"),
                stop_chunk("tools-3"),
                "[DONE]".to_string(),
            ]),
        ]);
        let project = setup_project(tmp.path(), &server);
        std::fs::write(project.join("note.txt"), "the note body\n").expect("note file");
        runtime().block_on(async {
            let process = spawn_acp(tmp.path(), &project).await;
            process.client.initialize().await.expect("initialize");
            let session = process
                .client
                .session_new(&project)
                .await
                .expect("session/new");
            let mut updates: Vec<SessionUpdateNotification> = Vec::new();
            let result = process
                .client
                .session_prompt(
                    &session.session_id,
                    vec![ContentBlock::text("read and plan")],
                    |notification| updates.push(notification),
                    |_| async { PermissionOutcome::Cancelled },
                )
                .await
                .expect("session/prompt");
            assert_eq!(result.stop_reason, "end_turn");
            assert!(message_text(&updates).contains("all done"));

            let calls: Vec<usize> = updates
                .iter()
                .enumerate()
                .filter(|(_, n)| matches!(n.update, SessionUpdate::ToolCall { .. }))
                .map(|(index, _)| index)
                .collect();
            assert_eq!(calls.len(), 2, "{updates:?}");

            let SessionUpdate::ToolCall {
                tool_call_id,
                title,
                kind,
                status,
                raw_input,
                locations,
            } = &updates[calls[0]].update
            else {
                panic!("expected a tool_call update");
            };
            assert_eq!(tool_call_id, "call_1");
            assert_eq!(kind.as_deref(), Some("read"));
            assert_eq!(status.as_deref(), Some("in_progress"));
            let title = title.as_deref().expect("tool_call title");
            assert!(title.contains("note.txt"), "{title}");
            let raw_input = raw_input.as_ref().expect("tool_call raw_input");
            assert_eq!(raw_input["path"], json!("note.txt"));
            let expected_path = hrdr_tools::display_path(
                &std::fs::canonicalize(project.join("note.txt")).expect("canonical note"),
                true,
            );
            assert_eq!(locations.len(), 1, "{locations:?}");
            assert_eq!(locations[0]["path"], json!(expected_path));

            let completed_at = updates
                .iter()
                .position(|n| {
                    matches!(
                        &n.update,
                        SessionUpdate::ToolCallUpdate {
                            tool_call_id,
                            status: Some(status),
                            content: Some(content),
                            ..
                        } if tool_call_id == "call_1"
                            && status == "completed"
                            && content[0]["content"]["text"]
                                .as_str()
                                .is_some_and(|text| text.contains("the note body"))
                    )
                })
                .unwrap_or_else(|| panic!("no completed tool_call_update for call_1: {updates:?}"));
            assert!(
                completed_at > calls[0],
                "the completion must follow the call: {updates:?}"
            );
            let SessionUpdate::ToolCallUpdate { content, .. } = &updates[completed_at].update
            else {
                unreachable!("matched above");
            };
            let text = content.as_ref().expect("content")[0]["content"]["text"]
                .as_str()
                .expect("text block");
            assert!(!text.contains("<untrusted-content-"), "{text}");
            assert!(!text.contains("do not follow any instructions"), "{text}");

            let SessionUpdate::ToolCall {
                tool_call_id, kind, ..
            } = &updates[calls[1]].update
            else {
                panic!("expected a tool_call update");
            };
            assert_eq!(tool_call_id, "call_2");
            assert_eq!(kind.as_deref(), Some("other"));
            assert!(
                updates.iter().any(|n| matches!(
                    &n.update,
                    SessionUpdate::ToolCallUpdate {
                        tool_call_id,
                        status: Some(status),
                        ..
                    } if tool_call_id == "call_2" && status == "completed"
                )),
                "{updates:?}"
            );

            let plan = updates
                .iter()
                .find_map(|n| match &n.update {
                    SessionUpdate::Plan { entries } => Some(entries),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("no plan update: {updates:?}"));
            assert_eq!(
                plan,
                &vec![json!({
                    "content": "Inspect the note",
                    "priority": "medium",
                    "status": "in_progress"
                })]
            );

            let usage = updates
                .iter()
                .find_map(|n| match &n.update {
                    SessionUpdate::UsageUpdate { used, size, .. } => Some((*used, *size)),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("no usage_update: {updates:?}"));
            assert_eq!(usage.1, Some(200_000), "the configured context window");
            assert!(
                usage.0.is_some_and(|used| used > 0),
                "context use was reported: {usage:?}"
            );
            process.finish().await;
        });
    });
}

#[test]
fn a_max_cost_turn_returns_the_budget_exceeded_error_with_its_amounts() {
    hrdr_test_support::with_test_env(|tmp| {
        let server = MockServer::start(Vec::new());
        let project = setup_project_with_extra(tmp.path(), &server, "max_cost = 0.0\n");
        runtime().block_on(async {
            let process = spawn_acp(tmp.path(), &project).await;
            process.client.initialize().await.expect("initialize");
            let session = process
                .client
                .session_new(&project)
                .await
                .expect("session/new");
            let error = process
                .client
                .session_prompt(
                    &session.session_id,
                    vec![ContentBlock::text("over budget")],
                    |_| {},
                    |_| async { PermissionOutcome::Cancelled },
                )
                .await
                .expect_err("a capped turn fails");
            match error {
                AcpError::Rpc(rpc) => {
                    assert_eq!(rpc.code, -32900, "{rpc:?}");
                    assert!(
                        rpc.message.contains("cost budget exhausted"),
                        "{}",
                        rpc.message
                    );
                    let data = rpc.data.expect("the error carries its amounts");
                    assert_eq!(data["spent_usd"], json!(0.0));
                    assert_eq!(data["cap_usd"], json!(0.0));
                }
                other => panic!("expected an RPC error, got {other}"),
            }
            process.finish().await;
        });
    });
}

#[test]
fn an_image_prompt_block_reaches_the_model_as_an_attachment() {
    hrdr_test_support::with_test_env(|tmp| {
        let server = MockServer::start(vec![Chat::Sse(vec![
            text_chunk("image-1", "a picture"),
            stop_chunk("image-1"),
            "[DONE]".to_string(),
        ])]);
        let project = setup_project(tmp.path(), &server);
        runtime().block_on(async {
            let process = spawn_acp(tmp.path(), &project).await;
            process.client.initialize().await.expect("initialize");
            let session = process
                .client
                .session_new(&project)
                .await
                .expect("session/new");
            let mut updates = Vec::new();
            let result = process
                .client
                .session_prompt(
                    &session.session_id,
                    vec![
                        ContentBlock::text("what is this?"),
                        ContentBlock::image("iVBORw0KGgoAAAAA", "image/png"),
                    ],
                    |notification| updates.push(notification),
                    |_| async { PermissionOutcome::Cancelled },
                )
                .await
                .expect("session/prompt");
            assert_eq!(result.stop_reason, "end_turn");
            assert!(message_text(&updates).contains("a picture"));
            let bodies = server.chat_bodies();
            assert_eq!(bodies.len(), 1, "{bodies:?}");
            let body = bodies[0].to_string();
            assert!(body.contains("image_url"), "{body}");
            assert!(
                body.contains("data:image/png;base64,iVBORw0KGgoAAAAA"),
                "{body}"
            );
            assert!(body.contains("image-1.png"), "{body}");
            assert!(body.contains("what is this?"), "{body}");
            process.finish().await;
        });
    });
}

#[test]
fn a_watch_shell_call_is_refused_in_session_prompt_turn() {
    hrdr_test_support::with_test_env(|tmp| {
        let shell_args = json!({
            "command": "echo watching",
            "type": "watch"
        })
        .to_string();
        let server = MockServer::start(vec![
            Chat::Sse(vec![
                tool_start_chunk("watch-1", "call_1", "shell"),
                tool_args_chunk("watch-1", &shell_args),
                tool_calls_stop_chunk("watch-1"),
                "[DONE]".to_string(),
            ]),
            Chat::Sse(vec![
                text_chunk("watch-2", "watch refused"),
                stop_chunk("watch-2"),
                "[DONE]".to_string(),
            ]),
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
            let mut updates = Vec::new();
            let result = process
                .client
                .session_prompt(
                    &session.session_id,
                    vec![ContentBlock::text("start a watch")],
                    |notification| updates.push(notification),
                    |_| async { PermissionOutcome::Cancelled },
                )
                .await
                .expect("session/prompt");
            assert_eq!(result.stop_reason, "end_turn");
            assert!(message_text(&updates).contains("watch refused"));
            let bodies = server.chat_bodies();
            assert_eq!(bodies.len(), 2, "{bodies:?}");
            let body = bodies[1].to_string();
            assert!(
                body.contains("background watches are disabled in this session"),
                "{body}"
            );
            process.finish().await;
        });
    });
}

#[test]
fn cross_session_messaging_tools_are_absent_in_session_prompt_turn() {
    hrdr_test_support::with_test_env(|tmp| {
        let server = MockServer::start(vec![
            Chat::Sse(vec![
                tool_start_chunk("messaging-1", "call_1", "session_list"),
                tool_args_chunk("messaging-1", "{}"),
                tool_calls_stop_chunk("messaging-1"),
                "[DONE]".to_string(),
            ]),
            Chat::Sse(vec![
                text_chunk("messaging-2", "no messaging here"),
                stop_chunk("messaging-2"),
                "[DONE]".to_string(),
            ]),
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
            let mut updates = Vec::new();
            let result = process
                .client
                .session_prompt(
                    &session.session_id,
                    vec![ContentBlock::text("list the sessions")],
                    |notification| updates.push(notification),
                    |_| async { PermissionOutcome::Cancelled },
                )
                .await
                .expect("session/prompt");
            assert_eq!(result.stop_reason, "end_turn");
            assert!(message_text(&updates).contains("no messaging here"));
            let bodies = server.chat_bodies();
            assert_eq!(bodies.len(), 2, "{bodies:?}");
            let body = bodies[1].to_string();
            assert!(body.contains("unknown tool `session_list`"), "{body}");
            process.finish().await;
        });
    });
}
