//! The mock OpenAI-compatible server: scripted replies served as SSE over a
//! local socket, with the request bodies kept for assertions.

use std::collections::VecDeque;
use std::sync::{
    Arc,
    Mutex,
};

use serde_json::{
    Value,
    json,
};
use tokio::io::{
    AsyncReadExt,
    AsyncWriteExt,
};
use tokio::net::TcpListener;

/// A scripted reply the mock server returns for one `chat/completions` call.
#[derive(Clone)]
pub(super) enum MockReply {
    /// Plain assistant text; ends the turn (`finish_reason: "stop"`).
    Text(String),
    /// A single tool call (`finish_reason: "tool_calls"`). The agent runs the
    /// tool then requests again, consuming the next queued reply.
    ToolCall { name: String, args: String },
    /// Several tool calls in one turn — `(name, json_args)` each — so a turn
    /// with parallel calls can be exercised.
    ToolCalls(Vec<(String, String)>),
    /// Content split across many SSE frames; tests the streaming accumulator path
    /// end-to-end (each string becomes a separate `data:` frame).
    MultiChunk(Vec<String>),
    /// A reasoning delta arrives first, then a content delta. Exercises the
    /// `AgentEvent::Reasoning` → `EntryKind::Reasoning` path.
    TextWithReasoning { reasoning: String, text: String },
    /// A thought, then a text delta, then one tool call (`finish_reason:
    /// "tool_calls"`) — a reply that says what it is about to do and then does
    /// it, all in one round.
    TextThenToolCall {
        reasoning: String,
        text: String,
        name: String,
        args: String,
    },
    /// A non-2xx response with a JSON body: the turn fails with the provider's
    /// own error text instead of streaming a reply.
    Error { status: u16, body: String },
    /// No answer at all, so the turn runs until something stops it.
    Silence,
    /// Holds the request open for `delay` before answering with `reply`, so a
    /// test can act while the request is in flight.
    Delayed {
        /// How long the mock waits before it answers.
        delay: std::time::Duration,
        /// The reply it answers with once the wait is over.
        reply: Box<MockReply>,
    },
}

/// A tiny in-process HTTP server speaking just enough of the OpenAI API for the
/// client: `GET …/models` and a streamed (SSE) `POST …/chat/completions`.
/// Replies are popped from a queue per chat request (defaulting to a short text
/// once the queue drains). Runs until dropped.
pub(super) struct MockServer {
    pub(super) base_url: String,
    requests: Arc<std::sync::atomic::AtomicUsize>,
    /// The chat-completions bodies, in request order — what the model was
    /// actually handed, for a test that has to prove a message reached it.
    bodies: Arc<Mutex<Vec<String>>>,
    _handle: tokio::task::JoinHandle<()>,
}

impl MockServer {
    pub(super) async fn start(replies: Vec<MockReply>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}/v1");
        let queue = Arc::new(Mutex::new(VecDeque::from(replies)));
        let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let request_count = Arc::clone(&requests);
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&bodies);

        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let queue = queue.clone();
                let requests = Arc::clone(&request_count);
                let bodies = Arc::clone(&captured);
                tokio::spawn(async move {
                    requests.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let (head, body) = read_request(&mut sock).await;
                    // A `GET …/models` has no body; only chat requests count.
                    if !body.is_empty() {
                        bodies
                            .lock()
                            .unwrap()
                            .push(String::from_utf8_lossy(&body).to_string());
                    }
                    let path = head
                        .lines()
                        .next()
                        .unwrap_or("")
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("");
                    let (ctype, payload) = if path.ends_with("/models") {
                        ("application/json", models_body())
                    } else {
                        let reply = queue
                            .lock()
                            .unwrap()
                            .pop_front()
                            .unwrap_or(MockReply::Text("ok".to_string()));
                        let reply = match reply {
                            MockReply::Delayed { delay, reply } => {
                                tokio::time::sleep(delay).await;
                                *reply
                            }
                            other => other,
                        };
                        if let MockReply::Error { status, body } = &reply {
                            let resp = format!(
                                "HTTP/1.1 {status} Mock\r\nContent-Type: \
                                 application/json\r\nContent-Length: {}\r\n\
                                 Connection: close\r\n\r\n{body}",
                                body.len(),
                            );
                            let _ = sock.write_all(resp.as_bytes()).await;
                            let _ = sock.flush().await;
                            return;
                        }
                        if matches!(reply, MockReply::Silence) {
                            std::future::pending::<()>().await;
                        }
                        ("text/event-stream", sse_body(&reply))
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\n\
                         Connection: close\r\n\r\n{payload}",
                        payload.len(),
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.flush().await;
                });
            }
        });

        Self {
            base_url,
            requests,
            bodies,
            _handle: handle,
        }
    }

    pub(super) fn request_count(&self) -> usize {
        self.requests.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// The chat-completions bodies, in request order.
    pub(super) fn bodies(&self) -> Vec<String> {
        self.bodies.lock().unwrap().clone()
    }
}

/// Read an HTTP request's head (up to and including the blank line) and drain
/// its body per `Content-Length` so the client's write completes cleanly before
/// we respond. Returns the header block (the request line is its first line)
/// and the body.
async fn read_request(sock: &mut tokio::net::TcpStream) -> (String, Vec<u8>) {
    let mut data = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = match sock.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        data.extend_from_slice(&buf[..n]);
        if let Some(pos) = find(&data, b"\r\n\r\n") {
            let headers = String::from_utf8_lossy(&data[..pos]).to_string();
            let mut body = data[pos + 4..].to_vec();
            let expected = content_length(&headers);
            while body.len() < expected {
                match sock.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => body.extend_from_slice(&buf[..n]),
                }
            }
            body.truncate(expected);
            return (headers, body);
        }
    }
    (String::from_utf8_lossy(&data).to_string(), Vec::new())
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn content_length(headers: &str) -> usize {
    headers
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.trim()
                .eq_ignore_ascii_case("content-length")
                .then(|| v.trim().parse().ok())
                .flatten()
        })
        .unwrap_or(0)
}

/// A minimal Streamable-HTTP MCP server whose handshake blocks until the test
/// releases it. Answers `initialize` (only once released) and `tools/list` with
/// one tool named `probe`, and replies to notifications with `202 Accepted`.
pub(super) struct GatedMcpServer {
    pub(super) url: String,
    initialized: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
    _handle: tokio::task::JoinHandle<()>,
}

impl GatedMcpServer {
    pub(super) async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("http://{addr}/mcp");
        let initialized = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let init = Arc::clone(&initialized);
        let rel = Arc::clone(&release);

        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let init = Arc::clone(&init);
                let rel = Arc::clone(&rel);
                tokio::spawn(async move {
                    let (_, body) = read_request(&mut sock).await;
                    let msg: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                    let id = msg.get("id").cloned();
                    match (method, id) {
                        ("initialize", Some(id)) => {
                            init.notify_one();
                            rel.notified().await;
                            write_json(
                                &mut sock,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "protocolVersion": "2025-06-18",
                                        "capabilities": {},
                                        "serverInfo": { "name": "gate", "version": "1" }
                                    }
                                }),
                            )
                            .await;
                        }
                        ("tools/list", Some(id)) => {
                            write_json(
                                &mut sock,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "tools": [{
                                            "name": "probe",
                                            "description": "a tool from the gated server",
                                            "inputSchema": { "type": "object" }
                                        }]
                                    }
                                }),
                            )
                            .await;
                        }
                        _ => {
                            let resp = "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\n\
                                        Connection: close\r\n\r\n";
                            let _ = sock.write_all(resp.as_bytes()).await;
                            let _ = sock.flush().await;
                        }
                    }
                });
            }
        });

        Self {
            url,
            initialized,
            release,
            _handle: handle,
        }
    }

    /// Wait until the client has sent `initialize` — the point at which
    /// `connect_mcp` is holding the agent lock and waiting on the release.
    pub(super) async fn await_initialize(&self) {
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            self.initialized.notified(),
        )
        .await
        .expect("the MCP client sent initialize within 10s");
    }

    /// Let the gated handshake finish.
    pub(super) fn release(&self) {
        self.release.notify_one();
    }
}

async fn write_json(sock: &mut tokio::net::TcpStream, body: Value) {
    let body = body.to_string();
    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = sock.write_all(resp.as_bytes()).await;
    let _ = sock.flush().await;
}

/// `max_model_len` is vLLM's non-standard context-window field, which the client
/// reads to fill the status bar's "X of Y".
pub(super) const MOCK_CONTEXT_WINDOW: u32 = 4096;

fn models_body() -> String {
    format!(
        "{{\"object\":\"list\",\"data\":[{{\"id\":\"test-model\",\"object\":\"model\",\
         \"owned_by\":\"local\",\"max_model_len\":{MOCK_CONTEXT_WINDOW}}}]}}"
    )
}

/// Build a full SSE body (role delta → payload → finish → usage → `[DONE]`) for
/// one scripted reply. Sent all at once with `Content-Length`; the client parses
/// it line-by-line regardless of chunking.
fn sse_body(reply: &MockReply) -> String {
    let role = "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\"}}]}\n\n";
    let usage = "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\
                 \"completion_tokens\":5}}\n\n";
    let done = "data: [DONE]\n\n";
    let (payload, finish) = match reply {
        MockReply::Text(t) => (
            format!(
                "data: {{\"choices\":[{{\"delta\":{{\"content\":\"{}\"}}}}]}}\n\n",
                esc(t)
            ),
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        ),
        MockReply::ToolCall { name, args } => (
            tool_calls_frame(&[(name.clone(), args.clone())]),
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
        ),
        MockReply::ToolCalls(calls) => (
            tool_calls_frame(calls),
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
        ),
        MockReply::MultiChunk(chunks) => {
            // Each string becomes its own `data:` SSE frame; proves the streaming
            // accumulator appends them into one `EntryKind::Assistant`.
            let payload: String = chunks
                .iter()
                .map(|c| {
                    format!(
                        "data: {{\"choices\":[{{\"delta\":{{\"content\":\"{}\"}}}}]}}\n\n",
                        esc(c)
                    )
                })
                .collect();
            (
                payload,
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            )
        }
        MockReply::TextWithReasoning { reasoning, text } => {
            // First frame carries `reasoning_content`; second carries `content`.
            let payload = format!(
                "data: {{\"choices\":[{{\"delta\":{{\"reasoning_content\":\"{}\"}}}}]}}\n\n\
                 data: {{\"choices\":[{{\"delta\":{{\"content\":\"{}\"}}}}]}}\n\n",
                esc(reasoning),
                esc(text),
            );
            (
                payload,
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            )
        }
        MockReply::TextThenToolCall {
            reasoning,
            text,
            name,
            args,
        } => (
            format!(
                "data: {{\"choices\":[{{\"delta\":{{\"reasoning_content\":\"{}\"}}}}]}}\n\n\
                 data: {{\"choices\":[{{\"delta\":{{\"content\":\"{}\"}}}}]}}\n\n{}",
                esc(reasoning),
                esc(text),
                tool_calls_frame(&[(name.clone(), args.clone())]),
            ),
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
        ),
        // The server answers an error reply with its own non-2xx response
        // before an SSE body is ever built for it, and unwraps a delayed reply
        // before it gets here.
        MockReply::Error { .. } | MockReply::Silence | MockReply::Delayed { .. } => {
            unreachable!("answered without an SSE body, or not at all")
        }
    };
    format!("{role}{payload}{finish}{usage}{done}")
}

/// One SSE delta carrying a `tool_calls` array with `(name, args)` per call.
fn tool_calls_frame(calls: &[(String, String)]) -> String {
    let items: Vec<String> = calls
        .iter()
        .enumerate()
        .map(|(i, (name, args))| {
            format!(
                "{{\"index\":{i},\"id\":\"call_{i}\",\"function\":{{\"name\":\"{}\",\
                 \"arguments\":\"{}\"}}}}",
                esc(name),
                esc(args)
            )
        })
        .collect();
    format!(
        "data: {{\"choices\":[{{\"delta\":{{\"tool_calls\":[{}]}}}}]}}\n\n",
        items.join(",")
    )
}

/// An OpenAI-compatible endpoint that holds its first `/models` request and/or
/// its first `/chat/completions` request until the test releases it. It parks a
/// model switch inside its pre-adoption compaction or its context-window probe
/// without any hook in production code.
pub(super) struct HeldEndpoint {
    pub(super) url: String,
    models: Arc<HeldGate>,
    chats: Arc<HeldGate>,
}

struct HeldGate {
    armed: std::sync::atomic::AtomicBool,
    seen: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

impl HeldGate {
    fn new(armed: bool) -> Self {
        Self {
            armed: std::sync::atomic::AtomicBool::new(armed),
            seen: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        }
    }

    /// Hold the first request through this gate; later ones answer at once.
    async fn hold(&self) {
        if self.armed.swap(false, std::sync::atomic::Ordering::SeqCst) {
            self.seen.notify_one();
            self.release.notified().await;
        }
    }

    async fn await_seen(&self, what: &str) {
        tokio::time::timeout(std::time::Duration::from_secs(10), self.seen.notified())
            .await
            .unwrap_or_else(|_| panic!("the held {what} request did not arrive within 10s"));
    }

    fn release(&self) {
        self.release.notify_one();
    }
}

impl HeldEndpoint {
    pub(super) async fn start(hold_models: bool, hold_chats: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("http://{addr}/v1");
        let models = Arc::new(HeldGate::new(hold_models));
        let chats = Arc::new(HeldGate::new(hold_chats));
        let handle_models = Arc::clone(&models);
        let handle_chats = Arc::clone(&chats);
        let _handle = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let models = Arc::clone(&handle_models);
                let chats = Arc::clone(&handle_chats);
                tokio::spawn(async move {
                    let (head, _body) = read_request(&mut sock).await;
                    let path = head
                        .lines()
                        .next()
                        .unwrap_or("")
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("");
                    let (ctype, payload) = if path.ends_with("/models") {
                        models.hold().await;
                        ("application/json", models_body())
                    } else if path.ends_with("/chat/completions") {
                        chats.hold().await;
                        (
                            "text/event-stream",
                            sse_body(&MockReply::Text("summary".to_string())),
                        )
                    } else {
                        let resp = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\
                                    Connection: close\r\n\r\n";
                        let _ = sock.write_all(resp.as_bytes()).await;
                        let _ = sock.flush().await;
                        return;
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\n\
                         Connection: close\r\n\r\n{payload}",
                        payload.len(),
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.flush().await;
                });
            }
        });
        Self { url, models, chats }
    }

    pub(super) async fn await_models_request(&self) {
        self.models.await_seen("/models").await;
    }

    pub(super) fn release_models(&self) {
        self.models.release();
    }

    pub(super) async fn await_chat_request(&self) {
        self.chats.await_seen("/chat/completions").await;
    }

    pub(super) fn release_chat(&self) {
        self.chats.release();
    }
}

/// Minimal JSON string escaping for values embedded in the canned SSE frames.
fn esc(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            _ => o.push(c),
        }
    }
    o
}
