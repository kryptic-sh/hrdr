//! Agent Client Protocol (ACP) v1 wire types and JSON-RPC 2.0 envelopes.
//!
//! Incoming server payloads are deserialized permissively (no
//! `deny_unknown_fields`, defaulted optional fields, and `Unknown` enum
//! fallbacks) so extensions and `_meta` fields from real ACP servers never
//! break a turn.

use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// ACP protocol version negotiated during `initialize`.
pub const ACP_PROTOCOL_VERSION: u32 = 1;

/// Maximum byte length of a single newline-delimited JSON-RPC frame accepted
/// from an ACP server (4 MiB).
pub const ACP_LINE_MAX_BYTES: usize = 4 * 1024 * 1024;

/// Default timeout for the ACP `initialize` handshake.
pub const DEFAULT_ACP_INIT_TIMEOUT: Duration = Duration::from_secs(15);

/// Default timeout for probing an ACP server's advertised models.
pub const DEFAULT_ACP_PROBE_TIMEOUT: Duration = Duration::from_secs(15);

/// Configuration describing how to spawn an ACP stdio server.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AcpServerSpec {
    /// Logical provider name (for example `"agy"` or `"claude-acp"`).
    pub name: String,
    /// Executable name or path (invoked directly without a shell).
    pub command: String,
    /// Fixed argument list passed to `command`.
    #[serde(default)]
    pub args: Vec<String>,
    /// Extra environment variables passed to the spawned process.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

/// Structured JSON-RPC 2.0 error object returned by an ACP server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JsonRpcError {
    pub code: i64,
    pub message: String,
    #[serde(default)]
    pub data: Option<Value>,
}

impl fmt::Display for JsonRpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "JSON-RPC error {}: {}", self.code, self.message)
    }
}

impl std::error::Error for JsonRpcError {}

/// Errors surfaced by [`crate::acp::AcpClient`] and ACP model probing.
#[derive(Debug)]
pub enum AcpError {
    /// Underlying stdio or subprocess I/O failure.
    Io(io::Error),
    /// JSON serialization or deserialization failure.
    Json(serde_json::Error),
    /// Structured JSON-RPC error returned by the ACP server.
    Rpc(JsonRpcError),
    /// Server emitted a single JSON-RPC line exceeding [`ACP_LINE_MAX_BYTES`].
    LineTooLong { max_bytes: usize },
    /// Transport closed before the pending request received a reply.
    TransportClosed(String),
    /// Operation exceeded its configured timeout.
    Timeout {
        operation: &'static str,
        duration: Duration,
    },
    /// Server sent a malformed or unexpected protocol frame.
    Protocol(String),
}

impl fmt::Display for AcpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "ACP I/O error: {err}"),
            Self::Json(err) => write!(f, "ACP JSON error: {err}"),
            Self::Rpc(err) => write!(f, "ACP {err}"),
            Self::LineTooLong { max_bytes } => {
                write!(f, "ACP JSON-RPC line exceeded {max_bytes} byte limit")
            }
            Self::TransportClosed(reason) => write!(f, "ACP transport closed: {reason}"),
            Self::Timeout {
                operation,
                duration,
            } => write!(f, "ACP {operation} timed out after {duration:?}"),
            Self::Protocol(msg) => write!(f, "ACP protocol error: {msg}"),
        }
    }
}

impl std::error::Error for AcpError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Json(err) => Some(err),
            Self::Rpc(err) => Some(err),
            Self::LineTooLong { .. }
            | Self::TransportClosed(_)
            | Self::Timeout { .. }
            | Self::Protocol(_) => None,
        }
    }
}

impl From<io::Error> for AcpError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<serde_json::Error> for AcpError {
    fn from(err: serde_json::Error) -> Self {
        Self::Json(err)
    }
}

/// Client metadata sent during `initialize`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientInfo {
    pub name: String,
    pub version: String,
}

/// Parameters for the client -> agent `initialize` request.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeParams {
    pub protocol_version: u32,
    pub client_capabilities: Value,
    pub client_info: ClientInfo,
}

/// Agent metadata returned by `initialize`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentInfo {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
}

/// Result of the `initialize` handshake.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeResult {
    #[serde(default)]
    pub protocol_version: u32,
    #[serde(default)]
    pub agent_capabilities: Value,
    #[serde(default)]
    pub agent_info: Option<AgentInfo>,
    #[serde(default)]
    pub auth_methods: Vec<Value>,
    #[serde(default, rename = "_meta")]
    pub meta: Option<Value>,
}

impl InitializeResult {
    /// Whether the server advertised `agentCapabilities.loadSession: true`.
    pub fn supports_load_session(&self) -> bool {
        self.agent_capabilities
            .get("loadSession")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }

    /// Whether the server advertised `agentCapabilities.sessionCapabilities.resume`
    /// (any non-null, non-`false` value — typically `{}` or `true`).
    pub fn supports_resume_session(&self) -> bool {
        self.agent_capabilities
            .pointer("/sessionCapabilities/resume")
            .is_some_and(|v| !v.is_null() && v.as_bool() != Some(false))
    }

    /// Whether the server advertised `agentCapabilities.quota` (the Quotas and
    /// Limits RFD's `quota: {}`; absent and `null` both mean it did not).
    pub fn supports_quota(&self) -> bool {
        self.agent_capabilities
            .get("quota")
            .is_some_and(|v| !v.is_null() && v.as_bool() != Some(false))
    }

    /// Whether the server advertised `agentCapabilities.mcpCapabilities.http: true`.
    pub fn supports_http_mcp(&self) -> bool {
        self.agent_capabilities
            .pointer("/mcpCapabilities/http")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }

    /// Whether the server advertised `agentCapabilities.mcpCapabilities.sse: true`.
    pub fn supports_sse_mcp(&self) -> bool {
        self.agent_capabilities
            .pointer("/mcpCapabilities/sse")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }

    /// Whether the server advertised Antigravity's
    /// `antigravity.systemPrompt.append` `_meta` capability on either
    /// `agentCapabilities._meta` or the top-level `initialize` result `_meta`.
    pub fn supports_antigravity_system_prompt_append(&self) -> bool {
        self.agent_capabilities
            .pointer("/_meta/antigravity/systemPrompt/append")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || self
                .meta
                .as_ref()
                .and_then(|m| m.pointer("/antigravity/systemPrompt/append"))
                .and_then(Value::as_bool)
                .unwrap_or(false)
    }
}

/// Parameters for `session/new`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionNewParams {
    pub cwd: String,
    pub mcp_servers: Vec<Value>,
    #[serde(default, rename = "_meta", skip_serializing_if = "Option::is_none")]
    pub meta: Option<Value>,
}

/// One model advertised by an ACP server in `session/new`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpModelInfo {
    pub model_id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
}

/// Model state reported in `session/new`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionModelState {
    #[serde(default)]
    pub current_model_id: Option<String>,
    #[serde(default)]
    pub available_models: Vec<AcpModelInfo>,
}

/// One mode advertised by an ACP server in `session/new`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpModeInfo {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
}

/// Mode state reported in `session/new`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionModeState {
    #[serde(default)]
    pub current_mode_id: Option<String>,
    #[serde(default)]
    pub available_modes: Vec<AcpModeInfo>,
}

/// Result of `session/new`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionNewResult {
    pub session_id: String,
    #[serde(default)]
    pub models: Option<SessionModelState>,
    #[serde(default)]
    pub modes: Option<SessionModeState>,
    #[serde(default, rename = "_meta")]
    pub meta: Option<Value>,
}

impl SessionNewResult {
    /// Extract the advertised plan/tier from `_meta.antigravity.tier` (either a
    /// bare string or an object carrying `name`/`id`).
    pub fn acp_tier(&self) -> Option<String> {
        extract_acp_tier(self.meta.as_ref())
    }
}

/// Parameters for `session/load`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionLoadParams {
    pub session_id: String,
    pub cwd: String,
    pub mcp_servers: Vec<Value>,
}

/// Result of `session/load` and `session/resume`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionLoadResult {
    #[serde(default)]
    pub models: Option<SessionModelState>,
    #[serde(default)]
    pub modes: Option<SessionModeState>,
    #[serde(default, rename = "_meta")]
    pub meta: Option<Value>,
}

impl SessionLoadResult {
    /// Extract the advertised plan/tier from `_meta.antigravity.tier` (either a
    /// bare string or an object carrying `name`/`id`).
    pub fn acp_tier(&self) -> Option<String> {
        extract_acp_tier(self.meta.as_ref())
    }
}

fn extract_acp_tier(meta: Option<&Value>) -> Option<String> {
    let tier = meta?.pointer("/antigravity/tier")?;
    if let Some(s) = tier.as_str() {
        let trimmed = s.trim();
        return (!trimmed.is_empty()).then(|| trimmed.to_string());
    }
    if let Some(obj) = tier.as_object() {
        for key in ["name", "id"] {
            if let Some(s) = obj.get(key).and_then(Value::as_str) {
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
        }
    }
    None
}

/// Parameters for `session/resume`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionResumeParams {
    pub session_id: String,
    pub cwd: String,
    pub mcp_servers: Vec<Value>,
}

/// Parameters for `session/set_model`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSetModelParams {
    pub session_id: String,
    pub model_id: String,
}

/// Parameters for `session/set_mode`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSetModeParams {
    pub session_id: String,
    pub mode_id: String,
}

/// One slash command advertised by an ACP server via `available_commands_update`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpCommandInfo {
    pub name: String,
    #[serde(default)]
    pub description: String,
}

/// Content block used in `session/prompt` requests and streaming update chunks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    Text {
        text: String,
    },
    Image {
        data: String,
        #[serde(rename = "mimeType")]
        mime_type: String,
    },
    /// Any future or unsupported content block type is ignored cleanly.
    #[serde(other)]
    Unknown,
}

impl ContentBlock {
    /// Construct a plain-text content block.
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text { text: text.into() }
    }

    /// Construct a base64-encoded image content block.
    pub fn image(data: impl Into<String>, mime_type: impl Into<String>) -> Self {
        Self::Image {
            data: data.into(),
            mime_type: mime_type.into(),
        }
    }
}

/// Parameters for `session/prompt`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionPromptParams {
    pub session_id: String,
    pub prompt: Vec<ContentBlock>,
}

/// Token usage counters reported by an ACP server in `session/prompt` results
/// or `usage_update` metadata.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpUsage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub cached_read_tokens: u64,
    #[serde(default)]
    pub cached_write_tokens: u64,
    #[serde(default)]
    pub thought_tokens: u64,
    #[serde(default)]
    pub total_tokens: u64,
}

/// Result of `session/prompt`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionPromptResult {
    #[serde(default)]
    pub stop_reason: String,
    #[serde(default)]
    pub usage: Option<AcpUsage>,
    #[serde(rename = "_meta", default)]
    pub meta: Option<Value>,
}

/// Parameters for the `session/cancel` notification.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionCancelParams {
    pub session_id: String,
}

/// Notification payload for `session/update`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionUpdateNotification {
    pub session_id: String,
    pub update: SessionUpdate,
}

/// Discriminated update variants delivered via `session/update`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "sessionUpdate", rename_all = "snake_case")]
pub enum SessionUpdate {
    AgentMessageChunk {
        content: ContentBlock,
    },
    AgentThoughtChunk {
        content: ContentBlock,
    },
    #[serde(rename_all = "camelCase")]
    ToolCall {
        tool_call_id: String,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        kind: Option<String>,
        #[serde(default)]
        status: Option<String>,
        #[serde(default)]
        raw_input: Option<Value>,
        #[serde(default)]
        locations: Vec<Value>,
    },
    #[serde(rename_all = "camelCase")]
    ToolCallUpdate {
        tool_call_id: String,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        status: Option<String>,
        #[serde(default)]
        raw_output: Option<Value>,
        #[serde(default)]
        content: Option<Value>,
        #[serde(default)]
        locations: Vec<Value>,
    },
    #[serde(rename_all = "camelCase")]
    Plan {
        #[serde(default)]
        entries: Vec<Value>,
    },
    #[serde(rename_all = "camelCase")]
    CurrentModeUpdate {
        #[serde(default)]
        current_mode_id: String,
    },
    #[serde(rename_all = "camelCase")]
    AvailableCommandsUpdate {
        #[serde(default)]
        available_commands: Vec<AcpCommandInfo>,
    },
    #[serde(rename_all = "camelCase")]
    UsageUpdate {
        #[serde(default)]
        used: Option<u64>,
        #[serde(default)]
        size: Option<u64>,
        #[serde(rename = "_meta", default)]
        meta: Option<Value>,
    },
    /// Any unrecognized future `sessionUpdate` kind is ignored cleanly.
    #[serde(other)]
    Unknown,
}

impl SessionUpdate {
    /// Extract structured per-turn token usage from a
    /// [`SessionUpdate::UsageUpdate`] `_meta` payload when present (for example
    /// `_meta.antigravity.turnUsage`).
    pub fn usage_update_turn_usage(&self) -> Option<AcpUsage> {
        let Self::UsageUpdate {
            meta: Some(meta), ..
        } = self
        else {
            return None;
        };
        let turn_usage = meta
            .pointer("/antigravity/turnUsage")
            .or_else(|| meta.get("turnUsage"))?;
        serde_json::from_value(turn_usage.clone()).ok()
    }
}

/// Kind of permission option presented by an ACP server.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionOptionKind {
    AllowOnce,
    AllowAlways,
    RejectOnce,
    RejectAlways,
    #[default]
    #[serde(other)]
    Unknown,
}

/// One selectable option in a `session/request_permission` prompt.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionOption {
    pub option_id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub kind: PermissionOptionKind,
}

/// Parameters for an incoming agent -> client `session/request_permission` request.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionRequestParams {
    #[serde(default)]
    pub session_id: String,
    #[serde(default)]
    pub tool_call: Value,
    #[serde(default)]
    pub options: Vec<PermissionOption>,
}

/// Outcome chosen by the client in reply to `session/request_permission`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum PermissionOutcome {
    Selected {
        #[serde(rename = "optionId")]
        option_id: String,
    },
    Cancelled,
}

/// Wire result envelope for `session/request_permission`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionResponse {
    pub outcome: PermissionOutcome,
}

/// Summary returned by [`crate::acp::probe_acp_models`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpProbeResult {
    pub agent_info: Option<AgentInfo>,
    pub current_model_id: Option<String>,
    pub available_models: Vec<AcpModelInfo>,
    pub current_mode_id: Option<String>,
    pub available_modes: Vec<AcpModeInfo>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn session_results_extract_acp_tier_from_string_or_object_meta() {
        let string_new: SessionNewResult = serde_json::from_value(json!({
            "sessionId": "sess-1",
            "_meta": {
                "antigravity": {
                    "tier": " Ultra "
                }
            }
        }))
        .expect("deserialize SessionNewResult with string tier");
        assert_eq!(string_new.acp_tier().as_deref(), Some("Ultra"));

        let object_name_new: SessionNewResult = serde_json::from_value(json!({
            "sessionId": "sess-2",
            "_meta": {
                "antigravity": {
                    "tier": {
                        "id": "g1-pro-tier",
                        "name": "Google AI Pro"
                    }
                }
            }
        }))
        .expect("deserialize SessionNewResult with object tier");
        assert_eq!(object_name_new.acp_tier().as_deref(), Some("Google AI Pro"));

        let object_id_load: SessionLoadResult = serde_json::from_value(json!({
            "_meta": {
                "antigravity": {
                    "tier": {
                        "name": "   ",
                        "id": "g1-ultra-tier"
                    }
                }
            }
        }))
        .expect("deserialize SessionLoadResult with id fallback");
        assert_eq!(object_id_load.acp_tier().as_deref(), Some("g1-ultra-tier"));

        let missing: SessionLoadResult =
            serde_json::from_value(json!({})).expect("deserialize empty SessionLoadResult");
        assert_eq!(missing.acp_tier(), None);

        let blank: SessionNewResult = serde_json::from_value(json!({
            "sessionId": "sess-3",
            "_meta": {
                "antigravity": {
                    "tier": "   "
                }
            }
        }))
        .expect("deserialize blank tier");
        assert_eq!(blank.acp_tier(), None);
    }
}
