//! Shared ACP v1 wire types: method names, capabilities, stop reasons,
//! request/response payloads and server-emitted `session/update` updates.

use std::fmt;

use serde::{
    Deserialize,
    Serialize,
};
use serde_json::{
    Map,
    Value,
};

use super::{
    AcpCommandInfo,
    AcpConfigOption,
    AcpCost,
    AcpUsage,
    SessionLoadResult,
    lenient_config_options,
};

/// `initialize` method name.
pub const METHOD_INITIALIZE: &str = "initialize";
/// `session/new` method name.
pub const METHOD_SESSION_NEW: &str = "session/new";
/// `session/prompt` method name.
pub const METHOD_SESSION_PROMPT: &str = "session/prompt";
/// `session/cancel` notification method name.
pub const METHOD_SESSION_CANCEL: &str = "session/cancel";
/// `session/load` method name.
pub const METHOD_SESSION_LOAD: &str = "session/load";
/// `session/resume` method name.
pub const METHOD_SESSION_RESUME: &str = "session/resume";
/// `session/list` method name.
pub const METHOD_SESSION_LIST: &str = "session/list";
/// `session/close` method name.
pub const METHOD_SESSION_CLOSE: &str = "session/close";
/// `session/update` notification method name.
pub const METHOD_SESSION_UPDATE: &str = "session/update";
/// `session/request_permission` method name.
pub const METHOD_SESSION_REQUEST_PERMISSION: &str = "session/request_permission";
/// `session/set_config_option` method name.
pub const METHOD_SESSION_SET_CONFIG_OPTION: &str = "session/set_config_option";
/// `authenticate` method name.
pub const METHOD_AUTHENTICATE: &str = "authenticate";
/// Protocol-level `$/cancel_request` notification method name.
pub const METHOD_CANCEL_REQUEST: &str = "$/cancel_request";
/// `elicitation/create` method name.
pub const METHOD_ELICITATION_CREATE: &str = "elicitation/create";

fn is_false(flag: &bool) -> bool {
    !*flag
}

/// Read a capability flag leniently: a boolean is itself (including `null` as
/// `false`), and an object or array (`{}`) advertises the capability.
fn lenient_flag<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Option::<Value>::deserialize(deserializer)?;
    Ok(match raw {
        Some(Value::Bool(flag)) => flag,
        Some(Value::Object(_) | Value::Array(_)) => true,
        Some(Value::String(flag)) => flag.eq_ignore_ascii_case("true"),
        _ => false,
    })
}

/// Serialize an advertised capability marker as the empty object ACP v1 uses
/// for marker capabilities; false is skipped before this runs.
fn serialize_capability_marker<S>(_enabled: &bool, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    Map::new().serialize(serializer)
}

/// Read a nested capabilities object leniently: an absent, `null` or malformed
/// value reads as the type's default.
fn lenient_struct<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Default + serde::de::DeserializeOwned,
{
    let raw = Option::<Value>::deserialize(deserializer)?;
    Ok(raw
        .and_then(|value| serde_json::from_value::<T>(value).ok())
        .unwrap_or_default())
}

/// Capabilities an ACP agent advertises in `initialize`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentCapabilities {
    /// Whether the agent supports `session/load`.
    #[serde(
        default,
        deserialize_with = "lenient_flag",
        skip_serializing_if = "is_false"
    )]
    pub load_session: bool,
    /// Prompt content capabilities.
    #[serde(
        default,
        deserialize_with = "lenient_struct",
        skip_serializing_if = "PromptCapabilities::is_unset"
    )]
    pub prompt_capabilities: PromptCapabilities,
    /// MCP transport capabilities.
    #[serde(
        default,
        deserialize_with = "lenient_struct",
        skip_serializing_if = "McpCapabilities::is_unset"
    )]
    pub mcp_capabilities: McpCapabilities,
    /// Session lifecycle and prompt capabilities.
    #[serde(
        default,
        deserialize_with = "lenient_struct",
        skip_serializing_if = "SessionCapabilities::is_unset"
    )]
    pub session_capabilities: SessionCapabilities,
}

/// Prompt content capabilities beyond the text and resource-link baseline.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptCapabilities {
    /// Whether the agent accepts `image` prompt content blocks.
    #[serde(
        default,
        deserialize_with = "lenient_flag",
        skip_serializing_if = "is_false"
    )]
    pub image: bool,
    /// Whether the agent accepts `audio` prompt content blocks.
    #[serde(
        default,
        deserialize_with = "lenient_flag",
        skip_serializing_if = "is_false"
    )]
    pub audio: bool,
    /// Whether the agent accepts embedded `resource` prompt content blocks.
    #[serde(
        default,
        deserialize_with = "lenient_flag",
        skip_serializing_if = "is_false"
    )]
    pub embedded_context: bool,
}

impl PromptCapabilities {
    fn is_unset(&self) -> bool {
        !self.image && !self.audio && !self.embedded_context
    }
}

/// MCP server transport capabilities.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpCapabilities {
    /// Whether the agent accepts HTTP MCP servers.
    #[serde(
        default,
        deserialize_with = "lenient_flag",
        skip_serializing_if = "is_false"
    )]
    pub http: bool,
    /// Whether the agent accepts SSE MCP servers.
    #[serde(
        default,
        deserialize_with = "lenient_flag",
        skip_serializing_if = "is_false"
    )]
    pub sse: bool,
}

impl McpCapabilities {
    fn is_unset(&self) -> bool {
        !self.http && !self.sse
    }
}

/// Session lifecycle and prompt capabilities an ACP agent advertises.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionCapabilities {
    /// Whether the agent supports `session/list`.
    #[serde(
        default,
        deserialize_with = "lenient_flag",
        serialize_with = "serialize_capability_marker",
        skip_serializing_if = "is_false"
    )]
    pub list: bool,
    /// Whether the agent supports `session/close`.
    #[serde(
        default,
        deserialize_with = "lenient_flag",
        serialize_with = "serialize_capability_marker",
        skip_serializing_if = "is_false"
    )]
    pub close: bool,
    /// Whether the agent supports `session/resume`.
    #[serde(
        default,
        deserialize_with = "lenient_flag",
        serialize_with = "serialize_capability_marker",
        skip_serializing_if = "is_false"
    )]
    pub resume: bool,
    /// Whether the agent supports `session/delete`.
    #[serde(
        default,
        deserialize_with = "lenient_flag",
        serialize_with = "serialize_capability_marker",
        skip_serializing_if = "is_false"
    )]
    pub delete: bool,
    /// Whether the agent supports `session/options` and initial option values.
    #[serde(
        default,
        deserialize_with = "lenient_flag",
        serialize_with = "serialize_capability_marker",
        skip_serializing_if = "is_false"
    )]
    pub options: bool,
    /// Whether the agent supports `session/set_title`.
    #[serde(
        default,
        deserialize_with = "lenient_flag",
        serialize_with = "serialize_capability_marker",
        skip_serializing_if = "is_false"
    )]
    pub title: bool,
    /// Whether the agent supports `additionalDirectories` on session lifecycle
    /// requests.
    #[serde(
        default,
        deserialize_with = "lenient_flag",
        serialize_with = "serialize_capability_marker",
        skip_serializing_if = "is_false"
    )]
    pub additional_directories: bool,
    /// Whether the agent supports client-provided `systemPrompt` content.
    #[serde(
        default,
        deserialize_with = "lenient_flag",
        serialize_with = "serialize_capability_marker",
        skip_serializing_if = "is_false"
    )]
    pub system_prompt: bool,
}

impl SessionCapabilities {
    fn is_unset(&self) -> bool {
        !self.list
            && !self.close
            && !self.resume
            && !self.delete
            && !self.options
            && !self.title
            && !self.additional_directories
            && !self.system_prompt
    }
}

/// Capabilities an ACP client advertises in `initialize`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientCapabilities {
    /// File system capabilities.
    #[serde(
        default,
        deserialize_with = "lenient_struct",
        skip_serializing_if = "FileSystemCapabilities::is_unset"
    )]
    pub fs: FileSystemCapabilities,
    /// Whether the client supports all `terminal/*` methods.
    #[serde(
        default,
        deserialize_with = "lenient_flag",
        skip_serializing_if = "is_false"
    )]
    pub terminal: bool,
    /// Elicitation capabilities.
    #[serde(
        default,
        deserialize_with = "lenient_struct",
        skip_serializing_if = "ElicitationCapabilities::is_unset"
    )]
    pub elicitation: ElicitationCapabilities,
    /// Whether the client understands exposed sub-agent sessions.
    #[serde(
        default,
        deserialize_with = "lenient_flag",
        serialize_with = "serialize_capability_marker",
        skip_serializing_if = "is_false"
    )]
    pub subagents: bool,
    /// Whether the client supports `plan_update` and `plan_removed` updates.
    #[serde(
        default,
        deserialize_with = "lenient_flag",
        serialize_with = "serialize_capability_marker",
        skip_serializing_if = "is_false"
    )]
    pub plan: bool,
    /// Session-related client capabilities.
    #[serde(
        default,
        deserialize_with = "lenient_struct",
        skip_serializing_if = "ClientSessionCapabilities::is_unset"
    )]
    pub session: ClientSessionCapabilities,
}

/// File system capabilities an ACP client advertises.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileSystemCapabilities {
    /// Whether the client supports `fs/read_text_file`.
    #[serde(
        default,
        deserialize_with = "lenient_flag",
        skip_serializing_if = "is_false"
    )]
    pub read_text_file: bool,
    /// Whether the client supports `fs/write_text_file`.
    #[serde(
        default,
        deserialize_with = "lenient_flag",
        skip_serializing_if = "is_false"
    )]
    pub write_text_file: bool,
}

impl FileSystemCapabilities {
    fn is_unset(&self) -> bool {
        !self.read_text_file && !self.write_text_file
    }
}

/// Elicitation capabilities an ACP client advertises.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ElicitationCapabilities {
    /// Whether the client supports form-based elicitation.
    #[serde(
        default,
        deserialize_with = "lenient_flag",
        serialize_with = "serialize_capability_marker",
        skip_serializing_if = "is_false"
    )]
    pub form: bool,
}

impl ElicitationCapabilities {
    fn is_unset(&self) -> bool {
        !self.form
    }
}

/// Session-related capabilities an ACP client advertises.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientSessionCapabilities {
    /// Whether the client can present live `notice` updates.
    #[serde(
        default,
        deserialize_with = "lenient_flag",
        serialize_with = "serialize_capability_marker",
        skip_serializing_if = "is_false"
    )]
    pub notices: bool,
    /// Whether the client understands typed compaction updates.
    #[serde(
        default,
        deserialize_with = "lenient_flag",
        serialize_with = "serialize_capability_marker",
        skip_serializing_if = "is_false"
    )]
    pub compaction: bool,
}

impl ClientSessionCapabilities {
    fn is_unset(&self) -> bool {
        !self.notices && !self.compaction
    }
}

/// Why an ACP agent stopped processing a prompt turn.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    /// The turn ended successfully.
    #[default]
    EndTurn,
    /// The turn was cancelled by the client.
    Cancelled,
    /// The agent reached its maximum number of turn requests.
    MaxTurnRequests,
    /// The agent reached its maximum token budget.
    MaxTokens,
    /// The agent refused to continue the turn.
    Refusal,
    /// Any unrecognized future stop reason.
    #[serde(other)]
    Unknown,
}

impl StopReason {
    /// The wire spelling of the stop reason.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::EndTurn => "end_turn",
            Self::Cancelled => "cancelled",
            Self::MaxTurnRequests => "max_turn_requests",
            Self::MaxTokens => "max_tokens",
            Self::Refusal => "refusal",
            Self::Unknown => "unknown",
        }
    }
}

impl fmt::Display for StopReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Parameters for `session/list`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionListParams {
    /// Absolute working directory to filter sessions by.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Opaque pagination cursor from a previous response's `nextCursor`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

/// One session returned by `session/list`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionInfo {
    /// Unique identifier for the session.
    #[serde(default)]
    pub session_id: String,
    /// Absolute working directory for the session.
    #[serde(default)]
    pub cwd: String,
    /// Human-readable session title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// ISO 8601 timestamp of the session's last activity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
}

/// Result of `session/list`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionListResult {
    /// Sessions in this page.
    #[serde(default)]
    pub sessions: Vec<SessionInfo>,
    /// Opaque cursor for the next page; absent when this is the last page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// Parameters for `session/close`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionCloseParams {
    /// The session to cancel and release.
    #[serde(default)]
    pub session_id: String,
}

/// Result of `session/close` (an empty object).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCloseResult {}

/// Result of `session/resume`; ACP v1 returns the same mode, config-option and
/// metadata shape as `session/load`.
pub type SessionResumeResult = SessionLoadResult;

/// Parameters for the protocol-level `$/cancel_request` notification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CancelRequestParams {
    /// The JSON-RPC request id to cancel.
    pub request_id: Value,
}

/// Parameters for an agent -> client `elicitation/create` request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ElicitationCreateParams {
    /// Human-readable message telling the user what input is needed.
    pub message: String,
    /// Elicitation mode and its required payload.
    #[serde(flatten)]
    pub mode: ElicitationMode,
    /// Session this elicitation is tied to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Optional tool call within the session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// JSON-RPC request this elicitation is tied to outside a session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<Value>,
}

/// The mode and payload of an `elicitation/create` request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum ElicitationMode {
    /// Form-based elicitation with a JSON Schema describing the fields.
    Form {
        /// JSON Schema describing the form fields to present to the user.
        #[serde(rename = "requestedSchema")]
        requested_schema: Value,
    },
    /// URL-based elicitation directing the user to a URL.
    Url {
        /// Unique identifier for this elicitation.
        #[serde(rename = "elicitationId")]
        elicitation_id: String,
        /// URL to direct the user to.
        url: String,
    },
}

/// Result of an `elicitation/create` request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ElicitationCreateResult {
    /// The user accepted and provided content.
    Accept {
        /// Form values matching the requested schema.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content: Option<Value>,
    },
    /// The user declined the elicitation.
    Decline,
    /// The elicitation was cancelled.
    Cancel,
    /// Any unrecognized future action.
    #[serde(other)]
    Unknown,
}

/// One entry in an ACP plan.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanEntry {
    /// Human-readable description of the task.
    #[serde(default)]
    pub content: String,
    /// Relative importance (`high`, `medium`, `low`).
    #[serde(default)]
    pub priority: String,
    /// Current execution status (`pending`, `in_progress`, `completed`).
    #[serde(default)]
    pub status: String,
}

/// A file location a tool call is accessing or modifying.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCallLocation {
    /// Absolute path of the file.
    #[serde(default)]
    pub path: String,
    /// Optional 1-based line number within the file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
}

/// Content produced by a tool call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolCallContent {
    /// A standard content block.
    Content { content: ContentBlock },
    /// A file modification shown as a diff.
    #[serde(rename_all = "camelCase")]
    Diff {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        old_text: Option<String>,
        new_text: String,
    },
    /// An embedded terminal identified by its id.
    #[serde(rename_all = "camelCase")]
    Terminal { terminal_id: String },
    /// A display-only reference to another session, such as a sub-agent.
    #[serde(rename_all = "camelCase")]
    Session { session_id: String },
    /// Any unrecognized future tool call content kind.
    #[serde(other)]
    Unknown,
}

/// The content of a `plan_update` update.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PlanUpdateContent {
    /// Structured plan entries.
    #[serde(rename_all = "camelCase")]
    Items {
        #[serde(default)]
        plan_id: String,
        #[serde(default)]
        entries: Vec<PlanEntry>,
    },
    /// A plan written as Markdown.
    #[serde(rename_all = "camelCase")]
    Markdown {
        #[serde(default)]
        plan_id: String,
        #[serde(default)]
        content: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
    },
    /// Any unrecognized future plan content kind.
    #[serde(other)]
    Unknown,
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
    /// A reference to a resource the agent can read.
    #[serde(rename_all = "camelCase")]
    ResourceLink {
        uri: String,
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mime_type: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        size: Option<u64>,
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

    /// Construct a resource link content block with no optional metadata.
    pub fn resource_link(uri: impl Into<String>, name: impl Into<String>) -> Self {
        Self::ResourceLink {
            uri: uri.into(),
            name: name.into(),
            title: None,
            description: None,
            mime_type: None,
            size: None,
        }
    }
}

/// Read a `usage_update` cost, or none when it is absent or malformed (not an
/// object of a finite, non-negative `amount` and a non-blank `currency`): a
/// bad cost must not cost the update its context size.
fn lenient_cost<'de, D>(deserializer: D) -> Result<Option<AcpCost>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Option::<Value>::deserialize(deserializer)?;
    Ok(raw
        .and_then(|v| serde_json::from_value::<AcpCost>(v).ok())
        .filter(|c| c.amount.is_finite() && c.amount >= 0.0 && !c.currency.trim().is_empty()))
}

/// Read a content-block array leniently: `null` or a non-array reads as empty
/// and an element that does not parse as a [`ContentBlock`] is skipped.
fn lenient_content_blocks<'de, D>(deserializer: D) -> Result<Vec<ContentBlock>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let Some(raw) = Option::<Value>::deserialize(deserializer)? else {
        return Ok(Vec::new());
    };
    let Value::Array(items) = raw else {
        return Ok(Vec::new());
    };
    Ok(items
        .into_iter()
        .filter_map(|item| serde_json::from_value::<ContentBlock>(item).ok())
        .collect())
}

fn unknown_content_block() -> ContentBlock {
    ContentBlock::Unknown
}

/// Read a nullable string field that distinguishes <code>null</code> from an
/// omitted field: omitted uses the field default (`None`), `null` yields
/// `Some(None)`, a string yields `Some(Some(value))`, and any other value reads
/// as `None` (leave unchanged).
fn lenient_nullable_string<'de, D>(deserializer: D) -> Result<Option<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Option::<Value>::deserialize(deserializer)?;
    Ok(match raw {
        Some(Value::String(value)) => Some(Some(value)),
        Some(Value::Null) | None => Some(None),
        Some(_) => None,
    })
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
        kind: Option<String>,
        #[serde(default)]
        status: Option<String>,
        #[serde(default)]
        raw_input: Option<Value>,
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
    /// The session's config options after an agent-side change; `null` or a
    /// non-array reads as empty and an element that does not parse as an
    /// [`AcpConfigOption`] is skipped.
    #[serde(rename_all = "camelCase")]
    ConfigOptionUpdate {
        #[serde(default, deserialize_with = "lenient_config_options")]
        config_options: Vec<AcpConfigOption>,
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
        /// The session's cumulative cost so far, descendant sessions included
        /// (ACP Session Context Size and Cost RFD). A cost that does not parse
        /// reads as none rather than failing the update.
        #[serde(default, deserialize_with = "lenient_cost")]
        cost: Option<AcpCost>,
        #[serde(rename = "_meta", default)]
        meta: Option<Value>,
    },
    /// Session metadata changed (title, timestamp); omitted fields stay as
    /// they were and explicit `null` clears them.
    #[serde(rename_all = "camelCase")]
    SessionInfoUpdate {
        #[serde(
            default,
            deserialize_with = "lenient_nullable_string",
            skip_serializing_if = "Option::is_none"
        )]
        title: Option<Option<String>>,
        #[serde(
            default,
            deserialize_with = "lenient_nullable_string",
            skip_serializing_if = "Option::is_none"
        )]
        updated_at: Option<Option<String>>,
    },
    /// Live, non-history information for the user.
    #[serde(rename_all = "camelCase")]
    Notice {
        #[serde(default)]
        severity: String,
        #[serde(default)]
        title: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
    },
    /// Announcement or metadata update for a child sub-agent session.
    #[serde(rename_all = "camelCase")]
    SubagentUpdate {
        #[serde(default)]
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        /// Whole-object foreground state snapshot, kept unparsed so future
        /// state kinds never break the update.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        state: Option<Value>,
        /// Client-initiated mutation capabilities for the child, kept unparsed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        capabilities: Option<Value>,
    },
    /// Upsert for an inter-session message.
    #[serde(rename_all = "camelCase")]
    SessionMessage {
        #[serde(default)]
        message_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sender_session_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        recipient_session_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sender_message_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        recipient_message_id: Option<String>,
        #[serde(
            default,
            deserialize_with = "lenient_content_blocks",
            skip_serializing_if = "Vec::is_empty"
        )]
        content: Vec<ContentBlock>,
    },
    /// One content block appended to an inter-session message.
    #[serde(rename_all = "camelCase")]
    SessionMessageChunk {
        #[serde(default)]
        message_id: String,
        #[serde(default = "unknown_content_block")]
        content: ContentBlock,
    },
    /// A context compaction upsert.
    #[serde(rename_all = "camelCase")]
    CompactionUpdate {
        #[serde(default)]
        compaction_id: String,
        #[serde(default)]
        status: String,
        #[serde(
            default,
            deserialize_with = "lenient_content_blocks",
            skip_serializing_if = "Vec::is_empty"
        )]
        summary: Vec<ContentBlock>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// One content block appended to a compaction summary.
    #[serde(rename_all = "camelCase")]
    CompactionSummaryChunk {
        #[serde(default)]
        compaction_id: String,
        #[serde(default = "unknown_content_block")]
        content: ContentBlock,
    },
    /// Replaces or creates the ID-addressed plan.
    #[serde(rename_all = "camelCase")]
    PlanUpdate {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        plan: Option<PlanUpdateContent>,
    },
    /// Removes the ID-addressed plan.
    #[serde(rename_all = "camelCase")]
    PlanRemoved {
        #[serde(default)]
        plan_id: String,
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
