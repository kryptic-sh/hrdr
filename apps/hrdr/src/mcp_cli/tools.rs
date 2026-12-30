//! Tool descriptors, JSON schemas and argument parsing for the MCP session
//! tools. Parsing reuses the model tool registry's `check_arg_keys` and
//! `tool_args` so an unknown or mistyped key is refused with the same
//! actionable message a model tool call gets.

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{
    Value,
    json,
};

use hrdr_tools::mcp::protocol::ToolDescriptor;

/// One MCP tool's static descriptor shape: its name, description and JSON
/// Schema generator.
pub(crate) struct McpToolSpec {
    pub(crate) name: &'static str,
    pub(crate) description: &'static str,
    pub(crate) schema: fn() -> Value,
}

/// The nine session tools in the order `tools/list` advertises them.
pub(crate) const TOOLS: &[McpToolSpec] = &[
    McpToolSpec {
        name: "session_start",
        description: "Start a hrdr coding session in an existing, trusted working directory. Returns its session_id and policy; use session_send, session_wait, session_status, session_report, session_resume and session_close to drive it.",
        schema: schema_start,
    },
    McpToolSpec {
        name: "session_send",
        description: "Send a message to a session. Starts a turn when the session is idle or queues the message behind a running one.",
        schema: schema_send,
    },
    McpToolSpec {
        name: "session_wait",
        description: "Wait for new transcript records from a session, returning a bounded page (about 16 KiB) as soon as an event exists, the turn ends, or the timeout fires. Pass the returned next_cursor as after_cursor to continue.",
        schema: schema_wait,
    },
    McpToolSpec {
        name: "session_status",
        description: "Return a session's current snapshot: status, queued messages, last turn, usage, cost and policy.",
        schema: schema_status,
    },
    McpToolSpec {
        name: "session_report",
        description: "Return a session's report since from_cursor: final assistant text, the turn outcome, usage and cost, and any failed tool or turn error for the calling model to act on.",
        schema: schema_report,
    },
    McpToolSpec {
        name: "session_cancel",
        description: "Cancel a session's running turn, settling open tools, and return the queued user message texts it removed. Special deliveries (peer messages, tool reports, harness notes, orchestrator instructions) stay queued. Idempotent; it does not stop the session, only the turn.",
        schema: schema_cancel,
    },
    McpToolSpec {
        name: "session_list",
        description: "List live and (by default) saved sessions, optionally filtered to one working directory.",
        schema: schema_list,
    },
    McpToolSpec {
        name: "session_resume",
        description: "Resume a saved session from disk in a trusted working directory, re-applying a narrow-only agent profile or read-only narrowing. A session saved read-only stays read-only.",
        schema: schema_resume,
    },
    McpToolSpec {
        name: "session_close",
        description: "Close a live session: cancel a running turn if needed, save its state, release its lock and stop its owner.",
        schema: schema_close,
    },
];

pub(crate) fn spec(name: &str) -> Option<&'static McpToolSpec> {
    TOOLS.iter().find(|tool| tool.name == name)
}

pub(crate) fn descriptors() -> Vec<ToolDescriptor> {
    TOOLS
        .iter()
        .map(|tool| ToolDescriptor {
            name: tool.name.to_string(),
            description: tool.description.to_string(),
            input_schema: (tool.schema)(),
        })
        .collect()
}

pub(crate) fn names() -> String {
    TOOLS
        .iter()
        .map(|tool| tool.name)
        .collect::<Vec<_>>()
        .join(", ")
}

/// Validate `raw` against the tool's advertised schema and deserialize it with
/// the path-reporting `tool_args` helper.
pub(crate) fn parse_args<T: DeserializeOwned>(name: &str, raw: &Value) -> Result<T, String> {
    let tool = spec(name).ok_or_else(|| format!("unknown tool {name:?}"))?;
    let schema = (tool.schema)();
    let schema_tool = SchemaTool {
        name: tool.name,
        schema,
    };
    hrdr_tools::check_arg_keys(&schema_tool, &schema_tool.schema, raw)
        .map_err(|error| format!("{error:#}"))?;
    hrdr_tools::tool_args::<T>(name, raw.clone()).map_err(|error| format!("{error:#}"))
}

/// The name and JSON Schema of one MCP tool, just enough to reuse the model
/// registry's argument-key validation without building a model tool.
struct SchemaTool {
    name: &'static str,
    schema: Value,
}

impl hrdr_tools::Tool for SchemaTool {
    fn name(&self) -> &'static str {
        self.name
    }

    fn description(&self) -> &'static str {
        ""
    }

    fn parameters(&self) -> Value {
        self.schema.clone()
    }

    fn execute<'life0, 'life1, 'async_trait>(
        &'life0 self,
        _args: Value,
        _ctx: &'life1 hrdr_tools::ToolContext,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = anyhow::Result<String>> + Send + 'async_trait>,
    >
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async { Err(anyhow::anyhow!("schema-only tool has no executor")) })
    }
}

fn object(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false,
    })
}

fn schema_start() -> Value {
    object(
        json!({
            "cwd": {
                "type": "string",
                "description": "Absolute path of the existing working directory; must be a trusted directory."
            },
            "name": {
                "type": "string",
                "description": "Optional display name for the session."
            },
            "model": {
                "type": "string",
                "description": "Optional model configured in hrdr, as `provider://model` or a bare model id on the launch provider."
            },
            "read_only": {
                "type": "boolean",
                "description": "Narrow the session to read-only (it cannot write files). Omit or false keeps the configured posture."
            },
            "agent": {
                "type": "string",
                "description": "Optional narrow-only agent profile name; allowed only for a trusted working directory."
            }
        }),
        &["cwd"],
    )
}

fn schema_send() -> Value {
    object(
        json!({
            "session_id": { "type": "string", "description": "Session id from session_start, session_list or session_resume." },
            "text": { "type": "string", "description": "Message text to deliver to the session's main agent." }
        }),
        &["session_id", "text"],
    )
}

fn schema_wait() -> Value {
    object(
        json!({
            "session_id": { "type": "string", "description": "Session id to watch." },
            "after_cursor": {
                "type": "integer",
                "minimum": 0,
                "description": "Only return events after this host event cursor. Defaults to the session's current event head."
            },
            "timeout_ms": {
                "type": "integer",
                "minimum": 0,
                "description": "Maximum time to wait, in milliseconds. Default 20000; capped at 30000."
            }
        }),
        &["session_id"],
    )
}

fn schema_status() -> Value {
    object(
        json!({
            "session_id": { "type": "string", "description": "Session id to inspect." }
        }),
        &["session_id"],
    )
}

fn schema_report() -> Value {
    object(
        json!({
            "session_id": { "type": "string", "description": "Session id to report on." },
            "from_cursor": {
                "type": "integer",
                "minimum": 0,
                "description": "Return only text, turn outcomes and errors after this host event cursor. Defaults to 0."
            }
        }),
        &["session_id"],
    )
}

fn schema_cancel() -> Value {
    object(
        json!({
            "session_id": { "type": "string", "description": "Session id whose running turn to cancel." }
        }),
        &["session_id"],
    )
}

fn schema_list() -> Value {
    object(
        json!({
            "cwd": {
                "type": "string",
                "description": "Optional working directory path to filter by."
            },
            "include_saved": {
                "type": "boolean",
                "description": "Include sessions saved on disk but not live in this server. Default true."
            }
        }),
        &[],
    )
}

fn schema_resume() -> Value {
    object(
        json!({
            "session_id": { "type": "string", "description": "Saved session id to resume." },
            "cwd": { "type": "string", "description": "Absolute path of the session's trusted working directory." },
            "model": {
                "type": "string",
                "description": "Optional model configured in hrdr, as `provider://model` or a bare model id on the launch provider."
            },
            "read_only": {
                "type": "boolean",
                "description": "Adds read-only narrowing when true; false never lifts a saved read-only posture."
            },
            "agent": {
                "type": "string",
                "description": "Optional narrow-only agent profile name; allowed only for a trusted working directory."
            }
        }),
        &["session_id", "cwd"],
    )
}

fn schema_close() -> Value {
    object(
        json!({
            "session_id": { "type": "string", "description": "Session id to close." }
        }),
        &["session_id"],
    )
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StartArgs {
    pub(crate) cwd: String,
    #[serde(default)]
    pub(crate) name: Option<String>,
    #[serde(default)]
    pub(crate) model: Option<String>,
    #[serde(default)]
    pub(crate) read_only: Option<bool>,
    #[serde(default)]
    pub(crate) agent: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SendArgs {
    pub(crate) session_id: String,
    pub(crate) text: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WaitArgs {
    pub(crate) session_id: String,
    #[serde(default)]
    pub(crate) after_cursor: Option<u64>,
    #[serde(default)]
    pub(crate) timeout_ms: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StatusArgs {
    pub(crate) session_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReportArgs {
    pub(crate) session_id: String,
    #[serde(default)]
    pub(crate) from_cursor: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CancelArgs {
    pub(crate) session_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ListArgs {
    #[serde(default)]
    pub(crate) cwd: Option<String>,
    #[serde(default)]
    pub(crate) include_saved: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ResumeArgs {
    pub(crate) session_id: String,
    pub(crate) cwd: String,
    #[serde(default)]
    pub(crate) model: Option<String>,
    #[serde(default)]
    pub(crate) read_only: Option<bool>,
    #[serde(default)]
    pub(crate) agent: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CloseArgs {
    pub(crate) session_id: String,
}
