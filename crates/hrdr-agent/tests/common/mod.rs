//! Shared helpers for the ACP agent integration tests.

use std::sync::Arc;

use hrdr_agent::acp::AcpClient;
use hrdr_agent::{
    AgentConfig,
    ModelRef,
};
use hrdr_tools::SandboxMode;
use serde_json::{
    Value,
    json,
};
use tokio::io::{
    AsyncBufRead,
    AsyncBufReadExt,
    AsyncWrite,
    AsyncWriteExt,
    BufReader,
    DuplexStream,
};

pub fn make_duplex_pair() -> (
    Arc<AcpClient>,
    BufReader<tokio::io::ReadHalf<DuplexStream>>,
    tokio::io::WriteHalf<DuplexStream>,
) {
    let (c2s_client, c2s_server) = tokio::io::duplex(64 * 1024);
    let (s2c_server, s2c_client) = tokio::io::duplex(64 * 1024);
    let client = Arc::new(AcpClient::from_io(BufReader::new(s2c_client), c2s_client));
    let (server_read, _) = tokio::io::split(c2s_server);
    let (_, server_write) = tokio::io::split(s2c_server);
    (client, BufReader::new(server_read), server_write)
}

pub async fn read_json_line<R: AsyncBufRead + Unpin>(reader: &mut R) -> Option<Value> {
    let mut line = String::new();
    let n = reader.read_line(&mut line).await.expect("read json line");
    if n == 0 {
        return None;
    }
    Some(serde_json::from_str(line.trim()).expect("valid json"))
}

pub async fn send_json_line<W: AsyncWrite + Unpin>(writer: &mut W, value: &Value) {
    let mut bytes = serde_json::to_vec(value).expect("serialize json");
    bytes.push(b'\n');
    writer.write_all(&bytes).await.expect("write json line");
    writer.flush().await.expect("flush json line");
}

pub fn acp_agent_config(model: &str, sandbox: SandboxMode) -> AgentConfig {
    AgentConfig {
        model: model.parse::<ModelRef>().expect("valid model ref"),
        sandbox,
        session_sandbox: sandbox,
        subagents: false,
        memory: false,
        ..Default::default()
    }
}

pub async fn handle_init_and_session_new<R, W>(
    server_in: &mut R,
    server_out: &mut W,
    session_id: &str,
    current_model: &str,
) where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let init = read_json_line(server_in).await.expect("initialize request");
    assert_eq!(init["method"], "initialize");
    send_json_line(
        server_out,
        &json!({
            "jsonrpc": "2.0",
            "id": init["id"],
            "result": {
                "protocolVersion": 1,
                "agentCapabilities": {},
                "agentInfo": { "name": "fake-acp", "version": "1.0.0" }
            }
        }),
    )
    .await;

    let created = read_json_line(server_in)
        .await
        .expect("session/new request");
    assert_eq!(created["method"], "session/new");
    send_json_line(
        server_out,
        &json!({
            "jsonrpc": "2.0",
            "id": created["id"],
            "result": {
                "sessionId": session_id,
                "models": {
                    "currentModelId": current_model,
                    "availableModels": [
                        { "modelId": current_model, "name": current_model },
                        { "modelId": "model-b", "name": "Model B" }
                    ]
                }
            }
        }),
    )
    .await;
}
