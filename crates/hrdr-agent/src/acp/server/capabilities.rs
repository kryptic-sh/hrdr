//! `initialize` result: protocol version, agent identity and the capabilities
//! this server advertises, plus the client capabilities the request carries.

use serde_json::{
    Value,
    json,
};

use super::ServerState;
use crate::acp::{
    ACP_PROTOCOL_VERSION,
    ClientCapabilities,
};

/// Record the client capabilities an `initialize` request advertised.
///
/// An absent or malformed `clientCapabilities` reads as none advertised, so
/// every capability-gated update and request stays unsent.
pub(super) fn record_client_capabilities(state: &ServerState, params: &Value) {
    let capabilities = params
        .get("clientCapabilities")
        .and_then(|raw| serde_json::from_value::<ClientCapabilities>(raw.clone()).ok())
        .unwrap_or_default();
    state.set_client_capabilities(capabilities);
}

/// The `initialize` result this server returns.
pub(super) fn initialize_result() -> Value {
    json!({
        "protocolVersion": ACP_PROTOCOL_VERSION,
        "agentInfo": {
            "name": "hrdr",
            "version": env!("CARGO_PKG_VERSION"),
        },
        "agentCapabilities": {
            "loadSession": true,
            "promptCapabilities": {
                "image": true,
                "audio": false,
                "embeddedContext": false,
            },
            "mcpCapabilities": {
                "http": false,
                "sse": false,
            },
            "sessionCapabilities": {
                "list": {},
                "close": {},
                "resume": {},
            },
        },
        "authMethods": [],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initialize_result_advertises_the_implemented_session_capabilities() {
        let result = initialize_result();
        assert_eq!(result["protocolVersion"], ACP_PROTOCOL_VERSION);
        assert_eq!(result["agentInfo"]["name"], "hrdr");
        assert_eq!(result["agentInfo"]["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(result["agentCapabilities"]["loadSession"], json!(true));
        assert_eq!(
            result["agentCapabilities"]["promptCapabilities"],
            json!({ "image": true, "audio": false, "embeddedContext": false })
        );
        assert_eq!(
            result["agentCapabilities"]["mcpCapabilities"],
            json!({ "http": false, "sse": false })
        );
        assert_eq!(
            result["agentCapabilities"]["sessionCapabilities"],
            json!({ "list": {}, "close": {}, "resume": {} })
        );
        assert_eq!(result["authMethods"], json!([]));
        let parsed: crate::acp::AgentCapabilities =
            serde_json::from_value(result["agentCapabilities"].clone())
                .expect("agent capabilities parse");
        assert!(parsed.load_session);
        assert!(parsed.prompt_capabilities.image);
        assert!(!parsed.prompt_capabilities.audio);
        assert!(!parsed.prompt_capabilities.embedded_context);
        assert_eq!(
            parsed.mcp_capabilities,
            crate::acp::McpCapabilities::default()
        );
        let sessions = parsed.session_capabilities;
        assert!(sessions.list && sessions.close && sessions.resume);
        // The lifecycle methods this server does not implement stay unadvertised.
        assert!(!sessions.delete);
        assert!(!sessions.options);
        assert!(!sessions.title);
        assert!(!sessions.additional_directories);
        assert!(!sessions.system_prompt);
    }
}
