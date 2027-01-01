//! The `initialize` handshake: protocol version and the capabilities
//! hrdr advertises.

use hrdr_agent::acp::ClientCapabilities;
use serde_json::json;

use crate::common::MockServer;
use crate::harness::{
    runtime,
    setup_project,
    spawn_acp,
};

#[test]
fn initialize_reports_protocol_one_and_initial_capabilities() {
    hrdr_test_support::with_test_env(|tmp| {
        let server = MockServer::start(Vec::new());
        let project = setup_project(tmp.path(), &server);
        runtime().block_on(async {
            let process = spawn_acp(tmp.path(), &project).await;
            let init = process
                .client
                .initialize_with_capabilities(&ClientCapabilities {
                    plan: true,
                    ..Default::default()
                })
                .await
                .expect("initialize");
            assert_eq!(init.protocol_version, 1);
            let info = init.agent_info.as_ref().expect("agentInfo");
            assert_eq!(info.name, "hrdr");
            assert_eq!(info.version.as_deref(), Some(env!("CARGO_PKG_VERSION")));
            let caps = &init.agent_capabilities;
            assert_eq!(caps["loadSession"], json!(true));
            assert_eq!(
                caps["promptCapabilities"],
                json!({ "image": true, "audio": false, "embeddedContext": false })
            );
            assert_eq!(
                caps["mcpCapabilities"],
                json!({ "http": false, "sse": false })
            );
            assert_eq!(
                caps["sessionCapabilities"],
                json!({ "list": {}, "close": {}, "resume": {} })
            );
            let parsed = init.parsed_agent_capabilities();
            assert!(parsed.prompt_capabilities.image);
            assert!(parsed.load_session);
            let sessions = parsed.session_capabilities;
            assert!(sessions.list && sessions.close && sessions.resume);
            assert!(!sessions.delete && !sessions.options && !sessions.title);
            assert!(init.auth_methods.is_empty(), "{:?}", init.auth_methods);
            process.finish().await;
        });
    });
}
