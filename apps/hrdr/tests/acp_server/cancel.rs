//! Cancelling a prompt turn, through `session/cancel` and through the
//! wire's raw `$/cancelRequest`.

use std::sync::Arc;
use std::time::Duration;

use hrdr_agent::acp::{
    ContentBlock,
    PermissionOutcome,
};
use serde_json::json;
use tokio::time::timeout;

use crate::common::{
    Chat,
    MockServer,
    stop_chunk,
    text_chunk,
};
use crate::harness::{
    runtime,
    setup_project,
    spawn_acp,
};

#[test]
fn session_cancel_ends_an_in_flight_prompt_as_cancelled() {
    hrdr_test_support::with_test_env(|tmp| {
        let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let server = MockServer::start(vec![Chat::GatedOnRequest {
            arrived: arrived_tx,
            release: release_rx,
            lines: vec![
                text_chunk("mock-cancel", "partial"),
                stop_chunk("mock-cancel"),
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
            let client = Arc::clone(&process.client);
            let session_id = session.session_id.clone();
            let prompt_task = tokio::spawn(async move {
                client
                    .session_prompt(
                        &session_id,
                        vec![ContentBlock::text("wait for the model")],
                        |_| {},
                        |_| async { PermissionOutcome::Cancelled },
                    )
                    .await
            });
            tokio::task::spawn_blocking(move || arrived_rx.recv_timeout(Duration::from_secs(20)))
                .await
                .expect("arrival watcher")
                .expect("model request reached the mock");
            process
                .client
                .session_cancel(&session.session_id)
                .await
                .expect("session/cancel");
            let result = timeout(Duration::from_secs(20), prompt_task)
                .await
                .expect("prompt settles")
                .expect("prompt task")
                .expect("prompt response");
            assert_eq!(result.stop_reason, "cancelled");
            let _ = release_tx.send(());
            process.finish().await;
        });
    });
}

#[test]
fn cancel_request_ignores_unknown_ids_and_cancels_an_in_flight_prompt() {
    hrdr_test_support::with_test_env(|tmp| {
        let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let server = MockServer::start(vec![Chat::GatedOnRequest {
            arrived: arrived_tx,
            release: release_rx,
            lines: vec![
                text_chunk("cancel-request", "partial"),
                stop_chunk("cancel-request"),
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

            process
                .client
                .cancel_request(json!(9999.0))
                .await
                .expect("unknown cancel_request");

            let client = Arc::clone(&process.client);
            let session_id = session.session_id.clone();
            let prompt_task = tokio::spawn(async move {
                client
                    .session_prompt(
                        &session_id,
                        vec![ContentBlock::text("wait for the model")],
                        |_| {},
                        |_| async { PermissionOutcome::Cancelled },
                    )
                    .await
            });
            tokio::task::spawn_blocking(move || arrived_rx.recv_timeout(Duration::from_secs(20)))
                .await
                .expect("arrival watcher")
                .expect("model request reached the mock");
            // initialize used id 1, session/new id 2, so session/prompt is id 3;
            // 3.0 canonicalizes to the same JSON-RPC id key.
            process
                .client
                .cancel_request(json!(3.0))
                .await
                .expect("cancel prompt request");
            let result = timeout(Duration::from_secs(20), prompt_task)
                .await
                .expect("prompt settles")
                .expect("prompt task")
                .expect("prompt response");
            assert_eq!(result.stop_reason, "cancelled");
            let _ = release_tx.send(());
            process.finish().await;
        });
    });
}
