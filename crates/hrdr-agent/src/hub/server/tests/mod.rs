use std::collections::{
    HashMap,
    HashSet,
};
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{
    AtomicU64,
    AtomicUsize,
    Ordering,
};
use std::sync::{
    Arc,
    Mutex,
};
use std::time::{
    Duration,
    Instant,
};

use serde_json::{
    Value,
    json,
};
use tokio::io::{
    AsyncBufReadExt,
    AsyncReadExt,
    AsyncWriteExt,
};
use tokio::net::{
    TcpListener,
    TcpStream,
};
use tokio::sync::{
    Notify,
    mpsc,
    oneshot,
    watch,
};
use tokio::time::{
    sleep,
    timeout,
};

use super::auth::is_http_authorized;
use super::config::HUB_PRODUCER_EPOCH_MAX;
use super::http::{
    HUB_PWA_SESSION_ID_MAX_CHARS,
    dispatch_http_command,
    hub_command_kind,
};
use super::http_util::{
    HUB_ACCESS_LOG_PATH_MAX_CHARS,
    HUB_LAST_EVENT_ID_MAX_BYTES,
    HttpAccessLog,
};
use super::node::{
    NodeWriterControl,
    handle_node_connection,
};
use super::pwa::{
    HUB_PWA_ASSET_CACHE_CONTROL,
    HUB_PWA_ASSETS,
    HUB_PWA_CSP,
    HUB_PWA_HTML,
    HUB_SW_JS,
};
use super::sse::{
    catch_up_from_state,
    plan_stream_catch_up,
    serve_sse_stream,
};
use super::state::{
    HubServerMetricCounters,
    HubServerState,
    PendingAck,
    RegisterSessionError,
};
use super::store::{
    HubSessionRecord,
    StoredHubEvent,
    delta_text,
    fold_delta_run,
};
use super::*;
use crate::hub::client::{
    HubClient,
    HubClientConfig,
    HubClientHandle,
    HubConnectionStatus,
};
use crate::hub::protocol::{
    HUB_EVENT_MAX_BYTES,
    HUB_EVENT_TEXT_MAX_BYTES,
    HUB_FRAME_MAX_BYTES,
    HUB_MAX_CHILDREN_PER_SESSION,
    HUB_PRODUCER_EPOCH_MAX_BYTES,
    HUB_PRODUCER_SEQ_MAX,
    HUB_REGISTRATION_CWD_MAX_BYTES,
    HUB_REGISTRATION_SESSION_ID_MAX_BYTES,
    HUB_REGISTRATION_SESSION_NAME_MAX_BYTES,
    HubCapabilities,
    HubChildRegistration,
    HubCommand,
    HubEvent,
    HubEventEnvelope,
    HubEventUpload,
    HubFrame,
    HubNoiseStream,
    HubQueuedOrigin,
    HubQueuedPrompt,
    HubRunState,
    HubSessionRegistration,
    HubStreamControl,
    HubStreamCursor,
    SignedHubCommand,
    noise_connect_to_hub,
};
use crate::messaging::identity::{
    InstallKey,
    fingerprint_from_bytes,
    unix_now_secs,
};
use crate::messaging::peers::{
    PeerConfig,
    decode_noise_public_key,
};

mod auth;
mod children;
mod commands;
mod durable;
mod lifecycle;
mod logs;
mod pwa;
mod replay;
mod sessions;
mod sse;
mod version;

fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("build reqwest client")
}

fn loopback_addr() -> SocketAddr {
    "127.0.0.1:0".parse().unwrap()
}

fn node_fingerprint(key: &InstallKey) -> String {
    fingerprint_from_bytes(&key.noise_keypair().public)
}

async fn wait_until_connected(node: &HubClientHandle) {
    timeout(Duration::from_secs(5), async {
        loop {
            if node.status() == HubConnectionStatus::Connected {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("node should connect to hub");
}

async fn fetch_sessions(
    http: &reqwest::Client,
    base_url: &str,
    token: &str,
) -> Vec<HubSessionSummary> {
    let resp = http
        .get(format!("{base_url}/api/sessions"))
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
        .expect("GET /api/sessions");
    assert_eq!(resp.status().as_u16(), 200);
    resp.json().await.expect("sessions json")
}

async fn wait_for_sessions<F>(
    http: &reqwest::Client,
    base_url: &str,
    token: &str,
    mut ready: F,
) -> Vec<HubSessionSummary>
where
    F: FnMut(&[HubSessionSummary]) -> bool,
{
    timeout(Duration::from_secs(5), async {
        loop {
            let list = fetch_sessions(http, base_url, token).await;
            if ready(&list) {
                break list;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("session list did not reach expected state")
}

async fn open_sse_stream(
    addr: SocketAddr,
    hub_session_id: &str,
    token: &str,
) -> tokio::io::BufReader<TcpStream> {
    open_sse_stream_with_last_event_id(addr, hub_session_id, token, None).await
}

async fn open_sse_stream_with_last_event_id(
    addr: SocketAddr,
    hub_session_id: &str,
    token: &str,
    last_event_id: Option<&str>,
) -> tokio::io::BufReader<TcpStream> {
    match last_event_id {
        Some(cursor) => {
            open_sse_stream_with_extra_header(
                addr,
                hub_session_id,
                token,
                &format!("Last-Event-ID: {cursor}\r\n"),
            )
            .await
        }
        None => open_sse_stream_with_extra_header(addr, hub_session_id, token, "").await,
    }
}

async fn open_sse_stream_with_extra_header(
    addr: SocketAddr,
    hub_session_id: &str,
    token: &str,
    extra_header: &str,
) -> tokio::io::BufReader<TcpStream> {
    let mut sse_stream = TcpStream::connect(addr).await.expect("connect sse");
    let sse_req = format!(
        "GET /api/sessions/{hub_session_id}/stream HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\n{extra_header}\r\n"
    );
    sse_stream
        .write_all(sse_req.as_bytes())
        .await
        .expect("write sse request");
    sse_stream.flush().await.expect("flush sse request");

    let mut sse_reader = tokio::io::BufReader::new(sse_stream);
    read_sse_response_headers(&mut sse_reader).await;
    sse_reader
}

async fn read_sse_response_headers(reader: &mut tokio::io::BufReader<TcpStream>) {
    let mut status_line = String::new();
    reader
        .read_line(&mut status_line)
        .await
        .expect("read status line");
    assert!(status_line.starts_with("HTTP/1.1 200 OK"), "{status_line}");
    let mut content_type = String::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).await.expect("read header");
        if line == "\r\n" || line == "\n" || line.is_empty() {
            break;
        }
        if line.to_ascii_lowercase().starts_with("content-type:") {
            content_type = line;
        }
    }
    assert!(
        content_type.contains("text/event-stream"),
        "expected text/event-stream, got {content_type:?}"
    );
}

#[derive(Debug, PartialEq)]
enum SseFrame {
    Message {
        id: Option<String>,
        envelope: HubEventEnvelope,
    },
    Control(HubStreamControl),
}

async fn read_next_sse_frame(reader: &mut tokio::io::BufReader<TcpStream>) -> SseFrame {
    let mut id_line = None;
    let mut event_line = None;
    let mut data_lines: Vec<String> = Vec::new();
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).await.expect("read sse line");
        assert!(n > 0, "unexpected EOF on SSE stream");
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            if data_lines.is_empty() {
                id_line = None;
                event_line = None;
                continue;
            }
            let data = data_lines.join("\n");
            let event = event_line.take().unwrap_or_else(|| "message".to_string());
            let id = id_line.take();
            data_lines.clear();
            if event == "hrdr-control" {
                assert!(id.is_none(), "control event must not carry an SSE id");
                let control: HubStreamControl =
                    serde_json::from_str(&data).expect("valid hrdr-control JSON");
                return SseFrame::Control(control);
            }
            assert_eq!(event, "message", "unexpected SSE event type {event}");
            let id = id.expect("message event must carry an SSE id");
            let envelope: HubEventEnvelope =
                serde_json::from_str(&data).expect("valid HubEventEnvelope JSON");
            assert_eq!(id, format!("{}:{}", envelope.stream_epoch, envelope.seq));
            return SseFrame::Message {
                id: Some(id),
                envelope,
            };
        }
        if trimmed.starts_with(':') {
            continue;
        }
        if let Some(value) = trimmed.strip_prefix("id:") {
            id_line = Some(value.trim().to_string());
        } else if let Some(value) = trimmed.strip_prefix("event:") {
            event_line = Some(value.trim().to_string());
        } else if let Some(value) = trimmed.strip_prefix("data:") {
            data_lines.push(value.trim_start().to_string());
        }
    }
}

async fn read_next_sse_envelope(reader: &mut tokio::io::BufReader<TcpStream>) -> HubEventEnvelope {
    match read_next_sse_frame(reader).await {
        SseFrame::Message { envelope, .. } => envelope,
        SseFrame::Control(control) => {
            panic!("expected message event, got control {control:?}")
        }
    }
}

async fn connect_raw_node(server: &HubServerHandle, key: &InstallKey) -> HubNoiseStream {
    let stream = TcpStream::connect(server.node_addr())
        .await
        .expect("connect raw node");
    let hub_noise_pk =
        crate::messaging::peers::decode_noise_public_key(server.hub_noise_public_key_b64())
            .expect("decode hub noise public key");
    noise_connect_to_hub(
        stream,
        &key.noise_keypair(),
        &hub_noise_pk,
        Duration::from_secs(5),
    )
    .await
    .expect("open raw node noise stream")
}

async fn write_frame(stream: &mut HubNoiseStream, frame: &HubFrame) {
    stream
        .write_frame(frame, Duration::from_secs(5))
        .await
        .expect("write hub frame");
}

async fn expect_register_accepted(stream: &mut HubNoiseStream) {
    let frame = timeout(
        Duration::from_secs(5),
        stream.read_frame(Duration::from_secs(5)),
    )
    .await
    .expect("hub should send RegisterAccepted")
    .expect("read RegisterAccepted frame");
    assert!(
        matches!(frame, HubFrame::RegisterAccepted),
        "expected RegisterAccepted, got {frame:?}"
    );
}

fn sample_registration(session_id: &str) -> HubSessionRegistration {
    HubSessionRegistration {
        session_id: session_id.to_string(),
        session_name: "demo-session".to_string(),
        machine: "devbox".to_string(),
        cwd: "/tmp/demo".to_string(),
        provider: "openai".to_string(),
        model: "gpt-5".to_string(),
        run_state: HubRunState::Idle,
        capabilities: HubCapabilities::default(),
    }
}

fn test_hub_state() -> HubServerState {
    let key = InstallKey::generate();
    let noise_keypair = key.noise_keypair();
    HubServerState {
        install_key: key,
        hub_noise_keypair: noise_keypair,
        http_auth: HubHttpAuth::Bearer("tok".to_string()),
        allowed_node_fingerprints: HashSet::new(),
        node_idle_timeout: DEFAULT_HUB_NODE_IDLE_TIMEOUT,
        max_connected_sessions: DEFAULT_HUB_MAX_CONNECTED_SESSIONS,
        replay_capacity: DEFAULT_HUB_REPLAY_CAPACITY,
        replay_max_bytes: DEFAULT_HUB_REPLAY_MAX_BYTES,
        durable: None,
        build_version: HubBuildVersion::default(),
        metrics: HubServerMetricCounters::default(),
        active_connections: AtomicUsize::new(0),
        connections_drained: Notify::new(),
        sessions: Mutex::new(HashMap::new()),
        pending_acks: Mutex::new(HashMap::new()),
        next_connection_id: AtomicU64::new(1),
    }
}

fn register_test_session(
    state: &HubServerState,
    session_id: &str,
) -> (String, mpsc::Receiver<SignedHubCommand>) {
    let fp = node_fingerprint(&state.install_key);
    let (tx, rx) = mpsc::channel(HUB_NODE_COMMAND_QUEUE_CAPACITY);
    let hub_id = state
        .register_session(sample_registration(session_id), &fp, 1, tx)
        .expect("register test session");
    (hub_id, rx)
}

fn upload(epoch: &str, seq: u64, event: HubEvent) -> HubEventUpload {
    HubEventUpload {
        seq,
        ts: unix_now_secs(),
        session_id: "sess-seq".to_string(),
        producer_epoch: epoch.to_string(),
        event,
        child_id: None,
        truncated: false,
    }
}

struct TestNodeHub {
    server: HubServerHandle,
    http: reqwest::Client,
    base_url: String,
    token: String,
    hub_id: String,
    node_fingerprint: String,
    node: HubClientHandle,
}

async fn start_hub_with_node(session_id: &str) -> TestNodeHub {
    let hub_key = InstallKey::generate();
    let node_key = InstallKey::generate();
    let fp = node_fingerprint(&node_key);
    let token = generate_hub_bearer_token();
    let server = HubServer::start(
        hub_key,
        config_allowing_nodes(HubHttpAuth::Bearer(token.clone()), [fp.clone()]),
    )
    .await
    .expect("start hub server");
    let client_cfg = HubClientConfig {
        addr: server.node_addr().to_string(),
        hub_fingerprint: server.hub_fingerprint().to_string(),
        hub_public_key: server.hub_public_key_b64().to_string(),
        hub_noise_public_key: server.hub_noise_public_key_b64().to_string(),
    };
    let node = HubClient::start(node_key, client_cfg, sample_registration(session_id));
    wait_until_connected(&node).await;
    let hub_id = derive_hub_session_id(&fp, session_id);
    let http = http_client();
    let base_url = format!("http://{}", server.http_addr());
    wait_for_sessions(&http, &base_url, &token, |list| {
        list.len() == 1 && list[0].connected && list[0].hub_session_id == hub_id
    })
    .await;
    TestNodeHub {
        server,
        http,
        base_url,
        token,
        hub_id,
        node_fingerprint: fp,
        node,
    }
}

fn config_allowing_nodes(
    auth: HubHttpAuth,
    node_fingerprints: impl IntoIterator<Item = String>,
) -> HubServerConfig {
    let mut cfg = HubServerConfig::new(loopback_addr(), loopback_addr(), auth);
    cfg.allowed_node_fingerprints = node_fingerprints.into_iter().collect();
    cfg
}

async fn send_raw_http(addr: SocketAddr, request: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).await.expect("connect raw http");
    stream
        .write_all(request.as_bytes())
        .await
        .expect("write raw http request");
    stream.flush().await.expect("flush raw http request");
    let mut response = String::new();
    stream
        .read_to_string(&mut response)
        .await
        .expect("read raw http response");
    let status = response
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .expect("parse raw http status");
    (status, response)
}

fn spawn_post_command(
    http: &reqwest::Client,
    url: String,
    token: &str,
    body: Option<Value>,
) -> tokio::task::JoinHandle<reqwest::Response> {
    let http = http.clone();
    let token = token.to_string();
    tokio::spawn(async move {
        let mut req = http
            .post(url)
            .header("Authorization", format!("Bearer {token}"));
        if let Some(body) = body {
            req = req.json(&body);
        }
        req.send().await.expect("POST command")
    })
}
