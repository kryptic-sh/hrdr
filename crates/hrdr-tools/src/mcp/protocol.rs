//! Shared MCP JSON-RPC 2.0 protocol types, helpers and bounded line framing.
//!
//! The MCP client and the in-process MCP servers (`hrdr-agent`) all speak
//! newline-delimited JSON-RPC 2.0. This module owns the single set of version
//! negotiation rules, JSON-RPC envelopes, protocol payload types and the
//! bounded line reader they share.

use std::io;

use serde::{
    Deserialize,
    Serialize,
};
use serde_json::{
    Value,
    json,
};
use tokio::io::{
    AsyncBufRead,
    AsyncBufReadExt,
};

/// MCP protocol versions the classic `initialize` handshake can negotiate.
pub const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-11-25", "2024-11-05"];

/// Fallback protocol version when a client requests one that is not supported.
pub const DEFAULT_PROTOCOL_VERSION: &str = "2025-06-18";

/// Hard cap on a single JSON-RPC message read from a server — an HTTP response
/// body (Streamable HTTP) or one stdio line — so a misbehaving or hostile MCP
/// server streaming unbounded data can't grow this process's memory without
/// limit. MCP messages are small JSON-RPC envelopes; this is generous headroom
/// for a large tool result.
pub const MAX_MCP_MESSAGE_BYTES: usize = 10 * 1024 * 1024;

/// JSON-RPC 2.0 parse error.
pub const JSONRPC_PARSE_ERROR: i64 = -32700;
/// JSON-RPC 2.0 invalid request.
pub const JSONRPC_INVALID_REQUEST: i64 = -32600;
/// JSON-RPC 2.0 method not found.
pub const JSONRPC_METHOD_NOT_FOUND: i64 = -32601;
/// JSON-RPC 2.0 invalid method parameters.
pub const JSONRPC_INVALID_PARAMS: i64 = -32602;
/// JSON-RPC 2.0 internal error.
pub const JSONRPC_INTERNAL_ERROR: i64 = -32603;

/// MCP `initialize` method name.
pub const METHOD_INITIALIZE: &str = "initialize";
/// MCP `notifications/initialized` method name.
pub const METHOD_INITIALIZED: &str = "notifications/initialized";
/// MCP `ping` method name.
pub const METHOD_PING: &str = "ping";
/// MCP `tools/list` method name.
pub const METHOD_TOOLS_LIST: &str = "tools/list";
/// MCP `tools/call` method name.
pub const METHOD_TOOLS_CALL: &str = "tools/call";
/// MCP `notifications/cancelled` method name.
pub const METHOD_CANCELLED: &str = "notifications/cancelled";
/// MCP `notifications/progress` method name.
pub const METHOD_PROGRESS: &str = "notifications/progress";

/// A random 32-byte bearer token as 64 lowercase hex characters.
pub fn generate_bearer_token() -> String {
    use rand::RngExt as _;
    use std::fmt::Write as _;

    let mut bytes = [0u8; 32];
    rand::rng().fill(&mut bytes);
    let mut hex = String::with_capacity(64);
    for byte in bytes {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

/// Constant-time equality over two byte strings of arbitrary length.
///
/// Different lengths answer `false` immediately because the length is not a
/// secret; equal-length inputs scan every byte so a timing probe cannot learn
/// the first differing position.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// The protocol version to answer an `initialize` request with.
///
/// Echoes `requested` when it is one of [`SUPPORTED_PROTOCOL_VERSIONS`];
/// otherwise falls back to [`DEFAULT_PROTOCOL_VERSION`].
pub fn negotiate_protocol_version(requested: Option<&str>) -> &'static str {
    requested
        .and_then(|version| {
            SUPPORTED_PROTOCOL_VERSIONS
                .iter()
                .copied()
                .find(|supported| *supported == version)
        })
        .unwrap_or(DEFAULT_PROTOCOL_VERSION)
}

/// What [`read_bounded_line`] found at the reader's current position.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LineRead {
    /// One complete line, including its trailing newline when present.
    Line(String),
    /// The reader ended before any bytes of a line were available.
    Eof,
    /// The next line exceeds the byte limit. Bytes of that line already read
    /// are discarded and the rest stays in the reader; call [`skip_line`] to
    /// discard it so the following line can be read.
    TooLong,
}

/// Read one newline-delimited line, refusing to buffer more than `max_bytes`.
///
/// A line at the limit is returned; a line past it yields [`LineRead::TooLong`]
/// without consuming the offending chunk, so the caller can decide whether to
/// abort or skip the rest of the line. A final line without a terminating
/// newline is returned before [`LineRead::Eof`].
///
/// # Errors
///
/// Returns the reader's I/O error, or [`io::ErrorKind::InvalidData`] when the
/// line is not valid UTF-8.
pub async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> io::Result<LineRead> {
    let mut out = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if out.is_empty() {
                return Ok(LineRead::Eof);
            }
            return decode_line(out);
        }
        if let Some(pos) = available.iter().position(|&byte| byte == b'\n') {
            let take = pos + 1;
            if out.len().saturating_add(take) > max_bytes {
                return Ok(LineRead::TooLong);
            }
            out.extend_from_slice(&available[..take]);
            reader.consume(take);
            return decode_line(out);
        }
        let take = available.len();
        if out.len().saturating_add(take) > max_bytes {
            return Ok(LineRead::TooLong);
        }
        out.extend_from_slice(available);
        reader.consume(take);
    }
}

fn decode_line(bytes: Vec<u8>) -> io::Result<LineRead> {
    String::from_utf8(bytes)
        .map(LineRead::Line)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

/// Discard the rest of the current line, through its terminating newline or
/// end of input.
///
/// Call this after [`read_bounded_line`] returns [`LineRead::TooLong`] when the
/// caller wants to keep reading the following lines.
///
/// # Errors
///
/// Returns the underlying reader's I/O error.
pub async fn skip_line<R: AsyncBufRead + Unpin>(reader: &mut R) -> io::Result<()> {
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(());
        }
        match available.iter().position(|&byte| byte == b'\n') {
            Some(pos) => {
                reader.consume(pos + 1);
                return Ok(());
            }
            None => {
                let take = available.len();
                reader.consume(take);
            }
        }
    }
}

/// Build a JSON-RPC 2.0 success response.
pub fn jsonrpc_result(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

/// Build a JSON-RPC 2.0 error response.
pub fn jsonrpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message,
        },
    })
}

/// Parameters of an MCP `initialize` request.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeParams {
    /// The protocol version the client requests.
    #[serde(default)]
    pub protocol_version: String,
    /// The client's advertised capabilities.
    #[serde(default)]
    pub capabilities: Value,
}

/// Server metadata returned in an [`InitializeResult`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerInfo {
    /// Server name.
    pub name: String,
    /// Server version.
    pub version: String,
}

/// Result of an MCP `initialize` request.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeResult {
    /// Negotiated protocol version.
    pub protocol_version: String,
    /// Capabilities the server advertises.
    #[serde(default)]
    pub capabilities: Value,
    /// Server name and version.
    pub server_info: ServerInfo,
}

/// One tool advertised by `tools/list`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolDescriptor {
    /// Tool name, unique within the server.
    pub name: String,
    /// Human-readable description.
    #[serde(default)]
    pub description: String,
    /// JSON Schema for the tool's arguments.
    #[serde(default = "default_input_schema")]
    pub input_schema: Value,
}

fn default_input_schema() -> Value {
    json!({ "type": "object" })
}

/// Parameters of a `tools/call` request.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CallToolParams {
    /// Name of the tool to call.
    pub name: String,
    /// Arguments for the tool; absent means an empty object.
    #[serde(default = "default_arguments")]
    pub arguments: Value,
}

fn default_arguments() -> Value {
    json!({})
}

/// One content part of a [`CallToolResult`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Content {
    /// Plain text content.
    Text {
        /// The text payload.
        text: String,
    },
}

/// Result of a `tools/call` request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CallToolResult {
    /// Tool output content parts.
    #[serde(default)]
    pub content: Vec<Content>,
    /// Whether the tool reported an application-level error.
    #[serde(default)]
    pub is_error: bool,
}

/// Parameters of a `notifications/progress` message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProgressParams {
    /// Token from the request's `_meta.progressToken`.
    pub progress_token: Value,
    /// Current progress value.
    pub progress: f64,
    /// Optional total the progress approaches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<f64>,
    /// Optional human-readable status message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[cfg(test)]
mod tests {
    use tokio::io::BufReader;

    use super::*;

    #[test]
    fn negotiate_echoes_every_supported_version() {
        assert_eq!(
            SUPPORTED_PROTOCOL_VERSIONS,
            ["2025-06-18", "2025-11-25", "2024-11-05"]
        );
        for version in SUPPORTED_PROTOCOL_VERSIONS {
            assert_eq!(negotiate_protocol_version(Some(version)), *version);
        }
    }

    #[test]
    fn negotiate_falls_back_for_unknown_and_missing_versions() {
        assert_eq!(DEFAULT_PROTOCOL_VERSION, "2025-06-18");
        assert_eq!(negotiate_protocol_version(Some("1999-01-01")), "2025-06-18");
        assert_eq!(negotiate_protocol_version(Some("")), "2025-06-18");
        assert_eq!(negotiate_protocol_version(None), "2025-06-18");
    }

    #[tokio::test]
    async fn a_line_at_the_byte_limit_is_returned() {
        let input = "abcdefgh\n";
        let mut reader = BufReader::with_capacity(4, input.as_bytes());
        assert_eq!(
            read_bounded_line(&mut reader, input.len()).await.unwrap(),
            LineRead::Line(input.to_string())
        );
        assert_eq!(
            read_bounded_line(&mut reader, input.len()).await.unwrap(),
            LineRead::Eof
        );
    }

    #[tokio::test]
    async fn a_line_past_the_byte_limit_is_reported_too_long() {
        let input = "123456789\n";
        let mut reader = BufReader::new(input.as_bytes());
        assert_eq!(
            read_bounded_line(&mut reader, input.len() - 1)
                .await
                .unwrap(),
            LineRead::TooLong
        );
    }

    #[tokio::test]
    async fn skipping_after_a_too_long_line_resumes_at_the_next_line() {
        let input = format!("{}\n{{\"ok\":true}}\n", "x".repeat(64));
        let mut reader = BufReader::with_capacity(16, input.as_bytes());
        let max = 32;
        assert_eq!(
            read_bounded_line(&mut reader, max).await.unwrap(),
            LineRead::TooLong
        );
        skip_line(&mut reader).await.unwrap();
        assert_eq!(
            read_bounded_line(&mut reader, max).await.unwrap(),
            LineRead::Line("{\"ok\":true}\n".to_string())
        );
        assert_eq!(
            read_bounded_line(&mut reader, max).await.unwrap(),
            LineRead::Eof
        );
    }

    #[tokio::test]
    async fn eof_is_distinct_from_a_final_line_without_a_newline() {
        let empty: &[u8] = b"";
        let mut reader = BufReader::new(empty);
        assert_eq!(
            read_bounded_line(&mut reader, 8).await.unwrap(),
            LineRead::Eof
        );

        let input = "tail";
        let mut reader = BufReader::new(input.as_bytes());
        assert_eq!(
            read_bounded_line(&mut reader, 8).await.unwrap(),
            LineRead::Line("tail".to_string())
        );
        assert_eq!(
            read_bounded_line(&mut reader, 8).await.unwrap(),
            LineRead::Eof
        );
    }

    #[tokio::test]
    async fn a_crlf_terminator_stays_on_the_line() {
        let input = "hello\r\n";
        let mut reader = BufReader::new(input.as_bytes());
        assert_eq!(
            read_bounded_line(&mut reader, input.len()).await.unwrap(),
            LineRead::Line(input.to_string())
        );
    }

    #[tokio::test]
    async fn invalid_utf8_is_an_invalid_data_error_and_leaves_the_next_line_readable() {
        let input: &[u8] = b"\xff\nok\n";
        let mut reader = BufReader::new(input);
        let err = read_bounded_line(&mut reader, 16).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(
            read_bounded_line(&mut reader, 16).await.unwrap(),
            LineRead::Line("ok\n".to_string())
        );
    }

    #[test]
    fn jsonrpc_envelopes_carry_the_2_0_shape() {
        assert_eq!(
            jsonrpc_result(json!(7), json!({ "ok": true })),
            json!({ "jsonrpc": "2.0", "id": 7, "result": { "ok": true } })
        );
        assert_eq!(
            jsonrpc_error(Value::Null, JSONRPC_METHOD_NOT_FOUND, "missing"),
            json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": { "code": -32601, "message": "missing" },
            })
        );
        assert_eq!(JSONRPC_PARSE_ERROR, -32700);
        assert_eq!(JSONRPC_INVALID_REQUEST, -32600);
        assert_eq!(JSONRPC_METHOD_NOT_FOUND, -32601);
        assert_eq!(JSONRPC_INVALID_PARAMS, -32602);
        assert_eq!(JSONRPC_INTERNAL_ERROR, -32603);
    }

    #[test]
    fn protocol_types_serialize_with_mcp_wire_names() {
        let init = serde_json::to_value(InitializeResult {
            protocol_version: "2024-11-05".to_string(),
            capabilities: json!({ "tools": {} }),
            server_info: ServerInfo {
                name: "hrdr".to_string(),
                version: "1.0.0".to_string(),
            },
        })
        .unwrap();
        assert_eq!(
            init,
            json!({
                "protocolVersion": "2024-11-05",
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "hrdr", "version": "1.0.0" },
            })
        );

        let result = serde_json::to_value(CallToolResult {
            content: vec![Content::Text {
                text: "hello".to_string(),
            }],
            is_error: false,
        })
        .unwrap();
        assert_eq!(
            result,
            json!({
                "content": [{ "type": "text", "text": "hello" }],
                "isError": false,
            })
        );

        let tool = serde_json::to_value(ToolDescriptor {
            name: "session_list".to_string(),
            description: "list".to_string(),
            input_schema: json!({ "type": "object" }),
        })
        .unwrap();
        assert_eq!(
            tool,
            json!({
                "name": "session_list",
                "description": "list",
                "inputSchema": { "type": "object" },
            })
        );

        let params: CallToolParams = serde_json::from_value(json!({ "name": "tool" })).unwrap();
        assert_eq!(params.name, "tool");
        assert_eq!(params.arguments, json!({}));

        let init_params: InitializeParams =
            serde_json::from_value(json!({ "protocolVersion": "2025-11-25" })).unwrap();
        assert_eq!(init_params.protocol_version, "2025-11-25");

        let progress = serde_json::to_value(ProgressParams {
            progress_token: json!("tok"),
            progress: 2.5,
            total: Some(10.0),
            message: None,
        })
        .unwrap();
        assert_eq!(
            progress,
            json!({
                "progressToken": "tok",
                "progress": 2.5,
                "total": 10.0,
            })
        );
    }
}
