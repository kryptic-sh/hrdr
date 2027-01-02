use std::sync::Arc;

use anyhow::{
    Result,
    anyhow,
};
use async_trait::async_trait;
use serde_json::{
    Value,
    json,
};

use crate::{
    Tool,
    ToolContext,
    truncate,
    truncate_inline,
};

use super::McpClient;

/// What an [`McpTool`] does when the model calls it.
pub(crate) enum McpOp {
    /// `tools/call` with this server-side tool name.
    Tool(String),
    ListResources,
    ReadResource,
    ListPrompts,
    GetPrompt,
}

/// Width of the first-argument preview in a detached MCP call's label,
/// matching the shell command preview's width.
const BACKGROUND_LABEL_ARG_CHARS: usize = 60;

/// The label a detached MCP call carries: `<exposed name>: <first argument>`.
/// The preview is the call's first non-empty string argument (a tool's own
/// field, or `uri`/`name` for a resource/prompt op), with newlines read as
/// spaces. A call with no string argument falls back to the tool's name.
fn mcp_background_label(exposed_name: &str, op: &McpOp, args: &Value) -> String {
    let preview = args
        .as_object()
        .and_then(|args| args.values().find_map(Value::as_str))
        .map(str::trim)
        .filter(|preview| !preview.is_empty())
        .map(|preview| truncate_inline(preview, BACKGROUND_LABEL_ARG_CHARS));
    let detail = preview.unwrap_or_else(|| match op {
        McpOp::Tool(name) => name.clone(),
        McpOp::ListResources | McpOp::ReadResource | McpOp::ListPrompts | McpOp::GetPrompt => {
            exposed_name.to_string()
        }
    });
    format!("{exposed_name}: {detail}")
}

/// One MCP capability, exposed to the model as a native [`Tool`] — either a
/// server tool or a resource/prompt list/read/get operation.
pub(crate) struct McpTool {
    pub(crate) client: Arc<McpClient>,
    pub(crate) exposed_name: &'static str,
    pub(crate) description: &'static str,
    pub(crate) schema: Value,
    pub(crate) op: McpOp,
    pub(crate) read_only: bool,
}

#[async_trait]
impl Tool for McpTool {
    /// Already wrapped by `execute`: a third-party server's response is untrusted
    /// by construction, whatever mode the agent runs in.
    fn wraps_own_output(&self) -> bool {
        true
    }

    fn name(&self) -> &'static str {
        self.exposed_name
    }
    fn description(&self) -> &'static str {
        self.description
    }
    fn parameters(&self) -> Value {
        self.schema.clone()
    }
    /// The schema is the server's, and so is the call on what it accepts.
    fn checks_arg_keys(&self) -> bool {
        false
    }
    fn read_only(&self) -> bool {
        self.read_only
    }
    /// An MCP call is remote and can take a while, so an interrupted turn parks
    /// it in the background instead of killing it.
    fn detachable(&self) -> bool {
        true
    }
    fn background_label(&self, args: &Value, _unix_style_paths: bool) -> String {
        mcp_background_label(self.exposed_name, &self.op, args)
    }
    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<String> {
        let out = match &self.op {
            McpOp::Tool(name) => self.client.call_tool(name, args).await?,
            McpOp::ListResources => self.client.list_resources().await?,
            McpOp::ReadResource => {
                let uri = args
                    .get("uri")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow!("read_resource needs a `uri` argument"))?;
                self.client.read_resource(uri).await?
            }
            McpOp::ListPrompts => self.client.list_prompts().await?,
            McpOp::GetPrompt => {
                let name = args
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow!("get_prompt needs a `name` argument"))?;
                let arguments = args.get("arguments").cloned().unwrap_or_else(|| json!({}));
                self.client.get_prompt(name, arguments).await?
            }
        };
        // A third-party MCP server's output is external, untrusted data — wrap
        // it so injected "instructions" can't be mistaken for the harness's own.
        Ok(crate::wrap_untrusted(
            &format!("mcp tool {}", self.exposed_name),
            &truncate(&out, ctx.max_output),
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicU64;

    use super::*;
    use crate::mcp::{
        HttpTransport,
        Transport,
    };

    fn tool(exposed_name: &'static str, op: McpOp) -> McpTool {
        McpTool {
            client: Arc::new(McpClient {
                closed: Default::default(),
                server: "test".to_string(),
                secrets: Vec::new(),
                next_id: AtomicU64::new(1),
                transport: Transport::Http(HttpTransport {
                    http: hrdr_llm::client_builder().build().expect("client"),
                    url: "http://127.0.0.1:1/mcp".to_string(),
                    headers: reqwest::header::HeaderMap::new(),
                    session: std::sync::Mutex::new(None),
                }),
            }),
            exposed_name,
            description: "test tool",
            schema: json!({}),
            op,
            read_only: false,
        }
    }

    /// The server's schema decides what it accepts: a key hrdr has never
    /// heard of goes to the server rather than being refused here.
    #[tokio::test]
    async fn mcp_tool_arguments_are_not_checked_against_its_schema() {
        let mut t = tool("github_search", McpOp::Tool("search".into()));
        t.schema = json!({"type": "object", "properties": {"query": {"type": "string"}}});
        let mut registry = crate::ToolRegistry::new();
        registry.register(Arc::new(t));
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        let err = registry
            .execute(
                "github_search",
                json!({"query": "crash", "server_only_flag": true}),
                &ctx,
            )
            .await
            .unwrap_err();
        let shown = format!("{err:#}");
        assert!(
            !shown.contains("unknown key"),
            "the call reached the (unreachable) server: {shown}"
        );
    }

    #[test]
    fn detachable_is_true_for_mcp_calls() {
        assert!(tool("github_create_issue", McpOp::Tool("create_issue".into())).detachable());
    }

    #[test]
    fn background_label_previews_the_first_string_argument() {
        let t = tool("github_search", McpOp::Tool("search".into()));
        assert_eq!(
            t.background_label(&json!({"query": "  crash on start  "}), false),
            "github_search: crash on start"
        );

        let read = tool("fs_read_resource", McpOp::ReadResource);
        assert_eq!(
            read.background_label(&json!({"uri": "file:///notes.md"}), false),
            "fs_read_resource: file:///notes.md"
        );
    }

    #[test]
    fn background_label_falls_back_to_the_tool_name() {
        let t = tool("github_create_issue", McpOp::Tool("create_issue".into()));
        assert_eq!(
            t.background_label(&json!({}), false),
            "github_create_issue: create_issue"
        );

        let list = tool("fs_list_resources", McpOp::ListResources);
        assert_eq!(
            list.background_label(&json!({"cursor": 7}), false),
            "fs_list_resources: fs_list_resources",
            "a non-string argument is not a preview"
        );
    }

    #[test]
    fn background_label_truncates_a_long_argument_to_one_line() {
        let t = tool("github_search", McpOp::Tool("search".into()));
        let long = format!("{}\nsecond line", "q".repeat(80));
        assert_eq!(
            t.background_label(&json!({"query": long}), false),
            format!("github_search: {}…", "q".repeat(60))
        );
    }
}
