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

/// JSON-RPC error code an ACP server returns when the client must authenticate
/// before the request can be served (`authRequired`, per the ACP specification).
pub const ACP_AUTH_REQUIRED_CODE: i64 = -32000;

/// Maximum byte length of a single newline-delimited JSON-RPC frame accepted
/// from an ACP server (4 MiB).
pub const ACP_LINE_MAX_BYTES: usize = 4 * 1024 * 1024;

/// Default timeout for the ACP `initialize` handshake.
pub const DEFAULT_ACP_INIT_TIMEOUT: Duration = Duration::from_secs(15);

/// Default timeout for probing an ACP server's advertised models.
pub const DEFAULT_ACP_PROBE_TIMEOUT: Duration = Duration::from_secs(15);

/// How an ACP provider bills, from its `billing` config key: it decides where
/// the cost the agent reports goes (see `docs/usage.md`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AcpBilling {
    /// A plan login: the reported cost is "API-equivalent", shown apart from
    /// the session spend and counted toward none of it.
    Subscription,
    /// Paid per use: the reported cost is real spend, counted toward the
    /// session cost, `max_cost` and the spend ledger.
    Metered,
}

/// The billing an ACP provider gets when nothing says how it bills: the
/// `gemini-acp` and `codex-acp` presets (which run on an API key or a
/// subscription login) and a custom `kind = "acp"` provider without `billing`.
///
/// **Provisional, pending the owner's decision** (the backlog's "ACP billing
/// defaults" question): `metered` is the safe choice, since a wrong
/// `subscription` would let real spend skip `max_cost`.
pub const PROVISIONAL_ACP_BILLING: AcpBilling = AcpBilling::Metered;

impl AcpBilling {
    /// The billing a provider named `preset` gets when its config sets no
    /// `billing`: the built-in preset's default for a preset name, else
    /// [`PROVISIONAL_ACP_BILLING`]. `None` is a custom provider.
    pub fn default_for(preset: Option<&str>) -> Self {
        match preset {
            Some("claude-acp" | "agy") => Self::Subscription,
            Some("command-code-acp" | "opencode-acp") => Self::Metered,
            Some(_) | None => PROVISIONAL_ACP_BILLING,
        }
    }

    /// The config spelling (`subscription`, `metered`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Subscription => "subscription",
            Self::Metered => "metered",
        }
    }

    /// Map an ACP auth kind (`authStatus.kind`, or Claude's
    /// `_meta.claudeCode.kind`) onto how the agent bills. `account` is a plan
    /// login (`subscription`); `api_key`, `external` and `gateway` are paid per
    /// use (`metered`). `none` and anything unknown report no billing.
    pub fn from_auth_kind(kind: &str) -> Option<Self> {
        match kind.trim() {
            "account" => Some(Self::Subscription),
            "api_key" | "external" | "gateway" => Some(Self::Metered),
            _ => None,
        }
    }

    /// Read the billing from a `_auth/status_update` notification's params
    /// (`authStatus.kind`) or an `auth/status` reply / `auth/status_update`
    /// notification (the active account's `_meta.claudeCode.kind`). `None` when
    /// no kind hrdr maps is reported.
    pub fn from_auth_status(payload: &Value) -> Option<Self> {
        let legacy_kind = payload.pointer("/authStatus/kind").and_then(Value::as_str);
        if let Some(kind) = legacy_kind
            && let Some(billing) = Self::from_auth_kind(kind)
        {
            return Some(billing);
        }
        let active_accounts = payload
            .get("accounts")
            .or_else(|| payload.pointer("/authStatus/accounts"))
            .and_then(Value::as_array)?;
        active_accounts
            .iter()
            .filter(|account| account.get("active").and_then(Value::as_bool) == Some(true))
            .filter_map(|account| account.pointer("/_meta/claudeCode/kind"))
            .filter_map(Value::as_str)
            .find_map(Self::from_auth_kind)
    }

    /// The billing in effect and where it came from: a configured `billing`
    /// always wins, else the auth kind the agent reported, else `default`.
    pub fn resolve(
        configured: Option<Self>,
        default: Self,
        detected: Option<Self>,
    ) -> (Self, AcpBillingSource) {
        if let Some(billing) = configured {
            (billing, AcpBillingSource::Configured)
        } else if let Some(billing) = detected {
            (billing, AcpBillingSource::Detected)
        } else {
            (default, AcpBillingSource::Default)
        }
    }
}

/// Where the billing in effect for an ACP provider came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AcpBillingSource {
    /// Set by the provider's `billing` config key.
    Configured,
    /// Read from the agent's ACP auth status because `billing` was unset.
    Detected,
    /// The preset's default, with `billing` unset and no auth kind reported.
    Default,
}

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
    /// How the provider bills, which decides where its reported cost goes.
    pub billing: AcpBilling,
    /// Whether `billing` was set in config, which decides whether the agent's
    /// reported auth kind may replace it when `billing` is unset.
    #[serde(default)]
    pub billing_configured: bool,
    /// Whether the agent reports a USD cost in `usage_update`; false for the
    /// built-in presets known to report none (`gemini-acp`, `codex-acp`, `agy`)
    /// and true for every other provider.
    #[serde(default = "reports_cost_default")]
    pub reports_cost: bool,
}

fn reports_cost_default() -> bool {
    true
}

impl AcpServerSpec {
    /// The billing in effect for this server and connection, and where it came
    /// from: a configured `billing` always wins, else `detected` (the auth kind
    /// the agent reported), else this spec's preset default.
    pub fn effective_billing(
        &self,
        detected: Option<AcpBilling>,
    ) -> (AcpBilling, AcpBillingSource) {
        AcpBilling::resolve(
            self.billing_configured.then_some(self.billing),
            self.billing,
            detected,
        )
    }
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
    /// Server refused the request until the client authenticates: the typed
    /// form of an `authRequired` (`-32000`) reply, naming the provider and the
    /// auth methods it advertised in `initialize`.
    AuthRequired {
        provider: String,
        message: String,
        methods: Vec<AcpAuthMethod>,
    },
    /// A jailed agent tried to use an ACP provider: the ACP server runs its own
    /// agent binary and tools outside hrdr's in-process jail.
    JailRefused(String),
}

/// Whether `c` is an invisible/bidi formatting mark that must never reach an
/// error message: the same set [`hrdr_tools::sanitize_display_label`] strips.
fn is_invisible_format(c: char) -> bool {
    matches!(
        c,
        '\u{00ad}'
            | '\u{061c}'
            | '\u{180e}'
            | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{1bca0}'..='\u{1bca3}'
            | '\u{1d173}'..='\u{1d17a}'
            | '\u{fff9}'..='\u{fffb}'
            | '\u{e0000}'..='\u{e007f}'
            | '\u{feff}'
    )
}

/// Flatten a server-supplied error message onto one line: drop control and
/// invisible/bidi formatting characters and collapse every run of whitespace
/// to a single space. Nothing is truncated, unlike
/// [`hrdr_tools::sanitize_display_label`], so a message carrying a sign-in URL
/// or a CLI instruction stays intact.
fn sanitize_auth_message(raw: &str) -> String {
    raw.split_whitespace()
        .filter_map(|word| {
            let cleaned: String = word
                .chars()
                .filter(|c| !c.is_control() && !is_invisible_format(*c))
                .collect();
            (!cleaned.is_empty()).then_some(cleaned)
        })
        .collect::<Vec<_>>()
        .join(" ")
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
            Self::AuthRequired {
                provider,
                message,
                methods,
            } => {
                write!(
                    f,
                    "ACP provider '{}' requires authentication",
                    hrdr_tools::sanitize_display_label(provider)
                )?;
                let message = sanitize_auth_message(message);
                if !message.is_empty() {
                    write!(f, ": {message}")?;
                }
                let labels = methods
                    .iter()
                    .filter_map(|method| {
                        let id = hrdr_tools::sanitize_display_label(&method.id);
                        if id.is_empty() {
                            return None;
                        }
                        let name = hrdr_tools::sanitize_display_label(&method.name);
                        Some(if name.is_empty() || name == id {
                            id
                        } else {
                            format!("{name} ({id})")
                        })
                    })
                    .collect::<Vec<_>>();
                if !labels.is_empty() {
                    write!(f, " — available auth methods: {}", labels.join(", "))?;
                }
                Ok(())
            }
            Self::JailRefused(provider) => write!(
                f,
                "ACP provider '{provider}' runs its own agent outside hrdr's jail — pick another model."
            ),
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
            | Self::Protocol(_)
            | Self::AuthRequired { .. }
            | Self::JailRefused(_) => None,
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

/// One authentication method an ACP server advertises in `initialize`
/// (`authMethods`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpAuthMethod {
    /// Server-defined method identifier, sent as the `methodId` of an
    /// `authenticate` request.
    pub id: String,
    /// Human-readable label the server advertised; a blank one falls back to
    /// [`Self::id`].
    #[serde(default)]
    pub name: String,
    /// Optional longer description the server advertised for the method.
    #[serde(default)]
    pub description: Option<String>,
    /// Optional vendor `_meta` extension object, kept unparsed.
    #[serde(default, rename = "_meta")]
    pub meta: Option<Value>,
}

/// Parameters for the client -> agent `authenticate` request.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthenticateParams {
    /// The `id` of the auth method the server advertised in `initialize`.
    pub method_id: String,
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
    /// The advertised `authMethods` as typed descriptors. An entry without a
    /// string `id` (or with a blank one) is skipped; each id is trimmed and a
    /// blank `name` falls back to the id. [`Self::auth_methods`] stays the raw
    /// values for callers reading vendor extensions.
    pub fn parsed_auth_methods(&self) -> Vec<AcpAuthMethod> {
        self.auth_methods
            .iter()
            .filter_map(|raw| {
                let obj = raw.as_object()?;
                let id = obj.get("id").and_then(Value::as_str)?.trim();
                if id.is_empty() {
                    return None;
                }
                let name = obj
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .unwrap_or(id)
                    .to_string();
                let description = obj
                    .get("description")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|description| !description.is_empty())
                    .map(str::to_string);
                let meta = obj.get("_meta").filter(|meta| !meta.is_null()).cloned();
                Some(AcpAuthMethod {
                    id: id.to_string(),
                    name,
                    description,
                    meta,
                })
            })
            .collect()
    }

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

    /// Whether the server advertised the ACP auth-status capability
    /// (`agentCapabilities.auth.status`; absent, null or false means it did
    /// not). The `auth/status` request may only be sent when it did.
    pub fn supports_auth_status(&self) -> bool {
        self.agent_capabilities
            .pointer("/auth/status")
            .is_some_and(|v| !v.is_null() && v.as_bool() != Some(false))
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

    /// Whether the agent accepts image content blocks in `session/prompt`.
    /// Only an explicit `agentCapabilities.promptCapabilities.image: false`
    /// says it does not; an omitted (or `null`) `promptCapabilities` keeps
    /// receiving images. This intentionally deviates from the ACP spec, which
    /// defaults `promptCapabilities` to false, for compatibility with agents
    /// that omit the field while still accepting images.
    pub fn supports_image_prompt(&self) -> bool {
        !matches!(
            self.agent_capabilities.pointer("/promptCapabilities/image"),
            Some(Value::Bool(false))
        )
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
    #[serde(default, rename = "_meta", skip_serializing_if = "Option::is_none")]
    pub meta: Option<Value>,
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
    #[serde(default, rename = "_meta", skip_serializing_if = "Option::is_none")]
    pub meta: Option<Value>,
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

/// A `usage_update` cost: the session's cumulative spend in `currency` (an
/// ISO 4217 code, as the agent sends it).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AcpCost {
    pub amount: f64,
    pub currency: String,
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

    /// The cost a `usage_update` carries, or `None` for one that is not a
    /// usable cost; the update's context size survives either way.
    fn update_cost(cost: serde_json::Value) -> Option<AcpCost> {
        let update: SessionUpdate = serde_json::from_value(serde_json::json!({
            "sessionUpdate": "usage_update",
            "used": 10,
            "size": 100,
            "cost": cost,
        }))
        .expect("a bad cost does not fail the update");
        let SessionUpdate::UsageUpdate { used, cost, .. } = update else {
            panic!("a usage_update");
        };
        assert_eq!(used, Some(10), "the context size survives");
        cost
    }

    #[test]
    fn a_usage_update_cost_is_read_when_it_is_a_usable_cost() {
        assert_eq!(
            update_cost(serde_json::json!({ "amount": 0.25, "currency": "USD" })),
            Some(AcpCost {
                amount: 0.25,
                currency: "USD".to_string()
            })
        );
        assert_eq!(
            update_cost(serde_json::json!({ "amount": 0.0, "currency": "EUR" })),
            Some(AcpCost {
                amount: 0.0,
                currency: "EUR".to_string()
            }),
            "a zero cost is a cost"
        );
    }

    #[test]
    fn a_usage_update_cost_that_is_not_usable_reads_as_none() {
        for bad in [
            serde_json::json!({ "amount": -0.5, "currency": "USD" }),
            // JSON has no non-finite number: one arrives as `null` or a string.
            serde_json::json!({ "amount": f64::INFINITY, "currency": "USD" }),
            serde_json::json!({ "amount": "NaN", "currency": "USD" }),
            serde_json::json!({ "amount": 1.0, "currency": "" }),
            serde_json::json!({ "amount": 1.0, "currency": "  " }),
            serde_json::json!({ "amount": 1.0 }),
            serde_json::json!("1.00 USD"),
            serde_json::Value::Null,
        ] {
            assert_eq!(update_cost(bad.clone()), None, "{bad}");
        }
    }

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

    #[test]
    fn an_auth_kind_maps_to_how_the_agent_bills() {
        assert_eq!(
            AcpBilling::from_auth_kind(" account "),
            Some(AcpBilling::Subscription)
        );
        for kind in ["api_key", "external", "gateway"] {
            assert_eq!(
                AcpBilling::from_auth_kind(kind),
                Some(AcpBilling::Metered),
                "{kind}"
            );
        }
        for kind in ["none", "", "  ", "_vendor_kind"] {
            assert_eq!(AcpBilling::from_auth_kind(kind), None, "{kind}");
        }
    }

    #[test]
    fn auth_status_payloads_report_billing_from_the_extension_or_active_account() {
        assert_eq!(
            AcpBilling::from_auth_status(&json!({ "authStatus": { "kind": "account" } })),
            Some(AcpBilling::Subscription)
        );
        for kind in ["api_key", "external", "gateway"] {
            assert_eq!(
                AcpBilling::from_auth_status(&json!({ "authStatus": { "kind": kind } })),
                Some(AcpBilling::Metered),
                "{kind}"
            );
        }
        let claude_reply = |kind: &str, active: bool| {
            json!({
                "state": "authenticated",
                "accounts": [{
                    "label": "Claude Max",
                    "active": active,
                    "_meta": { "claudeCode": { "kind": kind } }
                }]
            })
        };
        assert_eq!(
            AcpBilling::from_auth_status(&claude_reply("account", true)),
            Some(AcpBilling::Subscription)
        );
        assert_eq!(
            AcpBilling::from_auth_status(&claude_reply("api_key", true)),
            Some(AcpBilling::Metered)
        );
        assert_eq!(
            AcpBilling::from_auth_status(&claude_reply("account", false)),
            None,
            "an inactive account is not in effect"
        );
        assert_eq!(
            AcpBilling::from_auth_status(&json!({ "state": "unauthenticated" })),
            None
        );
        assert_eq!(
            AcpBilling::from_auth_status(&json!({ "authStatus": { "kind": "none" } })),
            None
        );
        assert_eq!(
            AcpBilling::from_auth_status(&json!({
                "state": "authenticated",
                "accounts": [{ "label": "OpenAI API key", "active": true }]
            })),
            None,
            "an account without a vendor kind reports no billing"
        );
    }

    #[test]
    fn effective_billing_prefers_configured_then_detected_then_default() {
        let spec = |billing, billing_configured| AcpServerSpec {
            name: "probe".to_string(),
            command: "probe".to_string(),
            args: Vec::new(),
            env: BTreeMap::new(),
            billing,
            billing_configured,
            reports_cost: true,
        };
        assert_eq!(
            spec(AcpBilling::Metered, true).effective_billing(Some(AcpBilling::Subscription)),
            (AcpBilling::Metered, AcpBillingSource::Configured),
            "config billing always wins"
        );
        assert_eq!(
            spec(AcpBilling::Subscription, false).effective_billing(Some(AcpBilling::Metered)),
            (AcpBilling::Metered, AcpBillingSource::Detected),
            "the agent's auth kind replaces an unset billing"
        );
        assert_eq!(
            spec(AcpBilling::Subscription, false).effective_billing(None),
            (AcpBilling::Subscription, AcpBillingSource::Default),
            "the preset default applies when nothing is detected"
        );
    }

    #[test]
    fn initialize_result_detects_the_auth_status_capability() {
        let caps = |v: Value| InitializeResult {
            agent_capabilities: v,
            ..Default::default()
        };
        assert!(!InitializeResult::default().supports_auth_status());
        assert!(!caps(json!({ "auth": {} })).supports_auth_status());
        assert!(!caps(json!({ "auth": { "status": null } })).supports_auth_status());
        assert!(!caps(json!({ "auth": { "status": false } })).supports_auth_status());
        assert!(caps(json!({ "auth": { "status": {} } })).supports_auth_status());
    }

    #[test]
    fn session_load_and_resume_params_carry_meta_only_when_present() {
        let meta = json!({
            "antigravity": { "systemPrompt": { "append": "use hrdr tools" } }
        });
        let load = serde_json::to_value(SessionLoadParams {
            session_id: "sess-1".to_string(),
            cwd: "/tmp/project".to_string(),
            mcp_servers: Vec::new(),
            meta: Some(meta.clone()),
        })
        .expect("serialize SessionLoadParams");
        assert_eq!(load["_meta"], meta);
        assert!(load.get("meta").is_none());

        let resume = serde_json::to_value(SessionResumeParams {
            session_id: "sess-1".to_string(),
            cwd: "/tmp/project".to_string(),
            mcp_servers: Vec::new(),
            meta: Some(meta.clone()),
        })
        .expect("serialize SessionResumeParams");
        assert_eq!(resume["_meta"], meta);
        assert!(resume.get("meta").is_none());

        let without = serde_json::to_value(SessionLoadParams {
            session_id: "sess-1".to_string(),
            cwd: "/tmp/project".to_string(),
            mcp_servers: Vec::new(),
            meta: None,
        })
        .expect("serialize SessionLoadParams without meta");
        assert!(
            without.get("_meta").is_none(),
            "a session without meta omits the key: {without}"
        );

        let resume_without = serde_json::to_value(SessionResumeParams {
            session_id: "sess-1".to_string(),
            cwd: "/tmp/project".to_string(),
            mcp_servers: Vec::new(),
            meta: None,
        })
        .expect("serialize SessionResumeParams without meta");
        assert!(
            resume_without.get("_meta").is_none(),
            "a resume without meta omits the key: {resume_without}"
        );
    }

    #[test]
    fn initialize_result_detects_image_prompt_support() {
        let caps = |v: Value| InitializeResult {
            agent_capabilities: v,
            ..Default::default()
        };
        assert!(InitializeResult::default().supports_image_prompt());
        assert!(caps(json!({})).supports_image_prompt());
        assert!(caps(json!({ "promptCapabilities": {} })).supports_image_prompt());
        assert!(caps(json!({ "promptCapabilities": { "image": true } })).supports_image_prompt());
        assert!(
            caps(json!({ "promptCapabilities": { "image": null } })).supports_image_prompt(),
            "an agent that omits the flag keeps receiving images"
        );
        assert!(!caps(json!({ "promptCapabilities": { "image": false } })).supports_image_prompt());
    }

    #[test]
    fn parsed_auth_methods_keeps_valid_entries_and_defaults_blank_names() {
        let init = InitializeResult {
            auth_methods: vec![
                json!({
                    "id": " oauth ",
                    "name": " Google login ",
                    "description": " Sign in with your Google account ",
                    "_meta": { "vendor": { "tier": "free" } }
                }),
                json!({ "id": "api-key", "name": "   " }),
                json!({ "id": "no-name" }),
                json!({ "id": "   ", "name": "Blank id" }),
                json!({ "name": "Missing id" }),
                json!("not-an-object"),
            ],
            ..Default::default()
        };
        assert_eq!(
            init.parsed_auth_methods(),
            vec![
                AcpAuthMethod {
                    id: "oauth".to_string(),
                    name: "Google login".to_string(),
                    description: Some("Sign in with your Google account".to_string()),
                    meta: Some(json!({ "vendor": { "tier": "free" } })),
                },
                AcpAuthMethod {
                    id: "api-key".to_string(),
                    name: "api-key".to_string(),
                    description: None,
                    meta: None,
                },
                AcpAuthMethod {
                    id: "no-name".to_string(),
                    name: "no-name".to_string(),
                    description: None,
                    meta: None,
                },
            ]
        );
        assert_eq!(
            init.auth_methods.len(),
            6,
            "the raw auth_methods stay available for vendor extensions"
        );
    }

    #[test]
    fn authenticate_params_serialize_the_method_id_as_camel_case() {
        let params = serde_json::to_value(AuthenticateParams {
            method_id: "oauth".to_string(),
        })
        .expect("serialize AuthenticateParams");
        assert_eq!(params, json!({ "methodId": "oauth" }));
    }

    #[test]
    fn auth_required_error_names_the_provider_message_and_methods() {
        let with_methods = AcpError::AuthRequired {
            provider: "agy".to_string(),
            message: "Authentication required".to_string(),
            methods: vec![
                AcpAuthMethod {
                    id: "oauth".to_string(),
                    name: "Google login".to_string(),
                    ..Default::default()
                },
                AcpAuthMethod {
                    id: "api-key".to_string(),
                    name: "api-key".to_string(),
                    ..Default::default()
                },
            ],
        };
        assert_eq!(
            with_methods.to_string(),
            "ACP provider 'agy' requires authentication: Authentication required — available auth methods: Google login (oauth), api-key"
        );

        let without_methods = AcpError::AuthRequired {
            provider: "agy".to_string(),
            message: "Authentication required".to_string(),
            methods: Vec::new(),
        };
        assert_eq!(
            without_methods.to_string(),
            "ACP provider 'agy' requires authentication: Authentication required"
        );

        let blank_message = AcpError::AuthRequired {
            provider: "agy".to_string(),
            message: "   ".to_string(),
            methods: Vec::new(),
        };
        assert_eq!(
            blank_message.to_string(),
            "ACP provider 'agy' requires authentication"
        );
    }

    #[test]
    fn auth_required_error_sanitizes_provider_message_and_method_labels() {
        let err = AcpError::AuthRequired {
            provider: "agy\u{200b}".to_string(),
            message: "login \u{200b}now\nsecond line".to_string(),
            methods: vec![AcpAuthMethod {
                id: "oauth\u{200b}".to_string(),
                name: "\u{202e}Google".to_string(),
                ..Default::default()
            }],
        };
        assert_eq!(
            err.to_string(),
            "ACP provider 'agy' requires authentication: login now second line — available auth methods: Google (oauth)"
        );
    }

    #[test]
    fn auth_required_error_labels_a_method_without_a_name_by_its_id() {
        let err = AcpError::AuthRequired {
            provider: "agy".to_string(),
            message: "Authentication required".to_string(),
            methods: vec![AcpAuthMethod {
                id: "oauth".to_string(),
                name: String::new(),
                ..Default::default()
            }],
        };
        assert_eq!(
            err.to_string(),
            "ACP provider 'agy' requires authentication: Authentication required — available auth methods: oauth"
        );
    }

    #[test]
    fn auth_required_error_skips_methods_whose_sanitized_id_is_empty() {
        let err = AcpError::AuthRequired {
            provider: "agy".to_string(),
            message: "Authentication required".to_string(),
            methods: vec![
                AcpAuthMethod {
                    id: "\u{200b} ".to_string(),
                    name: "Invisible".to_string(),
                    ..Default::default()
                },
                AcpAuthMethod {
                    id: "oauth".to_string(),
                    name: "Google login".to_string(),
                    ..Default::default()
                },
            ],
        };
        assert_eq!(
            err.to_string(),
            "ACP provider 'agy' requires authentication: Authentication required — available auth methods: Google login (oauth)"
        );

        let only_invisible = AcpError::AuthRequired {
            provider: "agy".to_string(),
            message: String::new(),
            methods: vec![AcpAuthMethod {
                id: "\u{200b}".to_string(),
                name: "Invisible".to_string(),
                ..Default::default()
            }],
        };
        assert_eq!(
            only_invisible.to_string(),
            "ACP provider 'agy' requires authentication"
        );
    }

    #[test]
    fn auth_required_error_keeps_a_long_multi_line_message_intact() {
        let url = "https://accounts.example.com/oauth/authorize?client_id=hrdr-agent-bridge\
                   &redirect_uri=http%3A%2F%2F127.0.0.1%3A43123%2Fcallback&scope=session%20offline_access";
        assert!(
            url.chars().count() > hrdr_tools::DISPLAY_LABEL_MAX_CHARS,
            "the message must exceed the display label cap to prove it is not truncated"
        );
        let err = AcpError::AuthRequired {
            provider: "agy".to_string(),
            message: format!("Sign in at\n{url}\nor run `agy login`\r\n\u{200b}then retry"),
            methods: Vec::new(),
        };
        assert_eq!(
            err.to_string(),
            format!(
                "ACP provider 'agy' requires authentication: Sign in at {url} or run `agy login` then retry"
            )
        );
    }
}
