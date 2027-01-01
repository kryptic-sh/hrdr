//! Notices: the `session/notice` updates a client that advertises them
//! receives.

use std::sync::PoisonError;

use hrdr_agent::acp::{
    ClientCapabilities,
    ClientSessionCapabilities,
    ContentBlock,
    PermissionOutcome,
};
use serde_json::{
    Value,
    json,
};

use crate::common::{
    Chat,
    MockServer,
};
use crate::harness::{
    runtime,
    setup_project,
    spawn_acp,
    stdout_frames,
    turn_lines,
};

/// hrdr's typed notice records reach a client that advertised
/// `session.notices` as ACP `notice` updates.
#[test]
fn notice_updates_reach_a_client_that_advertises_session_notices() {
    hrdr_test_support::with_test_env(|tmp| {
        // A reply that looks like a tool call the endpoint failed to parse is
        // hrdr's typed "endpoint returned a tool call as plain text" notice.
        let prose_call =
            "<tool_call>{\"name\":\"read\",\"arguments\":{\"path\":\"notes.txt\"}}</tool_call>";
        let server = MockServer::start(vec![Chat::Sse(turn_lines("prose", prose_call))]);
        let project = setup_project(tmp.path(), &server);
        runtime().block_on(async {
            let process = spawn_acp(tmp.path(), &project).await;
            process
                .client
                .initialize_with_capabilities(&ClientCapabilities {
                    session: ClientSessionCapabilities {
                        notices: true,
                        ..Default::default()
                    },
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
                    vec![ContentBlock::text("hello")],
                    |notification| updates.push(notification),
                    |_| async { PermissionOutcome::Cancelled },
                )
                .await
                .expect("session/prompt");
            assert_eq!(result.stop_reason, "end_turn");

            let frames = stdout_frames(&process);
            let notices: Vec<&Value> = frames
                .iter()
                .filter(|frame| {
                    frame["method"] == json!("session/update")
                        && frame["params"]["update"]["sessionUpdate"] == json!("notice")
                })
                .collect();
            assert_eq!(notices.len(), 1, "{notices:?}");
            assert_eq!(notices[0]["params"]["sessionId"], json!(session.session_id));
            assert_eq!(notices[0]["params"]["update"]["severity"], json!("info"));
            let title = notices[0]["params"]["update"]["title"]
                .as_str()
                .expect("notice title");
            assert!(
                title.contains("returned a tool call as plain text"),
                "{title}"
            );
            process.finish().await;
        });
    });
}

/// A client that did not advertise `session.notices` receives no `notice`
/// update, even when hrdr's agent raised one.
#[test]
fn no_notice_update_reaches_a_client_without_the_session_notices_capability() {
    hrdr_test_support::with_test_env(|tmp| {
        let prose_call =
            "<tool_call>{\"name\":\"read\",\"arguments\":{\"path\":\"notes.txt\"}}</tool_call>";
        let server = MockServer::start(vec![Chat::Sse(turn_lines("prose", prose_call))]);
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
                    vec![ContentBlock::text("hello")],
                    |notification| updates.push(notification),
                    |_| async { PermissionOutcome::Cancelled },
                )
                .await
                .expect("session/prompt");
            assert_eq!(result.stop_reason, "end_turn");

            let raw = String::from_utf8_lossy(
                &process
                    .stdout
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner),
            )
            .into_owned();
            assert!(
                !raw.contains("\"sessionUpdate\":\"notice\""),
                "no notice update was sent without the capability: {raw}"
            );
            process.finish().await;
        });
    });
}
