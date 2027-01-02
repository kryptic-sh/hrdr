use std::collections::VecDeque;
use std::sync::Arc;

use serde_json::json;
use tokio::io::{
    AsyncReadExt,
    AsyncWriteExt,
};
use tokio::net::TcpListener;
use tokio::sync::Mutex;

use super::{
    Agent,
    AgentConfig,
    AgentEvent,
    ChatMessage,
    Envelope,
    Goal,
    GoalStatus,
    Mailbox,
    MessageOrigin,
    Role,
    TodoItem,
};

use hrdr_llm::{
    FunctionCall,
    ToolCall,
};

use super::*;

mod basics;
mod compaction_recovery;
mod compaction_request;
mod compaction_trigger;
mod cost_cap;
mod hooks;
// TEMPORARY: never lands on main.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
mod memory_probe;
mod model_switch;
mod nudges;
mod quota_headers;
mod rate_limit;
mod rejected_params;
mod retries;
mod round_budget;
mod shell_failure_note;
mod steering;
mod stream_timeouts;
mod subagents;
mod todos;
mod xai;

pub(crate) use quota_headers::{
    codex_quota_response,
    codex_turn_counters,
};

pub(crate) fn assistant_with_calls(ids: &[&str]) -> ChatMessage {
    ChatMessage {
        role: Role::Assistant,
        content: None,
        reasoning_content: None,
        anthropic_thinking_blocks: vec![],
        responses_reasoning_items: vec![],
        attachments: vec![],
        origin: MessageOrigin::User,
        tool_calls: Some(
            ids.iter()
                .map(|id| ToolCall {
                    id: id.to_string(),
                    kind: "function".to_string(),
                    function: FunctionCall {
                        name: "t".to_string(),
                        arguments: "{}".to_string(),
                        parsed_arguments: None,
                    },
                })
                .collect(),
        ),
        tool_call_id: None,
        name: None,
    }
}

// ── helpers ──────────────────────────────────────────────────────────

/// A pre-canned HTTP response to serve for one request.
pub(crate) enum MockResp {
    /// An SSE stream: each string is emitted as `data: <s>\n\n`.
    Sse(Vec<String>),
    /// An SSE stream with its framing already encoded.
    RawSse(String),
    /// A 200 SSE stream with its framing already encoded **and** extra response
    /// headers — the only way a mock can send the provider's own
    /// `anthropic-ratelimit-*` report, which the client reads off the real
    /// headers of an otherwise successful response.
    RawSseWithHeaders(Vec<(String, String)>, String),
    /// A plain HTTP error status (no body).
    HttpError(u16),
    /// An HTTP error with a provider error body.
    HttpErrorBody(u16, String),
    /// An HTTP error with extra response headers — the only way a mock
    /// can send a `Retry-After`, which the client reads off the real
    /// response headers (see `retry_after_from_headers`).
    HttpErrorWithHeaders(u16, Vec<(String, String)>),
    /// An HTTP error with extra response headers and a provider error body —
    /// an OpenCode Go 429, whose limit is in the body and its reset in the
    /// `Retry-After`.
    HttpErrorBodyWithHeaders(u16, Vec<(String, String)>, String),
    /// Read the request and never answer it, holding the connection open: a
    /// request that stays in flight until the test cancels whatever sent it.
    Hang,
    /// Write 200 SSE headers and these `data:` lines, flush, and then hold the
    /// socket open without sending another byte — a mid-stream idle stall.
    SseThenHang(Vec<String>),
}

impl MockResp {
    /// Whether the connection is held open instead of closed after serving
    /// (immediately for [`MockResp::Hang`], after writing for
    /// [`MockResp::SseThenHang`]), so the client sees a stall, not EOF.
    fn holds_open(&self) -> bool {
        matches!(self, MockResp::Hang | MockResp::SseThenHang(_))
    }

    /// The bytes to write back, or `None` for [`MockResp::Hang`] (which writes
    /// nothing at all).
    fn into_bytes(self) -> Option<Vec<u8>> {
        Some(match self {
            MockResp::Hang => return None,
            MockResp::Sse(lines) | MockResp::SseThenHang(lines) => {
                let mut body = String::new();
                for line in &lines {
                    body.push_str(&format!("data: {line}\n\n"));
                }
                format!(
                    "HTTP/1.1 200 OK\r\n\
                             Content-Type: text/event-stream\r\n\
                             Connection: close\r\n\
                             \r\n\
                             {body}"
                )
                .into_bytes()
            }
            MockResp::RawSse(body) => format!(
                "HTTP/1.1 200 OK\r\n\
                         Content-Type: text/event-stream\r\n\
                         Connection: close\r\n\
                         \r\n\
                         {body}"
            )
            .into_bytes(),
            MockResp::RawSseWithHeaders(headers, body) => {
                let head = headers
                    .iter()
                    .map(|(k, v)| format!("{k}: {v}\r\n"))
                    .collect::<String>();
                format!(
                    "HTTP/1.1 200 OK\r\n\
                     Content-Type: text/event-stream\r\n\
                     {head}Connection: close\r\n\
                     \r\n\
                     {body}"
                )
                .into_bytes()
            }
            MockResp::HttpError(status) => format!(
                "HTTP/1.1 {status} Error\r\n\
                         Content-Length: 0\r\n\
                         Connection: close\r\n\
                         \r\n"
            )
            .into_bytes(),
            MockResp::HttpErrorBody(status, body) => format!(
                "HTTP/1.1 {status} Error\r\n\
                         Content-Type: application/json\r\n\
                         Content-Length: {}\r\n\
                         Connection: close\r\n\
                         \r\n\
                         {body}",
                body.len()
            )
            .into_bytes(),
            MockResp::HttpErrorWithHeaders(status, headers) => {
                let head = headers
                    .iter()
                    .map(|(k, v)| format!("{k}: {v}\r\n"))
                    .collect::<String>();
                format!(
                    "HTTP/1.1 {status} Error\r\n\
                             {head}Content-Length: 0\r\n\
                             Connection: close\r\n\
                             \r\n"
                )
                .into_bytes()
            }
            MockResp::HttpErrorBodyWithHeaders(status, headers, body) => {
                let head = headers
                    .iter()
                    .map(|(k, v)| format!("{k}: {v}\r\n"))
                    .collect::<String>();
                format!(
                    "HTTP/1.1 {status} Error\r\n\
                     {head}Content-Type: application/json\r\n\
                     Content-Length: {}\r\n\
                     Connection: close\r\n\
                     \r\n\
                     {body}",
                    body.len()
                )
                .into_bytes()
            }
        })
    }
}

/// Minimal in-process HTTP server. Serves responses from the queue in
/// order, one per accepted connection.
pub(crate) struct MockServer {
    port: u16,
    _handle: tokio::task::JoinHandle<()>,
}

impl MockServer {
    async fn start(responses: Vec<MockResp>) -> Self {
        Self::start_with_body_hook(responses, |_, _| {}).await
    }

    /// Like [`Self::start`], but `on_request(idx)` fires the instant the
    /// `idx`th request has been read — BEFORE its response is written. That
    /// gives a test a real happens-before edge at a precise point in the
    /// exchange: the hook runs to completion before the client can observe
    /// the response, hence before that turn's `run` returns. (Requests are
    /// sequential — the agent awaits each response before issuing the next —
    /// so accept order is request order.)
    async fn start_with_hook<H>(responses: Vec<MockResp>, on_request: H) -> Self
    where
        H: Fn(usize) + Send + Sync + 'static,
    {
        Self::start_with_request_hook(responses, move |idx, _, _| on_request(idx)).await
    }

    pub(crate) async fn start_with_body_hook<H>(responses: Vec<MockResp>, on_request: H) -> Self
    where
        H: Fn(usize, &str) + Send + Sync + 'static,
    {
        Self::start_with_request_hook(responses, move |idx, _, body| on_request(idx, body)).await
    }

    async fn start_with_headers_hook<H>(responses: Vec<MockResp>, on_request: H) -> Self
    where
        H: Fn(usize, &str) + Send + Sync + 'static,
    {
        Self::start_with_request_hook(responses, move |idx, headers, _| {
            on_request(idx, headers);
        })
        .await
    }

    pub(crate) async fn start_with_request_hook<H>(responses: Vec<MockResp>, on_request: H) -> Self
    where
        H: Fn(usize, &str, &str) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let queue: Arc<Mutex<VecDeque<MockResp>>> =
            Arc::new(Mutex::new(responses.into_iter().collect()));
        let on_request = Arc::new(on_request);
        let handle = tokio::spawn(async move {
            let mut req_idx = 0usize;
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let queue = queue.clone();
                let on_request = on_request.clone();
                let idx = req_idx;
                req_idx += 1;
                tokio::spawn(async move {
                    // Read request headers (up to \r\n\r\n).
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let headers_end = loop {
                        match stream.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => {
                                buf.extend_from_slice(&tmp[..n]);
                                if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                    break p + 4;
                                }
                            }
                        }
                    };
                    // Consume body (Content-Length bytes).
                    let hdrs = String::from_utf8_lossy(&buf[..headers_end]).into_owned();
                    let content_len: usize = hdrs
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                        })
                        .unwrap_or(0);
                    let body_so_far = buf.len().saturating_sub(headers_end);
                    let remaining = content_len.saturating_sub(body_so_far);
                    if remaining > 0 {
                        let mut body_buf = vec![0u8; remaining];
                        if stream.read_exact(&mut body_buf).await.is_err() {
                            return;
                        }
                        buf.extend_from_slice(&body_buf);
                    }
                    let body =
                        String::from_utf8_lossy(&buf[headers_end..headers_end + content_len])
                            .into_owned();
                    // Send the next queued response. Fire the hook first:
                    // it happens-before the client can observe this reply.
                    // Bind the pop so the mutex guard drops before we await
                    // writes or hold an open connection — a temporary guard in
                    // `if let` lives for the whole block and would starve the
                    // next connection forever on a `Hang` reply.
                    let queued = queue.lock().await.pop_front();
                    if let Some(reply) = queued {
                        // Off the runtime's workers: a hook that waits (a test
                        // holding this reply until the run reaches some state)
                        // would otherwise occupy a worker, and a starved worker
                        // stops the runtime's timers — so the test that the hook
                        // is waiting for could not make progress either.
                        if tokio::task::spawn_blocking(move || on_request(idx, &hdrs, &body))
                            .await
                            .is_err()
                        {
                            // The hook panicked: no reply, exactly as if it had
                            // panicked inline before the write.
                            return;
                        }
                        let hold_open = reply.holds_open();
                        if let Some(resp_bytes) = reply.into_bytes()
                            && (stream.write_all(&resp_bytes).await.is_err()
                                || stream.flush().await.is_err())
                        {
                            return;
                        }
                        // Keep `stream` alive when stalling: dropping it would
                        // close the connection, which the client sees as an answer.
                        if hold_open {
                            std::future::pending::<()>().await;
                        }
                    }
                });
            }
        });
        MockServer {
            port,
            _handle: handle,
        }
    }

    pub(crate) fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}/v1", self.port)
    }
}

/// Build a minimal `ChatCompletionChunk` SSE line with assistant text.
pub(crate) fn text_chunk(id: &str, text: &str) -> String {
    serde_json::to_string(&json!({
                "id": id,
                "choices": [{"index": 0, "delta": {"role": "assistant", "content": text}, "finish_reason": null}]
            }))
            .unwrap()
}

/// Build a stop chunk (finish_reason = "stop").
pub(crate) fn stop_chunk(id: &str) -> String {
    serde_json::to_string(&json!({
        "id": id,
        "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]
    }))
    .unwrap()
}

/// A minimal successful summary stream in each backend's native framing.
fn native_summary_response(backend: hrdr_llm::Backend) -> MockResp {
    match backend {
        hrdr_llm::Backend::OpenAi => MockResp::Sse(vec![
            text_chunk("summary", "Native summary."),
            stop_chunk("summary"),
            "[DONE]".to_string(),
        ]),
        hrdr_llm::Backend::Anthropic => MockResp::RawSse(
            "event: content_block_delta\n\
             data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Native summary.\"}}\n\n\
             event: message_delta\n\
             data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":3}}\n\n\
             event: message_stop\n\
             data: {\"type\":\"message_stop\"}\n\n"
                .to_string(),
        ),
        hrdr_llm::Backend::Responses => MockResp::RawSse(
            "event: response.output_text.delta\n\
             data: {\"type\":\"response.output_text.delta\",\"delta\":\"Native summary.\"}\n\n\
             event: response.completed\n\
             data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":11,\"output_tokens\":3}}}\n\n"
                .to_string(),
        ),
    }
}

/// Build a tool-call start chunk: creates a tool call slot.
fn tool_start_chunk(id: &str, call_id: &str, name: &str) -> String {
    serde_json::to_string(&json!({
        "id": id,
        "choices": [{"index": 0, "delta": {
            "role": "assistant",
            "content": null,
            "tool_calls": [{"index": 0, "id": call_id, "type": "function",
                            "function": {"name": name, "arguments": ""}}]
        }, "finish_reason": null}]
    }))
    .unwrap()
}

/// Build a tool-call arguments delta chunk.
fn tool_args_chunk(id: &str, args_json: &str) -> String {
    serde_json::to_string(&json!({
        "id": id,
        "choices": [{"index": 0, "delta": {
            "tool_calls": [{"index": 0, "function": {"arguments": args_json}}]
        }, "finish_reason": null}]
    }))
    .unwrap()
}

/// Build a tool-calls finish chunk.
fn tool_calls_stop_chunk(id: &str) -> String {
    serde_json::to_string(&json!({
        "id": id,
        "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]
    }))
    .unwrap()
}

/// Build a truncated finish chunk (finish_reason = "length"): the reply hit
/// the model's output cap mid-emission.
fn length_stop_chunk(id: &str) -> String {
    serde_json::to_string(&json!({
        "id": id,
        "choices": [{"index": 0, "delta": {}, "finish_reason": "length"}]
    }))
    .unwrap()
}

/// Minimal agent config pointing at `base_url`, with subagents disabled
/// for test isolation.
///
/// The retry schedule is kept but its waits are zeroed: every test here
/// drives the REAL retry loops (a queue that runs dry closes the
/// connection, which is a transient failure like any other), and the
/// shipped schedule would make each of those tests sit through minutes
/// of backoff. The counts — how many attempts, in what order — are
/// untouched, and they are what these tests assert on.
pub(crate) fn test_cfg(base_url: String, cwd: &std::path::Path) -> AgentConfig {
    AgentConfig {
        base_url,
        model: "local://test-model".parse().unwrap(),
        cwd: cwd.to_path_buf(),
        subagents: false,
        memory: false,
        retry: instant_retries(),
        ..Default::default()
    }
}

/// [`test_cfg`] with the memory tools registered and their roots inside `dir`,
/// so a test can look for `memory_write` and nothing touches the real store.
pub(crate) fn memory_test_cfg(base_url: String, dir: &std::path::Path) -> AgentConfig {
    let project = dir.join("memory-project");
    let global = dir.join("memory-global");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(&global).unwrap();
    let mut cfg = test_cfg(base_url, dir);
    cfg.memory = true;
    cfg.memory_roots = Some((project, global));
    cfg
}

/// The shipped retry policy with the waiting taken out.
fn instant_retries() -> hrdr_llm::RetryPolicy {
    hrdr_llm::RetryPolicy {
        first_backoff: std::time::Duration::ZERO,
        max_backoff: std::time::Duration::ZERO,
        ..Default::default()
    }
}

impl Agent {
    /// Drive one turn with `input` as its opener: enqueue it on a fresh
    /// mailbox (the way a caller opens a turn) and run. The
    /// queue-driven `run` pops it as the opening. For an opener-less turn
    /// (nothing to deliver), call `agent.run(Mailbox::new(), cb)`
    /// directly instead.
    async fn run_input<F>(&mut self, input: &str, on_event: F) -> anyhow::Result<()>
    where
        F: FnMut(crate::StampedEvent),
    {
        let mailbox = Mailbox::new();
        mailbox.send(Envelope::user(crate::Steer::plain(input)));
        self.run(mailbox, on_event).await
    }
}

/// The history a carried-lists compaction test summarizes: eight full turns,
/// with the tail budget out of the way so only the last turn stays verbatim.
fn agent_with_history_to_compact(base_url: String, cwd: &std::path::Path) -> Agent {
    let mut agent = Agent::new(test_cfg(base_url, cwd)).unwrap();
    for i in 0..8 {
        Arc::make_mut(&mut agent.messages)
            .push(ChatMessage::user(format!("turn {i} {}", "x".repeat(400))));
        Arc::make_mut(&mut agent.messages).push(ChatMessage::assistant(format!(
            "reply {i} {}",
            "x".repeat(400)
        )));
    }
    agent.compaction_tail_turns = 1;
    agent.preserve_recent_tokens = 0;
    agent
}
