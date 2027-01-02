//! Agent Client Protocol (ACP) v1 wire types and JSON-RPC 2.0 envelopes.
//!
//! Incoming server payloads are deserialized permissively (no
//! `deny_unknown_fields`, defaulted optional fields, and `Unknown` enum
//! fallbacks) so extensions and `_meta` fields from real ACP servers never
//! break a turn.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::time::Duration;

use serde::{
    Deserialize,
    Serialize,
};
use serde_json::Value;

mod server;

#[cfg(test)]
mod tests;

pub use super::stdio::ACP_LINE_MAX_BYTES;
pub use server::{
    AgentCapabilities,
    CancelRequestParams,
    ClientCapabilities,
    ClientSessionCapabilities,
    ContentBlock,
    ElicitationCapabilities,
    ElicitationCreateParams,
    ElicitationCreateResult,
    ElicitationMode,
    FileSystemCapabilities,
    METHOD_AUTHENTICATE,
    METHOD_CANCEL_REQUEST,
    METHOD_ELICITATION_CREATE,
    METHOD_INITIALIZE,
    METHOD_SESSION_CANCEL,
    METHOD_SESSION_CLOSE,
    METHOD_SESSION_LIST,
    METHOD_SESSION_LOAD,
    METHOD_SESSION_NEW,
    METHOD_SESSION_PROMPT,
    METHOD_SESSION_REQUEST_PERMISSION,
    METHOD_SESSION_RESUME,
    METHOD_SESSION_SET_CONFIG_OPTION,
    METHOD_SESSION_UPDATE,
    McpCapabilities,
    PlanEntry,
    PlanUpdateContent,
    PromptCapabilities,
    SessionCapabilities,
    SessionCloseParams,
    SessionCloseResult,
    SessionInfo,
    SessionListParams,
    SessionListResult,
    SessionResumeResult,
    SessionUpdate,
    SessionUpdateNotification,
    StopReason,
    ToolCallContent,
    ToolCallLocation,
};

/// ACP protocol version negotiated during `initialize`.
pub const ACP_PROTOCOL_VERSION: u32 = 1;

/// JSON-RPC error code an ACP server returns when the client must authenticate
/// before the request can be served (`authRequired`, per the ACP specification).
pub const ACP_AUTH_REQUIRED_CODE: i64 = -32000;

/// JSON-RPC error code an ACP server returns when a turn reaches the
/// configured budget cap (after any partial streamed output).
pub const ACP_BUDGET_EXCEEDED_CODE: i64 = -32900;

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
            Some("agy" | "grok-acp") => Self::Subscription,
            // `claude-acp` refuses plan logins other than Enterprise, so what
            // it runs on is mostly paid per use.
            Some("claude-acp" | "command-code-acp" | "opencode-acp") => Self::Metered,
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
    /// The ACP `authenticate` methods hrdr may invoke non-interactively, in
    /// preference order (the config's `auth_methods` allowlist). After
    /// `initialize`, hrdr tries the ones the agent advertised in `authMethods`
    /// in this order until one succeeds, and fails clearly when the agent
    /// advertised none of them; empty sends no `authenticate` request at all.
    #[serde(default)]
    pub auth_methods: Vec<String>,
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

/// The `data.reason` with which `claude-agent-acp --hide-claude-auth` refuses a
/// claude.ai plan login.
const CLAUDE_SUBSCRIPTION_REFUSED_REASON: &str = "claude_subscription_not_supported";

impl JsonRpcError {
    /// What the user can do about this error, when its `data.reason` is one
    /// hrdr knows and the server's own message does not say.
    fn remedy(&self) -> Option<&'static str> {
        let reason = self.data.as_ref()?.get("reason")?.as_str()?;
        (reason == CLAUDE_SUBSCRIPTION_REFUSED_REASON).then_some(
            "Set ANTHROPIC_API_KEY and restart hrdr, or sign in to Claude Code with an \
             Anthropic Console account.",
        )
    }

    /// The server's message, followed by [`Self::remedy`] when there is one.
    fn message_with_remedy(&self) -> Cow<'_, str> {
        match self.remedy() {
            Some(remedy) => Cow::Owned(format!("{} {remedy}", self.message)),
            None => Cow::Borrowed(&self.message),
        }
    }
}

impl fmt::Display for JsonRpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "JSON-RPC error {}: {}",
            self.code,
            self.message_with_remedy()
        )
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
    /// The agent advertised none of the auth methods its provider allows hrdr
    /// to invoke non-interactively ([`AcpServerSpec::auth_methods`]), so it
    /// cannot be authenticated without an interactive login hrdr does not run.
    AuthMethodUnavailable {
        provider: String,
        /// The configured allowlist, in preference order.
        allowed: Vec<String>,
        /// The auth method ids the agent advertised in `initialize`.
        advertised: Vec<String>,
    },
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
            Self::AuthMethodUnavailable {
                provider,
                allowed,
                advertised,
            } => {
                let labels = |ids: &[String]| {
                    ids.iter()
                        .map(|id| hrdr_tools::sanitize_display_label(id))
                        .filter(|id| !id.is_empty())
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                let advertised = labels(advertised);
                write!(
                    f,
                    "ACP provider '{}' advertises none of the auth methods hrdr may use ({}){} \
                     — sign in with the agent's own login or set its API key, then retry",
                    hrdr_tools::sanitize_display_label(provider),
                    labels(allowed),
                    if advertised.is_empty() {
                        "; it advertised none".to_string()
                    } else {
                        format!("; it advertised: {advertised}")
                    }
                )
            }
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
            | Self::JailRefused(_)
            | Self::AuthMethodUnavailable { .. } => None,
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

/// Map an ACP `authRequired` (`-32000`) JSON-RPC error onto the typed
/// [`AcpError::AuthRequired`] naming the provider and the advertised auth
/// methods, its message saying what to do where hrdr knows; any other error
/// passes through unchanged.
pub(crate) fn acp_auth_required_error(
    spec: &AcpServerSpec,
    auth_methods: &[AcpAuthMethod],
    err: AcpError,
) -> AcpError {
    match err {
        AcpError::Rpc(rpc) if rpc.code == ACP_AUTH_REQUIRED_CODE => AcpError::AuthRequired {
            provider: spec.name.clone(),
            message: rpc.message_with_remedy().into_owned(),
            methods: auth_methods.to_vec(),
        },
        other => other,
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

impl InitializeParams {
    /// The client capabilities as typed values; an absent or malformed value
    /// reads as default capabilities.
    pub fn parsed_client_capabilities(&self) -> ClientCapabilities {
        serde_json::from_value(self.client_capabilities.clone()).unwrap_or_default()
    }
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
    /// Optional vendor `_meta` extension object. hrdr sends
    /// `{"headless": true}`: it is a headless client with no interactive login
    /// to offer, and an agent that does not know the key ignores it.
    #[serde(default, rename = "_meta", skip_serializing_if = "Option::is_none")]
    pub meta: Option<Value>,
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
    /// The advertised `agentCapabilities` as typed values; an absent or
    /// malformed value reads as default capabilities.
    pub fn parsed_agent_capabilities(&self) -> AgentCapabilities {
        serde_json::from_value(self.agent_capabilities.clone()).unwrap_or_default()
    }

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

/// One selectable value of an [`AcpConfigOption`], either a flat option or an
/// entry inside a grouped option's `options` array.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpConfigOptionValue {
    /// Wire value sent as `value` in `session/set_config_option`.
    pub value: String,
    /// Human-readable label; a blank one falls back to [`Self::value`].
    pub name: String,
    /// Optional longer description the agent advertised for the value.
    #[serde(default)]
    pub description: Option<String>,
}

/// One config option advertised by an ACP agent (`configOptions` in
/// `session/new`, `session/load`, `session/resume`, `config_option_update` and
/// `session/set_config_option` replies).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpConfigOption {
    /// Option identifier sent as `configId` in `session/set_config_option`.
    pub id: String,
    /// Human-readable label for the option.
    #[serde(default)]
    pub name: String,
    /// Optional longer description the agent advertised for the option.
    #[serde(default)]
    pub description: Option<String>,
    /// Option category such as `"model"`, `"mode"` or `"thought_level"`.
    #[serde(default)]
    pub category: Option<String>,
    /// Wire type of the option (for example `"select"`).
    #[serde(default, rename = "type")]
    pub kind: Option<String>,
    /// Currently selected `value`, when the agent reports one as a string: a
    /// boolean (ACP's boolean options), a number, an object or `null` reads as
    /// `None` instead of failing the frame.
    #[serde(default, deserialize_with = "lenient_opt_string")]
    pub current_value: Option<String>,
    /// Raw selectable options: either flat `{value, name, description}`
    /// objects or grouped `{group, name, options: [...]}` arrays. Use
    /// [`Self::parsed_values`] to flatten them.
    #[serde(default)]
    pub options: Vec<Value>,
}

/// Read an option's `currentValue` leniently: only a string is a value.
fn lenient_opt_string<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Option::<Value>::deserialize(deserializer)?;
    Ok(match raw {
        Some(Value::String(value)) => Some(value),
        _ => None,
    })
}

/// Read a `configOptions` array leniently: the ACP v1 schema types it as
/// `["array", "null"]` with skip-invalid-items, so `null` or a non-array reads
/// as empty and an element that does not parse as an [`AcpConfigOption`] is
/// skipped instead of failing the whole frame.
pub(super) fn lenient_config_options<'de, D>(
    deserializer: D,
) -> Result<Vec<AcpConfigOption>, D::Error>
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
        .filter_map(|item| serde_json::from_value::<AcpConfigOption>(item).ok())
        .collect())
}

fn push_config_option_values(raw: &Value, out: &mut Vec<AcpConfigOptionValue>) {
    if let Some(grouped) = raw.get("options").and_then(Value::as_array) {
        for item in grouped {
            push_config_option_values(item, out);
        }
        return;
    }
    let Some(obj) = raw.as_object() else {
        return;
    };
    let Some(value) = obj
        .get("value")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return;
    };
    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(value)
        .to_string();
    let description = obj
        .get("description")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|description| !description.is_empty())
        .map(str::to_string);
    out.push(AcpConfigOptionValue {
        value: value.to_string(),
        name,
        description,
    });
}

impl AcpConfigOption {
    /// Flatten [`Self::options`] into selectable values, whether the agent sent
    /// flat `{value, name, description}` entries or grouped
    /// `{group, name, options: [...]}` arrays. Entries with a blank `value` are
    /// skipped, and a blank `name` defaults to `value`.
    pub fn parsed_values(&self) -> Vec<AcpConfigOptionValue> {
        let mut values = Vec::new();
        for raw in &self.options {
            push_config_option_values(raw, &mut values);
        }
        values
    }
}

/// Build a [`SessionModelState`] from an agent's `configOptions` when they
/// advertise a `category: "model"` option.
pub fn config_options_model_state(options: &[AcpConfigOption]) -> Option<SessionModelState> {
    let option = options
        .iter()
        .find(|option| option.category.as_deref() == Some("model"))?;
    Some(SessionModelState {
        current_model_id: option.current_value.clone(),
        available_models: option
            .parsed_values()
            .into_iter()
            .map(|value| AcpModelInfo {
                model_id: value.value,
                name: value.name,
                description: value.description,
            })
            .collect(),
    })
}

/// Build a [`SessionModeState`] from an agent's `configOptions` when they
/// advertise a `category: "mode"` option.
pub fn config_options_mode_state(options: &[AcpConfigOption]) -> Option<SessionModeState> {
    let option = options
        .iter()
        .find(|option| option.category.as_deref() == Some("mode"))?;
    Some(SessionModeState {
        current_mode_id: option.current_value.clone(),
        available_modes: option
            .parsed_values()
            .into_iter()
            .map(|value| AcpModeInfo {
                id: value.value,
                name: value.name,
                description: value.description,
            })
            .collect(),
    })
}

/// The `id` of the first config option in `category` whose id is not blank.
pub fn config_option_id_by_category<'a>(
    options: &'a [AcpConfigOption],
    category: &str,
) -> Option<&'a str> {
    options
        .iter()
        .find(|option| option.category.as_deref() == Some(category) && !option.id.trim().is_empty())
        .map(|option| option.id.trim())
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
    /// The session's `configOptions`; `null` or a non-array reads as empty and
    /// an element that does not parse as an [`AcpConfigOption`] is skipped.
    #[serde(default, deserialize_with = "lenient_config_options")]
    pub config_options: Vec<AcpConfigOption>,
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
    /// The session's `configOptions`; `null` or a non-array reads as empty and
    /// an element that does not parse as an [`AcpConfigOption`] is skipped.
    #[serde(default, deserialize_with = "lenient_config_options")]
    pub config_options: Vec<AcpConfigOption>,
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

/// Parameters for `session/set_config_option`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSetConfigOptionParams {
    /// Session whose config option is being set.
    pub session_id: String,
    /// The config option's `id`.
    pub config_id: String,
    /// The selected value from the option's `options`.
    pub value: String,
}

/// Result of `session/set_config_option`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSetConfigOptionResult {
    /// The session's config options after the change; empty when the agent
    /// omitted them, sent `null`, or sent an array with no parseable option.
    #[serde(default, deserialize_with = "lenient_config_options")]
    pub config_options: Vec<AcpConfigOption>,
}

/// Optional input descriptor an ACP server advertises for a slash command.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpCommandInput {
    /// Placeholder text describing the command's argument, when the agent
    /// supplies one.
    #[serde(default)]
    pub hint: String,
}

/// One slash command advertised by an ACP server via `available_commands_update`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpCommandInfo {
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// Optional input descriptor carrying the command's argument `hint`; absent
    /// or `null` for a command that takes no arguments.
    #[serde(default, deserialize_with = "lenient_command_input")]
    pub input: Option<AcpCommandInput>,
}

/// Read a command's `input` leniently: only a JSON object produces an
/// [`AcpCommandInput`] (a missing `hint` reads as empty), while `null`, a
/// scalar or a non-string `hint` reads as `None` instead of failing the frame.
fn lenient_command_input<'de, D>(deserializer: D) -> Result<Option<AcpCommandInput>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Option::<Value>::deserialize(deserializer)?;
    Ok(raw.and_then(|value| {
        let object = value.as_object()?;
        match object.get("hint") {
            None => Some(AcpCommandInput {
                hint: String::new(),
            }),
            Some(Value::String(hint)) => Some(AcpCommandInput { hint: hint.clone() }),
            Some(_) => None,
        }
    }))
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
