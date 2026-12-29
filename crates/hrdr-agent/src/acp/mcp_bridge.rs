//! In-process loopback HTTP MCP bridge for exposing `hrdr`-specific session and
//! sub-agent orchestration tools to an ACP agent, plus forwarding helpers for
//! user-configured `[[mcp]]` servers.

use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;

use hrdr_tools::mcp::protocol::{
    CallToolParams,
    CallToolResult,
    Content,
    InitializeResult,
    JSONRPC_INVALID_PARAMS,
    JSONRPC_INVALID_REQUEST,
    JSONRPC_METHOD_NOT_FOUND,
    JSONRPC_PARSE_ERROR,
    METHOD_INITIALIZE,
    METHOD_PING,
    METHOD_TOOLS_CALL,
    METHOD_TOOLS_LIST,
    ServerInfo,
    ToolDescriptor,
    constant_time_eq,
    generate_bearer_token,
    jsonrpc_error,
    jsonrpc_result,
};
use hrdr_tools::{
    Tool,
    ToolContext,
    ToolRegistry,
};
use serde_json::{
    Value,
    json,
};
use tokio::io::{
    AsyncReadExt,
    AsyncWriteExt,
};
use tokio::net::{
    TcpListener,
    TcpStream,
};
use tokio::task::{
    JoinHandle,
    JoinSet,
};

use crate::McpServerConfig;
use crate::servers::Servers;

/// Allowlisted `hrdr` orchestration tools bridged to ACP servers over loopback
/// HTTP MCP. Built-in file/shell/search tools stay excluded so the ACP server's
/// own native tools are not duplicated.
pub(crate) const BRIDGED_HRDR_TOOLS: &[&str] = &[
    "session_list",
    "session_message",
    "session_rename",
    "agent",
    "agent_cancel",
    "agent_peer_access",
    "agent_release",
];

/// Environment variable carrying the loopback bridge URL to the
/// `hrdr __acp-mcp-proxy` stdio MCP fallback.
pub const ACP_BRIDGE_URL_ENV: &str = "HRDR_ACP_BRIDGE_URL";

/// Environment variable carrying the per-session bearer token to the
/// `hrdr __acp-mcp-proxy` stdio MCP fallback.
pub const ACP_BRIDGE_TOKEN_ENV: &str = "HRDR_ACP_BRIDGE_TOKEN";

const MCP_PROTOCOL_VERSION: &str = "2024-11-05";
const MCP_BRIDGE_HEADER_MAX_BYTES: usize = 16 * 1024;
const MCP_BRIDGE_BODY_MAX_BYTES: usize = 4 * 1024 * 1024;

struct BridgeState {
    token: String,
    tools: HashMap<&'static str, Arc<dyn Tool>>,
    tool_order: Vec<&'static str>,
    ctx: ToolContext,
    /// The offering agent's: no tool runs once it is retired.
    servers: Servers,
}

/// Live in-process loopback HTTP MCP server exposing allowlisted `hrdr` tools
/// to a single [`super::session::AcpSession`]. Aborts its accept loop, and the
/// requests in progress with it, on drop.
pub(crate) struct AcpMcpBridge {
    addr: SocketAddr,
    token: String,
    tool_names: Vec<&'static str>,
    accept_task: JoinHandle<()>,
}

impl AcpMcpBridge {
    /// Start a loopback HTTP MCP bridge for any [`BRIDGED_HRDR_TOOLS`] present
    /// in `tools`. Returns `Ok(None)` when none of those tools are registered.
    pub(crate) async fn start(
        tools: &ToolRegistry,
        ctx: ToolContext,
        servers: Servers,
    ) -> io::Result<Option<Self>> {
        let mut bridged = HashMap::new();
        let mut tool_names = Vec::new();
        for &name in BRIDGED_HRDR_TOOLS {
            if let Some(tool) = tools.get(name) {
                bridged.insert(name, Arc::clone(tool));
                tool_names.push(name);
            }
        }
        if tool_names.is_empty() {
            return Ok(None);
        }

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let token = generate_bearer_token();
        let state = Arc::new(BridgeState {
            token: token.clone(),
            tools: bridged,
            tool_order: tool_names.clone(),
            ctx,
            servers,
        });
        let accept_task = tokio::spawn(accept_loop(listener, state));

        Ok(Some(Self {
            addr,
            token,
            tool_names,
            accept_task,
        }))
    }

    /// Stops the listener when aborted, for a stop that cannot reach the
    /// bridge itself.
    pub(crate) fn accept_handle(&self) -> tokio::task::AbortHandle {
        self.accept_task.abort_handle()
    }

    /// ACP `mcpServers` entry pointing the server at this bridge with its
    /// per-session bearer token.
    pub(crate) fn acp_server_entry(&self) -> Value {
        json!({
            "type": "http",
            "name": "hrdr",
            "url": format!("http://{}/mcp", self.addr),
            "headers": [
                {
                    "name": "Authorization",
                    "value": format!("Bearer {}", self.token),
                }
            ],
        })
    }

    /// ACP stdio `mcpServers` entry running `hrdr_program __acp-mcp-proxy`,
    /// which forwards newline-delimited MCP frames to this bridge over HTTP.
    /// Used when the ACP server does not advertise `mcpCapabilities.http`.
    pub(crate) fn acp_stdio_server_entry(&self, hrdr_program: &Path) -> Value {
        json!({
            "name": "hrdr",
            "command": hrdr_program.to_string_lossy(),
            "args": ["__acp-mcp-proxy"],
            "env": [
                {
                    "name": ACP_BRIDGE_URL_ENV,
                    "value": format!("http://{}/mcp", self.addr),
                },
                {
                    "name": ACP_BRIDGE_TOKEN_ENV,
                    "value": self.token,
                },
            ],
        })
    }

    /// Names of the bridged `hrdr` tools served by this bridge.
    pub(crate) fn tool_names(&self) -> &[&'static str] {
        &self.tool_names
    }

    /// Concise system-prompt addendum describing the bridged `hrdr` MCP tools.
    pub(crate) fn system_prompt_append_hint(&self) -> String {
        let list = self.tool_names().join(", ");
        format!(
            "You have access to hrdr's local session and sub-agent orchestration tools via the `hrdr` MCP server: {list}. Use these tools when coordinating across hrdr sessions or delegating and coordinating hrdr sub-agents."
        )
    }
}

impl Drop for AcpMcpBridge {
    fn drop(&mut self) {
        self.accept_task.abort();
    }
}

/// Convert user-configured `[[mcp]]` entries into ACP `mcpServers` wire
/// objects, filtering out disabled entries and remote transports the ACP
/// server did not advertise support for.
pub(crate) fn forward_user_mcp_servers(
    servers: &[McpServerConfig],
    supports_http: bool,
    supports_sse: bool,
) -> Vec<Value> {
    let mut out = Vec::new();
    for server in servers {
        if server.disabled || server.name.trim().is_empty() {
            continue;
        }
        if let Some(url) = server.url.as_deref() {
            match server.transport.as_deref() {
                Some("sse") => {
                    if supports_sse {
                        out.push(json!({
                            "type": "sse",
                            "name": server.name,
                            "url": url,
                            "headers": sorted_kv_list(&server.headers),
                        }));
                    }
                }
                None | Some("http") => {
                    if supports_http {
                        out.push(json!({
                            "type": "http",
                            "name": server.name,
                            "url": url,
                            "headers": sorted_kv_list(&server.headers),
                        }));
                    }
                }
                Some(_) => {}
            }
        } else if let Some(command) = server.command.as_deref() {
            out.push(json!({
                "name": server.name,
                "command": command,
                "args": server.args,
                "env": sorted_kv_list(&server.env),
            }));
        }
    }
    out
}

fn sorted_kv_list(map: &HashMap<String, String>) -> Vec<Value> {
    let mut pairs: Vec<(&String, &String)> = map.iter().collect();
    pairs.sort_by_key(|(k, _)| *k);
    pairs
        .into_iter()
        .map(|(name, value)| json!({ "name": name, "value": value }))
        .collect()
}

fn is_authorized(header_value: Option<&str>, expected_token: &str) -> bool {
    let Some(value) = header_value else {
        return false;
    };
    let Some((scheme, provided)) = value.trim().split_once(' ') else {
        return false;
    };
    scheme.eq_ignore_ascii_case("bearer")
        && constant_time_eq(provided.trim().as_bytes(), expected_token.as_bytes())
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

async fn accept_loop(listener: TcpListener, state: Arc<BridgeState>) {
    // Owned here, so aborting this task ends the requests in progress too.
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let Ok((stream, _peer)) = accepted else {
                    continue;
                };
                let state = Arc::clone(&state);
                connections.spawn(async move {
                    let _ = handle_connection(stream, state).await;
                });
            }
            Some(_) = connections.join_next() => {}
        }
    }
}

async fn handle_connection(mut stream: TcpStream, state: Arc<BridgeState>) -> io::Result<()> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = find_header_end(&buf) {
            if pos + 4 > MCP_BRIDGE_HEADER_MAX_BYTES {
                send_empty_response(&mut stream, 431, "Request Header Fields Too Large").await?;
                return Ok(());
            }
            break pos;
        }
        if buf.len() > MCP_BRIDGE_HEADER_MAX_BYTES {
            send_empty_response(&mut stream, 431, "Request Header Fields Too Large").await?;
            return Ok(());
        }
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&chunk[..n]);
    };

    let Ok(header_text) = std::str::from_utf8(&buf[..header_end]) else {
        send_empty_response(&mut stream, 400, "Bad Request").await?;
        return Ok(());
    };

    let mut lines = header_text.split("\r\n");
    let Some(request_line) = lines.next() else {
        send_empty_response(&mut stream, 400, "Bad Request").await?;
        return Ok(());
    };
    let mut req_parts = request_line.split_whitespace();
    let (Some(method), Some(raw_target), Some(_version)) =
        (req_parts.next(), req_parts.next(), req_parts.next())
    else {
        send_empty_response(&mut stream, 400, "Bad Request").await?;
        return Ok(());
    };

    let path = raw_target.split('?').next().unwrap_or(raw_target);
    if path != "/mcp" {
        send_empty_response(&mut stream, 404, "Not Found").await?;
        return Ok(());
    }
    if method != "POST" {
        send_empty_response(&mut stream, 405, "Method Not Allowed").await?;
        return Ok(());
    }

    let mut authorization: Option<&str> = None;
    let mut content_length: Option<usize> = None;
    let mut has_transfer_encoding = false;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim();
            let value = value.trim();
            if name.eq_ignore_ascii_case("authorization") {
                authorization = Some(value);
            } else if name.eq_ignore_ascii_case("transfer-encoding") {
                has_transfer_encoding = true;
            } else if name.eq_ignore_ascii_case("content-length") {
                let Ok(len) = value.parse::<usize>() else {
                    send_empty_response(&mut stream, 400, "Bad Request").await?;
                    return Ok(());
                };
                if let Some(prev) = content_length
                    && prev != len
                {
                    send_empty_response(&mut stream, 400, "Bad Request").await?;
                    return Ok(());
                }
                content_length = Some(len);
            }
        }
    }

    if !is_authorized(authorization, &state.token) {
        send_empty_response(&mut stream, 401, "Unauthorized").await?;
        return Ok(());
    }

    if has_transfer_encoding {
        send_empty_response(&mut stream, 501, "Not Implemented").await?;
        return Ok(());
    }

    let Some(content_len) = content_length else {
        send_empty_response(&mut stream, 411, "Length Required").await?;
        return Ok(());
    };
    if content_len > MCP_BRIDGE_BODY_MAX_BYTES {
        send_empty_response(&mut stream, 413, "Payload Too Large").await?;
        return Ok(());
    }

    let body_start = header_end + 4;
    let mut body = buf[body_start..].to_vec();
    if body.len() > content_len {
        body.truncate(content_len);
    }
    while body.len() < content_len {
        let remaining = content_len - body.len();
        let to_read = remaining.min(chunk.len());
        let n = stream.read(&mut chunk[..to_read]).await?;
        if n == 0 {
            send_empty_response(&mut stream, 400, "Bad Request").await?;
            return Ok(());
        }
        body.extend_from_slice(&chunk[..n]);
    }

    let req: Value = match serde_json::from_slice(&body) {
        Ok(val) => val,
        Err(err) => {
            let reply = jsonrpc_error(
                Value::Null,
                JSONRPC_PARSE_ERROR,
                &format!("parse error: {err}"),
            );
            send_json_response(&mut stream, 400, "Bad Request", &reply).await?;
            return Ok(());
        }
    };

    let id = req.get("id").filter(|v| !v.is_null()).cloned();
    let rpc_method = req.get("method").and_then(Value::as_str);

    let Some(id) = id else {
        // JSON-RPC notifications (including `notifications/initialized`) return 202 with empty body.
        send_empty_response(&mut stream, 202, "Accepted").await?;
        return Ok(());
    };

    let reply = match rpc_method {
        Some(METHOD_INITIALIZE) => {
            let result = serde_json::to_value(InitializeResult {
                protocol_version: MCP_PROTOCOL_VERSION.to_string(),
                capabilities: json!({ "tools": {} }),
                server_info: ServerInfo {
                    name: "hrdr".to_string(),
                    version: env!("CARGO_PKG_VERSION").to_string(),
                },
            })
            .map_err(io::Error::other)?;
            jsonrpc_result(id, result)
        }
        Some(METHOD_PING) => jsonrpc_result(id, json!({})),
        Some(METHOD_TOOLS_LIST) => {
            let tools: Vec<ToolDescriptor> = state
                .tool_order
                .iter()
                .filter_map(|name| state.tools.get(name))
                .map(|tool| ToolDescriptor {
                    name: tool.name().to_string(),
                    description: tool.description().to_string(),
                    input_schema: tool.parameters(),
                })
                .collect();
            let tools = serde_json::to_value(tools).map_err(io::Error::other)?;
            jsonrpc_result(id, json!({ "tools": tools }))
        }
        Some(METHOD_TOOLS_CALL) => {
            let params = req.get("params").cloned().unwrap_or(Value::Null);
            let Ok(call) = serde_json::from_value::<CallToolParams>(params) else {
                let err_reply = jsonrpc_error(id, JSONRPC_INVALID_PARAMS, "missing params.name");
                send_json_response(&mut stream, 200, "OK", &err_reply).await?;
                return Ok(());
            };
            let Some(tool) = state.tools.get(call.name.as_str()).cloned() else {
                let err_reply = jsonrpc_error(
                    id,
                    JSONRPC_INVALID_PARAMS,
                    &format!("unknown tool: {}", call.name),
                );
                send_json_response(&mut stream, 200, "OK", &err_reply).await?;
                return Ok(());
            };
            let args = call.arguments;
            // A retired agent's tools run no more, and its caller gets nothing.
            if state.servers.is_retired() {
                return Ok(());
            }
            // Checked against the schema `tools/list` advertised: plain
            // `parameters()`, with no `timeout_secs`, since no deadline is
            // applied here.
            let result = match hrdr_tools::check_arg_keys(tool.as_ref(), &tool.parameters(), &args)
            {
                Ok(()) => tool.execute(args, &state.ctx).await,
                Err(err) => Err(err),
            };
            let call_result = match result {
                Ok(text) => CallToolResult {
                    content: vec![Content::Text { text }],
                    is_error: false,
                },
                Err(err) => CallToolResult {
                    content: vec![Content::Text {
                        text: err.to_string(),
                    }],
                    is_error: true,
                },
            };
            let call_result = serde_json::to_value(call_result).map_err(io::Error::other)?;
            jsonrpc_result(id, call_result)
        }
        Some(other) => jsonrpc_error(
            id,
            JSONRPC_METHOD_NOT_FOUND,
            &format!("method not found: {other}"),
        ),
        None => jsonrpc_error(id, JSONRPC_INVALID_REQUEST, "missing method"),
    };

    send_json_response(&mut stream, 200, "OK", &reply).await
}

async fn send_empty_response(stream: &mut TcpStream, status: u16, reason: &str) -> io::Result<()> {
    let head =
        format!("HTTP/1.1 {status} {reason}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    stream.write_all(head.as_bytes()).await?;
    stream.flush().await
}

async fn send_json_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    body: &Value,
) -> io::Result<()> {
    let bytes =
        serde_json::to_vec(body).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        bytes.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(&bytes).await?;
    stream.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;

    /// Dropping the bridge closes its listener.
    #[tokio::test]
    async fn a_dropped_bridge_stops_listening() {
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(FakeTool {
            name: "session_list",
            description: "lists",
            response: "none",
        }));
        let bridge = AcpMcpBridge::start(
            &tools,
            ToolContext::new(std::path::PathBuf::from(".")),
            Default::default(),
        )
        .await
        .unwrap()
        .expect("a bridged tool is registered");
        let addr = bridge.addr;
        TcpStream::connect(addr).await.expect("it listens");

        drop(bridge);

        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            while TcpStream::connect(addr).await.is_ok() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the listener is closed");
    }

    struct FakeTool {
        name: &'static str,
        description: &'static str,
        response: &'static str,
    }

    #[async_trait]
    impl Tool for FakeTool {
        fn name(&self) -> &'static str {
            self.name
        }

        fn description(&self) -> &'static str {
            self.description
        }

        fn parameters(&self) -> Value {
            json!({
                "type": "object",
                "properties": {
                    "filter": { "type": "string" }
                }
            })
        }

        async fn execute(&self, args: Value, _ctx: &ToolContext) -> anyhow::Result<String> {
            let filter = args.get("filter").and_then(Value::as_str).unwrap_or("none");
            Ok(format!("{}:{filter}", self.response))
        }
    }

    /// Says when it starts, then waits to be let finish.
    #[derive(Default)]
    struct HeldTool {
        started: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
        finished: Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait]
    impl Tool for HeldTool {
        fn name(&self) -> &'static str {
            "session_list"
        }

        fn description(&self) -> &'static str {
            "held"
        }

        fn parameters(&self) -> Value {
            json!({ "type": "object", "properties": {} })
        }

        async fn execute(&self, _args: Value, _ctx: &ToolContext) -> anyhow::Result<String> {
            self.started.notify_one();
            self.release.notified().await;
            self.finished
                .store(true, std::sync::atomic::Ordering::SeqCst);
            Ok("done".to_string())
        }
    }

    /// Bounds a wait that only a failure reaches.
    const HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(30);

    /// A bridge offering `tool`, and a `tools/call` request for it.
    async fn held_bridge(tool: HeldTool, servers: Servers) -> (AcpMcpBridge, String) {
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(tool));
        let bridge = AcpMcpBridge::start(&tools, ToolContext::new("."), servers)
            .await
            .unwrap()
            .expect("a bridged tool is registered");
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "session_list", "arguments": {} },
        })
        .to_string();
        let request = format!(
            "POST /mcp HTTP/1.1\r\nAuthorization: Bearer {}\r\nContent-Length: {}\r\n\r\n{body}",
            bridge.token,
            body.len()
        );
        (bridge, request)
    }

    /// All the bridge sends before it closes the connection.
    async fn reply(mut stream: TcpStream) -> Vec<u8> {
        let mut reply = Vec::new();
        // A connection dropped with unread bytes is reset rather than closed.
        let _ = tokio::time::timeout(HANG_GUARD, stream.read_to_end(&mut reply))
            .await
            .expect("the connection stays open");
        reply
    }

    /// The retirement ends a tool already running for a request.
    #[tokio::test]
    async fn a_request_running_at_the_retirement_gets_no_result() {
        let tool = HeldTool::default();
        let (started, release, finished) = (
            tool.started.clone(),
            tool.release.clone(),
            tool.finished.clone(),
        );
        let servers = Servers::default();
        let (bridge, request) = held_bridge(tool, servers.clone()).await;
        let mut stream = TcpStream::connect(bridge.addr).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        tokio::time::timeout(HANG_GUARD, started.notified())
            .await
            .expect("the tool runs");
        servers.hold_bridge(bridge.accept_handle());

        servers.shut_down();

        release.notify_one();
        assert_eq!(String::from_utf8_lossy(&reply(stream).await), "");
        assert!(!finished.load(std::sync::atomic::Ordering::SeqCst));
    }

    /// A request still arriving as the agent is retired runs no tool.
    #[tokio::test]
    async fn a_request_that_arrives_after_the_retirement_runs_no_tool() {
        let tool = HeldTool::default();
        let started = tool.started.clone();
        // Would let a tool that ran finish.
        tool.release.notify_one();
        let servers = Servers::default();
        let (bridge, request) = held_bridge(tool, servers.clone()).await;
        let mut stream = TcpStream::connect(bridge.addr).await.unwrap();
        let (head, rest) = request.split_at(request.len() - 1);
        stream.write_all(head.as_bytes()).await.unwrap();

        servers.shut_down();

        stream.write_all(rest.as_bytes()).await.unwrap();
        assert_eq!(String::from_utf8_lossy(&reply(stream).await), "");
        let ran = tokio::time::timeout(std::time::Duration::ZERO, started.notified()).await;
        assert!(ran.is_err(), "the tool ran");
    }

    fn http_client() -> reqwest::Client {
        reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build reqwest client")
    }

    #[tokio::test]
    async fn mcp_bridge_rejects_missing_or_wrong_bearer_token() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(FakeTool {
            name: "session_list",
            description: "List sessions",
            response: "sessions",
        }));

        let bridge =
            AcpMcpBridge::start(&registry, ToolContext::new(dir.path()), Default::default())
                .await
                .expect("start bridge")
                .expect("bridge created");
        let entry = bridge.acp_server_entry();
        let url = entry["url"].as_str().expect("bridge url").to_string();
        let client = http_client();

        let missing = client
            .post(&url)
            .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }))
            .send()
            .await
            .expect("missing auth request");
        assert_eq!(missing.status().as_u16(), 401);

        let wrong = client
            .post(&url)
            .header("Authorization", "Bearer deadbeef")
            .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }))
            .send()
            .await
            .expect("wrong auth request");
        assert_eq!(wrong.status().as_u16(), 401);

        let wrong_path = client
            .post(url.replace("/mcp", "/other"))
            .header("Authorization", format!("Bearer {}", bridge.token))
            .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }))
            .send()
            .await
            .expect("wrong path request");
        assert_eq!(wrong_path.status().as_u16(), 404);

        let wrong_method = client
            .get(&url)
            .header("Authorization", format!("Bearer {}", bridge.token))
            .send()
            .await
            .expect("wrong method request");
        assert_eq!(wrong_method.status().as_u16(), 405);
    }

    #[tokio::test]
    async fn mcp_bridge_lists_only_bridged_hrdr_tools_and_executes_tool_call() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(FakeTool {
            name: "session_list",
            description: "List active hrdr sessions",
            response: "listed",
        }));
        registry.register(Arc::new(FakeTool {
            name: "read",
            description: "Read a file",
            response: "secret",
        }));

        let bridge =
            AcpMcpBridge::start(&registry, ToolContext::new(dir.path()), Default::default())
                .await
                .expect("start bridge")
                .expect("bridge created");
        assert_eq!(bridge.tool_names(), &["session_list"]);

        let entry = bridge.acp_server_entry();
        let url = entry["url"].as_str().expect("bridge url").to_string();
        let auth = entry["headers"][0]["value"]
            .as_str()
            .expect("auth header value")
            .to_string();
        let client = http_client();

        // 1. initialize
        let init_resp = client
            .post(&url)
            .header("Authorization", &auth)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {}
            }))
            .send()
            .await
            .expect("initialize request");
        assert_eq!(init_resp.status().as_u16(), 200);
        let init_json: Value = init_resp.json().await.expect("initialize json");
        assert_eq!(init_json["result"]["protocolVersion"], "2024-11-05");
        assert_eq!(init_json["result"]["serverInfo"]["name"], "hrdr");

        // 2. notifications/initialized -> 202 Accepted
        let notif_resp = client
            .post(&url)
            .header("Authorization", &auth)
            .json(&json!({
                "jsonrpc": "2.0",
                "method": "notifications/initialized"
            }))
            .send()
            .await
            .expect("notification request");
        assert_eq!(notif_resp.status().as_u16(), 202);
        assert!(notif_resp.text().await.expect("empty body").is_empty());

        // 3. tools/list -> only `session_list`, never `read`
        let list_resp = client
            .post(&url)
            .header("Authorization", &auth)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/list"
            }))
            .send()
            .await
            .expect("tools/list request");
        assert_eq!(list_resp.status().as_u16(), 200);
        let list_json: Value = list_resp.json().await.expect("tools/list json");
        let tools = list_json["result"]["tools"]
            .as_array()
            .expect("tools array");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["name"], "session_list");
        assert_eq!(tools[0]["description"], "List active hrdr sessions");

        // 4. tools/call on `session_list` -> executes tool
        let call_resp = client
            .post(&url)
            .header("Authorization", &auth)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "session_list",
                    "arguments": { "filter": "active" }
                }
            }))
            .send()
            .await
            .expect("tools/call request");
        assert_eq!(call_resp.status().as_u16(), 200);
        let call_json: Value = call_resp.json().await.expect("tools/call json");
        assert_eq!(call_json["result"]["isError"], false);
        assert_eq!(call_json["result"]["content"][0]["text"], "listed:active");

        // 4b. an argument key the tool does not declare is refused, as it is
        // for a call the agent makes through its own registry
        let unknown_resp = client
            .post(&url)
            .header("Authorization", &auth)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {
                    "name": "session_list",
                    "arguments": { "filtr": "active" }
                }
            }))
            .send()
            .await
            .expect("unknown-key tools/call request");
        let unknown_json: Value = unknown_resp.json().await.expect("unknown-key json");
        assert_eq!(unknown_json["result"]["isError"], true);
        let text = unknown_json["result"]["content"][0]["text"]
            .as_str()
            .expect("error text");
        assert!(text.contains("unknown key `filtr`"), "{text}");
        assert!(text.contains("did you mean `filter`?"), "{text}");

        // 4c. `timeout_secs` is not in the advertised schema and the bridge
        // applies no deadline, so it is refused rather than silently ignored
        let timeout_resp = client
            .post(&url)
            .header("Authorization", &auth)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 6,
                "method": "tools/call",
                "params": {
                    "name": "session_list",
                    "arguments": { "filter": "active", "timeout_secs": 900 }
                }
            }))
            .send()
            .await
            .expect("timeout tools/call request");
        let timeout_json: Value = timeout_resp.json().await.expect("timeout json");
        assert_eq!(timeout_json["result"]["isError"], true);
        let text = timeout_json["result"]["content"][0]["text"]
            .as_str()
            .expect("error text");
        assert!(text.contains("unknown key `timeout_secs`"), "{text}");

        // 5. tools/call on non-bridged `read` -> JSON-RPC -32602
        let blocked_resp = client
            .post(&url)
            .header("Authorization", &auth)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "read",
                    "arguments": {}
                }
            }))
            .send()
            .await
            .expect("blocked tools/call request");
        assert_eq!(blocked_resp.status().as_u16(), 200);
        let blocked_json: Value = blocked_resp.json().await.expect("blocked json");
        assert_eq!(blocked_json["error"]["code"], -32602);
    }

    #[tokio::test]
    async fn acp_stdio_server_entry_runs_the_proxy_with_bridge_env() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(FakeTool {
            name: "session_list",
            description: "List sessions",
            response: "sessions",
        }));
        let bridge =
            AcpMcpBridge::start(&registry, ToolContext::new(dir.path()), Default::default())
                .await
                .expect("start bridge")
                .expect("bridge created");

        let entry = bridge.acp_stdio_server_entry(Path::new("/usr/local/bin/hrdr"));

        assert_eq!(
            entry,
            json!({
                "name": "hrdr",
                "command": "/usr/local/bin/hrdr",
                "args": ["__acp-mcp-proxy"],
                "env": [
                    {
                        "name": ACP_BRIDGE_URL_ENV,
                        "value": format!("http://{}/mcp", bridge.addr),
                    },
                    {
                        "name": ACP_BRIDGE_TOKEN_ENV,
                        "value": bridge.token,
                    },
                ],
            })
        );
        assert!(
            entry.get("type").is_none(),
            "a stdio MCP entry carries no transport type field: {entry}"
        );
    }

    #[test]
    fn forward_user_mcp_servers_respects_disabled_and_transport_capabilities() {
        let mut env = HashMap::new();
        env.insert("Z_KEY".to_string(), "last".to_string());
        env.insert("A_KEY".to_string(), "first".to_string());

        let mut headers = HashMap::new();
        headers.insert("X-Second".to_string(), "2".to_string());
        headers.insert("Authorization".to_string(), "Bearer tok".to_string());

        let servers = vec![
            McpServerConfig {
                name: "disabled-stdio".to_string(),
                command: Some("npx".to_string()),
                args: vec!["-y".to_string(), "server".to_string()],
                env: HashMap::new(),
                url: None,
                transport: None,
                headers: HashMap::new(),
                disabled: true,
            },
            McpServerConfig {
                name: "local-stdio".to_string(),
                command: Some("mcp-bin".to_string()),
                args: vec!["--flag".to_string()],
                env,
                url: None,
                transport: None,
                headers: HashMap::new(),
                disabled: false,
            },
            McpServerConfig {
                name: "remote-http".to_string(),
                command: None,
                args: Vec::new(),
                env: HashMap::new(),
                url: Some("https://example.test/mcp".to_string()),
                transport: None,
                headers: headers.clone(),
                disabled: false,
            },
            McpServerConfig {
                name: "remote-sse".to_string(),
                command: None,
                args: Vec::new(),
                env: HashMap::new(),
                url: Some("https://example.test/sse".to_string()),
                transport: Some("sse".to_string()),
                headers,
                disabled: false,
            },
        ];

        // Neither HTTP nor SSE supported -> only enabled stdio server forwarded.
        let stdio_only = forward_user_mcp_servers(&servers, false, false);
        assert_eq!(stdio_only.len(), 1);
        assert_eq!(
            stdio_only[0],
            json!({
                "name": "local-stdio",
                "command": "mcp-bin",
                "args": ["--flag"],
                "env": [
                    { "name": "A_KEY", "value": "first" },
                    { "name": "Z_KEY", "value": "last" }
                ]
            })
        );

        // HTTP supported, SSE not -> stdio + HTTP.
        let with_http = forward_user_mcp_servers(&servers, true, false);
        assert_eq!(with_http.len(), 2);
        assert_eq!(
            with_http[1],
            json!({
                "type": "http",
                "name": "remote-http",
                "url": "https://example.test/mcp",
                "headers": [
                    { "name": "Authorization", "value": "Bearer tok" },
                    { "name": "X-Second", "value": "2" }
                ]
            })
        );

        // Both HTTP and SSE supported -> stdio + HTTP + SSE.
        let with_all = forward_user_mcp_servers(&servers, true, true);
        assert_eq!(with_all.len(), 3);
        assert_eq!(
            with_all[2],
            json!({
                "type": "sse",
                "name": "remote-sse",
                "url": "https://example.test/sse",
                "headers": [
                    { "name": "Authorization", "value": "Bearer tok" },
                    { "name": "X-Second", "value": "2" }
                ]
            })
        );
    }

    async fn send_raw_http(addr: SocketAddr, request: &str) -> String {
        let mut stream = TcpStream::connect(addr).await.expect("connect to bridge");
        stream
            .write_all(request.as_bytes())
            .await
            .expect("write raw request");
        stream.flush().await.expect("flush raw request");
        let mut resp = Vec::new();
        stream.read_to_end(&mut resp).await.expect("read response");
        String::from_utf8(resp).expect("utf-8 response")
    }

    #[tokio::test]
    async fn mcp_bridge_rejects_transfer_encoding_missing_and_conflicting_content_length() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(FakeTool {
            name: "session_list",
            description: "List sessions",
            response: "sessions",
        }));

        let bridge =
            AcpMcpBridge::start(&registry, ToolContext::new(dir.path()), Default::default())
                .await
                .expect("start bridge")
                .expect("bridge created");

        let chunked_req = format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {}\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
            bridge.token
        );
        let chunked_resp = send_raw_http(bridge.addr, &chunked_req).await;
        assert!(
            chunked_resp.starts_with("HTTP/1.1 501 Not Implemented\r\n"),
            "expected 501 for Transfer-Encoding, got: {chunked_resp:?}"
        );

        let missing_cl_req = format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {}\r\n\r\n",
            bridge.token
        );
        let missing_cl_resp = send_raw_http(bridge.addr, &missing_cl_req).await;
        assert!(
            missing_cl_resp.starts_with("HTTP/1.1 411 Length Required\r\n"),
            "expected 411 for missing Content-Length, got: {missing_cl_resp:?}"
        );

        let conflicting_cl_req = format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {}\r\nContent-Length: 2\r\nContent-Length: 4\r\n\r\n{{}}",
            bridge.token
        );
        let conflicting_cl_resp = send_raw_http(bridge.addr, &conflicting_cl_req).await;
        assert!(
            conflicting_cl_resp.starts_with("HTTP/1.1 400 Bad Request\r\n"),
            "expected 400 for conflicting Content-Length, got: {conflicting_cl_resp:?}"
        );
    }
}
