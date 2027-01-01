//! Asks answered by the client: guardrail permission requests and
//! elicitation for a queued question.

use std::sync::{
    Arc,
    Mutex,
    PoisonError,
};

use hrdr_agent::acp::{
    ClientCapabilities,
    ContentBlock,
    ElicitationCapabilities,
    PermissionOutcome,
};
use serde_json::{
    Value,
    json,
};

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
    message_text,
    question_script,
    runtime,
    setup_project,
    spawn_acp,
    stdout_frames,
    wait_for_chat_body,
};

#[test]
fn a_guardrail_ask_requests_permission_and_allow_once_runs_the_command() {
    hrdr_test_support::with_test_env(|tmp| {
        let shell_args = json!({
            "command": "git branch -D feature",
            "timeout_secs": 30
        })
        .to_string();
        let server = MockServer::start(vec![
            Chat::Sse(vec![
                tool_start_chunk("guard-1", "call_1", "shell"),
                tool_args_chunk("guard-1", &shell_args),
                tool_calls_stop_chunk("guard-1"),
                "[DONE]".to_string(),
            ]),
            Chat::Sse(vec![
                text_chunk("guard-2", "approved and ran"),
                stop_chunk("guard-2"),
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
            let requests = Arc::new(Mutex::new(Vec::new()));
            let sink = Arc::clone(&requests);
            let mut updates = Vec::new();
            let result = process
                .client
                .session_prompt(
                    &session.session_id,
                    vec![ContentBlock::text("force-delete a branch")],
                    |notification| updates.push(notification),
                    move |params| {
                        sink.lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .push(params);
                        async {
                            PermissionOutcome::Selected {
                                option_id: "allow_once".to_string(),
                            }
                        }
                    },
                )
                .await
                .expect("session/prompt");
            assert_eq!(result.stop_reason, "end_turn");
            assert!(message_text(&updates).contains("approved and ran"));

            {
                let requests = requests.lock().unwrap_or_else(PoisonError::into_inner);
                assert_eq!(requests.len(), 1, "{requests:?}");
                let request = &requests[0];
                assert_eq!(request.session_id, session.session_id);
                assert_eq!(request.tool_call["toolCallId"], json!("call_1"));
                assert_eq!(
                    request.tool_call["rawInput"],
                    json!({ "command": "git branch -D feature" })
                );
                let kinds: Vec<&str> = request
                    .options
                    .iter()
                    .map(|option| match option.kind {
                        hrdr_agent::acp::PermissionOptionKind::AllowOnce => "allow_once",
                        hrdr_agent::acp::PermissionOptionKind::RejectOnce => "reject_once",
                        _ => "other",
                    })
                    .collect();
                assert_eq!(kinds, vec!["reject_once", "allow_once"], "{request:?}");
                assert_eq!(request.options[0].option_id, "reject_once");
                assert_eq!(request.options[1].option_id, "allow_once");
            }

            let bodies = server.chat_bodies();
            assert_eq!(bodies.len(), 2, "{bodies:?}");
            let body = bodies[1].to_string();
            assert!(
                !body.contains("user denied approval"),
                "the approved command was not denied: {body}"
            );
            assert!(
                !body.contains("user cancelled approval"),
                "the approved command was not cancelled: {body}"
            );
            process.finish().await;
        });
    });
}

#[test]
fn a_guardrail_ask_rejected_by_the_client_blocks_the_command() {
    hrdr_test_support::with_test_env(|tmp| {
        let shell_args = json!({
            "command": "git branch -D feature",
            "timeout_secs": 30
        })
        .to_string();
        let server = MockServer::start(vec![
            Chat::Sse(vec![
                tool_start_chunk("reject-1", "call_1", "shell"),
                tool_args_chunk("reject-1", &shell_args),
                tool_calls_stop_chunk("reject-1"),
                "[DONE]".to_string(),
            ]),
            Chat::Sse(vec![
                text_chunk("reject-2", "the command was blocked"),
                stop_chunk("reject-2"),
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
            let requests = Arc::new(Mutex::new(Vec::new()));
            let sink = Arc::clone(&requests);
            let mut updates = Vec::new();
            let result = process
                .client
                .session_prompt(
                    &session.session_id,
                    vec![ContentBlock::text("force-delete a branch")],
                    |notification| updates.push(notification),
                    move |params| {
                        sink.lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .push(params);
                        async {
                            PermissionOutcome::Selected {
                                option_id: "reject_once".to_string(),
                            }
                        }
                    },
                )
                .await
                .expect("session/prompt");
            assert_eq!(result.stop_reason, "end_turn");
            assert!(message_text(&updates).contains("the command was blocked"));
            assert_eq!(
                requests
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .len(),
                1
            );
            let bodies = server.chat_bodies();
            assert_eq!(bodies.len(), 2, "{bodies:?}");
            let body = bodies[1].to_string();
            assert!(
                body.contains("user denied approval"),
                "the rejected command was blocked: {body}"
            );
            process.finish().await;
        });
    });
}

#[test]
fn a_hard_guardrail_block_never_requests_permission() {
    hrdr_test_support::with_test_env(|tmp| {
        let shell_args = json!({
            "command": "git stash drop",
            "timeout_secs": 30
        })
        .to_string();
        let server = MockServer::start(vec![
            Chat::Sse(vec![
                tool_start_chunk("block-1", "call_1", "shell"),
                tool_args_chunk("block-1", &shell_args),
                tool_calls_stop_chunk("block-1"),
                "[DONE]".to_string(),
            ]),
            Chat::Sse(vec![
                text_chunk("block-2", "blocked outright"),
                stop_chunk("block-2"),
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
            let requests = Arc::new(Mutex::new(Vec::new()));
            let sink = Arc::clone(&requests);
            let mut updates = Vec::new();
            let result = process
                .client
                .session_prompt(
                    &session.session_id,
                    vec![ContentBlock::text("drop the stash")],
                    |notification| updates.push(notification),
                    move |params| {
                        sink.lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .push(params);
                        async { PermissionOutcome::Cancelled }
                    },
                )
                .await
                .expect("session/prompt");
            assert_eq!(result.stop_reason, "end_turn");
            assert!(message_text(&updates).contains("blocked outright"));
            {
                let requests = requests.lock().unwrap_or_else(PoisonError::into_inner);
                assert!(
                    requests.is_empty(),
                    "a hard guardrail block asks no permission: {requests:?}"
                );
            }
            let bodies = server.chat_bodies();
            assert_eq!(bodies.len(), 2, "{bodies:?}");
            let body = bodies[1].to_string();
            assert!(
                body.contains("ask the user before dropping"),
                "the block reached the model as a refusal: {body}"
            );
            process.finish().await;
        });
    });
}

/// A queued question reaches a client that advertised form elicitation as an
/// `elicitation/create` form; the client declines it here (its reply is a
/// method-not-found error), which fails closed as a dismissed question.
#[test]
fn a_question_ask_is_elicited_from_a_client_that_advertises_form_elicitation() {
    hrdr_test_support::with_test_env(|tmp| {
        let server = question_script();
        let project = setup_project(tmp.path(), &server);
        runtime().block_on(async {
            let process = spawn_acp(tmp.path(), &project).await;
            process
                .client
                .initialize_with_capabilities(&ClientCapabilities {
                    elicitation: ElicitationCapabilities { form: true },
                    ..Default::default()
                })
                .await
                .expect("initialize");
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
                    vec![ContentBlock::text("ask-please")],
                    |notification| updates.push(notification),
                    |_| async { PermissionOutcome::Cancelled },
                )
                .await
                .expect("session/prompt");
            assert_eq!(result.stop_reason, "end_turn");
            // An error reply to the elicitation fails closed: the asking agent
            // is told the user dismissed the question.
            wait_for_chat_body(&server, "dismissed question#").await;

            let frames = stdout_frames(&process);
            let elicitations: Vec<&Value> = frames
                .iter()
                .filter(|frame| frame["method"] == json!("elicitation/create"))
                .collect();
            assert_eq!(elicitations.len(), 1, "{elicitations:?}");
            let params = &elicitations[0]["params"];
            assert_eq!(params["message"], json!("Which database?"));
            assert_eq!(params["mode"], json!("form"));
            assert_eq!(params["sessionId"], json!(session.session_id));
            assert_eq!(
                params["requestedSchema"]["properties"]["answer"]["oneOf"],
                json!([
                    { "const": "SQLite", "title": "SQLite" },
                    { "const": "Postgres", "title": "Postgres" }
                ])
            );
            assert_eq!(params["requestedSchema"]["required"], json!(["answer"]));
            process.finish().await;
        });
    });
}

/// A client that did not advertise form elicitation is never sent an
/// `elicitation/create`; a queued question fails closed as dismissed.
#[test]
fn a_question_ask_is_dismissed_without_an_elicitation_when_not_advertised() {
    hrdr_test_support::with_test_env(|tmp| {
        let server = question_script();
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
                    vec![ContentBlock::text("ask-please")],
                    |notification| updates.push(notification),
                    |_| async { PermissionOutcome::Cancelled },
                )
                .await
                .expect("session/prompt");
            assert_eq!(result.stop_reason, "end_turn");
            wait_for_chat_body(&server, "dismissed question#").await;

            let raw = String::from_utf8_lossy(
                &process
                    .stdout
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner),
            )
            .into_owned();
            assert!(
                !raw.contains("elicitation/create"),
                "no elicitation was requested without the capability: {raw}"
            );
            process.finish().await;
        });
    });
}
